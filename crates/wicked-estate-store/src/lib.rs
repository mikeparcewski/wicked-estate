//! `wicked-estate-store` — [`GraphStore`] implementations.
//!
//! [`MemStore`] is the in-memory reference impl that proves the [`GraphStore`] contract (it
//! passes `wicked_estate_core::conformance::graph_store_suite`). The SQLite+FTS5+sqlite-vec default store
//! and the SurrealDB challenger land at Wave 1.5 behind the same trait, chosen by bake-off
//!.

// (estate#333, wicked-core#957) A diagnostic line never kills the thread that writes it. std's
// `eprintln!` PANICS when the write fails, and a Node host (wicked-crew loading wicked-core through
// its napi addon, which links this crate) hands the process a stderr that is a non-blocking pipe:
// when the reader lags, the write fails with EAGAIN and the thread dies with no trace. This
// crate-wide shadow (textual scope: every module declared below) writes the same line and drops it
// when stderr refuses it. Unit tests keep std's macro, whose output the test harness captures.
#[cfg(not(test))]
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

pub mod domain;
mod pg_spec;
pub mod sqlite;
pub mod writer_lock;
pub use domain::DomainStore;
pub use pg_spec::{PgSchema, PgStoreKind, split_pg_spec, store_key};
pub use sqlite::{
    AccessRecord, CompactStats, RedactionReport, SearchMissRecord, SqliteStore, TelemetryImport,
    WalCheckpointStats,
};
// `Annotation` now lives in the core spine (the typed-annotations seam); re-export it here so
// existing callers of `wicked_estate_store::Annotation` keep compiling.
pub use wicked_estate_core::Annotation;

// W1.5 bake-off challenger — compiled ONLY with --features surrealdb.
#[cfg(feature = "surrealdb")]
pub mod surreal;
#[cfg(feature = "surrealdb")]
pub use surreal::SurrealStore;

#[cfg(feature = "pool")]
pub mod pool;
#[cfg(feature = "pool")]
pub use pool::{SqlitePool, open_sqlite_pool};

// Postgres backend — compiled ONLY with --features postgres.
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "postgres")]
pub use postgres::PostgresStore;

// ── Vector math helpers for MemStore (no external deps) ────────────────────

#[inline]
fn mem_l2_norm(v: &[f32]) -> f32 {
    v.iter().map(|x| x * x).sum::<f32>().sqrt()
}

#[inline]
fn mem_cosine_similarity(a: &[f32], b: &[f32], a_norm: f32) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let b_norm = mem_l2_norm(b);
    if a_norm == 0.0 || b_norm == 0.0 {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    (dot / (a_norm * b_norm)).clamp(-1.0, 1.0)
}

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
// `Annotation` is brought into module scope by the `pub use wicked_estate_core::Annotation` above.
use wicked_estate_core::support::{
    EdgeKey, EdgeSupport, StoredFacts, SupportFact, SupportOwner, SupportOwnerState,
    SupportReplacement, base_upsert_wins, fact_key, normalize_facts, plan_replacement,
    project_edge,
};
use wicked_estate_core::{
    Change, ChangeOp, Direction, Edge, EdgeKind, Error, GraphRead, GraphStats, GraphStore,
    GraphWrite, HistoricalEdge, Node, NodeKind, NodeSemantics, RepoInfo, Result, StoreCapabilities,
    Subgraph, SymbolId, SymbolIndex, SymbolQuery, TraversalSpec, UnresolvedRef,
};

/// In-memory graph store: reference implementation + test double for the trait contract.
#[derive(Debug, Default)]
pub struct MemStore {
    nodes: HashMap<SymbolId, Node>,
    /// Multi-file symbol contributions (M4 / Option A — wicked-estate#152): per symbol, the map
    /// `contributing file → the Node record THAT file's extraction produced`. `nodes` is a derived
    /// projection of the PREFERRED contribution (definition before declaration, lexicographic file
    /// tiebreak — see [`preferred_contribution`]); `remove_file` deletes a file's contribution and
    /// re-homes nodes with survivors instead of deleting them. `BTreeMap` for deterministic order.
    node_files: HashMap<SymbolId, BTreeMap<String, Node>>,
    edges: Vec<Edge>,
    /// Edge contributions (wicked-estate#543): for a `(source, target, kind)` key asserted by MORE
    /// than one file, `file → the Edge that file asserted`. Sparse: a key asserted by one file has
    /// no entry (its `edges` row is the whole truth). `remove_file` re-asserts the survivors of a
    /// key its file contributed to, so the edge stays, owned by another asserting file.
    edge_files: HashMap<EdgeKey, BTreeMap<String, Edge>>,
    unresolved: Vec<UnresolvedRef>,
    /// Wave 2.6: file → content digest map for incremental re-indexing.
    file_digests: HashMap<String, String>,
    in_batch: bool,
    // W11.1: content-addressed source-text store (git_sha → text).
    content: HashMap<String, String>,
    // W11.1: file → git_sha pointer into content.
    file_git_shas: HashMap<String, String>,
    // #220: file → its value-flow call references (JSON), removed with the file.
    file_call_refs: HashMap<String, String>,
    // W11.2: versioned query cache.
    cache: HashMap<String, (i64, String)>, // key → (version, value)
    graph_version: i64,
    // W5.2: per-symbol embedding vectors.
    embeddings: HashMap<SymbolId, Vec<f32>>,
    // W7.4 / W11.3: arbitrary key-value meta store (mirrors SqliteStore meta table).
    pub meta: HashMap<String, String>,
    // W7: repo provenance.
    repo_info: Option<RepoInfo>,
    // Semantic linking: symbol → NodeSemantics (description / requirement / validated).
    semantics: HashMap<SymbolId, NodeSemantics>,
    // W7: change log.
    changes: Vec<Change>,
    change_seq: u64,
    // W7: read-only edge history.
    // edge_history_files[i] is the file that was removed when edge_history[i] was archived.
    // Stored separately because HistoricalEdge (wicked-estate-core) carries no file field — the archived
    // edge may have been created without a location (e.g. synthetic edges).
    edge_history: Vec<HistoricalEdge>,
    edge_history_files: Vec<String>,
    history_archive_seq: u64,
    history_enabled: bool,
    // Typed annotations, kept in insertion order so per-symbol reads and type-filtered reads are
    // deterministic. A bare push (not upsert) — many annotations per symbol, including duplicate
    // (type, key). Mirrors the SQLite `annotations` table (no FK enforced; annotate is a no-op for
    // absent symbols, matching the SQLite sid-lookup behaviour).
    annotations: Vec<(SymbolId, Annotation)>,
    // Monotonic counter used to stamp `ts` when an annotation is written with ts == 0, so ordering
    // by ts is stable in-memory without a wall clock (the SQLite store uses strftime there).
    annotation_seq: i64,
    // M8/DoD-XA4: per-symbol live-node EPOCH, mirroring SQLite's `symbols.gen` (the Rust field is
    // `epoch` because `gen` is a reserved keyword). Bumped in `upsert_nodes` when a symbol that HAD a
    // node (`had_node`) but has none now gets one again (reuse-after-delete). Survives `remove_file`
    // exactly as the SQLite intern row does.
    epoch: HashMap<SymbolId, u64>,
    // M8/DoD-XA4: sticky "a node has EVER existed for this symbol" set, mirroring SQLite's
    // `symbols.had_node`. Set on first node insert, never cleared by `remove_file`. Distinguishes a
    // reuse-after-delete (in this set, no live node → bump) from a first-ever / edge-only symbol
    // getting its first node (not in this set → no bump, epoch stays 0).
    had_node: HashSet<SymbolId>,
    // TS-S2A support plane (`wicked_estate_core::support`): per public edge key, every owner's
    // facts keyed by `(owner, fact_id)` (the producer's opaque id); the same identities indexed per owner; each owner's
    // generation; and the kept-aside base contribution of every supported key. `BTreeMap`s, so
    // reads are ordered `(producer, snapshot, fact_key)` with no sort step.
    supports: BTreeMap<EdgeKey, BTreeMap<(SupportOwner, String), Edge>>,
    owner_facts: BTreeMap<SupportOwner, BTreeSet<(EdgeKey, String)>>,
    support_generations: BTreeMap<SupportOwner, u64>,
    edge_base: BTreeMap<EdgeKey, Edge>,
}

impl MemStore {
    /// Create a new in-memory store. `history_enabled` defaults to `false` (opt-in).
    pub fn new() -> Self {
        Self {
            history_enabled: false,
            ..Default::default()
        }
    }

    /// Create a new in-memory store with edge-history archival enabled.
    /// Used by conformance tests that assert history behaviour.
    pub fn new_with_history() -> Self {
        Self {
            history_enabled: true,
            ..Default::default()
        }
    }

    /// Enable or disable edge-history archival (default: `true`).
    pub fn set_history_enabled(&mut self, on: bool) {
        self.history_enabled = on;
    }

    fn kind_allowed(spec_kinds: &[EdgeKind], kind: &EdgeKind) -> bool {
        spec_kinds.is_empty() || spec_kinds.contains(kind)
    }

    /// The endpoint a traversal advances to across `e`, relative to `dir` and the node it is
    /// standing on. Shared by the expansion step and the depth-horizon probe so the two can never
    /// disagree about what "the next node" is (wicked-estate#190).
    fn advance_to(dir: Direction, e: &Edge, cur: &SymbolId) -> SymbolId {
        match dir {
            Direction::Dependents => e.source.clone(),
            Direction::Dependencies => e.target.clone(),
            Direction::Both => {
                if &e.source == cur {
                    e.target.clone()
                } else {
                    e.source.clone()
                }
            }
        }
    }

    /// All file paths that have a stored digest. Used by the incremental CLI to detect deletions.
    pub fn indexed_files(&self) -> Vec<String> {
        self.file_digests.keys().cloned().collect()
    }

    /// Remove the digest entry for `file`. Called when a deleted file is cleaned up.
    pub fn remove_file_digest(&mut self, file: &str) {
        self.file_digests.remove(file);
    }

    // -----------------------------------------------------------------------
    // W11.2 — Versioned query cache (prior art versioned cache-port pattern).
    // -----------------------------------------------------------------------

    /// Return the cached value for `key` only if it was stored at the current graph version.
    /// Returns `None` when the key is absent or was stored at a prior version.
    pub fn cache_get(&self, key: &str) -> Result<Option<String>> {
        match self.cache.get(key) {
            Some((ver, val)) if *ver == self.graph_version => Ok(Some(val.clone())),
            _ => Ok(None),
        }
    }

    /// Store `value` for `key` at the current graph version.
    pub fn cache_put(&mut self, key: &str, value: &str) -> Result<()> {
        let value = &*wicked_estate_core::redact::scrub(value);
        self.cache
            .insert(key.to_string(), (self.graph_version, value.to_string()));
        Ok(())
    }

    /// Increment the graph version. All cache entries stored at prior versions become stale.
    pub fn bump_version(&mut self) -> Result<()> {
        self.graph_version += 1;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // W5.2 — Vector embeddings (inherent, mirrors SqliteStore API).
    // -----------------------------------------------------------------------

    /// Store (or replace) the embedding vector for `symbol`.
    pub fn set_embedding(&mut self, symbol: &SymbolId, vec: &[f32]) -> Result<()> {
        if vec.is_empty() {
            return Err(wicked_estate_core::Error::Invalid(
                "embedding vector must be non-empty".into(),
            ));
        }
        self.embeddings.insert(symbol.clone(), vec.to_vec());
        Ok(())
    }

    /// Retrieve the stored embedding vector for `symbol`, or `None` if absent.
    pub fn embedding(&self, symbol: &SymbolId) -> Result<Option<Vec<f32>>> {
        Ok(self.embeddings.get(symbol).cloned())
    }

    /// Compact the store: prune dangling edges, stale cache entries, orphan embeddings and
    /// content, and edge-history beyond the 20-row-per-file retention window.
    /// Mirrors [`SqliteStore::compact`] — no VACUUM step because there is no on-disk file.
    pub fn compact(&mut self) -> Result<crate::sqlite::CompactStats> {
        // (1) prune dangling edges.
        let dangling_edges = self.prune_dangling_edges()?;

        // (2) prune stale cache rows.
        let current_ver = self.graph_version;
        let before_cache = self.cache.len();
        self.cache.retain(|_, (ver, _)| *ver >= current_ver);
        let stale_cache_rows = before_cache - self.cache.len();

        // (3) orphan embeddings: symbol not in nodes.
        let before_emb = self.embeddings.len();
        let nodes = &self.nodes;
        self.embeddings.retain(|sym, _| nodes.contains_key(sym));
        let orphan_embeddings = before_emb - self.embeddings.len();

        // (3b) orphan contribution maps: symbol no longer a live node (wicked-estate#152).
        // Belt-and-braces, uncounted — mirrors SqliteStore::compact.
        self.node_files.retain(|sym, _| nodes.contains_key(sym));

        // (4) orphan content: git_sha not referenced by file_git_shas AND not referenced by
        //     any edge_history row.
        let live_shas: HashSet<&str> = self.file_git_shas.values().map(|s| s.as_str()).collect();
        let history_shas: HashSet<&str> = self
            .edge_history
            .iter()
            .map(|h| h.git_sha.as_str())
            .collect();
        let before_content = self.content.len();
        self.content.retain(|sha, _| {
            live_shas.contains(sha.as_str()) || history_shas.contains(sha.as_str())
        });
        let orphan_content = before_content - self.content.len();

        // (5) edge_history retention: keep newest 20 per file; delete older.
        // edge_history_files[i] is the file that was archived for edge_history[i].
        // Group by file using the parallel files vector (HistoricalEdge has no file field).
        debug_assert_eq!(
            self.edge_history.len(),
            self.edge_history_files.len(),
            "edge_history and edge_history_files must stay in sync"
        );
        let mut file_to_seqs: HashMap<&str, Vec<u64>> = HashMap::new();
        for (h, f) in self.edge_history.iter().zip(self.edge_history_files.iter()) {
            file_to_seqs
                .entry(f.as_str())
                .or_default()
                .push(h.archived_seq);
        }
        let mut keep_seqs: HashSet<u64> = HashSet::new();
        for seqs in file_to_seqs.values_mut() {
            seqs.sort_unstable_by(|a, b| b.cmp(a)); // descending
            for &seq in seqs.iter().take(20) {
                keep_seqs.insert(seq);
            }
        }
        let before_hist = self.edge_history.len();
        // Retain both vecs in sync by using index-based filtering.
        let mut new_history: Vec<HistoricalEdge> = Vec::with_capacity(self.edge_history.len());
        let mut new_files: Vec<String> = Vec::with_capacity(self.edge_history_files.len());
        for (h, f) in self
            .edge_history
            .drain(..)
            .zip(self.edge_history_files.drain(..))
        {
            if keep_seqs.contains(&h.archived_seq) {
                new_history.push(h);
                new_files.push(f);
            }
        }
        self.edge_history = new_history;
        self.edge_history_files = new_files;
        let history_rows_pruned = before_hist - self.edge_history.len();

        Ok(crate::sqlite::CompactStats {
            dangling_edges,
            stale_cache_rows,
            orphan_embeddings,
            orphan_content,
            history_rows_pruned,
        })
    }

    /// Find the `k` nearest symbols to `query` by cosine similarity (brute-force).
    ///
    /// Returns `(SymbolId, cosine_similarity)` pairs sorted descending (highest similarity
    /// first).  Ties broken by `SymbolId` lexicographic order for deterministic output.
    pub fn nearest(&self, query: &[f32], k: usize) -> Result<Vec<(SymbolId, f32)>> {
        if query.is_empty() || k == 0 {
            return Ok(vec![]);
        }
        let q_norm = mem_l2_norm(query);
        if q_norm == 0.0 {
            return Ok(vec![]);
        }
        let dim = query.len();
        let mut scored: Vec<(SymbolId, f32)> = self
            .embeddings
            .iter()
            .filter(|(_, v)| v.len() == dim)
            .map(|(id, v)| {
                let sim = mem_cosine_similarity(query, v, q_norm);
                (id.clone(), sim)
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.0.cmp(&b.0.0))
        });
        scored.truncate(k);
        Ok(scored)
    }

    /// Return every stored `(symbol, embedding)` pair. Order is unspecified.
    ///
    /// Unlike [`nearest`](Self::nearest) (a top-k point query), this hands back the full vector
    /// set so analyses that operate over *all* embeddings — semantic clustering — can run without
    /// issuing N queries. O(n·d) clone.
    pub fn all_embeddings(&self) -> Result<Vec<(SymbolId, Vec<f32>)>> {
        Ok(self
            .embeddings
            .iter()
            .map(|(id, v)| (id.clone(), v.clone()))
            .collect())
    }
}

/// The file an edge was asserted in (its location's file), or `""` for a location-less edge.
fn edge_file(e: &Edge) -> &str {
    e.location.as_ref().map_or("", |l| l.file.as_str())
}

/// The PREFERRED contribution among a symbol's per-file records (M4 / Option A —
/// wicked-estate#152): definition contributions (`!is_declaration()`) beat declarations; ties
/// break on the lexicographically smallest file. Mirrors the SQLite
/// `ORDER BY is_def DESC, file ASC LIMIT 1` exactly — `false < true`, so a definition's
/// `(is_declaration, file)` key sorts first.
fn preferred_contribution(contribs: &BTreeMap<String, Node>) -> Option<&Node> {
    contribs
        .iter()
        .min_by_key(|(file, n)| (n.is_declaration(), file.as_str()))
        .map(|(_, n)| n)
}

/// TS-S2A support-plane helpers (contract: `wicked_estate_core::support`).
impl MemStore {
    fn set_public_edge(&mut self, key: &EdgeKey, edge: Option<Edge>) {
        let at = self.edges.iter().position(|e| &e.dedup_key() == key);
        match (at, edge) {
            (Some(i), Some(e)) => self.edges[i] = e,
            (Some(i), None) => {
                self.edges.remove(i);
            }
            (None, Some(e)) => self.edges.push(e),
            (None, None) => {}
        }
    }

    /// Recompute `key`'s public edge from its base contribution and every owner's facts. With no
    /// support left, the base contribution becomes the plain public edge again.
    fn reproject(&mut self, key: &EdgeKey) {
        let facts: Vec<Edge> = self
            .supports
            .get(key)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        if facts.is_empty() {
            self.supports.remove(key);
            let base = self.edge_base.remove(key);
            self.set_public_edge(key, base);
            return;
        }
        let refs: Vec<&Edge> = facts.iter().collect();
        let projected = project_edge(self.edge_base.get(key), &refs);
        self.set_public_edge(key, projected);
    }

    /// The location that decides which FILE owns a public edge for `remove_file`, history and
    /// the shared-Import keep. A plain edge: its own. A supported edge: its base contribution's,
    /// or none — support is producer-owned, so a fact's site must not make `remove_file` of that
    /// site delete the row, nor count as a surviving importer (which would pin an Import node to a
    /// file nothing will ever remove again). Mirrors SqliteStore's `edges.file` for projections.
    fn owning_location<'a>(&'a self, e: &'a Edge) -> Option<&'a wicked_estate_core::Location> {
        if self.supports.is_empty() {
            return e.location.as_ref();
        }
        let key = e.dedup_key();
        if self.supports.contains_key(&key) {
            self.edge_base.get(&key).and_then(|b| b.location.as_ref())
        } else {
            e.location.as_ref()
        }
    }

    /// Re-project the supported keys an edge-deleting step removed or whose base contribution it
    /// retired. Support is producer-owned, so every removed supported edge comes back.
    fn reproject_all(&mut self, keys: BTreeSet<EdgeKey>) {
        for key in keys {
            self.reproject(&key);
        }
    }
}

impl GraphWrite for MemStore {
    fn begin_batch(&mut self) -> Result<()> {
        self.in_batch = true;
        Ok(())
    }

    fn commit_batch(&mut self) -> Result<()> {
        self.in_batch = false;
        Ok(())
    }

    fn upsert_nodes(&mut self, nodes: &[Node]) -> Result<()> {
        let nodes =
            &*wicked_estate_core::redact::scrub_all(nodes, wicked_estate_core::redact::scrub_node);
        for n in nodes {
            // Epoch bump (M8/DoD-XA4), mirroring the SQLite shared seam: bump iff this symbol HAD a
            // node before (`had_node`) but has none now (reuse-after-delete). A first-ever node — or
            // one for a symbol that until now existed only as an edge endpoint / unresolved-ref — is
            // not in `had_node`, so it stays at epoch 0. The check runs BEFORE the insert.
            if self.had_node.contains(&n.symbol) && !self.nodes.contains_key(&n.symbol) {
                *self.epoch.entry(n.symbol.clone()).or_insert(0) += 1;
            }
            self.had_node.insert(n.symbol.clone());
            // Multi-file contributions (M4 / Option A — wicked-estate#152): record the write as
            // THIS file's contribution, then derive the live node from the PREFERRED contribution
            // (definition-first, deterministic file tiebreak) — never last-write-wins. A
            // single-contribution symbol (the common case) projects the record just written.
            let contribs = self.node_files.entry(n.symbol.clone()).or_default();
            contribs.insert(n.location.file.clone(), n.clone());
            let primary = preferred_contribution(contribs)
                .cloned()
                .unwrap_or_else(|| n.clone());
            self.nodes.insert(n.symbol.clone(), primary);
        }
        Ok(())
    }

    fn upsert_edges(&mut self, edges: &[Edge]) -> Result<()> {
        let edges =
            &*wicked_estate_core::redact::scrub_all(edges, wicked_estate_core::redact::scrub_edge);
        for e in edges {
            let key = e.dedup_key();
            // #543: a second asserting file records both contributions (the current base
            // contribution's and this one); a key already recorded records this file's latest.
            // The base contribution is the kept-aside one for a supported key (TS-S2A), else the
            // public row.
            let file = edge_file(e);
            if !file.is_empty() {
                let base = if self.supports.contains_key(&key) {
                    self.edge_base.get(&key)
                } else {
                    self.edges.iter().find(|x| x.dedup_key() == key)
                };
                let owner = base.map_or("", edge_file);
                if self.edge_files.contains_key(&key) || (!owner.is_empty() && owner != file) {
                    let owned = base.filter(|_| !owner.is_empty()).cloned();
                    let contribs = self.edge_files.entry(key.clone()).or_default();
                    if let Some(b) = owned {
                        contribs.entry(edge_file(&b).to_string()).or_insert(b);
                    }
                    contribs.insert(file.to_string(), e.clone());
                }
            }
            // A supported key (TS-S2A): the base rule applies to the kept-aside base contribution,
            // and the public edge is re-projected — a base write never erases support.
            if self.supports.contains_key(&key) {
                let wins = self
                    .edge_base
                    .get(&key)
                    .is_none_or(|existing| base_upsert_wins(existing, e));
                if wins {
                    self.edge_base.insert(key.clone(), e.clone());
                    self.reproject(&key);
                }
                continue;
            }
            match self.edges.iter_mut().find(|x| x.dedup_key() == key) {
                Some(existing) => {
                    // On a collision the higher-confidence edge wins (W3.4 max-confidence merge)
                    // — UNLESS the incoming edge carries more evidence. evidence_count is a
                    // monotonic audit counter, so growth is strictly newer information (a
                    // contradicted link arrives with lower confidence + higher evidence and must
                    // land). Matches SqliteStore/PostgresStore.
                    if e.confidence.get() >= existing.confidence.get()
                        || e.evidence_count > existing.evidence_count
                    {
                        *existing = e.clone();
                    }
                }
                None => self.edges.push(e.clone()),
            }
        }
        Ok(())
    }

    fn upsert_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> Result<()> {
        self.unresolved
            .extend_from_slice(&wicked_estate_core::redact::scrub_all(
                refs,
                wicked_estate_core::redact::scrub_ref,
            ));
        Ok(())
    }

    fn remove_file(&mut self, file: &str) -> Result<()> {
        // Step 1: read current git_sha for this file (the version being superseded).
        let current_git_sha = self.file_git_shas.get(file).cloned().unwrap_or_default();

        // Step 1a: multi-file contribution retirement + survivor re-home (M4 / Option A —
        // wicked-estate#152, mirroring SqliteStore). Delete this file's CONTRIBUTION from every
        // symbol it contributed to; a node currently homed here that still has contributions from
        // other files is re-homed WHOLESALE to the preferred survivor (definition-first,
        // lexicographic file tiebreak) instead of being deleted. This runs BEFORE `file_symbols`
        // is computed, so the archive filter, edge retain, and node retain below all see kept
        // nodes at their new home — their out-of-file edges, embeddings, and the node itself
        // survive. A symbol whose contribution here was not the primary needs no re-home (the
        // derived-primary invariant: `nodes` already equals a surviving preferred contribution).
        {
            let mut rehomes: Vec<(SymbolId, Node)> = Vec::new();
            self.node_files.retain(|sym, contribs| {
                if contribs.remove(file).is_some() {
                    if let Some(primary) = preferred_contribution(contribs) {
                        rehomes.push((sym.clone(), primary.clone()));
                    }
                }
                !contribs.is_empty()
            });
            for (sym, primary) in rehomes {
                if self
                    .nodes
                    .get(&sym)
                    .is_some_and(|n| n.location.file == file)
                {
                    self.nodes.insert(sym, primary);
                }
            }
        }

        // Step 2: collect the set of symbols defined in this file BEFORE we remove nodes.
        // We need it for archival (edges whose source is in this file) and for Step 3.
        // Contribution-kept nodes were already re-homed above, so they are not in this set.
        let file_symbols: HashSet<SymbolId> = self
            .nodes
            .values()
            .filter(|n| n.location.file == file)
            .map(|n| n.symbol.clone())
            .collect();

        // Step 3: if history enabled, archive edges that belong to this file.
        // An edge "belongs to" this file when its location.file matches OR its source symbol
        // is defined in this file — covering edges created without an explicit location.
        if self.history_enabled {
            let edges_to_archive: Vec<Edge> = self
                .edges
                .iter()
                .filter(|e| {
                    let loc_file = self
                        .owning_location(e)
                        .map(|l| l.file.as_str())
                        .unwrap_or("");
                    loc_file == file || file_symbols.contains(&e.source)
                })
                .cloned()
                .collect();
            for edge in edges_to_archive {
                self.history_archive_seq += 1;
                self.edge_history.push(HistoricalEdge {
                    git_sha: current_git_sha.clone(),
                    archived_seq: self.history_archive_seq,
                    edge,
                });
                self.edge_history_files.push(file.to_string());
            }
        }

        // Step 3b: shared-Import keep + re-home (incr-integrity lane, D1/D2/D4 — mirrors
        // SqliteStore). An Import node located in this file is KEPT when at least one SURVIVOR
        // edge still targets it: an edge whose location file is neither '' nor this file and
        // whose source does not live in this file (both exclusions are exactly what the Step-4
        // retain below deletes, so pre-delete evaluation equals post-delete state). The kept
        // node is re-homed to the survivor edge with the deterministic MIN location file, so the
        // keep self-terminates when the last importer is removed.
        let live_keys: HashSet<EdgeKey> = self.edges.iter().map(Edge::dedup_key).collect();
        let mut kept_syms: HashSet<SymbolId> = HashSet::new();
        {
            let mut rehomes: Vec<(SymbolId, wicked_estate_core::Location)> = Vec::new();
            for n in self.nodes.values() {
                if n.location.file != file || n.kind != NodeKind::Import {
                    continue;
                }
                // #543: a live key's contribution from another file (re-asserted below) is a
                // survivor too.
                let contributed = self
                    .edge_files
                    .iter()
                    .filter(|(key, _)| key.1 == n.symbol.0 && live_keys.contains(*key))
                    .flat_map(|(_, contribs)| contribs.values())
                    .filter(|e| !file_symbols.contains(&e.source))
                    .filter_map(|e| e.location.as_ref());
                let survivor_loc = self
                    .edges
                    .iter()
                    .filter(|e| e.target == n.symbol && !file_symbols.contains(&e.source))
                    .filter_map(|e| self.owning_location(e))
                    .chain(contributed)
                    .filter(|l| !l.file.is_empty() && l.file != file)
                    .min_by(|a, b| a.file.cmp(&b.file));
                if let Some(loc) = survivor_loc {
                    rehomes.push((n.symbol.clone(), loc.clone()));
                }
            }
            for (sym, loc) in rehomes {
                if let Some(n) = self.nodes.get_mut(&sym) {
                    n.location = loc;
                }
                kept_syms.insert(sym);
            }
        }

        // #543: the contributions of every key this file asserted together with another file. The
        // key's group is dropped (re-upserting the survivors below records them again when two or
        // more remain); a key whose source lives in this file goes with its source. Only a key
        // that still has an edge row is re-asserted, so a pruned or erased edge never returns.
        let mut survivors: Vec<Edge> = Vec::new();
        self.edge_files.retain(|key, contribs| {
            if file_symbols.contains(&SymbolId(key.0.clone())) {
                return false;
            }
            if contribs.remove(file).is_none() {
                return true;
            }
            if live_keys.contains(key) {
                survivors.extend(contribs.values().cloned());
            }
            false
        });

        // Step 4: remove nodes, edges, unresolved refs, digest, git_sha pointer.
        // file_symbols was already computed in Step 2 above (it still CONTAINS kept symbols, so
        // a kept node's own outgoing edges die below — SqliteStore parity); kept nodes no longer
        // match the by-file retain because they were re-homed above.
        self.nodes.retain(|_, n| n.location.file != file);
        let doomed: Vec<bool> = self
            .edges
            .iter()
            .map(|e| {
                let loc_file = self
                    .owning_location(e)
                    .map(|l| l.file.as_str())
                    .unwrap_or("");
                loc_file == file || file_symbols.contains(&e.source)
            })
            .collect();
        // TS-S2A: capture the supported edges this step removes, and retire supported keys' base
        // contributions by exactly the edge predicate.
        let mut heal: BTreeSet<EdgeKey> = BTreeSet::new();
        if !self.supports.is_empty() {
            for (e, _) in self.edges.iter().zip(&doomed).filter(|(_, d)| **d) {
                let key = e.dedup_key();
                if self.supports.contains_key(&key) {
                    heal.insert(key);
                }
            }
            let retired: Vec<EdgeKey> = self
                .edge_base
                .iter()
                .filter(|(_, e)| {
                    let loc_file = e.location.as_ref().map(|l| l.file.as_str()).unwrap_or("");
                    loc_file == file || file_symbols.contains(&e.source)
                })
                .map(|(k, _)| k.clone())
                .collect();
            for key in retired {
                self.edge_base.remove(&key);
                heal.insert(key);
            }
        }
        let mut doomed = doomed.into_iter();
        self.edges.retain(|_| !doomed.next().unwrap_or(false));
        // Support is producer-owned: re-project every supported edge the retain removed.
        self.reproject_all(heal);
        // #543: the other asserting files still assert their edges.
        self.upsert_edges(&survivors)?;
        self.unresolved.retain(|r| r.location.file != file);
        self.file_digests.remove(file);
        self.file_git_shas.remove(file);
        self.file_call_refs.remove(file);
        // NOTE: do NOT remove from self.content — content is content-addressed and may be
        // retained for history; orphans are pruned in compact().
        // Remove embeddings for all removed symbols (kept Import nodes keep theirs — D5), and the
        // semantics of every symbol left with no node, so a re-added id starts clean (#461).
        for sym in &file_symbols {
            if !kept_syms.contains(sym) {
                self.embeddings.remove(sym);
            }
            if !self.nodes.contains_key(sym) {
                self.semantics.remove(sym);
            }
        }
        Ok(())
    }

    fn set_file_digest(&mut self, file: &str, digest: &str) -> Result<()> {
        self.file_digests
            .insert(file.to_string(), digest.to_string());
        Ok(())
    }

    fn set_file_call_refs(&mut self, file: &str, refs_json: &str) -> Result<()> {
        self.file_call_refs.insert(
            file.to_string(),
            wicked_estate_core::redact::scrub(refs_json).into_owned(),
        );
        Ok(())
    }

    fn set_file_content(&mut self, file: &str, text: &str) -> Result<()> {
        let text = &*wicked_estate_core::redact::scrub(text);
        let sha = crate::sqlite::git_blob_sha(text);
        // Dedup: INSERT OR IGNORE semantics — only store if sha not already present.
        self.content
            .entry(sha.clone())
            .or_insert_with(|| text.to_string());
        // Update the file → sha pointer.
        self.file_git_shas.insert(file.to_string(), sha);
        Ok(())
    }

    fn prune_dangling_edges(&mut self) -> Result<usize> {
        let before = self.edges.len();
        let live =
            |e: &Edge| self.nodes.contains_key(&e.source) && self.nodes.contains_key(&e.target);
        // TS-S2A: a dangling supported key loses its base contribution (same predicate) but not
        // its support; it is re-projected below and not counted as pruned.
        let (deleted, retired): (BTreeSet<EdgeKey>, Vec<EdgeKey>) = if self.supports.is_empty() {
            (BTreeSet::new(), Vec::new())
        } else {
            (
                self.edges
                    .iter()
                    .filter(|e| !live(e))
                    .map(Edge::dedup_key)
                    .filter(|k| self.supports.contains_key(k))
                    .collect(),
                self.edge_base
                    .iter()
                    .filter(|(_, e)| !live(e))
                    .map(|(k, _)| k.clone())
                    .collect(),
            )
        };
        self.edges.retain(|e| live(e));
        // #543: a pruned edge's contributions go with it.
        let kept: HashSet<EdgeKey> = self.edges.iter().map(Edge::dedup_key).collect();
        self.edge_files.retain(|key, _| kept.contains(key));
        let pruned = before - self.edges.len();
        let restored = deleted.len();
        let mut heal = deleted;
        for key in retired {
            self.edge_base.remove(&key);
            heal.insert(key);
        }
        self.reproject_all(heal);
        Ok(pruned.saturating_sub(restored))
    }

    fn set_repo_info(&mut self, info: &RepoInfo) -> Result<()> {
        self.repo_info = Some(info.clone());
        Ok(())
    }

    fn log_change(&mut self, op: ChangeOp, target: &str) -> Result<()> {
        self.change_seq += 1;
        self.changes.push(Change {
            seq: self.change_seq,
            op,
            target: target.to_string(),
        });
        Ok(())
    }

    fn set_node_semantics(
        &mut self,
        symbol: &SymbolId,
        description: Option<&str>,
        requirement: Option<&str>,
        validation: Option<&wicked_estate_core::ValidationClaim>,
    ) -> Result<()> {
        let description = wicked_estate_core::redact::scrub_opt(description);
        let requirement = wicked_estate_core::redact::scrub_opt(requirement);
        let (description, requirement) = (description.as_deref(), requirement.as_deref());
        // No-op if the symbol is not a node.
        if !self.nodes.contains_key(symbol) {
            return Ok(());
        }
        // No-op if nothing is being changed.
        if description.is_none() && requirement.is_none() && validation.is_none() {
            return Ok(());
        }
        let entry = self.semantics.entry(symbol.clone()).or_default();
        if let Some(d) = description {
            entry.description = Some(d.to_string());
        }
        if let Some(r) = requirement {
            entry.requirement = Some(r.to_string());
        }
        if let Some(claim) = validation {
            // Flag and author set together — the reference impl must model the same invariant the
            // SQLite store does, or conformance proves nothing about it.
            entry.requirement_validated = claim.validated;
            entry.requirement_validated_by = Some(claim.by.clone());
            entry.requirement_validated_at = Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
            );
        }
        Ok(())
    }

    fn can_restore_node_semantics(&self) -> bool {
        true
    }

    fn restore_node_semantics(
        &mut self,
        symbol: &SymbolId,
        semantics: &NodeSemantics,
    ) -> Result<()> {
        // The claim is kept as it was; description/requirement pass through the same redaction
        // backstop `set_node_semantics` uses (#438).
        if self.nodes.contains_key(symbol) {
            let mut sem = semantics.clone();
            sem.description = wicked_estate_core::redact::scrub_opt(sem.description.as_deref())
                .map(|c| c.into_owned());
            sem.requirement = wicked_estate_core::redact::scrub_opt(sem.requirement.as_deref())
                .map(|c| c.into_owned());
            if sem == NodeSemantics::default() {
                self.semantics.remove(symbol);
            } else {
                self.semantics.insert(symbol.clone(), sem);
            }
        }
        Ok(())
    }

    fn annotate(&mut self, symbol: &SymbolId, mut annotation: Annotation) -> Result<()> {
        wicked_estate_core::redact::scrub_annotation(&mut annotation);
        // No-op if the symbol is not a node (mirrors the SQLite sid-lookup no-op).
        if !self.nodes.contains_key(symbol) {
            return Ok(());
        }
        // Stamp ts from a monotonic counter when unset, so ordering by ts is deterministic
        // in-memory (the SQLite store relies on the strftime column default for this).
        if annotation.ts == 0 {
            self.annotation_seq += 1;
            annotation.ts = self.annotation_seq;
        }
        // Bare push (NOT upsert): many annotations per symbol, including duplicate (type, key).
        self.annotations.push((symbol.clone(), annotation));
        Ok(())
    }

    fn delete_annotations(
        &mut self,
        symbol: &SymbolId,
        ty: Option<&str>,
        key: &str,
    ) -> Result<usize> {
        let before = self.annotations.len();
        // Remove rows for this symbol matching `key`, scoped to `ty` when Some.
        // `type` is matched as an opaque string — no per-type branching (rules-as-DATA).
        self.annotations.retain(|(s, a)| {
            let matches = s == symbol && a.key == key && ty.is_none_or(|t| a.r#type == t);
            !matches
        });
        Ok(before - self.annotations.len())
    }

    fn replace_edge_supports(
        &mut self,
        owner: &SupportOwner,
        generation: u64,
        facts: &[SupportFact],
    ) -> Result<SupportReplacement> {
        // Validate and decide before touching anything: every error leaves the store as it was.
        let facts = wicked_estate_core::support::scrub_facts(facts)?;
        let incoming = normalize_facts(&facts)?;
        let stored: StoredFacts = self
            .owner_facts
            .get(owner)
            .into_iter()
            .flatten()
            .filter_map(|(key, id)| {
                let fact = self.supports.get(key)?.get(&(owner.clone(), id.clone()))?;
                Some(((key.clone(), id.clone()), fact_key(fact)))
            })
            .collect();
        let plan = plan_replacement(
            owner,
            generation,
            self.support_generations.get(owner).copied(),
            &stored,
            incoming,
        )?;
        if plan.report.replayed {
            return Ok(plan.report);
        }
        // Nothing below can fail, so the replacement is all-or-nothing.
        for key in &plan.touched {
            // First support on this key: the base plane's edge becomes its base contribution.
            if !self.supports.contains_key(key) {
                match self.edges.iter().find(|e| &e.dedup_key() == key) {
                    Some(base) => self.edge_base.insert(key.clone(), base.clone()),
                    None => self.edge_base.remove(key),
                };
            }
        }
        let owned = self.owner_facts.entry(owner.clone()).or_default();
        for (key, fact_id) in &plan.delete {
            owned.remove(&(key.clone(), fact_id.clone()));
            if let Some(m) = self.supports.get_mut(key) {
                m.remove(&(owner.clone(), fact_id.clone()));
            }
        }
        for fact in &plan.insert {
            owned.insert(fact.id());
            self.supports
                .entry(fact.key.clone())
                .or_default()
                .insert((owner.clone(), fact.fact_id.clone()), fact.edge.clone());
        }
        self.support_generations.insert(owner.clone(), generation);
        for key in &plan.touched {
            self.reproject(key);
        }
        Ok(plan.report)
    }
}

impl GraphRead for MemStore {
    fn capabilities(&self) -> StoreCapabilities {
        StoreCapabilities {
            full_text_search: false,
            vector_search: true, // W5.2: brute-force cosine via embeddings HashMap
            server_side_traversal: true, // in-process, no round-trips
            transactional_batch: false, // begin/commit are no-ops
            shared_writers: false,
        }
    }

    fn get_node(&self, id: &SymbolId) -> Result<Option<Node>> {
        Ok(self.nodes.get(id).cloned())
    }

    fn find_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>> {
        let mut out: Vec<Node> = self
            .nodes
            .values()
            .filter(|n| {
                if let Some(prefix) = &query.scope_prefix {
                    if !n.scope.path_in_prefix(prefix) {
                        return false;
                    }
                }
                if let Some(name) = &query.exact_name {
                    if &n.name != name {
                        return false;
                    }
                }
                if let Some(text) = &query.text {
                    let hay = format!("{} {}", n.name, n.signature.clone().unwrap_or_default())
                        .to_lowercase();
                    if !hay.contains(&text.to_lowercase()) {
                        return false;
                    }
                }
                if !query.kinds.is_empty() && !query.kinds.contains(&n.kind) {
                    return false;
                }
                if let Some(lang) = &query.language {
                    if &n.language != lang {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.symbol.0.cmp(&b.symbol.0)); // deterministic
        if let Some(limit) = query.limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    fn neighbors(&self, id: &SymbolId, dir: Direction) -> Result<Vec<Edge>> {
        Ok(self
            .edges
            .iter()
            .filter(|e| match dir {
                Direction::Dependents => &e.target == id,
                Direction::Dependencies => &e.source == id,
                Direction::Both => &e.source == id || &e.target == id,
            })
            .cloned()
            .collect())
    }

    fn traverse(&self, start: &SymbolId, spec: &TraversalSpec) -> Result<Subgraph> {
        let mut depths: BTreeMap<String, u32> = BTreeMap::new();
        let mut sub_nodes: Vec<Node> = Vec::new();
        let mut sub_edges: Vec<Edge> = Vec::new();
        let mut seen: HashSet<SymbolId> = HashSet::new();
        let mut queue: VecDeque<(SymbolId, u32)> = VecDeque::new();
        let mut node_cap_reached = false;
        let mut depth_horizon_reached = false;
        // Nodes the node cap declined. They were REACHED within the horizon, just not admitted,
        // so the horizon probe must count them as seen — else a cap cut reads as a depth cut.
        let mut capped: HashSet<SymbolId> = HashSet::new();

        seen.insert(start.clone());
        queue.push_back((start.clone(), 0));
        if let Some(n) = self.nodes.get(start) {
            sub_nodes.push(n.clone());
        }

        while let Some((cur, depth)) = queue.pop_front() {
            if depth >= spec.max_depth {
                // DEPTH HORIZON (wicked-estate#190): `cur` is not expanded. If it has even one
                // qualifying neighbour we never reached, the horizon hid real results and the
                // subgraph must say so. BFS is level-ordered, so by the time the first
                // depth==max_depth node pops, `seen` ∪ `capped` already holds every node at
                // depth <= max_depth — the check is exact, not a heuristic. Short-circuited on the flag
                // so the probe costs at most one extra neighbour sweep per horizon node and
                // nothing at all once the answer is known. The traversal is NOT widened: no edge
                // or node from beyond the horizon enters the result (bounded-traversal invariant).
                if !depth_horizon_reached {
                    for e in self.neighbors(&cur, spec.direction)? {
                        if e.confidence.get() < spec.min_confidence {
                            continue;
                        }
                        if !Self::kind_allowed(&spec.edge_kinds, &e.kind) {
                            continue;
                        }
                        let next = Self::advance_to(spec.direction, &e, &cur);
                        if !seen.contains(&next) && !capped.contains(&next) {
                            depth_horizon_reached = true;
                            break;
                        }
                    }
                }
                continue;
            }
            for e in self.neighbors(&cur, spec.direction)? {
                if e.confidence.get() < spec.min_confidence {
                    continue;
                }
                if !Self::kind_allowed(&spec.edge_kinds, &e.kind) {
                    continue;
                }
                // The endpoint we advance to, relative to the traversal direction.
                let next = Self::advance_to(spec.direction, &e, &cur);
                sub_edges.push(e.clone());
                if seen.contains(&next) {
                    continue;
                }
                if sub_nodes.len() >= spec.max_nodes {
                    node_cap_reached = true;
                    capped.insert(next);
                    continue;
                }
                seen.insert(next.clone());
                depths.insert(next.0.clone(), depth + 1);
                if let Some(n) = self.nodes.get(&next) {
                    sub_nodes.push(n.clone());
                }
                queue.push_back((next, depth + 1));
            }
        }

        Ok(Subgraph {
            nodes: sub_nodes,
            edges: sub_edges,
            depths,
            ..Default::default()
        }
        .with_caps(node_cap_reached, depth_horizon_reached))
    }

    fn all_nodes(&self) -> Result<Vec<Node>> {
        Ok(self.nodes.values().cloned().collect())
    }

    fn all_edges(&self) -> Result<Vec<Edge>> {
        Ok(self.edges.clone())
    }

    fn unresolved_refs_for_name(&self, name: &str) -> Result<Vec<UnresolvedRef>> {
        Ok(self
            .unresolved
            .iter()
            .filter(|r| r.raw_name == name)
            .cloned()
            .collect())
    }

    fn count_unresolved_refs_from(&self, from: &[SymbolId]) -> Result<Option<u64>> {
        let from: HashSet<&SymbolId> = from.iter().collect();
        let count = self
            .unresolved
            .iter()
            .filter(|r| from.contains(&r.from))
            .count() as u64;
        Ok(Some(count))
    }

    fn indexed_files(&self) -> Result<Vec<String>> {
        // Both file-writing calls, not just `set_file_digest`. `set_file_content` records a path in
        // `file_git_shas` and never touches `file_digests`, so a digest-only answer would hide
        // content-recorded paths from the delete-sweep — the mirror image of `SqliteStore`, whose
        // single `files` table is written by both calls. Union keeps the backends interchangeable.
        let mut out: HashSet<String> = self.file_digests.keys().cloned().collect();
        out.extend(self.file_git_shas.keys().cloned());
        Ok(out.into_iter().collect())
    }

    fn file_digest(&self, file: &str) -> Result<Option<String>> {
        Ok(self.file_digests.get(file).cloned())
    }

    fn file_git_sha(&self, file: &str) -> Result<Option<String>> {
        Ok(self.file_git_shas.get(file).cloned())
    }

    fn repo_info(&self) -> Result<Option<RepoInfo>> {
        Ok(self.repo_info.clone())
    }

    fn changes_since(&self, cursor: u64) -> Result<Vec<Change>> {
        let out: Vec<Change> = self
            .changes
            .iter()
            .filter(|c| c.seq > cursor)
            .take(10_000)
            .cloned()
            .collect();
        Ok(out)
    }

    fn edge_history(&self, file: &str) -> Result<Vec<HistoricalEdge>> {
        // edge_history_files[i] is the file that was removed when edge_history[i] was archived.
        // Return entries for this file, newest first.
        let mut out: Vec<HistoricalEdge> = self
            .edge_history
            .iter()
            .zip(self.edge_history_files.iter())
            .filter(|(_, f)| f.as_str() == file)
            .map(|(h, _)| h.clone())
            .collect();
        out.sort_by_key(|h| std::cmp::Reverse(h.archived_seq));
        Ok(out)
    }

    fn file_call_refs(&self, file: &str) -> Result<Option<String>> {
        Ok(self.file_call_refs.get(file).cloned())
    }

    fn file_content(&self, file: &str) -> Result<Option<String>> {
        // Resolve via content-addressed join: file_git_shas[file] → content[sha].
        let text = self
            .file_git_shas
            .get(file)
            .and_then(|sha| self.content.get(sha))
            .cloned();
        Ok(text)
    }

    fn symbol_source(&self, node: &Node) -> Result<Option<String>> {
        let span = node.location.span;
        if span.start_byte == 0 && span.end_byte == 0 {
            return Ok(None);
        }
        let text = match self.file_content(&node.location.file)? {
            Some(t) => t,
            None => return Ok(None),
        };
        let start = span.start_byte as usize;
        let end = span.end_byte as usize;
        if start > end || end > text.len() {
            return Ok(None);
        }
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return Ok(None);
        }
        Ok(Some(text[start..end].to_string()))
    }

    fn node_semantics(&self, symbol: &SymbolId) -> Result<Option<NodeSemantics>> {
        // Entries are removed with their nodes.
        Ok(self.semantics.get(symbol).cloned())
    }

    fn semantics_in_files(&self, files: &[&str]) -> Result<Vec<(String, SymbolId, NodeSemantics)>> {
        // Walk the semantics map, not every node (#462): only annotated symbols are visited.
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: std::collections::HashSet<&str> = files.iter().copied().collect();
        let mut out: Vec<(String, SymbolId, NodeSemantics)> = self
            .semantics
            .iter()
            .filter_map(|(sym, sem)| {
                let file = &self.nodes.get(sym)?.location.file;
                wanted
                    .contains(file.as_str())
                    .then(|| (file.clone(), sym.clone(), sem.clone()))
            })
            .collect();
        out.sort_by(|a, b| (&a.0, &a.1.0).cmp(&(&b.0, &b.1.0))); // deterministic
        Ok(out)
    }

    fn find_by_requirement(&self, requirement: &str) -> Result<Vec<Node>> {
        let mut out: Vec<Node> = self
            .semantics
            .iter()
            .filter(|(_, s)| s.requirement.as_deref() == Some(requirement))
            .filter_map(|(sym, _)| self.nodes.get(sym).cloned())
            .collect();
        out.sort_by(|a, b| a.symbol.0.cmp(&b.symbol.0)); // deterministic
        Ok(out)
    }

    fn annotations(&self, symbol: &SymbolId) -> Result<Vec<Annotation>> {
        // Insertion order == ts-ascending order (ts is stamped from a monotonic counter).
        Ok(self
            .annotations
            .iter()
            .filter(|(s, _)| s == symbol)
            .map(|(_, a)| a.clone())
            .collect())
    }

    fn annotations_by_type(&self, ty: &str) -> Result<Vec<(SymbolId, Annotation)>> {
        // `type` matched as an opaque string (known convention OR custom — identical treatment).
        let mut out: Vec<(SymbolId, Annotation)> = self
            .annotations
            .iter()
            .filter(|(_, a)| a.r#type == ty)
            .map(|(s, a)| (s.clone(), a.clone()))
            .collect();
        // Deterministic: by symbol, then ts (insertion order within a symbol is already ts order).
        out.sort_by(|(sa, aa), (sb, ab)| sa.0.cmp(&sb.0).then(aa.ts.cmp(&ab.ts)));
        Ok(out)
    }

    fn annotations_stale_since(&self, cutoff: i64) -> Result<Vec<(SymbolId, Annotation)>> {
        // Freshness read: last_verified STRICTLY BEFORE cutoff (never-verified rows have
        // last_verified == 0 → stale for any positive cutoff). Same is_stale_since rule as the
        // struct, same ordering contract as annotations_by_type.
        let mut out: Vec<(SymbolId, Annotation)> = self
            .annotations
            .iter()
            .filter(|(_, a)| a.is_stale_since(cutoff))
            .map(|(s, a)| (s.clone(), a.clone()))
            .collect();
        out.sort_by(|(sa, aa), (sb, ab)| sa.0.cmp(&sb.0).then(aa.ts.cmp(&ab.ts)));
        Ok(out)
    }

    fn symbol_epoch(&self, id: &SymbolId) -> Result<Option<u64>> {
        // Live only: epoch is defined for a symbol that currently has a node. No live node → None,
        // regardless of any retained `gen`/`had_node` history (mirrors SQLite's JOIN-on-nodes read).
        if self.nodes.contains_key(id) {
            Ok(Some(self.epoch.get(id).copied().unwrap_or(0)))
        } else {
            Ok(None)
        }
    }

    fn edge_supports(
        &self,
        source: &SymbolId,
        target: &SymbolId,
        kind: &EdgeKind,
    ) -> Result<Vec<EdgeSupport>> {
        let key: EdgeKey = (
            source.0.clone(),
            target.0.clone(),
            serde_json::to_string(kind)?,
        );
        Ok(self
            .supports
            .get(&key)
            .map(|m| {
                m.iter()
                    .map(|((owner, fact_id), fact)| {
                        EdgeSupport::new(
                            owner.clone(),
                            self.support_generations.get(owner).copied().unwrap_or(0),
                            fact_id.clone(),
                            fact.clone(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    fn support_generation(&self, owner: &SupportOwner) -> Result<Option<u64>> {
        Ok(self.support_generations.get(owner).copied())
    }

    fn support_owners(&self) -> Result<Vec<SupportOwnerState>> {
        Ok(self
            .support_generations
            .iter()
            .map(|(o, g)| SupportOwnerState::new(o.clone(), *g))
            .collect())
    }

    fn stats(&self) -> Result<GraphStats> {
        let mut nodes_by_kind: BTreeMap<String, u64> = BTreeMap::new();
        let mut file_count = 0u64;
        for n in self.nodes.values() {
            *nodes_by_kind
                .entry(serde_json::to_string(&n.kind).unwrap_or_default())
                .or_default() += 1;
            if matches!(n.kind, NodeKind::File) {
                file_count += 1;
            }
        }
        let mut edges_by_kind: BTreeMap<String, u64> = BTreeMap::new();
        for e in &self.edges {
            *edges_by_kind
                .entry(serde_json::to_string(&e.kind).unwrap_or_default())
                .or_default() += 1;
        }
        Ok(GraphStats {
            node_count: self.nodes.len() as u64,
            edge_count: self.edges.len() as u64,
            file_count,
            unresolved_ref_count: self.unresolved.len() as u64,
            nodes_by_kind,
            edges_by_kind,
            db_size_bytes: 0,
        })
    }
}

/// MemStore also serves as a [`SymbolIndex`] for the resolver pass.
impl SymbolIndex for MemStore {
    fn by_name(&self, name: &str) -> Vec<Node> {
        self.nodes
            .values()
            .filter(|n| n.name == name)
            .cloned()
            .collect()
    }
    fn get(&self, id: &SymbolId) -> Option<Node> {
        self.nodes.get(id).cloned()
    }
    fn all_nodes(&self) -> wicked_estate_core::Result<Vec<Node>> {
        GraphRead::all_nodes(self)
    }
}

// ---------------------------------------------------------------------------
// Backend factory — the external-DB seam (docs/adr/ADR-003-storage-backends.md).
// SQLite is the local-first default and is always built. Postgres is BUILT behind
// `--features postgres` (concurrent team writers + server-side WITH RECURSIVE
// traversal); without that feature the arm returns a clear "requires the 'postgres'
// feature" error. SurrealDB is still *designed* (the W1.5 bake-off challenger) and
// returns a "not yet built" error. Adding another external backend is one match arm
// here, with zero changes to any caller (CLI / MCP / bench / indexer).
// ---------------------------------------------------------------------------

/// Where the graph lives, parsed from a connection spec by [`open_store`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreBackend {
    /// `sqlite://<path>`, a bare path, or `:memory:`.
    Sqlite { path: String },
    /// `postgres://…?schema=<name>` — external relational backend, built behind
    /// `--features postgres` (ADR-003). `url` is the whole spec; [`split_pg_spec`] takes the
    /// schema off it at open, and refuses a spec without one.
    Postgres { url: String },
    /// `surrealdb://…` — server graph backend (W1.5 bake-off challenger).
    SurrealDb { url: String },
}

impl StoreBackend {
    pub fn parse(spec: &str) -> StoreBackend {
        if spec == ":memory:" {
            StoreBackend::Sqlite {
                path: ":memory:".into(),
            }
        } else if let Some(rest) = spec.strip_prefix("sqlite://") {
            StoreBackend::Sqlite {
                path: rest.to_string(),
            }
        } else if spec.starts_with("postgres://") || spec.starts_with("postgresql://") {
            StoreBackend::Postgres {
                url: spec.to_string(),
            }
        } else if let Some(rest) = spec.strip_prefix("surrealdb://") {
            StoreBackend::SurrealDb {
                url: rest.to_string(),
            }
        } else {
            StoreBackend::Sqlite {
                path: spec.to_string(),
            } // bare path → sqlite file
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WICKED_RUNTIME profile resolution — the foundation team-profile seam.
//
// The wicked foundation packages (wicked-estate, wicked-vault, wicked-ledger,
// wicked-bus) flip together on one environment switch:
//
//   WICKED_RUNTIME=local   (default) — zero-infra local SQLite
//   WICKED_RUNTIME=team    — self-hosted shared Postgres (decision #3),
//                            named by WICKED_STORE_URL=postgres://…
//
// Resolution priority (narrow-explicit beats broad-profile beats ambient):
//   1. an explicit spec (a CLI `--db` flag) — the operator said exactly where.
//      Honored under any profile; under `team` (or an unrecognized profile) a
//      non-Postgres explicit spec carries a loud warning (wicked-estate#725): the
//      process serves that local store, not a shared one, and must say so
//   2. WICKED_RUNTIME=team → WICKED_STORE_URL (the profile IS the point:
//      one switch retargets the foundation coherently, including over an
//      ambient WICKED_ESTATE_DB from a shell profile)
//   3. WICKED_ESTATE_DB — the ambient local override
//   4. the caller's default spec
//
// Fail-loud rules: `team` without a postgres:// WICKED_STORE_URL is an error,
// and an unrecognized WICKED_RUNTIME value is an error — a typo must never
// silently fall back to a local store in a deployment that believes it is
// shared. See docs/team-runtime.md for the per-package coverage matrix.
// ─────────────────────────────────────────────────────────────────────────────

/// A resolved store spec, plus the warning the caller must print when an explicit spec outranks
/// the runtime profile. The CLI and the MCP both resolve through this one rule (wicked-estate#725).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStore {
    /// The store spec to open.
    pub spec: String,
    /// Set when an explicit spec outranks `WICKED_RUNTIME=team` (or an unrecognized profile):
    /// the process serves that store, not a shared team store. It never contains a URL, so no
    /// credential reaches stderr or an agent.
    pub warning: Option<String>,
}

/// Resolve the effective store spec from an explicit override plus the
/// `WICKED_RUNTIME` profile in the process environment. Thin env wrapper over
/// [`resolve_store_spec_from`] (the unit-tested pure logic).
pub fn resolve_store_spec(explicit: Option<&str>, default_spec: &str) -> Result<ResolvedStore> {
    let runtime = std::env::var("WICKED_RUNTIME").ok();
    let store_url = std::env::var("WICKED_STORE_URL").ok();
    let estate_db = std::env::var("WICKED_ESTATE_DB").ok();
    resolve_store_spec_from(
        explicit,
        runtime.as_deref(),
        store_url.as_deref(),
        estate_db.as_deref(),
        default_spec,
    )
}

fn is_postgres_spec(spec: &str) -> bool {
    matches!(StoreBackend::parse(spec), StoreBackend::Postgres { .. })
}

/// What [`display_spec`] prints for a spec it will not show.
const HIDDEN_SPEC: &str = "<store spec not shown: it may carry credentials>";

/// A URI scheme name (RFC 3986: a letter, then letters, digits, `+`, `-`, `.`), at least two
/// characters so a Windows drive letter (`C:`) is not one.
fn is_scheme_name(s: &str) -> bool {
    s.len() > 1
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Keys whose value is a credential in a libpq `key=value` string or a URI query.
const CREDENTIAL_KEYS: &[&str] = &["password=", "passwd=", "pwd=", "key=", "secret=", "token="];

/// The parts of `spec` that may be a credential: the password of every `user:password@`
/// userinfo in it (after a scheme's `//` or not), and the value of every [`CREDENTIAL_KEYS`] key.
fn credential_parts(spec: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for (at, _) in spec.match_indices('@') {
        let start = spec[..at]
            .rfind(['/', '\\', ' ', ';', ','])
            .map_or(0, |i| i + 1);
        let userinfo = &spec[start..at];
        // `file:u:pw@h` has two colons: keep both readings of where the password starts.
        if let (Some(first), Some(last)) = (userinfo.find(':'), userinfo.rfind(':')) {
            parts.push(&userinfo[first + 1..]);
            parts.push(&userinfo[last + 1..]);
        }
    }
    // ASCII lowercasing keeps byte offsets, so an offset in `lower` is one in `spec`.
    let lower = spec.to_ascii_lowercase();
    for key in CREDENTIAL_KEYS {
        for (at, _) in lower.match_indices(key) {
            let value = &spec[at + key.len()..];
            let end = value
                .find([' ', '&', ';', '\'', '"'])
                .unwrap_or(value.len());
            parts.push(&value[..end]);
        }
    }
    parts.retain(|p| !p.is_empty());
    parts
}

/// How a store spec is shown in any output: stdout, stderr, an error, a bus event or an MCP
/// response (wicked-estate#725). A plain path is shown as it is, `@` or `=` in it included, and so
/// is a `sqlite://<path>` spec (a path in URL dress). Any other `scheme://` URL is shown by its
/// scheme only (`postgres://…`), because a URL can carry a user and password. A `scheme:` URI, or
/// anything carrying a `user:password@` userinfo or a `password=` style key, is not shown at all.
pub fn display_spec(spec: &str) -> String {
    if spec.starts_with("sqlite://") && credential_parts(spec).is_empty() {
        return spec.to_string();
    }
    if let Some((scheme, _)) = spec.split_once("://") {
        return if is_scheme_name(scheme) {
            format!("{scheme}://…")
        } else {
            HIDDEN_SPEC.to_string()
        };
    }
    let scheme_prefixed = spec
        .split_once(':')
        .is_some_and(|(head, _)| is_scheme_name(head));
    if scheme_prefixed || !credential_parts(spec).is_empty() {
        HIDDEN_SPEC.to_string()
    } else {
        spec.to_string()
    }
}

/// What [`scrub_spec`] returns for an error that still repeats part of a hidden spec.
const WITHHELD_DETAIL: &str =
    "<error detail not shown: it repeats part of a store spec that may carry credentials>";

/// `message` safe to print for a spec [`display_spec`] would not show whole: for an error a
/// library built around the spec it was handed. Every exact copy of `spec` is shown as
/// `display_spec` shows it. A library can also print an altered spelling (SQLite drops
/// `sqlite://`, collapses `//`, names a parent directory or a sibling file), so if the message
/// still holds the spec's credential parts, or the text after its scheme, none of it is shown.
pub fn scrub_spec(message: &str, spec: &str) -> String {
    let shown = display_spec(spec);
    if spec.is_empty() || shown == spec {
        return message.to_string();
    }
    let scrubbed = message.replace(spec, &shown);
    let after_scheme = spec
        .split_once("://")
        .or_else(|| spec.split_once(':'))
        .map(|(_, rest)| rest.trim_start_matches('/'));
    let leaks = credential_parts(spec)
        .into_iter()
        .chain(after_scheme.filter(|rest| !rest.is_empty()))
        .any(|part| scrubbed.contains(part));
    if leaks {
        WITHHELD_DETAIL.to_string()
    } else {
        scrubbed
    }
}

/// How an error or warning names a `WICKED_RUNTIME` value: a plain profile-like name is quoted,
/// anything else (a pasted URL, say) is not shown.
fn display_profile(value: &str) -> String {
    let plain = !value.is_empty()
        && value.len() <= 32
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if plain {
        format!("WICKED_RUNTIME='{value}'")
    } else {
        "WICKED_RUNTIME (its value is not shown: it is not a plain profile name)".to_string()
    }
}

/// The warning for an explicit spec under `profile` (trimmed, lowercased), or `None` when the
/// profile asks for nothing the explicit spec contradicts.
fn explicit_spec_warning(
    spec: &str,
    profile: Option<&str>,
    store_url: Option<&str>,
) -> Option<String> {
    let named = format!("the explicit store '{}'", display_spec(spec));
    match profile {
        None | Some("local") => None,
        Some("team") if is_postgres_spec(spec) => None,
        Some("team") => {
            let url_state = match store_url.map(str::trim).filter(|u| !u.is_empty()) {
                None => " (WICKED_STORE_URL is not set, so there is no team store to serve)",
                Some(u) if !is_postgres_spec(u) => {
                    " (WICKED_STORE_URL is not a postgres:// URL, so there is no team store to serve)"
                }
                Some(_) => "",
            };
            Some(format!(
                "WICKED_RUNTIME=team is set, but {named} outranks it: this process serves that \
                 LOCAL store, NOT the shared team store{url_state}. Without the explicit store \
                 (--db), the team profile applies (the MCP server then serves the team code \
                 graph; its memory and knowledge stay local). To keep this store and silence \
                 this warning, set WICKED_RUNTIME=local."
            ))
        }
        Some(other) => Some(format!(
            "{} is not a recognized runtime profile (expected 'local' or 'team'); it is ignored \
             because {named} outranks it. Without an explicit store this is an error.",
            display_profile(other)
        )),
    }
}

/// Pure profile-resolution logic — see the module-section comment above for
/// the priority order and fail-loud rules. `runtime`/`store_url`/`estate_db`
/// mirror `WICKED_RUNTIME`/`WICKED_STORE_URL`/`WICKED_ESTATE_DB`.
pub fn resolve_store_spec_from(
    explicit: Option<&str>,
    runtime: Option<&str>,
    store_url: Option<&str>,
    estate_db: Option<&str>,
    default_spec: &str,
) -> Result<ResolvedStore> {
    let profile = runtime
        .map(|r| r.trim().to_ascii_lowercase())
        .filter(|r| !r.is_empty());
    // 1. Explicit spec: the operator named the exact store — profiles don't override it
    //    (crew-style repo-scoped stores stay repo-scoped under any profile), but a team or
    //    unrecognized profile it contradicts is reported, never silently dropped (#725).
    if let Some(spec) = explicit.filter(|s| !s.is_empty()) {
        return Ok(ResolvedStore {
            spec: spec.to_string(),
            warning: explicit_spec_warning(spec, profile.as_deref(), store_url),
        });
    }
    let spec = match profile.as_deref() {
        // 3./4. Local profile (default): ambient WICKED_ESTATE_DB, else the caller default.
        // A set-but-unused WICKED_STORE_URL is ignored under local (documented). Trimmed:
        // templated shell profiles leak whitespace, which would otherwise become part of
        // the path and fail later with a confusing open error.
        None | Some("local") => Ok(estate_db
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| default_spec.to_string())),
        // 2. Team profile: the shared Postgres, and nothing else — refusing to fall back
        //    keeps "the deployment believes state is shared" and reality in agreement.
        Some("team") => {
            // Trimmed BEFORE the scheme check: a trailing newline in the env var must not
            // turn a valid postgres:// URL into a false "non-postgres" error.
            let url = store_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    Error::Invalid(
                        "WICKED_RUNTIME=team requires WICKED_STORE_URL=postgres://… (the \
                     self-hosted shared Postgres); refusing to silently fall back to a \
                     local store under a team profile"
                            .into(),
                    )
                })?;
            if !(url.starts_with("postgres://") || url.starts_with("postgresql://")) {
                return Err(Error::Invalid(format!(
                    "WICKED_RUNTIME=team requires a postgres:// (or postgresql://) \
                     WICKED_STORE_URL — got '{}'. The team profile is a self-hosted \
                     shared Postgres, not a local file",
                    display_spec(url)
                )));
            }
            Ok(url.to_string())
        }
        Some(other) => Err(Error::Invalid(format!(
            "{} is not a recognized runtime profile (expected 'local' or 'team')",
            display_profile(other)
        ))),
    }?;
    Ok(ResolvedStore {
        spec,
        warning: None,
    })
}

/// Open a graph store from a connection spec. Every entrypoint goes through this one seam, so
/// an external backend drops in here with no caller changes.
pub fn open_store(spec: &str) -> Result<Box<dyn GraphStore>> {
    match StoreBackend::parse(spec) {
        StoreBackend::Sqlite { path } if path == ":memory:" => {
            Ok(Box::new(SqliteStore::in_memory()?))
        }
        StoreBackend::Sqlite { path } => Ok(Box::new(SqliteStore::open(path)?)),
        #[cfg(feature = "postgres")]
        StoreBackend::Postgres { url } => {
            let (url, schema) = split_pg_spec(&url)?;
            Ok(Box::new(PostgresStore::open(&url, &schema)?))
        }
        #[cfg(not(feature = "postgres"))]
        StoreBackend::Postgres { .. } => Err(Error::Invalid(
            "postgres backend requires the 'postgres' feature (ADR-003)".into(),
        )),
        StoreBackend::SurrealDb { .. } => Err(Error::Invalid(
            "surrealdb backend lands in the W1.5 bake-off".into(),
        )),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Extension traits for store operations beyond the frozen wicked-estate-core GraphStore trait.
//
// The `wicked-estate-core` GraphStore trait is object-safe and frozen.  `bump_version`, `cache_put`,
// `cache_get`, `meta_set`, `meta_get` are inherent methods on `SqliteStore` and `MemStore`.
//
// `GraphStoreMutExt` is an **extension supertrait** of `GraphStore` defined here in wicked-estate-store
// (not in wicked-estate-core).  `open_store_ext` returns `Box<dyn GraphStoreMutExt>`.  Callers that
// need versioning/meta/cache use `open_store_ext` instead of `open_store`.  Callers that
// only need topology (MCP reads) continue using `open_store` / `&dyn GraphRead`.
// ─────────────────────────────────────────────────────────────────────────────

/// Extension trait for mutable store operations not on the frozen wicked-estate-core GraphStore trait.
/// Object-safe (all methods take/return concrete types via `&str` / `Option<String>`).
/// Implemented for every concrete store shipped in this crate.
pub trait GraphStoreMutExt: GraphStore {
    /// The text search this store runs, detected when it opened, for the CLI (`stats`) and the
    /// MCP (`tools/list` `_meta`) to report (operator ruling D-5: no silent switch). `SqliteStore`:
    /// `fts5` (BM25). `PostgresStore`: `tsvector`, or `tsvector+pg_trgm` once an admin has
    /// installed pg_trgm. `None` for a store with no text index (`MemStore`, a substring scan).
    fn text_search_mode(&self) -> Option<&'static str> {
        None
    }
    /// Increment the graph version, invalidating all prior cache entries.
    fn version_bump(&mut self);
    /// Write an arbitrary key→value pair to the meta store (survives across sessions).
    fn meta_set_key(&mut self, key: &str, value: &str);
    /// Read a meta key. Returns `None` when absent.
    fn meta_get_key(&self, key: &str) -> Option<String>;
    /// [`meta_set_key`](Self::meta_set_key) that reports a failed write, for callers that publish
    /// a record inside a batch and must roll back when it does not land (the project linker).
    fn meta_put(&mut self, key: &str, value: &str) -> wicked_estate_core::Result<()> {
        self.meta_set_key(key, value);
        Ok(())
    }
    /// Write a versioned cache entry (stale at next `version_bump`).
    fn cache_put_key(&mut self, key: &str, value: &str);
    /// Read a versioned cache entry. Returns `None` when absent or stale.
    fn cache_get_key(&self, key: &str) -> Option<String>;

    /// Upsert nodes into the nodes table WITHOUT touching the FTS index.
    ///
    /// Used by the hot write path in `index_path`: all nodes are written first with this
    /// cheaper call, then [`bulk_rebuild_fts_for_files`] populates FTS in one SQL pass after
    /// all rows exist.  This avoids the O(2 × nodes) per-node DELETE+INSERT into the FTS5
    /// shadow tables during the main write loop.
    ///
    /// For `MemStore` this is identical to `upsert_nodes` (no separate FTS structure).
    fn upsert_nodes_skip_fts(
        &mut self,
        nodes: &[wicked_estate_core::Node],
    ) -> wicked_estate_core::Result<()>;

    /// Bulk-rebuild the FTS index for every node that belongs to any of the given `files`.
    ///
    /// For `SqliteStore`: executes
    ///   `DELETE FROM nodes_fts WHERE rowid IN (SELECT symbol FROM nodes WHERE file IN (...))`
    ///   followed by
    ///   `INSERT INTO nodes_fts(rowid,symbol,name,signature,doc) SELECT symbol,sym,name,...`
    ///   (FTS rows are keyed by `rowid = sid`, #420, so the delete is per-row lookups)
    /// — two statements regardless of the number of nodes, replacing the old O(2 × nodes)
    /// per-node loop.
    ///
    /// For `MemStore`: no-op (MemStore has no FTS shadow table).
    fn bulk_rebuild_fts_for_files(&mut self, files: &[&str]) -> wicked_estate_core::Result<()>;

    /// Reclaim freelist pages back to the OS via `PRAGMA incremental_vacuum`.
    ///
    /// Only meaningful for `SqliteStore` (which sets `auto_vacuum=INCREMENTAL`).  All other
    /// backends use the default no-op below.  Never returns an error for the NONE-mode case
    /// — that PRAGMA is a documented no-op when `auto_vacuum=NONE`.
    fn incremental_vacuum(&mut self) -> wicked_estate_core::Result<()> {
        Ok(())
    }

    /// Clean text written before the current secret-redaction policy (#405): re-redact stored
    /// file texts with `redact_file`, scrub every other free-text column, rebuild the full-text
    /// index and record the policy epoch. `Ok(None)` = this backend has no migration; callers
    /// must say so (a store it cannot clean must be re-created to be clean).
    fn migrate_redaction(
        &mut self,
        _redact_file: &dyn Fn(&str, &str) -> String,
        _rules_digest: &str,
    ) -> wicked_estate_core::Result<Option<RedactionReport>> {
        Ok(None)
    }

    /// Clean memory/knowledge text and its full-text index (#406). `None` means unsupported;
    /// callers must not report a store this backend cannot migrate as clean.
    fn migrate_text_redaction(&mut self) -> wicked_estate_core::Result<Option<RedactionReport>> {
        Ok(None)
    }

    /// True while the store holds text written before the current redaction policy and reads
    /// therefore withhold stored source text, signatures and docs (#405).
    fn redaction_pending(&self) -> bool {
        false
    }

    /// True when a redaction migration committed but its physical cleanup (WAL truncate and
    /// `VACUUM`) has not completed yet.
    fn redaction_cleanup_pending(&self) -> bool {
        false
    }

    /// Retry the physical cleanup of a redaction migration; true when it completed.
    fn finish_redaction_cleanup(&mut self) -> wicked_estate_core::Result<bool> {
        Ok(true)
    }

    /// Every currently-parked `Imports` reference whose written specifier is RELATIVE
    /// (`./…` / `../…`, possibly quoted) — the candidate set for the indexer's back-fill pass
    /// (lane importer-backfill, wicked-estate#141). One kind-scoped pass over `unresolved_refs`;
    /// bare/alias specifiers (`react`, `@scope/pkg`) are excluded because only relative specs can
    /// bind to a newly-indexed File path. Rows come back exactly as
    /// [`GraphRead::unresolved_refs_for_name`](wicked_estate_core::GraphRead::unresolved_refs_for_name)
    /// reconstructs them (persisted site columns; no hints, cols/end_line zero).
    fn parked_relative_import_refs(&self) -> wicked_estate_core::Result<Vec<UnresolvedRef>>;

    /// Every parked `imports` reference whose site file starts with `file_prefix` (a label's
    /// `<label>/` prefix, or "" for all): `(file, written specifier)` pairs, the project linker's
    /// input (slice X1). A backend that cannot list them refuses, so the linker never publishes
    /// an empty generation for a populated project.
    fn parked_import_refs(
        &self,
        _file_prefix: &str,
    ) -> wicked_estate_core::Result<Vec<(String, String)>> {
        Err(wicked_estate_core::Error::Invalid(
            "this store backend cannot list parked imports; the project linker needs it".into(),
        ))
    }

    /// Discard the open batch. A backend that cannot roll back says so; callers that need
    /// all-or-nothing (the project linker) then refuse to commit a partial write.
    fn rollback_batch(&mut self) -> wicked_estate_core::Result<()> {
        Err(wicked_estate_core::Error::Invalid(
            "this store backend cannot roll back a batch".into(),
        ))
    }

    /// Run `f` on ONE read snapshot of the store (wicked-garden#1652): every read `f` makes sees
    /// the store as it was when the snapshot began, whatever another connection or process commits
    /// meanwhile. Inside an open batch `f` simply runs in it, at the batch's isolation (Postgres
    /// batches are `READ COMMITTED`, so there `f` does see other connections' commits). A backend
    /// without snapshots refuses, and the caller then refuses its answer (an `ExportScope` is
    /// never served from mixed reads).
    fn with_read_snapshot(
        &self,
        _f: &mut dyn FnMut(&dyn GraphStoreMutExt),
    ) -> wicked_estate_core::Result<()> {
        Err(wicked_estate_core::Error::Invalid(
            "this store backend has no read snapshot".into(),
        ))
    }

    /// Delete `unresolved_refs` rows by persisted SITE identity — `(from, raw_name, kind, file,
    /// line, start_byte, end_byte)`, exactly the columns `upsert_unresolved_refs` writes. Used by
    /// the back-fill pass to retire a parked row in the same batch that writes its resolved edge,
    /// so coverage accounting never double-reports a site as both bound and parked. A site with
    /// duplicate rows loses ALL of them; a ref that matches nothing deletes nothing. Returns the
    /// number of rows deleted.
    fn delete_unresolved_refs(
        &mut self,
        refs: &[UnresolvedRef],
    ) -> wicked_estate_core::Result<usize>;
}

/// True when a written import specifier is RELATIVE (`./` / `../`) after stripping one pair of
/// matching quotes. Local mirror of the resolver's `dequote` semantics — the store crate must not
/// depend on `wicked-estate-resolve` (dependency direction: both sit on `wicked-estate-core`).
/// A specifier the codegraph import parked (`codegraph:'./x'`, estate#596) is read past its
/// prefix, so back-fill's import lane sees it.
pub(crate) fn is_relative_import_spec(raw: &str) -> bool {
    let raw = raw
        .strip_prefix(wicked_estate_core::refs::CODEGRAPH_REF_PREFIX)
        .unwrap_or(raw);
    let s = raw.trim();
    let s = if s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\''))
            || (s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('`') && s.ends_with('`')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    };
    s.starts_with("./") || s.starts_with("../")
}

/// The persisted site identity of an unresolved row — the 7 columns `upsert_unresolved_refs`
/// writes. Comparison key for `delete_unresolved_refs` (full struct equality would be wrong:
/// in-memory rows may still carry hints/cols that were never persisted).
pub(crate) fn unresolved_site_key(
    r: &UnresolvedRef,
) -> (String, String, EdgeKind, String, u32, u32, u32) {
    (
        r.from.0.clone(),
        r.raw_name.clone(),
        r.kind.clone(),
        r.location.file.clone(),
        r.location.span.start_line,
        r.location.span.start_byte,
        r.location.span.end_byte,
    )
}

impl GraphStoreMutExt for SqliteStore {
    fn text_search_mode(&self) -> Option<&'static str> {
        Some("fts5")
    }
    fn migrate_text_redaction(&mut self) -> wicked_estate_core::Result<Option<RedactionReport>> {
        SqliteStore::migrate_text_redaction(self).map(Some)
    }
    fn migrate_redaction(
        &mut self,
        redact_file: &dyn Fn(&str, &str) -> String,
        rules_digest: &str,
    ) -> wicked_estate_core::Result<Option<RedactionReport>> {
        SqliteStore::migrate_redaction(self, redact_file, rules_digest).map(Some)
    }
    fn redaction_pending(&self) -> bool {
        SqliteStore::redaction_pending(self)
    }
    fn redaction_cleanup_pending(&self) -> bool {
        SqliteStore::redaction_cleanup_pending(self)
    }
    fn finish_redaction_cleanup(&mut self) -> wicked_estate_core::Result<bool> {
        SqliteStore::finish_redaction_cleanup(self)
    }
    fn version_bump(&mut self) {
        let _ = self.bump_version();
    }
    fn meta_set_key(&mut self, key: &str, value: &str) {
        let _ = self.meta_set(key, value);
    }
    fn meta_put(&mut self, key: &str, value: &str) -> wicked_estate_core::Result<()> {
        self.meta_set(key, value)
    }
    fn meta_get_key(&self, key: &str) -> Option<String> {
        self.meta_get(key).ok().flatten()
    }
    fn cache_put_key(&mut self, key: &str, value: &str) {
        let _ = self.cache_put(key, value);
    }
    fn cache_get_key(&self, key: &str) -> Option<String> {
        self.cache_get(key).ok().flatten()
    }

    fn upsert_nodes_skip_fts(
        &mut self,
        nodes: &[wicked_estate_core::Node],
    ) -> wicked_estate_core::Result<()> {
        self.upsert_nodes_no_fts(nodes)
    }

    fn bulk_rebuild_fts_for_files(&mut self, files: &[&str]) -> wicked_estate_core::Result<()> {
        self.rebuild_fts_for_files(files)
    }

    fn incremental_vacuum(&mut self) -> wicked_estate_core::Result<()> {
        self.incremental_vacuum()
    }

    fn parked_import_refs(
        &self,
        file_prefix: &str,
    ) -> wicked_estate_core::Result<Vec<(String, String)>> {
        SqliteStore::parked_import_refs(self, file_prefix)
    }
    fn rollback_batch(&mut self) -> wicked_estate_core::Result<()> {
        SqliteStore::rollback_batch(self)
    }
    fn with_read_snapshot(
        &self,
        f: &mut dyn FnMut(&dyn GraphStoreMutExt),
    ) -> wicked_estate_core::Result<()> {
        SqliteStore::read_snapshot(self, |s| f(s))
    }
    fn parked_relative_import_refs(&self) -> wicked_estate_core::Result<Vec<UnresolvedRef>> {
        self.parked_relative_import_refs()
    }

    fn delete_unresolved_refs(
        &mut self,
        refs: &[UnresolvedRef],
    ) -> wicked_estate_core::Result<usize> {
        self.delete_unresolved_refs(refs)
    }
}

impl GraphStoreMutExt for MemStore {
    fn version_bump(&mut self) {
        let _ = self.bump_version();
    }
    fn meta_set_key(&mut self, key: &str, value: &str) {
        self.meta.insert(
            key.to_string(),
            wicked_estate_core::redact::scrub(value).into_owned(),
        );
    }
    fn meta_get_key(&self, key: &str) -> Option<String> {
        self.meta.get(key).cloned()
    }
    fn cache_put_key(&mut self, key: &str, value: &str) {
        let _ = self.cache_put(key, value);
    }
    fn cache_get_key(&self, key: &str) -> Option<String> {
        self.cache_get(key).ok().flatten()
    }

    /// MemStore has no FTS shadow table — identical to `upsert_nodes`.
    fn upsert_nodes_skip_fts(
        &mut self,
        nodes: &[wicked_estate_core::Node],
    ) -> wicked_estate_core::Result<()> {
        use wicked_estate_core::GraphWrite;
        self.upsert_nodes(nodes)
    }

    /// MemStore has no FTS shadow table — no-op.
    fn bulk_rebuild_fts_for_files(&mut self, _files: &[&str]) -> wicked_estate_core::Result<()> {
        Ok(())
    }

    /// Nothing can change a `MemStore` while `&self` is held, so `f` already sees one state.
    fn with_read_snapshot(
        &self,
        f: &mut dyn FnMut(&dyn GraphStoreMutExt),
    ) -> wicked_estate_core::Result<()> {
        f(self);
        Ok(())
    }

    fn parked_relative_import_refs(&self) -> wicked_estate_core::Result<Vec<UnresolvedRef>> {
        Ok(self
            .unresolved
            .iter()
            .filter(|r| r.kind == EdgeKind::Imports && is_relative_import_spec(&r.raw_name))
            .cloned()
            .collect())
    }

    fn parked_import_refs(
        &self,
        file_prefix: &str,
    ) -> wicked_estate_core::Result<Vec<(String, String)>> {
        Ok(self
            .unresolved
            .iter()
            .filter(|r| r.kind == EdgeKind::Imports && r.location.file.starts_with(file_prefix))
            .map(|r| (r.location.file.clone(), r.raw_name.clone()))
            .collect())
    }

    fn delete_unresolved_refs(
        &mut self,
        refs: &[UnresolvedRef],
    ) -> wicked_estate_core::Result<usize> {
        let keys: HashSet<_> = refs.iter().map(unresolved_site_key).collect();
        let before = self.unresolved.len();
        self.unresolved
            .retain(|r| !keys.contains(&unresolved_site_key(r)));
        Ok(before - self.unresolved.len())
    }
}

/// Open a store from a spec and return a `Box<dyn GraphStoreMutExt>`.
///
/// Use instead of `open_store` when the caller needs versioning, meta, or cache access.
/// `Box<dyn GraphStoreMutExt>` coerces to `Box<dyn GraphStore>` via deref, and the inner
/// value implements all of `GraphRead`, `GraphWrite`, and `GraphStore`.
pub fn open_store_ext(spec: &str) -> wicked_estate_core::Result<Box<dyn GraphStoreMutExt>> {
    match StoreBackend::parse(spec) {
        StoreBackend::Sqlite { path } if path == ":memory:" => {
            Ok(Box::new(SqliteStore::in_memory()?))
        }
        StoreBackend::Sqlite { path } => Ok(Box::new(SqliteStore::open(path)?)),
        #[cfg(feature = "postgres")]
        StoreBackend::Postgres { url } => {
            let (url, schema) = split_pg_spec(&url)?;
            Ok(Box::new(PostgresStore::open(&url, &schema)?))
        }
        #[cfg(not(feature = "postgres"))]
        StoreBackend::Postgres { .. } => Err(Error::Invalid(
            "postgres backend requires the 'postgres' feature (ADR-003)".into(),
        )),
        StoreBackend::SurrealDb { .. } => Err(Error::Invalid(
            "surrealdb backend lands in the W1.5 bake-off".into(),
        )),
    }
}

/// Open an EXISTING store read-only: no schema DDL, no store or schema creation, no write. Every
/// write through the handle fails. A SQLite graph must be at this build's schema
/// ([`SqliteStore::open_readonly_current`]); a Postgres spec opens with
/// [`PostgresStore::open_readonly`], which refuses a schema that holds no store. `:memory:` is an
/// empty in-memory store (there is nothing on disk to write).
pub fn open_store_readonly(spec: &str) -> wicked_estate_core::Result<Box<dyn GraphStoreMutExt>> {
    match StoreBackend::parse(spec) {
        StoreBackend::Sqlite { path } if path == ":memory:" => {
            Ok(Box::new(SqliteStore::in_memory()?))
        }
        StoreBackend::Sqlite { path } => Ok(Box::new(SqliteStore::open_readonly_current(path)?)),
        #[cfg(feature = "postgres")]
        StoreBackend::Postgres { url } => {
            let (url, schema) = split_pg_spec(&url)?;
            Ok(Box::new(PostgresStore::open_readonly(&url, &schema)?))
        }
        #[cfg(not(feature = "postgres"))]
        StoreBackend::Postgres { .. } => Err(Error::Invalid(
            "postgres backend requires the 'postgres' feature (ADR-003)".into(),
        )),
        StoreBackend::SurrealDb { .. } => Err(Error::Invalid(
            "surrealdb backend lands in the W1.5 bake-off".into(),
        )),
    }
}

/// Open a store for reading, falling back to a current read-only SQLite graph if needed.
/// In-memory stores and other backends use [`open_store_ext`] unchanged.
pub fn open_store_read(spec: &str) -> wicked_estate_core::Result<Box<dyn GraphStoreMutExt>> {
    match StoreBackend::parse(spec) {
        StoreBackend::Sqlite { path } if path != ":memory:" => {
            let store = match SqliteStore::open(&path) {
                Ok(store) => store,
                Err(write_error) => {
                    SqliteStore::open_readonly_current(&path).map_err(|read_error| {
                        Error::Storage(format!(
                            "could not open {} read-write: {}; read-only: {}",
                            display_spec(&path),
                            scrub_spec(&write_error.to_string(), &path),
                            scrub_spec(&read_error.to_string(), &path)
                        ))
                    })?
                }
            };
            Ok(Box::new(store))
        }
        _ => open_store_ext(spec),
    }
}

#[cfg(feature = "postgres")]
impl GraphStoreMutExt for PostgresStore {
    fn text_search_mode(&self) -> Option<&'static str> {
        Some(self.search_mode().as_str())
    }
    fn version_bump(&mut self) {
        let _ = self.bump_version();
    }
    fn meta_set_key(&mut self, key: &str, value: &str) {
        let _ = self.meta_set(key, value);
    }
    fn meta_put(&mut self, key: &str, value: &str) -> wicked_estate_core::Result<()> {
        self.meta_set(key, value)
    }
    fn meta_get_key(&self, key: &str) -> Option<String> {
        self.meta_get(key).ok().flatten()
    }
    fn cache_put_key(&mut self, key: &str, value: &str) {
        let _ = self.cache_put(key, value);
    }
    fn cache_get_key(&self, key: &str) -> Option<String> {
        self.cache_get(key).ok().flatten()
    }
    fn redaction_pending(&self) -> bool {
        PostgresStore::redaction_pending(self)
    }

    /// PostgresStore's text search reads `nodes.search_tsv2`, a generated column Postgres keeps
    /// current on every node write — no separate FTS table. Identical to `upsert_nodes`.
    fn upsert_nodes_skip_fts(
        &mut self,
        nodes: &[wicked_estate_core::Node],
    ) -> wicked_estate_core::Result<()> {
        use wicked_estate_core::GraphWrite;
        self.upsert_nodes(nodes)
    }

    /// Nothing to rebuild: `nodes.search_tsv2` is a generated column (see `upsert_nodes_skip_fts`).
    fn bulk_rebuild_fts_for_files(&mut self, _files: &[&str]) -> wicked_estate_core::Result<()> {
        Ok(())
    }

    fn rollback_batch(&mut self) -> wicked_estate_core::Result<()> {
        PostgresStore::rollback_batch(self)
    }

    fn with_read_snapshot(
        &self,
        f: &mut dyn FnMut(&dyn GraphStoreMutExt),
    ) -> wicked_estate_core::Result<()> {
        PostgresStore::read_snapshot(self, |s| f(s))
    }

    fn parked_relative_import_refs(&self) -> wicked_estate_core::Result<Vec<UnresolvedRef>> {
        self.parked_relative_import_refs()
    }

    fn delete_unresolved_refs(
        &mut self,
        refs: &[UnresolvedRef],
    ) -> wicked_estate_core::Result<usize> {
        self.delete_unresolved_refs(refs)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests — W5.2 vector storage (MemStore)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use wicked_estate_core::ValidationClaim;

    fn sym(s: &str) -> SymbolId {
        SymbolId(s.to_string())
    }

    // -- helper: build a normalised unit vector pointing mostly along axis `i` ----
    fn unit_vec(dim: usize, i: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        v[i] = 1.0;
        v
    }

    // -- round-trip ---------------------------------------------------------------

    #[test]
    fn mem_set_get_embedding_roundtrip() {
        let mut store = MemStore::new();
        let id = sym("foo");
        let vec = vec![0.1_f32, 0.2, 0.3];
        store.set_embedding(&id, &vec).unwrap();
        let got = store.embedding(&id).unwrap().expect("should be present");
        assert_eq!(got.len(), 3);
        for (a, b) in got.iter().zip(vec.iter()) {
            assert!((a - b).abs() < 1e-6, "roundtrip value mismatch");
        }
    }

    #[test]
    fn mem_embedding_absent_returns_none() {
        let store = MemStore::new();
        assert!(store.embedding(&sym("missing")).unwrap().is_none());
    }

    #[test]
    fn mem_set_embedding_empty_vec_returns_error() {
        let mut store = MemStore::new();
        assert!(store.set_embedding(&sym("bad"), &[]).is_err());
    }

    // -- nearest ------------------------------------------------------------------

    #[test]
    fn mem_nearest_returns_closest_first() {
        let mut store = MemStore::new();
        // dim=4; each symbol aligns with a different axis.
        store.set_embedding(&sym("a"), &unit_vec(4, 0)).unwrap(); // [1,0,0,0]
        store.set_embedding(&sym("b"), &unit_vec(4, 1)).unwrap(); // [0,1,0,0]
        store.set_embedding(&sym("c"), &unit_vec(4, 2)).unwrap(); // [0,0,1,0]

        // Query close to "a".
        let q = vec![0.9_f32, 0.1, 0.0, 0.0];
        let results = store.nearest(&q, 3).unwrap();

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0, sym("a"), "a should be nearest");
        // Similarities must be non-increasing.
        assert!(results[0].1 >= results[1].1);
        assert!(results[1].1 >= results[2].1);
    }

    #[test]
    fn mem_nearest_exact_match_scores_one() {
        let mut store = MemStore::new();
        let v = unit_vec(3, 0);
        store.set_embedding(&sym("x"), &v).unwrap();
        let results = store.nearest(&v, 1).unwrap();
        assert_eq!(results.len(), 1);
        assert!(
            (results[0].1 - 1.0).abs() < 1e-5,
            "cosine of identical vectors = 1"
        );
    }

    #[test]
    fn mem_nearest_k_larger_than_store_returns_all() {
        let mut store = MemStore::new();
        store.set_embedding(&sym("p"), &unit_vec(2, 0)).unwrap();
        store.set_embedding(&sym("q"), &unit_vec(2, 1)).unwrap();
        let results = store.nearest(&[1.0, 0.0], 100).unwrap();
        assert_eq!(results.len(), 2, "k > stored count → return all");
    }

    #[test]
    fn mem_nearest_dim_mismatch_skipped() {
        let mut store = MemStore::new();
        store.set_embedding(&sym("dim2"), &[1.0_f32, 0.0]).unwrap();
        // Query with dim=3 — should not panic, should skip dim-2 vector.
        let results = store.nearest(&[1.0_f32, 0.0, 0.0], 5).unwrap();
        assert!(results.is_empty(), "dim-mismatch entries silently skipped");
    }

    #[test]
    fn mem_nearest_deterministic_ordering() {
        let mut store = MemStore::new();
        // Two vectors with identical cosine similarity to query.
        let v = unit_vec(2, 0);
        store.set_embedding(&sym("z"), &v).unwrap();
        store.set_embedding(&sym("a"), &v).unwrap();
        let r1 = store.nearest(&v, 2).unwrap();
        let r2 = store.nearest(&v, 2).unwrap();
        let ids1: Vec<_> = r1.iter().map(|(id, _)| id.0.clone()).collect();
        let ids2: Vec<_> = r2.iter().map(|(id, _)| id.0.clone()).collect();
        assert_eq!(ids1, ids2, "identical calls must return identical order");
        // Tie broken by SymbolId lex order: "a" < "z".
        assert_eq!(ids1[0], "a");
        assert_eq!(ids1[1], "z");
    }

    #[test]
    fn mem_nearest_empty_store_returns_empty() {
        let store = MemStore::new();
        let results = store.nearest(&[1.0, 0.0], 5).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn mem_capabilities_vector_search_true() {
        let store = MemStore::new();
        assert!(
            store.capabilities().vector_search,
            "MemStore must report vector_search = true"
        );
    }

    // ── Fix A: remove_file clears content + embeddings ───────────────────────

    fn make_node(symbol: &str, file: &str) -> wicked_estate_core::Node {
        wicked_estate_core::Node::new(
            wicked_estate_core::SymbolId(symbol.to_string()),
            wicked_estate_core::NodeKind::Function,
            symbol,
            wicked_estate_core::Language::new("rust"),
            wicked_estate_core::Location::new(file, wicked_estate_core::Span::ZERO),
        )
    }

    #[test]
    fn mem_remove_file_clears_content_row() {
        let mut store = MemStore::new();
        store
            .upsert_nodes(&[make_node("fn_a", "src/a.rs")])
            .unwrap();
        store.set_file_content("src/a.rs", "fn fn_a() {}").unwrap();

        assert!(store.file_content("src/a.rs").unwrap().is_some());

        // remove_file removes the file→sha pointer, so file_content returns None even
        // though the content itself may still sit in the content store until compact().
        store.remove_file("src/a.rs").unwrap();
        assert!(
            store.file_content("src/a.rs").unwrap().is_none(),
            "file_content must return None when the file→sha pointer is removed"
        );
    }

    #[test]
    fn mem_remove_file_clears_embeddings() {
        let mut store = MemStore::new();
        let id = wicked_estate_core::SymbolId("fn_b".to_string());
        store
            .upsert_nodes(&[make_node("fn_b", "src/b.rs")])
            .unwrap();
        store.set_embedding(&id, &[1.0_f32, 0.0]).unwrap();

        assert!(store.embedding(&id).unwrap().is_some());

        store.remove_file("src/b.rs").unwrap();
        assert!(
            store.embedding(&id).unwrap().is_none(),
            "embedding must be cleared when owning file is removed"
        );
    }

    // ── prune_dangling_edges ─────────────────────────────────────────────────

    #[test]
    fn mem_prune_dangling_edges_removes_orphans_keeps_valid() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = MemStore::new();

        let a = sym("a");
        let b = sym("b");
        let ghost = sym("ghost");

        store
            .upsert_nodes(&[make_node("a", "src/lib.rs"), make_node("b", "src/lib.rs")])
            .unwrap();
        let valid_edge = Edge::new(
            a.clone(),
            b.clone(),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        let dangling_edge = Edge::new(
            a.clone(),
            ghost.clone(),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[valid_edge, dangling_edge]).unwrap();
        assert_eq!(store.all_edges().unwrap().len(), 2);

        let pruned = store.prune_dangling_edges().unwrap();
        assert_eq!(pruned, 1, "one dangling edge removed");

        let remaining = store.all_edges().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].source, a);
        assert_eq!(remaining[0].target, b);
    }

    // ── compact ──────────────────────────────────────────────────────────────

    #[test]
    fn mem_compact_prunes_stale_cache_and_reports_stats() {
        let mut store = MemStore::new();
        store
            .upsert_nodes(&[make_node("fn_c", "src/c.rs")])
            .unwrap();
        store.set_file_content("src/c.rs", "fn fn_c() {}").unwrap();

        // Insert a cache entry at version 0, then bump so it becomes stale.
        store.cache_put("old_key", "old_val").unwrap();
        store.bump_version().unwrap();
        store.cache_put("new_key", "new_val").unwrap();

        let stats = store.compact().unwrap();
        assert_eq!(
            stats.stale_cache_rows, 1,
            "stale entry at version 0 must be pruned"
        );
        assert_eq!(stats.dangling_edges, 0);
        assert_eq!(stats.orphan_embeddings, 0);
        assert_eq!(stats.orphan_content, 0);

        assert_eq!(
            store.cache_get("new_key").unwrap(),
            Some("new_val".to_string())
        );
    }

    #[test]
    fn mem_compact_prunes_orphan_embeddings_and_content() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = MemStore::new();

        let a = sym("a");
        let ghost = sym("ghost");

        store.upsert_nodes(&[make_node("a", "src/a.rs")]).unwrap();
        store.set_file_content("src/a.rs", "fn a() {}").unwrap();
        // Orphan content: insert directly into content map with a sha that no file references.
        store
            .content
            .insert("deadbeef".to_string(), "// dead".to_string());
        store.set_embedding(&a, &[1.0_f32, 0.0]).unwrap();
        store.set_embedding(&ghost, &[0.0_f32, 1.0]).unwrap();
        let dangling = Edge::new(
            a.clone(),
            ghost.clone(),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[dangling]).unwrap();

        let stats = store.compact().unwrap();
        assert_eq!(stats.dangling_edges, 1);
        assert_eq!(stats.orphan_embeddings, 1);
        assert_eq!(stats.orphan_content, 1);

        assert!(store.embedding(&a).unwrap().is_some());
        assert!(store.file_content("src/a.rs").unwrap().is_some());
    }

    // ── Wave 7: git blob SHA + content-addressing ────────────────────────────

    #[test]
    fn mem_file_git_sha_after_set_file_content() {
        use wicked_estate_core::GraphWrite;
        let mut store = MemStore::new();
        store.set_file_content("src/hello.rs", "hello").unwrap();
        let sha = store
            .file_git_sha("src/hello.rs")
            .unwrap()
            .expect("sha must be set");
        assert_eq!(sha, "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0");
    }

    #[test]
    fn mem_content_dedup_identical_text() {
        use wicked_estate_core::GraphWrite;
        let mut store = MemStore::new();
        store.set_file_content("a.rs", "fn x() {}").unwrap();
        store.set_file_content("b.rs", "fn x() {}").unwrap();
        let sha_a = store.file_git_sha("a.rs").unwrap().unwrap();
        let sha_b = store.file_git_sha("b.rs").unwrap().unwrap();
        assert_eq!(sha_a, sha_b, "identical content → same git_sha");
        assert_eq!(store.content.len(), 1, "one content row for identical text");
        assert_eq!(
            store.file_content("a.rs").unwrap(),
            Some("fn x() {}".to_string())
        );
        assert_eq!(
            store.file_content("b.rs").unwrap(),
            Some("fn x() {}".to_string())
        );
    }

    // ── Wave 7.1: changes_since ─────────────────────────────────────────────

    #[test]
    fn mem_changes_since_order_and_resume() {
        use wicked_estate_core::{ChangeOp, GraphWrite};
        let mut store = MemStore::new();
        store.log_change(ChangeOp::Upsert, "a.rs").unwrap();
        store.log_change(ChangeOp::Upsert, "b.rs").unwrap();
        store.log_change(ChangeOp::Remove, "c.rs").unwrap();

        let all = store.changes_since(0).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].target, "a.rs");
        assert_eq!(all[2].op, ChangeOp::Remove);

        let after = store.changes_since(all[1].seq).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].target, "c.rs");
    }

    // ── Wave 7: repo_info round-trip ─────────────────────────────────────────

    #[test]
    fn mem_repo_info_roundtrip() {
        use wicked_estate_core::{GraphWrite, RepoInfo};
        let mut store = MemStore::new();
        assert!(store.repo_info().unwrap().is_none());

        let info = RepoInfo {
            commit: Some("abc123".to_string()),
            branch: Some("main".to_string()),
            remote: None,
            dirty: false,
        };
        store.set_repo_info(&info).unwrap();
        let got = store.repo_info().unwrap().expect("must be Some after set");
        assert_eq!(got.commit, Some("abc123".to_string()));
        assert_eq!(got.branch, Some("main".to_string()));
        assert!(!got.dirty);
    }

    // ── Wave 7: edge_history archival ────────────────────────────────────────

    #[test]
    fn mem_edge_history_archived_on_remove_file() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        // history must be ON to assert archival behaviour.
        let mut store = MemStore::new_with_history();

        let v1_text = "fn foo() {}";
        store.set_file_content("src/foo.rs", v1_text).unwrap();
        let v1_sha = store.file_git_sha("src/foo.rs").unwrap().unwrap();

        store
            .upsert_nodes(&[make_node("foo", "src/foo.rs")])
            .unwrap();
        store
            .upsert_nodes(&[make_node("bar", "src/bar.rs")])
            .unwrap();
        let e = Edge::new(
            wicked_estate_core::SymbolId("foo".to_string()),
            wicked_estate_core::SymbolId("bar".to_string()),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[e]).unwrap();

        store.remove_file("src/foo.rs").unwrap();

        let history = store.edge_history("src/foo.rs").unwrap();
        assert_eq!(history.len(), 1, "one superseded edge must be in history");
        assert_eq!(history[0].git_sha, v1_sha);
    }

    // ── Wave 7: edge_history retention prune ─────────────────────────────────

    #[test]
    fn mem_compact_prunes_edge_history_beyond_retention() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        // history must be ON to populate edge_history via remove_file.
        let mut store = MemStore::new_with_history();

        store
            .upsert_nodes(&[make_node("target", "src/other.rs")])
            .unwrap();
        for i in 0..25_u32 {
            let text = format!("fn ver_{i}() {{}}");
            store.set_file_content("src/ver.rs", &text).unwrap();
            store
                .upsert_nodes(&[make_node("ver_fn", "src/ver.rs")])
                .unwrap();
            let e = Edge::new(
                wicked_estate_core::SymbolId("ver_fn".to_string()),
                wicked_estate_core::SymbolId("target".to_string()),
                EdgeKind::Calls,
                ResolutionTier::Parsed,
                "test",
            );
            store.upsert_edges(&[e]).unwrap();
            store.remove_file("src/ver.rs").unwrap();
        }

        let before = store.edge_history.len();
        assert_eq!(before, 25);

        let stats = store.compact().unwrap();
        assert_eq!(stats.history_rows_pruned, 5);
        assert_eq!(store.edge_history.len(), 20);
    }

    // ── Semantic linking (MemStore) ──────────────────────────────────────────

    /// #462: MemStore answers `semantics_in_files` from its semantics map. The answer must be
    /// what the node scan (the trait default it replaces) gives: only annotated nodes homed in
    /// one of the files, unannotated and other-file nodes left out, nothing for an empty list.
    #[test]
    fn mem_semantics_in_files_walks_the_map_with_the_scan_answer_462() {
        let mut store = MemStore::new();
        store
            .upsert_nodes(&[
                make_node("a1", "src/a.rs"),
                make_node("a2", "src/a.rs"),
                make_node("plain", "src/a.rs"),
                make_node("c1", "src/c.rs"),
                make_node("d1", "src/d.rs"),
            ])
            .unwrap();
        for s in ["a2", "a1", "c1", "d1"] {
            store
                .set_node_semantics(&sym(s), Some(s), Some("REQ-462"), None)
                .unwrap();
        }
        let files = ["src/c.rs", "src/a.rs", "src/missing.rs", "src/a.rs"];
        let mut scan: Vec<(String, SymbolId, NodeSemantics)> = Vec::new();
        for n in GraphRead::all_nodes(&store).unwrap() {
            if files.contains(&n.location.file.as_str()) {
                if let Some(s) = store.node_semantics(&n.symbol).unwrap() {
                    scan.push((n.location.file.clone(), n.symbol.clone(), s));
                }
            }
        }
        scan.sort_by(|a, b| (&a.0, &a.1.0).cmp(&(&b.0, &b.1.0)));
        let got = store.semantics_in_files(&files).unwrap();
        assert_eq!(got, scan);
        assert_eq!(
            got.iter().map(|r| r.1.0.as_str()).collect::<Vec<_>>(),
            ["a1", "a2", "c1"]
        );
        assert!(store.semantics_in_files(&[]).unwrap().is_empty());
        store.remove_file("src/c.rs").unwrap();
        assert_eq!(
            store
                .semantics_in_files(&["src/c.rs", "src/d.rs"])
                .unwrap()
                .iter()
                .map(|r| r.1.0.as_str())
                .collect::<Vec<_>>(),
            ["d1"]
        );
    }

    #[test]
    fn mem_node_semantics_absent_before_annotation() {
        let mut store = MemStore::new();
        store
            .upsert_nodes(&[make_node("fn_a", "src/a.rs")])
            .unwrap();
        let got = store.node_semantics(&sym("fn_a")).unwrap();
        assert!(
            got.is_none(),
            "node_semantics must be None before any annotation"
        );
    }

    #[test]
    fn mem_node_semantics_full_roundtrip() {
        let mut store = MemStore::new();
        store
            .upsert_nodes(&[make_node("fn_b", "src/b.rs")])
            .unwrap();
        store
            .set_node_semantics(
                &sym("fn_b"),
                Some("does the thing"),
                Some("REQ-42"),
                Some(&ValidationClaim::new(true, "test-actor").unwrap()),
            )
            .unwrap();
        let got = store
            .node_semantics(&sym("fn_b"))
            .unwrap()
            .expect("must be Some after full write");
        assert_eq!(got.description, Some("does the thing".to_string()));
        assert_eq!(got.requirement, Some("REQ-42".to_string()));
        assert!(got.requirement_validated);
    }

    #[test]
    fn mem_node_semantics_partial_update_preserves_untouched_fields() {
        let mut store = MemStore::new();
        store
            .upsert_nodes(&[make_node("fn_c", "src/c.rs")])
            .unwrap();
        store
            .set_node_semantics(
                &sym("fn_c"),
                Some("original"),
                Some("REQ-7"),
                Some(&ValidationClaim::new(true, "test-actor").unwrap()),
            )
            .unwrap();
        // Partial: change only description.
        store
            .set_node_semantics(&sym("fn_c"), Some("updated"), None, None)
            .unwrap();
        let got = store
            .node_semantics(&sym("fn_c"))
            .unwrap()
            .expect("must still be Some");
        assert_eq!(
            got.description,
            Some("updated".to_string()),
            "description updated"
        );
        assert_eq!(
            got.requirement,
            Some("REQ-7".to_string()),
            "requirement unchanged"
        );
        assert!(got.requirement_validated, "validated flag unchanged");
    }

    #[test]
    fn mem_find_by_requirement_returns_annotated_nodes() {
        let mut store = MemStore::new();
        store
            .upsert_nodes(&[make_node("fn_x", "src/x.rs"), make_node("fn_y", "src/y.rs")])
            .unwrap();
        store
            .set_node_semantics(
                &sym("fn_x"),
                Some("desc x"),
                Some("REQ-99"),
                Some(&ValidationClaim::new(false, "test-actor").unwrap()),
            )
            .unwrap();
        store
            .set_node_semantics(
                &sym("fn_y"),
                Some("desc y"),
                Some("REQ-other"),
                Some(&ValidationClaim::new(false, "test-actor").unwrap()),
            )
            .unwrap();
        let found = store.find_by_requirement("REQ-99").unwrap();
        assert_eq!(found.len(), 1, "exactly one node matches REQ-99");
        assert_eq!(found[0].symbol, sym("fn_x"));
    }

    #[test]
    fn mem_set_node_semantics_absent_symbol_noop() {
        let mut store = MemStore::new();
        store
            .set_node_semantics(
                &sym("ghost"),
                Some("desc"),
                Some("REQ-1"),
                Some(&ValidationClaim::new(false, "test-actor").unwrap()),
            )
            .unwrap();
        assert!(
            store.node_semantics(&sym("ghost")).unwrap().is_none(),
            "absent symbol must remain without semantics"
        );
    }

    #[test]
    fn mem_set_node_semantics_all_none_noop() {
        let mut store = MemStore::new();
        store
            .upsert_nodes(&[make_node("fn_d", "src/d.rs")])
            .unwrap();
        store
            .set_node_semantics(&sym("fn_d"), None, None, None)
            .unwrap();
        assert!(
            store.node_semantics(&sym("fn_d")).unwrap().is_none(),
            "all-None call must leave semantics as None"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests — WICKED_RUNTIME profile resolution (pure logic, no env mutation)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod runtime_profile_tests {
    use super::resolve_store_spec_from;

    const DEFAULT: &str = ".wicked-estate/graph.db";
    const PG: &str = "postgres://wicked@pg.internal:5432/estate";

    #[test]
    fn default_is_local_default_spec() {
        assert_eq!(
            resolve_store_spec_from(None, None, None, None, DEFAULT)
                .unwrap()
                .spec,
            DEFAULT
        );
    }

    #[test]
    fn local_profile_honors_ambient_estate_db() {
        for runtime in [None, Some("local"), Some("LOCAL"), Some("  local ")] {
            assert_eq!(
                resolve_store_spec_from(None, runtime, None, Some("/x/e.db"), DEFAULT)
                    .unwrap()
                    .spec,
                "/x/e.db"
            );
        }
    }

    #[test]
    fn local_profile_ignores_store_url() {
        // A shared shell profile may export WICKED_STORE_URL permanently; under
        // local it is inert, not an error.
        assert_eq!(
            resolve_store_spec_from(None, Some("local"), Some(PG), None, DEFAULT)
                .unwrap()
                .spec,
            DEFAULT
        );
    }

    #[test]
    fn explicit_spec_beats_everything_including_team() {
        // A crew-style repo-scoped store stays repo-scoped under any profile.
        assert_eq!(
            resolve_store_spec_from(
                Some("/repo/g.db"),
                Some("team"),
                Some(PG),
                Some("/x/e.db"),
                DEFAULT
            )
            .unwrap()
            .spec,
            "/repo/g.db"
        );
    }

    #[test]
    fn team_profile_resolves_store_url_over_ambient_estate_db() {
        // The profile IS the point: one switch retargets the foundation coherently.
        assert_eq!(
            resolve_store_spec_from(None, Some("team"), Some(PG), Some("/x/e.db"), DEFAULT)
                .unwrap()
                .spec,
            PG
        );
    }

    #[test]
    fn team_without_store_url_fails_loud() {
        let err = resolve_store_spec_from(None, Some("team"), None, Some("/x/e.db"), DEFAULT)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("WICKED_STORE_URL"),
            "names the missing env: {err}"
        );
        // Empty counts as missing.
        assert!(resolve_store_spec_from(None, Some("team"), Some(""), None, DEFAULT).is_err());
    }

    #[test]
    fn team_with_non_postgres_url_fails_loud() {
        let err = resolve_store_spec_from(
            None,
            Some("team"),
            Some("sqlite:///tmp/x.db"),
            None,
            DEFAULT,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("postgres://"),
            "names the required scheme: {err}"
        );
    }

    #[test]
    fn postgresql_scheme_accepted() {
        let url = "postgresql://u@h/d";
        assert_eq!(
            resolve_store_spec_from(None, Some("team"), Some(url), None, DEFAULT)
                .unwrap()
                .spec,
            url
        );
    }

    #[test]
    fn unrecognized_profile_fails_loud_never_silent_local() {
        let err = resolve_store_spec_from(None, Some("prod"), Some(PG), None, DEFAULT)
            .unwrap_err()
            .to_string();
        assert!(err.contains("'prod'"), "echoes the bad value: {err}");
    }

    #[test]
    fn empty_runtime_is_local() {
        assert_eq!(
            resolve_store_spec_from(None, Some(""), Some(PG), None, DEFAULT)
                .unwrap()
                .spec,
            DEFAULT
        );
    }

    #[test]
    fn env_whitespace_is_trimmed() {
        // Templated shell profiles leak whitespace/newlines around values.
        assert_eq!(
            resolve_store_spec_from(None, None, None, Some("  /x/e.db\n"), DEFAULT)
                .unwrap()
                .spec,
            "/x/e.db"
        );
        // Whitespace-only counts as unset.
        assert_eq!(
            resolve_store_spec_from(None, None, None, Some("   "), DEFAULT)
                .unwrap()
                .spec,
            DEFAULT
        );
        // A trailing newline must not turn a valid postgres:// URL into a
        // false "non-postgres" scheme error under team.
        let padded = format!(" {PG}\n");
        assert_eq!(
            resolve_store_spec_from(None, Some("team"), Some(&padded), None, DEFAULT)
                .unwrap()
                .spec,
            PG
        );
    }

    // ── wicked-estate#725: an explicit spec under team is honored, and says so ──

    fn resolved(
        explicit: &str,
        runtime: Option<&str>,
        store_url: Option<&str>,
    ) -> super::ResolvedStore {
        resolve_store_spec_from(Some(explicit), runtime, store_url, Some("/x/e.db"), DEFAULT)
            .unwrap()
    }

    #[test]
    fn explicit_local_spec_under_team_is_honored_with_a_warning() {
        let r = resolved("/repo/g.db", Some("team"), Some(PG));
        assert_eq!(r.spec, "/repo/g.db");
        let w = r
            .warning
            .expect("an explicit local store under team must warn");
        assert!(w.contains("WICKED_RUNTIME=team"), "{w}");
        assert!(w.contains("'/repo/g.db'"), "names the store it serves: {w}");
        assert!(w.contains("NOT the shared team store"), "{w}");
    }

    #[test]
    fn explicit_spec_under_team_without_a_usable_url_is_honored_with_a_warning() {
        // Not an error: crew sets WICKED_RUNTIME=team for its auth mode and spawns estate with
        // --db. The warning says there is no team store, instead of pretending one is used.
        for url in [None, Some(""), Some("sqlite:///tmp/x.db")] {
            let r = resolved("/repo/g.db", Some("team"), url);
            assert_eq!(r.spec, "/repo/g.db");
            let w = r.warning.expect("warns");
            assert!(w.contains("no team store to serve"), "{url:?}: {w}");
        }
    }

    #[test]
    fn explicit_postgres_spec_under_team_does_not_warn() {
        assert_eq!(resolved(PG, Some("team"), Some(PG)).warning, None);
        assert_eq!(
            resolved("postgresql://u@h/d", Some("TEAM"), None).warning,
            None
        );
    }

    #[test]
    fn explicit_spec_under_local_does_not_warn() {
        for runtime in [None, Some("local"), Some(" Local "), Some("")] {
            assert_eq!(resolved("/repo/g.db", runtime, Some(PG)).warning, None);
        }
    }

    #[test]
    fn explicit_spec_under_an_unrecognized_profile_is_honored_with_a_warning() {
        // main's MCP honored --db under any WICKED_RUNTIME value; this keeps that (no new hard
        // failure) and reports the bad value. Without an explicit spec it stays an error.
        let r = resolved("/repo/g.db", Some("prod"), Some(PG));
        assert_eq!(r.spec, "/repo/g.db");
        let w = r.warning.expect("warns");
        assert!(w.contains("'prod'"), "{w}");
    }

    #[test]
    fn the_warning_never_carries_a_url_or_its_credentials() {
        let secret_url = "postgres://wicked:s3cr3t-pw@pg.internal:5432/estate"; // ggignore: made-up test value
        let cases = [
            // A team URL with a password, and an explicit local store.
            resolved("/repo/g.db", Some("team"), Some(secret_url)),
            // A non-postgres team URL carrying credentials.
            resolved("/repo/g.db", Some("team"), Some("mysql://u:s3cr3t-pw@h/d")),
            // An explicit non-postgres URL carrying credentials.
            resolved(
                "surrealdb://u:s3cr3t-pw@h/d",
                Some("team"),
                Some(secret_url),
            ),
            resolved("surrealdb://u:s3cr3t-pw@h/d", Some("prod"), None),
        ];
        for r in cases {
            let w = r.warning.expect("each case warns");
            assert!(
                !w.contains("s3cr3t-pw"),
                "a credential reached the warning: {w}"
            );
            assert!(
                !w.contains("pg.internal"),
                "the team URL reached the warning: {w}"
            );
            assert!(!w.contains("@h/d"), "a URL reached the warning: {w}");
        }
        // Specs with no `://` that can still carry a credential: a libpq keyword string,
        // user@host, a `scheme:` URI with a query.
        for spec in [
            "host=pg.internal user=wicked password=s3cr3t-pw dbname=estate", // ggignore: made-up test value
            "wicked:s3cr3t-pw@pg.internal/estate",
            "file:graph.db?key=s3cr3t-pw",
        ] {
            let w = resolved(spec, Some("team"), Some(PG))
                .warning
                .expect("warns");
            assert!(
                !w.contains("s3cr3t-pw"),
                "a credential reached the warning: {w}"
            );
        }
        // A credential-bearing value pasted into WICKED_RUNTIME itself.
        let w = resolved("/repo/g.db", Some(secret_url), None)
            .warning
            .expect("an unrecognized profile warns");
        assert!(
            !w.contains("s3cr3t-pw"),
            "WICKED_RUNTIME's value reached the warning: {w}"
        );
    }

    #[test]
    fn profile_errors_never_carry_a_url_or_its_credentials() {
        let secret_url = "postgres://wicked:s3cr3t-pw@pg.internal:5432/estate"; // ggignore: made-up test value
        let errors = [
            // A non-postgres team URL with credentials.
            resolve_store_spec_from(
                None,
                Some("team"),
                Some("mysql://u:s3cr3t-pw@h/d"),
                None,
                DEFAULT,
            ),
            // A URL pasted into WICKED_RUNTIME.
            resolve_store_spec_from(None, Some(secret_url), None, None, DEFAULT),
        ];
        for e in errors {
            let e = e.unwrap_err().to_string();
            assert!(
                !e.contains("s3cr3t-pw"),
                "a credential reached the error: {e}"
            );
        }
    }

    #[test]
    fn display_spec_shows_paths_and_hides_credentials() {
        use super::display_spec;
        for path in [
            "/repo/.wicked-estate/graph.db",
            "graph.db",
            ":memory:",
            r"C:\repo\graph.db",
        ] {
            assert_eq!(display_spec(path), path);
        }
        assert_eq!(
            display_spec("postgres://u:s3cr3t-pw@h:5432/d"),
            "postgres://…"
        );
        assert_eq!(display_spec("postgresql://u@h/d"), "postgresql://…");
        // `sqlite://<path>` is a path; it is hidden only when it carries a credential.
        assert_eq!(display_spec("sqlite:///tmp/x.db"), "sqlite:///tmp/x.db");
        assert_eq!(display_spec("sqlite://typo.db"), "sqlite://typo.db");
        assert_eq!(display_spec("sqlite://u:s3cr3t-pw@h/d.db"), "sqlite://…");
        for hidden in [
            "host=h user=u password=s3cr3t-pw", // ggignore: made-up test value
            "host=h user=u PASSWORD=s3cr3t-pw", // ggignore: made-up test value
            "u:s3cr3t-pw@h/d",
            "file:x.db?key=s3cr3t-pw",
            "u:s3cr3t-pw@h://d",
            "graph.db?mode=ro&key=s3cr3t-pw",
        ] {
            let shown = display_spec(hidden);
            assert!(!shown.contains("s3cr3t-pw"), "{hidden} shown as {shown}");
        }
        // A path with `@` or `=` but no credential is shown (agy r2: a home dir like
        // `/home/me@corp` must not hide every store path from the bus and the errors).
        for path in [
            "/home/me@corp/.wicked-estate/graph.db",
            r"C:\Users\me@corp\graph.db",
            "/srv/a=b/graph.db",
            "graph.db?mode=ro",
        ] {
            assert_eq!(display_spec(path), path);
        }
    }

    #[test]
    fn scrub_spec_hides_altered_spellings_of_a_credential_bearing_spec() {
        use super::scrub_spec;
        // ggignore: made-up test values throughout; none may survive a scrub.
        let cases = [
            // The exact spec.
            (
                "postgres://u:s3cr3t-pw@h/d",
                "error connecting to postgres://u:s3cr3t-pw@h/d",
            ),
            // SQLite drops `sqlite://` and names the rest.
            (
                "sqlite://u:s3cr3t-pw@h/d.db",
                "unable to open database file: u:s3cr3t-pw@h/d.db",
            ),
            // `//` collapsed, `file:` stripped, a parent directory, a sibling file.
            (
                "mysql://u:s3cr3t-pw@h/d",
                "cannot open mysql:/u:s3cr3t-pw@h/d",
            ),
            ("file://u:s3cr3t-pw@h/d", "unable to open u:s3cr3t-pw@h"),
            ("file:u:s3cr3t-pw@h/d", "no such dir: u:s3cr3t-pw@h"),
            (
                "mysql://u:s3cr3t-pw@h/d",
                "cannot create mysql://u:s3cr3t-pw@h",
            ),
            (
                "graph.db?key=s3cr3t-pw",
                "cannot open graph.db?key=s3cr3t-pw.writer.lock",
            ),
            ("graph.db?key=s3cr3t-pw", "bad key s3cr3t-pw"),
        ];
        for (spec, message) in cases {
            let scrubbed = scrub_spec(message, spec);
            assert!(!scrubbed.contains("s3cr3t-pw"), "{spec}: {scrubbed}");
        }
        // A plain path is left alone, and a message that names none of a hidden spec's parts
        // keeps its detail.
        assert_eq!(
            scrub_spec("unable to open database file: /x/graph.db", "/x/graph.db"),
            "unable to open database file: /x/graph.db"
        );
        assert_eq!(
            scrub_spec("connection refused", "postgres://u:s3cr3t-pw@h/d"),
            "connection refused"
        );
        assert_eq!(
            scrub_spec(
                "bad spec postgres://u:s3cr3t-pw@h/d",
                "postgres://u:s3cr3t-pw@h/d"
            ),
            "bad spec postgres://…"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Back-fill support conformance (lane importer-backfill, wicked-estate#141):
// `parked_relative_import_refs` + `delete_unresolved_refs`, pinned on EVERY backend
// through one shared body — MemStore stays an honest reference for SqliteStore, and
// tests/postgres_conformance.rs runs the same suite against a live Postgres when
// `TEST_POSTGRES_URL` is set. `#[doc(hidden)]`: a test contract, not API surface.
// ─────────────────────────────────────────────────────────────────────────────

#[doc(hidden)]
pub mod backfill_conformance {
    use super::*;
    use wicked_estate_core::{Location, Span};

    fn uref(
        from: &str,
        raw: &str,
        kind: EdgeKind,
        file: &str,
        line: u32,
        sb: u32,
    ) -> UnresolvedRef {
        UnresolvedRef::new(
            SymbolId(from.to_string()),
            raw,
            kind,
            Location::new(
                file,
                Span {
                    start_line: line,
                    start_byte: sb,
                    end_byte: sb + 4,
                    start_col: 0,
                    end_line: 0,
                    end_col: 0,
                },
            ),
        )
    }

    /// The shared contract body. Seeds four parked rows and checks:
    /// - `parked_relative_import_refs` returns exactly the RELATIVE `Imports` rows
    ///   (quoted and bare-relative), excluding bare specifiers and non-Imports kinds;
    /// - `delete_unresolved_refs` deletes by site identity only (other rows survive),
    ///   is idempotent (second delete = 0), removes ALL rows of a duplicated site,
    ///   and matches nothing for a never-stored symbol.
    pub fn backfill_support_suite(store: &mut dyn GraphStoreMutExt) {
        let quoted = uref("ts:a.ts:file", "'./b'", EdgeKind::Imports, "a.ts", 1, 10);
        let bare_rel = uref("ts:a.ts:file", "../up/x", EdgeKind::Imports, "a.ts", 2, 40);
        let bare_pkg = uref("ts:a.ts:file", "react", EdgeKind::Imports, "a.ts", 3, 70);
        let rel_call = uref("ts:a.ts:fn:g", "./c", EdgeKind::Calls, "a.ts", 4, 90);
        store
            .upsert_unresolved_refs(&[
                quoted.clone(),
                bare_rel.clone(),
                bare_pkg.clone(),
                rel_call.clone(),
            ])
            .unwrap();

        // Candidate fetch: only the two RELATIVE Imports rows.
        let mut parked: Vec<String> = store
            .parked_relative_import_refs()
            .unwrap()
            .into_iter()
            .map(|r| r.raw_name)
            .collect();
        parked.sort();
        assert_eq!(
            parked,
            vec!["'./b'".to_string(), "../up/x".to_string()],
            "kind- and spec-filtering must exclude bare specifiers and non-Imports rows"
        );

        // estate#596: a relative import the codegraph import parked (`codegraph:<spec>`) is a
        // candidate too; a bare one is not.
        let cg_rel = uref(
            "ts:a.ts:file",
            "codegraph:'./d'",
            EdgeKind::Imports,
            "a.ts",
            5,
            110,
        );
        let cg_pkg = uref(
            "ts:a.ts:file",
            "codegraph:react",
            EdgeKind::Imports,
            "a.ts",
            6,
            130,
        );
        store
            .upsert_unresolved_refs(&[cg_rel.clone(), cg_pkg.clone()])
            .unwrap();
        let listed: Vec<String> = store
            .parked_relative_import_refs()
            .unwrap()
            .into_iter()
            .map(|r| r.raw_name)
            .collect();
        assert!(
            listed.contains(&"codegraph:'./d'".to_string())
                && !listed.contains(&"codegraph:react".to_string()),
            "{listed:?}"
        );
        assert_eq!(store.delete_unresolved_refs(&[cg_rel, cg_pkg]).unwrap(), 2);

        // Delete by site identity: only the named site goes; second delete finds nothing.
        assert_eq!(
            store
                .delete_unresolved_refs(std::slice::from_ref(&quoted))
                .unwrap(),
            1
        );
        assert_eq!(store.delete_unresolved_refs(&[quoted]).unwrap(), 0);
        assert_eq!(
            store.parked_relative_import_refs().unwrap().len(),
            1,
            "the other relative row must survive"
        );
        // Untouched rows of other kinds/specs survive too.
        assert_eq!(store.unresolved_refs_for_name("react").unwrap().len(), 1);
        assert_eq!(store.unresolved_refs_for_name("./c").unwrap().len(), 1);

        // A duplicated site (double insert) loses ALL its rows in one delete.
        store
            .upsert_unresolved_refs(std::slice::from_ref(&bare_rel))
            .unwrap();
        assert_eq!(store.unresolved_refs_for_name("../up/x").unwrap().len(), 2);
        assert_eq!(store.delete_unresolved_refs(&[bare_rel]).unwrap(), 2);
        assert!(store.parked_relative_import_refs().unwrap().is_empty());

        // A never-stored from-symbol matches nothing (and must not error).
        let ghost = uref(
            "ts:ghost.ts:file",
            "'./b'",
            EdgeKind::Imports,
            "ghost.ts",
            1,
            0,
        );
        assert_eq!(store.delete_unresolved_refs(&[ghost]).unwrap(), 0);
    }
}

#[cfg(test)]
mod backfill_support_tests {
    use super::backfill_conformance::backfill_support_suite;
    use super::*;

    #[test]
    fn backfill_support_mem() {
        backfill_support_suite(&mut MemStore::new());
    }

    #[test]
    fn backfill_support_sqlite() {
        backfill_support_suite(&mut SqliteStore::in_memory().unwrap());
    }
}
