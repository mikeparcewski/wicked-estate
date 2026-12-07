//! Family-level failure and chunk contracts for estate#707, through the real indexer/writer.

use crate::{
    TEST_EXTRACT_CHUNK_LIMITS, TEST_INDEX_WRITE_HOOK, TEST_MAX_EXTRACTIONS, index_path,
    semantics_survive_reindex_tests::ReadFailGuard,
};
use std::collections::BTreeSet;
use std::path::Path;
use wicked_estate_core::{Annotation, GraphRead, GraphWrite, NodeKind, SymbolId, ValidationClaim};
use wicked_estate_store::{GraphStoreMutExt, SqliteStore};

const FAMILY: [&str; 2] = ["limits.cjs", "limits.js"];

struct ResetHooks;

impl Drop for ResetHooks {
    fn drop(&mut self) {
        TEST_INDEX_WRITE_HOOK.with(|hook| *hook.borrow_mut() = None);
        TEST_EXTRACT_CHUNK_LIMITS.with(|limit| limit.set(None));
        TEST_MAX_EXTRACTIONS.with(|count| count.set(0));
    }
}

fn write_family(root: &Path, suffix: &str) {
    for (file, parameter) in FAMILY.into_iter().zip(["cjsAmount", "jsAmount"]) {
        std::fs::write(
            root.join(file),
            format!("function approvalLimit({parameter}) {{ return {parameter}{suffix}; }}\n"),
        )
        .unwrap();
    }
}

fn sorted<T: serde::Serialize>(values: impl IntoIterator<Item = T>) -> Vec<String> {
    let mut rows: Vec<_> = values
        .into_iter()
        .map(|value| serde_json::to_string(&value).unwrap())
        .collect();
    rows.sort();
    rows
}

fn family_snapshot(store: &SqliteStore) -> serde_json::Value {
    let nodes: Vec<_> = GraphRead::all_nodes(store)
        .unwrap()
        .into_iter()
        .filter(|node| FAMILY.contains(&node.location.file.as_str()))
        .collect();
    let ids: BTreeSet<_> = nodes.iter().map(|node| node.symbol.clone()).collect();
    let edges = store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| ids.contains(&edge.source) || ids.contains(&edge.target));
    let files: Vec<_> = FAMILY
        .into_iter()
        .map(|file| {
            serde_json::json!({
                "path": file,
                "content": store.file_content(file).unwrap(),
                "digest": store.file_digest(file).unwrap(),
                "call_refs": store.file_call_refs(file).unwrap(),
            })
        })
        .collect();
    serde_json::json!({"nodes": sorted(&nodes), "edges": sorted(edges), "files": files})
}

fn assert_retry_and_unrelated_progress(store: &SqliteStore) {
    let record = store.meta_get_key("unreadable_files").unwrap_or_default();
    let retry: BTreeSet<_> = record
        .lines()
        .map(|line| line.split('\t').next().unwrap())
        .collect();
    assert_eq!(retry, BTreeSet::from(FAMILY), "retry the whole family");
    assert!(
        GraphRead::all_nodes(store)
            .unwrap()
            .iter()
            .any(|node| node.name == "outsideRefreshed"),
        "an unrelated file must still finish"
    );
    assert_eq!(
        store.meta_get_key("id_scheme").as_deref(),
        Some(wicked_estate_extract::SYMBOL_ID_SCHEME),
        "a held family uses retry metadata, not a failed overall scheme stamp"
    );
}

fn assert_healthy_retry(store: &mut SqliteStore, root: &Path) {
    index_path(store, root).unwrap();
    let functions: Vec<_> = GraphRead::all_nodes(store)
        .unwrap()
        .into_iter()
        .filter(|node| node.kind == NodeKind::Function && node.name == "approvalLimit")
        .collect();
    assert_eq!(
        functions.len(),
        2,
        "healthy retry must expose both definitions"
    );
    assert_eq!(store.meta_get_key("unreadable_files").as_deref(), Some(""));
    for file in FAMILY {
        assert_eq!(
            store.file_content(file).unwrap().as_deref(),
            Some(std::fs::read_to_string(root.join(file)).unwrap().as_str())
        );
    }
}

fn seeded(root: &Path) -> SqliteStore {
    write_family(root, "");
    std::fs::write(root.join("outside.js"), "function outsideOld() {}\n").unwrap();
    let mut store = SqliteStore::in_memory().unwrap();
    index_path(&mut store, root).unwrap();
    store
}

fn change_sources(root: &Path) {
    write_family(root, " + 1");
    std::fs::write(root.join("outside.js"), "function outsideRefreshed() {}\n").unwrap();
}

#[test]
fn classification_failure_holds_both_family_members_and_retries_707() {
    let root = tempfile::tempdir().unwrap();
    let mut store = seeded(root.path());
    let before = family_snapshot(&store);
    change_sources(root.path());
    let fail = ReadFailGuard::new(root.path().join("limits.js"));
    index_path(&mut store, root.path()).unwrap();
    assert_eq!(
        family_snapshot(&store),
        before,
        "no partial family replacement"
    );
    assert_retry_and_unrelated_progress(&store);
    index_path(&mut store, root.path()).unwrap();
    assert_eq!(
        family_snapshot(&store),
        before,
        "a repeated fault stays held"
    );
    assert_retry_and_unrelated_progress(&store);
    drop(fail);
    assert_healthy_retry(&mut store, root.path());
}

#[test]
fn disappearing_current_member_holds_the_family_until_healthy_retry_707() {
    let root = tempfile::tempdir().unwrap();
    let mut store = seeded(root.path());
    let before = family_snapshot(&store);
    change_sources(root.path());
    let gone = root.path().join("limits.js");
    let hook_file = gone.clone();
    let reset = ResetHooks;
    let mut called = false;
    TEST_INDEX_WRITE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            if !called {
                called = true;
                std::fs::remove_file(&hook_file).unwrap();
            }
        }));
    });
    index_path(&mut store, root.path()).unwrap();
    drop(reset);
    assert!(!gone.exists());
    assert_eq!(
        family_snapshot(&store),
        before,
        "inventory disappearance is a hold"
    );
    assert_retry_and_unrelated_progress(&store);
    write_family(root.path(), " + 1");
    assert_healthy_retry(&mut store, root.path());
}

#[test]
fn changed_seed_saved_again_at_chunk_read_holds_the_whole_family_707() {
    let root = tempfile::tempdir().unwrap();
    let mut store = seeded(root.path());
    let before = family_snapshot(&store);
    change_sources(root.path());
    let hook_file = root.path().join("limits.js");
    let reset = ResetHooks;
    let mut called = false;
    TEST_INDEX_WRITE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            if !called {
                called = true;
                std::fs::write(
                    &hook_file,
                    "function approvalLimit(jsAmount) { return jsAmount + 2; }\n",
                )
                .unwrap();
            }
        }));
    });
    index_path(&mut store, root.path()).unwrap();
    drop(reset);
    assert_eq!(
        family_snapshot(&store),
        before,
        "changed seeds must also be held"
    );
    assert_retry_and_unrelated_progress(&store);
    assert_healthy_retry(&mut store, root.path());
}

#[test]
fn family_is_one_unit_even_when_larger_than_both_chunk_limits_707() {
    let root = tempfile::tempdir().unwrap();
    write_family(root.path(), "");
    let mut store = SqliteStore::in_memory().unwrap();
    let reset = ResetHooks;
    TEST_EXTRACT_CHUNK_LIMITS.with(|limit| limit.set(Some((1, 1))));
    TEST_MAX_EXTRACTIONS.with(|count| count.set(0));
    index_path(&mut store, root.path()).unwrap();
    TEST_MAX_EXTRACTIONS.with(|count| {
        assert_eq!(
            count.get(),
            2,
            "the complete family exceeds either cap together"
        );
    });
    drop(reset);
    let mut normal = SqliteStore::in_memory().unwrap();
    index_path(&mut normal, root.path()).unwrap();
    assert_eq!(family_snapshot(&store), family_snapshot(&normal));
}

fn protected_old_slot_holds_new_family(typed: bool) {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("limits.js"),
        "function approvalLimit(jsAmount) { return jsAmount; }\n",
    )
    .unwrap();
    let mut store = SqliteStore::in_memory().unwrap();
    index_path(&mut store, root.path()).unwrap();
    let old_slot = SymbolId::from(
        "value synthetic ts-javascript . . . limits/approvalLimit().:param:jsAmount:",
    );
    assert_eq!(
        store.get_node(&old_slot).unwrap().unwrap().location.file,
        "limits.js",
        "the real singleton writer must supply the legacy slot"
    );
    if typed {
        store
            .annotate(
                &old_slot,
                Annotation::new("requirement", "guard", "retain this"),
            )
            .unwrap();
    } else {
        store
            .set_node_semantics(
                &old_slot,
                Some("retain this"),
                Some("REQ-FAMILY"),
                Some(&ValidationClaim::new(true, "reviewer").unwrap()),
            )
            .unwrap();
    }
    let semantics = store.node_semantics(&old_slot).unwrap();
    let annotations = store.annotations(&old_slot).unwrap();
    let before = family_snapshot(&store);
    std::fs::write(
        root.path().join("limits.cjs"),
        "function approvalLimit(cjsAmount) { return cjsAmount; }\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("outside.js"),
        "function outsideRefreshed() {}\n",
    )
    .unwrap();
    for _ in 0..2 {
        index_path(&mut store, root.path()).unwrap();
        assert_eq!(
            family_snapshot(&store),
            before,
            "protected retirement holds even a new sibling"
        );
        assert_eq!(store.node_semantics(&old_slot).unwrap(), semantics);
        assert_eq!(store.annotations(&old_slot).unwrap(), annotations);
        assert_retry_and_unrelated_progress(&store);
        assert!(store.file_digest("limits.cjs").unwrap().is_none());
    }
}

#[test]
fn semantic_claim_on_retiring_parameter_holds_new_family_without_deleting_claim_707() {
    protected_old_slot_holds_new_family(false);
}

#[test]
fn typed_annotation_on_retiring_parameter_holds_new_family_without_deleting_claim_707() {
    protected_old_slot_holds_new_family(true);
}

#[test]
fn adding_earlier_sibling_moves_unprotected_slots_but_preserves_bare_claim_707() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("limits.js"),
        "function approvalLimit(jsAmount) { return jsAmount; }\n",
    )
    .unwrap();
    let mut store = SqliteStore::in_memory().unwrap();
    index_path(&mut store, root.path()).unwrap();
    let bare = SymbolId::from("ts-javascript . . . limits/approvalLimit().");
    store
        .set_node_semantics(
            &bare,
            Some("bare definition claim"),
            Some("REQ-BARE"),
            Some(&ValidationClaim::new(true, "reviewer").unwrap()),
        )
        .unwrap();
    let mut claim = store.node_semantics(&bare).unwrap().unwrap();
    claim.requirement_validated_at = Some(1_000_000_000);
    store.restore_node_semantics(&bare, &claim).unwrap();
    store
        .annotate(
            &bare,
            Annotation::new("requirement", "bare", "keep on bare id"),
        )
        .unwrap();
    let annotations = store.annotations(&bare).unwrap();
    std::fs::write(
        root.path().join("limits.cjs"),
        "function approvalLimit(cjsAmount) { return cjsAmount; }\n",
    )
    .unwrap();
    index_path(&mut store, root.path()).unwrap();
    let loser = SymbolId::from("ts-javascript-collision-v1 . . . limits.js/approvalLimit().");
    assert_eq!(
        store.get_node(&bare).unwrap().unwrap().location.file,
        "limits.cjs"
    );
    assert_eq!(
        store.get_node(&loser).unwrap().unwrap().location.file,
        "limits.js"
    );
    assert_eq!(store.node_semantics(&bare).unwrap(), Some(claim));
    assert_eq!(store.annotations(&bare).unwrap(), annotations);
    assert!(store.annotations(&loser).unwrap().is_empty());
    assert!(store.node_semantics(&loser).unwrap().is_none_or(|fields| {
        fields.description.is_none()
            && fields.requirement.is_none()
            && !fields.requirement_validated
            && fields.requirement_validated_by.is_none()
            && fields.requirement_validated_at.is_none()
    }));
    let old_slot = SymbolId::from(format!("value synthetic {bare}:param:jsAmount:"));
    let new_slot = SymbolId::from(format!("value synthetic {loser}:param:jsAmount:"));
    assert!(store.get_node(&old_slot).unwrap().is_none());
    assert_eq!(
        store.get_node(&new_slot).unwrap().unwrap().location.file,
        "limits.js"
    );
    assert_eq!(store.meta_get_key("unreadable_files").as_deref(), Some(""));
}
