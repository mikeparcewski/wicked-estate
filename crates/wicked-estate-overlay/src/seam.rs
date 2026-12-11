//! The xedge backend seam (C5): what the knowledge plane, memory's about-edges and the
//! [`OverlayReader`](crate::OverlayReader) need of a cross-edge store, so the overlay can live in
//! SQLite (`xedge.db`, [`XedgeStore`](crate::XedgeStore)) or in a team Postgres. Both traits cover
//! the plain rows (`xedges`: `about`, `mentions`, …) and the typed rows (`typed_xedges`).
//!
//! Every backend passes the same conformance suite (`tests/xedge_conformance.rs`): same rows, same
//! order (byte order on text), same refusals.

use std::sync::Arc;

use wicked_estate_core::Result;

use crate::{TypedXEdge, XEdge, XedgeReader, XedgeStore};

/// The write side of a cross-edge store; [`reader`](Self::reader) mints its read side.
pub trait XedgeWrite: Send + Sync {
    /// The persisted schema version ([`XEDGE_SCHEMA_VERSION`](crate::XEDGE_SCHEMA_VERSION) when
    /// current).
    fn schema_version(&self) -> Result<i64>;
    /// Insert, or replace on the full key, one plain cross-edge.
    fn put_edge(&self, edge: &XEdge) -> Result<()>;
    /// Plain cross-edge row count.
    fn len(&self) -> Result<u64>;
    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    /// Delete every plain row whose source is `(src_engine, src_id)`; returns rows removed.
    fn delete_by_src_id(&self, src_engine: &str, src_id: &str) -> Result<u64>;
    /// Insert or update one typed edge; refuses an unknown rel, an empty owner and a self-loop.
    fn put_typed(&self, e: &TypedXEdge) -> Result<()>;
    /// [`put_typed`](Self::put_typed) for many edges: all are checked first, then all land or none.
    fn put_typed_batch(&self, edges: &[TypedXEdge]) -> Result<()>;
    /// Delete every typed edge any of `owners` asserted, in one transaction; returns rows removed.
    fn delete_typed_by_owners(&self, owners: &[String]) -> Result<u64>;
    /// Delete every typed edge `owner` asserted; returns rows removed.
    fn delete_typed_by_owner(&self, owner: &str) -> Result<u64>;
    /// Delete every link of `src_ids`, in ONE transaction that gives up after `bound`: every plain
    /// row whose source is one of `src_ids` under one of `src_engines`, and every typed row one of
    /// `src_ids` owns. Returns rows removed. A lock wait longer than `bound` (on Postgres also a
    /// statement running that long) fails the call, and then nothing is deleted. The default
    /// runs the existing deletes one after another, unbounded; both stores here override it.
    fn delete_links(
        &self,
        src_engines: &[&str],
        src_ids: &[String],
        bound: std::time::Duration,
    ) -> Result<u64> {
        let _ = bound;
        let mut n = 0;
        for engine in src_engines {
            for id in src_ids {
                n += self.delete_by_src_id(engine, id)?;
            }
        }
        Ok(n + self.delete_typed_by_owners(src_ids)?)
    }
    /// Typed edge row count.
    fn typed_len(&self) -> Result<u64>;
    /// A read handle on the same store.
    fn reader(&self) -> Arc<dyn XedgeRead>;
}

/// The read side of a cross-edge store.
pub trait XedgeRead: Send + Sync {
    /// Plain rows whose TARGET is `(engine, id)` and whose rel is in `rels` (empty = any).
    fn in_edges(&self, engine: &str, id: &str, rels: &[&str]) -> Result<Vec<XEdge>>;
    /// Plain rows whose SOURCE is `(engine, id)` and whose rel is in `rels` (empty = any).
    fn out_edges(&self, engine: &str, id: &str, rels: &[&str]) -> Result<Vec<XEdge>>;
    /// Typed rows whose SOURCE is `(store, id)`, filtered to `rels` (empty = every typed rel), at
    /// most `limit`, ordered by rel, source, target and owner (byte order).
    fn typed_out(
        &self,
        store: &str,
        id: &str,
        rels: &[&str],
        limit: usize,
    ) -> Result<Vec<TypedXEdge>>;
    /// Typed rows whose TARGET is `(store, id)`; otherwise as [`typed_out`](Self::typed_out).
    fn typed_in(
        &self,
        store: &str,
        id: &str,
        rels: &[&str],
        limit: usize,
    ) -> Result<Vec<TypedXEdge>>;
    /// Whether any row, plain or typed, has `(engine, id)` at either end (one read snapshot).
    fn has_link(&self, engine: &str, id: &str) -> Result<bool>;
    /// A value that changes when another handle commits a write to this store. A reader compares
    /// it before and after a multi-step read.
    fn data_version(&self) -> Result<u64>;
    /// The distinct owners starting with `prefix`, in byte order, at most `limit`; `prefix` must
    /// end in printable ASCII.
    fn typed_owners_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<String>>;
    /// Every typed edge `owner` asserted, in the [`typed_out`](Self::typed_out) order.
    fn typed_by_owner(&self, owner: &str) -> Result<Vec<TypedXEdge>>;
    /// Every plain row, in key order (byte order on text): a whole-store copy (`wicked-estate
    /// migrate`) reads the store with it.
    fn all_edges(&self) -> Result<Vec<XEdge>>;
    /// Every typed row, in the [`typed_out`](Self::typed_out) key order, byte order on text (a
    /// missing `typed_xedges` table counts as empty).
    fn all_typed(&self) -> Result<Vec<TypedXEdge>>;
}

/// SQLite (`xedge.db`): every method forwards to the inherent one.
impl XedgeWrite for XedgeStore {
    fn schema_version(&self) -> Result<i64> {
        XedgeStore::schema_version(self)
    }
    fn put_edge(&self, edge: &XEdge) -> Result<()> {
        XedgeStore::put_edge(self, edge)
    }
    fn len(&self) -> Result<u64> {
        XedgeStore::len(self)
    }
    fn delete_by_src_id(&self, src_engine: &str, src_id: &str) -> Result<u64> {
        XedgeStore::delete_by_src_id(self, src_engine, src_id)
    }
    fn put_typed(&self, e: &TypedXEdge) -> Result<()> {
        XedgeStore::put_typed(self, e)
    }
    fn put_typed_batch(&self, edges: &[TypedXEdge]) -> Result<()> {
        XedgeStore::put_typed_batch(self, edges)
    }
    fn delete_typed_by_owners(&self, owners: &[String]) -> Result<u64> {
        XedgeStore::delete_typed_by_owners(self, owners)
    }
    fn delete_typed_by_owner(&self, owner: &str) -> Result<u64> {
        XedgeStore::delete_typed_by_owner(self, owner)
    }
    fn delete_links(
        &self,
        src_engines: &[&str],
        src_ids: &[String],
        bound: std::time::Duration,
    ) -> Result<u64> {
        XedgeStore::delete_links(self, src_engines, src_ids, bound)
    }
    fn typed_len(&self) -> Result<u64> {
        XedgeStore::typed_len(self)
    }
    fn reader(&self) -> Arc<dyn XedgeRead> {
        Arc::new(XedgeStore::reader(self))
    }
}

impl XedgeRead for XedgeReader {
    fn in_edges(&self, engine: &str, id: &str, rels: &[&str]) -> Result<Vec<XEdge>> {
        XedgeReader::in_edges(self, engine, id, rels)
    }
    fn out_edges(&self, engine: &str, id: &str, rels: &[&str]) -> Result<Vec<XEdge>> {
        XedgeReader::out_edges(self, engine, id, rels)
    }
    fn typed_out(
        &self,
        store: &str,
        id: &str,
        rels: &[&str],
        limit: usize,
    ) -> Result<Vec<TypedXEdge>> {
        XedgeReader::typed_out(self, store, id, rels, limit)
    }
    fn typed_in(
        &self,
        store: &str,
        id: &str,
        rels: &[&str],
        limit: usize,
    ) -> Result<Vec<TypedXEdge>> {
        XedgeReader::typed_in(self, store, id, rels, limit)
    }
    fn has_link(&self, engine: &str, id: &str) -> Result<bool> {
        XedgeReader::has_link(self, engine, id)
    }
    fn data_version(&self) -> Result<u64> {
        XedgeReader::data_version(self)
    }
    fn typed_owners_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<String>> {
        XedgeReader::typed_owners_with_prefix(self, prefix, limit)
    }
    fn typed_by_owner(&self, owner: &str) -> Result<Vec<TypedXEdge>> {
        XedgeReader::typed_by_owner(self, owner)
    }
    fn all_edges(&self) -> Result<Vec<XEdge>> {
        XedgeReader::all_edges(self)
    }
    fn all_typed(&self) -> Result<Vec<TypedXEdge>> {
        XedgeReader::all_typed(self)
    }
}
