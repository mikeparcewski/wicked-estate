//! The knowledge engine on an explicit `DomainStore` backend (C1): the same write, ingest,
//! recall, relate and forget round trip on SQLite (always) and on a live Postgres (with
//! `--features postgres` and `TEST_POSTGRES_URL`; skips gracefully otherwise, the repo convention).
//!
//! The Postgres run shares its database with other runs and never drops tables: every scope and
//! word it writes is unique to the run, and it erases what it wrote.

use wicked_estate_knowledge::{
    ForgetTarget, KClass, KNode, KnowledgeEngine, NeighborsQuery, Visible, XedgeStore,
};
use wicked_estate_store::{DomainStore, SqliteStore};

/// `neighbors_ok`: whether the typed-neighbourhood walk can answer on this backend. It needs
/// `data_version`, which Postgres refuses until scope item C4.
fn round_trip(store: Box<dyn DomainStore>, spec: &str, tag: &str, neighbors_ok: bool) {
    let mut e = KnowledgeEngine::with_backend(store, spec)
        .expect("engine on the backend")
        .with_xedge_store(std::sync::Arc::new(XedgeStore::in_memory().unwrap()));
    let scope = format!("project:{tag}");
    let word = format!("zq{tag}");

    let note = KNode::new(
        KClass::Concept,
        format!("The {word} ledger settles nightly."),
        &scope,
        "notes/ledger.md",
        1,
    );
    let note_sym = e.write(&note).expect("write");
    let (doc, chunks) = e
        .ingest(
            "Settlement design",
            &[format!("Settlement for {word} runs after the close.")],
            &scope,
            "docs/settle.md",
            1,
        )
        .expect("ingest");
    assert_eq!(chunks.len(), 1);

    let hits = e.recall(&word, 2000, Some(&scope), 2).expect("recall");
    let contents: Vec<&str> = hits.iter().map(|h| h.content.as_str()).collect();
    assert!(
        contents.iter().any(|c| c.contains("ledger settles")),
        "recall surfaces the written note: {contents:?}"
    );
    assert!(
        contents.iter().any(|c| c.contains("runs after the close")),
        "recall surfaces the ingested chunk: {contents:?}"
    );

    e.relate(&note_sym, &doc, "explains", 0.8, 2, "test")
        .expect("relate both live endpoints");
    let out = e.out_edges(&note_sym).expect("out edges");
    assert!(out.iter().any(|x| x.target == doc), "the typed edge landed");

    let q = NeighborsQuery {
        store: "knowledge".into(),
        id: note_sym.0.clone(),
        rels: vec![],
        depth: 1,
        visible: Visible::none(),
    };
    let walk = e.neighbors(&q, &SqliteStore::in_memory().unwrap());
    if neighbors_ok {
        walk.expect("the walk answers on this backend");
    } else {
        let err = walk
            .expect_err("the walk refuses without data_version")
            .to_string();
        assert!(err.contains("data_version"), "names the gap: {err}");
    }

    let report = e
        .forget(&ForgetTarget::ScopePrefix(scope.clone()))
        .expect("forget the run's scope");
    assert_eq!(report.forgotten, 3, "note, doc and its chunk");
    assert!(e.node(&note_sym).expect("node").is_none());
    assert_eq!(e.count(None, Some(&scope)).expect("count"), 0);
}

#[test]
fn sqlite_backend_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("k.db");
    let spec = path.to_str().unwrap();
    let store: Box<dyn DomainStore> = Box::new(SqliteStore::open(spec).unwrap());
    round_trip(store, spec, "sqlite", true);
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_backend_round_trips() {
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("knowledge_backend: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let tag = format!(
        "pg{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    // A schema of the run's own (every Postgres open names its schema).
    let schema = wicked_estate_store::PgSchema::for_store(
        wicked_estate_store::PgStoreKind::Knowledge,
        Some(&tag),
    )
    .expect("schema name");
    let store: Box<dyn DomainStore> =
        Box::new(wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres"));
    let sep = if url.contains('?') { '&' } else { '?' };
    round_trip(store, &format!("{url}{sep}schema={schema}"), &tag, false);
}
