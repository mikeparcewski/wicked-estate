//! wicked-estate#725: how the MCP server selects its graph store.
//!
//! The team store is `WICKED_STORE_URL` when it names Postgres; estate reads no `WICKED_RUNTIME`
//! (operator ruling D-6: that is wicked-crew's auth setting). A team store URL that is used must
//! name its schema, or the server refuses to start before any connection. A usable team store URL
//! is the graph spec, and a graph that does not open (here: a host that does not resolve) is
//! served as refused: every graph tool answers with the reason, never "nothing found" from an
//! empty stand-in (wicked-estate#491), and the URL's credential reaches no surface. A local `--db`
//! (the bundled plugin always passes one) or `WICKED_ESTATE_DB` outranks the team store: the
//! server then serves that local store, and it must say so on stderr, in the `initialize`
//! instructions and in the `tools/list` `_meta`, never silently. These drive the REAL binary.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use wicked_estate_core::{GraphWrite, Language, Location, Node, NodeKind, Span, SymbolId};
use wicked_estate_store::SqliteStore;

// ggignore: made-up test credentials; the server must never print them.
const TEAM_URL: &str =
    "postgres://wicked:t3am-s3cret@pg.invalid:5432/estate?schema=estate_graph__t_1a2b3c4d";
const BARE_URL: &str = "postgres://wicked:t3am-s3cret@pg.invalid:5432/estate";
const SECRET: &str = "t3am-s3cret";

/// The server with every domain store in `home` and `env` applied.
fn command(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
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
    cmd
}

/// A server that must refuse to start: its exit status and stderr.
fn refused(home: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String) {
    let out: Output = command(home, args, env)
        .stdin(Stdio::null())
        .output()
        .expect("run wicked-estate-mcp");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A server that starts: the `initialize` and `tools/list` responses, the payload of one
/// `SearchEntity` call (`Null` when the call was refused), the raw call response, and everything
/// it wrote to stderr.
struct Served {
    initialize: Value,
    tools_list: Value,
    search: Value,
    call: Value,
    stderr: String,
}

fn served(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Served {
    let mut child = command(home, args, env)
        .spawn()
        .expect("spawn wicked-estate-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut request = |id: i64, method: &str, params: Value| -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "server closed stdout"
        );
        serde_json::from_str(line.trim()).unwrap()
    };
    let initialize = request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "team-runtime-startup-test", "version": "0" }
        }),
    );
    let tools_list = request(2, "tools/list", json!({}));
    let call = request(
        3,
        "tools/call",
        json!({ "name": "SearchEntity", "arguments": { "name": "create_order" } }),
    );
    let search = call["result"]["content"][0]["text"]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null);
    drop(request);
    drop(stdin);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    child.wait().ok();
    Served {
        initialize,
        tools_list,
        search,
        call,
        stderr,
    }
}

/// A local graph holding one function, `create_order`.
fn seed(db: &Path) {
    let mut store = SqliteStore::open(db).unwrap();
    store.begin_batch().unwrap();
    store
        .upsert_nodes(&[Node::new(
            SymbolId("rust . . . src/lib.rs/create_order().".into()),
            NodeKind::Function,
            "create_order",
            Language::new("rust"),
            Location::new("src/lib.rs", Span::ZERO),
        )])
        .unwrap();
    store.commit_batch().unwrap();
}

#[test]
fn a_team_store_url_that_cannot_be_used_refuses_to_start_before_connecting() {
    let home = tempfile::tempdir().unwrap();
    let upper = TEAM_URL.replacen("postgres", "POSTGRES", 1);
    for (url, why) in [(BARE_URL, "?schema=<name>"), (upper.as_str(), "lowercase")] {
        let (code, stderr) = refused(home.path(), &[], &[("WICKED_STORE_URL", url)]);
        assert_ne!(
            code, 0,
            "started on a team store URL with no {why}: {stderr}"
        );
        assert!(
            stderr.contains("WICKED_STORE_URL") && stderr.contains(why),
            "{stderr}"
        );
        assert!(
            !stderr.contains(SECRET) && !stderr.contains("pg.invalid"),
            "the store URL reached stderr: {stderr}"
        );
    }
    assert!(
        !home.path().join(".wicked-estate").exists(),
        "a refused server created the local default graph"
    );
}

/// A graph the server cannot open is refused on every surface, never served empty, and the spec's
/// credential reaches none of them.
fn assert_graph_refused(s: &Served, why: &str) {
    assert_eq!(
        s.tools_list["result"]["_meta"]["wicked-estate/graph"]["available"],
        json!(false),
        "{why}: {}",
        s.tools_list
    );
    assert!(
        s.initialize["result"]["instructions"]
            .as_str()
            .unwrap_or_default()
            .contains("REFUSED"),
        "{why}: {}",
        s.initialize
    );
    let refused = s.call.to_string();
    assert!(
        s.call["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("refused"),
        "{why}: answered instead of refused: {refused}"
    );
    assert_eq!(s.search, Value::Null, "{why}: {}", s.search);
    let text = all_text(s);
    assert!(
        !text.contains(SECRET) && !text.contains("pg.invalid"),
        "{why}: the store URL leaked: {text}"
    );
}

#[test]
fn a_team_store_url_is_the_graph_and_never_falls_back_to_local() {
    // No WICKED_RUNTIME: the team store URL alone selects the shared graph. pg.invalid does not
    // resolve, so the graph is refused with its reason on every surface, never served empty and
    // never replaced by the local default graph.
    let home = tempfile::tempdir().unwrap();
    let s = served(home.path(), &[], &[("WICKED_STORE_URL", TEAM_URL)]);
    assert_graph_refused(&s, "team URL");
    assert!(s.stderr.contains("graph unavailable"), "{}", s.stderr);
    assert!(!all_text(&s).contains("WICKED_RUNTIME"), "{}", s.stderr);
    assert!(
        !home.path().join(".wicked-estate").exists(),
        "a refused team store fell back to the local default graph"
    );
}

/// crew (`estateChildEnv`) and garden (`child_env`) hand a Postgres graph to estate as
/// WICKED_STORE_URL plus an IDENTICAL WICKED_ESTATE_DB. That pin names the team store itself: no
/// warning, no refusal of the pin, and never the local default graph.
#[test]
fn crews_identical_postgres_pin_selects_the_team_store_without_a_warning() {
    // pg.invalid does not resolve, so the team graph is refused for that reason, never the pin.
    let home = tempfile::tempdir().unwrap();
    let padded = format!(" {TEAM_URL}\n");
    for estate_db in [TEAM_URL, padded.as_str()] {
        let s = served(
            home.path(),
            &[],
            &[
                ("WICKED_STORE_URL", TEAM_URL),
                ("WICKED_ESTATE_DB", estate_db),
            ],
        );
        assert_graph_refused(&s, "crew pin");
        assert!(!s.stderr.contains("WARNING"), "{}", s.stderr);
        assert!(!s.stderr.contains("lowercase"), "{}", s.stderr);
        assert!(
            s.tools_list["result"]["_meta"]
                .get("wicked-estate/store")
                .is_none(),
            "{}",
            s.tools_list
        );
    }
    assert!(
        !home.path().join(".wicked-estate").exists(),
        "the team store fell back to the local default graph"
    );
}

/// The same hand-off against a live Postgres (`TEST_POSTGRES_URL`, `--features postgres`; skips
/// otherwise): the server serves the team graph, answers a graph call, and warns about nothing.
#[cfg(feature = "postgres")]
#[test]
fn crews_identical_postgres_pin_is_served_from_a_live_postgres() {
    let Ok(base) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("team_runtime_startup: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let sep = if base.contains('?') { '&' } else { '?' };
    let url = format!(
        "{base}{sep}schema=estate_graph__e2_crew_pin_{}",
        std::process::id()
    );
    let home = tempfile::tempdir().unwrap();
    let padded = format!(" {url}\n");
    let s = served(
        home.path(),
        &[],
        &[("WICKED_STORE_URL", &url), ("WICKED_ESTATE_DB", &padded)],
    );
    assert!(
        s.call.get("error").is_none(),
        "graph call refused: {}",
        s.call
    );
    assert!(!s.stderr.contains("WARNING"), "{}", s.stderr);
    assert!(
        s.tools_list["result"]["_meta"]
            .get("wicked-estate/graph")
            .is_none(),
        "{}",
        s.tools_list
    );
    assert!(
        !home.path().join(".wicked-estate").exists(),
        "the team store fell back to the local default graph"
    );
}

/// wicked-estate#491 on the writable path: a SQLite graph the server cannot open (its directory
/// does not exist) is refused with the reason. Before, the server swapped in an empty in-memory
/// store and answered "not found".
#[test]
fn a_graph_that_cannot_open_is_refused_never_served_empty() {
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("no-such-dir").join("graph.db");
    let s = served(home.path(), &["--db", graph.to_str().unwrap()], &[]);
    assert_graph_refused(&s, "unopenable SQLite graph");
    assert!(
        s.call.to_string().contains("could not be opened"),
        "{}",
        s.call
    );
    assert!(!graph.exists(), "the refused graph was created");
}

/// The text an agent and an operator can see: stderr, the `initialize` instructions and the
/// `tools/list` `_meta` notice.
fn assert_warns_local(s: &Served, graph: &Path, source: &str) {
    let graph = graph.to_str().unwrap();
    assert!(
        s.stderr.contains("WICKED_STORE_URL")
            && s.stderr.contains(source)
            && s.stderr.contains(graph),
        "no team-store warning on stderr: {}",
        s.stderr
    );
    assert_eq!(
        s.stderr.matches("[wicked-estate] WARNING:").count(),
        1,
        "{}",
        s.stderr
    );
    let instructions = s.initialize["result"]["instructions"]
        .as_str()
        .unwrap_or_default();
    assert!(
        instructions.contains("WICKED_STORE_URL") && instructions.contains(graph),
        "no team-store warning in initialize instructions: {}",
        s.initialize
    );
    let meta = &s.tools_list["result"]["_meta"]["wicked-estate/store"];
    for key in ["warning", "notice"] {
        assert!(
            meta[key]
                .as_str()
                .unwrap_or_default()
                .contains("NOT the shared team store"),
            "{key}: {}",
            s.tools_list
        );
    }
    for text in [s.stderr.as_str(), instructions, &s.tools_list.to_string()] {
        assert!(!text.contains("WICKED_RUNTIME"), "{text}");
        assert!(
            !text.contains(SECRET),
            "the store URL credential leaked: {text}"
        );
        assert!(!text.contains("pg.invalid"), "the store URL leaked: {text}");
    }
}

/// What the server says about a set WICKED_STORE_URL that does not name Postgres.
const IGNORED_URL: &str = "WICKED_STORE_URL is set but is not a postgres:// URL; it is ignored \
                           and the local store is used";

/// A local graph served beside a WICKED_STORE_URL that does not name Postgres: answered, and the
/// warning is on stderr (once), in the `initialize` instructions and in the `tools/list` `_meta`,
/// with no part of the value anywhere.
fn assert_warns_ignored_url(s: &Served, why: &str) {
    assert_eq!(s.search["resolved"], json!(true), "{why}: {}", s.search);
    assert!(s.stderr.contains(IGNORED_URL), "{why}: {}", s.stderr);
    assert_eq!(
        s.stderr.matches("[wicked-estate] WARNING:").count(),
        1,
        "{why}: {}",
        s.stderr
    );
    assert!(
        s.initialize["result"]["instructions"]
            .as_str()
            .unwrap_or_default()
            .contains(IGNORED_URL),
        "{why}: {}",
        s.initialize
    );
    let meta = &s.tools_list["result"]["_meta"]["wicked-estate/store"];
    assert!(
        meta["warning"]
            .as_str()
            .unwrap_or_default()
            .contains(IGNORED_URL),
        "{why}: {}",
        s.tools_list
    );
    let text = all_text(s);
    assert!(
        !text.contains(SECRET) && !text.contains("pg.invalid") && !text.contains("@h/d"),
        "{why}: the store URL leaked: {text}"
    );
}

/// A served graph with no store warning on any surface.
fn assert_no_store_warning(s: &Served, why: &str) {
    assert_eq!(s.search["resolved"], json!(true), "{why}: {}", s.search);
    assert!(!s.stderr.contains("WARNING"), "{why}: {}", s.stderr);
    assert!(!s.stderr.contains("WICKED_RUNTIME"), "{why}: {}", s.stderr);
    assert!(
        s.initialize["result"].get("instructions").is_none(),
        "{why}: {}",
        s.initialize
    );
    assert!(
        s.tools_list["result"]["_meta"]
            .get("wicked-estate/store")
            .is_none(),
        "{why}: {}",
        s.tools_list
    );
}

#[test]
fn an_explicit_db_under_a_team_store_url_serves_the_local_store_and_warns() {
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("graph.db");
    seed(&graph);
    let s = served(
        home.path(),
        &["--db", graph.to_str().unwrap()],
        &[("WICKED_STORE_URL", TEAM_URL)],
    );
    // The explicit store is honored: the local graph answers.
    assert_eq!(s.search["resolved"], json!(true), "{}", s.search);
    assert_warns_local(&s, &graph, "--db");
}

#[test]
fn a_local_wicked_estate_db_under_a_team_store_url_serves_it_and_warns() {
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("graph.db");
    seed(&graph);
    let s = served(
        home.path(),
        &[],
        &[
            ("WICKED_ESTATE_DB", graph.to_str().unwrap()),
            ("WICKED_STORE_URL", TEAM_URL),
        ],
    );
    assert_eq!(s.search["resolved"], json!(true), "{}", s.search);
    assert_warns_local(&s, &graph, "WICKED_ESTATE_DB");
}

#[test]
fn wicked_runtime_selects_no_store() {
    // crew sets WICKED_RUNTIME=team for its own auth mode and spawns this server with --db, with
    // WICKED_ESTATE_DB, or with neither (the default graph): estate ignores the value, whatever
    // it holds.
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("graph.db");
    seed(&graph);
    std::fs::create_dir(home.path().join(".wicked-estate")).unwrap();
    seed(&home.path().join(".wicked-estate/graph.db"));
    let graph = graph.to_str().unwrap();
    for value in ["team", "local", "prod", TEAM_URL] {
        let s = served(home.path(), &["--db", graph], &[("WICKED_RUNTIME", value)]);
        assert_no_store_warning(&s, &format!("--db, WICKED_RUNTIME={value}"));
        let s = served(
            home.path(),
            &[],
            &[("WICKED_RUNTIME", value), ("WICKED_ESTATE_DB", graph)],
        );
        assert_no_store_warning(&s, &format!("WICKED_ESTATE_DB, WICKED_RUNTIME={value}"));
        let s = served(home.path(), &[], &[("WICKED_RUNTIME", value)]);
        assert_no_store_warning(&s, &format!("default graph, WICKED_RUNTIME={value}"));
        assert!(!all_text(&s).contains(SECRET), "{}", all_text(&s));
    }
}

#[test]
fn wicked_runtime_never_silences_the_team_store() {
    // Before D-6, WICKED_RUNTIME=local made a set WICKED_STORE_URL inert. Now no value does: the
    // team store is still selected (here refused for its missing schema), and a local pin over it
    // still warns.
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("graph.db");
    seed(&graph);
    for value in ["local", "team", "prod"] {
        let (code, stderr) = refused(
            home.path(),
            &[],
            &[("WICKED_RUNTIME", value), ("WICKED_STORE_URL", BARE_URL)],
        );
        assert_ne!(code, 0, "{value}: {stderr}");
        assert!(stderr.contains("WICKED_STORE_URL"), "{value}: {stderr}");
        let s = served(
            home.path(),
            &["--db", graph.to_str().unwrap()],
            &[("WICKED_RUNTIME", value), ("WICKED_STORE_URL", TEAM_URL)],
        );
        assert_eq!(s.search["resolved"], json!(true), "{}", s.search);
        assert_warns_local(&s, &graph, "--db");
    }
}

/// Every surface a started server writes: stderr, `initialize`, `tools/list`, one tool call.
fn all_text(s: &Served) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}",
        s.stderr, s.initialize, s.tools_list, s.search, s.call
    )
}

#[test]
fn a_credential_never_reaches_any_surface() {
    let home = tempfile::tempdir().unwrap();
    // A postgres --db that cannot open is refused without echoing it (one without a schema
    // before any connection).
    for url in [TEAM_URL, BARE_URL] {
        let s = served(home.path(), &["--db", url], &[]);
        assert_graph_refused(&s, "postgres --db");
    }
    let graph = home.path().join("graph.db");
    seed(&graph);
    // A store URL that does not name Postgres is not a team store: the local graph is served
    // (from --db, WICKED_ESTATE_DB or the default graph) with a warning, never silently, and the
    // value is never echoed.
    std::fs::create_dir(home.path().join(".wicked-estate")).unwrap();
    seed(&home.path().join(".wicked-estate/graph.db"));
    for url in [
        "postgress://wicked:t3am-s3cret@pg.invalid/estate?schema=estate_graph",
        "mysql://u:t3am-s3cret@h/d",
    ] {
        let not_pg = ("WICKED_STORE_URL", url);
        for (args, env) in [
            (vec!["--db", graph.to_str().unwrap()], vec![not_pg]),
            (
                vec![],
                vec![not_pg, ("WICKED_ESTATE_DB", graph.to_str().unwrap())],
            ),
            (vec![], vec![not_pg]),
        ] {
            let s = served(home.path(), &args, &env);
            assert_warns_ignored_url(&s, &format!("{url}, {args:?}"));
        }
    }
    // A Postgres pin with an uppercase scheme is refused naming the pin, not opened as a path.
    let upper = TEAM_URL.replacen("postgres", "POSTGRES", 1);
    for (args, env, source) in [
        (vec!["--db", upper.as_str()], vec![], "--db"),
        (
            vec![],
            vec![("WICKED_ESTATE_DB", upper.as_str())],
            "WICKED_ESTATE_DB",
        ),
    ] {
        let (code, stderr) = refused(home.path(), &args, &env);
        assert_ne!(code, 0, "{source}: {stderr}");
        assert!(
            stderr.contains(source) && stderr.contains("lowercase"),
            "{source}: {stderr}"
        );
        assert!(
            !stderr.contains(SECRET) && !stderr.contains("pg.invalid"),
            "{stderr}"
        );
    }
    // A domain store spec that cannot open: its reason rides initialize and tools/list, and
    // SQLite's open error (which names the path it tried, `sqlite://` dropped) is scrubbed.
    for spec in ["mysql://u:t3am-s3cret@h/d", "sqlite://u:t3am-s3cret@h/d"] {
        let s = served(
            home.path(),
            &["--db", graph.to_str().unwrap()],
            &[("WICKED_MEMORY_DB", spec)],
        );
        let text = all_text(&s);
        assert!(
            text.contains("memory store unavailable"),
            "{spec}: the open did not fail, so the check is vacuous: {text}"
        );
        assert!(!text.contains(SECRET), "{spec}: {text}");
    }
}

#[test]
fn no_team_store_and_an_explicit_db_does_not_warn() {
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("graph.db");
    seed(&graph);
    let s = served(home.path(), &["--db", graph.to_str().unwrap()], &[]);
    assert_no_store_warning(&s, "no team store");
    // D-5: the served SQLite graph names its search.
    assert_eq!(
        s.tools_list["result"]["_meta"]["wicked-estate/search"],
        json!({"mode": "fts5"}),
        "{}",
        s.tools_list
    );
}
