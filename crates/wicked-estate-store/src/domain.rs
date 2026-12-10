//! `DomainStore`: the storage seam the memory and knowledge engines run on, so both are
//! backend-agnostic. It is [`GraphStore`] (all the graph reads and writes the engines need) plus
//! the capabilities stores keep inherent: embeddings, vector-nearest, node deletion, batch
//! rollback, meta reads, a commit-visibility version and WAL checkpointing. Each engine holds a
//! `Box<dyn DomainStore>`.

use wicked_estate_core::{GraphStore, Result, SymbolId};

use crate::{SqliteStore, WalCheckpointStats};

/// What the memory and knowledge engines require of a storage backend.
pub trait DomainStore: GraphStore {
    /// Store or replace the embedding vector for a symbol. A backend whose `capabilities()`
    /// report `vector_search: false` stores nothing and returns `Ok`.
    fn set_embedding(&mut self, symbol: &SymbolId, vec: &[f32]) -> Result<()>;
    /// The `k` nearest symbols to `query_vec` by cosine similarity. Empty on a backend whose
    /// `capabilities()` report `vector_search: false`.
    fn nearest(&self, query_vec: &[f32], k: usize) -> Result<Vec<(SymbolId, f32)>>;
    /// Hard-delete nodes (with their FTS/vector rows and incident edges); returns rows removed.
    fn remove_nodes(&mut self, ids: &[SymbolId]) -> Result<usize>;
    /// Discard every write since `begin_batch`; a no-op when no batch is open.
    fn rollback_batch(&mut self) -> Result<()>;
    /// Read a `meta` key; `None` when absent.
    fn meta_get(&self, key: &str) -> Result<Option<String>>;
    /// A value that changes whenever ANOTHER connection commits to this store (SQLite's
    /// `PRAGMA data_version`). A reader compares it before and after a multi-step read.
    fn data_version(&self) -> Result<u64>;
    /// Serialize a read-modify-write against every other `writer` of this store, in any process
    /// (scope items B2/C6). Call it before the reads the write depends on; the serialization holds
    /// until the batch ends, so the caller ends it with `commit_batch` or, on any error,
    /// `rollback_batch`. `writer` names the engine (`memory`, `knowledge`): one lock per store
    /// and engine.
    ///
    /// Postgres opens the batch (refused inside an already open one, so a nested serialized
    /// write never commits its outer write early) and takes a transaction-scoped advisory lock
    /// (waits at most 30 s, then fails `WRITER-BUSY`, leaving no batch open). A waiting writer
    /// holds one connection of its process's pool, so a process runs its writes to one store
    /// through one engine (the MCP server holds one `&mut` engine per store): many engines
    /// waiting in one process could take the connections the lock holder still needs, and the
    /// holder would then fail on the pool's acquire timeout. SQLite does nothing: a SQLite batch
    /// already holds the database write lock from `BEGIN IMMEDIATE`, and outside a batch SQLite
    /// keeps its existing behaviour unchanged.
    fn begin_serialized_write(&mut self, writer: &str) -> Result<()>;
    /// TRUNCATE-checkpoint the backend's WAL (busy-tolerant, never blocking). Backends without a
    /// SQLite WAL keep this default: a no-op returning the `-1` no-WAL sentinel stats.
    fn checkpoint_truncate(&mut self) -> Result<WalCheckpointStats> {
        Ok(WalCheckpointStats::default())
    }
}

impl DomainStore for SqliteStore {
    fn set_embedding(&mut self, symbol: &SymbolId, vec: &[f32]) -> Result<()> {
        SqliteStore::set_embedding(self, symbol, vec)
    }
    fn nearest(&self, query_vec: &[f32], k: usize) -> Result<Vec<(SymbolId, f32)>> {
        SqliteStore::nearest(self, query_vec, k)
    }
    fn remove_nodes(&mut self, ids: &[SymbolId]) -> Result<usize> {
        SqliteStore::remove_nodes(self, ids)
    }
    fn rollback_batch(&mut self) -> Result<()> {
        SqliteStore::rollback_batch(self)
    }
    fn meta_get(&self, key: &str) -> Result<Option<String>> {
        SqliteStore::meta_get(self, key)
    }
    fn data_version(&self) -> Result<u64> {
        SqliteStore::data_version(self)
    }
    fn begin_serialized_write(&mut self, _writer: &str) -> Result<()> {
        // A batch holds the write lock from BEGIN IMMEDIATE; outside one, unchanged behaviour.
        Ok(())
    }
    fn checkpoint_truncate(&mut self) -> Result<WalCheckpointStats> {
        SqliteStore::checkpoint_truncate(self)
    }
}

/// Postgres backend. Capability-honest (ADR-003): it reports `vector_search: false`, so
/// embeddings are not stored and `nearest` yields nothing; recall falls back to graph + keyword
/// retrieval (the designed RRF fallback).
#[cfg(feature = "postgres")]
impl DomainStore for crate::PostgresStore {
    fn set_embedding(&mut self, _symbol: &SymbolId, _vec: &[f32]) -> Result<()> {
        // No vector backend on PG (StoreCapabilities.vector_search == false): nothing to store.
        Ok(())
    }
    fn nearest(&self, _query_vec: &[f32], _k: usize) -> Result<Vec<(SymbolId, f32)>> {
        // No vector candidates: recall fuses graph + keyword only (RRF fallback per ADR-003).
        Ok(Vec::new())
    }
    fn remove_nodes(&mut self, ids: &[SymbolId]) -> Result<usize> {
        crate::PostgresStore::remove_nodes(self, ids)
    }
    fn rollback_batch(&mut self) -> Result<()> {
        crate::PostgresStore::rollback_batch(self)
    }
    fn meta_get(&self, key: &str) -> Result<Option<String>> {
        crate::PostgresStore::meta_get(self, key)
    }
    fn begin_serialized_write(&mut self, writer: &str) -> Result<()> {
        crate::PostgresStore::begin_serialized_write(self, writer)
    }
    fn data_version(&self) -> Result<u64> {
        // No exact equivalent yet: PG has no per-database commit counter, and a version row the
        // writers bump is store DDL (scope item C4). A guessed value could not see another
        // session's commit, so a reader that needs it is refused instead of answered mixed.
        Err(wicked_estate_core::Error::Invalid(
            "data_version is not available on the Postgres store yet (scope item C4)".into(),
        ))
    }
}
