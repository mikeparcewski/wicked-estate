//! D1/D2: `wicked-estate migrate` copies a user's local memory, knowledge and xedge stores into
//! the team Postgres with zero loss, through the real binary against a live Postgres.
//!
//! The local stores are written through the engines the MCP tools call (ingest, write, relate,
//! forget, `replace_source`, an approval left in flight, `capture`), so the copy is tested on the
//! shapes those writers produce. Needs `TEST_POSTGRES_URL` and a `--features postgres` build; it
//! skips otherwise. The CI postgres job runs it.

#![cfg(feature = "postgres")]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use serde_json::{Value, json};
use wicked_estate_core::{
    Confidence, Edge, EdgeKind, GraphRead, GraphWrite, ResolutionTier, SymbolId,
};
use wicked_estate_knowledge::{
    ForgetTarget, KClass, KNode, KnowledgeEngine, SourceDoc, SourceGeneration, SourceSection,
};
use wicked_estate_memory::MemoryEngine;
use wicked_estate_memory_core::{Facets, MemKind, Memory, Proposal, ProposalState, Scope, Tier};
use wicked_estate_overlay::{XEdge, XedgeStore, XedgeWrite};
use wicked_estate_store::postgres::schema_has_tables;
use wicked_estate_store::{PostgresStore, SqliteStore, split_pg_spec};

fn base_url() -> Option<String> {
    std::env::var("TEST_POSTGRES_URL").ok()
}

/// The team store URL for `schema` (unique per test and process).
fn url_for(bare: &str, schema: &str) -> String {
    let sep = if bare.contains('?') { '&' } else { '?' };
    format!("{bare}{sep}schema={schema}")
}

fn schema(kind: &str, tag: &str) -> String {
    format!("estate_{kind}__mig_{tag}_{}", std::process::id())
}

fn migrate(dir: &Path, url: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wicked-estate"))
        .current_dir(dir)
        .arg("migrate")
        .args(args)
        .env("WICKED_STORE_URL", url)
        .env("WICKED_ESTATE_EMIT_PROGRAM", "wicked-bus-absent-migrate")
        .env("WICKED_ESTATE_EMIT_DEADLETTER", dir.join("emit.ndjson"))
        // Neither changes the target: estate reads no WICKED_RUNTIME, and migrate writes only
        // where WICKED_STORE_URL points, never at the WICKED_ESTATE_DB file.
        .env("WICKED_RUNTIME", "local")
        .env("WICKED_ESTATE_DB", dir.join("decoy.db"))
        .env_remove("WICKED_OTEL_ENDPOINT")
        .env_remove("WICKED_OTEL_HEADERS")
        .output()
        .expect("spawn wicked-estate")
}

/// The run's `--json` summary, with the exit status and stderr in the panic message.
fn summary(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "migrate --json printed no JSON ({e}); status {:?}\nstdout: {stdout}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// The password in a `postgres://user:password@host/db` URL, as it may appear in output.
fn leak_marker(bare: &str) -> String {
    let rest = bare.split_once("://").expect("a URL").1;
    let userinfo = rest.split_once('@').expect("a URL with credentials").0;
    format!(":{}@", userinfo.split_once(':').expect("a password").1)
}

fn assert_no_url(out: &Output, bare: &str) {
    let marker = leak_marker(bare);
    for text in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(text);
        assert!(!text.contains(&marker), "the store password was printed");
        assert!(!text.contains(bare), "the store URL was printed");
    }
}

fn pg_store(url: &str) -> PostgresStore {
    let (base, schema) = split_pg_spec(url).unwrap();
    PostgresStore::open(&base, &schema).unwrap()
}

fn sorted_nodes(store: &dyn GraphRead) -> BTreeMap<String, Value> {
    store
        .all_nodes()
        .unwrap()
        .into_iter()
        .map(|n| (n.symbol.0.clone(), serde_json::to_value(&n).unwrap()))
        .collect()
}

fn sorted_edges(store: &dyn GraphRead) -> BTreeMap<String, Value> {
    store
        .all_edges()
        .unwrap()
        .into_iter()
        .map(|e| {
            let key = format!("{}|{}|{:?}", e.source.0, e.target.0, e.kind);
            (key, serde_json::to_value(&e).unwrap())
        })
        .collect()
}

fn counts(v: &Value, section: &str, field: &str) -> u64 {
    v[section][field]
        .as_u64()
        .unwrap_or_else(|| panic!("summary has no {section}.{field}: {v}"))
}

fn doc(key: &str) -> SourceDoc {
    SourceDoc {
        key: key.into(),
        title: Some(format!("{key} (table)")),
        entry: Some(json!({"kind": "table", "columns": "id, customer_id"})),
        sections: vec![SourceSection {
            key: "columns".into(),
            text: "id, customer_id".into(),
        }],
    }
}

/// A knowledge.db (and its xedge.db) written through the engine's own routes: an ingested
/// document, a written concept with a relation, a node forgotten and written again (symbol epoch
/// 1), a data source (`ksource` manifest, `kdoc`, `ksection`), and an approval left in flight (a
/// `kapply` journal, its node and its typed edges).
fn knowledge_fixture(dir: &Path) -> (String, String, SymbolId) {
    let kpath = dir.join("knowledge.db").to_string_lossy().into_owned();
    let xpath = dir.join("xedge.db").to_string_lossy().into_owned();
    let xedge = Arc::new(XedgeStore::open(&xpath).unwrap());
    let mut e = KnowledgeEngine::open(&kpath)
        .unwrap()
        .with_xedge_store(xedge.clone() as Arc<dyn XedgeWrite>);
    e.ingest(
        "Billing design",
        &[
            "Stripe webhooks trigger charge events.".into(),
            "Refunds settle through the ledger service.".into(),
        ],
        "wiki/billing",
        "wiki://billing",
        10,
    )
    .unwrap();
    let a = e
        .write(&KNode::new(KClass::Concept, "charge", "wiki", "w", 11))
        .unwrap();
    let again = KNode::new(KClass::Concept, "refund", "wiki", "w", 12);
    let b = e.write(&again).unwrap();
    e.relate(&a, &b, "precedes", 0.75, 2, "test").unwrap();
    e.forget(&ForgetTarget::Id(again.id.clone())).unwrap();
    let readded = e.write(&again).unwrap();
    assert_eq!(readded, b);
    e.relate(&a, &b, "precedes", 0.75, 2, "test").unwrap();
    for (id, docs) in [("s1", "support.tickets"), ("s2", "crm.customers")] {
        e.replace_source(
            &SourceGeneration {
                source_id: id.into(),
                generation: 1,
                label: None,
                catalog: Some(json!({"dialect": "postgres"})),
                docs: vec![doc(docs)],
            },
            13,
        )
        .unwrap();
    }
    let tickets = wicked_estate_knowledge::source::doc_symbol("s1", "support.tickets").0;
    let customers = wicked_estate_knowledge::source::doc_symbol("s2", "crm.customers").0;
    let proposal = Proposal {
        id: "p-in-flight".into(),
        kind_type: "knowledge".into(),
        payload: json!({
            "content": "support.tickets.customer_id joins crm.customers.id",
            "source": "data-shapes:support",
            "class": "concept",
            "relate": [{"rel": "joins", "from": tickets, "to": customers,
                        "evidence": {"columns": [["customer_id", "id"]], "kind": "fk"}}],
        }),
        facets: Facets::default(),
        provenance: BTreeMap::new(),
        state: ProposalState::Pending,
        created_at: 14,
    };
    e.apply_proposal(&proposal, &HashMap::new(), 14).unwrap();
    assert_eq!(e.applying_proposals().unwrap().len(), 1);
    // A memory `about` link to a code symbol, as `capture_about` writes it.
    xedge
        .put_edge(&XEdge::about("mem-1", "rust::billing::charge", 3))
        .unwrap();
    drop(e);
    (kpath, xpath, b)
}

fn memory(content: &str, now: i64) -> Memory {
    Memory::new(
        MemKind::Fact,
        Tier::Semantic,
        Scope::parse("project/billing"),
        content,
        now,
    )
}

fn memory_fixture(path: &Path, memories: &[Memory], proposal: bool) -> String {
    let p = path.to_string_lossy().into_owned();
    let mut m = MemoryEngine::open(&p).unwrap();
    for mem in memories {
        m.capture(mem).unwrap();
    }
    if proposal {
        m.submit_proposal(
            "knowledge",
            json!({"content": "a proposed note", "source": "s", "class": "concept"}),
            Facets::default(),
            BTreeMap::new(),
            20,
        )
        .unwrap();
    }
    p
}

#[test]
fn knowledge_migrates_with_zero_loss_and_a_rerun_copies_nothing() {
    let Some(bare) = base_url() else {
        eprintln!("migrate_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    let (kpath, _xpath, readded) = knowledge_fixture(dir);
    let url = url_for(&bare, &schema("knowledge", "k"));
    let source = SqliteStore::open_readonly(&kpath).unwrap();
    let want_nodes = sorted_nodes(&source);
    let want_edges = sorted_edges(&source);
    let want_vectors = source.all_embeddings().unwrap().len();
    assert_eq!(source.symbol_epoch(&readded).unwrap(), Some(1));
    for kind in [
        "kdoc", "kchunk", "kconcept", "ksource", "ksection", "kapply",
    ] {
        assert!(
            want_nodes
                .values()
                .any(|n| n["kind"]["other"].as_str() == Some(kind)),
            "the fixture holds a {kind} node"
        );
    }

    // A dry run reports what it would copy and writes nothing: the schema is not even created.
    let dry = migrate(
        dir,
        &url,
        &[
            "knowledge",
            "--from",
            &kpath,
            "--to-env",
            "--dry-run",
            "--json",
        ],
    );
    assert_no_url(&dry, &bare);
    assert!(
        dry.status.success(),
        "dry run: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let d = summary(&dry);
    assert_eq!(counts(&d, "nodes", "to_copy"), want_nodes.len() as u64);
    assert_eq!(counts(&d, "nodes", "copied"), 0);
    let (base, sch) = split_pg_spec(&url).unwrap();
    assert!(
        !schema_has_tables(&base, &sch).unwrap(),
        "a dry run created the target store"
    );

    let out = migrate(
        dir,
        &url,
        &["knowledge", "--from", &kpath, "--to-env", "--json"],
    );
    assert_no_url(&out, &bare);
    assert!(
        out.status.success(),
        "migrate: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = summary(&out);
    assert_eq!(counts(&s, "nodes", "copied"), want_nodes.len() as u64);
    assert_eq!(counts(&s, "edges", "copied"), want_edges.len() as u64);
    assert_eq!(counts(&s, "embeddings", "copied"), want_vectors as u64);
    assert_eq!(s["verified"], json!(true), "{s}");
    assert!(
        !dir.join("decoy.db").exists(),
        "WICKED_ESTATE_DB is not a target"
    );

    // Zero loss, read back from the team store: every node, edge, vector and symbol epoch.
    let target = pg_store(&url);
    assert_eq!(sorted_nodes(&target), want_nodes);
    assert_eq!(sorted_edges(&target), want_edges);
    let mut got_vectors = target.all_embeddings().unwrap();
    let mut src_vectors = source.all_embeddings().unwrap();
    got_vectors.sort_by(|a, b| a.0.0.cmp(&b.0.0));
    src_vectors.sort_by(|a, b| a.0.0.cmp(&b.0.0));
    assert_eq!(got_vectors, src_vectors);
    for id in want_nodes.keys() {
        let id = SymbolId(id.clone());
        assert_eq!(
            target.symbol_epoch(&id).unwrap(),
            source.symbol_epoch(&id).unwrap(),
            "symbol epoch of {}",
            id.0
        );
    }
    // The team knowledge engine serves it: recall finds an ingested chunk, and the in-flight
    // approval is still in flight (its start-up sweep decides it, as it would have locally).
    let mut engine = KnowledgeEngine::with_backend(Box::new(pg_store(&url)), "team").unwrap();
    let hits = engine.recall("Stripe webhooks", 4000, None, 1).unwrap();
    assert!(
        hits.iter().any(|h| h.content.contains("Stripe webhooks")),
        "recall on the team store"
    );
    assert_eq!(engine.applying_proposals().unwrap().len(), 1);

    // A re-run copies nothing and still verifies.
    let again = migrate(
        dir,
        &url,
        &["knowledge", "--from", &kpath, "--to-env", "--json"],
    );
    assert!(
        again.status.success(),
        "rerun: {}",
        String::from_utf8_lossy(&again.stderr)
    );
    let r = summary(&again);
    for section in ["nodes", "edges", "embeddings"] {
        assert_eq!(counts(&r, section, "copied"), 0, "{section} on a re-run");
    }
    assert_eq!(counts(&r, "nodes", "identical"), want_nodes.len() as u64);
    assert_eq!(r["verified"], json!(true));
}

#[test]
fn a_conflicting_id_fails_the_run_and_writes_nothing_unless_skipped() {
    let Some(bare) = base_url() else {
        eprintln!("migrate_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    let shared = memory("the ledger is append-only", 30);
    let mut changed = shared.clone();
    changed.content = "the ledger is append-only, except for the token=hunter2-example".into();
    let only_b = memory("refunds settle nightly", 31);
    let a = memory_fixture(&dir.join("a.db"), std::slice::from_ref(&shared), true);
    let b = memory_fixture(&dir.join("b.db"), &[changed, only_b.clone()], false);
    let url = url_for(&bare, &schema("memory", "c"));

    let first = migrate(dir, &url, &["memory", "--from", &a, "--to-env", "--json"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let before = sorted_nodes(&pg_store(&url));

    // A dry run of B finds the conflict and exits as the real run would, writing nothing.
    let dry = migrate(
        dir,
        &url,
        &["memory", "--from", &b, "--to-env", "--dry-run", "--json"],
    );
    assert_eq!(
        dry.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert_eq!(counts(&summary(&dry), "nodes", "conflicts"), 1);
    assert_eq!(sorted_nodes(&pg_store(&url)), before);

    // B holds the same id with different content: the run fails, names the id, writes nothing.
    let out = migrate(dir, &url, &["memory", "--from", &b, "--to-env", "--json"]);
    assert_no_url(&out, &bare);
    assert_eq!(out.status.code(), Some(2), "a conflict fails the run");
    let s = summary(&out);
    let ids: Vec<String> = s["conflicts"]
        .as_array()
        .expect("conflicts listed")
        .iter()
        .filter(|c| c["section"] == "nodes")
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec![shared.symbol().0], "{s}");
    let all_out = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !all_out.contains("append-only") && !all_out.contains("hunter2"),
        "a conflict report shows ids, never content"
    );
    assert_eq!(counts(&s, "nodes", "copied"), 0);
    assert_eq!(
        sorted_nodes(&pg_store(&url)),
        before,
        "the failed run wrote nothing"
    );

    // --on-conflict skip keeps the target's version and copies the rest.
    let skip = migrate(
        dir,
        &url,
        &[
            "memory",
            "--from",
            &b,
            "--to-env",
            "--on-conflict",
            "skip",
            "--json",
        ],
    );
    assert!(
        skip.status.success(),
        "{}",
        String::from_utf8_lossy(&skip.stderr)
    );
    let k = summary(&skip);
    assert_eq!(counts(&k, "nodes", "conflicts_skipped"), 1);
    assert_eq!(k["verified"], json!(true), "{k}");
    let after = sorted_nodes(&pg_store(&url));
    assert_eq!(after[&shared.symbol().0], before[&shared.symbol().0]);
    assert!(after.contains_key(&only_b.symbol().0));
}

#[test]
fn two_engineers_stores_merge_into_one_team_store() {
    let Some(bare) = base_url() else {
        eprintln!("migrate_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    // Both engineers hold one identical memory (the same id and content), and one each.
    let shared = memory("deploys freeze on Fridays", 40);
    let a = memory_fixture(
        &dir.join("alice.db"),
        &[shared.clone(), memory("alice: billing owns refunds", 41)],
        true,
    );
    let b = memory_fixture(
        &dir.join("bob.db"),
        &[shared.clone(), memory("bob: search owns ranking", 42)],
        true,
    );
    let url = url_for(&bare, &schema("memory", "m"));
    for path in [&a, &b] {
        let out = migrate(dir, &url, &["memory", "--from", path, "--to-env", "--json"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(summary(&out)["verified"], json!(true));
    }
    // The text summary of a re-run: every row identical, nothing copied, verified.
    let text = migrate(dir, &url, &["memory", "--from", &b, "--to-env"]);
    assert!(text.status.success());
    let stdout = String::from_utf8_lossy(&text.stdout);
    eprintln!("{stdout}");
    assert!(stdout.contains("copied       0"), "{stdout}");
    assert!(stdout.contains("verified: every copied kind's count and content hash match"));
    let mut want = sorted_nodes(&SqliteStore::open_readonly(&a).unwrap());
    want.extend(sorted_nodes(&SqliteStore::open_readonly(&b).unwrap()));
    assert_eq!(
        sorted_nodes(&pg_store(&url)),
        want,
        "the union of both stores"
    );
    // The team memory engine serves both engineers' memories.
    let engine = MemoryEngine::with_backend(Box::new(pg_store(&url)), ":memory:").unwrap();
    let contents: Vec<String> = engine
        .all_memories()
        .unwrap()
        .into_iter()
        .map(|m| m.content)
        .collect();
    for c in [
        "deploys freeze on Fridays",
        "alice: billing owns refunds",
        "bob: search owns ranking",
    ] {
        assert!(contents.iter().any(|x| x == c), "team memory holds {c:?}");
    }
    assert_eq!(contents.len(), 3);
}

#[test]
fn xedge_rows_migrate_with_their_epochs() {
    let Some(bare) = base_url() else {
        eprintln!("migrate_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    let (_kpath, xpath, _) = knowledge_fixture(dir);
    let url = url_for(&bare, &schema("xedge", "x"));
    let src = wicked_estate_overlay::XedgeReader::open_read_only(&xpath).unwrap();
    let plain = src
        .in_edges("estate", "rust::billing::charge", &[])
        .unwrap();
    assert_eq!(plain.len(), 1);
    let owner = wicked_estate_knowledge::source::doc_symbol("s1", "support.tickets").0;
    let typed = src.typed_out("knowledge", &owner, &[], 100).unwrap();
    assert!(
        !typed.is_empty(),
        "the in-flight approval wrote typed edges"
    );

    let out = migrate(
        dir,
        &url,
        &["xedge", "--from", &xpath, "--to-env", "--json"],
    );
    assert_no_url(&out, &bare);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = summary(&out);
    let (all_plain, all_typed) = (src.all_edges().unwrap(), src.all_typed().unwrap());
    assert_eq!(counts(&s, "xedges", "copied"), all_plain.len() as u64);
    assert_eq!(counts(&s, "typed_xedges", "copied"), all_typed.len() as u64);
    assert_eq!(s["verified"], json!(true));
    let (base, sch) = split_pg_spec(&url).unwrap();
    let team = wicked_estate_overlay::XedgeWrite::reader(
        &wicked_estate_overlay::PgXedgeStore::open_readonly(&base, &sch).unwrap(),
    );
    // Every row, with its epochs, confidence, provenance and meta.
    assert_eq!(team.all_edges().unwrap(), all_plain);
    assert_eq!(team.all_typed().unwrap(), all_typed);
    assert_eq!(
        team.in_edges("estate", "rust::billing::charge", &[])
            .unwrap(),
        plain
    );
    assert_eq!(
        team.typed_out("knowledge", &owner, &[], 100).unwrap(),
        typed
    );

    let again = migrate(
        dir,
        &url,
        &["xedge", "--from", &xpath, "--to-env", "--json"],
    );
    assert!(again.status.success());
    let r = summary(&again);
    assert_eq!(counts(&r, "xedges", "copied"), 0);
    assert_eq!(counts(&r, "typed_xedges", "copied"), 0);

    // The copy inserts only: a planned row another writer added since fails the whole write, so
    // the team's row is never replaced and the rest of the batch is not written either.
    let w = wicked_estate_overlay::PgXedgeStore::open(&base, &sch).unwrap();
    let fresh = XEdge::about("mem-2", "rust::billing::refund", 0);
    let mut changed = all_plain[0].clone();
    changed.confidence = 0.25;
    let err = w.put_all(&[fresh, changed], &[]).unwrap_err();
    assert!(err.to_string().contains("nothing was written"), "{err}");
    assert_eq!(
        team.all_edges().unwrap(),
        all_plain,
        "the team's rows stand"
    );
    // More rows than one insert chunk land whole.
    let many: Vec<XEdge> = (0..wicked_estate_store::postgres::MIGRATE_CHUNK * 2 + 1)
        .map(|i| XEdge::about(format!("bulk-{i}"), "rust::billing::bulk", 0))
        .collect();
    w.put_all(&many, &[]).unwrap();
    assert_eq!(
        team.all_edges().unwrap().len(),
        all_plain.len() + many.len()
    );
}

#[test]
fn deleted_ids_carry_their_epoch_and_a_skipped_node_takes_its_rows_with_it() {
    let Some(bare) = base_url() else {
        eprintln!("migrate_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    // Alice wrote "refund" and deleted it; the id's epoch is in her store, with no node. Bob
    // holds the same note (the same id: a concept's id is minted once and travels with it).
    let refund_note = KNode::new(KClass::Concept, "refund", "wiki", "w", 61);
    let alice = dir.join("alice.db").to_string_lossy().into_owned();
    let mut a = KnowledgeEngine::open(&alice).unwrap();
    a.write(&KNode::new(KClass::Concept, "charge", "wiki", "w", 60))
        .unwrap();
    let refund = a.write(&refund_note).unwrap();
    a.forget(&ForgetTarget::Id(refund_note.id.clone())).unwrap();
    drop(a);
    let url = url_for(&bare, &schema("knowledge", "d"));
    let out = migrate(
        dir,
        &url,
        &["knowledge", "--from", &alice, "--to-env", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = summary(&out);
    assert_eq!(counts(&s, "deleted_ids", "copied"), 1, "{s}");
    assert_eq!(s["verified"], json!(true), "{s}");
    let gens = pg_store(&url)
        .symbol_gens(std::slice::from_ref(&refund))
        .unwrap();
    assert_eq!(
        gens.get(&refund),
        Some(&(0, true)),
        "the deletion reached the team store"
    );

    // Bob still holds "refund", with its embedding and a relation: the team deleted that id, so
    // his node is a conflict, and so are its edge and embedding.
    let bpath = dir.join("bob.db").to_string_lossy().into_owned();
    let mut b = KnowledgeEngine::open(&bpath).unwrap();
    let ledger = b
        .write(&KNode::new(KClass::Concept, "ledger", "wiki", "w", 62))
        .unwrap();
    let r = b.write(&refund_note).unwrap();
    assert_eq!(r, refund);
    b.relate(&ledger, &r, "settles", 0.75, 1, "test").unwrap();
    drop(b);
    let bob = SqliteStore::open_readonly(&bpath).unwrap();
    assert!(
        bob.all_embeddings()
            .unwrap()
            .iter()
            .any(|(id, _)| *id == refund)
    );
    let out = migrate(
        dir,
        &url,
        &["knowledge", "--from", &bpath, "--to-env", "--json"],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = summary(&out);
    let held: Vec<(String, String)> = s["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["section"].as_str().unwrap().into(),
                c["reason"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert!(
        held.contains(&("nodes".into(), "id held before in the target".into())),
        "{s}"
    );
    assert!(
        held.contains(&("edges".into(), "its node is a conflict".into())),
        "{s}"
    );
    assert!(
        held.contains(&("embeddings".into(), "its node is a conflict".into())),
        "{s}"
    );

    // Skipped, the team keeps the deletion: no node, no edge, no embedding under that id.
    let skip = migrate(
        dir,
        &url,
        &[
            "knowledge",
            "--from",
            &bpath,
            "--to-env",
            "--on-conflict",
            "skip",
            "--json",
        ],
    );
    assert!(
        skip.status.success(),
        "{}",
        String::from_utf8_lossy(&skip.stderr)
    );
    assert_eq!(summary(&skip)["verified"], json!(true));
    let team = pg_store(&url);
    assert!(!sorted_nodes(&team).contains_key(&refund.0));
    assert!(
        team.all_embeddings()
            .unwrap()
            .iter()
            .all(|(id, _)| *id != refund)
    );
    assert!(
        team.all_edges()
            .unwrap()
            .iter()
            .all(|e| e.source != refund && e.target != refund),
        "no edge of the skipped node"
    );
    assert!(sorted_nodes(&team).contains_key(&ledger.0));

    // Written again on the team store, the id starts past the epoch Alice's links were stamped
    // with, so they stay stale.
    let mut engine = KnowledgeEngine::with_backend(Box::new(pg_store(&url)), "team").unwrap();
    engine.write(&refund_note).unwrap();
    assert_eq!(pg_store(&url).symbol_epoch(&refund).unwrap(), Some(1));
}

/// The copy's edge and embedding writes insert only: a team row written after the run planned
/// its key as absent (knowledge `relate` and `write` take no writer lock) fails the run and stays
/// as the team wrote it; a higher-confidence source edge never replaces it. Rows are written in
/// chunks, so a copy larger than one chunk lands whole.
#[test]
fn the_copy_never_replaces_a_team_row_written_since_the_plan() {
    let Some(bare) = base_url() else {
        eprintln!("migrate_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let url = url_for(&bare, &schema("knowledge", "i"));
    let edge = |from: &str, to: &str, confidence: f32| {
        let mut e = Edge::new(
            SymbolId(from.into()),
            SymbolId(to.into()),
            EdgeKind::Other("precedes".into()),
            ResolutionTier::Parsed,
            "test",
        );
        e.confidence = Confidence::new(confidence);
        e
    };
    let mut team = pg_store(&url);
    team.upsert_edges(&[edge("a", "b", 0.5)]).unwrap();
    team.set_embedding(&SymbolId("a".into()), &[1.0, 0.0])
        .unwrap();
    let edges_before = sorted_edges(&team);
    let vectors_before = team.all_embeddings().unwrap();

    let mut copy = pg_store(&url);
    copy.begin_batch().unwrap();
    let err = copy
        .insert_new_edges(&[edge("c", "d", 0.9), edge("a", "b", 0.9)])
        .unwrap_err();
    assert!(err.to_string().contains("nothing was written"), "{err}");
    copy.rollback_batch().unwrap();
    copy.begin_batch().unwrap();
    let held = (SymbolId("a".into()), vec![0.0, 1.0]);
    let err = copy.insert_new_embeddings(&[&held]).unwrap_err();
    assert!(err.to_string().contains("nothing was written"), "{err}");
    copy.rollback_batch().unwrap();
    let team = pg_store(&url);
    assert_eq!(sorted_edges(&team), edges_before, "the team's edge stands");
    assert_eq!(team.all_embeddings().unwrap(), vectors_before);

    // More rows than one chunk land whole.
    let n = wicked_estate_store::postgres::MIGRATE_CHUNK * 2 + 1;
    let many: Vec<_> = (0..n)
        .map(|i| edge(&format!("n{i}"), "hub", 0.75))
        .collect();
    let vectors: Vec<(SymbolId, Vec<f32>)> = (0..n)
        .map(|i| (SymbolId(format!("n{i}")), vec![i as f32, 1.0]))
        .collect();
    copy.begin_batch().unwrap();
    copy.insert_new_edges(&many).unwrap();
    copy.insert_new_embeddings(&vectors.iter().collect::<Vec<_>>())
        .unwrap();
    copy.commit_batch().unwrap();
    let team = pg_store(&url);
    assert_eq!(sorted_edges(&team).len(), n + 1);
    assert_eq!(team.all_embeddings().unwrap().len(), n + 1);
}

#[test]
fn refusals_name_the_fix_and_never_the_url() {
    let Some(bare) = base_url() else {
        eprintln!("migrate_pg_cli: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    let mem = memory_fixture(&dir.join("memory.db"), &[memory("a fact", 50)], false);
    let refused = |args: &[&str], url: &str, why: &str| {
        let out = migrate(dir, url, args);
        assert_no_url(&out, &bare);
        assert!(!out.status.success(), "{why}: the run must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.trim().is_empty(), "{why}: the refusal says why");
    };
    // Without --to-env nothing is written, whatever WICKED_STORE_URL holds.
    refused(
        &["memory", "--from", &mem],
        &url_for(&bare, &schema("memory", "r0")),
        "no --to-env",
    );
    // A URL without ?schema= is refused before any connection.
    refused(&["memory", "--from", &mem, "--to-env"], &bare, "no schema");
    // A schema named for another store kind under the naming rule.
    refused(
        &["memory", "--from", &mem, "--to-env"],
        &url_for(&bare, &schema("knowledge", "r")),
        "memory into a knowledge schema",
    );
    // A memory store named as knowledge.
    refused(
        &["knowledge", "--from", &mem, "--to-env"],
        &url_for(&bare, &schema("knowledge", "r2")),
        "a memory store as knowledge",
    );
    // A store holding text written before secret redaction (an older build's: no
    // text_redaction_epoch) is refused, and left as it was.
    let old = memory_fixture(&dir.join("old.db"), &[memory("an old fact", 51)], false);
    rusqlite::Connection::open(&old)
        .unwrap()
        .execute("DELETE FROM meta WHERE k = 'text_redaction_epoch'", [])
        .unwrap();
    let out = migrate(
        dir,
        &url_for(&bare, &schema("memory", "r5")),
        &["memory", "--from", &old, "--to-env"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("REDACTION-PENDING"));
    // A missing source file is never created.
    let missing = dir.join("absent.db").to_string_lossy().into_owned();
    refused(
        &["memory", "--from", &missing, "--to-env"],
        &url_for(&bare, &schema("memory", "r3")),
        "a missing source",
    );
    assert!(!dir.join("absent.db").exists());
    // A code graph is re-indexed, never migrated.
    std::fs::write(dir.join("a.ts"), "export function f() { return 1; }\n").unwrap();
    let graph = dir.join("graph.db").to_string_lossy().into_owned();
    let idx = Command::new(env!("CARGO_BIN_EXE_wicked-estate"))
        .current_dir(dir)
        .args(["index", ".", "--db", &graph])
        .env("WICKED_ESTATE_EMIT_PROGRAM", "wicked-bus-absent-migrate")
        .env("WICKED_ESTATE_EMIT_DEADLETTER", dir.join("emit.ndjson"))
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .env_remove("WICKED_RUNTIME")
        .env_remove("WICKED_STORE_URL")
        .output()
        .unwrap();
    assert!(idx.status.success());
    refused(
        &["knowledge", "--from", &graph, "--to-env"],
        &url_for(&bare, &schema("knowledge", "r4")),
        "a code graph",
    );
    // A team code graph under a schema name the naming rule does not cover is refused too.
    let code = url_for(&bare, &format!("mig_code_{}", std::process::id()));
    let idx = Command::new(env!("CARGO_BIN_EXE_wicked-estate"))
        .current_dir(dir)
        .args(["index", ".", "--db", &code])
        .env("WICKED_ESTATE_EMIT_PROGRAM", "wicked-bus-absent-migrate")
        .env("WICKED_ESTATE_EMIT_DEADLETTER", dir.join("emit.ndjson"))
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .env_remove("WICKED_RUNTIME")
        .env_remove("WICKED_STORE_URL")
        .output()
        .unwrap();
    assert!(
        idx.status.success(),
        "{}",
        String::from_utf8_lossy(&idx.stderr)
    );
    let before = sorted_nodes(&pg_store(&code));
    refused(
        &["memory", "--from", &mem, "--to-env"],
        &code,
        "a team code graph",
    );
    assert_eq!(sorted_nodes(&pg_store(&code)), before);
    // The URL pasted as an operand: the parse error would echo it, so it is not printed.
    let url = url_for(&bare, &schema("memory", "r6"));
    let out = migrate(dir, &url, &["memory", "--from", &mem, "--to-env", &url]);
    assert_no_url(&out, &bare);
    assert!(String::from_utf8_lossy(&out.stderr).contains("not printed"));
    // An embedding row that does not decode would be dropped silently: refused instead.
    let bad = memory_fixture(&dir.join("bad.db"), &[memory("a vector fact", 52)], false);
    rusqlite::Connection::open(&bad)
        .unwrap()
        .execute("UPDATE embeddings SET dim = dim + 1", [])
        .unwrap();
    refused(
        &["memory", "--from", &bad, "--to-env"],
        &url_for(&bare, &schema("memory", "r7")),
        "an embedding that does not decode",
    );
}
