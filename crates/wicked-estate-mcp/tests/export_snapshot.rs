//! wicked-garden#1652: `ExportScope` is served from ONE read snapshot (`export_in_snapshot`). Each
//! test replays one race a review found, with the writer on its own connection committing at the
//! exact point the race needs: each fails with the snapshot disabled (`read_snapshot` running `f`
//! outside a transaction) and passes with it.

use serde_json::{Value, json};
use std::cell::RefCell;
use wicked_estate_core::{
    Annotation, Change, Direction, Edge, EdgeKind, EdgeSupport, GraphRead, GraphStats, GraphWrite,
    HistoricalEdge, Language, Location, Node, NodeKind, NodeSemantics, RepoInfo, ResolutionTier,
    Result, RetrievalTool, Span, StoreCapabilities, Subgraph, SupportOwner, SupportOwnerState,
    SymbolId, SymbolQuery, TraversalSpec, UnresolvedRef,
};
use wicked_estate_retrieve::ExportScope;
use wicked_estate_store::{GraphStoreMutExt, SqliteStore};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn node(sym: &str, name: &str, kind: NodeKind, line: u32) -> Node {
    let span = Span {
        start_byte: 0,
        end_byte: 10,
        start_line: line,
        start_col: 0,
        end_line: line + 2,
        end_col: 1,
    };
    Node::new(
        SymbolId(sym.into()),
        kind,
        name,
        Language::new("python"),
        Location::new("src/app.py", span),
    )
}

fn calls(s: &str, t: &str) -> Edge {
    Edge::new(
        SymbolId(s.into()),
        SymbolId(t.into()),
        EdgeKind::Calls,
        ResolutionTier::Parsed,
        "test",
    )
}

/// A graph indexed at commit A: `Order`, called by `make`.
fn graph() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("graph.db");
    let mut s = SqliteStore::open(&path).unwrap();
    s.begin_batch().unwrap();
    s.upsert_nodes(&[
        node("app/Order#", "Order", NodeKind::Class, 3),
        node("app/make()", "make", NodeKind::Function, 10),
    ])
    .unwrap();
    s.upsert_edges(&[calls("app/make()", "app/Order#")])
        .unwrap();
    s.set_repo_info(&RepoInfo {
        commit: Some(A.to_string()),
        dirty: false,
        ..Default::default()
    })
    .unwrap();
    s.commit_batch().unwrap();
    (tmp, path)
}

/// Another process's index committing a new caller of `Order` (at `commit`, when given).
fn index_new_caller(path: &std::path::Path, commit: Option<&str>) {
    let mut w = SqliteStore::open(path).unwrap();
    w.begin_batch().unwrap();
    w.upsert_nodes(&[node("app/late()", "late", NodeKind::Function, 20)])
        .unwrap();
    w.upsert_edges(&[calls("app/late()", "app/Order#")])
        .unwrap();
    if let Some(commit) = commit {
        w.set_repo_info(&RepoInfo {
            commit: Some(commit.to_string()),
            dirty: false,
            ..Default::default()
        })
        .unwrap();
    }
    w.commit_batch().unwrap();
}

/// A store whose `race` runs once, right after the export's first read (its revision check).
struct RaceAfterFirstRead<'a> {
    inner: &'a SqliteStore,
    race: RefCell<Option<Box<dyn FnOnce() + Send + 'a>>>,
}

// SAFETY: `GraphRead` asks for `Send` so a store can move to another thread; this wrapper of a
// borrowed `SqliteStore` (not `Sync`) is built and dropped inside one call on one thread and never
// moves.
unsafe impl Send for RaceAfterFirstRead<'_> {}

impl RaceAfterFirstRead<'_> {
    fn fire(&self) {
        if let Some(race) = self.race.borrow_mut().take() {
            race();
        }
    }
}

impl GraphRead for RaceAfterFirstRead<'_> {
    fn capabilities(&self) -> StoreCapabilities {
        self.inner.capabilities()
    }
    fn get_node(&self, id: &SymbolId) -> Result<Option<Node>> {
        self.inner.get_node(id)
    }
    fn find_symbols(&self, q: &SymbolQuery) -> Result<Vec<Node>> {
        self.inner.find_symbols(q)
    }
    fn neighbors(&self, id: &SymbolId, dir: Direction) -> Result<Vec<Edge>> {
        self.inner.neighbors(id, dir)
    }
    fn traverse(&self, start: &SymbolId, spec: &TraversalSpec) -> Result<Subgraph> {
        self.inner.traverse(start, spec)
    }
    fn traverse_multi(&self, starts: &[SymbolId], spec: &TraversalSpec) -> Result<Subgraph> {
        self.inner.traverse_multi(starts, spec)
    }
    fn all_nodes(&self) -> Result<Vec<Node>> {
        self.inner.all_nodes()
    }
    fn all_edges(&self) -> Result<Vec<Edge>> {
        self.inner.all_edges()
    }
    fn unresolved_refs_for_name(&self, name: &str) -> Result<Vec<UnresolvedRef>> {
        self.inner.unresolved_refs_for_name(name)
    }
    fn file_digest(&self, file: &str) -> Result<Option<String>> {
        self.inner.file_digest(file)
    }
    fn indexed_files(&self) -> Result<Vec<String>> {
        self.inner.indexed_files()
    }
    fn file_git_sha(&self, file: &str) -> Result<Option<String>> {
        self.inner.file_git_sha(file)
    }
    fn repo_info(&self) -> Result<Option<RepoInfo>> {
        let info = self.inner.repo_info();
        self.fire();
        info
    }
    fn edge_history(&self, file: &str) -> Result<Vec<HistoricalEdge>> {
        self.inner.edge_history(file)
    }
    fn file_content(&self, file: &str) -> Result<Option<String>> {
        self.inner.file_content(file)
    }
    fn symbol_source(&self, node: &Node) -> Result<Option<String>> {
        self.inner.symbol_source(node)
    }
    fn changes_since(&self, cursor: u64) -> Result<Vec<Change>> {
        self.inner.changes_since(cursor)
    }
    fn node_semantics(&self, symbol: &SymbolId) -> Result<Option<NodeSemantics>> {
        self.inner.node_semantics(symbol)
    }
    fn find_by_requirement(&self, requirement: &str) -> Result<Vec<Node>> {
        self.inner.find_by_requirement(requirement)
    }
    fn annotations(&self, symbol: &SymbolId) -> Result<Vec<Annotation>> {
        self.inner.annotations(symbol)
    }
    fn annotations_by_type(&self, ty: &str) -> Result<Vec<(SymbolId, Annotation)>> {
        self.inner.annotations_by_type(ty)
    }
    fn annotations_stale_since(&self, cutoff: i64) -> Result<Vec<(SymbolId, Annotation)>> {
        self.inner.annotations_stale_since(cutoff)
    }
    fn symbol_epoch(&self, id: &SymbolId) -> Result<Option<u64>> {
        self.inner.symbol_epoch(id)
    }
    fn edge_supports(
        &self,
        source: &SymbolId,
        target: &SymbolId,
        kind: &EdgeKind,
    ) -> Result<Vec<EdgeSupport>> {
        self.inner.edge_supports(source, target, kind)
    }
    fn support_generation(&self, owner: &SupportOwner) -> Result<Option<u64>> {
        self.inner.support_generation(owner)
    }
    fn support_owners(&self) -> Result<Vec<SupportOwnerState>> {
        self.inner.support_owners()
    }
    fn stats(&self) -> Result<GraphStats> {
        self.inner.stats()
    }
}

/// One `tools/call` of `ExportScope` for `Order` at commit A, as the server's loop serves it:
/// the export, then `after_call`, then the markers, all inside `export_in_snapshot`.
fn serve(
    path: &std::path::Path,
    mid_export: Option<Box<dyn FnOnce() + Send + '_>>,
    after_call: impl FnOnce(),
) -> Value {
    let reader = SqliteStore::open(path).unwrap();
    let req = json!({ "name": "Order", "file": "src/app.py", "edge_kinds": ["calls"], "depth": 2, "head": A });
    wicked_estate_mcp::export_in_snapshot(&reader, &json!(1), |s| {
        let store = RaceAfterFirstRead {
            inner: s,
            race: RefCell::new(mid_export),
        };
        let result = match ExportScope.invoke(&store, &req) {
            Ok(r) => {
                json!({ "content": [{ "type": "text", "text": r.content.to_string() }], "isError": false })
            }
            Err(e) => {
                json!({ "content": [{ "type": "text", "text": e.to_string() }], "isError": true })
            }
        };
        after_call();
        json!({ "jsonrpc": "2.0", "id": 1, "result": result })
    })
}

fn served(resp: &Value) -> Value {
    assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn refusal(resp: &Value) -> String {
    assert_eq!(resp["result"]["isError"], json!(true), "{resp}");
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

fn symbols(page: &Value) -> Vec<String> {
    page["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["symbol"].as_str().unwrap().to_string())
        .collect()
}

/// Round 1's race: an index at another commit lands between the export's revision check and its
/// row reads. Without one snapshot the reply says commit A and carries commit B's caller.
#[test]
fn an_index_at_another_commit_that_lands_mid_export_is_not_mixed_in() {
    let (_tmp, path) = graph();
    let p = path.clone();
    let race: Box<dyn FnOnce() + Send> = Box::new(move || index_new_caller(&p, Some(B)));
    let page = served(&serve(&path, Some(race), || {}));
    assert_eq!(page["revision"]["commit"], json!(A));
    assert_eq!(symbols(&page), vec!["app/Order#", "app/make()"], "{page}");
    // The index did land: the next export is refused as stale against A.
    let text = refusal(&serve(&path, None, || {}));
    assert!(text.contains("stale graph"), "{text}");
}

/// Round 2's race: the export starts while an index is running (marker set, rows half written),
/// and the index finishes, clearing the marker, before the markers are read.
#[test]
fn an_export_that_starts_inside_an_index_which_then_finishes_is_refused() {
    let (_tmp, path) = graph();
    SqliteStore::open(&path)
        .unwrap()
        .meta_set_key("indexing", "2");
    let resp = serve(&path, None, || {
        index_new_caller(&path, None);
        SqliteStore::open(&path)
            .unwrap()
            .meta_set_key("indexing", "");
    });
    let text = refusal(&resp);
    assert!(
        text.starts_with("ExportScope refused: graph is being indexed"),
        "{text}"
    );
}

/// Round 3's race: the graph kept an unreadable file's older rows, and a recovery index re-reads
/// the file and clears the record after the export read those rows, before the markers are read.
#[test]
fn rows_kept_for_an_unreadable_file_are_refused_even_if_recovery_lands_mid_export() {
    let (_tmp, path) = graph();
    SqliteStore::open(&path)
        .unwrap()
        .meta_set_key("unreadable_files", "src/app.py\tread failed");
    let resp = serve(&path, None, || {
        index_new_caller(&path, None);
        SqliteStore::open(&path)
            .unwrap()
            .meta_set_key("unreadable_files", "");
    });
    let text = refusal(&resp);
    assert!(
        text.starts_with("ExportScope refused: the last index could not read src/app.py"),
        "{text}"
    );
}
