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

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use wicked_estate_core::SymbolId;
use wicked_estate_memory::MemoryEngine;
use wicked_estate_memory_core::{
    ApproveOutcome, Facets, MemKind, Memory, ProposalState, Scope, Tier,
};
use wicked_estate_retrieve::{Embedder, HashEmbedder};
use wicked_estate_store::{DomainStore, PgSchema, PgStoreKind, PostgresStore};

/// Racing writers. The process pool holds 8 connections; each writer uses one at a time.
const WRITERS: usize = 6;
/// Independent races per test: each must come out serial.
const ROUNDS: usize = 5;
/// The refusal a decided proposal gives (proposal.rs `load_pending`).
const DECIDED: &str = "only a pending proposal can be approved/rejected";

struct Pg {
    url: String,
    schema: PgSchema,
    dir: tempfile::TempDir,
}

fn pg(test: &str) -> Option<Pg> {
    static RUN: AtomicUsize = AtomicUsize::new(0);
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("multi_writer_pg::{test}: TEST_POSTGRES_URL not set — skipping");
        return None;
    };
    // The clock alone can repeat across tests running in parallel; the counter cannot.
    let tag = format!(
        "mw{}x{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        RUN.fetch_add(1, Ordering::SeqCst)
    );
    let schema = PgSchema::for_store(PgStoreKind::Memory, Some(&tag)).expect("schema name");
    Some(Pg {
        url,
        schema,
        dir: tempfile::tempdir().unwrap(),
    })
}

/// Starts the writers together, and stops every writer once one fails, so a failure is
/// reported instead of leaving the others waiting forever.
struct Gate {
    ready: AtomicUsize,
    stop: AtomicBool,
}

impl Gate {
    fn wait_for(&self, n: usize) {
        self.ready.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.ready.load(Ordering::SeqCst) < n {
            assert!(!self.stopped(), "another writer failed before the start");
            assert!(Instant::now() < deadline, "the writers never all started");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// Sets the gate's stop flag when its thread unwinds.
struct StopOnPanic<'a>(&'a Gate);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stop.store(true, Ordering::SeqCst);
        }
    }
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
        work: impl Fn(usize, &mut MemoryEngine, &Gate) -> T + Sync,
    ) -> Vec<T> {
        race(n, |i| self.engine(&format!("w{i}")), work)
    }
}

/// Run `work` on `n` writers released together; each builds its engine with `setup` first.
fn race<T: Send>(
    n: usize,
    setup: impl Fn(usize) -> MemoryEngine + Sync,
    work: impl Fn(usize, &mut MemoryEngine, &Gate) -> T + Sync,
) -> Vec<T> {
    let gate = Gate {
        ready: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
    };
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (gate, setup, work) = (&gate, &setup, &work);
                s.spawn(move || {
                    let _stop = StopOnPanic(gate);
                    let mut e = setup(i);
                    gate.wait_for(n);
                    work(i, &mut e, gate)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

/// The default 256-d hash embedder, slowed down: it widens the gap between a capture's node
/// write and its vector write, the gap an unserialized erase can fall into.
struct SlowEmbedder(HashEmbedder);

impl Embedder for SlowEmbedder {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn embed(&self, text: &str) -> Vec<f32> {
        std::thread::sleep(Duration::from_millis(20));
        self.0.embed(text)
    }
    fn dim(&self) -> usize {
        self.0.dim()
    }
}

/// An error is the expected refusal of an already decided proposal, nothing else.
fn refused_as_decided(e: &anyhow::Error) -> bool {
    e.to_string().contains(DECIDED)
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

    pg.race(WRITERS, |_, e, _| {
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
        let results = pg.race(WRITERS, |_, e, _| e.approve_proposal(&id, 2));
        let handed_off = results
            .iter()
            .filter(|r| matches!(r, Ok(ApproveOutcome::HandedOff { .. })))
            .count();
        for r in &results {
            if let Err(e) = r {
                assert!(
                    refused_as_decided(e),
                    "round {round}: unexpected error: {e}"
                );
            }
        }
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
        let results = pg.race(WRITERS, |i, e, _| {
            if i % 2 == 0 {
                e.approve_proposal(&id, 2).map(|_| ProposalState::Approved)
            } else {
                e.reject_proposal(&id, 2).map(|_| ProposalState::Rejected)
            }
        });
        for r in &results {
            if let Err(e) = r {
                assert!(
                    refused_as_decided(e),
                    "round {round}: unexpected error: {e}"
                );
            }
        }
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
        pg.race(WRITERS, |i, e, gate| {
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
                while after < 5 && !gate.stopped() {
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

/// Writers capture memories into one scope while another erases that scope over and over: every
/// capture that started after the last erase is kept (no lost record), and no vector outlives its
/// node (no orphan embedding: a capture's node and vector land together, so an erase removes both
/// or neither).
#[test]
fn a_capture_racing_an_erase_leaves_no_orphan_vector() {
    let Some(pg) = pg("a_capture_racing_an_erase_leaves_no_orphan_vector") else {
        return;
    };
    let main = pg.engine("main");
    let mut captured_after = Vec::new();
    for round in 0..ROUNDS {
        let scope = format!("project:mwe{round}");
        let erased = AtomicBool::new(false);
        let kept = race(
            WRITERS,
            |i| {
                let e = pg.engine(&format!("w{i}"));
                if i == 0 {
                    e
                } else {
                    e.with_embedder(Box::new(SlowEmbedder(HashEmbedder::new(256))))
                }
            },
            |i, e, gate| {
                let mut kept = Vec::new();
                if i == 0 {
                    // Erase the scope again and again while the captures land: each erase is a
                    // chance to fall between a capture's node and its vector.
                    for _ in 0..20 {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        e.erase(&scope).unwrap();
                    }
                    erased.store(true, Ordering::SeqCst);
                } else {
                    let mut after = 0;
                    let mut n = 0;
                    while after < 3 && !gate.stopped() {
                        let late = erased.load(Ordering::SeqCst);
                        let m = memory(&scope, &format!("writer {i} note {n} ({round})"));
                        e.capture(&m).unwrap();
                        if late {
                            after += 1;
                            kept.push(m.symbol());
                        }
                        n += 1;
                    }
                }
                kept
            },
        );
        captured_after.extend(kept.into_iter().flatten());
    }
    for sym in &captured_after {
        assert!(
            main.node(sym).unwrap().is_some(),
            "a capture made after the erase is kept: {sym:?}"
        );
    }
    // Every stored vector belongs to a live node. Whether this store keeps vectors at all is
    // asked of the store itself, by writing one and reading it back (not from a capability flag
    // that describes another path): a store that keeps them is checked, one that drops them
    // (Postgres before scope item C2) cannot hold an orphan, and the run says which.
    let mut store = PostgresStore::open(&pg.url, &pg.schema).expect("open postgres");
    let probe = memory("project:probe", "vector probe");
    let probe_node = probe.to_node();
    wicked_estate_core::GraphWrite::upsert_nodes(&mut store, std::slice::from_ref(&probe_node))
        .unwrap();
    DomainStore::set_embedding(&mut store, &probe_node.symbol, &[1.0; 256]).unwrap();
    let keeps_vectors = DomainStore::nearest(&store, &[1.0; 256], 1_000_000)
        .unwrap()
        .iter()
        .any(|(sym, _)| *sym == probe_node.symbol);
    DomainStore::remove_nodes(&mut store, std::slice::from_ref(&probe_node.symbol)).unwrap();
    if keeps_vectors {
        let all = DomainStore::nearest(&store, &[1.0; 256], 1_000_000).unwrap();
        assert!(!all.is_empty(), "the captures stored vectors");
        for (sym, _) in &all {
            assert!(
                wicked_estate_core::GraphRead::get_node(&store, sym)
                    .unwrap()
                    .is_some(),
                "orphan vector without its node: {sym:?}"
            );
        }
        println!(
            "orphan-vector check ran: {} stored vectors, every one with its node",
            all.len()
        );
    } else {
        println!("orphan-vector check skipped: this Postgres store keeps no vectors (before C2)");
    }
}
