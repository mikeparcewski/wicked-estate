//! wicked-estate#725: how the MCP server starts under `WICKED_RUNTIME=team`.
//!
//! A team profile with no store URL is refused at startup. A team store URL is the graph spec, and
//! a graph that does not open (here: a URL without `?schema=`, refused before any connection) is
//! served as refused: every graph tool answers with the reason, never "nothing found" from an empty
//! stand-in (wicked-estate#491), and the URL's credential reaches no surface. An explicit `--db`
//! outranks the profile (the bundled plugin always passes one): the server then serves that local
//! store, and it must say so on stderr, in the `initialize` instructions and in the `tools/list`
//! `_meta`, never silently. These drive the REAL binary.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use wicked_estate_core::{GraphWrite, Language, Location, Node, NodeKind, Span, SymbolId};
use wicked_estate_store::SqliteStore;

// ggignore: a made-up test credential; the server must never print it.
const TEAM_URL: &str = "postgres://wicked:t3am-s3cret@pg.invalid:5432/estate";
const SECRET: &str = "t3am-s3cret";

/// The server with every domain store in `home` and the team profile `env` applied.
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
fn team_without_a_store_url_refuses_to_start() {
    let home = tempfile::tempdir().unwrap();
    let (code, stderr) = refused(home.path(), &[], &[("WICKED_RUNTIME", "team")]);
    assert_ne!(code, 0, "started under team with no store URL: {stderr}");
    assert!(stderr.contains("WICKED_STORE_URL"), "{stderr}");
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
fn team_with_a_store_url_that_cannot_open_refuses_the_graph_and_keeps_the_credential_out() {
    let home = tempfile::tempdir().unwrap();
    // TEAM_URL names no `?schema=`: the open is refused before any connection is made.
    let s = served(
        home.path(),
        &[],
        &[("WICKED_RUNTIME", "team"), ("WICKED_STORE_URL", TEAM_URL)],
    );
    assert_graph_refused(&s, "team URL");
    assert!(s.stderr.contains("graph unavailable"), "{}", s.stderr);
    // The profile outranks an ambient WICKED_ESTATE_DB: the local graph is not served instead.
    let ambient = home.path().join("ambient.db");
    seed(&ambient);
    let s = served(
        home.path(),
        &[],
        &[
            ("WICKED_RUNTIME", "team"),
            ("WICKED_STORE_URL", TEAM_URL),
            ("WICKED_ESTATE_DB", ambient.to_str().unwrap()),
        ],
    );
    assert_graph_refused(&s, "team URL over an ambient local graph");
    assert!(
        !home.path().join(".wicked-estate").exists(),
        "a refused team graph created the local default graph"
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
fn assert_warns_local(s: &Served, graph: &Path) {
    let graph = graph.to_str().unwrap();
    assert!(
        s.stderr.contains("WICKED_RUNTIME=team") && s.stderr.contains(graph),
        "no team-profile warning on stderr: {}",
        s.stderr
    );
    let instructions = s.initialize["result"]["instructions"]
        .as_str()
        .unwrap_or_default();
    assert!(
        instructions.contains("WICKED_RUNTIME=team") && instructions.contains(graph),
        "no team-profile warning in initialize instructions: {}",
        s.initialize
    );
    let meta = &s.tools_list["result"]["_meta"]["wicked-estate/store"];
    assert_eq!(meta["profile_overridden"], json!(true), "{}", s.tools_list);
    assert!(
        meta["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("NOT the shared team store"),
        "{}",
        s.tools_list
    );
    assert!(
        meta["notice"]
            .as_str()
            .unwrap_or_default()
            .contains("NOT the shared team store"),
        "{}",
        s.tools_list
    );
    for text in [s.stderr.as_str(), instructions, &s.tools_list.to_string()] {
        assert!(
            !text.contains(SECRET),
            "the store URL credential leaked: {text}"
        );
        assert!(!text.contains("pg.invalid"), "the store URL leaked: {text}");
    }
}

#[test]
fn team_with_a_store_url_and_an_explicit_db_serves_the_local_store_and_warns() {
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("graph.db");
    seed(&graph);
    let s = served(
        home.path(),
        &["--db", graph.to_str().unwrap()],
        &[("WICKED_RUNTIME", "team"), ("WICKED_STORE_URL", TEAM_URL)],
    );
    // The explicit store is honored: the local graph answers.
    assert_eq!(s.search["resolved"], json!(true), "{}", s.search);
    assert_warns_local(&s, &graph);
}

#[test]
fn team_without_a_store_url_and_an_explicit_db_serves_the_local_store_and_warns() {
    // crew sets WICKED_RUNTIME=team for its auth mode and spawns this server with --db: that
    // launch keeps working, and says there is no team store.
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("graph.db");
    seed(&graph);
    let s = served(
        home.path(),
        &["--db", graph.to_str().unwrap()],
        &[("WICKED_RUNTIME", "team")],
    );
    assert_eq!(s.search["resolved"], json!(true), "{}", s.search);
    assert!(s.stderr.contains("no team store to serve"), "{}", s.stderr);
    assert!(
        s.initialize["result"]["instructions"]
            .as_str()
            .unwrap_or_default()
            .contains("no team store to serve"),
        "{}",
        s.initialize
    );
    let meta = &s.tools_list["result"]["_meta"]["wicked-estate/store"];
    assert_eq!(meta["profile_overridden"], json!(true), "{}", s.tools_list);
}

#[test]
fn an_unrecognized_profile_refuses_without_db_and_warns_with_it() {
    let home = tempfile::tempdir().unwrap();
    let (code, stderr) = refused(home.path(), &[], &[("WICKED_RUNTIME", "prod")]);
    assert_ne!(code, 0, "started under WICKED_RUNTIME=prod: {stderr}");
    assert!(stderr.contains("'prod'"), "{stderr}");
    // main served --db under any profile value; that stays, and is reported.
    let graph = home.path().join("graph.db");
    seed(&graph);
    let s = served(
        home.path(),
        &["--db", graph.to_str().unwrap()],
        &[("WICKED_RUNTIME", "prod")],
    );
    assert_eq!(s.search["resolved"], json!(true), "{}", s.search);
    let instructions = s.initialize["result"]["instructions"]
        .as_str()
        .unwrap_or_default();
    assert!(instructions.contains("'prod'"), "{}", s.initialize);
    let meta = &s.tools_list["result"]["_meta"]["wicked-estate/store"];
    assert_eq!(meta["profile_overridden"], json!(true), "{}", s.tools_list);
    assert_eq!(
        s.stderr.matches("[wicked-estate] WARNING:").count(),
        1,
        "{}",
        s.stderr
    );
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
    // A postgres --db that cannot open is refused without echoing it.
    let s = served(home.path(), &["--db", TEAM_URL], &[]);
    assert_graph_refused(&s, "postgres --db");
    // A non-postgres team URL is refused without echoing it.
    let (code, stderr) = refused(
        home.path(),
        &[],
        &[
            ("WICKED_RUNTIME", "team"),
            ("WICKED_STORE_URL", "mysql://u:t3am-s3cret@h/d"),
        ],
    );
    assert_ne!(code, 0, "{stderr}");
    assert!(!stderr.contains(SECRET), "{stderr}");
    // A URL pasted into WICKED_RUNTIME, with and without --db.
    let (code, stderr) = refused(home.path(), &[], &[("WICKED_RUNTIME", TEAM_URL)]);
    assert_ne!(code, 0, "{stderr}");
    assert!(
        !stderr.contains(SECRET) && !stderr.contains("pg.invalid"),
        "{stderr}"
    );
    let graph = home.path().join("graph.db");
    seed(&graph);
    let s = served(
        home.path(),
        &["--db", graph.to_str().unwrap()],
        &[("WICKED_RUNTIME", TEAM_URL)],
    );
    let text = all_text(&s);
    assert!(
        !text.contains(SECRET) && !text.contains("pg.invalid"),
        "{text}"
    );
    assert_eq!(
        s.tools_list["result"]["_meta"]["wicked-estate/store"]["profile_overridden"],
        json!(true),
        "{}",
        s.tools_list
    );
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
fn local_with_an_explicit_db_does_not_warn() {
    let home = tempfile::tempdir().unwrap();
    let graph = home.path().join("graph.db");
    seed(&graph);
    let s = served(
        home.path(),
        &["--db", graph.to_str().unwrap()],
        &[("WICKED_STORE_URL", TEAM_URL)],
    );
    assert_eq!(s.search["resolved"], json!(true), "{}", s.search);
    assert!(!s.stderr.contains("WICKED_RUNTIME"), "{}", s.stderr);
    // D-5: the served SQLite graph names its search.
    assert_eq!(
        s.tools_list["result"]["_meta"]["wicked-estate/search"],
        json!({"mode": "fts5"}),
        "{}",
        s.tools_list
    );
    assert!(
        s.initialize["result"].get("instructions").is_none(),
        "{}",
        s.initialize
    );
    assert!(
        s.tools_list["result"]["_meta"]
            .get("wicked-estate/store")
            .is_none(),
        "{}",
        s.tools_list
    );
}
