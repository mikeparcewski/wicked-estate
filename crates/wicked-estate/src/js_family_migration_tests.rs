//! Legacy migration tests. Every legacy node is produced by the real index writer.

use crate::codegraph::{self, CodegraphConfig, TEST_DATABASE_SQL};
use crate::{index_path, index_path_with};
use sha2::{Digest, Sha256};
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
        crate::TEST_INDEX_FAIL_AFTER.with(|point| point.set(None));
        crate::TEST_INDEX_WRITE_HOOK.with(|hook| *hook.borrow_mut() = None);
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

fn revision_input(root: &Path, copies: usize, revision: usize) -> (String, String) {
    // The recorded definitions and call sites are unchanged; only a trailing comment
    // advances the actual source. Keep the transformed input's file metadata honest.
    let text = format!(
        "{}\n// sticky identity revision {revision}\n",
        SUM.repeat(copies)
    );
    std::fs::write(root.join(FAMILY[1]), &text).unwrap();
    let base = if copies == 1 { SQL_ONE } else { SQL_64 };
    let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
    let sql = format!(
        "{base}\nUPDATE files SET content_hash='{hash}', size={} WHERE path='{}';\n\
         UPDATE nodes SET end_line={} WHERE id='file:{}';\n",
        text.len(),
        FAMILY[1],
        text.lines().count(),
        FAMILY[1]
    );
    (text, sql)
}

fn assert_progressed(store: &SqliteStore, text: &str, previous_digest: Option<String>) {
    assert_eq!(
        store.file_content(FAMILY[1]).unwrap().as_deref(),
        Some(text)
    );
    let digest = store.file_digest(FAMILY[1]).unwrap();
    assert_eq!(
        digest.as_deref(),
        Some(crate::file_digest(text.as_bytes()).as_str())
    );
    assert_ne!(
        digest, previous_digest,
        "the actual writer must advance the file"
    );
    assert!(
        store
            .meta_get_key("unreadable_files")
            .unwrap_or_default()
            .is_empty(),
        "protected identities must not leave a permanent family retry"
    );
}

fn protected_hybrid(typed: bool) {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path());
    let mut store = SqliteStore::in_memory().unwrap();
    legacy_seed(&mut store, root.path(), &cfg, 1);
    let old = ordinal(1);
    let original = store.get_node(&old).unwrap().unwrap();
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
    store.meta_set_key("id_scheme", "3");
    for revision in 1..=2 {
        let previous_digest = store.file_digest(FAMILY[1]).unwrap();
        let (text, sql) = revision_input(root.path(), 1, revision);
        hybrid(&mut store, root.path(), &cfg, &sql, false);
        assert_progressed(&store, &text, previous_digest);
        let current = store.get_node(&old).unwrap().unwrap();
        assert_eq!(current.location.file, original.location.file);
        assert_eq!(
            current.location.span.start_line,
            original.location.span.start_line
        );
        assert_eq!(
            current.location.span.end_line,
            original.location.span.end_line
        );
        assert_eq!(current.name, "total");
        assert_eq!(current.kind, NodeKind::Function);
        assert_eq!(store.node_semantics(&old).unwrap(), fields);
        assert_eq!(store.annotations(&old).unwrap(), annotations);
        assert!(store.get_node(&SymbolId::from(NEW_JS)).unwrap().is_none());
        recorded_call(&store, &old);
    }
}

#[test]
fn semantic_claim_on_real_ordinal_keeps_its_definition_and_family_progress_707() {
    protected_hybrid(false);
}

#[test]
fn typed_annotation_on_real_ordinal_keeps_its_definition_and_family_progress_707() {
    protected_hybrid(true);
}

fn protected_ordinals_progress(sparse: bool) {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path());
    let mut store = SqliteStore::in_memory().unwrap();
    legacy_seed(&mut store, root.path(), &cfg, 64);
    if sparse {
        let removed: Vec<_> = (1..64).map(ordinal).collect();
        assert_eq!(store.remove_nodes(&removed).unwrap(), 63);
        for id in &removed {
            assert!(store.get_node(id).unwrap().is_none());
        }
    }
    let ids = if sparse {
        vec![ordinal(64)]
    } else {
        vec![ordinal(1), ordinal(64)]
    };
    for id in &ids {
        store
            .annotate(
                id,
                Annotation::new("requirement", "ordinal", format!("keep {id}")),
            )
            .unwrap();
        store
            .set_node_semantics(
                id,
                Some("protected legacy definition"),
                Some("REQ-ORDINALS"),
                None,
            )
            .unwrap();
    }
    let protected: Vec<_> = ids
        .iter()
        .map(|id| {
            (
                id.clone(),
                store.get_node(id).unwrap().unwrap(),
                store.node_semantics(id).unwrap(),
                store.annotations(id).unwrap(),
            )
        })
        .collect();
    store.meta_set_key("id_scheme", "3");
    for revision in 1..=2 {
        let previous_digest = store.file_digest(FAMILY[1]).unwrap();
        let (text, sql) = revision_input(root.path(), 64, revision);
        hybrid(&mut store, root.path(), &cfg, &sql, false);
        assert_progressed(&store, &text, previous_digest);
        for (id, original, fields, annotations) in &protected {
            let current = store.get_node(id).unwrap().unwrap();
            assert_eq!(current.location.file, original.location.file);
            assert_eq!(
                current.location.span.start_line,
                original.location.span.start_line
            );
            assert_eq!(
                current.location.span.end_line,
                original.location.span.end_line
            );
            assert_eq!(current.name, original.name);
            assert_eq!(current.kind, original.kind);
            assert_eq!(store.node_semantics(id).unwrap(), *fields);
            assert_eq!(store.annotations(id).unwrap(), *annotations);
            assert!(store.all_edges().unwrap().iter().any(|edge| {
                edge.kind == EdgeKind::Contains
                    && edge.source == SymbolId::from("file . src/js/sum.js:")
                    && edge.target == *id
            }));
        }
        let definitions = GraphRead::all_nodes(&store)
            .unwrap()
            .into_iter()
            .filter(|node| {
                node.location.file == FAMILY[1]
                    && node.name == "total"
                    && node.kind == NodeKind::Function
            })
            .count();
        assert_eq!(
            definitions, 64,
            "each recorded occurrence still has a definition"
        );
        recorded_call(&store, &ordinal(1));
    }
}

#[test]
fn protected_first_and_last_ordinals_keep_both_actual_definitions_and_progress_707() {
    protected_ordinals_progress(false);
}

#[test]
fn sparse_real_ordinal_64_keeps_its_surviving_definition_and_progress_707() {
    protected_ordinals_progress(true);
}

#[test]
fn removed_ordinal_64_uses_drop_recovery_without_moving_its_claim_707() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path());
    let mut store = SqliteStore::in_memory().unwrap();
    legacy_seed(&mut store, root.path(), &cfg, 64);
    let removed: Vec<_> = (1..64).map(ordinal).collect();
    let last = ordinal(64);
    let observed = store.get_node(&last).unwrap().unwrap();
    assert!(
        observed.location.span.start_line > 2,
        "the actual last-block definition is not the first one"
    );
    assert_eq!(store.remove_nodes(&removed).unwrap(), 63);
    store
        .annotate(
            &last,
            Annotation::new("requirement", "removed", "retain at the old identity"),
        )
        .unwrap();
    store
        .set_node_semantics(
            &last,
            Some("removed last-block description"),
            Some("REQ-REMOVED-LAST"),
            None,
        )
        .unwrap();
    let annotations = store.annotations(&last).unwrap();
    let previous_digest = store.file_digest(FAMILY[1]).unwrap();
    sources(root.path(), 1);
    store.meta_set_key("id_scheme", "3");
    crate::SEMANTICS_DROPS.with(|notes| notes.borrow_mut().clear());
    hybrid(&mut store, root.path(), &cfg, SQL_ONE, false);
    assert_progressed(&store, SUM, previous_digest);
    assert!(
        store.get_node(&last).unwrap().is_none(),
        "the last-block definition really left the source"
    );
    assert!(store.node_semantics(&last).unwrap().is_none());
    assert_eq!(
        store.annotations(&last).unwrap(),
        annotations,
        "typed rows stay at the old SID under the existing deletion contract"
    );
    let current = SymbolId::from(NEW_JS);
    assert!(store.annotations(&current).unwrap().is_empty());
    assert!(
        store
            .node_semantics(&current)
            .unwrap()
            .is_none_or(|fields| fields == Default::default())
    );
    crate::SEMANTICS_DROPS.with(|notes| {
        assert_eq!(
            &*notes.borrow(),
            &[format!("SEMANTICS-DROPPED: 1 symbol(s) in {}", FAMILY[1])]
        )
    });
    recorded_call(&store, &current);
}

fn protected_singleton_survives_repeated_edits(interrupt: bool) {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("index.db");
    let mut store = SqliteStore::open(&db).unwrap();
    legacy_seed(&mut store, root.path(), &config(state.path()), 1);
    let old = ordinal(1);
    store
        .annotate(
            &old,
            Annotation::new("requirement", "survivor", "retain old ordinal"),
        )
        .unwrap();
    store
        .set_node_semantics(
            &old,
            Some("surviving definition"),
            Some("REQ-SURVIVOR"),
            None,
        )
        .unwrap();
    let original = store.get_node(&old).unwrap().unwrap();
    let fields = store.node_semantics(&old).unwrap();
    let annotations = store.annotations(&old).unwrap();
    std::fs::remove_file(root.path().join(FAMILY[0])).unwrap();
    if interrupt {
        let reset = ResetInput;
        crate::TEST_INDEX_FAIL_AFTER.with(|point| point.set(Some("deletions")));
        let error =
            index_path(&mut store, root.path()).expect_err("interrupt after committed deletion");
        assert!(error.to_string().contains("deletions"));
        drop(reset);
    } else {
        index_path(&mut store, root.path()).unwrap();
    }
    drop(store);
    let mut store = SqliteStore::open(&db).unwrap();
    for revision in 1..=2 {
        let previous_digest = store.file_digest(FAMILY[1]).unwrap();
        let text = format!("{SUM}\n// singleton revision {revision}\n");
        std::fs::write(root.path().join(FAMILY[1]), &text).unwrap();
        index_path(&mut store, root.path()).unwrap();
        assert_progressed(&store, &text, previous_digest);
        let current = store.get_node(&old).unwrap().unwrap();
        assert_eq!(current.location.file, original.location.file);
        assert_eq!(
            current.location.span.start_line,
            original.location.span.start_line
        );
        assert_eq!(
            current.location.span.end_line,
            original.location.span.end_line
        );
        assert_eq!(store.node_semantics(&old).unwrap(), fields);
        assert_eq!(store.annotations(&old).unwrap(), annotations);
        assert!(
            store.get_node(&SymbolId::from(BARE)).unwrap().is_none(),
            "the protected survivor does not silently change identity"
        );
    }
}

#[test]
fn protected_legacy_singleton_keeps_identity_and_progress_after_representative_deletion_707() {
    protected_singleton_survives_repeated_edits(false);
}

#[test]
fn deletion_checkpoint_retry_keeps_protected_legacy_identity_and_progress_707() {
    protected_singleton_survives_repeated_edits(true);
}

fn hybrid_fault_holds_without_minting(change_between_reads: bool) {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path());
    let mut store = SqliteStore::in_memory().unwrap();
    sources(root.path(), 1);
    hybrid(&mut store, root.path(), &cfg, SQL_ONE, false);
    assert!(store.get_node(&SymbolId::from(NEW_JS)).unwrap().is_some());
    let before = family_snapshot(&store);
    sources(root.path(), 64);
    let failed = (!change_between_reads).then(|| {
        crate::semantics_survive_reindex_tests::ReadFailGuard::new(root.path().join(FAMILY[1]))
    });
    if change_between_reads {
        let file = root.path().join(FAMILY[1]);
        let mut called = false;
        crate::TEST_INDEX_WRITE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                if !called {
                    called = true;
                    std::fs::write(
                        &file,
                        format!("{}\n// saved during extraction\n", SUM.repeat(64)),
                    )
                    .unwrap();
                }
            }))
        });
    }
    hybrid(&mut store, root.path(), &cfg, SQL_64, false);
    let after = family_snapshot(&store);
    assert_eq!(
        after["nodes"], before["nodes"],
        "no unmatched hybrid definition may enter held members"
    );
    assert_eq!(after["files"], before["files"]);
    let retry = store.meta_get_key("unreadable_files").unwrap();
    let paths: BTreeSet<_> = retry
        .lines()
        .map(|line| line.split('\t').next().unwrap())
        .collect();
    assert_eq!(paths, BTreeSet::from(FAMILY));
    drop(failed);
    sources(root.path(), 64);
    hybrid(&mut store, root.path(), &cfg, SQL_64, false);
    let count = GraphRead::all_nodes(&store)
        .unwrap()
        .iter()
        .filter(|node| {
            node.location.file == FAMILY[1]
                && node.name == "total"
                && node.kind == NodeKind::Function
        })
        .count();
    assert_eq!(
        count, 64,
        "the same recorded input really can mint the missing definitions on healthy retry"
    );
}

#[test]
fn hybrid_read_failure_holds_all_members_and_defers_mints_707() {
    hybrid_fault_holds_without_minting(false);
}

#[test]
fn hybrid_between_read_edit_holds_all_members_and_defers_mints_707() {
    hybrid_fault_holds_without_minting(true);
}

#[test]
fn codegraph_only_fact_change_promotes_the_complete_family_707() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let cfg = config(state.path());
    let mut store = SqliteStore::in_memory().unwrap();
    sources(root.path(), 1);
    hybrid(&mut store, root.path(), &cfg, SQL_ONE, false);
    let before = family_snapshot(&store);
    // Transform one recorded upstream edge's confidence; source bytes and digests do not
    // change. Only codegraph's per-file fact fingerprint can schedule this re-extraction.
    let changed = format!(
        r#"{SQL_ONE}
UPDATE edges SET metadata='{{"confidence":0.8,"resolvedBy":"parsed"}}'
WHERE source='file:src/js/sum.js' AND kind='contains';
"#
    );
    let sibling = root.path().join(FAMILY[0]);
    let mut called = false;
    crate::TEST_INDEX_WRITE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            if !called {
                called = true;
                std::fs::remove_file(&sibling).unwrap();
            }
        }))
    });
    hybrid(&mut store, root.path(), &cfg, &changed, false);
    let after = family_snapshot(&store);
    assert_eq!(after["nodes"], before["nodes"]);
    assert_eq!(after["files"], before["files"]);
    let retry = store.meta_get_key("unreadable_files").unwrap_or_default();
    let paths: BTreeSet<_> = retry
        .lines()
        .map(|line| line.split('\t').next().unwrap())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from(FAMILY),
        "codegraph forcing includes the unchanged sibling"
    );
    sources(root.path(), 1);
    hybrid(&mut store, root.path(), &cfg, &changed, false);
    assert!(
        store
            .meta_get_key("unreadable_files")
            .unwrap_or_default()
            .is_empty()
    );
    assert!(store.get_node(&SymbolId::from(NEW_JS)).unwrap().is_some());
}
