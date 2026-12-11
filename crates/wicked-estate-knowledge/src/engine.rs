//! `KnowledgeEngine` — the 3rd engine's storage + recall, mirroring the memory topology VERBATIM
//! (D2.1, the OQ-B1 resolution): **own file, own `nodes_fts`, single writer**. Because the store is a
//! separate `SqliteStore`, FTS dilution and multi-writer `SQLITE_BUSY` are *structurally impossible*
//! (B3 / B-BLOCK-1/2) — not policed, just unreachable.
//!
//! Knowledge nodes ride estate `Node{kind = Other("kdoc"|"ksection"|"kchunk"|"kconcept")}` with their
//! fields in `metadata` (D1.1 — the `Other("memory")` precedent, G5); stable identity is
//! `Symbol::synthetic(class, uuid-v7)`. Recall **REUSES** the `wicked-memory-core` pipeline
//! (`rrf_fuse` + `budget_pack` + `Candidate`) over this store's FTS + vector — there is **no second
//! `recall_impl`** (R3): the fusion/budget math lives once, in `-core`.

use uuid::Uuid;
use wicked_estate_core::{
    Confidence, Direction, Edge, EdgeKind, Language, Location, Node, NodeKind, ResolutionTier,
    Result, Scope, Span, Symbol, SymbolId, SymbolQuery,
};
use wicked_estate_memory_core::{Candidate, Tier, budget_pack, rrf_fuse};
use wicked_estate_overlay::XedgeWrite;
use wicked_estate_retrieve::{Embedder, HashEmbedder};
use wicked_estate_store::{DomainStore, SqliteStore};

use crate::plane::{Visible, effective_deps, is_untrusted, scope_deps};

/// The four knowledge node classes (D1.1). Ride `NodeKind::Other("k*")` so estate stores them
/// generically and they NEVER collide with code (`function`/`class`/…) or memory (`Other("memory")`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KClass {
    /// A whole ingested document.
    Doc,
    /// A section within a document.
    Section,
    /// A retrievable chunk (the unit recall returns).
    Chunk,
    /// A distilled concept (the relation-typing pass's node).
    Concept,
}

impl KClass {
    pub fn as_kind(self) -> &'static str {
        match self {
            KClass::Doc => "kdoc",
            KClass::Section => "ksection",
            KClass::Chunk => "kchunk",
            KClass::Concept => "kconcept",
        }
    }
    /// The class name the tools take and recall reports (`doc|section|chunk|concept`).
    pub fn as_class(self) -> &'static str {
        match self {
            KClass::Doc => "doc",
            KClass::Section => "section",
            KClass::Chunk => "chunk",
            KClass::Concept => "concept",
        }
    }
    pub fn from_kind(k: &str) -> Option<Self> {
        match k {
            "kdoc" => Some(KClass::Doc),
            "ksection" => Some(KClass::Section),
            "kchunk" => Some(KClass::Chunk),
            "kconcept" => Some(KClass::Concept),
            _ => None,
        }
    }
    /// Is `kind` one of the knowledge classes? (the kind-guard predicate, shared with `forget`).
    pub fn is_knowledge_kind(k: &str) -> bool {
        Self::from_kind(k).is_some()
    }
}

/// The exact knowledge item, citation source, or scope subtree to erase.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ForgetTarget {
    /// A node uuid or full estate SymbolId string.
    Id(String),
    /// Exact `source` metadata match, including file citations and URLs.
    Source(String),
    /// A whole-segment scope subtree; the empty prefix selects all scopes.
    ScopePrefix(String),
}

/// Hard-deletion counts; live-source structure is managed only by `knowledge.replace_source`.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[non_exhaustive]
pub struct ForgetReport {
    /// Knowledge nodes removed, including a document's derived chunks.
    pub forgotten: usize,
    /// Matched live-source nodes preserved for `knowledge.replace_source`.
    pub skipped_live_source: usize,
}

/// Is this node live-source structure, i.e. exactly what `knowledge.replace_source` owns and
/// tombstones: a doc or section under a `source:<id>` scope (source.rs `replace_source_in_batch`)?
/// `knowledge.forget` never deletes it; the source's next generation does.
fn is_live_source_structure(kn: &KNode) -> bool {
    matches!(kn.class, KClass::Doc | KClass::Section)
        && Scope::parse(&kn.scope)
            .0
            .first()
            .is_some_and(|seg| seg.kind == crate::plane::SOURCE_KIND)
}

/// Knowledge metadata keys (the opaque ExtensionData slot — estate-core never reads these).
pub mod meta_keys {
    pub const KCLASS: &str = "kclass";
    pub const CONTENT: &str = "content";
    pub const SCOPE: &str = "scope";
    pub const SOURCE: &str = "source";
    pub const CREATED_AT: &str = "created_at";
    /// Dedup: the loser's source/id appended here on collapse-but-surface (D4.1).
    pub const ALSO_FOUND_IN: &str = "also_found_in";
    /// Dedup: the canonical node carries `canonical = true`.
    pub const CANONICAL: &str = "canonical";
    /// DES-KNOWLEDGE-DATA-001 §4.3: the sources and repos (`source:<id>` / `repo:<id>`) a node was
    /// derived from. A JSON array; absent = none. See [`crate::plane`]. (A `project:<id>` dep is
    /// carried only by link edges, never stored on a node.)
    pub const DEPS: &str = "deps";
    /// `true` when the node's text came from a source the person does not control (catalog
    /// comments, vendor descriptions): consumers fence it as data, never instructions.
    pub const UNTRUSTED: &str = "untrusted";
}

/// A knowledge node before it is written as an estate `Node`.
#[derive(Debug, Clone)]
pub struct KNode {
    pub id: String,
    pub class: KClass,
    pub content: String,
    pub scope: String,
    pub source: String,
    pub created_at: i64,
}

impl KNode {
    /// New knowledge node with a fresh uuid-v7 identity.
    pub fn new(
        class: KClass,
        content: impl Into<String>,
        scope: impl Into<String>,
        source: impl Into<String>,
        now: i64,
    ) -> Self {
        Self {
            id: Uuid::now_v7().to_string(),
            class,
            content: content.into(),
            scope: scope.into(),
            source: source.into(),
            created_at: now,
        }
    }

    /// Stable estate symbol id (`Synthetic{scheme:<class>, id:<uuid-v7>}`).
    pub fn symbol(&self) -> SymbolId {
        Symbol::synthetic(self.class.as_kind(), self.id.clone()).id()
    }

    /// Materialize as an estate `Node` (kind `Other("k*")`, fields in `metadata`).
    ///
    /// The scope is stamped TWICE: canonically on `Node.scope` (so the store-side
    /// `SymbolQuery::scope_prefix` predicate — pushed into FTS candidate retrieval BEFORE any
    /// `limit`, multi-tenant isolation — can see it) and verbatim in `metadata` (the wire field
    /// [`KNode::from_node`] hydrates). Nodes written before scope stamping (≤ 0.15) carry scope
    /// only in metadata; see [`KnowledgeEngine::recall`] for how they behave under a scoped recall.
    pub fn to_node(&self) -> Node {
        let mut node = Node::new(
            self.symbol(),
            NodeKind::Other(self.class.as_kind().to_string()),
            self.content.clone(),
            Language::new("knowledge"),
            Location::new("knowledge", Span::ZERO),
        )
        .with_scope(Scope::parse(&self.scope));
        let m = &mut node.metadata;
        m.insert(meta_keys::KCLASS.into(), self.class.as_kind().into());
        m.insert(meta_keys::CONTENT.into(), self.content.clone().into());
        m.insert(meta_keys::SCOPE.into(), self.scope.clone().into());
        m.insert(meta_keys::SOURCE.into(), self.source.clone().into());
        m.insert(meta_keys::CREATED_AT.into(), self.created_at.into());
        wicked_estate_core::redact::redact_text_node(&node).unwrap_or(node)
    }

    /// Reconstruct from an estate `Node` written by [`KNode::to_node`]. `None` if not a knowledge node.
    pub fn from_node(node: &Node) -> Option<KNode> {
        let redacted = wicked_estate_core::redact::redact_text_node(node);
        let node = redacted.as_ref().unwrap_or(node);
        let NodeKind::Other(k) = &node.kind else {
            return None;
        };
        let class = KClass::from_kind(k)?;
        let m = &node.metadata;
        let s = |key: &str| m.get(key).and_then(|v| v.as_str()).map(|s| s.to_string());
        let id = node
            .symbol
            .as_str()
            .rsplit(' ')
            .next()
            .unwrap_or("")
            .trim_end_matches(':')
            .to_string();
        Some(KNode {
            id,
            class,
            content: s(meta_keys::CONTENT).unwrap_or_else(|| node.name.clone()),
            scope: s(meta_keys::SCOPE).unwrap_or_default(),
            source: s(meta_keys::SOURCE).unwrap_or_default(),
            created_at: m
                .get(meta_keys::CREATED_AT)
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
        })
    }
}

/// A recalled knowledge slice.
#[derive(Debug, Clone)]
pub struct KRecalled {
    pub id: SymbolId,
    pub content: String,
    pub score: f64,
    pub source: String,
}

/// A recalled knowledge slice with its place in the knowledge plane (DES-KNOWLEDGE-DATA-001 §4.3):
/// what [`KnowledgeEngine::recall_visible`] returns.
#[derive(Debug, Clone)]
pub struct KHit {
    pub id: SymbolId,
    pub content: String,
    pub score: f64,
    pub source: String,
    pub class: KClass,
    /// The node's own scope (verbatim, as written).
    pub scope: String,
    /// The node's effective dependency set (§4.3), every one of which the caller's `visible` held.
    pub deps: Vec<String>,
    /// Text from a source the person does not control: fence it as data.
    pub untrusted: bool,
}

/// One recall-miss sidecar row (T-B-MISSLOG seeds this; the foundation scaffolds the shape).
#[derive(Debug, Clone)]
pub struct RecallMiss {
    pub query: String,
    pub scope: String,
    pub ts: i64,
    pub result_count: usize,
    pub top_score: f64,
}

/// Knowledge scope-subtree predicate (arch-R5): the estate-wide segment-aware
/// `Scope::path_in_prefix` (`""` = everything, `"wiki:architecture"` = that scope + descendants,
/// mid-segment prefixes match nothing), EXTENDED with one knowledge-side form — a prefix ending in
/// `:` is a **kind wildcard**: `"wiki:"` matches every scope whose segment at that position
/// carries the `wiki` kind (`wiki:architecture`, `wiki:event-grammar`, …). Memory's predicate has
/// no such form (a partial segment matches nothing there); the extension is what lets one recall
/// span every `wiki:<area>` subtree, per the wiki scoping convention.
fn scope_in_prefix(scope: &str, prefix: &str) -> bool {
    let canonical = Scope::parse(scope);
    if prefix.ends_with(':') {
        // Kind wildcard: compare against the canonical rendering — the colon bounds the kind, so
        // "wiki:" cannot match a "wikix:…" scope, and "org:acme/unit:" scopes to acme's units.
        return canonical.as_path().starts_with(prefix);
    }
    canonical.path_in_prefix(prefix)
}

/// A test's hook into a `neighbors` walk (see `KnowledgeEngine::walk_hook`).
#[cfg(test)]
pub(crate) type WalkHook = Box<dyn FnMut(&str)>;

/// The knowledge engine: its OWN single-writer store (own file → own FTS, DEC-1), on any
/// [`DomainStore`] backend.
pub struct KnowledgeEngine {
    pub(crate) store: Box<dyn DomainStore>,
    embedder: Box<dyn Embedder>,
    /// RRF over-fetch per retriever.
    k: usize,
    /// recall floor: a recall whose top score is below this logs a miss (default 0 = log empties only).
    recall_floor: f64,
    /// in-process recall-miss log (the `memext` sidecar pattern; persisted form lands at T-B-MISSLOG).
    misses: Vec<RecallMiss>,
    pub(crate) xedge: Option<std::sync::Arc<dyn XedgeWrite>>,
    /// This engine's latest approval attempt per proposal id (DES-KNOWLEDGE-DATA-001 §10.1): its
    /// own failure path rolls back exactly that attempt and no other process's.
    pub(crate) attempts: std::collections::HashMap<String, String>,
    /// After a failed link-cleanup pass, writes skip the queue until then (#744), so a failing
    /// overlay does not cost every later write an overlay timeout under the writer lock.
    pub(crate) unlink_retry_after: Option<std::time::Instant>,
    /// Test failpoint: `replace_source` writes this many more nodes, then fails (proves a failed
    /// generation writes and tombstones nothing).
    #[cfg(test)]
    pub(crate) fail_replace_after: Option<usize>,
    /// Test failpoint: `replace_source` fails after its tombstones, before its manifest.
    #[cfg(test)]
    pub(crate) fail_replace_before_manifest: bool,
    /// Test failpoint: an approval stops after its journal and edges, before its node (a crash).
    #[cfg(test)]
    pub(crate) fail_apply_before_node: bool,
    /// Test failpoint: a linked `replace_source` stops after writing its new link rows, before
    /// the knowledge generation commits (a crash before the flip; DES-PM-001 §3.4).
    #[cfg(test)]
    pub(crate) fail_links_before_flip: bool,
    /// Test failpoint: a linked `replace_source` stops after the flip, before it deletes the old
    /// generation's link rows (a crash after the flip).
    #[cfg(test)]
    pub(crate) fail_links_after_flip: bool,
    /// Test failpoint: the cleanup after the flip fails (the generation stays committed).
    #[cfg(test)]
    pub(crate) fail_links_cleanup: bool,
    /// Test failpoint: `ingest_replacing` fails after its forget step, before it writes the new
    /// document (#744: the old document and its links must survive).
    #[cfg(test)]
    pub(crate) fail_ingest_after_forget: bool,
    /// Test failpoint: a removal stops right after its knowledge write commits, before its link
    /// cleanup (a crash there; the cleanup stays queued).
    #[cfg(test)]
    pub(crate) stop_after_removal_commit: bool,
    /// Test failpoint: writes skip the queued link cleanups (a write whose cleanup failed and
    /// went ahead).
    #[cfg(test)]
    pub(crate) skip_pre_write_cleanup: bool,
    /// Test hook: called inside the link cleanup after a removal, under the writer lock, between
    /// its absence check and its deletes (a test races another writer there).
    #[cfg(test)]
    pub(crate) unlink_hook: Option<Box<dyn FnOnce()>>,
    /// Test hook: called at named points of a `neighbors` walk (a test commits from another
    /// connection there, to make a read/flip interleaving deterministic).
    #[cfg(test)]
    pub(crate) walk_hook: std::cell::RefCell<Option<WalkHook>>,
}

fn default_embedder() -> Box<dyn Embedder> {
    #[cfg(feature = "semantic-bge")]
    {
        if let Ok(e) = wicked_estate_retrieve::FastEmbedder::new() {
            return Box::new(e);
        }
    }
    #[cfg(all(feature = "semantic", not(feature = "semantic-bge")))]
    {
        if let Ok(e) = wicked_estate_retrieve::Model2VecEmbedder::new() {
            return Box::new(e);
        }
    }
    Box::new(HashEmbedder::new(256))
}

/// A knowledge node with its vector, embedded before the writer lock is taken.
type Embedded = (KNode, Vec<f32>);

/// The writer name knowledge's write transactions serialize under
/// ([`DomainStore::begin_serialized_write`]).
const KNOWLEDGE_WRITER: &str = "knowledge";

/// The node kind of a queued link cleanup (#744): one row per knowledge node a write removed
/// whose cross-store links still have to go. Never a knowledge kind, so never read as knowledge.
pub const UNLINK_QUEUE_KIND: &str = "kunlink";

/// The most queued link cleanups one pass runs (#744). A pass holds the knowledge writer lock
/// for at most this many absence checks, then three overlay deletes whatever its size (each
/// plain-edge engine label, then the typed edges), and stops at the first that fails.
pub(crate) const UNLINK_PASS_CAP: usize = 256;

/// After a failed pass, this engine's writes skip the queue for this long.
pub(crate) const UNLINK_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);

/// The symbol of `id`'s queued link cleanup: derived from the id, so queuing an id twice leaves
/// one row.
pub(crate) fn unlink_symbol(id: &SymbolId) -> SymbolId {
    Symbol::synthetic(UNLINK_QUEUE_KIND, id.as_str()).id()
}

/// The queued link cleanup of `id`. Its name is the id in hex: redaction can rewrite a node's
/// name (`redact_text_node`, and `redact-store` on an older store), never a hex string.
pub(crate) fn unlink_entry(id: &SymbolId) -> Node {
    let hex: String = id.as_str().bytes().map(|b| format!("{b:02x}")).collect();
    Node::new(
        unlink_symbol(id),
        NodeKind::Other(UNLINK_QUEUE_KIND.into()),
        hex,
        Language::new("knowledge"),
        Location::new("knowledge", Span::ZERO),
    )
}

/// The id a queued cleanup is for; `None` when its name does not decode to the id its symbol
/// derives from (there is then nothing it can clean).
fn unlink_target(entry: &Node) -> Option<SymbolId> {
    let hex = entry.name.as_bytes();
    if hex.len() % 2 != 0 {
        return None;
    }
    let bytes = hex
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let id = SymbolId(String::from_utf8(bytes).ok()?);
    (unlink_symbol(&id) == entry.symbol).then_some(id)
}

/// The queued link cleanups (at most `limit`).
fn unlink_queue(limit: Option<usize>) -> SymbolQuery {
    SymbolQuery {
        kinds: vec![NodeKind::Other(UNLINK_QUEUE_KIND.into())],
        limit,
        ..SymbolQuery::default()
    }
}

/// A link cleanup that failed after its knowledge write committed: the error says the write
/// stands (`what` names what it wrote) and what is left.
fn committed_but(what: &str, cleanup: String) -> wicked_estate_core::Error {
    wicked_estate_core::Error::Storage(format!(
        "the knowledge write committed{what}, but {cleanup}"
    ))
}

impl KnowledgeEngine {
    /// Run one knowledge write transaction serialized against every other knowledge writer of
    /// the store, in any process (C6): the store's writer lock is taken before `f` reads
    /// anything, then the write commits, or rolls back on any error. `f` may open the batch
    /// itself (a SQLite batch is `BEGIN IMMEDIATE`, the lock SQLite serializes writers with); on
    /// Postgres the batch is already open, holding an advisory lock, and `f`'s `begin_batch`
    /// joins it. `f` must not start another serialized write. Link cleanups an earlier write
    /// left queued run first ([`Self::unlink_queued_before_write`]).
    pub(crate) fn serialized<T, E>(
        &mut self,
        f: impl FnOnce(&mut Self) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<wicked_estate_core::Error> + std::fmt::Display,
    {
        self.unlink_queued_before_write();
        self.serialized_now(f)
    }

    /// [`Self::serialized`] without the queued link cleanups first (the cleanup itself).
    fn serialized_now<T, E>(
        &mut self,
        f: impl FnOnce(&mut Self) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<wicked_estate_core::Error> + std::fmt::Display,
    {
        let result = self
            .store
            .begin_serialized_write(KNOWLEDGE_WRITER)
            .map_err(E::from)
            .and_then(|()| f(self));
        // A failed commit leaves a SQLite transaction open: it is rolled back like any error.
        let result = result.and_then(|v| self.store.commit_batch().map(|()| v).map_err(E::from));
        match result {
            Ok(v) => Ok(v),
            Err(e) => match self.store.rollback_batch() {
                Ok(()) => Err(e),
                Err(rollback) => Err(E::from(wicked_estate_core::Error::Storage(format!(
                    "{e}; rolling the write back also failed ({rollback})"
                )))),
            },
        }
    }

    /// Open an in-memory engine (tests / ephemeral).
    pub fn in_memory() -> Result<Self> {
        Ok(Self::with_store(Box::new(SqliteStore::in_memory()?)))
    }

    /// Open a durable engine at `path` — knowledge's OWN file (NOT the code/memory db).
    pub fn open(path: &str) -> Result<Self> {
        Self::with_backend(Box::new(SqliteStore::open(path)?), path)
    }

    /// Open on any [`DomainStore`] backend; `spec` is the store's path or URL, shown (credentials
    /// redacted) when the store holds text written before redaction.
    pub fn with_backend(store: Box<dyn DomainStore>, spec: &str) -> Result<Self> {
        use wicked_estate_core::redact::{TEXT_REDACTION_EPOCH, TEXT_REDACTION_EPOCH_KEY};
        let epoch = store
            .meta_get(TEXT_REDACTION_EPOCH_KEY)?
            .and_then(|v| v.parse::<u32>().ok());
        if !epoch.is_some_and(|e| e >= TEXT_REDACTION_EPOCH) && store.stats()?.node_count > 0 {
            use std::io::Write as _;
            let shown = wicked_estate_store::display_spec(spec);
            let _ = writeln!(
                std::io::stderr(),
                "REDACTION-PENDING: {shown} holds text written before redaction; run \
                 `wicked-estate redact-store --db {shown}`"
            );
        }
        Ok(Self::with_store(store))
    }

    fn with_store(store: Box<dyn DomainStore>) -> Self {
        Self {
            store,
            embedder: default_embedder(),
            k: 32,
            recall_floor: 0.0,
            misses: Vec::new(),
            xedge: None,
            attempts: std::collections::HashMap::new(),
            unlink_retry_after: None,
            #[cfg(test)]
            fail_replace_after: None,
            #[cfg(test)]
            fail_replace_before_manifest: false,
            #[cfg(test)]
            fail_apply_before_node: false,
            #[cfg(test)]
            fail_links_before_flip: false,
            #[cfg(test)]
            fail_links_after_flip: false,
            #[cfg(test)]
            fail_links_cleanup: false,
            #[cfg(test)]
            fail_ingest_after_forget: false,
            #[cfg(test)]
            stop_after_removal_commit: false,
            #[cfg(test)]
            skip_pre_write_cleanup: false,
            #[cfg(test)]
            unlink_hook: None,
            #[cfg(test)]
            walk_hook: std::cell::RefCell::new(None),
        }
    }

    /// Set the recall-miss floor (a recall whose top score is below this logs a miss). Builder.
    pub fn with_recall_floor(mut self, floor: f64) -> Self {
        self.recall_floor = floor;
        self
    }

    /// Set a custom embedder (e.g. estate's `Model2VecEmbedder`/`FastEmbedder` for real semantic
    /// recall, vs the compile-time default). MUST be set before any `write`/`ingest`, since stored
    /// vectors are only comparable to query vectors from the SAME embedder. Builder (mirrors
    /// `MemoryEngine::with_embedder`).
    pub fn with_embedder(mut self, e: Box<dyn Embedder>) -> Self {
        self.embedder = e;
        self
    }

    /// Wire up the shared XedgeStore for cross-engine about-edge writes.
    pub fn with_xedge_store(mut self, xedge: std::sync::Arc<dyn XedgeWrite>) -> Self {
        self.xedge = Some(xedge);
        self
    }

    /// TRUNCATE-checkpoint the knowledge store's WAL — a one-line forwarder to the backend
    /// (`SqliteStore::checkpoint_truncate`: busy-tolerant, never blocking; a `busy` result just
    /// defers to a later call).
    pub fn checkpoint_truncate(&mut self) -> Result<wicked_estate_store::WalCheckpointStats> {
        self.store.checkpoint_truncate()
    }

    /// The engine's embedding of `text` (the vector `write` stores).
    pub(crate) fn embed(&self, text: &str) -> Vec<f32> {
        self.embedder
            .embed(&wicked_estate_core::redact::redact_free_text(text))
    }

    /// Write ONE knowledge node carrying `deps` and the untrusted flag (DES-KNOWLEDGE-DATA-001
    /// §4.3): the plane's write path for nodes derived from sources and repos.
    pub fn write_with_deps(
        &mut self,
        k: &KNode,
        deps: &[String],
        untrusted: bool,
    ) -> Result<SymbolId> {
        self.unlink_queued_before_write();
        let sym = k.symbol();
        let mut node = k.to_node();
        crate::plane::stamp(&mut node, deps, untrusted);
        let node = wicked_estate_core::redact::redact_text_node(&node).unwrap_or(node);
        self.store.upsert_nodes(&[node])?;
        let vec = self.embed(&k.content);
        self.store.set_embedding(&sym, &vec)?;
        Ok(sym)
    }

    /// Write ONE knowledge node (the single-writer path). Node-before-edge ordering (G3) is the
    /// caller's contract for `relate`. Returns the node's stable symbol.
    pub fn write(&mut self, k: &KNode) -> Result<SymbolId> {
        self.unlink_queued_before_write();
        let vec = self.embed(&k.content);
        self.write_embedded(k, &vec)
    }

    fn write_embedded(&mut self, k: &KNode, vec: &[f32]) -> Result<SymbolId> {
        let sym = k.symbol();
        self.store.upsert_nodes(&[k.to_node()])?;
        self.store.set_embedding(&sym, vec)?;
        Ok(sym)
    }

    /// Ingest a document: write a `kdoc` node + one `kchunk` per non-empty chunk, each `derived_from`
    /// the doc. (Real chunking/sectioning is the `knowledge-ingest` skill's job — the engine provides
    /// the deterministic split + write path.) Returns (doc symbol, chunk symbols).
    pub fn ingest(
        &mut self,
        title: &str,
        chunks: &[String],
        scope: &str,
        source: &str,
        now: i64,
    ) -> Result<(SymbolId, Vec<SymbolId>)> {
        self.unlink_queued_before_write();
        let (doc, chunks) = self.embed_ingest(title, chunks, scope, source, now);
        self.write_ingest(&doc, &chunks)
    }

    /// An ingest's doc node and chunk nodes with their vectors, built without touching the store,
    /// so a serialized ingest embeds before it takes the writer lock.
    fn embed_ingest(
        &self,
        title: &str,
        chunks: &[String],
        scope: &str,
        source: &str,
        now: i64,
    ) -> (Embedded, Vec<Embedded>) {
        let embedded = |k: KNode| {
            let vec = self.embed(&k.content);
            (k, vec)
        };
        let doc = embedded(KNode::new(KClass::Doc, title, scope, source, now));
        let chunks = chunks
            .iter()
            .filter(|c| !c.trim().is_empty())
            .map(|c| embedded(KNode::new(KClass::Chunk, c.clone(), scope, source, now)))
            .collect();
        (doc, chunks)
    }

    /// Write an embedded ingest: the doc, then each chunk followed by its `derived_from` edge.
    fn write_ingest(
        &mut self,
        doc: &Embedded,
        chunks: &[Embedded],
    ) -> Result<(SymbolId, Vec<SymbolId>)> {
        let doc_sym = self.write_embedded(&doc.0, &doc.1)?;
        let mut chunk_syms = Vec::new();
        for (chunk, vec) in chunks {
            let sym = self.write_embedded(chunk, vec)?;
            self.store
                .upsert_edges(&[edge(&sym, &doc_sym, "derived_from")])?;
            chunk_syms.push(sym);
        }
        Ok((doc_sym, chunk_syms))
    }

    /// Erase knowledge in one knowledge-store batch, which also queues the link cleanup of every
    /// removed node, then run that cleanup once the batch commits. Live-source structure belongs
    /// to `knowledge.replace_source`; other node kinds are never deletion candidates.
    pub fn forget(&mut self, target: &ForgetTarget) -> Result<ForgetReport> {
        let (report, gone) = self.serialized(|eng| {
            eng.store.begin_batch()?;
            eng.forget_in_batch(target, None)
        })?;
        #[cfg(test)]
        if self.stop_after_removal_commit {
            return Ok(report);
        }
        self.unlink_removed(&gone)
            .map_err(|e| committed_but("", e))?;
        Ok(report)
    }

    /// Shared deletion path. The caller owns the batch, including its commit and rollback, so
    /// replacement ingest cannot accidentally commit the deletion before writing the new doc.
    /// `within` bounds the match to one whole-segment scope subtree (replacement ingest, #558);
    /// `None` matches in every scope. Returns the ids removed. With an overlay, their link
    /// cleanup is queued in the same batch (#744), so it commits with the removal and the caller
    /// runs it with [`Self::unlink_removed`] after the commit.
    fn forget_in_batch(
        &mut self,
        target: &ForgetTarget,
        within: Option<&str>,
    ) -> Result<(ForgetReport, Vec<SymbolId>)> {
        use std::collections::BTreeSet;

        if let ForgetTarget::Id(v) | ForgetTarget::Source(v) = target {
            if v.trim().is_empty() {
                return Err(wicked_estate_core::Error::Invalid(
                    "knowledge.forget: an id or source target must be non-empty".into(),
                ));
            }
        }

        let nodes = self.store.find_symbols(&SymbolQuery {
            kinds: [KClass::Doc, KClass::Section, KClass::Chunk, KClass::Concept]
                .iter()
                .map(|class| NodeKind::Other(class.as_kind().into()))
                .collect(),
            ..SymbolQuery::default()
        })?;
        let mut ids = BTreeSet::new();
        let mut docs = Vec::new();
        let mut skipped = BTreeSet::new();
        for node in &nodes {
            let Some(kn) = KNode::from_node(node) else {
                continue;
            };
            let matches = match target {
                ForgetTarget::Id(id) => {
                    node.symbol.as_str() == id.as_str()
                        || Symbol::synthetic(kn.class.as_kind(), id.as_str()).id() == node.symbol
                }
                ForgetTarget::Source(source) => {
                    node.metadata
                        .get(meta_keys::SOURCE)
                        .and_then(|value| value.as_str())
                        == Some(source.as_str())
                }
                ForgetTarget::ScopePrefix(prefix) => scope_in_prefix(&kn.scope, prefix),
            };
            if !matches || within.is_some_and(|scope| !scope_in_prefix(&kn.scope, scope)) {
                continue;
            }
            if is_live_source_structure(&kn) {
                if matches!(target, ForgetTarget::Id(_)) {
                    return Err(wicked_estate_core::Error::Invalid(format!(
                        "knowledge.forget refused for {}: live-source structure is owned by \
                         knowledge.replace_source",
                        node.symbol
                    )));
                }
                skipped.insert(node.symbol.clone());
                continue;
            }
            ids.insert(node.symbol.clone());
            if kn.class == KClass::Doc {
                docs.push(node.symbol.clone());
            }
        }
        // Ingest's chunks depend on their doc. One hop, restricted to chunk-kind endpoints;
        // never traverse arbitrary relations or cascade into another kind.
        for doc in docs {
            for edge in self.store.neighbors(&doc, Direction::Dependents)? {
                if !matches!(&edge.kind, EdgeKind::Other(rel) if rel == "derived_from") {
                    continue;
                }
                let Some(node) = self.store.get_node(&edge.source)? else {
                    continue;
                };
                let Some(kn) = KNode::from_node(&node) else {
                    continue;
                };
                // The scope bound holds for the cascade too (#558): a chunk outside it stays,
                // whatever doc it was related to.
                if kn.class == KClass::Chunk
                    && within.is_none_or(|scope| scope_in_prefix(&kn.scope, scope))
                {
                    ids.insert(node.symbol);
                }
            }
        }
        let ids: Vec<SymbolId> = ids.into_iter().collect();
        let forgotten = self.store.remove_nodes(&ids)?;
        if self.xedge.is_some() && !ids.is_empty() {
            let queued: Vec<Node> = ids.iter().map(unlink_entry).collect();
            self.store.upsert_nodes(&queued)?;
        }
        Ok((
            ForgetReport {
                forgotten,
                skipped_live_source: skipped.len(),
            },
            ids,
        ))
    }

    /// One link-cleanup pass (#744), in its own transaction under the knowledge writer lock: the
    /// queued entries of `ids` (a removal's own), or else at most [`UNLINK_PASS_CAP`] entries of
    /// the queue. The overlay is another store whose deletes commit on their own, so they wait for
    /// the knowledge commit (a write that fails keeps its nodes and their links), and the queue is
    /// in the knowledge store, committed with the removal: a process that stops after the commit,
    /// or an overlay that fails, leaves the cleanup queued for a later pass. Links are deleted
    /// only for an id still absent under the lock: an id written again since the commit (an
    /// approval completed from its journal re-puts `proposal:<id>` and its links under that lock)
    /// keeps them. The pass stops at the first overlay failure, leaving the rest queued, and drops
    /// in the same transaction only the entries it finished. Returns how many it finished, or the
    /// failure.
    pub(crate) fn unlink_pass(
        &mut self,
        ids: Option<&[SymbolId]>,
    ) -> std::result::Result<usize, String> {
        let Some(xedge) = self.xedge.clone() else {
            return Ok(0);
        };
        let outcome = self.serialized_now(|eng| {
            // SQLite takes its write lock here (`BEGIN IMMEDIATE`); Postgres joins the open one.
            eng.store.begin_batch()?;
            let entries = match ids {
                Some(ids) => {
                    let mut entries = Vec::new();
                    for id in ids {
                        entries.extend(eng.store.get_node(&unlink_symbol(id))?);
                    }
                    entries
                }
                None => eng
                    .store
                    .find_symbols(&unlink_queue(Some(UNLINK_PASS_CAP)))?,
            };
            let mut done = Vec::new();
            let mut absent = Vec::new();
            for entry in &entries {
                match unlink_target(entry) {
                    Some(id) if eng.store.get_node(&id)?.is_none() => {
                        absent.push((entry.symbol.clone(), id.0))
                    }
                    _ => done.push(entry.symbol.clone()),
                }
            }
            #[cfg(test)]
            if let Some(hook) = eng.unlink_hook.take() {
                hook();
            }
            // Three overlay statements per pass, whatever its size: both plain-edge engine labels
            // (XEdge::about, the existing knowledge writer, uses the memory one), then the typed
            // edges. The first failure stops the pass; its absent entries all stay queued.
            let ids: Vec<String> = absent.iter().map(|(_, id)| id.clone()).collect();
            let mut failure = None;
            if !ids.is_empty() {
                let deleted = ["knowledge", "memory"]
                    .iter()
                    .try_for_each(|engine| xedge.delete_by_src_ids(engine, &ids).map(drop))
                    .and_then(|()| xedge.delete_typed_by_owners(&ids).map(drop));
                match deleted {
                    Ok(()) => done.extend(absent.into_iter().map(|(entry, _)| entry)),
                    Err(e) => failure = Some(e.to_string()),
                }
            }
            eng.store.remove_nodes(&done)?;
            Ok::<_, wicked_estate_core::Error>((done.len(), failure))
        });
        match outcome {
            Ok((finished, None)) => Ok(finished),
            Ok((_, Some(cause))) => Err(cause),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The link cleanup a committed removal queued for `ids`, run right after its commit: its own
    /// entries, in passes of at most [`UNLINK_PASS_CAP`], each its own locked transaction, until
    /// the first failure. The error names the removal's ids still queued; another write's entries
    /// never fail this call.
    fn unlink_removed(&mut self, ids: &[SymbolId]) -> std::result::Result<(), String> {
        if self.xedge.is_none() || ids.is_empty() {
            return Ok(());
        }
        let Some(cause) = ids
            .chunks(UNLINK_PASS_CAP)
            .find_map(|chunk| self.unlink_pass(Some(chunk)).err())
        else {
            return Ok(());
        };
        self.unlink_retry_after = Some(std::time::Instant::now() + UNLINK_RETRY_BACKOFF);
        // The ids still queued (every id whose entry cannot be read).
        let left: Vec<&str> = ids
            .iter()
            .filter(|id| !matches!(self.store.get_node(&unlink_symbol(id)), Ok(None)))
            .map(|id| id.as_str())
            .collect();
        if left.is_empty() {
            return Ok(());
        }
        const SHOWN: usize = 10;
        let mut named = left[..left.len().min(SHOWN)].join(", ");
        if left.len() > SHOWN {
            named.push_str(&format!(" and {} more", left.len() - SHOWN));
        }
        Err(format!(
            "deleting the cross-store links of {} of its {} removed node(s) failed ({named}): \
             {cause}; they stay queued, and a later knowledge write retries them",
            left.len(),
            ids.len()
        ))
    }

    /// At the start of every knowledge write: one cleanup pass over the queue ([`Self::unlink_pass`],
    /// at most [`UNLINK_PASS_CAP`] entries) when it holds anything, so links an earlier removal
    /// left (its process stopped after the commit, or the overlay failed) go at the next write,
    /// and a backlog shrinks by a pass per write. One indexed lookup when nothing is queued. It
    /// never fails the write: a failed pass is reported on stderr, its entries stay queued, and
    /// this engine's writes skip the queue for [`UNLINK_RETRY_BACKOFF`].
    pub(crate) fn unlink_queued_before_write(&mut self) {
        #[cfg(test)]
        if self.skip_pre_write_cleanup {
            return;
        }
        if self.xedge.is_none()
            || self
                .unlink_retry_after
                .is_some_and(|until| std::time::Instant::now() < until)
        {
            return;
        }
        if matches!(self.store.find_symbols(&unlink_queue(Some(1))), Ok(q) if q.is_empty()) {
            return;
        }
        match self.unlink_pass(None) {
            Ok(_) => self.unlink_retry_after = None,
            Err(e) => {
                self.unlink_retry_after = Some(std::time::Instant::now() + UNLINK_RETRY_BACKOFF);
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "knowledge: a queued cross-store link cleanup failed ({e}); it stays queued, \
                     and a write after {}s retries it",
                    UNLINK_RETRY_BACKOFF.as_secs()
                );
            }
        }
    }

    /// Replace citation-sourced knowledge atomically with a newly ingested document. SQLite's
    /// batches do not nest: use the same deletion routine inside this single outer batch.
    /// Only knowledge inside the call's `scope` subtree is replaced (#558): the same citation
    /// ingested under another scope is another learner's copy and stays. An empty scope is the
    /// root, whose subtree is every scope.
    pub(crate) fn ingest_replacing(
        &mut self,
        title: &str,
        chunks: &[String],
        scope: &str,
        source: &str,
        now: i64,
    ) -> Result<(String, ForgetReport)> {
        if source.trim().is_empty() {
            return Err(wicked_estate_core::Error::Invalid(
                "replace_source requires a non-empty source".into(),
            ));
        }
        // Embedded before the writer lock, as in `replace_source`: other knowledge writers of the
        // store never wait on the embedder.
        let (doc, chunks) = self.embed_ingest(title, chunks, scope, source, now);
        let (doc, report, gone) = self.serialized(|eng| {
            eng.store.begin_batch()?;
            let (report, gone) =
                eng.forget_in_batch(&ForgetTarget::Source(source.to_string()), Some(scope))?;
            #[cfg(test)]
            if eng.fail_ingest_after_forget {
                return Err(wicked_estate_core::Error::Storage(
                    "injected failure writing the new document".into(),
                ));
            }
            let (doc, _) = eng.write_ingest(&doc, &chunks)?;
            Ok::<_, wicked_estate_core::Error>((doc.0, report, gone))
        })?;
        #[cfg(test)]
        if self.stop_after_removal_commit {
            return Ok((doc, report));
        }
        self.unlink_removed(&gone)
            .map_err(|e| committed_but(&format!(" (new document {doc})"), e))?;
        Ok((doc, report))
    }

    /// Fetch a node by id.
    pub fn node(&self, id: &SymbolId) -> Result<Option<Node>> {
        Ok(self
            .store
            .get_node(id)?
            .map(|node| wicked_estate_core::redact::redact_text_node(&node).unwrap_or(node)))
    }

    /// Count knowledge nodes (optionally of one class, optionally within a scope subtree).
    pub fn count(&self, class: Option<KClass>, scope_prefix: Option<&str>) -> Result<usize> {
        Ok(self.all_nodes(class, scope_prefix)?.len())
    }

    /// All knowledge nodes (optionally of one class, optionally within a scope subtree) decoded.
    ///
    /// The scope predicate (arch-R5) is applied on the HYDRATED metadata scope — the field every
    /// knowledge node has carried since ingest gained `scope` — not pushed into
    /// `SymbolQuery::scope_prefix`, because nodes written before 0.16 predate `Node.scope`
    /// stamping and a store-side predicate would silently exclude them from an unlimited full
    /// scan that has no top-k to isolate. Same subtree semantics either way
    /// (`Scope::path_in_prefix`).
    pub fn all_nodes(
        &self,
        class: Option<KClass>,
        scope_prefix: Option<&str>,
    ) -> Result<Vec<KNode>> {
        let kinds = match class {
            Some(c) => vec![NodeKind::Other(c.as_kind().into())],
            None => [KClass::Doc, KClass::Section, KClass::Chunk, KClass::Concept]
                .iter()
                .map(|c| NodeKind::Other(c.as_kind().into()))
                .collect(),
        };
        let nodes = self.store.find_symbols(&SymbolQuery {
            text: None,
            exact_name: None,
            kinds,
            language: None,
            limit: None,
            scope_prefix: None, // predicate applied below on the hydrated metadata scope
        })?;
        Ok(nodes
            .iter()
            .filter_map(KNode::from_node)
            .filter(|kn| match scope_prefix {
                Some(p) => scope_in_prefix(&kn.scope, p),
                None => true,
            })
            .collect())
    }

    /// Is `node` a recall candidate for this caller? A live knowledge node, inside the scope
    /// subtree (when one is asked for), whose every effective dep the caller can see
    /// (DES-KNOWLEDGE-DATA-001 §4.3). The ONE predicate every candidate list applies before its
    /// `k` cut, so a hidden or out-of-scope node never takes a candidate slot, an RRF rank or a
    /// share of the token budget.
    ///
    /// Reads the node's metadata in place (no content copy): it runs on every FTS match.
    fn recallable(&self, node: &Node, scope_prefix: Option<&str>, visible: &Visible) -> bool {
        let NodeKind::Other(k) = &node.kind else {
            return false;
        };
        if !KClass::is_knowledge_kind(k) {
            return false;
        }
        let m = &node.metadata;
        let scope = m
            .get(meta_keys::SCOPE)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(prefix) = scope_prefix {
            if !scope_in_prefix(scope, prefix) {
                return false;
            }
        }
        // Stored deps: every one must be visible; a malformed entry is never visible.
        let stored_ok = match m.get(meta_keys::DEPS) {
            None => true,
            Some(v) => v.as_array().is_some_and(|xs| {
                xs.iter()
                    .all(|x| x.as_str().is_some_and(|d| visible.contains(d)))
            }),
        };
        stored_ok
            && scope_deps(scope).iter().all(|d| visible.contains(d))
            && (!visible.requires_any() || visible.matches_required(&effective_deps(node)))
            // An approval still in flight (its journal exists) is invisible until complete.
            && !self.applying(&node.symbol)
    }

    /// One BM25-ordered FTS candidate list, scoped to the given knowledge kinds. `text` is
    /// phrase-quoted by the store, so a multi-token string requires ADJACENT tokens.
    ///
    /// A canonical `scope_prefix` (arch-R5) is pushed into the store predicate, which filters
    /// BEFORE any truncation — so a scoped query's top-k is never crowded out by other scopes'
    /// BM25 hits (the `SymbolQuery::scope_prefix` isolation contract). A kind-wildcard prefix
    /// (trailing `:`, e.g. `"wiki:"`) is NOT pushed down (the store predicate is strict).
    ///
    /// The store returns every match in BM25 order (the SQLite FTS path hydrates all of them and
    /// truncates in Rust), so [`Self::recallable`] runs on that full ordered list and the `k` cut
    /// comes after it — the visibility filter costs no extra store work.
    fn fts_list(
        &self,
        text: &str,
        kinds: &[NodeKind],
        scope_prefix: Option<&str>,
        visible: &Visible,
    ) -> Result<Vec<SymbolId>> {
        Ok(self
            .store
            .find_symbols(&SymbolQuery {
                text: Some(text.to_string()),
                exact_name: None,
                kinds: kinds.to_vec(),
                language: None,
                limit: None,
                // Store-side pushdown only for canonical prefixes — the store predicate is the
                // strict segment-aware one and would match NOTHING for a kind-wildcard ("wiki:")
                // prefix; `recallable` applies the knowledge predicate to every row either way.
                scope_prefix: scope_prefix
                    .filter(|p| !p.ends_with(':'))
                    .map(str::to_string),
            })?
            .iter()
            .filter(|n| self.recallable(n, scope_prefix, visible))
            .take(self.k)
            .map(|n| n.symbol.clone())
            .collect())
    }

    /// FTS keyword candidates: whole-query PHRASE list ∪ per-term OR lists, RRF-fused. Scoped to
    /// knowledge chunk/section/concept nodes (mirrors memory's `keyword_candidates`).
    ///
    /// The phrase list is the identifier-shaped-query (symbolish) fix: FTS5's default unicode61
    /// tokenizer splits code identifiers on `_`/`.`/`::` at index time, so the raw query
    /// phrase-matches those sub-tokens ADJACENTLY (`prompt_submit.py` → `[prompt, submit, py]` in
    /// order) and the chunk containing the literal identifier outranks chunks that merely scatter
    /// its unigrams. The per-term lists alone lose that adjacency — measured on the S3 parity
    /// bench as estate's one outright class loss vs wicked-brain FTS (symbolish r@10 0.494 vs
    /// 0.786). Skipped when the query is already a single bare term (identical list, no signal).
    fn keyword_candidates(
        &self,
        query: &str,
        scope_prefix: Option<&str>,
        visible: &Visible,
    ) -> Result<Vec<SymbolId>> {
        let mut terms: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 2)
            .map(|w| w.to_lowercase())
            .collect();
        if terms.is_empty() {
            let q = query.trim().to_lowercase();
            if !q.is_empty() {
                terms.push(q);
            }
        }
        let recall_kinds: Vec<NodeKind> = [KClass::Chunk, KClass::Section, KClass::Concept]
            .iter()
            .map(|c| NodeKind::Other(c.as_kind().into()))
            .collect();
        let mut lists: Vec<Vec<SymbolId>> = Vec::new();
        let phrase = query.trim();
        let single_bare_term = terms.len() == 1 && terms[0] == phrase.to_lowercase();
        if !phrase.is_empty() && !single_bare_term {
            let l = self.fts_list(phrase, &recall_kinds, scope_prefix, visible)?;
            if !l.is_empty() {
                lists.push(l);
            }
        }
        for term in terms {
            let l = self.fts_list(&term, &recall_kinds, scope_prefix, visible)?;
            if !l.is_empty() {
                lists.push(l);
            }
        }
        Ok(rrf_fuse(&lists, 60.0)
            .into_iter()
            .take(self.k)
            .map(|(id, _)| id)
            .collect())
    }

    /// Standalone knowledge recall with no declared visibility: only dep-free knowledge (every
    /// node written before DES-KNOWLEDGE-DATA-001) is returned — see [`Self::recall_visible`].
    pub fn recall(
        &mut self,
        query: &str,
        token_budget: usize,
        scope_prefix: Option<&str>,
        now: i64,
    ) -> Result<Vec<KRecalled>> {
        Ok(self
            .recall_visible(query, token_budget, scope_prefix, &Visible::none(), now)?
            .into_iter()
            .map(|h| KRecalled {
                id: h.id,
                content: h.content,
                score: h.score,
                source: h.source,
            })
            .collect())
    }

    /// Knowledge recall. **REUSES** the `-core` pipeline: keyword (FTS OR-terms) ∪ vector (ANN),
    /// fused by `rrf_fuse`, packed by `budget_pack` — the SAME fusion/budget math memory uses
    /// (R3: no second `recall_impl`). Logs a miss when the top score falls at/below the floor.
    ///
    /// `visible` (DES-KNOWLEDGE-DATA-001 §4.3) is the set of `source:<id>` / `repo:<id>` the caller
    /// may see. A node is a candidate only when EVERY one of its effective deps is in it; a
    /// dep-free node always is. The check runs inside each candidate list, before its `k` cut,
    /// before RRF and before the budget is packed, so hidden knowledge can neither surface nor
    /// crowd visible knowledge out.
    ///
    /// `scope_prefix` (arch-R5, mirroring `memory.recall`'s wire contract): when present, only
    /// knowledge whose scope equals the prefix or descends from it is recalled (`""` = root
    /// subtree = everything; `None` = no scope filtering — the pre-0.16 behavior exactly). The
    /// predicate is pushed into the FTS candidate query (store-side, pre-truncation — top-k
    /// isolation for nodes written ≥ 0.16, which stamp `Node.scope`) and checked on every
    /// candidate's metadata scope — the authoritative filter, which also covers the vector (ANN)
    /// lane and legacy nodes whose scope predates `Node.scope` stamping (under a canonical-prefix
    /// scoped recall those can only surface via the vector lane — a kind-wildcard prefix skips the
    /// pushdown, so FTS still sees them; re-ingest to give them full scoped-FTS visibility).
    ///
    /// A prefix ending in `:` is a kind wildcard (`"wiki:"` = every `wiki:<area>` subtree) — see
    /// [`scope_in_prefix`]; such prefixes are filtered engine-side only (no store pushdown).
    ///
    /// Scoping convention (arch-R5): the architecture wiki ingests under `wiki:<area>` scopes
    /// (`wiki:architecture`, `wiki:event-grammar`, …) with `source` = a stable URI (repo-relative
    /// doc path or `wiki://<page>#<anchor>`), and chunks embed their enforceable twin's
    /// `PAT-`/`POL-` rule id in the chunk TEXT — so one recall surfaces the guidance, its citation,
    /// and the id `rules.recall` enforces deterministically.
    pub fn recall_visible(
        &mut self,
        query: &str,
        token_budget: usize,
        scope_prefix: Option<&str>,
        visible: &Visible,
        now: i64,
    ) -> Result<Vec<KHit>> {
        let kw = self.keyword_candidates(query, scope_prefix, visible)?;

        // Vector (ANN) candidates — only when the embedder carries real semantic signal. The
        // dependency-free HashEmbedder fallback is a lexical hash: fusing its neighbours as a
        // peer retriever injects rank noise that degrades every query class (S3 parity bench,
        // keyword-only vs hash-fused). Model-backed embedders (`semantic`/`semantic-bge`) keep
        // contributing exactly as before. `nearest` scores every stored vector; the sorted list is
        // walked until `k` recallable nodes are taken, so hidden neighbours cannot take the vector
        // lane's slots (the walk is bounded by the store, like the FTS lane's full match list).
        let mut sem = Vec::new();
        if self.embedder.is_semantic() {
            let qvec = self.embedder.embed(query);
            for (id, _) in self.store.nearest(&qvec, usize::MAX)? {
                if sem.len() >= self.k {
                    break;
                }
                if let Some(node) = self.store.get_node(&id)? {
                    if self.recallable(&node, scope_prefix, visible) {
                        sem.push(id);
                    }
                }
            }
        }

        // RRF fuse keyword ∪ vector (the -core primitive), then hydrate → budget pack (also -core).
        //
        // Document diversity: keep only the BEST-fused piece per parent document (`derived_from`
        // target; a node without one is its own group). `ingest` splits a document into pieces,
        // so without this a multi-piece document's runners-up crowd out other documents' best
        // slices inside the token budget — breadth loss, not relevance (measured: parity-bench
        // symbolish r@10 0.652 → 0.769 at a 6000-token budget, every other class unchanged).
        // Same move as brain search's `collapseDuplicates` on the surface this replaces; a caller
        // wanting depth on one document has its identity in `source`/`KRecalled.id` to fetch more.
        let fused = rrf_fuse(&[kw, sem], 60.0);
        let mut seen_docs = std::collections::BTreeSet::new();
        let mut cands = Vec::new();
        let mut hydrated: std::collections::HashMap<SymbolId, (KNode, Vec<String>, bool)> =
            std::collections::HashMap::new();
        for (id, rrf) in fused {
            let Some(node) = self.store.get_node(&id)? else {
                continue;
            };
            // The same predicate the lists applied (authoritative re-check on the hydrated node).
            if !self.recallable(&node, scope_prefix, visible) {
                continue;
            }
            let Some(kn) = KNode::from_node(&node) else {
                continue;
            };
            let doc_group = self
                .store
                .neighbors(&id, Direction::Dependencies)?
                .into_iter()
                .find(|e| matches!(&e.kind, EdgeKind::Other(r) if r == "derived_from"))
                .map(|e| e.target)
                .unwrap_or_else(|| id.clone());
            if !seen_docs.insert(doc_group) {
                continue;
            }
            // Knowledge is NOT tiered: neutral recency/salience so the RRF rank drives ordering.
            // Knowledge has no facets ⇒ specificity 0 (no boost; identical ranking to before).
            cands.push(Candidate {
                id: id.clone(),
                content: kn.content.clone(),
                tier: Tier::Semantic,
                rrf,
                recency: 1.0,
                salience: 1.0,
                facet_specificity: 0,
            });
            let deps = effective_deps(&node);
            let untrusted = is_untrusted(&node);
            hydrated.insert(id, (kn, deps, untrusted));
        }
        let packed = budget_pack(cands, token_budget, 0.5);

        let out: Vec<KHit> = packed
            .into_iter()
            .filter_map(|c| {
                let score = c.final_score(0.5);
                let (kn, deps, untrusted) = hydrated.remove(&c.id)?;
                Some(KHit {
                    deps,
                    untrusted,
                    id: c.id,
                    content: c.content,
                    score,
                    source: kn.source,
                    class: kn.class,
                    scope: kn.scope,
                })
            })
            .collect();

        let top = out.first().map(|r| r.score).unwrap_or(0.0);
        if out.is_empty() || top <= self.recall_floor {
            self.misses.push(RecallMiss {
                query: query.to_string(),
                scope: scope_prefix.unwrap_or_default().to_string(),
                ts: now,
                result_count: out.len(),
                top_score: top,
            });
        }
        Ok(out)
    }

    /// Logged recall misses (read by `knowledge.coverage`; persisted form lands at T-B-MISSLOG).
    pub fn misses(&self) -> &[RecallMiss] {
        &self.misses
    }
}

/// The `derived_from` edge a piece writes to its document (the recall diversity group).
pub(crate) fn derived_from_edge(src: &SymbolId, tgt: &SymbolId) -> Edge {
    edge(src, tgt, "derived_from")
}

/// One typed `Other(<rel>)` edge with confidence + provenance riding free (DEC-2 — even `governs` is
/// `Other("governs")`, NEVER `EdgeKind::Governs`). Shared by `ingest` and `relate`.
fn edge(src: &SymbolId, tgt: &SymbolId, rel: &str) -> Edge {
    Edge::new(
        src.clone(),
        tgt.clone(),
        EdgeKind::Other(rel.into()),
        ResolutionTier::Heuristic,
        "wicked-knowledge",
    )
}

impl KnowledgeEngine {
    /// `relate` (T-B-RELATE same-store half, D1.2/D1.3/DEC-2): upsert exactly ONE typed
    /// `Other(<rel>)` edge, **verifying BOTH endpoints have a live node first** (same-store
    /// `get_node`). A dangling target returns `Err` (the caller maps it to `isError:true`) rather than
    /// silently persisting a dangling-but-traversable edge (the grounded `upsert_edges` failure mode).
    /// The cross-store endpoint check (overlay foreign-existence) folds in once Lane X `T-X-OVL` lands.
    pub fn relate(
        &mut self,
        src: &SymbolId,
        tgt: &SymbolId,
        rel: &str,
        conf: f64,
        evidence_count: u32,
        prov: &str,
    ) -> Result<()> {
        self.unlink_queued_before_write();
        // node-before-edge (G3): both endpoints MUST resolve to a live node, else this is a dangling
        // edge that hydrates to nothing.
        if self.store.get_node(src)?.is_none() {
            return Err(dangling_err("source", src));
        }
        if self.store.get_node(tgt)?.is_none() {
            return Err(dangling_err("target", tgt));
        }
        let mut e = Edge::new(
            src.clone(),
            tgt.clone(),
            // DEC-2: ALWAYS Other(<rel>), never a built-in EdgeKind (even for "governs").
            EdgeKind::Other(rel.to_string()),
            ResolutionTier::Heuristic,
            prov,
        );
        // confidence + evidence_count (brain consolidation) both ride free on the edge as first-class
        // fields; every backend round-trips them, and SqliteStore also promotes evidence_count to a
        // queryable column.
        e.confidence = Confidence::new(conf as f32);
        e.evidence_count = evidence_count;
        self.store.upsert_edges(&[e])?;
        Ok(())
    }

    /// Typed out-edges of a node (used to verify `relate` wrote a typed edge).
    pub fn out_edges(&self, id: &SymbolId) -> Result<Vec<Edge>> {
        self.store.neighbors(id, Direction::Dependencies)
    }
}

fn dangling_err(which: &str, id: &SymbolId) -> wicked_estate_core::Error {
    wicked_estate_core::Error::Invalid(format!(
        "relate: {which} {id:?} has no live node — refusing to write a dangling edge"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_id_cascades_chunks_and_is_idempotent() {
        let mut eng = crate::testing::engine().unwrap();
        let (doc, chunks) = eng
            .ingest(
                "old document",
                &["obsolete quasar".into()],
                "topic:sqlite",
                "s",
                1,
            )
            .unwrap();
        let report = eng.forget(&ForgetTarget::Id(doc.0.clone())).unwrap();
        assert_eq!(report.forgotten, 2);
        assert!(eng.node(&doc).unwrap().is_none());
        assert!(eng.node(&chunks[0]).unwrap().is_none());
        assert!(
            eng.recall("obsolete quasar", 1000, None, 2)
                .unwrap()
                .is_empty()
        );
        assert_eq!(eng.forget(&ForgetTarget::Id(doc.0)).unwrap().forgotten, 0);

        let kn = KNode::new(KClass::Concept, "uuid target", "", "", 1);
        let id = eng.write(&kn).unwrap();
        assert_eq!(eng.forget(&ForgetTarget::Id(kn.id)).unwrap().forgotten, 1);
        assert!(eng.node(&id).unwrap().is_none());
    }

    #[test]
    fn forget_exact_citation_source_and_scope_keep_other_kinds_and_siblings() {
        let mut eng = crate::testing::engine().unwrap();
        let citation = "repo:packages/crew/src/core/adapter.ts";
        let first = eng
            .write(&KNode::new(
                KClass::Chunk,
                "first",
                "topic:sqlite",
                citation,
                1,
            ))
            .unwrap();
        let sibling = eng
            .write(&KNode::new(
                KClass::Chunk,
                "sibling",
                "topic:sqlite-wal",
                "other",
                1,
            ))
            .unwrap();
        let child = eng
            .write(&KNode::new(
                KClass::Concept,
                "child",
                "topic:sqlite/section:wal",
                "other",
                1,
            ))
            .unwrap();
        let mut protected = Vec::new();
        for kind in [
            NodeKind::Function,
            NodeKind::Other("memory".into()),
            NodeKind::Other(crate::source::SOURCE_MANIFEST_KIND.into()),
            NodeKind::Other(crate::shape::APPLY_JOURNAL_KIND.into()),
        ] {
            let mut node =
                KNode::new(KClass::Chunk, "protected", "topic:sqlite", citation, 1).to_node();
            node.kind = kind;
            protected.push(node.symbol.clone());
            eng.store.upsert_nodes(&[node]).unwrap();
        }
        let report = eng.forget(&ForgetTarget::Source(citation.into())).unwrap();
        assert_eq!(report.forgotten, 1);
        assert!(eng.node(&first).unwrap().is_none());
        let report = eng
            .forget(&ForgetTarget::ScopePrefix("topic:sqlite".into()))
            .unwrap();
        assert_eq!(report.forgotten, 1);
        assert!(eng.node(&child).unwrap().is_none());
        assert!(eng.node(&sibling).unwrap().is_some());
        for id in protected {
            let report = eng.forget(&ForgetTarget::Id(id.0.clone())).unwrap();
            assert_eq!(report.forgotten, 0);
            assert!(eng.node(&id).unwrap().is_some());
        }
    }

    #[test]
    fn forget_preserves_live_source_structure_and_counts_skips() {
        let mut eng = crate::testing::engine().unwrap();
        let node = KNode::new(KClass::Section, "live catalog", "source:s1/doc:t", "s1", 1);
        let id = eng.write(&node).unwrap();
        let error = eng
            .forget(&ForgetTarget::Id(id.0.clone()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("knowledge.replace_source"), "{error}");
        for target in [
            ForgetTarget::Source("s1".into()),
            ForgetTarget::ScopePrefix("".into()),
        ] {
            let report = eng.forget(&target).unwrap();
            assert_eq!(report.forgotten, 0);
            assert_eq!(report.skipped_live_source, 1);
            assert!(eng.node(&id).unwrap().is_some());
        }
    }

    #[test]
    fn forget_deletes_outgoing_xedges_and_owned_typed_links_only() {
        use wicked_estate_overlay::{Endpoint, TypedXEdge, XEdge, XedgeStore};

        let xedge = std::sync::Arc::new(XedgeStore::in_memory().unwrap());
        let mut eng = crate::testing::engine()
            .unwrap()
            .with_xedge_store(xedge.clone());
        let id = eng
            .write(&KNode::new(KClass::Chunk, "old", "", "s", 1))
            .unwrap();
        // Match the legacy about-link writer's memory engine spelling.
        xedge
            .put_edge(&XEdge::about(id.0.as_str(), "code", 0))
            .unwrap();
        xedge
            .put_edge(&XEdge {
                source: Endpoint::new("knowledge", id.0.as_str(), 0),
                target: Endpoint::new("estate", "code", 0),
                rel: "about".into(),
                confidence: 1.0,
                provenance: "test".into(),
            })
            .unwrap();
        for owner in [id.0.as_str(), "surviving-owner"] {
            xedge
                .put_typed(&TypedXEdge {
                    source: Endpoint::new("knowledge", id.0.as_str(), 0),
                    target: Endpoint::new("estate", "code", 0),
                    rel: "describes".into(),
                    owner: owner.to_string(),
                    confidence: 1.0,
                    meta: "{}".into(),
                })
                .unwrap();
        }
        eng.forget(&ForgetTarget::Id(id.0.clone())).unwrap();
        for engine in ["memory", "knowledge"] {
            assert!(
                xedge
                    .reader()
                    .out_edges(engine, &id.0, &[])
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(xedge.reader().typed_by_owner(&id.0).unwrap().is_empty());
        assert_eq!(
            xedge
                .reader()
                .typed_by_owner("surviving-owner")
                .unwrap()
                .len(),
            1
        );
    }

    /// #744: three links on `id`: a memory-labelled about-edge (the legacy writer's), a
    /// knowledge-labelled edge, and a typed link it owns.
    fn link3(xedge: &std::sync::Arc<dyn wicked_estate_overlay::XedgeWrite>, id: &str) {
        use wicked_estate_overlay::{Endpoint, TypedXEdge, XEdge};
        xedge.put_edge(&XEdge::about(id, "code", 0)).unwrap();
        xedge
            .put_edge(&XEdge {
                source: Endpoint::new("knowledge", id, 0),
                target: Endpoint::new("estate", "code", 0),
                rel: "about".into(),
                confidence: 1.0,
                provenance: "test".into(),
            })
            .unwrap();
        xedge
            .put_typed(&TypedXEdge {
                source: Endpoint::new("knowledge", id, 0),
                target: Endpoint::new("estate", "code", 0),
                rel: "describes".into(),
                owner: id.to_string(),
                confidence: 1.0,
                meta: "{}".into(),
            })
            .unwrap();
    }

    /// The links [`link3`] writes that are still there.
    fn links(xedge: &std::sync::Arc<dyn wicked_estate_overlay::XedgeWrite>, id: &str) -> usize {
        let r = xedge.reader();
        let plain: usize = ["memory", "knowledge"]
            .iter()
            .map(|e| r.out_edges(e, id, &[]).unwrap().len())
            .sum();
        plain + r.typed_by_owner(id).unwrap().len()
    }

    /// #744: a replacement whose new write fails rolls the knowledge batch back; the old
    /// document, its chunk and every cross-store link of both are still there. The overlay is on
    /// the suite's backend (a Postgres schema of its own under WICKED_TEST_KNOWLEDGE_BACKEND).
    /// Another source's document keeps its links throughout.
    #[test]
    fn a_failed_replacement_keeps_the_old_document_and_its_links() {
        let xedge = crate::testing::xedge();
        let mut eng = crate::testing::engine()
            .unwrap()
            .with_xedge_store(xedge.clone());
        let source = "cite:refund-policy";
        let (doc, chunks) = eng
            .ingest("refunds", &["refunds within 30 days".into()], "", source, 1)
            .unwrap();
        let (other, _) = eng
            .ingest(
                "returns",
                &["returns need a receipt".into()],
                "",
                "cite:returns",
                1,
            )
            .unwrap();
        let ids = [doc.0.clone(), chunks[0].0.clone()];
        for id in ids.iter().chain([&other.0]) {
            link3(&xedge, id);
            assert_eq!(links(&xedge, id), 3, "{id} starts with its links");
        }

        eng.fail_ingest_after_forget = true;
        let failed = eng.ingest_replacing(
            "refunds v2",
            &["refunds within 14 days".into()],
            "",
            source,
            2,
        );
        assert!(
            failed.is_err(),
            "the injected failure fails the replacement"
        );
        eng.fail_ingest_after_forget = false;
        assert!(
            eng.node(&doc).unwrap().is_some(),
            "the old document is back"
        );
        assert!(eng.node(&chunks[0]).unwrap().is_some(), "and its chunk");
        for id in ids.iter().chain([&other.0]) {
            assert_eq!(links(&xedge, id), 3, "{id} keeps every link");
        }

        // The same replacement, now succeeding, removes the old nodes and then their links.
        let (new_doc, report) = eng
            .ingest_replacing(
                "refunds v2",
                &["refunds within 14 days".into()],
                "",
                source,
                3,
            )
            .unwrap();
        assert_eq!(report.forgotten, 2);
        assert!(eng.node(&doc).unwrap().is_none());
        assert!(eng.node(&chunks[0]).unwrap().is_none());
        assert!(eng.node(&SymbolId(new_doc)).unwrap().is_some());
        for id in &ids {
            assert_eq!(links(&xedge, id), 0, "{id}'s links go with it");
        }
        assert_eq!(
            links(&xedge, &other.0),
            3,
            "another source's document keeps its links"
        );
    }

    /// Queue the link cleanup of `ids` the way a removal does (in a committed batch).
    fn queue(eng: &mut KnowledgeEngine, ids: &[SymbolId]) {
        let entries: Vec<Node> = ids.iter().map(unlink_entry).collect();
        eng.serialized_now(|e| {
            e.store.begin_batch()?;
            e.store.upsert_nodes(&entries)
        })
        .unwrap();
    }

    /// The queued link cleanups.
    fn queued(eng: &KnowledgeEngine) -> usize {
        eng.store.find_symbols(&unlink_queue(None)).unwrap().len()
    }

    /// #744: the links are deleted after the commit, under the writer lock, and only for an id
    /// still absent then: an id written again since the commit (an approval completed from its
    /// journal re-puts `proposal:<id>` with its links) keeps them. Either way its entry leaves
    /// the queue.
    #[test]
    fn links_of_an_id_written_again_since_the_commit_are_kept() {
        let xedge = crate::testing::xedge();
        let mut eng = crate::testing::engine()
            .unwrap()
            .with_xedge_store(xedge.clone());
        let id = eng
            .write(&KNode::new(KClass::Concept, "refunds", "", "s", 1))
            .unwrap();
        link3(&xedge, &id.0);
        queue(&mut eng, std::slice::from_ref(&id));
        eng.unlink_pass(None).unwrap();
        assert_eq!(links(&xedge, &id.0), 3, "a live id keeps its links");
        assert_eq!(queued(&eng), 0, "and leaves the queue");
        eng.store.remove_nodes(std::slice::from_ref(&id)).unwrap();
        queue(&mut eng, std::slice::from_ref(&id));
        eng.unlink_pass(None).unwrap();
        assert_eq!(links(&xedge, &id.0), 0, "an absent one's go");
        assert_eq!(queued(&eng), 0);
    }

    /// #744: a process that stops between a removal's commit and its link cleanup leaves the
    /// cleanup queued in the store, and the next knowledge write (another engine on the same
    /// store, as after a restart) runs it before it writes. On the suite's backend.
    #[test]
    fn links_left_by_a_stop_after_the_commit_go_at_the_next_write() {
        let store = crate::testing::Durable::new();
        let xedge = crate::testing::xedge();
        let mut first = store.open().with_xedge_store(xedge.clone());
        let (doc, chunks) = first
            .ingest(
                "refunds",
                &["refunds within 30 days".into()],
                "",
                "cite:r",
                1,
            )
            .unwrap();
        let ids = [doc.0.clone(), chunks[0].0.clone()];
        for id in &ids {
            link3(&xedge, id);
        }
        first.stop_after_removal_commit = true;
        let report = first
            .forget(&ForgetTarget::Source("cite:r".into()))
            .unwrap();
        assert_eq!(report.forgotten, 2);
        drop(first);
        for id in &ids {
            assert_eq!(links(&xedge, id), 3, "{id}: the stop left its links");
        }

        let mut next = store.open().with_xedge_store(xedge.clone());
        assert_eq!(queued(&next), 2, "the cleanup is queued in the store");
        next.write(&KNode::new(KClass::Concept, "unrelated", "", "s", 2))
            .unwrap();
        for id in &ids {
            assert_eq!(links(&xedge, id), 0, "{id}: the next write removed them");
        }
        assert_eq!(queued(&next), 0);
    }

    /// An overlay whose deletes fail while `fail` is set: a link delete after the commit.
    struct FailingDeletes {
        inner: std::sync::Arc<dyn wicked_estate_overlay::XedgeWrite>,
        fail: std::sync::atomic::AtomicBool,
        /// Delete calls made (failed or not).
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FailingDeletes {
        fn new(inner: std::sync::Arc<dyn wicked_estate_overlay::XedgeWrite>) -> Self {
            Self {
                inner,
                fail: std::sync::atomic::AtomicBool::new(true),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn check(&self) -> Result<()> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(wicked_estate_core::Error::Storage(
                    "injected delete failure".into(),
                ));
            }
            Ok(())
        }
    }

    impl wicked_estate_overlay::XedgeWrite for FailingDeletes {
        fn schema_version(&self) -> Result<i64> {
            self.inner.schema_version()
        }
        fn put_edge(&self, edge: &wicked_estate_overlay::XEdge) -> Result<()> {
            self.inner.put_edge(edge)
        }
        fn len(&self) -> Result<u64> {
            self.inner.len()
        }
        fn delete_by_src_id(&self, src_engine: &str, src_id: &str) -> Result<u64> {
            self.check()?;
            self.inner.delete_by_src_id(src_engine, src_id)
        }
        fn delete_by_src_ids(&self, src_engine: &str, src_ids: &[String]) -> Result<u64> {
            self.check()?;
            self.inner.delete_by_src_ids(src_engine, src_ids)
        }
        fn put_typed(&self, e: &wicked_estate_overlay::TypedXEdge) -> Result<()> {
            self.inner.put_typed(e)
        }
        fn put_typed_batch(&self, edges: &[wicked_estate_overlay::TypedXEdge]) -> Result<()> {
            self.inner.put_typed_batch(edges)
        }
        fn delete_typed_by_owners(&self, owners: &[String]) -> Result<u64> {
            self.check()?;
            self.inner.delete_typed_by_owners(owners)
        }
        fn delete_typed_by_owner(&self, owner: &str) -> Result<u64> {
            self.check()?;
            self.inner.delete_typed_by_owner(owner)
        }
        fn typed_len(&self) -> Result<u64> {
            self.inner.typed_len()
        }
        fn reader(&self) -> std::sync::Arc<dyn wicked_estate_overlay::XedgeRead> {
            self.inner.reader()
        }
    }

    /// #744: a link delete that fails after the knowledge commit is an error that says the
    /// write committed and names the ids whose links remain; the write stays committed and the
    /// cleanup stays queued. The pass stops at the first overlay failure. Later writes go ahead:
    /// within the backoff they make no overlay call; after it they retry, and the first write
    /// once the overlay works removes the links.
    #[test]
    fn a_failed_unlink_after_the_commit_names_the_ids_and_the_next_write_retries() {
        let inner = crate::testing::xedge();
        let failing = std::sync::Arc::new(FailingDeletes::new(inner.clone()));
        let mut eng = crate::testing::engine()
            .unwrap()
            .with_xedge_store(failing.clone());
        let (doc, chunks) = eng
            .ingest(
                "refunds",
                &["refunds within 30 days".into()],
                "",
                "cite:r",
                1,
            )
            .unwrap();
        link3(&inner, &doc.0);
        let err = eng
            .ingest_replacing("refunds v2", &["14 days".into()], "", "cite:r", 2)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("the knowledge write committed (new document "),
            "{err}"
        );
        assert!(err.contains("2 of its 2 removed node(s)"), "{err}");
        assert!(
            err.contains("they stay queued, and a later knowledge write retries them"),
            "{err}"
        );
        assert!(err.contains(&doc.0) && err.contains(&chunks[0].0), "{err}");
        assert_eq!(failing.calls(), 1, "the pass stops at the first failure");
        assert!(
            eng.node(&doc).unwrap().is_none(),
            "the replacement stays committed"
        );
        assert_eq!(
            links(&inner, &doc.0),
            3,
            "its links remain, as the error says"
        );
        assert_eq!(queued(&eng), 2, "the cleanup stays queued");
        // Within the backoff a write goes ahead without an overlay call.
        let report = eng
            .forget(&ForgetTarget::Source("cite:none".into()))
            .unwrap();
        assert_eq!(report.forgotten, 0);
        assert_eq!(failing.calls(), 1);
        // After it, a write retries, fails at the first call again, and still goes ahead.
        eng.unlink_retry_after = None;
        let id = eng
            .write(&KNode::new(KClass::Concept, "kept", "", "s", 3))
            .unwrap();
        assert!(eng.node(&id).unwrap().is_some(), "the write went ahead");
        assert_eq!(failing.calls(), 2);
        assert_eq!(queued(&eng), 2);
        assert_eq!(links(&inner, &doc.0), 3);
        // The overlay works again: the next write after the backoff runs the cleanup first.
        failing
            .fail
            .store(false, std::sync::atomic::Ordering::SeqCst);
        eng.unlink_retry_after = None;
        eng.write(&KNode::new(KClass::Concept, "unrelated", "", "s", 4))
            .unwrap();
        for id in [&doc.0, &chunks[0].0] {
            assert_eq!(links(&inner, id), 0, "{id}: the retry removed them");
        }
        assert_eq!(queued(&eng), 0);
    }

    /// #744: a pass runs at most UNLINK_PASS_CAP entries under the writer lock, so a backlog
    /// costs each write one capped pass and shrinks by one pass per write. Prints the pass time
    /// (run with --nocapture for the number).
    #[test]
    fn a_cleanup_pass_is_capped_and_a_backlog_drains_across_writes() {
        let xedge = crate::testing::xedge();
        let mut eng = crate::testing::engine()
            .unwrap()
            .with_xedge_store(xedge.clone());
        let extra = 44;
        let ids: Vec<SymbolId> = (0..UNLINK_PASS_CAP + extra)
            .map(|i| SymbolId(format!("gone-{i:04}")))
            .collect();
        for id in &ids {
            link3(&xedge, &id.0);
        }
        queue(&mut eng, &ids);
        let started = std::time::Instant::now();
        eng.write(&KNode::new(KClass::Concept, "first", "", "s", 1))
            .unwrap();
        let first = started.elapsed();
        assert_eq!(
            queued(&eng),
            extra,
            "one pass ran {UNLINK_PASS_CAP} entries"
        );
        eng.write(&KNode::new(KClass::Concept, "second", "", "s", 2))
            .unwrap();
        assert_eq!(queued(&eng), 0, "the next write ran the rest");
        for id in &ids {
            assert_eq!(links(&xedge, &id.0), 0, "{id}");
        }
        eprintln!(
            "unlink pass: {UNLINK_PASS_CAP} entries ({} links) in {} ms, write included",
            3 * UNLINK_PASS_CAP,
            first.as_millis()
        );
    }

    /// #744: a queued entry survives redaction (`redact-store` rewrites node names): its name
    /// is the id in hex, and the id decodes back from it.
    #[test]
    fn a_queued_entry_survives_redaction() {
        // A made-up id with a secret-shaped assignment in it; not a real credential.
        let id = SymbolId("note password=example-not-a-secret-123".into()); // ggignore
        let entry = unlink_entry(&id);
        let mut raw = entry.clone();
        raw.name = id.0.clone();
        assert!(
            wicked_estate_core::redact::redact_text_node(&raw).is_some(),
            "redaction rewrites this id as a plain name"
        );
        let entry = wicked_estate_core::redact::redact_text_node(&entry).unwrap_or(entry);
        assert_eq!(unlink_target(&entry), Some(id));
    }

    /// #744: every kind of knowledge write runs the queue before it writes.
    #[test]
    fn every_knowledge_write_runs_the_queue_first() {
        type Step = fn(&mut KnowledgeEngine, &SymbolId, &SymbolId);
        let kinds: [(&str, Step); 6] = [
            ("write", |e, _, _| {
                e.write(&KNode::new(KClass::Concept, "w", "", "s", 9))
                    .map(drop)
                    .unwrap()
            }),
            ("write_with_deps", |e, _, _| {
                e.write_with_deps(&KNode::new(KClass::Concept, "d", "", "s", 9), &[], false)
                    .map(drop)
                    .unwrap()
            }),
            ("ingest", |e, _, _| {
                e.ingest("t", &["c".into()], "", "cite:i", 9)
                    .map(drop)
                    .unwrap()
            }),
            ("relate", |e, a, b| {
                e.relate(a, b, "supports", 0.5, 0, "test").unwrap()
            }),
            ("forget", |e, _, _| {
                e.forget(&ForgetTarget::Source("cite:none".into()))
                    .map(drop)
                    .unwrap()
            }),
            ("finish_proposal", |e, _, _| {
                e.finish_proposal("none").unwrap()
            }),
        ];
        for (kind, step) in kinds {
            let xedge = crate::testing::xedge();
            let mut eng = crate::testing::engine()
                .unwrap()
                .with_xedge_store(xedge.clone());
            let a = eng
                .write(&KNode::new(KClass::Concept, "a", "", "s", 1))
                .unwrap();
            let b = eng
                .write(&KNode::new(KClass::Concept, "b", "", "s", 1))
                .unwrap();
            let gone = SymbolId("gone".into());
            link3(&xedge, &gone.0);
            queue(&mut eng, std::slice::from_ref(&gone));
            step(&mut eng, &a, &b);
            assert_eq!(links(&xedge, &gone.0), 0, "{kind} ran the queue");
            assert_eq!(queued(&eng), 0, "{kind}");
        }
    }

    #[test]
    fn required_deps_filter_before_ranking_and_budget_and_include_scope_deps() {
        let mut eng = crate::testing::engine()
            .unwrap()
            .with_embedder(Box::new(HashEmbedder::new(256)));
        let a = eng
            .write_with_deps(
                &KNode::new(KClass::Chunk, "quasar distant needle", "", "A", 1),
                &["source:s1".into()],
                false,
            )
            .unwrap();
        let b = eng
            .write_with_deps(
                &KNode::new(KClass::Chunk, "needle distant quasar", "source:s1", "B", 1),
                &["source:s2".into()],
                false,
            )
            .unwrap();
        let c = eng
            .write_with_deps(
                &KNode::new(KClass::Chunk, "quasar needle", "", "C", 1),
                &["source:s2".into()],
                false,
            )
            .unwrap();
        let visible = Visible::from_deps(["source:s1", "source:s2"]).unwrap();
        let baseline = eng
            .recall_visible("quasar needle", 1000, None, &visible, 2)
            .unwrap();
        assert_eq!(baseline[0].id, c, "fixture C must rank highest");
        let required = visible.with_required(["source:s1"]).unwrap();
        let hits = eng
            .recall_visible("quasar needle", 1000, None, &required, 2)
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().any(|h| h.id == a));
        assert!(hits.iter().any(|h| h.id == b));
        // C costs 3 tokens; A and B each cost 5. At 5 tokens, an unfiltered C would leave
        // no room for either required-source item. Filtering only after packing returns empty.
        let tight = eng
            .recall_visible("quasar needle", 5, None, &required, 2)
            .unwrap();
        assert_eq!(tight.len(), 1);
        assert!(tight.iter().all(|h| h.id == a || h.id == b));
    }

    #[test]
    fn durable_write_and_ingest_redact_database_wal_and_recall() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("knowledge.db");
        {
            let mut eng = KnowledgeEngine::open(path.to_str().unwrap()).unwrap();
            let text = "redaction fixture DB_PASSWORD=hunter2-example AKIAIOSFODNN7EXAMPLE";
            eng.write(&KNode::new(
                KClass::Concept,
                text,
                "wiki:test",
                "test.md",
                1,
            ))
            .unwrap();
            eng.ingest(
                "redaction fixture",
                &[text.into()],
                "wiki:test",
                "test.md",
                1,
            )
            .unwrap();
            let hits = eng.recall("redaction fixture", 2000, None, 2).unwrap();
            assert!(!hits.is_empty());
            for hit in hits {
                assert!(!hit.content.contains("hunter2-example"));
                assert!(!hit.content.contains("AKIAIOSFODNN7EXAMPLE"));
            }
            assert_text_files_clean(&path);
        }
        assert_text_files_clean(&path);
    }

    fn assert_text_files_clean(path: &std::path::Path) {
        for path in [
            path.to_path_buf(),
            std::path::PathBuf::from(format!("{}-wal", path.display())),
        ] {
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => panic!("read fixture: {e}"),
            };
            for value in ["hunter2-example", "AKIAIOSFODNN7EXAMPLE"] {
                assert!(!bytes.windows(value.len()).any(|w| w == value.as_bytes()));
            }
        }
    }

    #[test]
    fn legacy_knowledge_reads_mask_content_and_source() {
        let mut node = KNode::new(KClass::Chunk, "safe", "wiki:test", "test.md", 1).to_node();
        node.name = "DB_PASSWORD=hunter2-example".into();
        node.metadata
            .insert(meta_keys::CONTENT.into(), node.name.clone().into());
        node.metadata
            .insert(meta_keys::SOURCE.into(), "token=hunter2-example".into());
        let served = KNode::from_node(&node).unwrap();
        assert!(!served.content.contains("hunter2-example"));
        assert!(!served.source.contains("hunter2-example"));
        node.metadata.remove(meta_keys::CONTENT);
        assert!(
            !KNode::from_node(&node)
                .unwrap()
                .content
                .contains("hunter2-example")
        );
    }

    #[test]
    fn ingest_then_recall_round_trips() {
        // T-B-KMCP behavioral gate (M2's new-crate rule): ingest a doc, recall a chunk back — NOT a
        // test that re-states the tool count.
        let mut e = crate::testing::engine().unwrap();
        let (_doc, chunks) = e
            .ingest(
                "Billing design",
                &[
                    "The billing service charges customers via Stripe webhooks.".into(),
                    "Refunds are processed asynchronously through a queue.".into(),
                ],
                "project:pay",
                "docs/billing.md",
                1,
            )
            .unwrap();
        assert_eq!(chunks.len(), 2, "two non-empty chunks written");
        let hits = e
            .recall("how does billing charge customers", 2000, None, 2)
            .unwrap();
        assert!(
            hits.iter().any(|h| h.content.contains("Stripe")),
            "recall must surface the ingested Stripe chunk, got: {:?}",
            hits.iter().map(|h| &h.content).collect::<Vec<_>>()
        );
    }

    /// Text that does not compress (Postgres compresses a long value before it indexes it, so
    /// repetitive text would never reach an index's size limit): `len` base64 characters.
    fn incompressible(len: usize, mut x: u64) -> String {
        const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        (0..len)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                // A space now and then, so the text is words a text index can split.
                if i % 9 == 8 {
                    ' '
                } else {
                    B64[(x % 64) as usize] as char
                }
            })
            .collect()
    }

    /// A chunk of `len` incompressible characters is stored and recalled. The chunk is its
    /// node's name, so no store index over names may refuse it.
    fn long_chunk_round_trips(len: usize) {
        let tail = format!("tailword{len}zq");
        let chunk = format!("{} {tail}", incompressible(len, len as u64 * 7919));
        let mut e = crate::testing::engine().unwrap();
        e.ingest(
            "Long",
            std::slice::from_ref(&chunk),
            "wiki:long",
            "wiki://long",
            1,
        )
        .unwrap_or_else(|err| panic!("a {len}-character chunk is stored: {err}"));
        let hits = e.recall(&tail, 20_000, None, 2).unwrap();
        assert!(
            hits.iter().any(|h| h.content == chunk),
            "the {len}-character chunk is recalled: {} hits",
            hits.len()
        );
    }

    /// An 800-word chunk (the document chunker's cap), over a B-tree entry's 2704 bytes.
    #[test]
    fn an_800_word_chunk_is_stored_and_recalled() {
        long_chunk_round_trips(7_200);
    }

    /// A chunk over any index entry's 8191 bytes.
    #[test]
    fn a_chunk_over_8191_bytes_is_stored_and_recalled() {
        long_chunk_round_trips(10_000);
    }

    /// WAL checkpointing (perf #5): the engine forwards `checkpoint_truncate` to its own
    /// single-writer store — the `-wal` file must end up empty and recall must survive it.
    #[test]
    fn checkpoint_truncate_forwards_to_store_and_recall_survives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("knowledge.db");
        let mut e = KnowledgeEngine::open(path.to_str().unwrap()).unwrap();
        e.ingest(
            "WAL design",
            &["The write-ahead log must not outgrow the database it protects.".into()],
            "wiki:architecture",
            "wiki://architecture#wal",
            1,
        )
        .unwrap();

        let stats = e.checkpoint_truncate().unwrap();
        assert!(!stats.busy, "no concurrent reader ⇒ the truncate completes");
        let wal = dir.path().join("knowledge.db-wal");
        assert_eq!(
            std::fs::metadata(&wal).expect("wal file kept").len(),
            0,
            "TRUNCATE must leave a zero-byte -wal"
        );
        let hits = e.recall("write-ahead log outgrow", 2000, None, 2).unwrap();
        assert!(
            hits.iter().any(|h| h.content.contains("outgrow")),
            "recall must survive a TRUNCATE checkpoint"
        );
    }

    /// arch-R5: `scope_prefix` restricts recall to a scope subtree — the `wiki:<area>` convention.
    /// The same lexical query matches chunks in BOTH scopes; only the prefix separates them.
    #[test]
    fn recall_scope_prefix_restricts_to_subtree() {
        let mut e = crate::testing::engine().unwrap();
        e.ingest(
            "Architecture wiki: planes",
            &["The estate graph is the center of gravity for architecture guidance.".into()],
            "wiki:architecture",
            "wiki://architecture#planes",
            1,
        )
        .unwrap();
        e.ingest(
            "Session note",
            &["Random note that also mentions architecture guidance loosely.".into()],
            "project:pay",
            "notes/session.md",
            1,
        )
        .unwrap();

        // Scoped to the wiki subtree: only the wiki chunk may surface.
        let wiki_hits = e
            .recall("architecture guidance", 2000, Some("wiki:architecture"), 2)
            .unwrap();
        assert!(
            !wiki_hits.is_empty(),
            "scoped recall must surface the wiki chunk"
        );
        assert!(
            wiki_hits
                .iter()
                .all(|h| h.source == "wiki://architecture#planes"),
            "scoped recall must return ONLY wiki-scoped knowledge; got sources {:?}",
            wiki_hits.iter().map(|h| &h.source).collect::<Vec<_>>()
        );

        // Kind wildcard (the AW-8 acceptance form): "wiki:" spans every wiki:<area> subtree.
        let kind_hits = e
            .recall("architecture guidance", 2000, Some("wiki:"), 2)
            .unwrap();
        assert!(
            !kind_hits.is_empty()
                && kind_hits
                    .iter()
                    .all(|h| h.source == "wiki://architecture#planes"),
            "scope_prefix \"wiki:\" must return wiki-only guidance with citations; got {:?}",
            kind_hits.iter().map(|h| &h.source).collect::<Vec<_>>()
        );

        // Sibling subtree: nothing (segment-aware — "wiki:arch" must not match "wiki:architecture").
        let sibling_hits = e
            .recall("architecture guidance", 2000, Some("wiki:arch"), 2)
            .unwrap();
        assert!(
            sibling_hits.is_empty(),
            "a mid-segment prefix must match nothing; got {:?}",
            sibling_hits.iter().map(|h| &h.source).collect::<Vec<_>>()
        );

        // "" = root subtree = everything; None = no filtering (both scopes visible either way).
        for scope in [Some(""), None] {
            let all_hits = e.recall("architecture guidance", 2000, scope, 2).unwrap();
            let sources: Vec<&String> = all_hits.iter().map(|h| &h.source).collect();
            assert!(
                sources.iter().any(|s| *s == "wiki://architecture#planes")
                    && sources.iter().any(|s| *s == "notes/session.md"),
                "scope_prefix={scope:?} must see both scopes; got {sources:?}"
            );
        }
    }

    /// arch-R5: scoped `count` (the knowledge.coverage path) uses the same subtree predicate.
    #[test]
    fn count_scope_prefix_restricts_to_subtree() {
        let mut e = crate::testing::engine().unwrap();
        e.ingest(
            "Wiki doc",
            &["wiki chunk".into()],
            "wiki:estate",
            "wiki://estate",
            1,
        )
        .unwrap();
        e.ingest(
            "Other doc",
            &["other chunk".into()],
            "project:pay",
            "docs/other.md",
            1,
        )
        .unwrap();
        // Each ingest wrote 1 kdoc + 1 kchunk.
        assert_eq!(e.count(None, None).unwrap(), 4, "unscoped = everything");
        assert_eq!(
            e.count(None, Some("wiki:estate")).unwrap(),
            2,
            "scoped count must see only the wiki subtree"
        );
        assert_eq!(
            e.count(Some(KClass::Chunk), Some("wiki:estate")).unwrap(),
            1,
            "class + scope compose"
        );
        assert_eq!(e.count(None, Some("")).unwrap(), 4, "\"\" = root subtree");
    }

    #[test]
    fn recall_surfaces_source_on_wire() {
        // S4 gate: KRecalled.source must be non-empty for a known-source document and must survive
        // the full recall pipeline. This is the falsifier for the drop-source regression.
        let mut e = crate::testing::engine().unwrap();
        e.ingest(
            "Payment design",
            &["Stripe webhooks trigger charge events.".into()],
            "project:pay",
            "docs/payment.md",
            1,
        )
        .unwrap();
        // Query tokens overlap the chunk lexically: with the hash-fallback embedder the vector
        // list is gated (is_semantic=false), so keyword candidates must carry the hit themselves
        // (the old "how does payment work" phrasing only ever matched via hash-vector noise).
        let hits = e.recall("stripe charge events", 2000, None, 2).unwrap();
        assert!(!hits.is_empty(), "recall must return at least one hit");
        let hit = &hits[0];
        assert!(
            !hit.source.is_empty(),
            "KRecalled.source must be non-empty for a known-source document; got empty"
        );
        assert_eq!(
            hit.source, "docs/payment.md",
            "KRecalled.source must match the ingested source"
        );
    }

    // Symbolish parity (the S3 bench's one outright estate loss): an identifier-shaped query must
    // rank the chunk containing the LITERAL identifier above chunks that merely scatter its
    // unigrams. The whole-query phrase list in `keyword_candidates` is what wins this — the
    // per-term OR lists alone rank the decoys (more unigram hits) first.
    #[test]
    fn identifier_query_ranks_adjacent_phrase_above_scattered_unigrams() {
        let mut e = crate::testing::engine().unwrap();
        // Decoys: every unigram of the query, repeatedly, never adjacent.
        for i in 0..4 {
            e.write(&KNode::new(
                KClass::Chunk,
                format!(
                    "chunk {i}: the prompt asked users to submit feedback; \
                     submit the py bindings, then prompt again for py review"
                ),
                "s",
                format!("decoy-{i}.md"),
                1,
            ))
            .unwrap();
        }
        // Target: the literal identifier (tokenized [prompt, submit, py] ADJACENTLY by FTS5).
        e.write(&KNode::new(
            KClass::Chunk,
            "the prompt_submit.py hook flips the mandatory-pull flag on archetype match",
            "s",
            "hooks.md",
            1,
        ))
        .unwrap();

        let hits = e.recall("prompt_submit.py", 4000, None, 2).unwrap();
        assert!(!hits.is_empty(), "recall must return hits");
        assert!(
            hits[0].content.contains("prompt_submit.py"),
            "the chunk with the literal identifier must rank FIRST; got: {:?}",
            hits.iter().map(|h| &h.content).collect::<Vec<_>>()
        );
    }

    // Document diversity in recall packing: a multi-piece document contributes its BEST piece
    // only, so runners-up from the same document cannot crowd other documents' top slices out of
    // the token budget (breadth over same-document depth; the parity-bench q28 failure mode).
    #[test]
    fn recall_returns_at_most_one_piece_per_document() {
        let mut e = crate::testing::engine().unwrap();
        // Doc A: three pieces, all matching the query strongly.
        e.ingest(
            "gate policy",
            &[
                "the gate policy matrix resolves reviewers per gate".into(),
                "gate policy fallback: the gate policy names a fallback reviewer".into(),
                "gate policy modes: sequential, parallel, council per gate policy".into(),
            ],
            "s",
            "gate-policy.md",
            1,
        )
        .unwrap();
        // Doc B: one piece, also matching — must NOT be crowded out by A's runners-up.
        e.ingest(
            "adjudicator",
            &["the adjudicator applies the gate policy verdict".into()],
            "s",
            "adjudicator.md",
            1,
        )
        .unwrap();

        let hits = e.recall("gate policy", 6000, None, 2).unwrap();
        let from_a = hits.iter().filter(|h| h.source == "gate-policy.md").count();
        assert_eq!(
            from_a,
            1,
            "exactly ONE piece of the multi-piece document, got {from_a}: {:?}",
            hits.iter()
                .map(|h| (&h.source, &h.content))
                .collect::<Vec<_>>()
        );
        assert!(
            hits.iter().any(|h| h.source == "adjudicator.md"),
            "the other document's slice must surface, got: {:?}",
            hits.iter().map(|h| &h.source).collect::<Vec<_>>()
        );
    }

    // The vector-list gate: a NON-semantic embedder (the hash fallback) must not surface
    // zero-lexical-overlap docs through vector fusion; a semantic embedder must keep doing so.
    #[test]
    fn non_semantic_embedder_contributes_no_vector_candidates() {
        // A constant-vector embedder makes EVERY doc a nearest neighbour of every query, so any
        // vector contribution is fully observable. `semantic` flips only the self-identification.
        struct ConstEmbedder {
            semantic: bool,
        }
        impl Embedder for ConstEmbedder {
            fn id(&self) -> &str {
                "const:test"
            }
            fn embed(&self, _text: &str) -> Vec<f32> {
                vec![1.0, 0.0]
            }
            fn dim(&self) -> usize {
                2
            }
            fn is_semantic(&self) -> bool {
                self.semantic
            }
        }

        let run = |semantic: bool| {
            let mut e = crate::testing::engine()
                .unwrap()
                .with_embedder(Box::new(ConstEmbedder { semantic }));
            e.write(&KNode::new(KClass::Chunk, "zebra quagga", "s", "z.md", 1))
                .unwrap();
            // Query shares NO tokens with the doc — only the vector path can surface it.
            e.recall("unrelated words", 2000, None, 2).unwrap()
        };

        assert!(
            !run(true).is_empty(),
            "semantic embedder: vector path must surface the zero-overlap doc"
        );
        assert!(
            run(false).is_empty(),
            "non-semantic embedder: vector noise must be gated out of recall"
        );
    }

    #[test]
    fn separate_store_means_own_fts() {
        // DEC-1 / B3: the knowledge store is a store of its own (a file or a schema): code/memory
        // nodes never appear here. all_nodes only ever returns k* nodes (no dilution is possible).
        let mut e = crate::testing::engine().unwrap();
        e.ingest("D", &["one chunk".into()], "s", "src", 1).unwrap();
        let all = e.all_nodes(None, None).unwrap();
        assert!(
            all.iter()
                .all(|n| matches!(n.class, KClass::Doc | KClass::Chunk))
        );
        assert_eq!(e.count(Some(KClass::Doc), None).unwrap(), 1);
        assert_eq!(e.count(Some(KClass::Chunk), None).unwrap(), 1);
    }

    #[test]
    fn relate_persists_confidence_and_evidence_count() {
        // Brain consolidation: relate must land BOTH tuned signals on the knowledge relation —
        // confidence (already carried) AND evidence_count (the new first-class Edge field).
        let mut e = crate::testing::engine().unwrap();
        let a = e
            .write(&KNode::new(KClass::Concept, "concept a", "", "", 1))
            .unwrap();
        let b = e
            .write(&KNode::new(KClass::Concept, "concept b", "", "", 1))
            .unwrap();
        e.relate(&a, &b, "governs", 0.9, 4, "test").unwrap();

        let edges = e.out_edges(&a).unwrap();
        let gov = edges
            .iter()
            .find(|ed| matches!(&ed.kind, EdgeKind::Other(r) if r == "governs"))
            .expect("the typed governs edge must exist");
        assert_eq!(
            gov.evidence_count, 4,
            "relate must persist evidence_count on the relation"
        );
        assert!(
            (gov.confidence.get() - 0.9).abs() < 1e-6,
            "relate must persist confidence on the relation"
        );
    }

    #[test]
    fn relate_update_lands_contradicted_signal_but_not_stale_writes() {
        // Brain consolidation: a contradicted link legitimately DROPS confidence while GROWING
        // evidence_count (both confirm and contradict bump the audit counter). The store's
        // higher-confidence-wins collision rule (W3.4) must not eat that update — evidence
        // growth wins. A write with NO evidence growth and lower confidence is a stale/duplicate
        // signal and must still lose.
        let mut e = crate::testing::engine().unwrap();
        let a = e
            .write(&KNode::new(KClass::Concept, "concept a", "", "", 1))
            .unwrap();
        let b = e
            .write(&KNode::new(KClass::Concept, "concept b", "", "", 1))
            .unwrap();
        e.relate(&a, &b, "governs", 0.9, 4, "test").unwrap();

        // Contradiction: confidence 0.9 → 0.7, evidence 4 → 5. Must land.
        e.relate(&a, &b, "governs", 0.7, 5, "test").unwrap();
        let gov = |e: &KnowledgeEngine| {
            e.out_edges(&a)
                .unwrap()
                .into_iter()
                .find(|ed| matches!(&ed.kind, EdgeKind::Other(r) if r == "governs"))
                .expect("the typed governs edge must exist")
        };
        let g = gov(&e);
        assert_eq!(g.evidence_count, 5, "evidence growth must win the upsert");
        assert!(
            (g.confidence.get() - 0.7).abs() < 1e-6,
            "the contradicted (lower) confidence must land alongside the evidence growth"
        );

        // Stale write: lower confidence, NO evidence growth. Must be ignored (W3.4).
        e.relate(&a, &b, "governs", 0.5, 5, "test").unwrap();
        let g = gov(&e);
        assert_eq!(g.evidence_count, 5);
        assert!(
            (g.confidence.get() - 0.7).abs() < 1e-6,
            "a same-evidence lower-confidence write is stale and must lose"
        );
    }

    #[test]
    fn knode_roundtrips_to_node() {
        let kn = KNode::new(
            KClass::Chunk,
            "a chunk of knowledge",
            "project:p",
            "src.md",
            7,
        );
        let node = kn.to_node();
        assert!(matches!(node.kind, NodeKind::Other(ref k) if k == "kchunk"));
        let back = KNode::from_node(&node).expect("roundtrip");
        assert_eq!(back.id, kn.id);
        assert_eq!(back.class, KClass::Chunk);
        assert_eq!(back.content, "a chunk of knowledge");
        assert_eq!(back.source, "src.md");
        assert_eq!(back.created_at, 7);
    }

    fn write_dep(e: &mut KnowledgeEngine, content: &str, scope: &str, deps: &[&str]) {
        let kn = KNode::new(KClass::Chunk, content, scope, format!("{content}.md"), 1);
        let deps: Vec<String> = deps.iter().map(|d| d.to_string()).collect();
        e.write_with_deps(&kn, &deps, false).unwrap();
    }

    /// NEGATIVE CONTROL (DES-KNOWLEDGE-DATA-001 §19 B3a): a hidden dep removes an item BEFORE the
    /// budget is packed. The hidden item ranks first and the budget fits one item, so a filter that
    /// ran after packing would return nothing; filtering before ranking returns the visible one.
    #[test]
    fn hidden_dep_is_removed_before_the_budget_is_packed() {
        let mut e = crate::testing::engine().unwrap();
        // Same length (same token cost); the hidden one holds every query term twice.
        let strong = "open tickets per region open tickets per region";
        let weak = "open tickets per region and then some padding..";
        assert_eq!(strong.len(), weak.len());
        write_dep(&mut e, strong, "", &["source:hidden"]);
        write_dep(&mut e, weak, "", &["source:seen"]);
        // One item's worth of tokens (each costs len/4 = 11).
        let budget = 15;
        let all = Visible::from_deps(["source:hidden", "source:seen"]).unwrap();
        let both = e
            .recall_visible("open tickets per region", budget, None, &all, 2)
            .unwrap();
        assert_eq!(both.len(), 1, "the budget fits exactly one item: {both:?}");
        assert!(
            both[0].deps.contains(&"source:hidden".to_string()),
            "with both visible, the hidden-dep item ranks first: {both:?}"
        );
        let seen = Visible::from_deps(["source:seen"]).unwrap();
        let hits = e
            .recall_visible("open tickets per region", budget, None, &seen, 2)
            .unwrap();
        assert_eq!(
            hits.iter().map(|h| h.content.as_str()).collect::<Vec<_>>(),
            vec![weak],
            "the hidden item must leave before packing, so the visible one takes the budget"
        );
        assert_eq!(hits[0].deps, vec!["source:seen".to_string()]);
    }

    /// Hidden candidates never take the FTS list's `k` slots: 40 hidden chunks outrank one visible
    /// chunk on BM25, and the visible chunk is still recalled.
    #[test]
    fn hidden_items_cannot_crowd_the_candidate_list() {
        let mut e = crate::testing::engine().unwrap();
        for i in 0..40 {
            write_dep(
                &mut e,
                &format!("escalation escalation escalation note {i}"),
                "",
                &["source:hidden"],
            );
        }
        write_dep(&mut e, "one escalation policy", "", &[]);
        let hits = e
            .recall_visible("escalation", 4000, None, &Visible::none(), 2)
            .unwrap();
        assert_eq!(
            hits.iter().map(|h| h.content.as_str()).collect::<Vec<_>>(),
            vec!["one escalation policy"]
        );
    }

    /// Omitted visibility = the empty set: dep-free knowledge is unchanged, a source scope is
    /// hidden even without stored deps, and every item carries scope, deps, untrusted and class.
    #[test]
    fn items_carry_scope_deps_untrusted_and_source_scopes_gate() {
        let mut e = crate::testing::engine().unwrap();
        e.write(&KNode::new(
            KClass::Concept,
            "refund approvals need a manager",
            "wiki:apps",
            "wiki://apps#refunds",
            1,
        ))
        .unwrap();
        // Written straight into a source scope, with no stored deps: the scope still gates it.
        e.write(&KNode::new(
            KClass::Section,
            "support.refunds: id int8, approved_by text",
            "source:s1",
            "source:s1/support.refunds",
            1,
        ))
        .unwrap();
        let plain = e
            .recall_visible("refunds approvals", 4000, None, &Visible::none(), 2)
            .unwrap();
        assert_eq!(
            plain.len(),
            1,
            "only dep-free knowledge without visible: {plain:?}"
        );
        assert_eq!(plain[0].scope, "wiki:apps");
        assert!(plain[0].deps.is_empty() && !plain[0].untrusted);
        assert_eq!(plain[0].class, KClass::Concept);
        let v = Visible::from_deps(["source:s1"]).unwrap();
        let hits = e
            .recall_visible("refunds approvals", 4000, None, &v, 2)
            .unwrap();
        let src = hits
            .iter()
            .find(|h| h.scope == "source:s1")
            .expect("the source section is visible with its dep");
        assert_eq!(src.deps, vec!["source:s1".to_string()]);
        assert!(src.untrusted, "source structure is untrusted");
        assert_eq!(src.class, KClass::Section);
    }

    /// A malformed stored dep is never visible (fail-closed), on the recall path and on the
    /// hydrated `KNode` every other read path uses.
    #[test]
    fn a_malformed_stored_dep_hides_the_node() {
        let mut e = crate::testing::engine().unwrap();
        let kn = KNode::new(KClass::Chunk, "malformed dep chunk", "", "m.md", 1);
        let mut node = kn.to_node();
        node.metadata
            .insert(meta_keys::DEPS.into(), serde_json::json!([42]));
        e.store.upsert_nodes(&[node.clone()]).unwrap();
        assert!(
            e.recall("malformed dep chunk", 4000, None, 2)
                .unwrap()
                .is_empty()
        );
        assert!(effective_deps(&node).contains(&"invalid:42".to_string()));
        assert!(!Visible::none().allows(&effective_deps(&node)));
    }
}
