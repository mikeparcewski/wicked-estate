//! The memory engine on a live Postgres store (team mode, scope items B1, B5 and B6).
//!
//! B1: a store many hosts write keeps no `.memext` sidecar. A per-host sidecar sees only its own
//! host's writes, so one host's consolidation missed what another host captured; candidates now
//! come from a kind-indexed scan of the shared store. B6: the engine's round trip (capture,
//! recall, reinforce, consolidate, approve, erase) on Postgres. B5: an engine on a read-only open
//! reads the store and writes nothing.
//!
//! Needs `--features postgres` and `TEST_POSTGRES_URL`; skips without them (the repo convention).
//! Every test gets a schema of its own.

#![cfg(feature = "postgres")]

use wicked_estate_memory::{MemoryEngine, ScopeFilter};
use wicked_estate_memory_core::{ApproveOutcome, Facets, MemKind, Memory, Scope, Tier};
use wicked_estate_store::{DomainStore, PgSchema, PostgresStore};

/// The team database URL and a fresh schema for one test, or `None` (skip) without a database.
fn team(test: &str) -> Option<(String, PgSchema)> {
    let url = std::env::var("TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty());
    // A CI step that sets REQUIRE_POSTGRES_TESTS fails instead of skipping.
    if url.is_none() && std::env::var_os("REQUIRE_POSTGRES_TESTS").is_some() {
        panic!(
            "postgres_engine::{test}: REQUIRE_POSTGRES_TESTS is set but TEST_POSTGRES_URL is not"
        );
    }
    let Some(url) = url else {
        eprintln!("postgres_engine::{test}: TEST_POSTGRES_URL not set — skipping");
        return None;
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = PgSchema::parse(&format!("pgm_{test}_{}_{nanos}", std::process::id())).unwrap();
    eprintln!("postgres_engine::{test}: running on a live Postgres");
    Some((url, schema))
}

fn writable(url: &str, schema: &PgSchema) -> Box<dyn DomainStore> {
    Box::new(PostgresStore::open(url, schema).expect("writable Postgres open"))
}

/// The engine one host opens on the team store, with its would-be sidecar at `ext`.
fn host(url: &str, schema: &PgSchema, ext: &std::path::Path) -> MemoryEngine {
    MemoryEngine::with_backend(writable(url, schema), ext.to_str().unwrap()).expect("engine")
}

fn contents(eng: &MemoryEngine, query: &str, scope: &Scope) -> Vec<String> {
    eng.recall(query, ScopeFilter::Ancestors(scope), &[], 4000, 10)
        .expect("recall")
        .into_iter()
        .map(|r| r.content)
        .collect()
}

/// B1: host B opened the store before host A captured anything. Every consolidation pass on B
/// (reflect, promote, archive) must still see A's memories, and no host writes a sidecar file.
#[test]
fn every_host_consolidates_what_another_host_captured() {
    let Some((url, schema)) = team("b1") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut b = host(&url, &schema, &dir.path().join("b.db"));
    let mut a = host(&url, &schema, &dir.path().join("a.db"));

    // Reflect: A's episode is distilled by B.
    let reflect_scope = Scope::parse("project:b1-reflect");
    a.capture(&Memory::new(
        MemKind::Episode,
        Tier::Episodic,
        reflect_scope.clone(),
        "Alice prefers oat milk. She uses Stripe.",
        1,
    ))
    .unwrap();
    let facts = b.reflect(&reflect_scope, 2).unwrap();
    assert!(
        facts >= 1,
        "host B distilled {facts} facts from the episode host A captured"
    );

    // Promote: a fact A captured and reinforced is promoted by B.
    let promote_scope = Scope::parse("project:b1-promote");
    let fact = Memory::new(
        MemKind::Fact,
        Tier::Semantic,
        promote_scope.clone(),
        "retry with idempotency keys",
        1,
    );
    a.capture(&fact).unwrap();
    for _ in 0..6 {
        a.reinforce(&fact.symbol(), true, 2).unwrap();
    }
    let skills = b.promote_skills(&promote_scope, 5, 0.3, 3).unwrap();
    assert_eq!(
        skills, 1,
        "host B promoted the fact host A reinforced to a skill"
    );

    // Archive: an aged, unreinforced memory A captured is archived by B.
    let archive_scope = Scope::parse("project:b1-archive");
    let now = 400 * 86_400;
    a.capture(&Memory::new(
        MemKind::Episode,
        Tier::Episodic,
        archive_scope.clone(),
        "an old note nobody recalled",
        1,
    ))
    .unwrap();
    let archived = b.archive(&archive_scope, 30 * 86_400, 0.5, now).unwrap();
    assert!(
        archived >= 1,
        "host B archived {archived} of host A's aged memories"
    );

    for name in ["a.db.memext", "b.db.memext"] {
        assert!(
            !dir.path().join(name).exists(),
            "a Postgres-backed engine wrote a local sidecar ({name})"
        );
    }
}

/// B6: the engine round trip on Postgres, with a second host reading what the first wrote.
#[test]
fn memory_engine_round_trip_on_postgres() {
    let Some((url, schema)) = team("b6") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut eng = host(&url, &schema, &dir.path().join("one.db"));
    let other = host(&url, &schema, &dir.path().join("two.db"));
    let scope = Scope::parse("project:b6");

    // Capture + recall (both hosts).
    let fact = Memory::new(
        MemKind::Fact,
        Tier::Semantic,
        scope.clone(),
        "The zqledger settles nightly at the close.",
        1,
    );
    eng.capture(&fact).unwrap();
    for (who, host) in [("writer", &eng), ("other host", &other)] {
        assert!(
            contents(host, "zqledger", &scope)
                .iter()
                .any(|c| c.contains("settles nightly")),
            "{who} recalls the captured fact"
        );
    }

    // Reinforce: the counts land in the store.
    eng.reinforce(&fact.symbol(), true, 2).unwrap();
    eng.reinforce(&fact.symbol(), false, 3).unwrap();
    let stored = other
        .all_memories()
        .unwrap()
        .into_iter()
        .find(|m| m.symbol() == fact.symbol())
        .expect("the fact is in the store");
    assert_eq!((stored.reinforce_pos, stored.reinforce_total), (1, 2));

    // Consolidate: a full pass distils an episode.
    eng.capture(&Memory::new(
        MemKind::Episode,
        Tier::Episodic,
        scope.clone(),
        "Bob deploys on Fridays. He uses Terraform.",
        4,
    ))
    .unwrap();
    let report = eng.consolidate(&scope, 5).unwrap();
    assert!(report.new_facts >= 1, "consolidate distilled: {report:?}");

    // Approve: a memory proposal becomes an active, recallable memory.
    let mut provenance = std::collections::BTreeMap::new();
    provenance.insert("scope".to_string(), scope.as_path());
    let proposal = eng
        .submit_proposal(
            "memory",
            serde_json::json!({ "content": "The zqvault rotates keys weekly.", "tier": "semantic" }),
            Facets::default(),
            provenance,
            6,
        )
        .unwrap();
    let outcome = eng.approve_proposal(&proposal, 7).unwrap();
    assert!(
        matches!(outcome, ApproveOutcome::Promoted { .. }),
        "{outcome:?}"
    );
    assert!(
        contents(&other, "zqvault", &scope)
            .iter()
            .any(|c| c.contains("rotates keys")),
        "the approved memory is recallable from another host"
    );

    // Erase: one by id, then the whole scope.
    assert_eq!(eng.erase_id(&fact.symbol().0).unwrap(), Some(fact.symbol()));
    assert!(contents(&other, "zqledger", &scope).is_empty());
    assert!(eng.erase(&scope.as_path()).unwrap() >= 2);
    assert!(
        other
            .all_memories()
            .unwrap()
            .iter()
            .all(|m| !scope.is_ancestor_of(&m.scope)),
        "nothing left in the erased scope"
    );
}

/// B5: an engine on a read-only open answers reads and refuses every write at the server.
#[test]
fn an_engine_on_a_read_only_open_reads_and_never_writes() {
    let Some((url, schema)) = team("b5") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut writer = host(&url, &schema, &dir.path().join("w.db"));
    let scope = Scope::parse("project:b5");
    writer
        .capture(&Memory::new(
            MemKind::Fact,
            Tier::Semantic,
            scope.clone(),
            "The zqbatch posts at midnight.",
            1,
        ))
        .unwrap();

    let ro_store = PostgresStore::open_readonly(&url, &schema).expect("read-only open");
    let ext = dir.path().join("ro.db");
    let mut ro = MemoryEngine::with_backend(Box::new(ro_store), ext.to_str().unwrap()).unwrap();
    assert!(
        contents(&ro, "zqbatch", &scope)
            .iter()
            .any(|c| c.contains("posts at midnight")),
        "the read-only engine recalls"
    );
    let refused = ro.capture(&Memory::new(
        MemKind::Fact,
        Tier::Semantic,
        scope.clone(),
        "a write that must not land",
        2,
    ));
    assert!(refused.is_err(), "a read-only engine wrote to the store");
    assert_eq!(writer.all_memories().unwrap().len(), 1);
    assert!(!dir.path().join("ro.db.memext").exists());
}

/// Submit a `knowledge` proposal on `eng`; its id.
fn knowledge_proposal(eng: &mut MemoryEngine) -> String {
    eng.submit_proposal(
        "knowledge",
        serde_json::json!({ "content": "refunds over 500 need a manager", "source": "docs/refunds.md" }),
        Facets::default(),
        std::collections::BTreeMap::new(),
        1,
    )
    .unwrap()
}

fn pending(eng: &MemoryEngine, id: &str) -> bool {
    eng.list_proposals(
        Some("knowledge"),
        Some(wicked_estate_memory_core::ProposalState::Pending),
    )
    .unwrap()
    .iter()
    .any(|p| p.id == id)
}

/// C9: with memory on a shared Postgres store, a knowledge approval whose knowledge store is not
/// declared shared is refused before the knowledge writer runs, and the proposal stays pending.
/// Applied, it would exist on the approving host alone while every host sees it approved.
#[test]
fn a_knowledge_approval_on_shared_memory_is_refused_without_shared_knowledge() {
    let Some((url, schema)) = team("c9") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut eng = host(&url, &schema, &dir.path().join("c9.db"));
    let pid = knowledge_proposal(&mut eng);
    let mut wrote = false;
    let refused = eng.approve_proposal_with_knowledge(&pid, 2, &mut |_, _| {
        wrote = true;
        Ok("knowledge:local-node".to_string())
    });
    assert!(
        !wrote,
        "the knowledge writer ran: the approval was applied on this host only"
    );
    let why = refused.expect_err("refused").to_string();
    assert!(
        why.contains("shared Postgres") && why.contains("WICKED_KNOWLEDGE_DB"),
        "names both stores and the fix: {why}"
    );
    assert!(pending(&eng, &pid), "the proposal stays pending");
}

/// C9: once the host declares a shared knowledge store, the same approval is applied.
#[test]
fn a_knowledge_approval_on_shared_memory_applies_to_a_shared_knowledge_store() {
    let Some((url, schema)) = team("c9ok") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut eng =
        host(&url, &schema, &dir.path().join("c9ok.db")).with_knowledge_store(true, "postgres://…");
    let pid = knowledge_proposal(&mut eng);
    let mut wrote = false;
    let outcome = eng
        .approve_proposal_with_knowledge(&pid, 2, &mut |_, _| {
            wrote = true;
            Ok("knowledge:team-node".to_string())
        })
        .expect("approved into the shared knowledge store");
    assert!(wrote && matches!(outcome, ApproveOutcome::Promoted { .. }));
    assert!(!pending(&eng, &pid));
}
