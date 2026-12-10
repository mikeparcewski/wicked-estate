//! C2: the memory engine's vector lane on a live Postgres store. Before C2 the Postgres
//! `DomainStore` dropped every vector (`set_embedding` was a no-op and `nearest` empty), so a
//! vector recall on Postgres found nothing. Needs `--features postgres` and `TEST_POSTGRES_URL`;
//! skips without them (the repo convention). The run gets a schema of its own.

#![cfg(feature = "postgres")]

use wicked_estate_memory::{MemoryEngine, RecallMode, ScopeFilter};
use wicked_estate_memory_core::{MemKind, Memory, Scope, Tier};
use wicked_estate_store::{DomainStore, PgSchema, PostgresStore};

#[test]
fn a_captured_memory_is_recalled_by_vector_on_postgres() {
    let Some(url) = std::env::var("TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("postgres_embeddings: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = PgSchema::parse(&format!("pge_mem_{}_{nanos}", std::process::id())).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ext = dir.path().join("mem.memext");
    let open = || -> Box<dyn DomainStore> { Box::new(PostgresStore::open(&url, &schema).unwrap()) };

    let scope = Scope::parse("project:c2");
    let mem = Memory::new(
        MemKind::Fact,
        Tier::Semantic,
        scope.clone(),
        "the settlement batch posts to the ledger at midnight",
        1,
    );
    let mut writer = MemoryEngine::with_backend(open(), ext.to_str().unwrap()).unwrap();
    writer.capture(&mem).unwrap();

    // An explicit vector-only recall uses the vector lane even with the default hash embedder.
    let recall = |eng: &MemoryEngine| {
        eng.recall_mode(
            &mem.content,
            ScopeFilter::Ancestors(&scope),
            &[],
            2000,
            2,
            RecallMode::VectorOnly,
        )
        .unwrap()
    };
    let hits = recall(&writer);
    assert!(
        hits.iter().any(|r| r.id == mem.symbol()),
        "the vector lane finds the captured memory: {:?}",
        hits.iter().map(|r| &r.id).collect::<Vec<_>>()
    );

    // Another engine on the same team store (another process, in team mode) sees the vector.
    let reader = MemoryEngine::with_backend(open(), ext.to_str().unwrap()).unwrap();
    assert!(recall(&reader).iter().any(|r| r.id == mem.symbol()));

    // Erasure takes the vector out of the store, not only the memory out of recall (recall
    // filters out vectors whose node is gone, so it alone cannot see a leaked vector).
    assert_eq!(writer.erase("project:c2").unwrap(), 1);
    assert!(recall(&writer).is_empty());
    assert!(
        recall(&reader).is_empty(),
        "the other engine sees the erase"
    );
    let left = PostgresStore::open_readonly(&url, &schema)
        .unwrap()
        .all_embeddings()
        .unwrap();
    assert!(
        !left.iter().any(|(id, _)| id == &mem.symbol()),
        "the erased memory's vector is gone from the store"
    );
}
