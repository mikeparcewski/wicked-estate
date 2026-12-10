//! Multi-writer serialization of the knowledge engine on one shared Postgres store (scope item
//! C6). On SQLite these writes run in `BEGIN IMMEDIATE` batches, so they never interleave; on
//! Postgres the batches are READ COMMITTED, so without a lock two writers each read the old state
//! and both write. Several engines, each with its own `PostgresStore` handle (as separate hosts
//! would have), race on ONE source or ONE approval; the outcome must be a serial one.
//!
//! Runs with `--features postgres` and `TEST_POSTGRES_URL`; skips otherwise (the repo
//! convention). Every run writes to a schema of its own.
#![cfg(feature = "postgres")]

use std::collections::HashMap;
use std::sync::Barrier;

use serde_json::json;
use wicked_estate_core::SymbolId;
use wicked_estate_knowledge::{
    KClass, KnowledgeApi, KnowledgeEngine, SourceDoc, SourceGeneration, SourceSection, Visible,
};
use wicked_estate_memory_core::{Facets, Proposal};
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
    let schema = PgSchema::for_store(PgStoreKind::Knowledge, Some(&tag)).expect("schema name");
    Some(Pg { url, schema, tag })
}

impl Pg {
    fn engine(&self) -> KnowledgeEngine {
        let store = PostgresStore::open(&self.url, &self.schema).expect("open postgres");
        let sep = if self.url.contains('?') { '&' } else { '?' };
        let spec = format!("{}{sep}schema={}", self.url, self.schema);
        KnowledgeEngine::with_backend(Box::new(store), &spec).expect("engine")
    }

    /// Run `work` on `n` writers released together; each builds its engine first.
    fn race<T: Send>(
        &self,
        n: usize,
        work: impl Fn(usize, &mut KnowledgeEngine) -> T + Sync,
    ) -> Vec<T> {
        let start = Barrier::new(n);
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..n)
                .map(|i| {
                    let (start, work) = (&start, &work);
                    s.spawn(move || {
                        let mut e = self.engine();
                        start.wait();
                        work(i, &mut e)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        })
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
        pg.race(WRITERS, |i, e| {
            // A refusal (an older generation than the stored one) is a correct serial outcome.
            let _ = e.replace_source(&generation(&sid, i as u64 + 1), 10);
        });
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
