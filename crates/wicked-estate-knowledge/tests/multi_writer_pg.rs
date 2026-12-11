//! Multi-writer serialization of the knowledge engine on one shared Postgres store (scope item
//! C6). On SQLite these writes run in `BEGIN IMMEDIATE` batches, so they never interleave; on
//! Postgres the batches are READ COMMITTED, so without a lock two writers each read the old state
//! and both write. Several engines, each with its own `PostgresStore` handle (as separate hosts
//! would have), race on ONE source or ONE approval; the outcome must be a serial one.
//!
//! Runs with `--features postgres` and `TEST_POSTGRES_URL`; skips otherwise (the repo
//! convention). Every run writes to a schema of its own.
#![cfg(feature = "postgres")]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use wicked_estate_core::SymbolId;
use wicked_estate_knowledge::links::source_owner_prefix;
use wicked_estate_knowledge::{
    DocLink, ForgetTarget, KClass, KnowledgeApi, KnowledgeEngine, LinkDir, LinkEnd, SourceDoc,
    SourceGeneration, SourceSection, Visible, XedgeStore,
};
use wicked_estate_memory::MemoryEngine;
use wicked_estate_memory_core::{ApproveOutcome, Facets, Proposal, ProposalState};
use wicked_estate_retrieve::{Embedder, HashEmbedder};
use wicked_estate_store::{PgSchema, PgStoreKind, PostgresStore};

/// Racing writers. The process pool holds 8 connections; each writer uses one at a time.
const WRITERS: usize = 6;
/// Independent races per test: each must come out serial.
const ROUNDS: usize = 5;

struct Pg {
    url: String,
    schema: PgSchema,
    tag: String,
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
    let schema = PgSchema::for_store(PgStoreKind::Knowledge, Some(&tag)).expect("schema name");
    Some(Pg { url, schema, tag })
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
            assert!(
                !self.stop.load(Ordering::SeqCst),
                "another writer failed before the start"
            );
            assert!(Instant::now() < deadline, "the writers never all started");
            std::thread::sleep(Duration::from_millis(1));
        }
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

/// Run `work` on `n` writers released together; each builds its own state first.
fn race<S, T: Send>(
    n: usize,
    setup: impl Fn(usize) -> S + Sync,
    work: impl Fn(usize, &mut S) -> T + Sync,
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
                    let mut state = setup(i);
                    gate.wait_for(n);
                    work(i, &mut state)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

impl Pg {
    fn engine(&self) -> KnowledgeEngine {
        let store = PostgresStore::open(&self.url, &self.schema).expect("open postgres");
        let sep = if self.url.contains('?') { '&' } else { '?' };
        let spec = format!("{}{sep}schema={}", self.url, self.schema);
        KnowledgeEngine::with_backend(Box::new(store), &spec).expect("engine")
    }

    /// Run `work` on `n` knowledge writers released together.
    fn race<T: Send>(
        &self,
        n: usize,
        work: impl Fn(usize, &mut KnowledgeEngine) -> T + Sync,
    ) -> Vec<T> {
        race(n, |_| self.engine(), work)
    }
}

fn generation(sid: &str, n: u64) -> SourceGeneration {
    SourceGeneration {
        source_id: sid.into(),
        generation: n,
        label: Some(format!("gen {n}")),
        catalog: Some(json!({"dialect": "postgres"})),
        docs: vec![SourceDoc {
            key: format!("table_{n}"),
            title: None,
            entry: Some(json!({"kind": "table"})),
            sections: vec![SourceSection {
                key: "columns".into(),
                text: format!("id int8, gen{n} text"),
            }],
        }],
    }
}

/// Writers 1..=N publish generations 1..=N of one source at once. Whatever the order, a serial
/// run ends at generation N holding only generation N's document: an older generation that loses
/// the race is refused, never written over a newer one.
#[test]
fn racing_generations_of_one_source_end_at_the_newest() {
    let Some(pg) = pg("racing_generations_of_one_source_end_at_the_newest") else {
        return;
    };
    let main = pg.engine();
    for round in 0..ROUNDS {
        let sid = format!("{}-{round}", pg.tag);
        let results = pg.race(WRITERS, |i, e| {
            e.replace_source(&generation(&sid, i as u64 + 1), 10)
        });
        // The newest generation lands in every serial order; an older one may only be refused
        // as older than the stored generation.
        assert!(
            results[WRITERS - 1].is_ok(),
            "round {round}: {:?}",
            results[WRITERS - 1]
        );
        for r in &results {
            if let Err(e) = r {
                assert!(
                    e.to_string()
                        .contains("is older than the stored generation"),
                    "round {round}: unexpected error: {e}"
                );
            }
        }
        let visible = Visible::from_deps([format!("source:{sid}")]).unwrap();
        let page = main
            .source_catalog(&sid, 0, None, &visible)
            .unwrap()
            .expect("the source exists");
        let newest = WRITERS as u64;
        assert_eq!(
            (page.generation, page.total_docs),
            (newest, 1),
            "round {round}: the newest generation, alone"
        );
        assert_eq!(
            page.docs[0]["key"],
            format!("table_{newest}"),
            "round {round}"
        );
        let docs = main
            .count(Some(KClass::Doc), Some(&format!("source:{sid}")))
            .unwrap();
        assert_eq!(
            docs, 1,
            "round {round}: no document of a losing generation left"
        );
    }
}

/// Writers replace one citation source in one scope at once: a serial run leaves exactly one
/// document for that source.
#[test]
fn racing_replacements_of_one_citation_leave_one_document() {
    let Some(pg) = pg("racing_replacements_of_one_citation_leave_one_document") else {
        return;
    };
    let main = pg.engine();
    for round in 0..ROUNDS {
        let scope = format!("project:{}-{round}", pg.tag);
        pg.race(WRITERS, |i, e| {
            KnowledgeApi::ingest_replacing(
                e,
                &format!("Settlement design v{i}"),
                &[format!("Settlement v{i} runs after the close.")],
                &scope,
                "docs/settle.md",
                1,
            )
            .unwrap();
        });
        let docs = main.count(Some(KClass::Doc), Some(&scope)).unwrap();
        assert_eq!(docs, 1, "round {round}: one document per replaced source");
    }
}

/// A rollback of an old approval attempt races a fresh attempt of the same proposal. The
/// rollback may only undo the attempt it inspected: whichever runs first, the fresh attempt's
/// journal and node survive.
#[test]
fn a_rollback_never_undoes_a_fresh_approval_attempt() {
    let Some(pg) = pg("a_rollback_never_undoes_a_fresh_approval_attempt") else {
        return;
    };
    const RACES: usize = 20;
    let mut main = pg.engine();
    for round in 0..RACES {
        let proposal = Proposal::new(
            "knowledge",
            json!({
                "content": format!("the settlement window is two hours ({round})"),
                "source": "docs/settle.md",
                "scope": format!("project:{}", pg.tag),
            }),
            Facets::default(),
            Default::default(),
            1,
        )
        .unwrap();
        let (node, _) = main.apply_proposal(&proposal, &HashMap::new(), 2).unwrap();
        let old = main.own_attempt(&proposal.id).expect("first attempt");
        let fresh = pg.race(2, |i, e| {
            if i == 0 {
                e.rollback_proposal(&proposal.id, &old).unwrap();
                None
            } else {
                e.apply_proposal(&proposal, &HashMap::new(), 3).unwrap();
                e.own_attempt(&proposal.id)
            }
        });
        let fresh = fresh[1].clone().expect("fresh attempt");
        let journals = main.applying_proposals().unwrap();
        let journal = journals.iter().find(|j| j.proposal_id == proposal.id);
        assert_eq!(
            journal.map(|j| j.attempt.as_str()),
            Some(fresh.as_str()),
            "round {round}: the fresh attempt's journal survives"
        );
        assert!(
            main.node(&SymbolId(node.clone())).unwrap().is_some(),
            "round {round}: the fresh attempt's node survives"
        );
    }
}

/// Generation `n` of `sid` with one document-owned link (`tracked_in` a project).
fn linked(sid: &str, n: u64) -> (SourceGeneration, BTreeMap<String, Vec<DocLink>>) {
    let link = DocLink {
        rel: "tracked_in".into(),
        dir: LinkDir::Out,
        end: LinkEnd {
            store: "control".into(),
            id: format!("project:proj_{n}"),
        },
        deps: None,
    };
    (
        generation(sid, n),
        BTreeMap::from([(format!("table_{n}"), vec![link])]),
    )
}

/// Linked generations 1..=N of one source race with one xedge store shared by every writer:
/// the order check, the link pre-clean and staging, the flip and the link cleanup of each writer
/// must not interleave with another's. A serial run leaves exactly the newest generation's link
/// rows.
#[test]
fn racing_linked_generations_keep_only_the_newest_links() {
    let Some(pg) = pg("racing_linked_generations_keep_only_the_newest_links") else {
        return;
    };
    let xedge = Arc::new(XedgeStore::in_memory().unwrap());
    let newest = WRITERS as u64;
    for round in 0..ROUNDS {
        let sid = format!("{}-l{round}", pg.tag);
        let results = race(
            WRITERS,
            |_| pg.engine().with_xedge_store(xedge.clone()),
            |i, e| {
                let (g, links) = linked(&sid, i as u64 + 1);
                e.replace_source_linked(&g, &links, 10)
            },
        );
        assert!(
            results[WRITERS - 1].is_ok(),
            "round {round}: {:?}",
            results[WRITERS - 1]
        );
        for r in &results {
            match r {
                Ok(report) => assert!(
                    report.cleanup_error.is_none(),
                    "round {round}: {:?}",
                    report.cleanup_error
                ),
                Err(e) => assert!(
                    e.to_string()
                        .contains("is older than the stored generation"),
                    "round {round}: unexpected error: {e}"
                ),
            }
        }
        let owners = xedge
            .reader()
            .typed_owners_with_prefix(&source_owner_prefix(&sid), 100)
            .unwrap();
        assert_eq!(owners.len(), 1, "round {round}: one owner left: {owners:?}");
        assert!(
            owners[0].ends_with(&format!("@{newest}")),
            "round {round}: only the newest generation's links survive: {owners:?}"
        );
    }
}

/// Approvers of one knowledge proposal race, each with its own memory and knowledge engine on
/// the shared Postgres stores (the memory lock is held while the knowledge writer runs): one
/// promotes it, every other is refused as already decided, and the knowledge node exists.
#[test]
fn a_knowledge_proposal_is_promoted_exactly_once() {
    let Some(pg) = pg("a_knowledge_proposal_is_promoted_exactly_once") else {
        return;
    };
    // Each approver holds a memory connection while it waits, and the lock holder needs a
    // knowledge one: stay under the process pool's 8.
    const APPROVERS: usize = 5;
    let mem_schema =
        PgSchema::for_store(PgStoreKind::Memory, Some(&pg.tag)).expect("memory schema");
    let dir = tempfile::tempdir().unwrap();
    let memory = |name: &str| {
        let store = PostgresStore::open(&pg.url, &mem_schema).expect("open postgres");
        let ext = dir.path().join(format!("{name}.memext"));
        MemoryEngine::with_backend(Box::new(store), ext.to_str().unwrap())
            .expect("memory")
            // The knowledge engines below are on the same Postgres: declared shared, so the
            // approval is applied (a host-local knowledge store is refused, C9 in #738).
            .with_knowledge_store(true, "the test's Postgres knowledge schema")
    };
    let mut main = memory("main");
    let knowledge = pg.engine();
    for round in 0..ROUNDS {
        let id = main
            .submit_proposal(
                "knowledge",
                json!({
                    "content": format!("refunds settle in two days ({round})"),
                    "source": "docs/refunds.md",
                    "scope": format!("project:{}", pg.tag),
                }),
                Facets::default(),
                Default::default(),
                1,
            )
            .unwrap();
        let results = race(
            APPROVERS,
            |i| (memory(&format!("w{i}")), pg.engine()),
            |_, (m, k)| {
                m.approve_proposal_with_knowledge(&id, 2, &mut |p, now| {
                    KnowledgeApi::write_proposal_with_epochs(k, p, &HashMap::new(), now)
                })
            },
        );
        let promoted: Vec<String> = results
            .iter()
            .filter_map(|r| match r {
                Ok(ApproveOutcome::Promoted { active_id }) => Some(active_id.clone()),
                _ => None,
            })
            .collect();
        for r in &results {
            if let Err(e) = r {
                assert!(
                    e.to_string()
                        .contains("only a pending proposal can be approved/rejected"),
                    "round {round}: unexpected error: {e}"
                );
            }
        }
        assert_eq!(
            promoted.len(),
            1,
            "round {round}: promoted once: {results:?}"
        );
        let state = main.list_proposals(None, None).unwrap();
        let p = state.iter().find(|p| p.id == id).expect("proposal");
        assert_eq!(p.state, ProposalState::Approved, "round {round}");
        assert!(
            knowledge
                .node(&SymbolId(promoted[0].clone()))
                .unwrap()
                .is_some(),
            "round {round}: the promoted knowledge node exists"
        );
    }
}

/// An embedder that holds its first caller until another writer says it is done (or 10 s pass),
/// standing in for a slow semantic model on a large source.
struct HeldEmbedder {
    inner: HashEmbedder,
    embedding: Arc<AtomicBool>,
    released: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
}

impl Embedder for HeldEmbedder {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn embed(&self, text: &str) -> Vec<f32> {
        self.embedding.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.released.load(Ordering::SeqCst) {
            if Instant::now() > deadline {
                self.timed_out.store(true, Ordering::SeqCst);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.inner.embed(text)
    }
    fn dim(&self) -> usize {
        self.inner.dim()
    }
}

/// A writer still embedding its source or document does not hold the knowledge writer lock:
/// another knowledge writer of the store finishes meanwhile. With the embedding inside the lock,
/// the other writer waits for the embedder (on a large source, past the lock's 30 s timeout).
#[test]
fn a_writer_embedding_does_not_hold_up_other_knowledge_writers() {
    let Some(pg) = pg("a_writer_embedding_does_not_hold_up_other_knowledge_writers") else {
        return;
    };
    for (round, write) in ["replace_source", "ingest_replacing"]
        .into_iter()
        .enumerate()
    {
        let (embedding, released, timed_out) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let mut slow = pg.engine().with_embedder(Box::new(HeldEmbedder {
            inner: HashEmbedder::new(256),
            embedding: embedding.clone(),
            released: released.clone(),
            timed_out: timed_out.clone(),
        }));
        let mut other = pg.engine();
        let sid = format!("{}-held{round}", pg.tag);
        std::thread::scope(|s| {
            let held = s.spawn(move || match write {
                "replace_source" => slow
                    .replace_source(&generation(&sid, 1), 1)
                    .map(drop)
                    .map_err(|e| e.to_string()),
                _ => KnowledgeApi::ingest_replacing(
                    &mut slow,
                    "Settlement design",
                    &["Settlement runs after the close.".to_string()],
                    &format!("project:{sid}"),
                    "docs/held.md",
                    1,
                )
                .map(drop)
                .map_err(|e| e.to_string()),
            });
            let deadline = Instant::now() + Duration::from_secs(30);
            while !embedding.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "{write}: the writer never embedded"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            other
                .forget(&ForgetTarget::Source("docs/elsewhere.md".into()))
                .unwrap();
            released.store(true, Ordering::SeqCst);
            held.join().unwrap().unwrap();
        });
        assert!(
            !timed_out.load(Ordering::SeqCst),
            "{write}: another knowledge writer waited for this writer's embedder"
        );
    }
}
