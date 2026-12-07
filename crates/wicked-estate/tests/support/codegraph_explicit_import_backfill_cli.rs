//! Actual CLI/store regression for codegraph-prefixed import backfill (#711).
#![cfg(feature = "codegraph-fixture")]

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use wicked_estate_core::{EdgeKind, GraphRead, NodeKind, Provenance, SymbolId, UnresolvedRef};
use wicked_estate_store::SqliteStore;

const MAIN: &str = "import { total } from \"./missing.js\";\n\nfunction run(xs) {\n  return total(xs);\n}\n\nexport { run };\n";
const FILE: &str = "src/js/main.js";

fn recorded_sql(tmp: &Path) -> PathBuf {
    let original = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codegraph/coverage/codegraph-1.6.4.sql");
    let mut sql = std::fs::read_to_string(original).unwrap();
    // Keep the upstream writer's real File/run nodes and their unchanged function spans.
    // The changed import has no target: remove the now-invalid old import/call/reference
    // facts and old require unresolved row, and refresh actual file hash/size/end line.
    sql.push_str(&format!(
        "\nDELETE FROM edges WHERE source IN (SELECT id FROM nodes WHERE file_path='{FILE}') AND kind IN ('imports','calls','references');\n\
         DELETE FROM unresolved_refs WHERE file_path='{FILE}';\n\
         UPDATE files SET content_hash='{:x}',size={} WHERE path='{FILE}';\n\
         UPDATE nodes SET end_line={} WHERE file_path='{FILE}' AND kind='file';\n",
        Sha256::digest(MAIN.as_bytes()), MAIN.len(), MAIN.lines().count(),
    ));
    let path = tmp.join("recorded.sql");
    std::fs::write(&path, sql).unwrap();
    path
}

fn index(tmp: &Path, db: &Path, recorded: &Path) {
    let home = tmp.join("home");
    let plugins = tmp.join("no-plugins");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&plugins).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_wicked-estate"))
        .arg("index")
        .arg(tmp.join("repo"))
        .arg("--db")
        .arg(db)
        .arg("--codegraph")
        .arg(tmp.join("no-bundle"))
        .env("WICKED_HOME", home)
        .env("WICKED_ESTATE_PLUGINS", plugins)
        .env("WICKED_ESTATE_CODEGRAPH_RECORDED", recorded)
        .env(
            "WICKED_ESTATE_EMIT_PROGRAM",
            "wicked-bus-absent-codegraph-recorded",
        )
        .env("WICKED_ESTATE_EMIT_DEADLETTER", tmp.join("emit.ndjson"))
        .env_remove("WICKED_ESTATE_PLUGIN_OVERRIDE")
        .env_remove("WICKED_ESTATE_DB")
        .env_remove("WICKED_STORE_URL")
        .env_remove("WICKED_RUNTIME")
        .env_remove("WICKED_OTEL_ENDPOINT")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "actual CLI failed: {stderr}");
    assert!(
        stderr.contains("CODEGRAPH-FIXTURE:"),
        "fixture path must be real: {stderr}"
    );
}

fn parked(store: &SqliteStore, caller: &SymbolId) -> Vec<UnresolvedRef> {
    store
        .unresolved_refs_for_name("codegraph:total")
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == EdgeKind::Calls && r.from == *caller && r.location.file == FILE)
        .collect()
}

fn keys(rows: Vec<UnresolvedRef>) -> Vec<String> {
    let mut keys: Vec<_> = rows
        .into_iter()
        .map(|r| {
            assert!(r.hints.is_empty());
            serde_json::to_string(&(
                r.from,
                r.raw_name,
                r.kind,
                r.location.file,
                r.location.span.start_line,
                r.location.span.start_byte,
                r.location.span.end_byte,
            ))
            .unwrap()
        })
        .collect();
    keys.sort();
    keys
}

fn calls(store: &SqliteStore, caller: &SymbolId) -> Vec<wicked_estate_core::Edge> {
    store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| edge.kind == EdgeKind::Calls && edge.source == *caller)
        .collect()
}

#[test]
fn a_codegraph_parked_explicit_import_cannot_bind_a_new_native_homonym_711() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("repo/src/js");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("main.js"), MAIN).unwrap();
    let recorded = recorded_sql(tmp.path());
    let db = tmp.path().join("graph.db");
    index(tmp.path(), &db, &recorded);
    let (caller, original, site, digest, recorded_calls) = {
        let store = SqliteStore::open(&db).unwrap();
        let callers: Vec<_> = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|node| {
                node.kind == NodeKind::Function && node.name == "run" && node.location.file == FILE
            })
            .collect();
        assert_eq!(callers.len(), 1);
        let caller = callers[0].symbol.clone();
        let rows = parked(&store, &caller);
        assert_eq!(
            rows.len(),
            1,
            "actual codegraph fall-through writes a prefixed parked row"
        );
        assert!(
            rows[0].location.span.end_byte > 0,
            "the real native site is eligible for unpark"
        );
        assert!(calls(&store, &caller).is_empty());
        let refs = store.file_call_refs(FILE).unwrap().unwrap();
        let full: Vec<UnresolvedRef> = serde_json::from_str(&refs).unwrap();
        assert!(
            full.iter()
                .any(|r| r.raw_name == "total" && r.hints["imports"]["total"] == "./missing.js")
        );
        (
            caller,
            keys(rows.clone()),
            rows[0].location.clone(),
            store.file_digest(FILE).unwrap(),
            refs,
        )
    };
    // This file is intentionally absent from the upstream SQL and receives native fallback.
    std::fs::write(
        src.join("other.js"),
        "export function total(xs) { return xs; }\n",
    )
    .unwrap();
    index(tmp.path(), &db, &recorded);
    {
        let store = SqliteStore::open(&db).unwrap();
        assert!(
            calls(&store, &caller).is_empty(),
            "unpark must retain explicit-import scope"
        );
        assert_eq!(keys(parked(&store, &caller)), original);
        assert_eq!(store.file_digest(FILE).unwrap(), digest);
        assert_eq!(
            store.file_call_refs(FILE).unwrap().as_deref(),
            Some(recorded_calls.as_str())
        );
    }
    // A fresh store with the same actual sources must agree with incremental parking.
    let fresh_db = tmp.path().join("fresh.db");
    index(tmp.path(), &fresh_db, &recorded);
    {
        let fresh = SqliteStore::open(&fresh_db).unwrap();
        assert!(calls(&fresh, &caller).is_empty());
        assert_eq!(keys(parked(&fresh, &caller)), original);
    }
    std::fs::write(
        src.join("missing.js"),
        "export function total(xs) { return xs; }\n",
    )
    .unwrap();
    index(tmp.path(), &db, &recorded);
    for replay in 0..=1 {
        if replay > 0 {
            index(tmp.path(), &db, &recorded);
        }
        let store = SqliteStore::open(&db).unwrap();
        let edges = calls(&store, &caller);
        assert_eq!(edges.len(), 1);
        let edge = &edges[0];
        let targets: Vec<_> = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|node| {
                node.location.file == "src/js/missing.js"
                    && node.name == "total"
                    && node.kind == NodeKind::Function
            })
            .collect();
        assert_eq!(targets.len(), 1);
        assert_eq!(edge.target, targets[0].symbol);
        assert_eq!(edge.resolved_by, "import-map-resolver");
        assert_eq!(edge.provenance, Provenance::ImportMap);
        assert_eq!(edge.confidence.get(), 0.63);
        assert_eq!(
            edge.metadata.get("via").and_then(|value| value.as_str()),
            Some("import-map")
        );
        let location = edge.location.as_ref().unwrap();
        assert_eq!(location.file, site.file);
        assert_eq!(location.span.start_line, site.span.start_line);
        assert_eq!(location.span.start_byte, site.span.start_byte);
        assert_eq!(location.span.end_byte, site.span.end_byte);
        assert!(
            parked(&store, &caller).is_empty(),
            "delete the exact codegraph-prefixed stored key after binding"
        );
    }
}
