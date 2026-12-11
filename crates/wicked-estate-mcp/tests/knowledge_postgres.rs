//! C7: the MCP server's knowledge and cross-edge stores on a shared Postgres
//! (`WICKED_KNOWLEDGE_DB` / `WICKED_XEDGE_DB` = `postgres://…?schema=<name>`). These drive the
//! REAL binary.
//!
//! - With the `postgres` feature and `TEST_POSTGRES_URL` (the `postgres-mcp` CI job): two server
//!   processes share one knowledge store and one cross-edge store, a `--readonly` server reads
//!   both, and no local file is created in place of either.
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

/// Run the server with every other store in `home`, the knowledge store at `knowledge` and the
/// cross-edge store at `xedge` (`None`: a file in `home`).
fn run(
    home: &Path,
    knowledge: &str,
    xedge: Option<&str>,
    args: &[&str],
    requests: &[Value],
) -> Run {
    let xedge = xedge.map_or_else(|| home.join("xedge.db").into_os_string(), Into::into);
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
        .env("WICKED_XEDGE_DB", xedge)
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

/// A local code graph at `db` holding one function, `code`.
#[cfg(feature = "postgres")]
fn seed_graph(db: &Path, code: &str) {
    use wicked_estate_core::{GraphWrite, Language, Location, Node, NodeKind, Span, SymbolId};
    let mut store = wicked_estate_store::SqliteStore::open(db).unwrap();
    store.begin_batch().unwrap();
    store
        .upsert_nodes(&[Node::new(
            SymbolId(code.into()),
            NodeKind::Function,
            "settle",
            Language::new("rust"),
            Location::new("src/lib.rs", Span::ZERO),
        )])
        .unwrap();
    store.commit_batch().unwrap();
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

/// Assert the knowledge tools are refused with a reason holding `expect`, that no local file
/// was created in place of the Postgres store (`store`: `knowledge` or `xedge`), and that nothing
/// printed the credential.
fn assert_refused(home: &Path, run: &Run, store: &str, expect: &str) {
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
        .filter(|n| n.starts_with(store) || n.starts_with("postgres"))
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

/// Every knowledge open failure, the local engine's own included, is reported through one path:
/// named as the knowledge store's, with the spec scrubbed.
#[test]
fn a_knowledge_store_that_cannot_open_is_named_as_the_knowledge_store() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("knowledge-is-a-directory");
    std::fs::create_dir(&dir).unwrap();
    let served = run(
        home.path(),
        dir.to_str().unwrap(),
        None,
        &[],
        &refusal_requests(),
    );
    let reason = domains_reason(&served.responses[0])
        .unwrap_or_else(|| panic!("no reason on the wire: {}", served.responses[0]));
    assert!(
        reason.contains("knowledge store unavailable"),
        "the reason names the knowledge store: {reason}"
    );
    assert!(
        !tool_names(&served.responses[0])
            .iter()
            .any(|n| n.starts_with("knowledge.")),
        "no knowledge tool is served: {}",
        served.responses[0]
    );
}

#[cfg(not(feature = "postgres"))]
#[test]
fn a_postgres_knowledge_spec_is_refused_without_the_postgres_feature() {
    let home = tempfile::tempdir().unwrap();
    let spec = format!("postgres://wicked:{SECRET}@127.0.0.1:1/estate?schema=estate_knowledge");
    let served = run(home.path(), &spec, None, &[], &refusal_requests());
    assert_refused(home.path(), &served, "knowledge", "the `postgres` feature");
    // The cross-edge store too (opened first, so no domain store file is created either).
    let home = tempfile::tempdir().unwrap();
    let knowledge = home.path().join("knowledge.db");
    let xedge = format!("postgres://wicked:{SECRET}@127.0.0.1:1/estate?schema=estate_xedge");
    let served = run(
        home.path(),
        knowledge.to_str().unwrap(),
        Some(&xedge),
        &[],
        &refusal_requests(),
    );
    assert_refused(home.path(), &served, "xedge", "the `postgres` feature");
}

#[cfg(feature = "postgres")]
#[test]
fn a_postgres_knowledge_store_that_cannot_open_is_reported_never_replaced() {
    // Nothing listens on port 1: the connect fails.
    let home = tempfile::tempdir().unwrap();
    let spec = format!("postgres://wicked:{SECRET}@127.0.0.1:1/estate?schema=estate_knowledge");
    let served = run(home.path(), &spec, None, &[], &refusal_requests());
    assert_refused(
        home.path(),
        &served,
        "knowledge",
        "knowledge store unavailable",
    );
    // A spec without its schema is refused before any connect, naming the fix.
    let home = tempfile::tempdir().unwrap();
    let spec = format!("postgres://wicked:{SECRET}@127.0.0.1:1/estate");
    let served = run(home.path(), &spec, None, &[], &refusal_requests());
    assert_refused(home.path(), &served, "knowledge", "?schema=");
    // A Postgres cross-edge store that cannot open is reported the same way, never replaced by a
    // local xedge file.
    let home = tempfile::tempdir().unwrap();
    let knowledge = home.path().join("knowledge.db");
    let served = run(
        home.path(),
        knowledge.to_str().unwrap(),
        Some(&spec),
        &[],
        &refusal_requests(),
    );
    assert_refused(home.path(), &served, "xedge", "xedge store unavailable");
}

/// The knowledge store of a team: two server processes, each with its own home for the other
/// stores, share one Postgres knowledge schema and one Postgres cross-edge schema; what one
/// writes and links to code, the other recalls and follows from the code, and a `--readonly`
/// server does too. No local knowledge or cross-edge file is created.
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
    let xedge = format!("{url}{sep}schema=xmcp_{tag}");
    let code = format!("rust . . . src/lib.rs/settle_{tag}().");
    let word = format!("zqk{tag}");
    let content = format!("The {word} ledger settles every night.");

    // A --readonly server before any writer: the schemas hold no store yet, so it is refused,
    // never created (the cross-edge store opens first and names itself).
    let ro_home = tempfile::tempdir().unwrap();
    let before = run(
        ro_home.path(),
        &spec,
        Some(&xedge),
        &["--readonly"],
        &[
            tools_list(),
            call(2, "knowledge.recall", json!({ "query": word })),
        ],
    );
    assert!(
        domains_reason(&before.responses[0]).is_some_and(|r| r.contains("xedge (postgres)")),
        "a read-only server refuses a schema with no store: {}",
        before.responses[0]
    );

    // The writer's code graph holds the code symbol the knowledge is linked to (`relate_code`
    // links only symbols its graph knows).
    let writer_home = tempfile::tempdir().unwrap();
    seed_graph(&writer_home.path().join("graph.db"), &code);
    let wrote = run(
        writer_home.path(),
        &spec,
        Some(&xedge),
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

    // The write's symbol, then a cross-edge from it to a code symbol (the xedge store).
    let wrote_text = wrote.responses[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let kid = serde_json::from_str::<Value>(wrote_text).unwrap()["node_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the write names its node: {wrote_text}"))
        .to_string();
    let linked = run(
        writer_home.path(),
        &spec,
        Some(&xedge),
        &[],
        &[call(
            1,
            "knowledge.relate_code",
            json!({ "knowledge_id": kid, "code_ids": [code] }),
        )],
    );
    let count = linked.responses[0]["result"]["content"][0]["text"]
        .as_str()
        .and_then(|t| serde_json::from_str::<Value>(t).ok())
        .map(|v| v["xedge_count"].clone());
    assert_eq!(
        count,
        Some(json!(1)),
        "the cross-edge lands: {}",
        linked.responses[0]
    );

    // A --readonly server whose knowledge schema holds no store, beside a local cross-edge
    // store that opens: the knowledge store alone is refused, never created or replaced.
    let ro_missing = tempfile::tempdir().unwrap();
    let missing = run(
        ro_missing.path(),
        &format!("{url}{sep}schema=kmiss_{tag}"),
        None,
        &["--readonly"],
        &refusal_requests(),
    );
    assert_refused(
        ro_missing.path(),
        &missing,
        "knowledge",
        "knowledge store unavailable",
    );

    let ro_word = format!("zqr{tag}");
    for (home, args) in [
        (tempfile::tempdir().unwrap(), &[][..]),
        (ro_home, &["--readonly"][..]),
    ] {
        let read_only = !args.is_empty();
        let mut requests = vec![
            call(
                1,
                "knowledge.recall",
                json!({ "query": word, "token_budget": 2000 }),
            ),
            call(
                2,
                "knowledge.recall_about_code",
                json!({ "code_ids": [code] }),
            ),
        ];
        if read_only {
            requests.push(call(
                3,
                "knowledge.write",
                json!({ "content": format!("The {ro_word} note."), "class": "concept" }),
            ));
        }
        let read = run(home.path(), &spec, Some(&xedge), args, &requests);
        if read_only {
            let w = &read.responses[2];
            assert!(
                w.get("error").is_some() || w["result"]["isError"] == true,
                "a read-only server refuses a knowledge write: {w}"
            );
        }
        let text = read.responses[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no recall result ({args:?}): {}", read.responses[0]));
        assert!(
            text.contains("ledger settles every night"),
            "another server ({args:?}) recalls what the writer wrote: {text}"
        );
        let about = read.responses[1].to_string();
        assert!(
            about.contains("ledger settles every night"),
            "another server ({args:?}) follows the writer's cross-edge from the code: {about}"
        );
        let local: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("knowledge") || n.starts_with("xedge"))
            .collect();
        assert!(
            local.is_empty(),
            "no local knowledge or xedge file: {local:?}"
        );
    }
    for file in ["knowledge.db", "xedge.db"] {
        assert!(
            !writer_home.path().join(file).exists(),
            "the writer kept no local {file}"
        );
    }

    // The refused write left nothing in the shared store.
    let after = run(
        writer_home.path(),
        &spec,
        Some(&xedge),
        &[],
        &[call(
            1,
            "knowledge.recall",
            json!({ "query": ro_word, "token_budget": 2000 }),
        )],
    );
    let text = after.responses[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no recall result: {}", after.responses[0]));
    assert!(
        !text.contains(&ro_word),
        "the read-only server wrote nothing: {text}"
    );
}
