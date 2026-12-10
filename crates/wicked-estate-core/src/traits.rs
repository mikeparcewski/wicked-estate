//! The five traits every wicked_estate crate programs against. This is the load-bearing seam:
//! fixing these lets independent agents build extractors, resolvers, stores, rankers, and
//! retrieval tools in parallel without colliding (see `docs/plan/WAVE-PLAN.md`, Wave 0.4).
//!
//! Read methods take `&self`; mutation takes `&mut self`. Rankers and retrieval tools receive a
//! read-only `&dyn GraphStore`, so they cannot accidentally mutate the graph.

use crate::annotation::Annotation;
use crate::change::{Change, ChangeOp};
use crate::edge::{Direction, Edge, EdgeKind, ResolutionTier};
use crate::error::Result;
use crate::history::HistoricalEdge;
use crate::node::{Language, Node, SourceFile};
use crate::query::{GraphStats, RetrievalResult, Subgraph, SymbolQuery, TraversalSpec};
use crate::refs::{Extraction, UnresolvedRef};
use crate::repo::RepoInfo;
use crate::semantics::{NodeSemantics, ValidationClaim};
use crate::support::{
    EdgeSupport, SupportFact, SupportOwner, SupportOwnerState, SupportReplacement,
};
use crate::symbol::SymbolId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A read-only symbol lookup the resolver consults to bind names to [`SymbolId`]s.
pub trait SymbolIndex {
    /// All symbols whose simple name matches (the resolver disambiguates via ref hints).
    fn by_name(&self, name: &str) -> Vec<Node>;
    /// Exact lookup of a fully-qualified symbol id.
    fn get(&self, id: &SymbolId) -> Option<Node>;
    /// All nodes in the index — used by resolvers that need a global scan (e.g. `RulesBridgeResolver`).
    /// The default returns an empty vec; backends should override with their own bulk fetch.
    fn all_nodes(&self) -> Result<Vec<Node>> {
        Ok(vec![])
    }
    /// The language family `language` belongs to, from the language manifest
    /// (`wicked-estate-extract/languages.toml` — e.g. typescript/tsx/javascript/svelte/vue all
    /// map to `"javascript"`). Used by the resolvers' cross-family guard: a ref whose source and
    /// candidate both carry a **known** family may only bind within that family. `None` = unknown
    /// (not in the manifest — mainframe langs, synthetic/file tags) and the guard must allow.
    /// The default returns `None`; index implementations backed by the extract registry override it.
    fn language_family(&self, _language: &str) -> Option<String> {
        None
    }
}

/// EXTRACT phase: parse one file into nodes + intra-file edges + unresolved refs.
/// Stateless and parallelizable per file (no cross-file knowledge). Fan-out target (Wave 2.1).
pub trait Extractor: Send + Sync {
    /// Languages this extractor handles (tree-sitter grammar names).
    fn languages(&self) -> Vec<Language>;
    fn extract(&self, file: &SourceFile) -> Result<Extraction>;
}

/// RESOLVE phase: turn unresolved refs into edges using the whole-project symbol index.
/// Swappable behind this trait so resolution evolves without re-parsing (Wave 1.1).
///
/// ## Contract (unresolved accounting — `docs/ENGINE-CONTRACT.md` §2.1)
///
/// A resolver **binds** a reference by returning an edge that carries the reference's exact
/// location **and** kind — attribution is by `(edge.location, edge.kind)`; an edge with a
/// different kind, or `location: None`, binds nothing (it is still returned and may survive
/// dedup). `resolve()` must be **deterministic per ref** — calling it with a single-ref slice
/// must give that ref's portion of the batch answer — because the accounting re-runs it per
/// ref for references that share `(location, kind)`.
pub trait Resolver: Send + Sync {
    /// Stable id recorded on every edge this resolver emits (e.g. "import-map-py").
    fn id(&self) -> &str;
    /// The resolution tier (sets default confidence / provenance).
    fn tier(&self) -> ResolutionTier;
    fn resolve(&self, refs: &[UnresolvedRef], index: &dyn SymbolIndex) -> Result<Vec<Edge>>;
}

/// What a backend can do natively, so retrieval can adapt (e.g. fall back to client-side fusion
/// when the store lacks vector search). An external DB can advertise different capabilities than
/// the embedded default — see `docs/adr/ADR-003-storage-backends.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreCapabilities {
    /// Ranked full-text search runs inside the store (SQLite: FTS5 BM25; Postgres: `tsvector`
    /// ranked by `ts_rank_cd`, which is not BM25 — `conformance::text_search_suite` pins the
    /// orders they share; with pg_trgm installed Postgres appends fuzzy name matches after them).
    pub full_text_search: bool,
    /// Vector / ANN search runs inside the store.
    pub vector_search: bool,
    /// `traverse` executes in the engine (one round-trip), not as client-side BFS.
    pub server_side_traversal: bool,
    /// `begin_batch`/`commit_batch` map to a real transaction.
    pub transactional_batch: bool,
    /// Safe for concurrent writers (an external/shared DB) vs single-writer (a local file).
    pub shared_writers: bool,
}

/// Read side of the graph. Deliberately separate from [`GraphWrite`] so a deployment can scale
/// readers independently of the single writer: an external DB backs this with a connection pool
/// or read replica, while the indexer holds the writer. Rankers and retrieval tools take
/// `&dyn GraphRead`, so they can never mutate the graph. (See `docs/adr/ADR-003-storage-backends.md`.)
pub trait GraphRead: Send {
    /// Native capabilities of this backend (drives retrieval fallbacks).
    fn capabilities(&self) -> StoreCapabilities;
    fn get_node(&self, id: &SymbolId) -> Result<Option<Node>>;
    fn find_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>>;
    /// How many nodes [`find_symbols`](Self::find_symbols) would return for `query` with no
    /// `limit` (`query.limit` is ignored) — without materialising them (#177).
    ///
    /// The default counts `find_symbols(..)` and so stays correct for every backend; a backend that
    /// can push the `kinds` / `language` / `exact_name` / `scope_prefix` predicates into a `COUNT`
    /// should override it (`SqliteStore` does). Conformance pins equality with the default.
    fn count_symbols(&self, query: &SymbolQuery) -> Result<usize> {
        let mut q = query.clone();
        q.limit = None;
        Ok(self.find_symbols(&q)?.len())
    }
    /// [`find_symbols`](Self::find_symbols) with synthetic value-flow slots
    /// ([`Node::is_value_flow_node`]) excluded BEFORE `limit` applies (#218): the `limit` real
    /// symbols in the store's own order, never a window a slot displaced. Name→symbol seeding goes
    /// through this, so the exclusion is a guarantee rather than an over-fetch heuristic.
    ///
    /// The default fetches without a limit, filters, then truncates — exact on every backend. A
    /// backend whose `find_symbols` pushes `LIMIT` into its query may override it with a
    /// store-side predicate.
    fn find_structural_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>> {
        let mut q = query.clone();
        q.limit = None;
        let mut nodes = self.find_symbols(&q)?;
        nodes.retain(|n| !n.is_value_flow_node());
        if let Some(limit) = query.limit {
            nodes.truncate(limit);
        }
        Ok(nodes)
    }
    /// Edges incident to `id` in the given direction. The edge-direction invariant is enforced
    /// here: `Direction::Dependents` returns edges where `target == id`.
    fn neighbors(&self, id: &SymbolId, dir: Direction) -> Result<Vec<Edge>>;
    /// Nodes whose `name` starts with `prefix`, ASCII case-insensitively
    /// ([`crate::query::name_has_prefix`]) — the candidate source for did-you-mean suggestions
    /// on a symbol-name miss (wicked-estate#358). Rows are ordered by
    /// [`crate::query::name_prefix_order`] BEFORE `limit` applies, so a capped pool is the same
    /// rows on every store. The default scans [`find_symbols`](Self::find_symbols); a store with
    /// a name index overrides it (SQLite: a `lower(name)` range; Postgres: a byte-order range on
    /// the ASCII-folded name, `COLLATE "C"`).
    fn find_symbols_by_name_prefix(&self, prefix: &str, limit: Option<usize>) -> Result<Vec<Node>> {
        let mut out: Vec<Node> = self
            .find_symbols(&SymbolQuery::default())?
            .into_iter()
            .filter(|n| crate::query::name_has_prefix(&n.name, prefix))
            .collect();
        out.sort_by(crate::query::name_prefix_order);
        if let Some(l) = limit {
            out.truncate(l);
        }
        Ok(out)
    }
    /// Bounded traversal (e.g. reverse-reachability for blast-radius). Push this server-side on
    /// backends where `capabilities().server_side_traversal` is true (one round-trip, not BFS).
    fn traverse(&self, start: &SymbolId, spec: &TraversalSpec) -> Result<Subgraph>;
    /// Multi-source bounded traversal: the union of [`traverse`](Self::traverse) over every seed in
    /// `starts`. `depths` gives each reached node its MIN distance from the seed SET; like the
    /// single-seed `traverse`, the seeds are returned in `nodes` but EXCLUDED from `depths` (a seed
    /// would otherwise leak in as a cross-reachable target of another seed). Powers cross-engine
    /// reachability (Lane X `OverlayReader`), where N anchors must be expanded in one shot.
    ///
    /// The default folds per-seed `traverse` — a query count LINEAR in `starts.len()`. A backend
    /// with a set-seeded reachability query (e.g. `SqliteStore`) MUST override this with a single
    /// bounded multi-seed query whose query count is INDEPENDENT of `starts.len()`, returning the
    /// identical (untruncated) subgraph. Conformance pins equality
    /// (`traverse_multi_matches_union_of_traverse`); a SqliteStore unit test pins the query count.
    fn traverse_multi(&self, starts: &[SymbolId], spec: &TraversalSpec) -> Result<Subgraph> {
        let mut nodes: Vec<Node> = Vec::new();
        let mut node_seen: std::collections::HashSet<SymbolId> = std::collections::HashSet::new();
        let mut edges: Vec<Edge> = Vec::new();
        let mut edge_seen: std::collections::HashSet<(String, String, String)> =
            std::collections::HashSet::new();
        let mut depths: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
        let mut acc = Subgraph::default();
        for s in starts {
            let sub = self.traverse(s, spec)?;
            // Fold BOTH incompleteness causes, not just the legacy `truncated` bit — a depth
            // horizon hit on ONE seed makes the union incomplete (wicked-estate#190).
            acc.absorb_truncation(&sub);
            for n in sub.nodes {
                if node_seen.insert(n.symbol.clone()) {
                    nodes.push(n);
                }
            }
            for e in sub.edges {
                if edge_seen.insert(e.dedup_key()) {
                    edges.push(e);
                }
            }
            for (k, v) in sub.depths {
                depths
                    .entry(k)
                    .and_modify(|d| *d = (*d).min(v))
                    .or_insert(v);
            }
        }
        // Seeds excluded from `depths` (generalizes traverse's single-seed exclusion).
        for s in starts {
            depths.remove(&s.0);
        }
        Ok(Subgraph {
            nodes,
            edges,
            depths,
            ..acc
        })
    }
    /// All nodes — for global analytics (PageRank) and export. Local-first scale.
    fn all_nodes(&self) -> Result<Vec<Node>>;
    /// All edges — for global analytics (PageRank) and export.
    fn all_edges(&self) -> Result<Vec<Edge>>;
    /// Unresolved references whose written name matches `name` — i.e. potential MISSING callers of
    /// a symbol with that name. Powers honest blast-radius coverage: never silently claim
    /// "no dependents" when calls to that name went unresolved. Rows are per unresolved
    /// reference (per site), defined once in `docs/ENGINE-CONTRACT.md` §2.1.
    fn unresolved_refs_for_name(&self, name: &str) -> Result<Vec<UnresolvedRef>>;
    /// Counts unresolved references (per site, ENGINE-CONTRACT §2.1) whose referencing symbol
    /// ([`UnresolvedRef::from`]) is in `from`. Duplicate ids must not double-count; implementing
    /// stores return `Some(0)` for an empty slice.
    ///
    /// `None` means this store cannot answer and callers must treat the count as unknown, never
    /// as zero. Path uses this to decide whether an absence is proven, so the default fails closed
    /// while keeping outside implementors compiling.
    fn count_unresolved_refs_from(&self, from: &[SymbolId]) -> Result<Option<u64>> {
        let _ = from;
        Ok(None)
    }
    /// The stored content digest for `file`, if indexed (incremental change detection). (Wave 2.6)
    fn file_digest(&self, file: &str) -> Result<Option<String>>;
    /// Every path THIS INDEXER recorded — the authoritative record of what a prior `index_path` run
    /// put in the store, and nothing else.
    ///
    /// The contract is about PROVENANCE, not about which column was written: a path belongs here iff
    /// it reached the store through a file-writing call ([`GraphWrite::set_file_digest`] or
    /// [`GraphWrite::set_file_content`], both indexer-only). It must NEVER appear merely because
    /// some node's `location.file` names it. `SqliteStore` backs this with `SELECT path FROM files`,
    /// whose rows only those two calls create — so content-stored paths are included even while
    /// their `digest` column is still `''`, and that is correct: the indexer wrote them.
    ///
    /// This exists so the incremental delete-sweep has a source of truth it actually owns. The sweep
    /// removes "previously indexed but no longer on disk"; deriving that set from `all_nodes()`
    /// instead answers a different question — "every node in the store" — and those two sets are
    /// equal only in a store nothing else writes to.
    ///
    /// They were not equal in production. A store shared with an orchestrator held its operational
    /// domain objects as nodes with synthetic `location.file` values (`agent_session/<id>`,
    /// `work_unit/<id>`, `validator_vault/<pin>`, `repo_entry/<id>`). Indexing one repo subdirectory
    /// into that store classified all 833 of them as deleted source files and `remove_file`'d every
    /// one — sessions, work units, workflows, the validator vault, the policy set and the repo
    /// registration, in a single transaction, including the run that triggered the index
    /// (FINDING-067). A digest row is only ever written by [`GraphWrite::set_file_digest`] from the
    /// indexer, so scoping the sweep to it cannot reach a node the indexer did not create.
    ///
    /// Order is unspecified. A path here need not still exist on disk — that is precisely what the
    /// caller is testing for.
    fn indexed_files(&self) -> Result<Vec<String>>;
    /// The git blob SHA recorded for `file` (`git hash-object`), if the repo was a git checkout.
    /// Content-addressed file-version id; correlates the graph to git history. (Wave 7 — live brain)
    fn file_git_sha(&self, file: &str) -> Result<Option<String>>;
    /// Repo-wide git provenance captured at index time (HEAD commit / branch / remote / dirty),
    /// if the indexed path was a git repo. (Wave 7 — live brain)
    fn repo_info(&self) -> Result<Option<RepoInfo>>;
    /// The read-only history of edges `file` produced at *prior* versions (newest first), each tagged
    /// with its git blob SHA. NEVER traversed — pure provenance lookup. Empty when history is off or
    /// the file has no superseded versions. (Wave 7 — the brain remembers old connections)
    fn edge_history(&self, file: &str) -> Result<Vec<HistoricalEdge>>;
    /// The stored source text for `file`, if any. (Wave 11.1 content store)
    fn file_content(&self, file: &str) -> Result<Option<String>>;
    /// The call references carrying value-flow facts that `file`'s last extraction produced — a
    /// JSON array of [`UnresolvedRef`], hints included — as recorded by
    /// [`GraphWrite::set_file_call_refs`] (#220). They let an incremental index re-derive the
    /// call-derived `flows_to` edges into a changed callee from an UNCHANGED caller by
    /// re-resolving these refs, instead of re-parsing the caller.
    ///
    /// `None` = not recorded: a store written before 0.23, or a backend that does not persist
    /// them (this default). The indexer then re-extracts the caller, the pre-#220 behaviour, so
    /// the default is always correct, only slower.
    fn file_call_refs(&self, file: &str) -> Result<Option<String>> {
        let _ = file;
        Ok(None)
    }
    /// The source slice for `node` (from its file's stored content + location span). (Wave 11.1)
    fn symbol_source(&self, node: &Node) -> Result<Option<String>>;
    /// Change-log deltas with `seq > cursor`, oldest first — for reactive subscription. A subscriber
    /// passes the last `seq` it saw and resumes from there. Capped per call by the impl. (Wave 7.1)
    fn changes_since(&self, cursor: u64) -> Result<Vec<Change>>;
    /// Semantic annotations for `symbol` (description / matched requirement / validated), if any.
    /// Powers requirement↔functionality linking alongside the structural graph. (Semantic linking)
    fn node_semantics(&self, symbol: &SymbolId) -> Result<Option<NodeSemantics>>;
    /// The semantics of every node homed in one of `files`, as `(file, symbol, semantics)` — only
    /// nodes that carry some. The indexer reads this inside the batch that removes the files and
    /// restores their fields (wicked-estate#438). Stores with concurrent writers serialize this
    /// read with `set_node_semantics` until the batch ends (wicked-estate#463). The default scans
    /// `all_nodes`; stores whose node rows hold the semantic columns override it with one query,
    /// and stores keeping semantics apart walk that map or table (wicked-estate#462). An empty
    /// `files` returns at once.
    fn semantics_in_files(&self, files: &[&str]) -> Result<Vec<(String, SymbolId, NodeSemantics)>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: std::collections::HashSet<&str> = files.iter().copied().collect();
        let mut out = Vec::new();
        for n in self.all_nodes()? {
            if wanted.contains(n.location.file.as_str()) {
                if let Some(s) = self.node_semantics(&n.symbol)? {
                    out.push((n.location.file.clone(), n.symbol.clone(), s));
                }
            }
        }
        Ok(out)
    }
    /// All symbols annotated with `requirement` — answers "which functionality satisfies R?".
    fn find_by_requirement(&self, requirement: &str) -> Result<Vec<Node>>;
    /// All typed key/value annotations on `symbol`, oldest first (by `ts`). An entity may carry
    /// many annotations of the same or different [`type`](Annotation::type); legacy/untyped rows
    /// read back with `type = "note"`. Empty vec (not an error) when the symbol has none / is
    /// absent. This is the seam that lets retrieval/MCP surface annotations from `&dyn GraphRead`.
    fn annotations(&self, symbol: &SymbolId) -> Result<Vec<Annotation>>;
    /// Every `(symbol, annotation)` pair whose annotation `type` equals `ty` — powers "all open
    /// questions" / "every assumption in the repo" without scanning all nodes. `ty` is matched as
    /// an opaque string (known convention OR custom type — identical treatment). Pairs are ordered
    /// by symbol then `ts` for deterministic output.
    fn annotations_by_type(&self, ty: &str) -> Result<Vec<(SymbolId, Annotation)>>;
    /// Every `(symbol, annotation)` pair whose evidence-envelope `last_verified` is **strictly
    /// before** `cutoff` (Unix-seconds) — i.e. the facts a re-verification window deems stale.
    /// Never-verified annotations (`last_verified == 0`) are stale for any positive `cutoff`. This
    /// is the freshness read the evidence envelope adds: "what needs re-verification?" — the store
    /// counterpart of [`Annotation::is_stale_since`]. Pairs are ordered by symbol then `ts` for
    /// deterministic output, parallel to [`Self::annotations_by_type`]. Surfaced to consumers via
    /// the `wicked-estate stale-annotations <cutoff-unix-seconds>` CLI command.
    fn annotations_stale_since(&self, cutoff: i64) -> Result<Vec<(SymbolId, Annotation)>>;
    /// The live symbol's current EPOCH (`symbols.gen`) — a monotonic generation that increments each
    /// time a symbol with the same stable [`SymbolId`] is re-added after its node was deleted
    /// (reuse-after-delete). Returns `Some(gen)` when `id` currently has a live node, `None` when it
    /// has no live node (never indexed, edge-endpoint-only, or removed and not yet re-added). M8 /
    /// DoD-XA4. This is the cross-store seam the about-arm (DEC-X6-SEQ) stamps/validates xedge
    /// endpoints against, so a stale cross-store edge can fail-closed instead of resolving to a
    /// live-WRONG node that merely happens to reuse the same id. A first-ever node — including one for
    /// a symbol that previously existed ONLY as an edge endpoint / unresolved-ref — has epoch 0; the
    /// FIRST delete-then-re-add yields `Some(g)` with `g >= 1`. The bump fires in the store's shared
    /// node-upsert seam (covering both the FTS and skip-FTS reindex paths), NEVER in symbol interning.
    fn symbol_epoch(&self, id: &SymbolId) -> Result<Option<u64>>;
    /// The authoritative support rows behind the public edge `(source, target, kind)`, every owner,
    /// ordered by `(owner.producer, owner.snapshot, fact_id)` (byte order). Empty when the key has no support
    /// (including a plain base-plane edge). This — not the bounded `flow_support` sample on the
    /// projected edge — is support identity. Contract: [`crate::support`] and
    /// `docs/ENGINE-CONTRACT.md` §3.4. (TS-S2A)
    fn edge_supports(
        &self,
        source: &SymbolId,
        target: &SymbolId,
        kind: &EdgeKind,
    ) -> Result<Vec<EdgeSupport>>;
    /// The last generation applied for `owner`, or `None` if it never replaced anything. Kept after
    /// an empty replacement, so a stale replay stays rejected. (TS-S2A)
    fn support_generation(&self, owner: &SupportOwner) -> Result<Option<u64>>;
    /// Every owner that ever replaced support, with its last generation, ordered by
    /// `(producer, snapshot)` (byte order). Includes owners whose set is now empty. This is how an
    /// operator finds what to retract (CLI `wicked-estate supports owners`). (TS-S2A)
    fn support_owners(&self) -> Result<Vec<SupportOwnerState>>;
    fn stats(&self) -> Result<GraphStats>;
}

/// Write side of the graph — held by the indexer; typically a single writer. `begin_batch`/
/// `commit_batch` map to a transaction; remote backends should **bulk-batch** upserts to amortize
/// round-trips and stay idempotent under retry (see ADR-003).
pub trait GraphWrite {
    fn begin_batch(&mut self) -> Result<()>;
    fn commit_batch(&mut self) -> Result<()>;
    fn upsert_nodes(&mut self, nodes: &[Node]) -> Result<()>;
    /// Upsert edges; on a `dedup_key` collision the higher-confidence edge wins.
    ///
    /// On a key that has support (TS-S2A), the incoming edge is applied by the same rule to the
    /// key's kept-aside *base contribution*, and the public edge is re-projected from base +
    /// support — a base write never erases a producer's support. See [`crate::support`].
    fn upsert_edges(&mut self, edges: &[Edge]) -> Result<()>;
    /// Persist references the resolver could NOT bind (one row per unresolved reference —
    /// `docs/ENGINE-CONTRACT.md` §2.1). Keeping them is what lets blast-radius report its
    /// coverage instead of silently under-reporting (the soundness contract).
    fn upsert_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> Result<()>;
    /// Log ONE symbol-name miss — a name-addressed query that resolved to no symbol
    /// (wicked-estate#358): `query` as given, `searched_at` epoch millis, the MCP session id when
    /// there is one. The log is how an operator finds naming gaps (`wicked-estate misses`).
    ///
    /// Best-effort by contract: a store with no miss log keeps this default no-op, and a store
    /// opened read-only writes nothing and returns `Ok`. Callers must never fail a query on it.
    fn record_search_miss(
        &mut self,
        _query: &str,
        _searched_at: i64,
        _session_id: Option<&str>,
    ) -> Result<()> {
        Ok(())
    }
    /// Remove `file`'s contributions (its nodes, edges, unresolved refs) — used by incremental
    /// re-indexing to replace a changed file's contributions atomically. (Wave 2.6)
    ///
    /// **Multi-file symbols (M4 / Option A — wicked-estate#152):** "contributions" is literal.
    /// One logical symbol may be contributed by MORE THAN ONE file (a C/C++ `.h` prototype and
    /// its `.cpp` out-of-line definition mint ONE [`SymbolId`]); stores record every
    /// `(symbol, file)` contribution on upsert and derive the node's primary
    /// `location`/`kind`/record from the PREFERRED contribution — definition
    /// ([`Node::is_declaration`] false) before declaration, lexicographic file tiebreak — never
    /// last-write-wins. `remove_file` deletes the removed file's CONTRIBUTION rows; a node with
    /// surviving contributions is RE-HOMED wholesale to the new preferred record (its edges, keyed
    /// by symbol id, are untouched — zero id churn), and only a node losing its LAST contribution
    /// is deleted. Contributions retire ONLY through `remove_file` — the incremental indexer
    /// removes a changed file before re-upserting it, which is what retires a symbol a file
    /// stopped contributing. Pinned by the conformance kit's `multi_file_contribution_suite`.
    ///
    /// Exception (incr-integrity lane): a [`NodeKind::Import`](crate::node::NodeKind::Import)
    /// node located in `file` with NO surviving contribution is still KEPT when
    /// at least one *survivor* edge still targets it — an edge whose file is neither `''` nor
    /// `file` and whose source node does not live in `file`. Import nodes are keyed by module
    /// SPECIFIER (shared by every importer of the same spec); deleting the shared node when one
    /// importer goes away would strand every other importer's `File→Import` edge. A kept node is
    /// re-homed (both its `file` column and its `location`) to the deterministic MIN(file) over
    /// its survivor edges, so removing the LAST importer deletes it through the normal path.
    /// (In a fully-indexed store every importer's extraction contributes the shared Import node,
    /// so the contribution mechanism usually re-homes it first; this edge-based keep covers
    /// nodes written outside file extraction.) Pinned by the conformance kit's shared-Import cases.
    ///
    /// A deleted node's semantics are removed with it; a kept node retains its semantics.
    ///
    /// Support facts (TS-S2A) are producer-owned and are never deleted here: a supported edge this
    /// call removes is re-projected from its surviving support, and a supported key's base
    /// contribution is retired by exactly the predicate applied to edges. See [`crate::support`].
    fn remove_file(&mut self, file: &str) -> Result<()>;
    /// Record a content digest for `file` (incremental change detection — fast xxh3). (Wave 2.6)
    fn set_file_digest(&mut self, file: &str, digest: &str) -> Result<()>;
    /// Record repo-wide git provenance for this graph (overwrites the single `meta` row). (Wave 7)
    fn set_repo_info(&mut self, info: &RepoInfo) -> Result<()>;
    /// Store a file's source text (the content store — lets retrieval return real code). (Wave 11.1)
    fn set_file_content(&mut self, file: &str, text: &str) -> Result<()>;
    /// Record the value-flow call references `file`'s extraction produced (a JSON array of
    /// [`UnresolvedRef`]; `[]` records "none"), read back by [`GraphRead::file_call_refs`].
    /// Owned by `file`: [`GraphWrite::remove_file`] deletes the record. The default records
    /// nothing, which keeps the indexer on its re-extract path for this store (#220).
    fn set_file_call_refs(&mut self, file: &str, refs_json: &str) -> Result<()> {
        let _ = (file, refs_json);
        Ok(())
    }
    /// Delete edges whose `source` or `target` is no longer a node (orphans left by incremental
    /// removal of a file's symbols). Returns the count pruned. Keeps blast-radius from over-reporting.
    ///
    /// A supported edge (TS-S2A) is not pruned: its base contribution is dropped and it is
    /// re-projected from its support, which only its owner may retract. The count excludes it.
    fn prune_dangling_edges(&mut self) -> Result<usize>;
    /// Append a delta to the change log (file granularity — one entry per changed/removed file, not
    /// per node/edge, so the log never explodes during bulk indexing). Powers reactive subscription
    /// via [`GraphRead::changes_since`]. (Wave 7.1)
    fn log_change(&mut self, op: ChangeOp, target: &str) -> Result<()>;
    /// Set semantic annotations on node `symbol` (links code → requirements). PARTIAL update: each
    /// `Some(..)` writes that column, `None` leaves it unchanged. No-op if the symbol is absent.
    /// (Semantic linking — `description` / `requirement` / `requirement_validated`.)
    ///
    /// `validation` is a [`ValidationClaim`], not a bare `bool`: asserting that a requirement is
    /// satisfied requires naming who asserts it. The store stamps the time. A caller that cannot
    /// name an actor has no business marking a requirement validated — see the type's docs and
    /// wicked-core#131.
    ///
    /// Stores with concurrent writers wait for any batch holding a `semantics_in_files` snapshot
    /// to end before applying this update, so it lands after the restore (wicked-estate#463).
    fn set_node_semantics(
        &mut self,
        symbol: &SymbolId,
        description: Option<&str>,
        requirement: Option<&str>,
        validation: Option<&ValidationClaim>,
    ) -> Result<()>;
    /// True only when [`restore_node_semantics`](Self::restore_node_semantics) restores all five
    /// semantic fields as supplied, subject to the store-boundary redaction backstop. The default
    /// is `false`: the indexer reports unsupported restoration and lost fields instead of calling
    /// restore on such a store.
    fn can_restore_node_semantics(&self) -> bool {
        false
    }
    /// Write back a [`NodeSemantics`] snapshot taken before a `remove_file`. The claim is kept as
    /// it was — the original `requirement_validated` / `requirement_validated_by` /
    /// `requirement_validated_at`, nothing re-stamped — while `description` and `requirement` pass
    /// through the SAME store-boundary redaction backstop
    /// [`set_node_semantics`](Self::set_node_semantics) applies, so a credential that reached the
    /// snapshot is still masked on the way back in. Only the indexer's re-extraction path calls
    /// this (wicked-estate#438); a new claim goes through `set_node_semantics`. No-op if the symbol
    /// is absent. An empty record (`NodeSemantics::default()`) stores nothing and clears any
    /// existing semantics for the node.
    ///
    /// The default returns [`Error::Invalid`](crate::Error::Invalid) and writes nothing. Stores
    /// implementing restoration must also return `true` from
    /// [`can_restore_node_semantics`](Self::can_restore_node_semantics); when it is `false`, the
    /// indexer reports unsupported restoration and lost fields instead of calling this method.
    fn restore_node_semantics(
        &mut self,
        _symbol: &SymbolId,
        _semantics: &NodeSemantics,
    ) -> Result<()> {
        Err(crate::Error::Invalid(
            "this store cannot restore semantic fields".into(),
        ))
    }
    /// Attach a typed annotation to `symbol`. A bare INSERT, NOT an upsert — so the same symbol can
    /// carry MANY annotations (same or different `type`/`key`). No-op if the symbol is absent (not
    /// indexed). The store stamps `ts` when `annotation.ts == 0`. Stable `SymbolId` keying (ADR-002):
    /// annotations follow renames because they key on the symbol id, never line/content.
    fn annotate(&mut self, symbol: &SymbolId, annotation: Annotation) -> Result<()>;
    /// Delete annotations on `symbol` matching `key`, optionally scoped to a `type`. When `ty` is
    /// `Some(t)`, only rows with that exact `type` AND `key` are removed; when `None`, ALL rows for
    /// `key` are removed regardless of type. Returns the number of rows deleted. (Scoping by type is
    /// what makes the staleness rewrite of a derived `community` annotation safe — see the design.)
    fn delete_annotations(
        &mut self,
        symbol: &SymbolId,
        ty: Option<&str>,
        key: &str,
    ) -> Result<usize>;
    /// Make `facts` the **complete** support set of `owner` at `generation`, atomically, and
    /// re-project every public edge whose support changed (TS-S2A — [`crate::support`],
    /// `docs/ENGINE-CONTRACT.md` §3.4).
    ///
    /// Facts the owner held and does not re-assert are retracted; an empty `facts` retracts them
    /// all. Other owners' facts and the base plane are never touched. Generation rules: a higher
    /// generation applies; the same generation with the same fact set is an idempotent replay
    /// (nothing written, `replayed: true`); the same generation with a different set, or a lower
    /// one, is `Error::Invalid` and writes nothing. All-or-nothing on every backend, inside or
    /// outside an open batch. Implementations validate with [`crate::support::normalize_facts`]
    /// and decide with [`crate::support::plan_replacement`], so the rules cannot drift per store.
    fn replace_edge_supports(
        &mut self,
        owner: &SupportOwner,
        generation: u64,
        facts: &[SupportFact],
    ) -> Result<SupportReplacement>;
}

/// Convenience supertrait for the common case where one object both reads and writes (the
/// embedded local store). Auto-implemented for any `GraphRead + GraphWrite + Send`. The default
/// impl is SQLite (the design notes); the trait keeps the engine storage-agnostic so SurrealDB
/// can be benched (W1.5) and an external DB (Postgres / server) added (ADR-003) **without touching
/// extractors, resolvers, rankers, or tools**.
pub trait GraphStore: GraphRead + GraphWrite + Send {}
impl<T: GraphRead + GraphWrite + Send> GraphStore for T {}

/// Async serving contract — implemented by connection pools and natively-async backends.
///
/// `with_read` hands the caller a `&dyn GraphRead` drawn from the pool (or constructed on the
/// fly for natively-async backends via `block_in_place`). The sync retrieval tools are unchanged;
/// only the connection-acquisition is async.
///
/// # Implementing for a new backend
/// - **Pool over a sync store** (e.g. SQLite): check out a connection, run `f` in
///   `spawn_blocking`, return the result.
/// - **Natively async store** (e.g. Postgres): implement a thin `GraphRead` adapter that wraps
///   the async client with `block_in_place`, pass it to `f`.
#[async_trait::async_trait]
pub trait AsyncGraphStore: Send + Sync {
    async fn with_read<F, T>(&self, f: F) -> Result<T>
    where
        F: for<'a> FnOnce(&'a dyn GraphRead) -> Result<T> + Send + 'static,
        T: Send + 'static;

    /// Inline sibling of [`with_read`](Self::with_read) for callers ALREADY on a blocking-pool
    /// thread (e.g. Lane X's cross-engine `OverlayReader`, itself running inside `spawn_blocking`).
    /// Checks out a connection (`get().await` — the only await) and runs `f` on the CURRENT thread
    /// WITHOUT re-entering `spawn_blocking`, so net blocking-pool occupancy per call is 1, not `1+k`
    /// — this is what avoids the nested-`spawn_blocking` starvation deadlock when N overlay recalls
    /// run concurrently (DoD-XA1b).
    ///
    /// PRECONDITION: the caller must be in a context where running `f` synchronously is acceptable
    /// (a blocking thread). On a normal async worker this blocks the runtime — use
    /// [`with_read`](Self::with_read) there instead.
    async fn with_read_inline<F, T>(&self, f: F) -> Result<T>
    where
        F: for<'a> FnOnce(&'a dyn GraphRead) -> Result<T> + Send + 'static,
        T: Send + 'static;
}

/// Assigns importance scores over the graph — personalized PageRank seeded by `seeds`
/// (100× weight on seeds; Aider repo-map pattern). Powers context ranking (Wave 4.1).
pub trait Ranker: Send + Sync {
    fn rank(&self, store: &dyn GraphRead, seeds: &[SymbolId]) -> Result<HashMap<SymbolId, f32>>;
}

/// The agent-facing query surface. The 3-tool API (`SearchEntity` / `TraverseGraph` /
/// `RetrieveEntity`) and `blast_radius` are each a `RetrievalTool` (Wave 4.3).
pub trait RetrievalTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn invoke(&self, store: &dyn GraphRead, request: &serde_json::Value)
    -> Result<RetrievalResult>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MinimalWriter {
        semantic_writes: usize,
    }

    impl GraphWrite for MinimalWriter {
        fn begin_batch(&mut self) -> Result<()> {
            Ok(())
        }

        fn commit_batch(&mut self) -> Result<()> {
            Ok(())
        }

        fn upsert_nodes(&mut self, _nodes: &[Node]) -> Result<()> {
            Ok(())
        }

        fn upsert_edges(&mut self, _edges: &[Edge]) -> Result<()> {
            Ok(())
        }

        fn upsert_unresolved_refs(&mut self, _refs: &[UnresolvedRef]) -> Result<()> {
            Ok(())
        }

        fn remove_file(&mut self, _file: &str) -> Result<()> {
            Ok(())
        }

        fn set_file_digest(&mut self, _file: &str, _digest: &str) -> Result<()> {
            Ok(())
        }

        fn set_repo_info(&mut self, _info: &RepoInfo) -> Result<()> {
            Ok(())
        }

        fn set_file_content(&mut self, _file: &str, _text: &str) -> Result<()> {
            Ok(())
        }

        fn prune_dangling_edges(&mut self) -> Result<usize> {
            Ok(0)
        }

        fn log_change(&mut self, _op: ChangeOp, _target: &str) -> Result<()> {
            Ok(())
        }

        fn set_node_semantics(
            &mut self,
            _symbol: &SymbolId,
            _description: Option<&str>,
            _requirement: Option<&str>,
            _validation: Option<&ValidationClaim>,
        ) -> Result<()> {
            self.semantic_writes += 1;
            Ok(())
        }

        fn annotate(&mut self, _symbol: &SymbolId, _annotation: Annotation) -> Result<()> {
            Ok(())
        }

        fn delete_annotations(
            &mut self,
            _symbol: &SymbolId,
            _ty: Option<&str>,
            _key: &str,
        ) -> Result<usize> {
            Ok(0)
        }

        fn replace_edge_supports(
            &mut self,
            _owner: &SupportOwner,
            _generation: u64,
            _facts: &[SupportFact],
        ) -> Result<SupportReplacement> {
            Err(crate::Error::Invalid("unused test operation".into()))
        }
    }

    /// #460: a downstream writer can omit restoration and gets an error without fallback writes.
    #[test]
    fn graph_write_defaults_reject_semantic_restore_without_writes() {
        let mut writer = MinimalWriter::default();
        let symbol = SymbolId("external:pay".into());
        let semantics = NodeSemantics {
            description: Some("pays".into()),
            requirement: Some("REQ-460".into()),
            requirement_validated: true,
            requirement_validated_by: Some("alice".into()),
            requirement_validated_at: Some(1_000_000_000),
        };

        assert!(!writer.can_restore_node_semantics());
        assert!(matches!(
            writer.restore_node_semantics(&symbol, &semantics),
            Err(crate::Error::Invalid(_))
        ));
        assert_eq!(
            writer.semantic_writes, 0,
            "no partial-update fallback writes"
        );
    }
}
