//! estate#595: a test build (`--features codegraph-fixture`) writes a `--codegraph` store from a
//! recorded codegraph database, through the real `index` route, so consumers' CI reads a store
//! shaped exactly as the import writes it. `WICKED_ESTATE_CODEGRAPH_RECORDED` names the SQL; the
//! run says so on stderr (`CODEGRAPH-FIXTURE:`). Release builds leave the hook out, and
//! `scripts/smoke-binary.py` checks the shipped binaries for it.
#![cfg(feature = "codegraph-fixture")]

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use wicked_estate_core::{Annotation, GraphRead, GraphWrite, NodeKind, SymbolId};
use wicked_estate_mcp::{McpContext, handle_request_unified};
use wicked_estate_store::SqliteStore;

const HELPER: &str = "ts-typescript . . . src/lib/util/helper().";
const GET: &str = "ts-typescript . . . src/svc/UserService#get().";
/// Minted by the import: estate's Java extractor has no node for a record.
const POINT: &str = "ts-java . . . src/p/Shapes/Shapes#Point#";

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codegraph")
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

fn run(tmp: &Path, args: &[&std::ffi::OsStr]) -> Output {
    run_recorded(tmp, args, &fixture_dir().join("codegraph-1.6.4.sql"))
}

fn run_recorded(tmp: &Path, args: &[&std::ffi::OsStr], recorded: &Path) -> Output {
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(tmp.join("no-plugins")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_wicked-estate"))
        .args(args)
        .env("WICKED_HOME", &home)
        // No ambient extraction plugin changes what the recorded facts map onto.
        .env("WICKED_ESTATE_PLUGINS", tmp.join("no-plugins"))
        .env_remove("WICKED_ESTATE_PLUGIN_OVERRIDE")
        .env("WICKED_ESTATE_CODEGRAPH_RECORDED", recorded)
        .env(
            "WICKED_ESTATE_EMIT_PROGRAM",
            "wicked-bus-absent-codegraph-recorded",
        )
        .env("WICKED_ESTATE_EMIT_DEADLETTER", tmp.join("emit.ndjson"))
        .env_remove("WICKED_ESTATE_DB")
        .env_remove("WICKED_STORE_URL")
        .env_remove("WICKED_RUNTIME")
        .env_remove("WICKED_OTEL_ENDPOINT")
        .output()
        .unwrap()
}

/// The fixture repo indexed with `--codegraph` and the recorded database: the store's path.
fn indexed(tmp: &Path) -> PathBuf {
    let repo = tmp.join("repo");
    copy(&fixture_dir().join("repo"), &repo);
    let db = tmp.join("g.db");
    // No bundle is read: the recorded database stands in for the run.
    let bundle = tmp.join("no-bundle");
    let out = run(
        tmp,
        &[
            "index".as_ref(),
            repo.as_os_str(),
            "--db".as_ref(),
            db.as_os_str(),
            "--codegraph".as_ref(),
            bundle.as_os_str(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "index failed: {stderr}");
    assert!(
        stderr.contains("CODEGRAPH-FIXTURE:"),
        "the run says its facts are recorded: {stderr}"
    );
    assert!(
        !stderr.contains("CODEGRAPH-FALLBACK"),
        "no fallback to estate's pipeline: {stderr}"
    );
    db
}

fn tool(store: &SqliteStore, name: &str, args: Value) -> String {
    let req = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": args },
    });
    let resp = handle_request_unified(store, &req, &McpContext::default(), None, None);
    assert_eq!(resp["result"]["isError"], json!(false), "{name}: {resp}");
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn a_test_build_writes_a_codegraph_store_from_recorded_sql() {
    let tmp = tempfile::tempdir().unwrap();
    let db = indexed(tmp.path());
    let store = SqliteStore::open(&db).unwrap();
    let bound = store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|e| e.resolved_by.starts_with("codegraph:"))
        .count();
    assert!(bound > 0, "the store holds codegraph-bound edges");
}

/// Estate's own readers on that store: blast-radius follows a codegraph-bound call, and
/// ContextBundle and FetchContent answer for a node only the import made.
#[test]
fn estate_readers_answer_on_the_recorded_codegraph_store() {
    let tmp = tempfile::tempdir().unwrap();
    let db = indexed(tmp.path());

    let out = run(
        tmp.path(),
        &[
            "blast-radius".as_ref(),
            "--id".as_ref(),
            HELPER.as_ref(),
            "--json".as_ref(),
            "--db".as_ref(),
            db.as_os_str(),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let dependents: Vec<&str> = doc["dependents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert!(dependents.contains(&GET), "helper <- get: {doc}");

    let store = SqliteStore::open(&db).unwrap();
    assert!(
        store
            .get_node(&wicked_estate_core::SymbolId(POINT.into()))
            .unwrap()
            .is_some(),
        "the import minted Point"
    );
    let bundle = tool(&store, "ContextBundle", json!({ "symbol": POINT }));
    assert!(
        bundle.contains(POINT),
        "ContextBundle seeds on Point: {bundle}"
    );
    // The node, with no error, and its source: a minted node has a byte span (estate#590).
    let content: Value =
        serde_json::from_str(&tool(&store, "FetchContent", json!({ "symbol": POINT }))).unwrap();
    assert_eq!(content["found"], json!(true), "{content}");
    assert_eq!(content["symbol"], json!(POINT), "{content}");
    assert_eq!(content["name"], json!("Point"), "{content}");
    assert_eq!(
        content["source"],
        json!("record Point(int a) { int g() { return a; } }"),
        "{content}"
    );
}

/// Repeated recorded definitions are deliberately moved: an old ordinal cannot identify
/// which occurrence survived by name alone. The CLI must explain recovery and keep indexing.
#[test]
fn moved_repeated_legacy_ordinal_warns_without_transferring_claims_or_holding_family_707() {
    const SUM: &str = include_str!("fixtures/codegraph/coverage/repo/src/js/sum.js");
    const MAIN: &str = include_str!("fixtures/codegraph/coverage/repo/src/js/main.js");
    const SQL: &str = include_str!("fixtures/codegraph/js-family/copies-64/codegraph-input.sql");
    const JS: &str = "src/js/sum.js";
    const TYPED: &str = "retain this ambiguous legacy annotation without printing it";

    // Include a whole-function-block shift: the old site then contains a different
    // identical occurrence, so matching only its line and body would transfer claims.
    for (legacy_ordinal, offsets) in [
        (1usize, [1, 2]),
        (2, [SUM.lines().count(), SUM.lines().count() + 1]),
    ] {
        let old_id = format!("ts-javascript . . . src/js/sum/total(+{legacy_ordinal}).");

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("src/js")).unwrap();
        let repeated = SUM.repeat(64);
        std::fs::write(repo.join(JS), &repeated).unwrap();
        std::fs::write(repo.join("src/js/main.js"), MAIN).unwrap();
        let db = tmp.path().join("graph.db");
        let recorded = tmp.path().join("recorded.sql");
        std::fs::write(&recorded, SQL).unwrap();
        let bundle = tmp.path().join("no-bundle");
        let index = || {
            let out = run_recorded(
                tmp.path(),
                &[
                    "index".as_ref(),
                    repo.as_os_str(),
                    "--db".as_ref(),
                    db.as_os_str(),
                    "--codegraph".as_ref(),
                    bundle.as_os_str(),
                    "--codegraph-languages".as_ref(),
                    "javascript".as_ref(),
                ],
                &recorded,
            );
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(out.status.success(), "index failed: {stderr}");
            assert!(stderr.contains("CODEGRAPH-FIXTURE:"), "{stderr}");
            assert!(!stderr.contains("CODEGRAPH-FALLBACK"), "{stderr}");
            stderr
        };

        // There is no .cjs sibling yet. The real native writer keeps one bare definition,
        // and the real codegraph mapper mints the other 63; no Estate rows are seeded.
        index();
        let old = SymbolId::from(old_id.as_str());
        let annotations = {
            let mut store = SqliteStore::open(&db).unwrap();
            let definitions: Vec<_> = store
                .all_nodes()
                .unwrap()
                .into_iter()
                .filter(|node| {
                    node.location.file == JS
                        && node.kind == NodeKind::Function
                        && node.name == "total"
                })
                .collect();
            assert_eq!(
                definitions.len(),
                64,
                "actual writer must mint the repeated definitions"
            );
            assert_eq!(
                definitions
                    .iter()
                    .filter(|node| node.metadata.get("origin").and_then(Value::as_str)
                        == Some("codegraph"))
                    .count(),
                63
            );
            let first = store
                .get_node(&old)
                .unwrap()
                .expect("actual writer's first ordinal");
            assert_eq!(first.location.file, JS);
            assert_eq!(
                first.location.span.start_line,
                ((legacy_ordinal - 1) * SUM.lines().count()) as u32
            );
            assert_eq!(
                first.metadata.get("origin").and_then(Value::as_str),
                Some("codegraph")
            );
            store
                .set_node_semantics(
                    &old,
                    Some("legacy ambiguous description"),
                    Some("REQ-LEGACY-AMBIGUOUS"),
                    None,
                )
                .unwrap();
            store
                .annotate(
                    &old,
                    Annotation::new("requirement", "ambiguous-legacy", TYPED),
                )
                .unwrap();
            store.annotations(&old).unwrap()
        };

        std::fs::write(repo.join("src/js/sum.cjs"), SUM).unwrap();
        for (revision, offset) in offsets.into_iter().enumerate() {
            let changed = format!("{}{repeated}", "\n".repeat(offset));
            std::fs::write(repo.join(JS), &changed).unwrap();
            // The source, hashes, byte size, definition spans and reference sites move
            // together. These are transformed recorded inputs, not stale codegraph output.
            let hash = format!("{:x}", Sha256::digest(changed.as_bytes()));
            let moved_sql = format!(
                "{SQL}\n\
             UPDATE files SET content_hash = '{hash}', size = {} WHERE path = '{JS}';\n\
             UPDATE nodes SET start_line = CASE WHEN kind = 'file' THEN start_line ELSE start_line + {offset} END, \
             end_line = end_line + {offset} WHERE file_path = '{JS}';\n\
             UPDATE edges SET line = line + {offset} WHERE source IN (SELECT id FROM nodes WHERE file_path = '{JS}');\n\
             UPDATE unresolved_refs SET line = line + {offset} WHERE file_path = '{JS}';\n",
                changed.len()
            );
            std::fs::write(&recorded, moved_sql).unwrap();
            let stderr = index();
            assert!(!stderr.contains("JS-ID-PRESERVATION-CONFLICT"), "{stderr}");
            assert!(!stderr.contains(TYPED), "{stderr}");
            if revision == 0 {
                let expected = format!(
                    "JS-ID-PRESERVATION-RECOVERY src/js/sum: ambiguous legacy identity {old_id}; \
                 annotations remain on the old ID; inspect surviving definitions and reattach explicitly"
                );
                let warning = stderr
                    .lines()
                    .find(|line| *line == expected)
                    .unwrap_or_else(|| {
                        panic!("missing exact legacy recovery warning {expected:?}: {stderr}")
                    });
                // Keep the actual child-process warning visible in successful CI logs too.
                writeln!(std::io::stderr(), "{warning}").unwrap();
                assert!(stderr.contains("SEMANTICS-DROPPED:"), "{stderr}");
                assert!(stderr.contains("REQ-LEGACY-AMBIGUOUS"), "{stderr}");
                assert!(stderr.contains("legacy ambiguous description"), "{stderr}");
            }
            let store = SqliteStore::open_readonly(db.to_str().unwrap()).unwrap();
            assert!(
                store.get_node(&old).unwrap().is_none(),
                "the ambiguous old ordinal must not be assigned to another repeated occurrence"
            );
            assert_eq!(store.annotations(&old).unwrap(), annotations);
            assert!(store.node_semantics(&old).unwrap().is_none());
            assert_eq!(
                store.file_content(JS).unwrap().as_deref(),
                Some(changed.as_str())
            );
            let definitions: Vec<_> = store
                .all_nodes()
                .unwrap()
                .into_iter()
                .filter(|node| {
                    matches!(node.location.file.as_str(), JS | "src/js/sum.cjs")
                        && node.kind == NodeKind::Function
                        && node.name == "total"
                })
                .collect();
            assert_eq!(
                definitions.len(),
                65,
                "the family must finish both source edits"
            );
            for definition in definitions {
                assert!(
                    store.annotations(&definition.symbol).unwrap().is_empty(),
                    "no surviving definition inherits the ambiguous annotation"
                );
                assert_ne!(
                    store
                        .node_semantics(&definition.symbol)
                        .unwrap()
                        .and_then(|s| s.requirement),
                    Some("REQ-LEGACY-AMBIGUOUS".into()),
                    "no surviving definition inherits the ambiguous semantic claim"
                );
            }
        }
    }
}

#[test]
fn two_ambiguous_legacy_claims_report_the_bounded_ordinal_capacity_loss_707() {
    use std::collections::BTreeSet;
    use std::io::Write;

    const SUM: &str = include_str!("fixtures/codegraph/coverage/repo/src/js/sum.js");
    const MAIN: &str = include_str!("fixtures/codegraph/coverage/repo/src/js/main.js");
    const SQL: &str = include_str!("fixtures/codegraph/js-family/copies-64/codegraph-input.sql");
    const JS: &str = "src/js/sum.js";
    const CJS: &str = "src/js/sum.cjs";

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("src/js")).unwrap();
    let repeated = SUM.repeat(64);
    std::fs::write(repo.join(JS), &repeated).unwrap();
    std::fs::write(repo.join(CJS), SUM).unwrap();
    std::fs::write(repo.join("src/js/main.js"), MAIN).unwrap();
    let db = tmp.path().join("graph.db");
    let recorded = tmp.path().join("recorded.sql");
    std::fs::write(&recorded, SQL).unwrap();
    let bundle = tmp.path().join("no-bundle");
    let index = || {
        let out = run_recorded(
            tmp.path(),
            &[
                "index".as_ref(),
                repo.as_os_str(),
                "--db".as_ref(),
                db.as_os_str(),
                "--codegraph".as_ref(),
                bundle.as_os_str(),
                "--codegraph-languages".as_ref(),
                "javascript".as_ref(),
            ],
            &recorded,
        );
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "index failed: {stderr}");
        assert!(stderr.contains("CODEGRAPH-FIXTURE:"), "{stderr}");
        assert!(!stderr.contains("CODEGRAPH-FALLBACK"), "{stderr}");
        stderr
    };
    index();
    let old_ids = [
        SymbolId::from("ts-javascript . . . src/js/sum/total(+1)."),
        SymbolId::from("ts-javascript . . . src/js/sum/total(+2)."),
    ];
    let saved: Vec<_> = {
        let mut store = SqliteStore::open(&db).unwrap();
        let definitions: Vec<_> = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|node| {
                matches!(node.location.file.as_str(), JS | CJS)
                    && node.kind == NodeKind::Function
                    && node.name == "total"
            })
            .collect();
        assert_eq!(
            definitions.len(),
            65,
            "actual writer must seed all source occurrences"
        );
        assert_eq!(
            definitions
                .iter()
                .filter(|node| {
                    node.metadata.get("origin").and_then(Value::as_str) == Some("codegraph")
                })
                .count(),
            63
        );
        old_ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                let node = store
                    .get_node(id)
                    .unwrap()
                    .expect("observed real-writer ordinal");
                assert_eq!(node.location.file, JS);
                assert_eq!(node.location.span.start_line, (index * 5) as u32);
                assert_eq!(
                    node.metadata.get("origin").and_then(Value::as_str),
                    Some("codegraph")
                );
                store
                    .annotate(
                        id,
                        Annotation::new(
                            "requirement",
                            format!("capacity-{index}"),
                            format!("retained repeated-definition claim {index}"),
                        ),
                    )
                    .unwrap();
                let rows = store.annotations(id).unwrap();
                assert_eq!(rows.len(), 1);
                rows
            })
            .collect()
    };

    let changed = format!("\n{repeated}");
    std::fs::write(repo.join(JS), &changed).unwrap();
    let hash = format!("{:x}", Sha256::digest(changed.as_bytes()));
    let moved_sql = format!(
        "{SQL}\n\
         UPDATE files SET content_hash = '{hash}', size = {} WHERE path = '{JS}';\n\
         UPDATE nodes SET start_line = CASE WHEN kind = 'file' THEN start_line ELSE start_line + 1 END, \
         end_line = end_line + 1 WHERE file_path = '{JS}';\n\
         UPDATE edges SET line = line + 1 WHERE source IN (SELECT id FROM nodes WHERE file_path = '{JS}');\n\
         UPDATE unresolved_refs SET line = line + 1 WHERE file_path = '{JS}';\n",
        changed.len()
    );
    std::fs::write(&recorded, moved_sql).unwrap();
    let stderr = index();
    assert!(!stderr.contains("JS-ID-PRESERVATION-CONFLICT"), "{stderr}");
    assert!(
        !stderr.contains("retained repeated-definition claim"),
        "{stderr}"
    );
    for id in &old_ids {
        let expected = format!(
            "JS-ID-PRESERVATION-RECOVERY src/js/sum: ambiguous legacy identity {id}; \
             annotations remain on the old ID; inspect surviving definitions and reattach explicitly"
        );
        let warning = stderr
            .lines()
            .find(|line| *line == expected)
            .unwrap_or_else(|| panic!("missing exact recovery warning {expected:?}: {stderr}"));
        writeln!(std::io::stderr(), "{warning}").unwrap();
    }
    let loss: Vec<_> = stderr
        .lines()
        .filter(|line| {
            line.strip_prefix("CODEGRAPH: ")
                .and_then(|tail| {
                    tail.strip_suffix(" fact(s) not imported (an endpoint has no estate node)")
                })
                .and_then(|count| count.parse::<usize>().ok())
                .is_some_and(|count| count > 0)
        })
        .collect();
    assert_eq!(loss.len(), 1, "capacity loss must be visible: {stderr}");
    writeln!(std::io::stderr(), "{}", loss[0]).unwrap();

    let store = SqliteStore::open_readonly(db.to_str().unwrap()).unwrap();
    assert_eq!(
        store.file_content(JS).unwrap().as_deref(),
        Some(changed.as_str())
    );
    assert_eq!(store.file_content(CJS).unwrap().as_deref(), Some(SUM));
    for (index, id) in old_ids.iter().enumerate() {
        assert!(
            store.get_node(id).unwrap().is_none(),
            "reserved identity must not be reused"
        );
        assert_eq!(store.annotations(id).unwrap(), saved[index]);
    }
    let definitions: Vec<_> = store
        .all_nodes()
        .unwrap()
        .into_iter()
        .filter(|node| {
            matches!(node.location.file.as_str(), JS | CJS)
                && node.kind == NodeKind::Function
                && node.name == "total"
        })
        .collect();
    assert_eq!(
        definitions.len(),
        64,
        "two native definitions plus only 62 available ordinals"
    );
    assert_eq!(
        definitions
            .iter()
            .filter(|node| node.location.file == CJS)
            .count(),
        1
    );
    assert_eq!(
        definitions
            .iter()
            .filter(|node| node.location.file == JS)
            .count(),
        63
    );
    let imported: BTreeSet<_> = definitions
        .iter()
        .filter(|node| node.metadata.get("origin").and_then(Value::as_str) == Some("codegraph"))
        .map(|node| node.symbol.clone())
        .collect();
    let available: BTreeSet<_> = (3..=64)
        .map(|n| SymbolId::from(format!("ts-javascript . . . src/js/sum/total(+{n}).")))
        .collect();
    assert_eq!(
        imported, available,
        "the existing ordinal bound is not silently extended"
    );
    for node in definitions {
        assert!(
            store.annotations(&node.symbol).unwrap().is_empty(),
            "no guessed claim transfer"
        );
    }
}

// #711: share the existing recorded-SQL feature CI target.
#[path = "support/codegraph_explicit_import_backfill_cli.rs"]
mod explicit_import_backfill;
