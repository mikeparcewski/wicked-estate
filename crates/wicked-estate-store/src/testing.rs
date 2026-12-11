//! Test support (feature `test-support`): [`FaultyStore`], a store that delegates every call to a
//! real store and makes ONE named read fail on demand. Engines' tests use it to prove a failed read
//! ends the call with an error instead of a silent default (wicked-estate#754). Never enabled by a
//! release build.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use wicked_estate_core::{
    Annotation, Change, ChangeOp, Direction, Edge, EdgeKind, EdgeSupport, Error, GraphRead,
    GraphStats, GraphWrite, HistoricalEdge, Node, NodeSemantics, RepoInfo, Result,
    StoreCapabilities, Subgraph, SupportFact, SupportOwner, SupportOwnerState, SupportReplacement,
    SymbolId, SymbolQuery, TraversalSpec, UnresolvedRef, ValidationClaim,
};

use crate::{DomainStore, WalCheckpointStats};

/// Which read fails, and after how many calls of it succeed. Shared between the test and the
/// [`FaultyStore`] (which may be boxed away inside an engine).
#[derive(Default)]
pub struct Fault {
    armed: Mutex<Option<(&'static str, usize)>>,
    seen: AtomicUsize,
    fired: AtomicUsize,
}

impl Fault {
    /// From now on, the `method` read fails after `pass` more successful calls of it. Re-arming
    /// resets both counters.
    pub fn fail(&self, method: &'static str, pass: usize) {
        self.seen.store(0, Ordering::SeqCst);
        self.fired.store(0, Ordering::SeqCst);
        *self
            .armed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((method, pass));
    }

    /// How many calls of the armed read were made since it was armed.
    pub fn seen(&self) -> usize {
        self.seen.load(Ordering::SeqCst)
    }

    /// How many calls the fault failed since it was armed.
    pub fn fired(&self) -> usize {
        self.fired.load(Ordering::SeqCst)
    }

    /// The error a failed call returns: a storage error naming the method only.
    pub fn error(method: &str) -> Error {
        Error::Storage(format!("injected store fault: {method} failed"))
    }

    fn check(&self, method: &'static str) -> Result<()> {
        let armed = *self
            .armed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((m, pass)) = armed {
            if m == method && self.seen.fetch_add(1, Ordering::SeqCst) >= pass {
                self.fired.fetch_add(1, Ordering::SeqCst);
                return Err(Self::error(method));
            }
        }
        Ok(())
    }
}

/// A store that delegates every call to `inner`; the read its [`Fault`] names fails on demand.
pub struct FaultyStore<S> {
    /// The real store.
    pub inner: S,
    fault: Arc<Fault>,
}

impl<S> FaultyStore<S> {
    /// Wrap `inner`; the returned handle arms the fault ([`Fault::fail`]).
    pub fn new(inner: S) -> (Self, Arc<Fault>) {
        let fault = Arc::new(Fault::default());
        (
            Self {
                inner,
                fault: Arc::clone(&fault),
            },
            fault,
        )
    }
}

impl<S: GraphRead> GraphRead for FaultyStore<S> {
    fn capabilities(&self) -> StoreCapabilities {
        self.inner.capabilities()
    }
    fn get_node(&self, id: &SymbolId) -> Result<Option<Node>> {
        self.fault.check("get_node")?;
        self.inner.get_node(id)
    }
    fn find_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>> {
        self.fault.check("find_symbols")?;
        self.inner.find_symbols(query)
    }
    fn count_symbols(&self, query: &SymbolQuery) -> Result<usize> {
        self.fault.check("count_symbols")?;
        self.inner.count_symbols(query)
    }
    fn find_structural_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>> {
        self.fault.check("find_structural_symbols")?;
        self.inner.find_structural_symbols(query)
    }
    fn neighbors(&self, id: &SymbolId, dir: Direction) -> Result<Vec<Edge>> {
        self.fault.check("neighbors")?;
        self.inner.neighbors(id, dir)
    }
    fn find_symbols_by_name_prefix(&self, prefix: &str, limit: Option<usize>) -> Result<Vec<Node>> {
        self.fault.check("find_symbols_by_name_prefix")?;
        self.inner.find_symbols_by_name_prefix(prefix, limit)
    }
    fn traverse(&self, start: &SymbolId, spec: &TraversalSpec) -> Result<Subgraph> {
        self.fault.check("traverse")?;
        self.inner.traverse(start, spec)
    }
    fn traverse_multi(&self, starts: &[SymbolId], spec: &TraversalSpec) -> Result<Subgraph> {
        self.fault.check("traverse_multi")?;
        self.inner.traverse_multi(starts, spec)
    }
    fn all_nodes(&self) -> Result<Vec<Node>> {
        self.fault.check("all_nodes")?;
        self.inner.all_nodes()
    }
    fn all_edges(&self) -> Result<Vec<Edge>> {
        self.fault.check("all_edges")?;
        self.inner.all_edges()
    }
    fn unresolved_refs_for_name(&self, name: &str) -> Result<Vec<UnresolvedRef>> {
        self.fault.check("unresolved_refs_for_name")?;
        self.inner.unresolved_refs_for_name(name)
    }
    fn count_unresolved_refs_from(&self, from: &[SymbolId]) -> Result<Option<u64>> {
        self.fault.check("count_unresolved_refs_from")?;
        self.inner.count_unresolved_refs_from(from)
    }
    fn file_digest(&self, file: &str) -> Result<Option<String>> {
        self.fault.check("file_digest")?;
        self.inner.file_digest(file)
    }
    fn indexed_files(&self) -> Result<Vec<String>> {
        self.fault.check("indexed_files")?;
        self.inner.indexed_files()
    }
    fn file_git_sha(&self, file: &str) -> Result<Option<String>> {
        self.fault.check("file_git_sha")?;
        self.inner.file_git_sha(file)
    }
    fn repo_info(&self) -> Result<Option<RepoInfo>> {
        self.fault.check("repo_info")?;
        self.inner.repo_info()
    }
    fn edge_history(&self, file: &str) -> Result<Vec<HistoricalEdge>> {
        self.fault.check("edge_history")?;
        self.inner.edge_history(file)
    }
    fn file_content(&self, file: &str) -> Result<Option<String>> {
        self.fault.check("file_content")?;
        self.inner.file_content(file)
    }
    fn file_call_refs(&self, file: &str) -> Result<Option<String>> {
        self.fault.check("file_call_refs")?;
        self.inner.file_call_refs(file)
    }
    fn symbol_source(&self, node: &Node) -> Result<Option<String>> {
        self.fault.check("symbol_source")?;
        self.inner.symbol_source(node)
    }
    fn changes_since(&self, cursor: u64) -> Result<Vec<Change>> {
        self.fault.check("changes_since")?;
        self.inner.changes_since(cursor)
    }
    fn node_semantics(&self, symbol: &SymbolId) -> Result<Option<NodeSemantics>> {
        self.fault.check("node_semantics")?;
        self.inner.node_semantics(symbol)
    }
    fn semantics_in_files(&self, files: &[&str]) -> Result<Vec<(String, SymbolId, NodeSemantics)>> {
        self.fault.check("semantics_in_files")?;
        self.inner.semantics_in_files(files)
    }
    fn find_by_requirement(&self, requirement: &str) -> Result<Vec<Node>> {
        self.fault.check("find_by_requirement")?;
        self.inner.find_by_requirement(requirement)
    }
    fn annotations(&self, symbol: &SymbolId) -> Result<Vec<Annotation>> {
        self.fault.check("annotations")?;
        self.inner.annotations(symbol)
    }
    fn annotations_by_type(&self, ty: &str) -> Result<Vec<(SymbolId, Annotation)>> {
        self.fault.check("annotations_by_type")?;
        self.inner.annotations_by_type(ty)
    }
    fn annotations_stale_since(&self, cutoff: i64) -> Result<Vec<(SymbolId, Annotation)>> {
        self.fault.check("annotations_stale_since")?;
        self.inner.annotations_stale_since(cutoff)
    }
    fn symbol_epoch(&self, id: &SymbolId) -> Result<Option<u64>> {
        self.fault.check("symbol_epoch")?;
        self.inner.symbol_epoch(id)
    }
    fn edge_supports(
        &self,
        source: &SymbolId,
        target: &SymbolId,
        kind: &EdgeKind,
    ) -> Result<Vec<EdgeSupport>> {
        self.fault.check("edge_supports")?;
        self.inner.edge_supports(source, target, kind)
    }
    fn support_generation(&self, owner: &SupportOwner) -> Result<Option<u64>> {
        self.fault.check("support_generation")?;
        self.inner.support_generation(owner)
    }
    fn support_owners(&self) -> Result<Vec<SupportOwnerState>> {
        self.fault.check("support_owners")?;
        self.inner.support_owners()
    }
    fn stats(&self) -> Result<GraphStats> {
        self.fault.check("stats")?;
        self.inner.stats()
    }
}

impl<S: GraphWrite> GraphWrite for FaultyStore<S> {
    fn begin_batch(&mut self) -> Result<()> {
        self.fault.check("begin_batch")?;
        self.inner.begin_batch()
    }
    fn commit_batch(&mut self) -> Result<()> {
        self.fault.check("commit_batch")?;
        self.inner.commit_batch()
    }
    fn upsert_nodes(&mut self, nodes: &[Node]) -> Result<()> {
        self.fault.check("upsert_nodes")?;
        self.inner.upsert_nodes(nodes)
    }
    fn upsert_edges(&mut self, edges: &[Edge]) -> Result<()> {
        self.fault.check("upsert_edges")?;
        self.inner.upsert_edges(edges)
    }
    fn upsert_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> Result<()> {
        self.fault.check("upsert_unresolved_refs")?;
        self.inner.upsert_unresolved_refs(refs)
    }
    fn record_search_miss(
        &mut self,
        query: &str,
        searched_at: i64,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.fault.check("record_search_miss")?;
        self.inner
            .record_search_miss(query, searched_at, session_id)
    }
    fn remove_file(&mut self, file: &str) -> Result<()> {
        self.fault.check("remove_file")?;
        self.inner.remove_file(file)
    }
    fn set_file_digest(&mut self, file: &str, digest: &str) -> Result<()> {
        self.fault.check("set_file_digest")?;
        self.inner.set_file_digest(file, digest)
    }
    fn set_repo_info(&mut self, info: &RepoInfo) -> Result<()> {
        self.fault.check("set_repo_info")?;
        self.inner.set_repo_info(info)
    }
    fn set_file_content(&mut self, file: &str, text: &str) -> Result<()> {
        self.fault.check("set_file_content")?;
        self.inner.set_file_content(file, text)
    }
    fn set_file_call_refs(&mut self, file: &str, refs_json: &str) -> Result<()> {
        self.fault.check("set_file_call_refs")?;
        self.inner.set_file_call_refs(file, refs_json)
    }
    fn prune_dangling_edges(&mut self) -> Result<usize> {
        self.fault.check("prune_dangling_edges")?;
        self.inner.prune_dangling_edges()
    }
    fn log_change(&mut self, op: ChangeOp, target: &str) -> Result<()> {
        self.fault.check("log_change")?;
        self.inner.log_change(op, target)
    }
    fn set_node_semantics(
        &mut self,
        symbol: &SymbolId,
        description: Option<&str>,
        requirement: Option<&str>,
        validation: Option<&ValidationClaim>,
    ) -> Result<()> {
        self.fault.check("set_node_semantics")?;
        self.inner
            .set_node_semantics(symbol, description, requirement, validation)
    }
    fn can_restore_node_semantics(&self) -> bool {
        self.inner.can_restore_node_semantics()
    }
    fn restore_node_semantics(
        &mut self,
        symbol: &SymbolId,
        semantics: &NodeSemantics,
    ) -> Result<()> {
        self.fault.check("restore_node_semantics")?;
        self.inner.restore_node_semantics(symbol, semantics)
    }
    fn annotate(&mut self, symbol: &SymbolId, annotation: Annotation) -> Result<()> {
        self.fault.check("annotate")?;
        self.inner.annotate(symbol, annotation)
    }
    fn delete_annotations(
        &mut self,
        symbol: &SymbolId,
        ty: Option<&str>,
        key: &str,
    ) -> Result<usize> {
        self.fault.check("delete_annotations")?;
        self.inner.delete_annotations(symbol, ty, key)
    }
    fn replace_edge_supports(
        &mut self,
        owner: &SupportOwner,
        generation: u64,
        facts: &[SupportFact],
    ) -> Result<SupportReplacement> {
        self.fault.check("replace_edge_supports")?;
        self.inner.replace_edge_supports(owner, generation, facts)
    }
}

impl<S: DomainStore> DomainStore for FaultyStore<S> {
    fn set_embedding(&mut self, symbol: &SymbolId, vec: &[f32]) -> Result<()> {
        self.fault.check("set_embedding")?;
        self.inner.set_embedding(symbol, vec)
    }
    fn nearest(&self, query_vec: &[f32], k: usize) -> Result<Vec<(SymbolId, f32)>> {
        self.fault.check("nearest")?;
        self.inner.nearest(query_vec, k)
    }
    fn remove_nodes(&mut self, ids: &[SymbolId]) -> Result<usize> {
        self.fault.check("remove_nodes")?;
        self.inner.remove_nodes(ids)
    }
    fn rollback_batch(&mut self) -> Result<()> {
        self.fault.check("rollback_batch")?;
        self.inner.rollback_batch()
    }
    fn meta_get(&self, key: &str) -> Result<Option<String>> {
        self.fault.check("meta_get")?;
        self.inner.meta_get(key)
    }
    fn data_version(&self) -> Result<u64> {
        self.fault.check("data_version")?;
        self.inner.data_version()
    }
    fn begin_serialized_write(&mut self, writer: &str) -> Result<()> {
        self.fault.check("begin_serialized_write")?;
        self.inner.begin_serialized_write(writer)
    }
    fn checkpoint_truncate(&mut self) -> Result<WalCheckpointStats> {
        self.fault.check("checkpoint_truncate")?;
        self.inner.checkpoint_truncate()
    }
}
