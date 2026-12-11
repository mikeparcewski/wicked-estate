//! The MCP server's memory domain on a team Postgres store (scope items B3 and B5). These drive
//! the REAL binary with `WICKED_MEMORY_DB=postgres://…?schema=<name>`.
//!
//! B3: the memory spec opens the Postgres-backed engine (no local file, no sidecar), and a memory
//! store that does not open refuses the memory and proposal tools with its reason while the
//! knowledge tools keep serving. Nothing is answered from a local stand-in.
//! B5: a `--readonly` server reads Postgres memory and writes nothing: no row, no DDL, no schema.
//!
//! Needs `--features postgres` and `TEST_POSTGRES_URL`; skips without them (the repo convention).
//! Every test gets a schema of its own.

#![cfg(feature = "postgres")]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use wicked_estate_memory::MemoryEngine;
use wicked_estate_memory_core::{MemKind, Memory, Scope, Tier};
use wicked_estate_store::{PgSchema, PostgresStore};

/// The team database URL, or `None` (skip) without a database. A CI step that sets
/// `REQUIRE_POSTGRES_TESTS` fails instead of skipping, so a renamed variable cannot turn it green.
fn team_url(test: &str) -> Option<String> {
    let url = std::env::var("TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty());
    if url.is_none() && std::env::var_os("REQUIRE_POSTGRES_TESTS").is_some() {
        panic!(
            "postgres_memory_mcp::{test}: REQUIRE_POSTGRES_TESTS is set but TEST_POSTGRES_URL is not"
        );
    }
    match &url {
        Some(_) => eprintln!("postgres_memory_mcp::{test}: running on a live Postgres"),
        None => eprintln!("postgres_memory_mcp::{test}: TEST_POSTGRES_URL not set — skipping"),
    }
    url
}

fn fresh_schema(test: &str) -> PgSchema {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    PgSchema::parse(&format!("pgm_mcp_{test}_{}_{nanos}", std::process::id())).unwrap()
}

/// A store spec for `schema` on the database at `url`.
fn spec(url: &str, schema: &PgSchema) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}schema={schema}")
}

/// What one server session answered: one response per request, and its stderr.
struct Session {
    responses: Vec<Value>,
    stderr: String,
}

impl Session {
    /// The JSON payload of tool call `i`, or its error message.
    fn tool(&self, i: usize) -> Result<Value, String> {
        let r = &self.responses[i];
        if let Some(e) = r.get("error") {
            return Err(e["message"].as_str().unwrap_or_default().to_string());
        }
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or("");
        if r["result"]["isError"] == json!(true) {
            return Err(text.to_string());
        }
        Ok(serde_json::from_str(text).unwrap_or(Value::String(text.to_string())))
    }
}

/// Kills and reaps the server when a session ends early (an assertion panic included).
struct Reap(std::process::Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run the server in `home` (graph, knowledge and xedge local there; memory at `memory_spec`)
/// and send `requests` (method, params) in order. Each answer must come within 60 s; stderr is
/// drained as it is written, and the server is killed and reaped however the session ends.
fn session(home: &Path, memory_spec: &str, args: &[&str], requests: &[(&str, Value)]) -> Session {
    let knowledge = home.join("knowledge.db");
    session_on(
        home,
        memory_spec,
        knowledge.to_str().unwrap(),
        args,
        requests,
    )
}

/// [`session`] with the knowledge store at `knowledge_spec`.
fn session_on(
    home: &Path,
    memory_spec: &str,
    knowledge_spec: &str,
    args: &[&str],
    requests: &[(&str, Value)],
) -> Session {
    let child = Command::new(env!("CARGO_BIN_EXE_wicked-estate-mcp"))
        .args(["--db", home.join("graph.db").to_str().unwrap()])
        .args(args)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("WICKED_HOME", home)
        .env("WICKED_MEMORY_DB", memory_spec)
        .env("WICKED_KNOWLEDGE_DB", knowledge_spec)
        .env("WICKED_XEDGE_DB", home.join("xedge.db"))
        .env_remove("WICKED_ESTATE_DB")
        .env_remove("WICKED_OTEL_ENDPOINT")
        .env_remove("WICKED_STORE_URL")
        .env_remove("WICKED_RUNTIME")
        .spawn()
        .expect("spawn wicked-estate-mcp");
    let mut server = Reap(child);
    let mut stdin = server.0.stdin.take().unwrap();
    let stdout = server.0.stdout.take().unwrap();
    let mut stderr_pipe = server.0.stderr.take().unwrap();
    let stderr = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr_pipe.read_to_string(&mut text);
        text
    });
    let (sender, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut responses = Vec::new();
    for (i, (method, params)) in requests.iter().enumerate() {
        let req = json!({ "jsonrpc": "2.0", "id": i + 1, "method": method, "params": params });
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let line = lines
            .recv_timeout(std::time::Duration::from_secs(60))
            .unwrap_or_else(|e| panic!("no answer to {method} within 60 s: {e}"));
        responses.push(serde_json::from_str(line.trim()).unwrap());
    }
    drop(stdin);
    let status = server.0.wait().expect("wait for the server");
    let stderr = stderr.join().unwrap_or_default();
    assert!(
        status.success(),
        "the server exited with {status}: {stderr}"
    );
    Session { responses, stderr }
}

fn call(name: &str, arguments: Value) -> (&'static str, Value) {
    (
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
}

/// `home` holds only the local graph, knowledge and xedge stores (and their journals): no
/// memory store, no sidecar, nothing a `postgres://` spec could have been opened as.
fn assert_no_local_memory(home: &Path) {
    for entry in std::fs::read_dir(home).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            ["graph.db", "knowledge.db", "xedge.db"]
                .iter()
                .any(|store| name.starts_with(store))
                && !name.ends_with(".memext"),
            "a Postgres memory server left a local file: {name}"
        );
    }
}

/// B3: two servers (two hosts) share one Postgres memory store; neither keeps a local copy.
#[test]
fn a_team_memory_store_is_served_from_postgres_with_no_local_file() {
    let Some(url) = team_url("served") else {
        return;
    };
    let mem = spec(&url, &fresh_schema("served"));
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());

    let writer = session(
        one.path(),
        &mem,
        &[],
        &[call(
            "memory.capture",
            json!({ "content": "The zqteam ledger settles nightly.", "kind": "fact",
                    "tier": "semantic", "scope": "project:mcp" }),
        )],
    );
    writer
        .tool(0)
        .expect("capture on the Postgres memory store");

    let reader = session(
        two.path(),
        &mem,
        &[],
        &[call(
            "memory.recall",
            json!({ "query": "zqteam", "scope": "project:mcp" }),
        )],
    );
    let hits = reader.tool(0).expect("recall on another host").to_string();
    assert!(
        hits.contains("settles nightly"),
        "the second host recalls the first host's memory: {hits}"
    );
    assert_no_local_memory(one.path());
    assert_no_local_memory(two.path());
}

/// B3: a memory store that cannot open refuses the memory and proposal tools with its reason,
/// says so in `initialize` and `tools/list`, and leaves knowledge served. Nothing reaches a
/// local stand-in, and the password never reaches the agent or stderr.
#[test]
fn a_memory_store_that_does_not_open_refuses_memory_and_keeps_knowledge() {
    let Some(url) = team_url("outage") else {
        return;
    };
    // ggignore: a made-up password that the test server rejects.
    let secret = "n0t-the-pw-zq";
    let Some((scheme_user, rest)) = url.rsplit_once('@') else {
        panic!("TEST_POSTGRES_URL has no user part");
    };
    let user = scheme_user
        .trim_start_matches("postgres://")
        .trim_start_matches("postgresql://");
    let user = user.split(':').next().unwrap();
    let bad = spec(
        &format!("postgres://{user}:{secret}@{rest}"),
        &fresh_schema("outage"),
    );
    let home = tempfile::tempdir().unwrap();
    let s = session(
        home.path(),
        &bad,
        &[],
        &[
            (
                "initialize",
                json!({ "protocolVersion": "2024-11-05", "capabilities": {},
                                   "clientInfo": { "name": "pgm", "version": "0" } }),
            ),
            ("tools/list", json!({})),
            call("memory.recall", json!({ "query": "anything" })),
            call("proposal.list", json!({})),
            call(
                "knowledge.write",
                json!({ "content": "The zqknow rota changes monthly." }),
            ),
            call("knowledge.recall", json!({ "query": "zqknow" })),
        ],
    );
    let notice = s.responses[0]["result"]["instructions"]
        .as_str()
        .unwrap_or_default();
    assert!(
        notice.contains("memory"),
        "initialize names the memory outage: {notice}"
    );
    let meta = &s.responses[1]["result"]["_meta"]["wicked-estate/memory"];
    assert_eq!(meta["available"], json!(false), "tools/list _meta: {meta}");
    let recall = s.tool(2).expect_err("memory.recall must be refused");
    assert!(recall.contains("memory"), "{recall}");
    s.tool(3).expect_err("proposal.list must be refused");
    s.tool(4).expect("knowledge.write is served");
    let know = s.tool(5).expect("knowledge.recall is served").to_string();
    assert!(know.contains("rota changes monthly"), "{know}");
    for (what, text) in [
        ("responses", serde_json::to_string(&s.responses).unwrap()),
        ("stderr", s.stderr.clone()),
    ] {
        assert!(!text.contains(secret), "the password reached the {what}");
    }
    assert_no_local_memory(home.path());
}

/// Everything a read-only server could change in the memory schema, read back by a writer.
fn snapshot(url: &str, schema: &PgSchema) -> (Vec<String>, usize, Option<String>) {
    let store = PostgresStore::open_readonly(url, schema).expect("snapshot open");
    let ddl = store.meta_get("schema_ddl_sha1").unwrap();
    let eng = MemoryEngine::with_backend(Box::new(store), ":memory:").unwrap();
    let mut memories: Vec<String> = eng
        .all_memories()
        .unwrap()
        .iter()
        .map(|m| format!("{}|{}|{}", m.id, m.content, m.reinforce_total))
        .collect();
    memories.sort();
    let proposals = eng.list_proposals(None, None).unwrap().len();
    (memories, proposals, ddl)
}

/// B5: a `--readonly` server answers reads from Postgres memory and writes nothing; a schema it
/// cannot serve (stale DDL, missing) is refused with its reason, never brought up or created.
#[test]
fn a_read_only_server_reads_postgres_memory_and_writes_nothing() {
    let Some(url) = team_url("readonly") else {
        return;
    };
    let schema = fresh_schema("readonly");
    {
        let mut eng = MemoryEngine::with_backend(
            Box::new(PostgresStore::open(&url, &schema).unwrap()),
            ":memory:",
        )
        .unwrap();
        eng.capture(&Memory::new(
            MemKind::Fact,
            Tier::Semantic,
            Scope::parse("project:ro"),
            "The zqro batch posts at midnight.",
            1,
        ))
        .unwrap();
    }
    let before = snapshot(&url, &schema);
    let home = tempfile::tempdir().unwrap();
    let s = session(
        home.path(),
        &spec(&url, &schema),
        &["--readonly"],
        &[
            call(
                "memory.recall",
                json!({ "query": "zqro", "scope": "project:ro" }),
            ),
            call("memory.capture", json!({ "content": "must not land" })),
            call(
                "proposal.submit",
                json!({ "kind_type": "memory",
                        "payload": { "content": "must not land either", "tier": "semantic" } }),
            ),
            call("knowledge.recall", json!({ "query": "anything" })),
        ],
    );
    let hits = s.tool(0).expect("read-only recall").to_string();
    assert!(hits.contains("posts at midnight"), "{hits}");
    s.tool(1).expect_err("memory.capture is refused read-only");
    s.tool(2)
        .expect_err("proposal.submit cannot write a read-only Postgres store");
    s.tool(3).expect("knowledge is served");
    assert_eq!(
        snapshot(&url, &schema),
        before,
        "the read-only server wrote"
    );
    assert_no_local_memory(home.path());

    // A stale schema is refused, and its recorded DDL version is left as it was.
    {
        let mut w = PostgresStore::open(&url, &schema).unwrap();
        w.meta_set("schema_ddl_sha1", "stale").unwrap();
    }
    let stale = session(
        home.path(),
        &spec(&url, &schema),
        &["--readonly"],
        &[
            call("memory.recall", json!({ "query": "zqro" })),
            call("knowledge.recall", json!({ "query": "anything" })),
        ],
    );
    let why = stale.tool(0).expect_err("a stale schema is refused");
    // The reason names the stale DDL, unless the spec's password also occurs in its text (CI's
    // is `wicked`, as in `wicked-estate stats`): `scrub_spec` then withholds the detail rather
    // than risk printing a credential.
    assert!(
        why.contains("DDL") || why.contains("error detail not shown"),
        "names the stale schema: {why}"
    );
    stale
        .tool(1)
        .expect("knowledge is served beside a refused memory store");
    let ro = PostgresStore::open_readonly(&url, &schema);
    let still = ro.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(still.contains("recorded: stale"), "no DDL ran: {still}");

    // A missing schema is refused and not created.
    let missing = fresh_schema("absent");
    let gone = session(
        home.path(),
        &spec(&url, &missing),
        &["--readonly"],
        &[call("memory.recall", json!({ "query": "zqro" }))],
    );
    gone.tool(0).expect_err("a missing schema is refused");
    assert!(
        !schema_exists(&url, missing.name()),
        "the read-only server created the schema {}",
        missing.name()
    );
    assert!(
        PostgresStore::open_readonly(&url, &missing)
            .err()
            .unwrap()
            .to_string()
            .contains("holds no complete estate store")
    );
}

/// Whether `schema` exists in the database at `url` (`pg_namespace`), asked over a connection of
/// its own: absent and empty are told apart, which an open of the store cannot do.
fn schema_exists(url: &str, schema: &str) -> bool {
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    rt.block_on(async {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(url)
            .await
            .expect("connect");
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_namespace WHERE nspname = $1")
            .bind(schema)
            .fetch_one(&pool)
            .await
            .expect("pg_namespace");
        pool.close().await;
        n > 0
    })
}

/// C9: memory on the team Postgres store, knowledge in a local file. Approving a knowledge
/// proposal is refused with both stores and the fix named, the proposal stays pending, and the
/// local knowledge store gets nothing (it would hold knowledge no other host has).
#[test]
fn a_knowledge_approval_is_refused_when_memory_is_shared_and_knowledge_is_local() {
    let Some(url) = team_url("mixed") else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let mem = spec(&url, &fresh_schema("mixed"));
    let submitted = session(
        home.path(),
        &mem,
        &[],
        &[call(
            "proposal.submit",
            json!({ "kind_type": "knowledge",
                    "payload": { "content": "zqrefunds over 500 need a manager",
                                 "source": "docs/refunds.md" } }),
        )],
    );
    let pid = submitted.tool(0).expect("submit")["id"]
        .as_str()
        .expect("proposal id")
        .to_string();
    let s = session(
        home.path(),
        &mem,
        &[],
        &[
            call("proposal.approve", json!({ "id": pid })),
            call(
                "proposal.list",
                json!({ "kind_type": "knowledge", "state": "pending" }),
            ),
            call("knowledge.recall", json!({ "query": "zqrefunds" })),
        ],
    );
    let why = s
        .tool(0)
        .expect_err("a knowledge approval on mixed stores must be refused");
    assert!(
        why.contains("shared Postgres")
            && why.contains("knowledge.db")
            && why.contains("WICKED_KNOWLEDGE_DB"),
        "names both stores and the fix: {why}"
    );
    let still = s.tool(1).expect("list").to_string();
    assert!(still.contains(&pid), "the proposal stays pending: {still}");
    let local = s.tool(2).expect("knowledge.recall").to_string();
    assert!(
        !local.contains("zqrefunds"),
        "the local knowledge store got the approval: {local}"
    );
}

/// C9 with #740: memory AND knowledge on the team Postgres store, the team-mode journey. Host A
/// files a knowledge proposal, host B approves it (promoted, not refused), and host A recalls
/// the approved knowledge from the shared knowledge store.
#[test]
fn a_knowledge_approval_applies_when_memory_and_knowledge_are_both_on_postgres() {
    let Some(url) = team_url("both_pg") else {
        return;
    };
    let mem = spec(&url, &fresh_schema("both_mem"));
    let know = spec(&url, &fresh_schema("both_know"));
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let submitted = session_on(
        a.path(),
        &mem,
        &know,
        &[],
        &[call(
            "proposal.submit",
            json!({ "kind_type": "knowledge",
                    "payload": { "content": "zqteam refunds over 500 need a manager",
                                 "source": "docs/refunds.md" } }),
        )],
    );
    let pid = submitted.tool(0).expect("submit")["id"]
        .as_str()
        .expect("proposal id")
        .to_string();
    let approved = session_on(
        b.path(),
        &mem,
        &know,
        &[],
        &[call("proposal.approve", json!({ "id": pid }))],
    );
    let outcome = approved
        .tool(0)
        .expect("host B approves a knowledge proposal on shared stores")
        .to_string();
    assert!(outcome.contains("promoted"), "promoted: {outcome}");
    let recalled = session_on(
        a.path(),
        &mem,
        &know,
        &[],
        &[call(
            "knowledge.recall",
            json!({ "query": "zqteam refunds" }),
        )],
    );
    let found = recalled.tool(0).expect("knowledge.recall").to_string();
    assert!(
        found.contains("zqteam refunds over 500"),
        "host A recalls the knowledge host B approved: {found}"
    );
    assert_no_local_memory(a.path());
    assert_no_local_memory(b.path());
}
