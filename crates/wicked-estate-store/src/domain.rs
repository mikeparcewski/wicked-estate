//! `DomainStore`: the storage seam the memory and knowledge engines run on, so both are
//! backend-agnostic. It is [`GraphStore`] (all the graph reads and writes the engines need) plus
//! the capabilities stores keep inherent: embeddings, vector-nearest, node deletion, batch
//! rollback, meta reads, a commit-visibility version and WAL checkpointing. Each engine holds a
//! `Box<dyn DomainStore>`.

use wicked_estate_core::{GraphStore, Result, SymbolId};

use crate::{SqliteStore, WalCheckpointStats};

/// What the memory and knowledge engines require of a storage backend.
pub trait DomainStore: GraphStore {
    /// Store or replace the embedding vector for a symbol (non-empty; an empty one is refused).
    fn set_embedding(&mut self, symbol: &SymbolId, vec: &[f32]) -> Result<()>;
    /// The `k` nearest symbols to `query_vec` by cosine similarity, highest first, ties by symbol.
    /// A stored vector of another dimension is skipped.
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
    fn checkpoint_truncate(&mut self) -> Result<WalCheckpointStats> {
        SqliteStore::checkpoint_truncate(self)
    }
}

/// Postgres backend. Embeddings live in the store's `embeddings` table and `nearest` is the same
/// brute-force cosine scan SQLite runs (C2 phase 1, no extension). They work although the store's
/// `capabilities().vector_search` is `false`: that flag is about the graph/MCP vector path
/// (`SemanticSearch`), which has no Postgres vector store yet; the engines never read it.
#[cfg(feature = "postgres")]
impl DomainStore for crate::PostgresStore {
    fn set_embedding(&mut self, symbol: &SymbolId, vec: &[f32]) -> Result<()> {
        crate::PostgresStore::set_embedding(self, symbol, vec)
    }
    fn nearest(&self, query_vec: &[f32], k: usize) -> Result<Vec<(SymbolId, f32)>> {
        crate::PostgresStore::nearest(self, query_vec, k)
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
    fn data_version(&self) -> Result<u64> {
        // No exact equivalent yet: PG has no per-database commit counter, and a version row the
        // writers bump is store DDL (scope item C4). A guessed value could not see another
        // session's commit, so a reader that needs it is refused instead of answered mixed.
        Err(wicked_estate_core::Error::Invalid(
            "data_version is not available on the Postgres store yet (scope item C4)".into(),
        ))
    }
}
