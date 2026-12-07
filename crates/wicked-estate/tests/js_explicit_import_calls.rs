//! Explicit-import calls through the real extractor, indexer and SQLite writer (#711).

use std::collections::BTreeMap;
use wicked_estate_core::{Edge, EdgeKind, GraphRead, NodeKind, Provenance, UnresolvedRef};
use wicked_estate_store::SqliteStore;

fn indexed(files: &[(&str, &str)]) -> (tempfile::TempDir, SqliteStore) {
    let root = tempfile::tempdir().unwrap();
    for (relative, source) in files {
        let path = root.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    let mut store = SqliteStore::in_memory().unwrap();
    wicked_estate::index_path(&mut store, root.path()).unwrap();
    (root, store)
}

fn call_targets(store: &SqliteStore, file: &str, caller: &str) -> Vec<Edge> {
    let callers: Vec<_> = store
        .all_nodes()
        .unwrap()
        .into_iter()
        .filter(|node| {
            node.kind == NodeKind::Function && node.location.file == file && node.name == caller
        })
        .collect();
    assert_eq!(callers.len(), 1, "one exact caller definition");
    store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| edge.kind == EdgeKind::Calls && edge.source == callers[0].symbol)
        .collect()
}

fn assert_target(
    store: &SqliteStore,
    file: &str,
    caller: &str,
    expected: (&str, &str),
    expression: &str,
) {
    let targets: Vec<_> = store
        .all_nodes()
        .unwrap()
        .into_iter()
        .filter(|node| {
            node.kind == NodeKind::Function
                && node.location.file == expected.0
                && node.name == expected.1
        })
        .collect();
    assert_eq!(targets.len(), 1, "one exact target function");
    let calls = call_targets(store, file, caller);
    assert_eq!(
        calls.len(),
        1,
        "one Calls edge, without target-file deduplication: {calls:?}"
    );
    let edge = &calls[0];
    assert_eq!(edge.target, targets[0].symbol);
    let target = store.get_node(&edge.target).unwrap().unwrap();
    assert_eq!(target.name, expected.1);
    assert_eq!(target.kind, NodeKind::Function);
    assert_eq!(target.location.file, expected.0);
    assert_call_site(store, edge, file, expression);
    assert_eq!(edge.provenance, Provenance::ImportMap);
    if expected.0 == file {
        assert_eq!(edge.resolved_by, "scoped-name-resolver");
        assert_eq!(edge.confidence.get(), 0.65);
        assert_eq!(
            edge.metadata.get("scope").and_then(|v| v.as_str()),
            Some("local-binding")
        );
    } else {
        assert_eq!(edge.resolved_by, "import-map-resolver");
        assert_eq!(edge.confidence.get(), 0.63);
        assert_eq!(
            edge.metadata.get("via").and_then(|v| v.as_str()),
            Some("import-map")
        );
    }
}

fn assert_call_site(store: &SqliteStore, edge: &Edge, file: &str, expression: &str) {
    let source = store.file_content(file).unwrap().unwrap();
    assert_eq!(source.match_indices(expression).count(), 1);
    let start = source.find(expression).unwrap();
    let end = start + expression.len();
    let location = edge.location.as_ref().expect("Calls retain their site");
    assert_eq!(location.file, file);
    // Backfilled edges retain the seven-column parked site; nonpersisted columns are zero.
    assert_eq!(location.span.start_byte as usize, start);
    assert_eq!(location.span.end_byte as usize, end);
    assert_eq!(
        location.span.start_line as usize,
        source[..start].bytes().filter(|b| *b == b'\n').count()
    );
}

#[test]
fn explicit_js_import_beats_a_homonym_in_the_callers_directory_711() {
    let (_root, store) = indexed(&[
        (
            "main.js",
            "import { pick } from './lib/x.js';\nexport function usePick(input) { const out = pick(input); return out; }\n",
        ),
        (
            "lib/x.js",
            "export function pick(value) { return value; }\n",
        ),
        (
            "other.js",
            "export function pick(value) { return value + 1; }\n",
        ),
    ]);
    assert_target(
        &store,
        "main.js",
        "usePick",
        ("lib/x.js", "pick"),
        "pick(input)",
    );
}

#[test]
fn aliased_explicit_js_import_binds_its_real_export_711() {
    let (_root, store) = indexed(&[
        (
            "main.js",
            "import { pick as choose } from './x.js';\nexport function useAlias(input) { const out = choose(input); return out; }\n",
        ),
        ("x.js", "export function pick(value) { return value; }\n"),
    ]);
    assert_target(
        &store,
        "main.js",
        "useAlias",
        ("x.js", "pick"),
        "choose(input)",
    );
}

#[test]
fn typescript_explicit_js_import_uses_the_configured_ts_remap_711() {
    let (_root, store) = indexed(&[
        (
            "main.ts",
            "import { pick } from './x.js';\nexport function useTyped(input: number) { const out = pick(input); return out; }\n",
        ),
        (
            "x.ts",
            "export function pick(value: number) { return value; }\n",
        ),
        (
            "other.ts",
            "export function pick(value: number) { return value + 1; }\n",
        ),
    ]);
    assert_target(
        &store,
        "main.ts",
        "useTyped",
        ("x.ts", "pick"),
        "pick(input)",
    );
}

#[test]
fn explicit_js_and_cjs_imports_choose_their_own_same_stem_file_711() {
    // Distinct exported names keep this resolver regression independent of #707 identity repair.
    let (_root, store) = indexed(&[
        (
            "main-js.js",
            "import { pickJs } from './limits.js';\nexport function useJs(input) { const out = pickJs(input); return out; }\n",
        ),
        (
            "main-cjs.js",
            "import { pickCjs } from './limits.cjs';\nexport function useCjs(input) { const out = pickCjs(input); return out; }\n",
        ),
        (
            "limits.js",
            "export function pickJs(value) { return value; }\n",
        ),
        (
            "limits.cjs",
            "export function pickCjs(value) { return value + 1; }\n",
        ),
    ]);
    assert_target(
        &store,
        "main-js.js",
        "useJs",
        ("limits.js", "pickJs"),
        "pickJs(input)",
    );
    assert_target(
        &store,
        "main-cjs.js",
        "useCjs",
        ("limits.cjs", "pickCjs"),
        "pickCjs(input)",
    );
}

#[test]
fn explicit_directory_index_js_keeps_the_index_path_711() {
    let (_root, store) = indexed(&[
        (
            "main.js",
            "import { pick } from './dir/index.js';\nexport function useIndex(input) { const out = pick(input); return out; }\n",
        ),
        (
            "dir/index.js",
            "export function pick(value) { return value; }\n",
        ),
        (
            "other/x.js",
            "export function pick(value) { return value + 1; }\n",
        ),
    ]);
    assert_target(
        &store,
        "main.js",
        "useIndex",
        ("dir/index.js", "pick"),
        "pick(input)",
    );
}

#[test]
fn a_local_binding_shadowing_an_explicit_import_keeps_its_target_711() {
    let (_root, store) = indexed(&[
        (
            "main.js",
            "import { pick } from './x.js';\nexport function useLocal(input) { function pick(value) { return value + 2; } const out = pick(input); return out; }\n",
        ),
        ("x.js", "export function pick(value) { return value; }\n"),
    ]);
    assert_target(
        &store,
        "main.js",
        "useLocal",
        ("main.js", "pick"),
        "pick(input)",
    );
}

#[test]
fn a_parked_explicit_import_does_not_bind_a_new_unrelated_homonym_711() {
    let (root, mut store) = indexed(&[(
        "main.js",
        "import { pick } from './lib/missing.js';\nexport function useMissing(input) { const out = pick(input); return out; }\n",
    )]);
    assert!(call_targets(&store, "main.js", "useMissing").is_empty());
    let parked = store.unresolved_refs_for_name("pick").unwrap();
    assert!(parked.iter().any(|reference| {
        reference.kind == EdgeKind::Calls
            && reference.location.file == "main.js"
            && reference.hints.is_empty()
    }));
    let recorded: Vec<UnresolvedRef> =
        serde_json::from_str(&store.file_call_refs("main.js").unwrap().unwrap()).unwrap();
    assert!(recorded.iter().any(|reference| {
        reference.raw_name == "pick"
            && reference
                .hints
                .get("imports")
                .and_then(|imports| imports.get("pick"))
                .and_then(|module| module.as_str())
                == Some("./lib/missing.js")
    }));
    std::fs::write(
        root.path().join("other.js"),
        "export function pick(value) { return value; }\n",
    )
    .unwrap();
    wicked_estate::index_path(&mut store, root.path()).unwrap();
    assert!(
        call_targets(&store, "main.js", "useMissing").is_empty(),
        "a new unrelated name must not satisfy an explicit import's parked call"
    );
    std::fs::create_dir(root.path().join("lib")).unwrap();
    std::fs::write(
        root.path().join("lib/missing.js"),
        "export function pick(value) { return value + 1; }\n",
    )
    .unwrap();
    wicked_estate::index_path(&mut store, root.path()).unwrap();
    assert_target(
        &store,
        "main.js",
        "useMissing",
        ("lib/missing.js", "pick"),
        "pick(input)",
    );
    assert!(
        parked_call_rows_711(&store, "main.js").is_empty(),
        "the late target deletes its bound parked row"
    );
}

#[test]
fn explicit_imports_use_the_importers_configured_extension_priority_711() {
    let (_root, store) = indexed(&[
        (
            "main.js",
            "import { pick } from './x.js';\nexport function useJs(input) { const out = pick(input); return out; }\n",
        ),
        (
            "main.ts",
            "import { pick } from './x.js';\nexport function useTyped(input: number) { const out = pick(input); return out; }\n",
        ),
        ("x.js", "export function pick(value) { return value; }\n"),
        (
            "x.ts",
            "export function pick(value: number) { return value + 1; }\n",
        ),
    ]);
    assert_target(&store, "main.js", "useJs", ("x.js", "pick"), "pick(input)");
    assert_target(
        &store,
        "main.ts",
        "useTyped",
        ("x.ts", "pick"),
        "pick(input)",
    );
}

#[test]
fn a_missing_export_does_not_fall_through_to_a_later_extension_twin_711() {
    let (_root, store) = indexed(&[
        (
            "main.js",
            "import { pick } from './x.js';\nexport function useMissing(input) { const out = pick(input); return out; }\n",
        ),
        (
            "x.js",
            "export function different(value) { return value; }\n",
        ),
        (
            "x.ts",
            "export function pick(value: number) { return value + 1; }\n",
        ),
    ]);
    // 0.39.1 parity, Known limit W5: an existing exportless file retains name-tier fallback.
    let calls = call_targets(&store, "main.js", "useMissing");
    assert_eq!(calls.len(), 1, "one published-baseline call: {calls:?}");
    let edge = &calls[0];
    let target = store.get_node(&edge.target).unwrap().unwrap();
    assert_eq!(target.location.file, "x.ts");
    assert_eq!(target.name, "pick");
    assert_eq!(target.kind, NodeKind::Function);
    assert_call_site(&store, edge, "main.js", "pick(input)");
    assert_eq!(edge.resolved_by, "scoped-name-resolver");
    assert_eq!(edge.provenance, Provenance::ImportMap);
    assert_eq!(edge.confidence.get(), 0.62);
    assert_eq!(
        edge.metadata.get("scope").and_then(|value| value.as_str()),
        Some("same-dir")
    );
}

#[test]
fn a_root_escaping_explicit_import_does_not_bind_an_inside_homonym_711() {
    let (_root, store) = indexed(&[
        (
            "main.js",
            "import { pick } from '../lib/x.js';\nexport function useOutside(input) { const out = pick(input); return out; }\n",
        ),
        (
            "lib/x.js",
            "export function pick(value) { return value; }\n",
        ),
    ]);
    assert!(call_targets(&store, "main.js", "useOutside").is_empty());
}

fn raw_call_targets_711(store: &SqliteStore, file: &str, caller_name: &str) -> Vec<String> {
    let nodes: BTreeMap<_, _> = store
        .all_nodes()
        .unwrap()
        .into_iter()
        .map(|node| (node.symbol.clone(), node))
        .collect();
    let caller = nodes
        .values()
        .find(|node| {
            node.kind == NodeKind::Function
                && node.location.file == file
                && node.name == caller_name
        })
        .expect("the real extractor emitted the caller");
    let mut targets: Vec<_> = store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| {
            edge.kind == EdgeKind::Calls
                && edge.source == caller.symbol
                && edge
                    .location
                    .as_ref()
                    .is_some_and(|location| location.file == file)
        })
        .map(|edge| {
            nodes
                .get(&edge.target)
                .expect("actual call target exists")
                .location
                .file
                .clone()
        })
        .collect();
    targets.sort();
    // Do not deduplicate: repeated call edges at this one-site fixture must fail the oracle.
    targets
}

fn no_flow_record_711(store: &SqliteStore, file: &str, source: &str) {
    let recorded = store
        .file_call_refs(file)
        .unwrap()
        .expect("the real writer stores a record");
    let refs: Vec<UnresolvedRef> = serde_json::from_str(&recorded).unwrap();
    assert!(
        refs.is_empty(),
        "this call must exercise readable empty-record source fallback: {recorded}"
    );
    assert_eq!(store.file_content(file).unwrap().as_deref(), Some(source));
}

fn parked_call_rows_711(store: &SqliteStore, file: &str) -> Vec<String> {
    let mut rows: Vec<_> = store
        .unresolved_refs_for_name("pick")
        .unwrap()
        .into_iter()
        .filter(|reference| reference.kind == EdgeKind::Calls && reference.location.file == file)
        .map(|reference| {
            assert!(
                reference.hints.is_empty(),
                "SQLite returns the real hint-free parked shape"
            );
            let span = &reference.location.span;
            // These are precisely SQLite's seven persisted columns, encoded from returned rows.
            // No stored fact or JSON value is fabricated or written by this helper.
            serde_json::to_string(&(
                reference.from,
                reference.raw_name,
                reference.kind,
                reference.location.file,
                span.start_line,
                span.start_byte,
                span.end_byte,
            ))
            .unwrap()
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn no_value_flow_import_recovers_scope_from_real_empty_record_711() {
    let source =
        "import { pick } from './lib/missing.js';\nexport function useMissing() { pick(); }\n";
    let sentinel_source = "import { pick } from './elsewhere/still-missing.js';\nexport function keepMissing() { pick(); }\n";
    let (root, mut store) = indexed(&[("main.js", source), ("sentinel.js", sentinel_source)]);
    no_flow_record_711(&store, "main.js", source);
    no_flow_record_711(&store, "sentinel.js", sentinel_source);
    let digest = store.file_digest("main.js").unwrap();
    let original = parked_call_rows_711(&store, "main.js");
    let sentinel = parked_call_rows_711(&store, "sentinel.js");
    assert_eq!(original.len(), 1);
    assert_eq!(sentinel.len(), 1);
    assert!(raw_call_targets_711(&store, "main.js", "useMissing").is_empty());
    assert!(raw_call_targets_711(&store, "sentinel.js", "keepMissing").is_empty());

    std::fs::write(root.path().join("other.js"), "export function pick() {}\n").unwrap();
    wicked_estate::index_path(&mut store, root.path()).unwrap();
    assert!(raw_call_targets_711(&store, "main.js", "useMissing").is_empty());
    assert_eq!(parked_call_rows_711(&store, "main.js"), original);
    assert_eq!(parked_call_rows_711(&store, "sentinel.js"), sentinel);
    no_flow_record_711(&store, "main.js", source);
    assert_eq!(store.file_digest("main.js").unwrap(), digest);

    std::fs::create_dir(root.path().join("lib")).unwrap();
    std::fs::write(
        root.path().join("lib/missing.js"),
        "export function pick() {}\n",
    )
    .unwrap();
    wicked_estate::index_path(&mut store, root.path()).unwrap();
    for replay in 0..=3 {
        if replay > 0 {
            wicked_estate::index_path(&mut store, root.path()).unwrap();
        }
        assert_target(
            &store,
            "main.js",
            "useMissing",
            ("lib/missing.js", "pick"),
            "pick()",
        );
        assert!(
            parked_call_rows_711(&store, "main.js").is_empty(),
            "delete the exact bound parked row"
        );
        assert_eq!(
            parked_call_rows_711(&store, "sentinel.js"),
            sentinel,
            "binding one pick site must not delete a different still-unresolved pick site"
        );
        assert!(raw_call_targets_711(&store, "sentinel.js", "keepMissing").is_empty());
        no_flow_record_711(&store, "main.js", source);
        assert_eq!(store.file_digest("main.js").unwrap(), digest);
    }
}
