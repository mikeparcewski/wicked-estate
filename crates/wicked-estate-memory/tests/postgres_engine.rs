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

/// An embedder that marks its progress for the #737 race tests: it counts its calls and raises
/// `started` on each; the first call after `armed` is raised first waits (at most 2 s) for `hold`
/// to be raised. Each call also takes 20 ms, so a pass is long enough for another host's write to
/// land in it.
#[derive(Default, Clone)]
struct Probe {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    started: std::sync::Arc<std::sync::atomic::AtomicBool>,
    armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    hold: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// Wait (at most 2 s) until `flag` is raised; whether it was.
fn wait_until(flag: &std::sync::atomic::AtomicBool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !flag.load(std::sync::atomic::Ordering::SeqCst) {
        if std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    true
}

struct ProbeEmbedder(wicked_estate_retrieve::HashEmbedder, Probe);

impl ProbeEmbedder {
    fn boxed(probe: &Probe) -> Box<Self> {
        Box::new(Self(
            wicked_estate_retrieve::HashEmbedder::new(256),
            probe.clone(),
        ))
    }
}

impl wicked_estate_retrieve::Embedder for ProbeEmbedder {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn embed(&self, text: &str) -> Vec<f32> {
        use std::sync::atomic::Ordering;
        self.1.calls.fetch_add(1, Ordering::SeqCst);
        self.1.started.store(true, Ordering::SeqCst);
        if let (true, Some(hold)) = (self.1.armed.swap(false, Ordering::SeqCst), &self.1.hold) {
            wait_until(hold);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        self.0.embed(text)
    }
    fn dim(&self) -> usize {
        self.0.dim()
    }
}

/// #737: `memory.reflect` on one host and an erase of the same scope on another must come out
/// as if one ran after the other: either way the scope is empty afterwards. Unserialized, the
/// reflect read the episodes, the erase removed them, and the reflect then wrote the facts and
/// entities it derived back into the erased scope. The erase is sent once the reflect has read
/// the episodes and begun writing (its first embedding), and the reflect waits there until the
/// erase is being sent, so every round is that race.
#[test]
fn a_reflect_racing_an_erase_on_another_host_leaves_the_scope_erased() {
    use std::sync::atomic::Ordering;
    use wicked_estate_memory_core::MemoryApi;
    let Some((url, schema)) = team("r737") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let erasing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probe = Probe {
        hold: Some(erasing.clone()),
        ..Probe::default()
    };
    let mut reflector =
        host(&url, &schema, &dir.path().join("a.db")).with_embedder(ProbeEmbedder::boxed(&probe));
    let mut eraser = host(&url, &schema, &dir.path().join("b.db"));
    for round in 0..3 {
        let scope = Scope::parse(&format!("project:r737-{round}"));
        for i in 0..12 {
            reflector
                .capture(&Memory::new(
                    MemKind::Episode,
                    Tier::Episodic,
                    scope.clone(),
                    format!("Alice{i} prefers oat milk. She uses Stripe{i}."),
                    1,
                ))
                .unwrap();
        }
        probe.started.store(false, Ordering::SeqCst);
        erasing.store(false, Ordering::SeqCst);
        probe.armed.store(true, Ordering::SeqCst);
        let before = probe.calls.load(Ordering::SeqCst);
        std::thread::scope(|s| {
            let reflecting = s.spawn(|| MemoryApi::reflect(&mut reflector, &scope.as_path(), 2));
            assert!(
                wait_until(&probe.started),
                "round {round}: the reflect began writing"
            );
            erasing.store(true, Ordering::SeqCst);
            eraser.erase(&scope.as_path()).expect("erase");
            reflecting.join().unwrap().expect("reflect");
        });
        assert!(
            probe.calls.load(Ordering::SeqCst) > before,
            "round {round}: the reflect derived and wrote memories"
        );
        let left: Vec<String> = eraser
            .all_memories()
            .unwrap()
            .into_iter()
            .filter(|m| scope.is_ancestor_of(&m.scope))
            .map(|m| m.content)
            .collect();
        assert!(
            left.is_empty(),
            "round {round}: the reflect wrote {} memories into the erased scope: {left:?}",
            left.len()
        );
    }
}

/// #737: two hosts applying different versions of one pack at once must leave exactly one
/// version's memories. Unserialized, both read the old version's set, each wrote its own rows and
/// removed only the old ones, and the store kept the union of both versions. Host A's first
/// write waits (at most 2 s) until host B has read the pack and begun writing, so every round is
/// that race; serialized, B cannot begin until A commits, and A goes on after the bound.
#[test]
fn two_hosts_applying_one_pack_leave_one_version() {
    use wicked_estate_memory::{PackMemory, PackRef, apply_pack_memories, pack_memories};
    let Some((url, schema)) = team("p737") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let rows = |prefix: &str| -> Vec<PackMemory> {
        (0..6)
            .map(|i| {
                PackMemory::new(
                    format!("{prefix}{i}"),
                    MemKind::Fact,
                    Tier::Semantic,
                    format!("rule {prefix}{i}: the cache warms at boot"),
                )
            })
            .collect()
    };
    for round in 0..2 {
        let b_probe = Probe::default();
        let a_probe = Probe {
            hold: Some(b_probe.started.clone()),
            ..Probe::default()
        };
        a_probe
            .armed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut seed = host(&url, &schema, &dir.path().join("s.db"));
        let pack = format!("p737r{round}");
        apply_pack_memories(&mut seed, &PackRef::new(&pack, "team", "1"), &rows("s")).unwrap();
        let mut a = host(&url, &schema, &dir.path().join("a.db"))
            .with_embedder(ProbeEmbedder::boxed(&a_probe));
        let mut b = host(&url, &schema, &dir.path().join("b.db"))
            .with_embedder(ProbeEmbedder::boxed(&b_probe));
        std::thread::scope(|s| {
            let (pa, pb) = (pack.clone(), pack.clone());
            let ta =
                s.spawn(|| apply_pack_memories(&mut a, &PackRef::new(pa, "team", "2"), &rows("a")));
            // B starts once A is inside its application (A's first embedding).
            assert!(wait_until(&a_probe.started), "round {round}: A began");
            let tb =
                s.spawn(|| apply_pack_memories(&mut b, &PackRef::new(pb, "team", "3"), &rows("b")));
            ta.join().unwrap().expect("host A applied");
            tb.join().unwrap().expect("host B applied");
        });
        let ids: Vec<String> = pack_memories(&seed, &pack)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            ids,
            ["b0", "b1", "b2", "b3", "b4", "b5"],
            "round {round}: one version, the last applied"
        );
    }
}

/// A memory longer than a Postgres B-tree entry (2704 bytes) is captured and recalled, at two
/// sizes: over the B-tree limit, and over the 8191-byte index-row limit. Memory content is the
/// node name, so a plain B-tree index on `nodes.name` refused both (the store DDL fix, a hash
/// index plus a short folded prefix, ships with pg-k's knowledge change).
#[test]
fn a_memory_longer_than_a_btree_entry_is_captured_and_recalled() {
    let Some((url, schema)) = team("long") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut a = host(&url, &schema, &dir.path().join("a.db"));
    let b = host(&url, &schema, &dir.path().join("b.db"));
    // Incompressible text: Postgres compresses an index entry before the size check, so a
    // repetitive one passes the limit by shrinking.
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut words = |n: usize| -> String {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                format!("{x:016x}")
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    for (label, n) in [("zanzibar", 240), ("quixote", 720)] {
        let scope = Scope::parse(&format!("project:long-{label}"));
        let content = format!("{label} runbook: {}", words(n));
        assert!(content.len() > 2704, "{} bytes", content.len());
        let m = Memory::new(MemKind::Fact, Tier::Semantic, scope.clone(), &content, 1);
        a.capture(&m)
            .unwrap_or_else(|e| panic!("a {}-byte memory is captured: {e}", content.len()));
        assert_eq!(
            contents(&b, &format!("{label} runbook"), &scope),
            vec![content.clone()],
            "another host recalls the {}-byte memory whole",
            content.len()
        );
    }
}
