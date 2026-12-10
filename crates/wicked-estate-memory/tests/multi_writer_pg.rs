//! Multi-writer safety of the memory engine on one shared Postgres store (scope item B2).
//!
//! Several engines, each with its own `PostgresStore` handle and sidecar (as separate hosts of a
//! team would have), race on ONE record. Every read-modify-write (reinforce, approve, reject,
//! erase) must behave as if the writers ran one after another: no lost reinforcement, a proposal
//! decided exactly once (one policy hand-off), and an erased memory never written back.
//!
//! Runs with `--features postgres` and `TEST_POSTGRES_URL`; skips otherwise (the repo
//! convention). Every run writes to a schema of its own.
#![cfg(feature = "postgres")]

use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;
use wicked_estate_core::SymbolId;
use wicked_estate_memory::MemoryEngine;
use wicked_estate_memory_core::{
    ApproveOutcome, Facets, MemKind, Memory, ProposalState, Scope, Tier,
};
use wicked_estate_store::{PgSchema, PgStoreKind, PostgresStore};

/// Racing writers. The process pool holds 8 connections; each writer uses one at a time.
const WRITERS: usize = 6;
/// Independent races per test: each must come out serial.
const ROUNDS: usize = 5;

struct Pg {
    url: String,
    schema: PgSchema,
    dir: tempfile::TempDir,
}

fn pg(test: &str) -> Option<Pg> {
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("multi_writer_pg::{test}: TEST_POSTGRES_URL not set — skipping");
        return None;
    };
    let tag = format!(
        "mw{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let schema = PgSchema::for_store(PgStoreKind::Memory, Some(&tag)).expect("schema name");
    Some(Pg {
        url,
        schema,
        dir: tempfile::tempdir().unwrap(),
    })
}

impl Pg {
    /// One writer: its own store handle and its own sidecar file.
    fn engine(&self, name: &str) -> MemoryEngine {
        let store = PostgresStore::open(&self.url, &self.schema).expect("open postgres");
        let ext = self.dir.path().join(format!("{name}.memext"));
        MemoryEngine::with_backend(Box::new(store), ext.to_str().unwrap()).expect("engine")
    }

    /// Run `work` on `n` writers released together; each builds its engine first.
    fn race<T: Send>(
        &self,
        n: usize,
        work: impl Fn(usize, &mut MemoryEngine) -> T + Sync,
    ) -> Vec<T> {
        let start = Barrier::new(n);
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..n)
                .map(|i| {
                    let (start, work) = (&start, &work);
                    s.spawn(move || {
                        let mut e = self.engine(&format!("w{i}"));
                        start.wait();
                        work(i, &mut e)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        })
    }
}

fn memory(scope: &str, content: &str) -> Memory {
    Memory::new(
        MemKind::Fact,
        Tier::Semantic,
        Scope::parse(scope),
        content,
        1,
    )
}

fn read(e: &MemoryEngine, sym: &SymbolId) -> Option<Memory> {
    e.node(sym).unwrap().as_ref().and_then(Memory::from_node)
}

/// N writers reinforce one memory K times each: every reinforcement lands.
#[test]
fn concurrent_reinforcement_loses_no_update() {
    let Some(pg) = pg("concurrent_reinforcement_loses_no_update") else {
        return;
    };
    const EACH: u64 = 10;
    let mut main = pg.engine("main");
    let m = memory("project:mw", "the nightly ledger settles at two");
    main.capture(&m).unwrap();
    let sym = m.symbol();
    let before = read(&main, &sym).expect("captured");

    pg.race(WRITERS, |_, e| {
        for _ in 0..EACH {
            e.reinforce(&sym, true, 2).unwrap();
        }
    });

    let after = read(&main, &sym).expect("still there");
    let want = before.reinforce_total + WRITERS as u64 * EACH;
    assert_eq!(
        (after.reinforce_total, after.reinforce_pos),
        (want, before.reinforce_pos + WRITERS as u64 * EACH),
        "every one of the {} reinforcements is counted",
        WRITERS as u64 * EACH
    );
}

/// N writers approve one policy proposal at once: it is handed off exactly once, the others are
/// refused, and it ends Approved.
#[test]
fn a_policy_proposal_is_handed_off_exactly_once() {
    let Some(pg) = pg("a_policy_proposal_is_handed_off_exactly_once") else {
        return;
    };
    let mut main = pg.engine("main");
    for round in 0..ROUNDS {
        let id = main
            .submit_proposal(
                "policy:security",
                json!({"rule": format!("no secrets in logs ({round})")}),
                Facets::default(),
                Default::default(),
                1,
            )
            .unwrap();
        let results = pg.race(WRITERS, |_, e| e.approve_proposal(&id, 2));
        let handed_off = results
            .iter()
            .filter(|r| matches!(r, Ok(ApproveOutcome::HandedOff { .. })))
            .count();
        let refused = results.iter().filter(|r| r.is_err()).count();
        assert_eq!(
            (handed_off, refused),
            (1, WRITERS - 1),
            "round {round}: one hand-off, every other approve refused"
        );
        let state = main.list_proposals(None, None).unwrap();
        let p = state.iter().find(|p| p.id == id).expect("proposal");
        assert_eq!(p.state, ProposalState::Approved, "round {round}");
    }
}

/// Approvers and rejecters race on one pending proposal: exactly one of them decides it, and the
/// stored state is that decision.
#[test]
fn a_pending_proposal_is_decided_exactly_once() {
    let Some(pg) = pg("a_pending_proposal_is_decided_exactly_once") else {
        return;
    };
    let mut main = pg.engine("main");
    for round in 0..ROUNDS {
        let id = main
            .submit_proposal(
                "memory",
                json!({"content": format!("deploys freeze on fridays ({round})"), "tier": "semantic"}),
                Facets::default(),
                Default::default(),
                1,
            )
            .unwrap();
        // Even writers approve, odd ones reject.
        let results = pg.race(WRITERS, |i, e| {
            if i % 2 == 0 {
                e.approve_proposal(&id, 2).map(|_| ProposalState::Approved)
            } else {
                e.reject_proposal(&id, 2).map(|_| ProposalState::Rejected)
            }
        });
        let decided: Vec<ProposalState> = results.into_iter().filter_map(Result::ok).collect();
        assert_eq!(decided.len(), 1, "round {round}: decided once: {decided:?}");
        let state = main.list_proposals(None, None).unwrap();
        let p = state.iter().find(|p| p.id == id).expect("proposal");
        assert_eq!(
            p.state, decided[0],
            "round {round}: the stored state is the decision"
        );
    }
}

/// One writer erases a memory while the others keep reinforcing it: once erased it stays erased
/// (a reinforcement that read it before the erase must not write it back).
#[test]
fn an_erased_memory_is_never_written_back() {
    let Some(pg) = pg("an_erased_memory_is_never_written_back") else {
        return;
    };
    // The losing interleaving is narrow (one round trip): on an unserialized store about one
    // round in ten writes the memory back, so run enough of them.
    const RACES: usize = 40;
    let mut main = pg.engine("main");
    for round in 0..RACES {
        let m = memory("project:mw", &format!("the cache warms at boot ({round})"));
        main.capture(&m).unwrap();
        let sym = m.symbol();
        let erased = AtomicBool::new(false);
        pg.race(WRITERS, |i, e| {
            if i == 0 {
                // Let the reinforcers get going first.
                std::thread::sleep(std::time::Duration::from_millis(
                    10 + (round % 5) as u64 * 5,
                ));
                assert!(
                    e.erase_id(&m.id).unwrap().is_some(),
                    "round {round}: erased"
                );
                erased.store(true, Ordering::SeqCst);
            } else {
                // Reinforce until the erase has landed, then a few more times.
                let mut after = 0;
                while after < 5 {
                    if erased.load(Ordering::SeqCst) {
                        after += 1;
                    }
                    e.reinforce(&sym, true, 2).unwrap();
                }
            }
        });
        assert!(
            main.node(&sym).unwrap().is_none(),
            "round {round}: the erased memory was written back by a racing reinforcement"
        );
    }
}
