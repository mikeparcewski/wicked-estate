//! Explicit-import call binding through the real extractor, indexer and SQLite writer (#711).

use std::collections::BTreeMap;
use wicked_estate_core::{EdgeKind, GraphRead, NodeKind, UnresolvedRef};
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

fn call_targets(store: &SqliteStore, file: &str, caller: &str) -> Vec<String> {
    let nodes: BTreeMap<_, _> = store
        .all_nodes()
        .unwrap()
        .into_iter()
        .map(|node| (node.symbol.clone(), node))
        .collect();
    let caller = nodes
        .values()
        .find(|node| {
            node.kind == NodeKind::Function && node.location.file == file && node.name == caller
        })
        .expect("the production extractor emitted the caller");
    let stored = store.file_call_refs(file).unwrap().unwrap();
    let refs: Vec<UnresolvedRef> = serde_json::from_str(&stored).unwrap();
    assert!(refs.iter().any(|reference| reference.from == caller.symbol));
    let mut targets: Vec<_> = store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| edge.kind == EdgeKind::Calls && edge.source == caller.symbol)
        .map(|edge| nodes.get(&edge.target).unwrap().location.file.clone())
        .collect();
    targets.sort();
    targets.dedup();
    targets
}

fn assert_target(store: &SqliteStore, file: &str, caller: &str, expected: &str) {
    assert_eq!(
        call_targets(store, file, caller),
        [expected],
        "explicit import must choose only its target"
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
    assert_target(&store, "main.js", "usePick", "lib/x.js");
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
    assert_target(&store, "main.js", "useAlias", "x.js");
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
    assert_target(&store, "main.ts", "useTyped", "x.ts");
}

#[test]
fn explicit_js_and_cjs_imports_choose_their_own_same_stem_file_711() {
    let (_root, store) = indexed(&[
        (
            "main-js.js",
            "import { pick } from './limits.js';\nexport function useJs(input) { const out = pick(input); return out; }\n",
        ),
        (
            "main-cjs.js",
            "import { pick } from './limits.cjs';\nexport function useCjs(input) { const out = pick(input); return out; }\n",
        ),
        (
            "limits.js",
            "export function pick(value) { return value; }\n",
        ),
        (
            "limits.cjs",
            "export function pick(value) { return value + 1; }\n",
        ),
    ]);
    assert_target(&store, "main-js.js", "useJs", "limits.js");
    assert_target(&store, "main-cjs.js", "useCjs", "limits.cjs");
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
    assert_target(&store, "main.js", "useIndex", "dir/index.js");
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
    assert_target(&store, "main.js", "useLocal", "main.js");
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
    assert_target(&store, "main.js", "useMissing", "lib/missing.js");
}
