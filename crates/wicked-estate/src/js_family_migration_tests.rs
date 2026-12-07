//! Legacy migration tests. Every legacy node is produced by the real index writer.

use crate::codegraph::{self, CodegraphConfig, TEST_DATABASE_SQL};
use crate::{index_path, index_path_with};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;
use wicked_estate_core::{
    Annotation, EdgeKind, GraphRead, GraphWrite, NodeKind, SymbolId, ValidationClaim,
};
use wicked_estate_store::{GraphStoreMutExt, SqliteStore};

thread_local! {
    // Only the new family rewrite consults this hook, under cfg(test). Extraction,
    // codegraph's map/mint, and persistence are never replaced by fixture output.
    pub(crate) static LEGACY_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

const BARE: &str = "ts-javascript . . . src/js/sum/total().";
const CALLER: &str = "ts-javascript . . . src/js/main/run().";
const NEW_JS: &str = "ts-javascript-collision-v1 . . . src/js/sum.js/total().";
const FAMILY: [&str; 2] = ["src/js/sum.cjs", "src/js/sum.js"];
const SQL_ONE: &str =
    include_str!("../tests/fixtures/codegraph/js-family/copies-1/codegraph-input.sql");
const SQL_64: &str =
    include_str!("../tests/fixtures/codegraph/js-family/copies-64/codegraph-input.sql");
const SUM: &str = include_str!("../tests/fixtures/codegraph/coverage/repo/src/js/sum.js");
const MAIN: &str = include_str!("../tests/fixtures/codegraph/coverage/repo/src/js/main.js");

struct ResetInput;

impl Drop for ResetInput {
    fn drop(&mut self) {
        TEST_DATABASE_SQL.with(|input| *input.borrow_mut() = None);
        LEGACY_MODE.with(|mode| mode.set(false));
    }
}

fn ordinal(n: usize) -> SymbolId {
    SymbolId::from(format!("ts-javascript . . . src/js/sum/total(+{n})."))
}

fn sources(root: &Path, copies: usize) {
    std::fs::create_dir_all(root.join("src/js")).unwrap();
    std::fs::write(root.join(FAMILY[0]), SUM).unwrap();
    std::fs::write(root.join(FAMILY[1]), SUM.repeat(copies)).unwrap();
    std::fs::write(root.join("src/js/main.js"), MAIN).unwrap();
}

fn config(state: &Path) -> CodegraphConfig {
    CodegraphConfig {
        bundle: state.join("no-bundle"),
        state_dir: state.join("cg"),
        languages: vec!["javascript".into()],
        timeout: Duration::from_secs(5),
    }
}

fn hybrid(store: &mut SqliteStore, root: &Path, cfg: &CodegraphConfig, sql: &str, legacy: bool) {
    let _reset = ResetInput;
    LEGACY_MODE.with(|mode| mode.set(legacy));
    TEST_DATABASE_SQL.with(|input| *input.borrow_mut() = Some(sql.into()));
    index_path_with(store, root, None, Some(cfg)).unwrap();
}

fn recorded_call(store: &SqliteStore, target: &SymbolId) {
    let matches: Vec<_> = store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| {
            edge.kind == EdgeKind::Calls
                && edge.source == SymbolId::from(CALLER)
                && edge.target == *target
                && edge.resolved_by == "codegraph:import"
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "recorded input edge 135 must reach this exact target"
    );
    assert!((matches[0].confidence.get() - 0.9).abs() < f32::EPSILON);
    let location = matches[0].location.as_ref().unwrap();
    assert_eq!(location.file, "src/js/main.js");
    assert_eq!(location.span.start_line, 3);
    assert_eq!(location.span.start_col, 9);
}

fn legacy_seed(store: &mut SqliteStore, root: &Path, cfg: &CodegraphConfig, copies: usize) {
    sources(root, copies);
    hybrid(
        store,
        root,
        cfg,
        if copies == 1 { SQL_ONE } else { SQL_64 },
        true,
    );
    let bare = store.get_node(&SymbolId::from(BARE)).unwrap().unwrap();
    assert_eq!(bare.location.file, FAMILY[0]);
    assert_ne!(
        bare.metadata.get("origin").and_then(|v| v.as_str()),
        Some("codegraph")
    );
    let js: Vec<_> = GraphRead::all_nodes(store)
        .unwrap()
        .into_iter()
        .filter(|node| {
            node.location.file == FAMILY[1]
                && node.kind == NodeKind::Function
                && node.name == "total"
        })
        .collect();
    assert_eq!(
        js.len(),
        copies,
        "actual legacy writer must mint every fixture definition"
    );
    let ids: BTreeSet<_> = js.iter().map(|node| node.symbol.clone()).collect();
    assert_eq!(ids, (1..=copies).map(ordinal).collect());
    for node in &js {
        assert_eq!(node.signature.as_deref(), Some("(xs)"));
        assert_eq!(
            node.metadata.get("origin").and_then(|v| v.as_str()),
            Some("codegraph")
        );
        assert!(store.all_edges().unwrap().iter().any(|edge| {
            edge.kind == EdgeKind::Contains
                && edge.source == SymbolId::from("file . src/js/sum.js:")
                && edge.target == node.symbol
        }));
    }
    let first = store.get_node(&ordinal(1)).unwrap().unwrap();
    assert_eq!(first.location.span.start_line, 0);
    assert_eq!(first.location.span.end_line, 2);
    let fingerprints =
        codegraph::parse_fingerprints(store.meta_get_key(codegraph::FINGERPRINTS_META).as_deref());
    for file in [FAMILY[0], FAMILY[1], "src/js/main.js"] {
        assert!(
            fingerprints
                .get(file)
                .is_some_and(|value| value.starts_with("ok|")),
            "fixture must exercise the accepted hybrid path: {file}: {fingerprints:?}"
        );
    }
    recorded_call(store, &ordinal(1));
    store.meta_set_key("id_scheme", "4");
}

fn family_snapshot(store: &SqliteStore) -> serde_json::Value {
    let nodes: Vec<_> = GraphRead::all_nodes(store)
        .unwrap()
        .into_iter()
        .filter(|node| FAMILY.contains(&node.location.file.as_str()))
        .collect();
    let ids: BTreeSet<_> = nodes.iter().map(|node| node.symbol.clone()).collect();
    let mut encoded_nodes: Vec<_> = nodes
        .iter()
        .map(|node| serde_json::to_string(node).unwrap())
        .collect();
    let mut edges: Vec<_> = store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| ids.contains(&edge.source) || ids.contains(&edge.target))
        .map(|edge| serde_json::to_string(&edge).unwrap())
        .collect();
    encoded_nodes.sort();
    edges.sort();
    let files: Vec<_> = FAMILY.into_iter().map(|file| serde_json::json!({
        "file": file, "digest": store.file_digest(file).unwrap(),
        "content": store.file_content(file).unwrap(), "refs": store.file_call_refs(file).unwrap()
    })).collect();
    serde_json::json!({"nodes": encoded_nodes, "edges": edges, "files": files})
}

fn assert_held(store: &SqliteStore, before: &serde_json::Value) {
    assert_eq!(
        &family_snapshot(store),
        before,
        "every current family member retains prior writer output"
    );
    let record = store.meta_get_key("unreadable_files").unwrap_or_default();
    let retry: BTreeSet<_> = record
        .lines()
        .map(|line| line.split('\t').next().unwrap())
        .collect();
    assert_eq!(retry, BTreeSet::from(FAMILY));
    assert!(store.get_node(&SymbolId::from(NEW_JS)).unwrap().is_none());
    assert_eq!(
        store.meta_get_key("id_scheme").as_deref(),
        Some(wicked_estate_extract::SYMBOL_ID_SCHEME)
    );
}

#[test]
fn recorded_hybrid_input_really_mints_legacy_ordinals_through_64_707() {
    for copies in [1, 64] {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut store = SqliteStore::in_memory().unwrap();
        legacy_seed(&mut store, root.path(), &config(state.path()), copies);
    }
}

#[test]
fn unchanged_scheme_four_upgrade_preserves_all_bare_claim_fields_707() {
    let root = tempfile::tempdir().unwrap();
    sources(root.path(), 1);
    let mut store = SqliteStore::in_memory().unwrap();
    {
        let _reset = ResetInput;
        LEGACY_MODE.with(|mode| mode.set(true));
        index_path(&mut store, root.path()).unwrap();
    }
    let bare = SymbolId::from(BARE);
    assert_eq!(
        store.get_node(&bare).unwrap().unwrap().location.file,
        FAMILY[0]
    );
    store
        .set_node_semantics(
            &bare,
            Some("legacy description"),
            Some("REQ-LEGACY"),
            Some(&ValidationClaim::new(true, "reviewer").unwrap()),
        )
        .unwrap();
    let mut fields = store.node_semantics(&bare).unwrap().unwrap();
    fields.requirement_validated_at = Some(1_000_000_000);
    store.restore_node_semantics(&bare, &fields).unwrap();
    store
        .annotate(
            &bare,
            Annotation::new("requirement", "legacy", "keep on bare"),
        )
        .unwrap();
    let annotations = store.annotations(&bare).unwrap();
    store.meta_set_key("id_scheme", "4");
    index_path(&mut store, root.path()).unwrap();
    let loser = SymbolId::from(NEW_JS);
    assert_eq!(
        store.get_node(&loser).unwrap().unwrap().location.file,
        FAMILY[1]
    );
    assert_eq!(store.node_semantics(&bare).unwrap(), Some(fields));
    assert_eq!(store.annotations(&bare).unwrap(), annotations);
    assert!(store.annotations(&loser).unwrap().is_empty());
    assert!(store.node_semantics(&loser).unwrap().is_none_or(|fields| {
        fields.description.is_none()
            && fields.requirement.is_none()
            && !fields.requirement_validated
            && fields.requirement_validated_by.is_none()
            && fields.requirement_validated_at.is_none()
    }));
}

#[test]
fn unprotected_real_ordinal_retires_and_recorded_call_joins_new_js_id_707() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path());
    let mut store = SqliteStore::in_memory().unwrap();
    legacy_seed(&mut store, root.path(), &cfg, 1);
    hybrid(&mut store, root.path(), &cfg, SQL_ONE, false);
    assert!(
        store.get_node(&ordinal(1)).unwrap().is_none(),
        "legacy mint must retire"
    );
    let loser = SymbolId::from(NEW_JS);
    assert_eq!(
        store.get_node(&loser).unwrap().unwrap().location.file,
        FAMILY[1]
    );
    recorded_call(&store, &loser);
    assert!(
        !store
            .all_edges()
            .unwrap()
            .iter()
            .any(|edge| edge.source == ordinal(1) || edge.target == ordinal(1))
    );
}

fn protected_hybrid(typed: bool) {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path());
    let mut store = SqliteStore::in_memory().unwrap();
    legacy_seed(&mut store, root.path(), &cfg, 1);
    let old = ordinal(1);
    if typed {
        store
            .annotate(
                &old,
                Annotation::new("requirement", "protected", "retain this claim"),
            )
            .unwrap();
    } else {
        store
            .set_node_semantics(
                &old,
                Some("retain this description"),
                Some("REQ-ORDINAL"),
                Some(&ValidationClaim::new(true, "reviewer").unwrap()),
            )
            .unwrap();
    }
    let fields = store.node_semantics(&old).unwrap();
    let annotations = store.annotations(&old).unwrap();
    let before = family_snapshot(&store);
    // Force baseline re-extraction too; no-op persistence is not guard evidence.
    store.meta_set_key("id_scheme", "3");
    for _ in 0..2 {
        hybrid(&mut store, root.path(), &cfg, SQL_ONE, false);
        assert_held(&store, &before);
        assert_eq!(store.node_semantics(&old).unwrap(), fields);
        assert_eq!(store.annotations(&old).unwrap(), annotations);
    }
}

#[test]
fn semantic_claim_on_real_ordinal_holds_complete_hybrid_family_707() {
    protected_hybrid(false);
}

#[test]
fn typed_annotation_on_real_ordinal_holds_complete_hybrid_family_707() {
    protected_hybrid(true);
}

#[test]
fn sparse_real_ordinal_64_is_protected_after_63_missing_ids_707() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path());
    let mut store = SqliteStore::in_memory().unwrap();
    legacy_seed(&mut store, root.path(), &cfg, 64);
    let removed: Vec<_> = (1..64).map(ordinal).collect();
    let last = ordinal(64);
    let observed = store.get_node(&last).unwrap().unwrap();
    assert_eq!(store.remove_nodes(&removed).unwrap(), 63);
    for id in &removed {
        assert!(store.get_node(id).unwrap().is_none());
    }
    assert_eq!(store.get_node(&last).unwrap(), Some(observed));
    store
        .annotate(
            &last,
            Annotation::new("requirement", "sparse", "retain at the bound"),
        )
        .unwrap();
    let annotations = store.annotations(&last).unwrap();
    let before = family_snapshot(&store);
    sources(root.path(), 1);
    store.meta_set_key("id_scheme", "3");
    hybrid(&mut store, root.path(), &cfg, SQL_ONE, false);
    assert_held(&store, &before);
    assert_eq!(store.annotations(&last).unwrap(), annotations);
}
