//! Team Postgres, wave 2 (graph MCP): the REAL `wicked-estate-mcp` binary serves a code graph that
//! lives in a Postgres schema, and a `--readonly` server writes nothing to it.
//!
//! Needs a live Postgres (`TEST_POSTGRES_URL`, a database of its own) and a `--features postgres`
//! build; it skips without the URL. CI's `postgres-mcp` job runs it. Every test holds the
//! advisory-lock lease the store crate's Postgres tests hold, so two suites pointed at one database
//! never interleave, and each test uses a schema of its own.

#![cfg(feature = "postgres")]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use wicked_estate_core::{
    Edge, EdgeKind, Language, Location, Node, NodeKind, RepoInfo, ResolutionTier, Span, SymbolId,
};

const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn url() -> Option<String> {
    match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            eprintln!("postgres_mcp: TEST_POSTGRES_URL not set — skipping");
            None
        }
    }
}

/// The URL's password in its `:password@` form, which ordinary output never contains.
fn url_password(url: &str) -> Option<String> {
    url.split_once("://")
        .and_then(|(_, rest)| rest.split_once('@'))
        .and_then(|(userinfo, _)| userinfo.split_once(':'))
        .map(|(_, p)| format!(":{p}@"))
}

fn spec(url: &str, schema: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}schema={schema}")
}

/// A per-process schema name, so a leftover from another run is never reused.
fn schema_name(tag: &str) -> String {
    format!("pgg_mcp_{}_{tag}", std::process::id())
}

/// A SQL client of the test's own (no schema), which also holds the cross-suite lease: the
/// session advisory lock `tests/postgres_conformance.rs` and `tests/team_runtime.rs` in the store
/// crate hold (same key), on the one connection this pool hands out.
struct Admin {
    rt: tokio::runtime::Runtime,
    pool: sqlx::PgPool,
}

impl Admin {
    const LEASE_KEY: i64 = 0x5749_434B; // "WICK"

    fn leased(url: &str) -> Self {
        let rt = tokio::runtime::Runtime::new().expect("tokio");
        let pool = rt
            .block_on(
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect(url),
            )
            .expect("admin connect");
        let admin = Self { rt, pool };
        admin.exec(&format!("SELECT pg_advisory_lock({})", Self::LEASE_KEY));
        admin
    }

    fn exec(&self, sql: &str) {
        self.rt
            .block_on(sqlx::query(sql).execute(&self.pool))
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn texts(&self, sql: &str) -> Vec<String> {
        use sqlx::Row;
        self.rt
            .block_on(sqlx::query(sql).fetch_all(&self.pool))
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .iter()
            .map(|r| r.get::<String, _>(0))
            .collect()
    }

    fn drop_schema(&self, schema: &str) {
        self.exec(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"));
    }

    fn schema_exists(&self, schema: &str) -> bool {
        !self
            .texts(&format!(
                "SELECT nspname::text FROM pg_namespace WHERE nspname = '{schema}'"
            ))
            .is_empty()
    }

    /// Everything a server could write to the database: this run's schemas (other suites on the
    /// same database name theirs differently), `schema`'s tables and indexes, and every table's
    /// rows (count and an md5 of the rows in a fixed order).
    fn fingerprint(&self, schema: &str) -> Vec<String> {
        let prefix = schema_name("");
        let mut out = self.texts(&format!(
            "SELECT 'schemas=' || coalesce(string_agg(nspname::text, ',' ORDER BY nspname), '') \
             FROM pg_namespace WHERE left(nspname, {}) = '{prefix}'",
            prefix.len()
        ));
        out.extend(self.texts(&format!(
            "SELECT 'index=' || indexname::text FROM pg_indexes WHERE schemaname = '{schema}' \
             ORDER BY indexname"
        )));
        let tables = self.texts(&format!(
            "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = '{schema}' AND c.relkind IN ('r', 'p') ORDER BY c.relname"
        ));
        for t in tables {
            out.extend(self.texts(&format!(
                "SELECT '{t}=' || count(*)::text || ':' || \
                        md5(coalesce(string_agg(x::text, '|' ORDER BY x::text), '')) \
                 FROM \"{schema}\".\"{t}\" x"
            )));
        }
        out
    }
}

impl Drop for Admin {
    fn drop(&mut self) {
        let _ = self.rt.block_on(
            sqlx::query(&format!("SELECT pg_advisory_unlock({})", Self::LEASE_KEY))
                .execute(&self.pool),
        );
    }
}

fn node(sym: &str, name: &str, kind: NodeKind, line: u32) -> Node {
    let span = Span {
        start_byte: 0,
        end_byte: 10,
        start_line: line,
        start_col: 0,
        end_line: line + 2,
        end_col: 1,
    };
    Node::new(
        SymbolId(sym.into()),
        kind,
        name,
        Language::new("python"),
        Location::new("src/app.py", span),
    )
}

/// A graph indexed at `COMMIT` into `spec`'s schema, through the store factory (the route `index
/// --db <spec>` writes): `Order`, called by `make`.
fn seed(spec: &str) {
    let mut s = wicked_estate_store::open_store_ext(spec).expect("open the team graph");
    s.begin_batch().unwrap();
    s.upsert_nodes(&[
        node("app/Order#", "Order", NodeKind::Class, 3),
        node("app/make()", "make", NodeKind::Function, 10),
    ])
    .unwrap();
    s.upsert_edges(&[Edge::new(
        SymbolId("app/make()".into()),
        SymbolId("app/Order#".into()),
        EdgeKind::Calls,
        ResolutionTier::Parsed,
        "test",
    )])
    .unwrap();
    s.set_repo_info(&RepoInfo {
        commit: Some(COMMIT.to_string()),
        dirty: false,
        ..Default::default()
    })
    .unwrap();
    s.commit_batch().unwrap();
}

/// One server run: the responses to `calls` (each `(method, params)`), and its stderr.
struct Run {
    responses: Vec<Value>,
    stderr: String,
}

/// The server with its domain stores in `home`, `args` and `env` applied, answering `calls` in
/// order.
fn run(home: &Path, args: &[&str], env: &[(&str, &str)], calls: &[(&str, Value)]) -> Run {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wicked-estate-mcp"));
    cmd.args(args)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("WICKED_HOME", home)
        .env("WICKED_MEMORY_DB", home.join("memory.db"))
        .env("WICKED_KNOWLEDGE_DB", home.join("knowledge.db"))
        .env("WICKED_XEDGE_DB", home.join("xedge.db"))
        .env_remove("WICKED_ESTATE_DB")
        .env_remove("WICKED_OTEL_ENDPOINT")
        .env_remove("WICKED_STORE_URL")
        .env_remove("WICKED_RUNTIME");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn wicked-estate-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut stderr_pipe = child.stderr.take().unwrap();
    let mut responses = Vec::new();
    for (id, (method, params)) in calls.iter().enumerate() {
        let req = json!({ "jsonrpc": "2.0", "id": id + 1, "method": method, "params": params });
        if writeln!(stdin, "{req}").is_err() {
            break;
        }
        stdin.flush().ok();
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        responses.push(serde_json::from_str(line.trim()).expect("a JSON-RPC response"));
    }
    drop(stdin);
    let mut stderr = String::new();
    stderr_pipe.read_to_string(&mut stderr).ok();
    child.wait().ok();
    assert_eq!(
        responses.len(),
        calls.len(),
        "the server stopped answering (it may have refused to start): {stderr}"
    );
    Run { responses, stderr }
}

fn initialize() -> (&'static str, Value) {
    (
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "postgres-mcp-test", "version": "0" }
        }),
    )
}

fn call(tool: &str, args: Value) -> (&'static str, Value) {
    ("tools/call", json!({ "name": tool, "arguments": args }))
}

fn search_args(name: &str) -> Value {
    json!({ "name": name })
}

fn export_args() -> Value {
    json!({ "name": "Order", "file": "src/app.py", "edge_kinds": ["calls"], "depth": 2, "head": COMMIT })
}

/// The JSON payload of a successful tool call.
fn payload(resp: &Value) -> Value {
    assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn symbols(export: &Value) -> Vec<String> {
    let mut out: Vec<String> = export["nodes"]
        .as_array()
        .unwrap_or_else(|| panic!("no nodes in {export}"))
        .iter()
        .map(|n| n["symbol"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

/// A writable server on a `?schema=` team spec answers from the Postgres graph: a name lookup, a
/// scope export (served from one read snapshot), and the L2 response cache lands in the graph
/// store's own `cache` table, so the next process's identical call can be answered from it. A
/// Postgres graph reports no vector search: SemanticSearch is not served, and the server says why.
#[test]
fn a_writable_server_serves_a_postgres_graph() {
    let Some(url) = url() else { return };
    let admin = Admin::leased(&url);
    let schema = schema_name("serve");
    admin.drop_schema(&schema);
    let spec = spec(&url, &schema);
    seed(&spec);
    let home = tempfile::tempdir().unwrap();

    let r = run(
        home.path(),
        &["--db", &spec],
        &[],
        &[
            initialize(),
            ("tools/list", json!({})),
            call("SearchEntity", search_args("Order")),
            call("ExportScope", export_args()),
            call("SearchEntity", search_args("NoSuchSymbol")),
            call("SemanticSearch", json!({ "query": "order" })),
            call("SearchEntity", json!({ "name": 5 })),
        ],
    );
    let hit = payload(&r.responses[2]);
    assert_eq!(hit["resolved"], json!(true), "{hit}\n{}", r.stderr);
    assert_eq!(hit["matches"][0]["name"], json!("Order"), "{hit}");
    let export = payload(&r.responses[3]);
    assert_eq!(
        symbols(&export),
        vec!["app/Order#", "app/make()"],
        "{export}"
    );
    assert_eq!(export["revision"]["commit"], json!(COMMIT), "{export}");
    let miss = payload(&r.responses[4]);
    assert_eq!(miss["resolved"], json!(false), "{miss}");

    // A8: the Postgres graph has no vector index; the server says so instead of hiding it.
    let semantic = &r.responses[1]["result"]["_meta"]["wicked-estate/semantic"];
    assert_eq!(semantic["available"], json!(false), "{}", r.responses[1]);
    assert!(
        semantic["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("no vector search"),
        "{semantic}"
    );
    let refused = r.responses[5].to_string();
    assert!(
        refused.contains("SemanticSearch") && refused.contains("no vector search"),
        "{refused}"
    );

    // A2: the response cache row is in the Postgres graph store; a refused call is not cached
    // (on a team store the row would answer every session until the next index).
    let mut store = wicked_estate_store::open_store_ext(&spec).unwrap();
    let key = wicked_estate_mcp::response_cache_key("SearchEntity", &search_args("Order"));
    let cached = store
        .cache_get_key(&key)
        .expect("the L2 cache row for SearchEntity is in the Postgres store");
    assert!(cached.contains("Order"), "{cached}");
    assert_eq!(
        r.responses[6]["result"]["isError"],
        json!(true),
        "{}",
        r.responses[6]
    );
    let bad = wicked_estate_mcp::response_cache_key("SearchEntity", &json!({ "name": 5 }));
    assert_eq!(store.cache_get_key(&bad), None, "a refused call was cached");

    // A2: a new process answers from the L2 row: replace it with a marked answer and ask again.
    let mut marked: Value = serde_json::from_str(&cached).unwrap();
    marked["result"]["content"][0]["text"] = json!(
        json!({ "resolved": true, "matches": [], "l2_marker": "from-the-cache" }).to_string()
    );
    store.cache_put_key(&key, &marked.to_string());
    let again = run(
        home.path(),
        &["--db", &spec],
        &[],
        &[initialize(), call("SearchEntity", search_args("Order"))],
    );
    assert_eq!(
        payload(&again.responses[1])["l2_marker"],
        json!("from-the-cache"),
        "the second process did not answer from the L2 cache: {}",
        again.responses[1]
    );
    if let Some(p) = url_password(&url) {
        let all = format!("{}\n{:?}", r.stderr, r.responses);
        assert!(!all.contains(&p), "the store URL credential leaked");
    }
    drop(store);
    admin.drop_schema(&schema);
}

/// A `--readonly` server on a team graph writes nothing: not the response cache (it answers
/// queries no run cached, which a writable server would store), not a name-miss row, no DDL, no
/// schema. It still answers from the graph, from a warm cache too. Then the store's DDL version is
/// set stale and an index dropped, so a writable open would rewrite both: a `--readonly` server
/// refuses that store through `open_readonly`'s DDL check (#730) and still writes nothing. Opened
/// through the team profile (`WICKED_RUNTIME=team` + `WICKED_STORE_URL`), the other route to a spec.
#[test]
fn a_readonly_server_writes_nothing_to_postgres() {
    let Some(url) = url() else { return };
    let admin = Admin::leased(&url);
    let schema = schema_name("ro");
    admin.drop_schema(&schema);
    let spec = spec(&url, &schema);
    seed(&spec);
    let home = tempfile::tempdir().unwrap();
    // A writable server warms the L2 cache first, so the read-only run serves from it as well.
    run(
        home.path(),
        &["--db", &spec],
        &[],
        &[initialize(), call("SearchEntity", search_args("Order"))],
    );
    let before = admin.fingerprint(&schema);
    assert!(
        before.iter().any(|l| l.starts_with("cache=1:")),
        "fixture: the writable run cached one answer: {before:?}"
    );

    let calls = [
        initialize(),
        ("tools/list", json!({})),
        call("SearchEntity", search_args("Order")),
        call("SearchEntity", search_args("Order")),
        call("SearchEntity", search_args("make")),
        call("SearchEntity", search_args("NoSuchSymbol")),
        call("ExportScope", export_args()),
        call("TraverseGraph", json!({ "symbol": "make" })),
    ];
    let team = [
        ("WICKED_RUNTIME", "team"),
        ("WICKED_STORE_URL", spec.as_str()),
    ];
    for _ in 0..2 {
        let r = run(home.path(), &["--readonly"], &team, &calls);
        for i in [2, 3, 4] {
            assert_eq!(
                payload(&r.responses[i])["resolved"],
                json!(true),
                "{}\n{}",
                r.responses[i],
                r.stderr
            );
        }
        assert_eq!(payload(&r.responses[5])["resolved"], json!(false));
        assert_eq!(
            symbols(&payload(&r.responses[6])),
            vec!["app/Order#", "app/make()"]
        );
        assert_eq!(
            payload(&r.responses[7])["resolved"],
            json!(true),
            "{}",
            r.responses[7]
        );
    }
    assert_eq!(
        admin.fingerprint(&schema),
        before,
        "a --readonly server wrote to the team database"
    );

    admin.exec(&format!(
        "UPDATE \"{schema}\".meta SET v = 'stale' WHERE k = 'schema_ddl_sha1'"
    ));
    admin.exec(&format!(
        "DROP INDEX \"{schema}\".idx_annotations_last_verified"
    ));
    let stale = admin.fingerprint(&schema);
    let r = run(home.path(), &["--readonly"], &team, &calls[..3]);
    let meta = &r.responses[1]["result"]["_meta"]["wicked-estate/graph"];
    assert_eq!(meta["available"], json!(false), "{}", r.responses[1]);
    let refused = r.responses[2].to_string();
    // #730's detail ("not at this build's DDL") names `wicked-estate stats`, so with a password
    // like CI's `wicked` the credential scrub withholds it; the refusal itself always shows.
    assert!(
        refused.contains("refused") && refused.contains("is not served read-only"),
        "{refused}"
    );
    assert_eq!(
        admin.fingerprint(&schema),
        stale,
        "a --readonly server ran DDL on a stale team store"
    );
    admin.drop_schema(&schema);
}

/// A `--readonly` server pointed at a schema that holds no store never creates it, and refuses
/// every graph call with the reason instead of answering "nothing found" from an empty stand-in.
#[test]
fn a_readonly_server_never_creates_a_missing_schema() {
    let Some(url) = url() else { return };
    let admin = Admin::leased(&url);
    let schema = schema_name("ro_missing");
    admin.drop_schema(&schema);
    let spec = spec(&url, &schema);
    let home = tempfile::tempdir().unwrap();

    let r = run(
        home.path(),
        &["--readonly", "--db", &spec],
        &[],
        &[
            initialize(),
            ("tools/list", json!({})),
            call("SearchEntity", search_args("Order")),
        ],
    );
    let meta = &r.responses[1]["result"]["_meta"]["wicked-estate/graph"];
    assert_eq!(meta["available"], json!(false), "{}", r.responses[1]);
    let refused = r.responses[2].to_string();
    assert!(
        refused.contains("refused") && refused.contains("read-only open never creates"),
        "{refused}"
    );
    assert!(
        !refused.contains("\"resolved\""),
        "answered from a stand-in: {refused}"
    );
    assert!(
        !admin.schema_exists(&schema),
        "a --readonly server created the schema"
    );
    if let Some(p) = url_password(&url) {
        let all = format!("{}\n{:?}", r.stderr, r.responses);
        assert!(!all.contains(&p), "the store URL credential leaked");
    }
}

/// A Postgres graph that holds text written before secret redaction (#405) is refused: its reads
/// do not withhold that text the way SQLite's do, so it is never served.
#[test]
fn a_postgres_graph_pending_redaction_is_refused() {
    let Some(url) = url() else { return };
    let admin = Admin::leased(&url);
    let schema = schema_name("pending");
    admin.drop_schema(&schema);
    let spec = spec(&url, &schema);
    seed(&spec);
    // An older build's graph: an indexed root and no redaction epoch.
    admin.exec(&format!(
        "INSERT INTO \"{schema}\".meta(k, v) VALUES ('indexed_root', '/repo') \
         ON CONFLICT (k) DO UPDATE SET v = EXCLUDED.v"
    ));
    admin.exec(&format!(
        "DELETE FROM \"{schema}\".meta WHERE k = 'redaction_epoch'"
    ));
    let home = tempfile::tempdir().unwrap();
    for args in [
        vec!["--db", spec.as_str()],
        vec!["--readonly", "--db", spec.as_str()],
    ] {
        let r = run(
            home.path(),
            &args,
            &[],
            &[initialize(), call("SearchEntity", search_args("Order"))],
        );
        let refused = r.responses[1].to_string();
        assert!(
            refused.contains("refused") && refused.contains("before secret redaction"),
            "{args:?}: {refused}"
        );
        assert!(
            !refused.contains("\"resolved\""),
            "{args:?}: answered: {refused}"
        );
    }
    admin.drop_schema(&schema);
}
