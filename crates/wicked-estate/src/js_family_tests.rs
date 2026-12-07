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
        crate::TEST_INDEX_FAIL_AFTER.with(|point| point.set(None));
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

fn assert_protected_js_family_progress(store: &SqliteStore, root: &Path) {
    let definitions: BTreeSet<_> = GraphRead::all_nodes(store)
        .unwrap()
        .into_iter()
        .filter(|node| node.kind == NodeKind::Function && node.name == "approvalLimit")
        .map(|node| (node.location.file, node.symbol.0))
        .collect();
    assert_eq!(
        definitions,
        BTreeSet::from([
            (
                "limits.js".to_string(),
                "ts-javascript . . . limits/approvalLimit().".to_string(),
            ),
            (
                "limits.cjs".to_string(),
                "ts-javascript-collision-v1 . . . limits.cjs/approvalLimit().".to_string(),
            ),
        ]),
        "the protected definition keeps its identity and the new sibling is visible"
    );
    for file in FAMILY {
        let source = std::fs::read_to_string(root.join(file)).unwrap();
        assert_eq!(
            store.file_content(file).unwrap().as_deref(),
            Some(source.as_str())
        );
        assert!(store.file_digest(file).unwrap().is_some());
    }
    assert_eq!(store.meta_get_key("unreadable_files").as_deref(), Some(""));
}

fn protected_old_slot_keeps_owner_while_family_progresses(typed: bool) {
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
    std::fs::write(
        root.path().join("outside.js"),
        "function outsideRefreshed() {}\n",
    )
    .unwrap();
    let mut previous_digests = FAMILY.map(|file| store.file_digest(file).unwrap());
    for revision in 1..=2 {
        write_family(root.path(), &format!(" + {revision}"));
        index_path(&mut store, root.path()).unwrap();
        assert_protected_js_family_progress(&store, root.path());
        assert_eq!(
            store.get_node(&old_slot).unwrap().unwrap().location.file,
            "limits.js"
        );
        assert_eq!(store.node_semantics(&old_slot).unwrap(), semantics);
        assert_eq!(store.annotations(&old_slot).unwrap(), annotations);
        let sibling_slot = SymbolId::from(
            "value synthetic ts-javascript-collision-v1 . . . limits.cjs/approvalLimit().:param:cjsAmount:",
        );
        assert_eq!(
            store
                .get_node(&sibling_slot)
                .unwrap()
                .unwrap()
                .location
                .file,
            "limits.cjs"
        );
        let current_digests = FAMILY.map(|file| store.file_digest(file).unwrap());
        for (old, new) in previous_digests.iter().zip(&current_digests) {
            assert_ne!(old, new, "both family members advance on every source edit");
        }
        previous_digests = current_digests;
        assert!(
            GraphRead::all_nodes(&store)
                .unwrap()
                .iter()
                .any(|node| node.name == "outsideRefreshed")
        );
    }
}

#[test]
fn semantic_claim_on_parameter_keeps_owner_while_new_family_progresses_707() {
    protected_old_slot_keeps_owner_while_family_progresses(false);
}

#[test]
fn typed_annotation_on_parameter_keeps_owner_while_new_family_progresses_707() {
    protected_old_slot_keeps_owner_while_family_progresses(true);
}

#[test]
fn adding_earlier_sibling_keeps_protected_bare_definition_and_owned_slots_707() {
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
    let sibling = SymbolId::from("ts-javascript-collision-v1 . . . limits.cjs/approvalLimit().");
    let old_slot = SymbolId::from(format!("value synthetic {bare}:param:jsAmount:"));
    let sibling_slot = SymbolId::from(format!("value synthetic {sibling}:param:cjsAmount:"));
    let mut previous_digests = FAMILY.map(|file| store.file_digest(file).unwrap());
    for revision in 1..=2 {
        write_family(root.path(), &format!(" + {revision}"));
        index_path(&mut store, root.path()).unwrap();
        assert_protected_js_family_progress(&store, root.path());
        assert_eq!(store.node_semantics(&bare).unwrap(), Some(claim.clone()));
        assert_eq!(store.annotations(&bare).unwrap(), annotations);
        assert!(store.annotations(&sibling).unwrap().is_empty());
        assert!(
            store
                .node_semantics(&sibling)
                .unwrap()
                .is_none_or(|fields| {
                    fields.description.is_none()
                        && fields.requirement.is_none()
                        && !fields.requirement_validated
                        && fields.requirement_validated_by.is_none()
                        && fields.requirement_validated_at.is_none()
                })
        );
        assert_eq!(
            store.get_node(&old_slot).unwrap().unwrap().location.file,
            "limits.js"
        );
        assert_eq!(
            store
                .get_node(&sibling_slot)
                .unwrap()
                .unwrap()
                .location
                .file,
            "limits.cjs"
        );
        let current_digests = FAMILY.map(|file| store.file_digest(file).unwrap());
        for (old, new) in previous_digests.iter().zip(&current_digests) {
            assert_ne!(
                old, new,
                "protected identities cannot freeze either member's content"
            );
        }
        previous_digests = current_digests;
    }
}

#[test]
fn two_repository_labels_keep_their_families_separate_707() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_family(first.path(), " + 1");
    write_family(second.path(), " + 2");
    let mut store = SqliteStore::in_memory().unwrap();
    for (root, label) in [(first.path(), "first"), (second.path(), "second")] {
        crate::index_path_as(&mut store, root, Some(label)).unwrap();
    }
    let actual: BTreeSet<_> = GraphRead::all_nodes(&store)
        .unwrap()
        .into_iter()
        .filter(|node| node.kind == NodeKind::Function && node.name == "approvalLimit")
        .map(|node| (node.location.file, node.symbol.0))
        .collect();
    let expected: BTreeSet<_> = ["first", "second"]
        .into_iter()
        .flat_map(|label| {
            [
                (
                    format!("{label}/limits.cjs"),
                    format!("ts-javascript . . . {label}/limits/approvalLimit()."),
                ),
                (
                    format!("{label}/limits.js"),
                    format!("ts-javascript-collision-v1 . . . {label}/limits.js/approvalLimit()."),
                ),
            ]
        })
        .collect();
    assert_eq!(actual, expected);
    crate::index_path_as(&mut store, first.path(), Some("first")).unwrap();
    let again: BTreeSet<_> = GraphRead::all_nodes(&store)
        .unwrap()
        .into_iter()
        .filter(|node| node.kind == NodeKind::Function && node.name == "approvalLimit")
        .map(|node| (node.location.file, node.symbol.0))
        .collect();
    assert_eq!(again, expected);
}

#[test]
fn deleted_protected_representative_id_is_not_reused_by_unprotected_survivor_707() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("index.db");
    write_family(root.path(), "");
    let mut store = SqliteStore::open(&db).unwrap();
    index_path(&mut store, root.path()).unwrap();
    let bare = SymbolId::from("ts-javascript . . . limits/approvalLimit().");
    let survivor = SymbolId::from("ts-javascript-collision-v1 . . . limits.js/approvalLimit().");
    assert_eq!(
        store.get_node(&bare).unwrap().unwrap().location.file,
        "limits.cjs"
    );
    assert_eq!(
        store.get_node(&survivor).unwrap().unwrap().location.file,
        "limits.js"
    );
    store
        .set_node_semantics(
            &bare,
            Some("recover the deleted definition's claim"),
            Some("REQ-DELETED-OWNER"),
            Some(&ValidationClaim::new(true, "reviewer").unwrap()),
        )
        .unwrap();
    store
        .annotate(
            &bare,
            Annotation::new(
                "requirement",
                "deleted-owner",
                "belongs only to the deleted definition",
            ),
        )
        .unwrap();
    let old_annotations = store.annotations(&bare).unwrap();
    assert!(!old_annotations.is_empty());
    assert!(store.annotations(&survivor).unwrap().is_empty());
    assert!(
        store
            .node_semantics(&survivor)
            .unwrap()
            .is_none_or(|fields| { fields == wicked_estate_core::NodeSemantics::default() })
    );
    let mut previous_digest = store.file_digest("limits.js").unwrap();
    std::fs::remove_file(root.path().join("limits.cjs")).unwrap();
    for revision in 1..=2 {
        let source =
            format!("function approvalLimit(jsAmount) {{ return jsAmount + {revision}; }}\n");
        std::fs::write(root.path().join("limits.js"), &source).unwrap();
        crate::SEMANTICS_DROPS.with(|notes| notes.borrow_mut().clear());
        index_path(&mut store, root.path()).unwrap();
        assert!(
            store.get_node(&bare).unwrap().is_none(),
            "a surviving unprotected sibling cannot inherit the deleted protected identity"
        );
        assert_eq!(
            store.get_node(&survivor).unwrap().unwrap().location.file,
            "limits.js"
        );
        let definitions: Vec<_> = GraphRead::all_nodes(&store)
            .unwrap()
            .into_iter()
            .filter(|node| node.kind == NodeKind::Function && node.name == "approvalLimit")
            .map(|node| node.symbol)
            .collect();
        assert_eq!(definitions.as_slice(), std::slice::from_ref(&survivor));
        assert!(store.node_semantics(&bare).unwrap().is_none());
        assert!(
            store
                .node_semantics(&survivor)
                .unwrap()
                .is_none_or(|fields| { fields == wicked_estate_core::NodeSemantics::default() })
        );
        assert!(store.annotations(&survivor).unwrap().is_empty());
        assert_eq!(store.annotations(&bare).unwrap(), old_annotations);
        assert_eq!(
            store.file_content("limits.js").unwrap().as_deref(),
            Some(source.as_str())
        );
        let current_digest = store.file_digest("limits.js").unwrap();
        assert!(current_digest.is_some());
        assert_ne!(
            current_digest, previous_digest,
            "the healthy survivor continues indexing"
        );
        previous_digest = current_digest;
        assert_eq!(store.meta_get_key("unreadable_files").as_deref(), Some(""));
        crate::SEMANTICS_DROPS.with(|notes| {
            if revision == 1 {
                assert_eq!(
                    &*notes.borrow(),
                    &["SEMANTICS-DROPPED: 1 symbol(s) in limits.cjs"]
                );
            } else {
                assert!(
                    notes.borrow().is_empty(),
                    "the already-reported claim is not restored or dropped again"
                );
            }
            notes.borrow_mut().clear();
        });
        // The existing drop hook captures the real count line; full recovery fields are
        // independently asserted through the actual CLI in js_family_collision_cli.
        // Reopen before the next edit: orphan annotation rows must protect the retired ID
        // without relying on an in-process reservation or the cleared family retry record.
        drop(store);
        store = SqliteStore::open(&db).unwrap();
    }
}

#[test]
fn committed_representative_deletion_and_survivor_hold_use_drop_recovery_707() {
    let root = tempfile::tempdir().unwrap();
    let mut store = seeded(root.path());
    let bare = SymbolId::from("ts-javascript . . . limits/approvalLimit().");
    let loser = SymbolId::from("ts-javascript-collision-v1 . . . limits.js/approvalLimit().");
    assert_eq!(
        store.get_node(&loser).unwrap().unwrap().location.file,
        "limits.js"
    );
    store
        .set_node_semantics(
            &bare,
            Some("recover bare description"),
            Some("REQ-DELETED"),
            Some(&ValidationClaim::new(true, "reviewer").unwrap()),
        )
        .unwrap();
    for id in [&bare, &loser] {
        store
            .annotate(
                id,
                Annotation::new("requirement", "deletion", "keep on this identity"),
            )
            .unwrap();
    }
    let bare_typed = store.annotations(&bare).unwrap();
    let loser_typed = store.annotations(&loser).unwrap();
    let survivor_nodes = |store: &SqliteStore| {
        sorted(
            GraphRead::all_nodes(store)
                .unwrap()
                .into_iter()
                .filter(|node| node.location.file == "limits.js"),
        )
    };
    let before = survivor_nodes(&store);
    let digest = store.file_digest("limits.js").unwrap();
    let content = store.file_content("limits.js").unwrap();
    crate::SEMANTICS_DROPS.with(|notes| notes.borrow_mut().clear());
    std::fs::remove_file(root.path().join("limits.cjs")).unwrap();
    let _blocked = ReadFailGuard::new(root.path().join("limits.js"));
    index_path(&mut store, root.path()).unwrap();
    assert_eq!(survivor_nodes(&store), before);
    assert_eq!(store.file_digest("limits.js").unwrap(), digest);
    assert_eq!(store.file_content("limits.js").unwrap(), content);
    assert!(
        store.get_node(&bare).unwrap().is_none(),
        "the earlier committed deletion is not rolled back"
    );
    assert_eq!(store.annotations(&bare).unwrap(), bare_typed);
    assert_eq!(store.annotations(&loser).unwrap(), loser_typed);
    let retry = store.meta_get_key("unreadable_files").unwrap();
    assert_eq!(
        retry
            .lines()
            .map(|line| line.split('\t').next().unwrap())
            .collect::<Vec<_>>(),
        ["limits.js"]
    );
    crate::SEMANTICS_DROPS.with(|notes| {
        assert_eq!(
            &*notes.borrow(),
            &["SEMANTICS-DROPPED: 1 symbol(s) in limits.cjs"]
        );
        notes.borrow_mut().clear();
    });
    // This existing hook captures the actual drop-count line. The shared recovery
    // record's full stderr fields are independently pinned by semantics_dropped_cli.
}

#[test]
fn interrupted_committed_family_chunks_plain_retry_matches_fresh_graph_707() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("index.db");
    write_family(root.path(), " + 1");
    std::fs::write(
        root.path().join("outside.js"),
        "function outsideRefreshed() {}\n",
    )
    .unwrap();
    let mut store = SqliteStore::open(&db).unwrap();
    let reset = ResetHooks;
    TEST_EXTRACT_CHUNK_LIMITS.with(|limit| limit.set(Some((1, 1))));
    crate::TEST_INDEX_FAIL_AFTER.with(|point| point.set(Some("extraction chunk")));
    let error = index_path(&mut store, root.path()).expect_err("injected post-commit interruption");
    assert!(
        error
            .to_string()
            .contains("interrupted after extraction chunk")
    );
    drop(reset);
    drop(store);
    let mut store = SqliteStore::open(&db).unwrap();
    assert_ne!(
        store.meta_get_key("id_scheme").as_deref(),
        Some(wicked_estate_extract::SYMBOL_ID_SCHEME)
    );
    assert!(
        store.file_content("outside.js").unwrap().is_none(),
        "later chunk has not written"
    );
    let definitions = GraphRead::all_nodes(&store)
        .unwrap()
        .into_iter()
        .filter(|node| node.kind == NodeKind::Function && node.name == "approvalLimit")
        .count();
    assert_eq!(
        definitions, 2,
        "the complete family was committed before interruption"
    );
    assert_healthy_retry(&mut store, root.path());
    let mut fresh = SqliteStore::in_memory().unwrap();
    index_path(&mut fresh, root.path()).unwrap();
    assert_eq!(family_snapshot(&store), family_snapshot(&fresh));
    assert_eq!(
        sorted(GraphRead::all_nodes(&store).unwrap()),
        sorted(GraphRead::all_nodes(&fresh).unwrap())
    );
    assert_eq!(
        sorted(store.all_edges().unwrap()),
        sorted(fresh.all_edges().unwrap())
    );
}

fn protected_hint_only_slot_keeps_owner_while_family_progresses(typed: bool) {
    let root = tempfile::tempdir().unwrap();
    let source = "function approvalLimit(jsAmount) { const unused = helper(jsAmount); }\n";
    std::fs::write(root.path().join("limits.js"), source).unwrap();
    std::fs::write(
        root.path().join("helper.js"),
        "function helper(x) { return x; }\n",
    )
    .unwrap();
    let mut store = SqliteStore::in_memory().unwrap();
    index_path(&mut store, root.path()).unwrap();
    let slot =
        SymbolId::from("value synthetic ts-javascript . . . limits/approvalLimit().:local:unused:");
    assert_eq!(
        store.get_node(&slot).unwrap().unwrap().location.file,
        "limits.js",
        "real resolver emits the unused result slot"
    );
    let cache = wicked_estate_extract::treesitter::ExtractorCache::for_extensions(["js"]);
    let native = crate::base_extraction("limits.js", "js", source, &cache).unwrap();
    assert!(
        !native.nodes.iter().any(|n| n.symbol == slot),
        "this slot exists only in the native hint"
    );
    if typed {
        store
            .annotate(
                &slot,
                Annotation::new("requirement", "hint", "retain hint slot"),
            )
            .unwrap();
    } else {
        store
            .set_node_semantics(&slot, Some("retain hint slot"), Some("REQ-HINT"), None)
            .unwrap();
    }
    let semantics = store.node_semantics(&slot).unwrap();
    let annotations = store.annotations(&slot).unwrap();
    let mut previous_digests = FAMILY.map(|file| store.file_digest(file).unwrap());
    for revision in 1..=2 {
        std::fs::write(
            root.path().join("limits.js"),
            format!("function approvalLimit(jsAmount) {{ const unused = helper(jsAmount + {revision}); }}\n"),
        )
        .unwrap();
        std::fs::write(
            root.path().join("limits.cjs"),
            format!("function approvalLimit(other) {{ return other + {revision}; }}\n"),
        )
        .unwrap();
        index_path(&mut store, root.path()).unwrap();
        assert_protected_js_family_progress(&store, root.path());
        assert_eq!(
            store.get_node(&slot).unwrap().unwrap().location.file,
            "limits.js"
        );
        assert_eq!(store.node_semantics(&slot).unwrap(), semantics);
        assert_eq!(store.annotations(&slot).unwrap(), annotations);
        let current_digests = FAMILY.map(|file| store.file_digest(file).unwrap());
        for (old, new) in previous_digests.iter().zip(&current_digests) {
            assert_ne!(
                old, new,
                "hint-only protection must not freeze family indexing"
            );
        }
        previous_digests = current_digests;
    }
}

#[test]
fn semantic_claim_on_hint_only_result_keeps_owner_while_family_progresses_707() {
    protected_hint_only_slot_keeps_owner_while_family_progresses(false);
}

#[test]
fn typed_annotation_on_hint_only_result_keeps_owner_while_family_progresses_707() {
    protected_hint_only_slot_keeps_owner_while_family_progresses(true);
}

fn held_family_keeps_parked_refs_and_flow_edges(full: bool) {
    let root = tempfile::tempdir().unwrap();
    for file in FAMILY {
        std::fs::write(root.path().join(file), "function approvalLimit(x) { const pending = future(x); const out = helper(x); return out; }\n").unwrap();
    }
    std::fs::write(
        root.path().join("helper.js"),
        "function helper(x) { return x; }\n",
    )
    .unwrap();
    std::fs::write(root.path().join("unchanged.rs"), "fn anchor() {}\n").unwrap();
    let mut store = SqliteStore::in_memory().unwrap();
    index_path(&mut store, root.path()).unwrap();
    let before = family_snapshot(&store);
    let parked = sorted(store.unresolved_refs_for_name("future").unwrap());
    assert!(!parked.is_empty(), "real writer parks the future call");
    assert!(
        store
            .all_edges()
            .unwrap()
            .iter()
            .any(|edge| crate::is_flow_edge(edge)
                && edge
                    .location
                    .as_ref()
                    .is_some_and(|loc| FAMILY.contains(&loc.file.as_str()))
                && store
                    .get_node(&edge.source)
                    .unwrap()
                    .is_some_and(|node| node.location.file == "helper.js")),
        "the real writer creates a callee-sourced flow owned by the family"
    );
    std::fs::write(
        root.path().join("helper.js"),
        "// body-only edit\nfunction helper(x) { return x; }\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("future.js"),
        "function future(x) { return x; }\n",
    )
    .unwrap();
    if full {
        store.meta_set_key("indexed_version", "older");
    }
    let _fail = ReadFailGuard::new(root.path().join("limits.js"));
    index_path(&mut store, root.path()).unwrap();
    assert_eq!(
        family_snapshot(&store),
        before,
        "other-file refresh retains held-owner flows"
    );
    assert_eq!(
        sorted(store.unresolved_refs_for_name("future").unwrap()),
        parked,
        "backfill cannot consume held parked rows"
    );
    assert!(
        store.file_content("future.js").unwrap().is_some(),
        "unrelated work completes"
    );
}

#[test]
fn incremental_hold_keeps_parked_rows_and_callee_sourced_flow_707() {
    held_family_keeps_parked_refs_and_flow_edges(false);
}

#[test]
fn full_reextract_hold_keeps_parked_rows_and_callee_sourced_flow_707() {
    held_family_keeps_parked_refs_and_flow_edges(true);
}

#[test]
fn body_only_family_edit_replays_callers_without_extracting_them_707() {
    let root = tempfile::tempdir().unwrap();
    write_family(root.path(), "");
    let source = "function approvalLimit(jsAmount) { return jsAmount; }\nexport function utility(x) { return x; }\n";
    std::fs::write(root.path().join("limits.js"), source).unwrap();
    std::fs::write(root.path().join("caller.js"), "import { utility } from './limits.js';\nfunction caller(x) { const out = utility(x); return out; }\n").unwrap();
    let mut store = SqliteStore::in_memory().unwrap();
    index_path(&mut store, root.path()).unwrap();
    assert!(
        store
            .file_call_refs("caller.js")
            .unwrap()
            .is_some_and(|r| r.contains("utility"))
    );
    std::fs::write(
        root.path().join("limits.js"),
        format!("// body-only edit\n{source}"),
    )
    .unwrap();
    let reset = ResetHooks;
    TEST_MAX_EXTRACTIONS.with(|count| count.set(0));
    index_path(&mut store, root.path()).unwrap();
    TEST_MAX_EXTRACTIONS.with(|count| assert_eq!(count.get(), 2, "only the family is extracted"));
    drop(reset);
    let mut fresh = SqliteStore::in_memory().unwrap();
    index_path(&mut fresh, root.path()).unwrap();
    assert_eq!(
        sorted(GraphRead::all_nodes(&store).unwrap()),
        sorted(GraphRead::all_nodes(&fresh).unwrap())
    );
    assert_eq!(
        sorted(store.all_edges().unwrap()),
        sorted(fresh.all_edges().unwrap())
    );
}

#[test]
fn extra_rule_output_does_not_admit_a_skipped_native_family_member_707() {
    let root = tempfile::tempdir().unwrap();
    let rules = root.path().join(".wicked-estate-extractors");
    std::fs::create_dir(&rules).unwrap();
    std::fs::write(
        rules.join("marker.toml"),
        r#"[[rule]]
name = "marker"
file_glob = "limits.cjs"
pattern = '(?P<n>approvalLimit)'
[rule.emit_node]
id_template = "marker:{n}"
label_capture = "n"
kind = "synthetic"
node_scheme = "marker"
"#,
    )
    .unwrap();
    let mut store = seeded(root.path());
    let before = family_snapshot(&store);
    std::fs::write(
        root.path().join("limits.cjs"),
        format!(
            "function approvalLimit(x) {{ return x; }} //{}\n",
            "x".repeat(50_001)
        ),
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
            "rules-only output cannot replace the native family"
        );
        assert_retry_and_unrelated_progress(&store);
    }
}

fn forced_family_membership(route: &str) {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("limits.cjs"),
        "function approvalLimit(cjsAmount) { return cjsAmount; }\n",
    )
    .unwrap();
    std::fs::write(root.path().join("limits.js"), "import './dependency.js';\nfunction approvalLimit(jsAmount) { const result = target(jsAmount); return result; }\n").unwrap();
    std::fs::write(
        root.path().join("dependency.js"),
        "function target(value) { return value; }\n",
    )
    .unwrap();
    let mut store = SqliteStore::in_memory().unwrap();
    index_path(&mut store, root.path()).unwrap();
    match route {
        "importer" => std::fs::remove_file(root.path().join("dependency.js")).unwrap(),
        "value-flow" => {
            // A changed return signature forces extraction rather than recorded-ref replay.
            std::fs::write(
                root.path().join("dependency.js"),
                "function target(value) { return 5; }\n",
            )
            .unwrap();
        }
        "homonym" => {
            std::fs::write(
                root.path().join("other.js"),
                "function target(value) { return value; }\n",
            )
            .unwrap();
        }
        _ => panic!("unknown route"),
    }
    let before = family_snapshot(&store);
    // Classification succeeds. The write hook then removes the sibling that is scheduled
    // only by whole-family promotion; each append path must hold both members.
    let sibling = root.path().join("limits.cjs");
    let reset = ResetHooks;
    let mut called = false;
    TEST_INDEX_WRITE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            if !called {
                called = true;
                std::fs::remove_file(&sibling).unwrap();
            }
        }))
    });
    index_path(&mut store, root.path()).unwrap();
    drop(reset);
    let retry = store.meta_get_key("unreadable_files").unwrap_or_default();
    let paths: BTreeSet<_> = retry
        .lines()
        .map(|line| line.split('\t').next().unwrap())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from(FAMILY),
        "{route} promotes and retries the complete family"
    );
    // The external callee can legitimately change, but held nodes and source records cannot.
    let after = family_snapshot(&store);
    assert_eq!(after["nodes"], before["nodes"]);
    assert_eq!(after["files"], before["files"]);
    std::fs::write(
        root.path().join("limits.cjs"),
        "function approvalLimit(cjsAmount) { return cjsAmount; }\n",
    )
    .unwrap();
    index_path(&mut store, root.path()).unwrap();
    let mut fresh = SqliteStore::in_memory().unwrap();
    index_path(&mut fresh, root.path()).unwrap();
    assert_eq!(family_snapshot(&store), family_snapshot(&fresh));
}

#[test]
fn deleted_import_target_promotes_the_importers_complete_family_707() {
    forced_family_membership("importer");
}

#[test]
fn changed_callee_promotes_the_forced_callers_complete_family_707() {
    forced_family_membership("value-flow");
}

#[test]
fn homonym_second_pass_promotes_the_rebound_callers_complete_family_707() {
    forced_family_membership("homonym");
}

#[test]
fn conflicting_legacy_owner_claims_recover_loudly_without_freezing_call_flow_707() {
    use wicked_estate_core::flow::{
        FLOW_CONSTRUCTS_KEY, FlowEvidence, FlowSemantics, flow_evidence_of, flow_semantics_of,
    };

    struct LegacyModeReset;
    impl Drop for LegacyModeReset {
        fn drop(&mut self) {
            crate::js_family_migration_tests::LEGACY_MODE.with(|mode| mode.set(false));
        }
    }

    let root = tempfile::tempdir().unwrap();
    let cjs_source = "export function approvalLimit(cjsAmount) { return cjsAmount; }\n";
    let js_source = "export function approvalLimit(jsAmount) { return jsAmount; }\n";
    for (file, source) in [("limits.cjs", cjs_source), ("limits.js", js_source)] {
        std::fs::write(root.path().join(file), source).unwrap();
    }
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("index.db");
    let mut store = SqliteStore::open(&db).unwrap();
    {
        let _reset = LegacyModeReset;
        crate::js_family_migration_tests::LEGACY_MODE.with(|mode| mode.set(true));
        index_path(&mut store, root.path()).unwrap();
    }

    let bare = SymbolId::from("ts-javascript . . . limits/approvalLimit().");
    let observed_owner = store.get_node(&bare).unwrap().unwrap();
    assert_eq!(observed_owner.kind, NodeKind::Function);
    // Observe the winner; do not rely on the current batch's encounter order.
    let (other_file, other_parameter, other_source) = match observed_owner.location.file.as_str() {
        "limits.cjs" => ("limits.js", "jsAmount", js_source),
        "limits.js" => ("limits.cjs", "cjsAmount", cjs_source),
        file => panic!("unexpected legacy representative: {file}"),
    };
    let protected_parameter = crate::value_symbol(&bare, "param", other_parameter);
    let observed_parameter = store.get_node(&protected_parameter).unwrap().unwrap();
    assert_eq!(observed_parameter.location.file, other_file);
    assert_ne!(
        observed_parameter.location.file,
        observed_owner.location.file
    );
    assert_eq!(
        GraphRead::all_nodes(&store)
            .unwrap()
            .iter()
            .filter(|node| node.kind == NodeKind::Function && node.name == "approvalLimit")
            .count(),
        1,
        "the real legacy writer must produce the collapsed definition shape"
    );
    // The two real claim owners disagree about the shared prefix: the Function belongs to A,
    // but the distinct parameter suffix makes B's actual value slot survive beside it.
    for (id, requirement, description) in [
        (
            &bare,
            "REQ-FUNCTION-A",
            "belongs to the observed function owner",
        ),
        (
            &protected_parameter,
            "REQ-PARAMETER-B",
            "belongs to the other file's parameter",
        ),
    ] {
        store
            .set_node_semantics(
                id,
                Some(description),
                Some(requirement),
                Some(&ValidationClaim::new(true, "reviewer").unwrap()),
            )
            .unwrap();
        store
            .annotate(id, Annotation::new("requirement", requirement, description))
            .unwrap();
    }
    let function_fields = store.node_semantics(&bare).unwrap();
    let function_annotations = store.annotations(&bare).unwrap();
    let parameter_fields = store.node_semantics(&protected_parameter).unwrap();
    let parameter_annotations = store.annotations(&protected_parameter).unwrap();
    assert!(function_fields.is_some() && parameter_fields.is_some());
    assert!(!function_annotations.is_empty() && !parameter_annotations.is_empty());

    // #711 keeps the separate explicit-import limitation visible below. This caller uses
    // the existing same-file binding so recovery cannot hide broken call/value-flow writers.
    let caller_source =
        "export function useOther(input) { const out = approvalLimit(input); return out; }\n";
    let other_function = SymbolId::from(format!(
        "ts-javascript-collision-v1 . . . {other_file}/approvalLimit()."
    ));
    let derived_other_parameter = crate::value_symbol(&other_function, "param", other_parameter);
    let other_return = crate::value_symbol(&other_function, "return", "value");
    let caller = SymbolId::from("ts-javascript . . . limits/useOther().");
    let caller_argument = crate::value_symbol(&caller, "param", "input");
    let caller_result = crate::value_symbol(&caller, "local", "out");
    store.meta_set_key("id_scheme", "4");

    let owner_caller = SymbolId::from("ts-javascript . . . limits/useOwner().");
    let forwarder = SymbolId::from("ts-javascript . . . forward/forwardValue().");
    let owner_caller_source =
        "export function useOwner(input) { const out = approvalLimit(input); return out; }\n";
    let forward_source = "export function forwardValue(value) { return value; }\n";
    let mut previous_digests = FAMILY.map(|file| store.file_digest(file).unwrap());
    // Upgrade, two normal B edits, then two edits where A adopts B's retired parameter name.
    // Every iteration starts from a reopened store; there is no in-process reservation.
    for revision in 0..5 {
        std::fs::write(
            root.path().join(other_file),
            format!("// next revision {revision}\n{other_source}{caller_source}"),
        )
        .unwrap();
        // The future rename intentionally emits the exact retired slot ID under A's still-
        // protected bare function. Calling from A as well as into A exercises both sides:
        // call_value_flow derives the inbound parameter ID, but its missing-argument branch
        // (lib.rs:1308-1318) can actually recreate the old slot on A's call to forwardValue.
        let owner_source = if revision < 3 {
            let original = if observed_owner.location.file == "limits.cjs" {
                cjs_source
            } else {
                js_source
            };
            format!("// owner revision {revision}\n{original}")
        } else {
            std::fs::write(root.path().join("forward.js"), forward_source).unwrap();
            format!(
                "import {{ forwardValue }} from './forward.js';\n// owner revision {revision}\nexport function approvalLimit({other_parameter}) {{ const forwarded = forwardValue({other_parameter}); return forwarded; }}\n{owner_caller_source}"
            )
        };
        std::fs::write(
            root.path().join(&observed_owner.location.file),
            &owner_source,
        )
        .unwrap();
        crate::SEMANTICS_DROPS.with(|notes| notes.borrow_mut().clear());
        crate::JS_ID_RECOVERY_MESSAGES.with(|notes| notes.borrow_mut().clear());
        index_path(&mut store, root.path()).unwrap();
        assert_eq!(
            store.get_node(&bare).unwrap().unwrap().location.file,
            observed_owner.location.file
        );
        assert_eq!(
            store
                .get_node(&other_function)
                .unwrap()
                .unwrap()
                .location
                .file,
            other_file
        );
        assert_eq!(store.node_semantics(&bare).unwrap(), function_fields);
        assert_eq!(store.annotations(&bare).unwrap(), function_annotations);
        assert!(store.get_node(&protected_parameter).unwrap().is_none());
        assert!(
            store
                .node_semantics(&protected_parameter)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.annotations(&protected_parameter).unwrap(),
            parameter_annotations,
            "typed rows remain at the retired ID; never silently transfer them to B's new slot"
        );
        assert_eq!(
            store
                .get_node(&derived_other_parameter)
                .unwrap()
                .unwrap()
                .location
                .file,
            other_file,
        );
        assert!(
            store
                .annotations(&derived_other_parameter)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .node_semantics(&derived_other_parameter)
                .unwrap()
                .is_none_or(|fields| { fields == wicked_estate_core::NodeSemantics::default() })
        );
        if revision == 0 {
            crate::JS_ID_RECOVERY_MESSAGES.with(|notes| {
                let messages = notes.borrow();
                assert!(messages.iter().any(|line| {
                    line.contains(protected_parameter.as_str())
                        // The retired slot itself embeds the bare ID once; require a second
                        // explicit owner mention rather than passing on that substring alone.
                        && line.matches(bare.as_str()).count() >= 2
                }), "actual recovery warning must name the retiring slot and the conflicting protected owner: {messages:?}");
            });
            crate::SEMANTICS_DROPS.with(|notes| {
                assert_eq!(
                    &*notes.borrow(),
                    &[format!("SEMANTICS-DROPPED: 1 symbol(s) in {other_file}")]
                );
            });
            // SEMANTICS_DROPS captures the actual count, not the recovery field text.
            // The shared recovery formatter and real CLI tests independently verify those fields.
            // Do not claim the saved fields below are a captured stderr transcript.
            let dropped = parameter_fields.as_ref().unwrap();
            assert_eq!(dropped.requirement.as_deref(), Some("REQ-PARAMETER-B"));
            assert_eq!(
                dropped.description.as_deref(),
                Some("belongs to the other file's parameter")
            );
        } else {
            crate::SEMANTICS_DROPS.with(|notes| assert!(notes.borrow().is_empty()));
        }
        crate::SEMANTICS_DROPS.with(|notes| notes.borrow_mut().clear());
        crate::JS_ID_RECOVERY_MESSAGES.with(|notes| notes.borrow_mut().clear());
        let edges = store.all_edges().unwrap();
        assert!(
            edges.iter().any(|edge| {
                edge.kind == wicked_estate_core::EdgeKind::Calls
                    && edge.source == caller
                    && edge.target == other_function
                    && edge
                        .location
                        .as_ref()
                        .is_some_and(|loc| loc.file == other_file)
            }),
            "the same-file call must resolve to B: {edges:?}"
        );
        assert!(
            !edges.iter().any(|edge| {
                edge.kind == wicked_estate_core::EdgeKind::Calls
                    && edge.source == caller
                    && edge.target == bare
            }),
            "B's caller must never bind A's bare function: {edges:?}"
        );
        let has_construct = |edge: &wicked_estate_core::Edge, name: &str| {
            edge.metadata
                .get(FLOW_CONSTRUCTS_KEY)
                .and_then(|v| v.as_array())
                .is_some_and(|items| items.iter().any(|v| v.as_str() == Some(name)))
        };
        for (source, target, construct) in [
            (&derived_other_parameter, &caller_argument, "call_argument"),
            (&caller_result, &other_return, "call_result"),
        ] {
            assert!(
                edges.iter().any(|edge| {
                    crate::is_flow_edge(edge)
                        && edge.source == *source
                        && edge.target == *target
                        && has_construct(edge, construct)
                        && flow_semantics_of(edge).contains(&FlowSemantics::ValuePreserving)
                        && flow_evidence_of(edge).contains(&FlowEvidence::CallDerived)
                        && edge
                            .location
                            .as_ref()
                            .is_some_and(|loc| loc.file == other_file)
                }),
                "missing actual {construct} hop: {source} -> {target}"
            );
        }
        assert!(
            edges.iter().any(|edge| {
                crate::is_flow_edge(edge)
                    && edge.source == other_return
                    && edge.target == derived_other_parameter
                    && flow_semantics_of(edge).contains(&FlowSemantics::ValuePreserving)
                    && edge
                        .location
                        .as_ref()
                        .is_some_and(|loc| loc.file == other_file)
            }),
            "B's real return depends on its new ordinary parameter, without an identity lookup extension"
        );
        if revision >= 3 {
            assert!(
                edges.iter().any(|edge| {
                    edge.kind == wicked_estate_core::EdgeKind::Calls
                        && edge.source == owner_caller
                        && edge.target == bare
                        && edge
                            .location
                            .as_ref()
                            .is_some_and(|loc| loc.file == observed_owner.location.file)
                }),
                "the real caller still resolves A after its parameter is withheld"
            );
            assert!(
                edges.iter().any(|edge| {
                    edge.kind == wicked_estate_core::EdgeKind::Calls
                        && edge.source == bare
                        && edge.target == forwarder
                        && edge
                            .location
                            .as_ref()
                            .is_some_and(|loc| loc.file == observed_owner.location.file)
                }),
                "A's outgoing call stays resolved while its orphan argument slot is withheld"
            );
            assert!(
                !edges
                    .iter()
                    .any(|edge| edge.source == protected_parameter
                        || edge.target == protected_parameter),
                "no graph edge may use the withheld retired slot"
            );
            assert!(
                store.get_node(&protected_parameter).unwrap().is_none(),
                "native extraction and call-derived nodes must not resurrect the orphan ID"
            );
            assert!(
                store
                    .node_semantics(&protected_parameter)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                store.annotations(&protected_parameter).unwrap(),
                parameter_annotations
            );
            assert_eq!(store.node_semantics(&bare).unwrap(), function_fields);
            assert_eq!(store.annotations(&bare).unwrap(), function_annotations);
            assert_eq!(
                store.file_content("forward.js").unwrap().as_deref(),
                Some(forward_source)
            );
        }
        assert_eq!(store.meta_get_key("unreadable_files").as_deref(), Some(""));
        for file in FAMILY {
            let current_source = std::fs::read_to_string(root.path().join(file)).unwrap();
            assert_eq!(
                store.file_content(file).unwrap().as_deref(),
                Some(current_source.as_str())
            );
        }
        let current_digests = FAMILY.map(|file| store.file_digest(file).unwrap());
        assert!(current_digests.iter().all(Option::is_some));
        if revision > 0 {
            for (old, new) in previous_digests.iter().zip(&current_digests) {
                assert_ne!(
                    old, new,
                    "neither conflicting claim owner can freeze its family"
                );
            }
        }
        previous_digests = current_digests;
        drop(store);
        store = SqliteStore::open(&db).unwrap();
    }
}

#[test]
fn removed_repeated_bare_definition_does_not_give_its_claims_to_the_remaining_capture_707() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("index.db");
    let first = "function total(input) { return input + 1; }\n";
    let last = "function total(input) { return input + 2; }\n";
    std::fs::write(root.path().join("sum.js"), format!("{first}{last}")).unwrap();
    let mut store = SqliteStore::open(&db).unwrap();
    index_path(&mut store, root.path()).unwrap();
    let bare = SymbolId::from("ts-javascript . . . sum/total().");
    let split = SymbolId::from("ts-javascript-collision-v1 . . . sum.js/total().");
    let observed = store.get_node(&bare).unwrap().unwrap();
    assert_eq!(observed.location.span.start_line, 1);
    assert_eq!(
        GraphRead::all_nodes(&store)
            .unwrap()
            .iter()
            .filter(|node| node.kind == NodeKind::Function && node.name == "total")
            .count(),
        1,
        "the real native writer keeps its last same-file capture"
    );
    store
        .set_node_semantics(
            &bare,
            Some("belongs to the removed final capture"),
            Some("REQ-LAST-CAPTURE"),
            None,
        )
        .unwrap();
    store
        .annotate(
            &bare,
            Annotation::new(
                "requirement",
                "last-capture",
                "belongs to the removed final capture",
            ),
        )
        .unwrap();
    let annotations = store.annotations(&bare).unwrap();
    let mut previous_digest = store.file_digest("sum.js").unwrap();
    for revision in 1..=2 {
        drop(store);
        store = SqliteStore::open(&db).unwrap();
        let source = format!("{first}// revision {revision}\n");
        std::fs::write(root.path().join("sum.js"), &source).unwrap();
        crate::SEMANTICS_DROPS.with(|notes| notes.borrow_mut().clear());
        crate::JS_ID_RECOVERY_MESSAGES.with(|notes| notes.borrow_mut().clear());
        index_path(&mut store, root.path()).unwrap();
        assert!(store.get_node(&bare).unwrap().is_none());
        assert_eq!(store.annotations(&bare).unwrap(), annotations);
        assert!(store.node_semantics(&bare).unwrap().is_none());
        assert_eq!(
            store.get_node(&split).unwrap().unwrap().location.file,
            "sum.js"
        );
        assert!(store.annotations(&split).unwrap().is_empty());
        assert!(
            store
                .node_semantics(&split)
                .unwrap()
                .is_none_or(|fields| fields == wicked_estate_core::NodeSemantics::default())
        );
        assert_eq!(
            store.file_content("sum.js").unwrap().as_deref(),
            Some(source.as_str())
        );
        let digest = store.file_digest("sum.js").unwrap();
        assert_ne!(digest, previous_digest);
        previous_digest = digest;
        assert!(
            store
                .meta_get_key("unreadable_files")
                .unwrap_or_default()
                .is_empty()
        );
        if revision == 1 {
            crate::JS_ID_RECOVERY_MESSAGES.with(|notes| {
                assert!(
                    notes
                        .borrow()
                        .iter()
                        .any(|line| line.contains(bare.as_str()) && line.contains("ambiguous"))
                )
            });
            crate::SEMANTICS_DROPS.with(|notes| {
                assert_eq!(
                    &*notes.borrow(),
                    &["SEMANTICS-DROPPED: 1 symbol(s) in sum.js".to_string()]
                )
            });
        } else {
            crate::SEMANTICS_DROPS.with(|notes| assert!(notes.borrow().is_empty()));
        }
    }
}

#[test]
fn explicit_import_of_same_stem_javascript_exports_binds_only_its_file_711() {
    // #711: after the same-stem identities split (#712), the explicit extension
    // must bind only its requested file, never another family member.
    let root = tempfile::tempdir().unwrap();
    for file in FAMILY {
        std::fs::write(
            root.path().join(file),
            "export function approvalLimit(amount) { return amount; }\n",
        )
        .unwrap();
    }
    std::fs::write(
        root.path().join("main.js"),
        "import { approvalLimit } from './limits.js';\nexport function useOther(input) { const out = approvalLimit(input); return out; }\n",
    )
    .unwrap();
    let mut store = SqliteStore::in_memory().unwrap();
    index_path(&mut store, root.path()).unwrap();
    let bare = SymbolId::from("ts-javascript . . . limits/approvalLimit().");
    let other_function =
        SymbolId::from("ts-javascript-collision-v1 . . . limits.js/approvalLimit().");
    let caller = SymbolId::from("ts-javascript . . . main/useOther().");
    assert_eq!(
        store.get_node(&bare).unwrap().unwrap().location.file,
        "limits.cjs"
    );
    assert_eq!(
        store
            .get_node(&other_function)
            .unwrap()
            .unwrap()
            .location
            .file,
        "limits.js"
    );
    assert!(store.get_node(&caller).unwrap().is_some());
    assert!(
        crate::recorded_call_refs(&store, "main.js")
            .unwrap()
            .expect("the real writer stores readable call refs")
            .iter()
            .any(|reference| { reference.from == caller && reference.raw_name == "approvalLimit" }),
        "the real extractor retains the call to resolve"
    );
    let edges = store.all_edges().unwrap();
    let targets: Vec<_> = edges
        .iter()
        .filter(|edge| edge.kind == wicked_estate_core::EdgeKind::Calls && edge.source == caller)
        .map(|edge| edge.target.clone())
        .collect();
    assert_eq!(
        targets.as_slice(),
        std::slice::from_ref(&other_function),
        "the explicit import binds only its file: {edges:?}"
    );
    let edge = edges
        .iter()
        .find(|edge| edge.kind == wicked_estate_core::EdgeKind::Calls && edge.source == caller)
        .unwrap();
    assert_eq!(edge.resolved_by, "import-map-resolver");
    assert_eq!(edge.provenance, wicked_estate_core::Provenance::ImportMap);
    assert_eq!(edge.confidence.get(), 0.63);
    assert_eq!(
        edge.metadata.get("via").and_then(serde_json::Value::as_str),
        Some("import-map")
    );
    let source = store.file_content("main.js").unwrap().unwrap();
    let expression = "approvalLimit(input)";
    let start = source.find(expression).unwrap();
    let site = edge.location.as_ref().unwrap();
    assert_eq!(site.file, "main.js");
    assert_eq!(site.span.start_line, 1);
    assert_eq!(site.span.start_byte as usize, start);
    assert_eq!(site.span.end_byte as usize, start + expression.len());
    index_path(&mut store, root.path()).unwrap();
    let replay: Vec<_> = store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| edge.kind == wicked_estate_core::EdgeKind::Calls && edge.source == caller)
        .collect();
    assert_eq!(replay.len(), 1);
    assert_eq!(
        replay[0], *edge,
        "unchanged indexing preserves the exact intended edge"
    );
}
