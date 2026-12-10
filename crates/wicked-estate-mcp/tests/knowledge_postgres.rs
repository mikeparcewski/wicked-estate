//! C7: the MCP server's knowledge store on a shared Postgres (`WICKED_KNOWLEDGE_DB` =
//! `postgres://…?schema=<name>`). These drive the REAL binary.
//!
//! - With the `postgres` feature and `TEST_POSTGRES_URL` (the `postgres-mcp` CI job): two server
//!   processes share one knowledge store, a `--readonly` server reads it, and no local knowledge
//!   file is created in place of it.
//! - A Postgres knowledge store that cannot open is reported on the wire and the knowledge tools
//!   are refused; the server never serves a local store in its place.
//! - Without the feature (the default `gate` build): a Postgres knowledge spec is refused naming
//!   the missing feature, never opened as a file path.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

// ggignore: a made-up test credential; the server must never print it.
const SECRET: &str = "kn0wl3dge-s3cret";

/// One server run: the responses to `requests` (after `initialize`), and its stderr.
struct Run {
    responses: Vec<Value>,
    stderr: String,
}

/// Run the server with every other store in `home` and the knowledge store at `knowledge`.
fn run(home: &Path, knowledge: &str, args: &[&str], requests: &[Value]) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wicked-estate-mcp"))
        .args(args)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("WICKED_HOME", home)
        .env("WICKED_ESTATE_DB", home.join("graph.db"))
        .env("WICKED_MEMORY_DB", home.join("memory.db"))
        .env("WICKED_KNOWLEDGE_DB", knowledge)
        .env("WICKED_XEDGE_DB", home.join("xedge.db"))
        .env_remove("WICKED_OTEL_ENDPOINT")
        .env_remove("WICKED_STORE_URL")
        .env_remove("WICKED_RUNTIME")
        .spawn()
        .expect("spawn wicked-estate-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut send = |req: &Value| -> Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "server closed stdout"
        );
        serde_json::from_str(line.trim()).unwrap()
    };
    send(&json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "knowledge-postgres-test", "version": "0" }
        }
    }));
    let responses = requests.iter().map(&mut send).collect();
    drop(send);
    drop(stdin);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    child.wait().ok();
    Run { responses, stderr }
}

fn tools_list() -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} })
}

fn call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

/// The names of the tools a `tools/list` response advertises.
fn tool_names(resp: &Value) -> Vec<String> {
    resp["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools: {resp}"))
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

/// The reason `tools/list` gives for the disabled domain tools (`None` when they are served).
fn domains_reason(resp: &Value) -> Option<String> {
    resp["result"]["_meta"]["wicked-estate/domains"]["reason"]
        .as_str()
        .map(str::to_string)
}

/// Assert the knowledge tools are refused with a reason holding `expect`, that no local
/// knowledge file was created in its place, and that nothing printed the credential.
fn assert_refused(home: &Path, run: &Run, expect: &str) {
    let list = &run.responses[0];
    assert!(
        !tool_names(list).iter().any(|n| n.starts_with("knowledge.")),
        "no knowledge tool is served from a store that did not open: {list}"
    );
    let reason = domains_reason(list).unwrap_or_else(|| panic!("no reason on the wire: {list}"));
    assert!(reason.contains(expect), "reason names {expect:?}: {reason}");
    let recall = run.responses[1].to_string();
    assert!(
        recall.contains("knowledge domain not available") && recall.contains(expect),
        "a knowledge call is refused with the reason: {recall}"
    );
    for out in [list.to_string(), recall, run.stderr.clone()] {
        assert!(!out.contains(SECRET), "the credential was printed: {out}");
    }
    let mut local: Vec<String> = std::fs::read_dir(home)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("knowledge") || n.starts_with("postgres"))
        .collect();
    local.sort();
    assert!(
        local.is_empty(),
        "no local store stands in for the Postgres one: {local:?}"
    );
}

/// The requests every refusal test sends: the tool list, then one knowledge call.
fn refusal_requests() -> Vec<Value> {
    vec![
        tools_list(),
        call(2, "knowledge.recall", json!({ "query": "anything" })),
    ]
}

#[cfg(not(feature = "postgres"))]
#[test]
fn a_postgres_knowledge_spec_is_refused_without_the_postgres_feature() {
    let home = tempfile::tempdir().unwrap();
    let spec = format!("postgres://wicked:{SECRET}@127.0.0.1:1/estate?schema=estate_knowledge");
    let served = run(home.path(), &spec, &[], &refusal_requests());
    assert_refused(home.path(), &served, "the `postgres` feature");
}

#[cfg(feature = "postgres")]
#[test]
fn a_postgres_knowledge_store_that_cannot_open_is_reported_never_replaced() {
    // Nothing listens on port 1: the connect fails.
    let home = tempfile::tempdir().unwrap();
    let spec = format!("postgres://wicked:{SECRET}@127.0.0.1:1/estate?schema=estate_knowledge");
    let served = run(home.path(), &spec, &[], &refusal_requests());
    assert_refused(home.path(), &served, "knowledge store unavailable");
    // A spec without its schema is refused before any connect, naming the fix.
    let home = tempfile::tempdir().unwrap();
    let spec = format!("postgres://wicked:{SECRET}@127.0.0.1:1/estate");
    let served = run(home.path(), &spec, &[], &refusal_requests());
    assert_refused(home.path(), &served, "?schema=");
}

/// The knowledge store of a team: two server processes, each with its own home for the other
/// stores, share one Postgres knowledge schema; what one writes, the other recalls, and a
/// `--readonly` server reads it too. No local knowledge file is created.
#[cfg(feature = "postgres")]
#[test]
fn two_servers_share_one_postgres_knowledge_store() {
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("knowledge_postgres: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let tag = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sep = if url.contains('?') { '&' } else { '?' };
    let spec = format!("{url}{sep}schema=kmcp_{tag}");
    let word = format!("zqk{tag}");
    let content = format!("The {word} ledger settles every night.");

    // A --readonly server before any writer: the schema holds no store yet, so it is refused,
    // never created.
    let ro_home = tempfile::tempdir().unwrap();
    let before = run(
        ro_home.path(),
        &spec,
        &["--readonly"],
        &[
            tools_list(),
            call(2, "knowledge.recall", json!({ "query": word })),
        ],
    );
    assert!(
        domains_reason(&before.responses[0]).is_some_and(|r| r.contains("holds no complete")),
        "a read-only server refuses a schema with no store: {}",
        before.responses[0]
    );

    let writer_home = tempfile::tempdir().unwrap();
    let wrote = run(
        writer_home.path(),
        &spec,
        &[],
        &[
            tools_list(),
            call(
                2,
                "knowledge.write",
                json!({ "content": content, "class": "concept", "scope": "wiki:team" }),
            ),
        ],
    );
    assert!(
        tool_names(&wrote.responses[0]).contains(&"knowledge.write".to_string()),
        "the writer serves the knowledge tools: {}\nstderr: {}",
        wrote.responses[0],
        wrote.stderr
    );
    assert_eq!(
        wrote.responses[1]["result"]["isError"], false,
        "the write lands: {}",
        wrote.responses[1]
    );

    for (home, args) in [
        (tempfile::tempdir().unwrap(), &[][..]),
        (ro_home, &["--readonly"][..]),
    ] {
        let read = run(
            home.path(),
            &spec,
            args,
            &[call(
                1,
                "knowledge.recall",
                json!({ "query": word, "token_budget": 2000 }),
            )],
        );
        let text = read.responses[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no recall result ({args:?}): {}", read.responses[0]));
        assert!(
            text.contains("ledger settles every night"),
            "another server ({args:?}) recalls what the writer wrote: {text}"
        );
        let local: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("knowledge"))
            .collect();
        assert!(local.is_empty(), "no local knowledge file: {local:?}");
    }
    assert!(
        !writer_home.path().join("knowledge.db").exists(),
        "the writer kept no local knowledge file"
    );
}
