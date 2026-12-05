//! `ExportScope` (wicked-garden#1652): the COMPLETE graph scope of one symbol name, for a caller that
//! must not act on a partial graph (garden's patch flow on a container seat, which has no graph of
//! its own and reads through crew's broker).
//!
//! Every other walk ([`crate::TraverseGraph`]) is a browsing answer: capped, kind-filtered edges,
//! start lines only, no revision. This tool is complete-or-refused:
//!
//! * **nodes**: every node named `name`; every `import` node whose name matches `import_like` (SQLite
//!   `LIKE` semantics: ASCII case-insensitive, `%` any run, `_` any one character); every node a file
//!   holding a matched import node `contains` (the whole `contains` tree); and every node the
//!   `edge_kinds` walk reaches within `depth` from the named nodes in `file` (all of them when `file`
//!   is absent; for a file target the file node, whose name is its path), the dependents leg and the dependencies leg walked separately; and
//!   every node sharing a file and a name with one of those (so per-file numbering of same-named
//!   symbols matches the whole graph). Each is the full stored record (spans with end lines,
//!   language, signature).
//! * **edges**: every edge, of any kind, as the full stored record (provenance and resolver
//!   included), incident to a walk seed (both directions), to a dependents-leg node short of `depth`
//!   (incoming only) and to a dependencies-leg node short of `depth` (outgoing only). A node at the
//!   horizon (`depth` hops) is not expanded, a leg node's edges in the other direction are not
//!   exported, and the import files' members carry no edges. A reader that expands nodes the same
//!   way (callers up, callees down, never turning around) and filters afterwards sees the rows it
//!   would see on the whole graph.
//! * **pages**: one reply stays under the R4 budget, except a page holding one row wider than the
//!   budget, which carries that row whole (with a diagnostic); `next_cursor` names the rest of the
//!   SAME answer (crate::paging), so the answer is complete when the cursor runs out.
//! * **revision**: the commit the graph was indexed at. The caller names the commit its own tree is
//!   at (`head`); a graph indexed at any other commit, from a dirty tree, or with no commit is refused.
//!
//! Refused (a tool error, never a partial answer): a missing `name` or `head`, a malformed optional
//! argument (an empty `file`, a non-string `file` or `import_like`, an `import_like` holding NUL, a
//! `depth` that is not an integer in 1..=[`EXPORT_DEPTH_CEILING`]: refused, not clamped), a stale or
//! dirty graph, more than [`EXPORT_MAX_NODES`] nodes or [`EXPORT_MAX_EDGES`] edges, a name no node
//! carries (in `file`), and a graph re-indexed at another commit while the scope was read (the
//! revision is read before and after).
//!
//! Not checked here: this layer cannot see the indexing marker. The MCP server's request loop
//! reads it and the graph version before and after the call and refuses an export read while or
//! across an index (`wicked_estate_mcp::refuse_export_across_index`). An index that kept an
//! unreadable file's older rows is stated on every reply as an `UNREADABLE:` diagnostic, and a
//! caller that needs a complete graph refuses it. The reads share no snapshot, so a write that
//! keeps the same commit and the graph version (an overlay or evidence ingest) while the scope is
//! read is not detected.

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use wicked_estate_core::{
    Direction, Edge, EdgeKind, Error, GraphRead, Node, NodeKind, Result, RetrievalResult,
    RetrievalTool, SymbolId, SymbolQuery, TraversalSpec,
};

use crate::{R4_CHAR_BUDGET, cap_rows_to_budget, paging, parse_edge_kinds, staleness_note};

/// The most nodes one export carries; a larger scope is refused, never cut.
pub const EXPORT_MAX_NODES: usize = 2_000;
/// The most edges one export carries; more is refused, never cut.
pub const EXPORT_MAX_EDGES: usize = 20_000;
/// The deepest walk accepted; a deeper request is refused, never clamped.
pub const EXPORT_DEPTH_CEILING: u64 = 16;

#[derive(Debug, Default)]
pub struct ExportScope;

fn refuse(msg: String) -> Error {
    Error::Invalid(format!("ExportScope refused: {msg}"))
}

fn required_str<'a>(request: &'a Value, key: &str, why: &str) -> Result<&'a str> {
    match request.get(key).and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(refuse(format!("'{key}' is required ({why})"))),
    }
}

/// An optional string argument: absent or null is `None`; a non-string or empty value is refused
/// rather than read as absent (which would widen the scope the caller asked for).
fn optional_str<'a>(request: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match request.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s)),
        Some(other) => Err(refuse(format!(
            "'{key}' must be a non-empty string when given (got {other})"
        ))),
    }
}

/// SQLite's default `LIKE`: ASCII case-insensitive, `%` matches any run (also empty), `_` any one
/// character, no escape character. The caller's pattern is a SQL `LIKE` pattern, so it matches here
/// exactly the names it matches in the caller's own SQLite.
pub(crate) fn sql_like(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // reach[j]: the pattern prefix read so far matches t[..j].
    let mut reach = vec![false; t.len() + 1];
    reach[0] = true;
    for pc in &p {
        let mut next = vec![false; t.len() + 1];
        match pc {
            '%' => {
                let mut any = false;
                for j in 0..=t.len() {
                    any |= reach[j];
                    next[j] = any;
                }
            }
            '_' => next[1..].copy_from_slice(&reach[..t.len()]),
            c => {
                for j in 0..t.len() {
                    next[j + 1] = reach[j] && t[j].eq_ignore_ascii_case(c);
                }
            }
        }
        reach = next;
    }
    reach[t.len()]
}

/// A row as its full stored record (an edge's `kind` in the stored encoding, "calls" /
/// {"other": "binds_to"}, with its provenance and resolver).
fn row_json<T: serde::Serialize>(row: &T) -> Result<Value> {
    serde_json::to_value(row).map_err(|e| {
        refuse(format!(
            "a row could not be serialized ({e}); nothing was exported"
        ))
    })
}

impl RetrievalTool for ExportScope {
    fn name(&self) -> &str {
        "ExportScope"
    }

    fn description(&self) -> &str {
        "The complete graph scope of one symbol name, or a refusal, never a partial answer. \
         Returns every node named `name`, the import nodes matching `import_like` (SQL LIKE) and \
         the nodes their files contain, the `edge_kinds` walk within `depth` from the named nodes \
         (only those in `file` when given), callers up and callees down, and every node sharing a \
         file and a name with one of those, as full records (spans with end lines). Edges, of any \
         kind and as full records: every edge of a named seed in both directions, plus the \
         incoming edges of a caller-leg node and the outgoing edges of a callee-leg node short of \
         `depth`; a node at the horizon is not expanded and the import files' members carry no \
         edges. `head` (the commit your tree is at) is required: a graph indexed at another commit \
         or from a dirty tree is refused, as is a scope over 2000 nodes or 20000 edges, or a depth \
         outside 1..=16. A reply carrying an INDEXING: or UNREADABLE: diagnostic is not a complete \
         graph; refuse it. Pages: pass `next_cursor` back as `cursor` until it is null."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        let name = required_str(request, "name", "the symbol name whose scope is exported")?;
        let head = required_str(
            request,
            "head",
            "the commit your working tree is at; the scope is served only for the commit the graph \
             was indexed at",
        )?;
        let import_like = optional_str(request, "import_like")?;
        // SQLite's LIKE stops at NUL; a pattern holding one would match differently here.
        if import_like.is_some_and(|p| p.contains('\0')) {
            return Err(refuse("'import_like' must not contain NUL".to_string()));
        }
        let file = optional_str(request, "file")?;
        let edge_kinds = parse_edge_kinds("ExportScope", request).map_err(Error::Invalid)?;
        // Echoed as sent (a relay that changed the request is caught by the caller's compare).
        let edge_kinds_echo = request.get("edge_kinds").cloned().unwrap_or(Value::Null);
        let depth = match request.get("depth") {
            None | Some(Value::Null) => 5,
            Some(v) => match v.as_u64() {
                Some(d) if (1..=EXPORT_DEPTH_CEILING).contains(&d) => d,
                _ => {
                    return Err(refuse(format!(
                        "depth={v} is not an integer in 1..={EXPORT_DEPTH_CEILING}; another walk \
                         would not be the scope you asked for"
                    )));
                }
            },
        };

        // Staleness: the graph must be indexed at exactly the caller's commit, from a clean tree.
        // Read again after the export: an index at another commit that landed while it ran is
        // refused, not mixed in.
        let commit = indexed_commit(store, head)?;

        let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
        let named = store.find_symbols(&SymbolQuery {
            exact_name: Some(name.to_string()),
            ..Default::default()
        })?;
        if named.is_empty() {
            return Err(refuse(format!("no node is named '{name}'")));
        }
        // The walk starts at the target: the named nodes in `file` when given (a file target is the
        // file node, whose name is its path). Every node named `name` is exported as a row either way.
        let seeds: Vec<SymbolId> = named
            .iter()
            .filter(|n| file.is_none_or(|f| n.location.file == f))
            .map(|n| n.symbol.clone())
            .collect();
        if seeds.is_empty() {
            return Err(refuse(format!(
                "no node named '{name}' is in '{}'",
                file.unwrap_or_default()
            )));
        }
        let mut imports: Vec<Node> = named
            .iter()
            .filter(|n| n.kind == NodeKind::Import)
            .cloned()
            .collect();
        if let Some(pattern) = import_like {
            let all_imports = store.find_symbols(&SymbolQuery {
                kinds: vec![NodeKind::Import],
                ..Default::default()
            })?;
            imports.extend(
                all_imports
                    .into_iter()
                    .filter(|n| sql_like(pattern, &n.name)),
            );
        }
        for n in named.into_iter().chain(imports.iter().cloned()) {
            nodes.insert(n.symbol.0.clone(), n);
        }
        // Every node in each matched import's file: the whole `contains` tree under its file node
        // (nested class-likes included), walked to the ceiling and refused, not cut, over the cap.
        let files: HashSet<String> = imports.iter().map(|n| n.location.file.clone()).collect();
        let mut file_nodes: Vec<SymbolId> = Vec::new();
        for file in files.iter().filter(|f| !f.is_empty()) {
            for f in store.find_symbols(&SymbolQuery {
                exact_name: Some(file.clone()),
                kinds: vec![NodeKind::File],
                ..Default::default()
            })? {
                file_nodes.push(f.symbol.clone());
                nodes.insert(f.symbol.0.clone(), f);
            }
        }
        if !file_nodes.is_empty() {
            let members = store.traverse_multi(
                &file_nodes,
                &TraversalSpec {
                    direction: Direction::Dependencies,
                    edge_kinds: vec![EdgeKind::Contains],
                    max_depth: EXPORT_DEPTH_CEILING as u32,
                    max_nodes: EXPORT_MAX_NODES,
                    min_confidence: 0.0,
                },
            )?;
            if members.node_cap_reached {
                return Err(too_many_err(name));
            }
            if members.truncated {
                return Err(refuse(format!(
                    "an imported file's `contains` tree is deeper than {EXPORT_DEPTH_CEILING}; it \
                     is refused rather than cut"
                )));
            }
            for n in members.nodes {
                nodes.entry(n.symbol.0.clone()).or_insert(n);
            }
        }
        if nodes.len() > EXPORT_MAX_NODES {
            return Err(too_many_err(name));
        }

        // The two legs, walked separately (a reader walks callers up and callees down, never a
        // path that turns around).
        let spec = |direction| TraversalSpec {
            direction,
            edge_kinds: edge_kinds.clone(),
            max_depth: depth as u32,
            max_nodes: EXPORT_MAX_NODES,
            min_confidence: 0.0,
        };
        let up = store.traverse_multi(&seeds, &spec(Direction::Dependents))?;
        let down = store.traverse_multi(&seeds, &spec(Direction::Dependencies))?;
        if up.node_cap_reached || down.node_cap_reached {
            return Err(too_many_err(name));
        }
        for n in up.nodes.iter().chain(down.nodes.iter()) {
            nodes.entry(n.symbol.0.clone()).or_insert_with(|| n.clone());
        }
        // Every node sharing a file and a name with an exported node: a reader that numbers
        // same-named symbols per file (garden's `file::Name#n`) then numbers them as it would on
        // the whole graph. Rows only; a sibling's own edges are not part of the scope.
        let pairs: HashSet<(String, String)> = nodes
            .values()
            .map(|n| (n.location.file.clone(), n.name.clone()))
            .collect();
        let names: BTreeSet<&str> = pairs.iter().map(|(_, n)| n.as_str()).collect();
        for sibling_name in names {
            for n in store.find_symbols(&SymbolQuery {
                exact_name: Some(sibling_name.to_string()),
                ..Default::default()
            })? {
                if pairs.contains(&(n.location.file.clone(), n.name.clone())) {
                    nodes.entry(n.symbol.0.clone()).or_insert(n);
                }
            }
        }
        if nodes.len() > EXPORT_MAX_NODES {
            return Err(too_many_err(name));
        }

        // Every edge, any kind, incident to a node a reader expands: the seeds both ways, each leg's
        // nodes short of the horizon in that leg's direction.
        let mut anchors: Vec<(SymbolId, Direction)> =
            seeds.iter().map(|s| (s.clone(), Direction::Both)).collect();
        for (sub, dir) in [
            (&up, Direction::Dependents),
            (&down, Direction::Dependencies),
        ] {
            for (sym, d) in &sub.depths {
                if u64::from(*d) < depth {
                    anchors.push((SymbolId(sym.clone()), dir));
                }
            }
        }
        let mut seen = HashSet::new();
        let mut edges: Vec<Edge> = Vec::new();
        for (sym, dir) in &anchors {
            for e in store.neighbors(sym, *dir)? {
                if seen.insert(e.dedup_key()) {
                    edges.push(e);
                }
            }
        }
        if edges.len() > EXPORT_MAX_EDGES {
            return Err(refuse(format!(
                "the scope of '{name}' holds more than {EXPORT_MAX_EDGES} edges; it is refused \
                 rather than cut. Lower `depth`, or narrow `edge_kinds`"
            )));
        }
        edges.sort_by_key(|e| e.dedup_key());
        // Refuses a graph re-indexed at another commit (or dirty) while the scope was read.
        indexed_commit(store, head)?;

        let nodes_json = nodes.values().map(row_json).collect::<Result<Vec<_>>>()?;
        let edges_json = edges.iter().map(row_json).collect::<Result<Vec<_>>>()?;

        // R4 bounds one reply; the answer is complete through paging (crate::paging, #279). The
        // cursor is bound to this query and to every row, so a graph that changed between pages is
        // refused, never spliced. Nodes page first, then edges.
        let (total_nodes, total_edges) = (nodes_json.len(), edges_json.len());
        let query = json!([name, file, import_like, edge_kinds_echo, depth, head]).to_string();
        let fp = paging::fingerprint(self.name(), &query, &[&nodes_json, &edges_json]);
        let starts = paging::start_offsets(self.name(), request, &[total_nodes, total_edges], fp)?;
        let (node_from, edge_from) = (starts[0], starts[1]);
        // Room for the non-array keys, measured on this reply's own skeleton with the widest page
        // counters and cursor it can carry (the echoed request is unbounded, so never a constant).
        let reply = |nodes: Value, edges: Value, page: Value, next: Option<String>| {
            json!({
                "name": name,
                "file": file,
                "import_like": import_like,
                "edge_kinds": edge_kinds_echo,
                "depth": depth,
                "head": head,
                "revision": { "commit": commit, "dirty": false },
                "nodes": nodes,
                "edges": edges,
                "page": page,
                "next_cursor": next,
            })
        };
        let widest = |n: usize| json!({ "from": n, "count": n, "total": n });
        let overhead = reply(
            json!([]),
            json!([]),
            json!({ "nodes": widest(total_nodes), "edges": widest(total_edges) }),
            Some(paging::encode(&[total_nodes, total_edges], fp)),
        )
        .to_string()
        .len();
        let (mut page_nodes, _) = cap_rows_to_budget(nodes_json[node_from..].to_vec(), overhead);
        let mut page_edges = Vec::new();
        if node_from + page_nodes.len() == total_nodes {
            let used = overhead.saturating_add(
                serde_json::to_string(&page_nodes).map_or(R4_CHAR_BUDGET, |s| s.len()),
            );
            page_edges = cap_rows_to_budget(edges_json[edge_from..].to_vec(), used).0;
        }
        let mut diagnostics = vec![staleness_note()];
        // Progress: a page always carries at least one remaining row, so paging ends even if one
        // row is wider than the budget.
        if page_nodes.is_empty() && page_edges.is_empty() {
            if node_from < total_nodes {
                page_nodes.push(nodes_json[node_from].clone());
            } else if edge_from < total_edges {
                page_edges.push(edges_json[edge_from].clone());
            }
            if node_from < total_nodes || edge_from < total_edges {
                diagnostics.push(format!(
                    "ExportScope: one row is wider than the {R4_CHAR_BUDGET}-char budget; this \
                     page carries it whole rather than cut it"
                ));
            }
        }
        let (node_to, edge_to) = (node_from + page_nodes.len(), edge_from + page_edges.len());
        let next_cursor = (node_to < total_nodes || edge_to < total_edges)
            .then(|| paging::encode(&[node_to, edge_to], fp));
        if let Some(next) = &next_cursor {
            diagnostics.push(format!(
                "ExportScope: page holds nodes {node_from}..{node_to} of {total_nodes} and edges \
                 {edge_from}..{edge_to} of {total_edges}; pass `cursor`: \"{next}\" for the rest"
            ));
        }
        Ok(RetrievalResult {
            content: reply(
                Value::Array(page_nodes),
                Value::Array(page_edges),
                json!({
                    "nodes": { "from": node_from, "count": node_to - node_from, "total": total_nodes },
                    "edges": { "from": edge_from, "count": edge_to - edge_from, "total": total_edges },
                }),
                next_cursor,
            ),
            diagnostics,
        })
    }
}

/// The commit the graph was indexed at, when it is exactly `head` from a clean tree; else the refusal.
fn indexed_commit(store: &dyn GraphRead, head: &str) -> Result<String> {
    let info = store.repo_info()?;
    let Some(commit) = info
        .as_ref()
        .and_then(|i| i.commit.clone())
        .filter(|c| !c.is_empty())
    else {
        return Err(refuse(
            "the graph records no commit, so it cannot be shown to match your tree; re-index the \
             repo from a git checkout"
                .to_string(),
        ));
    };
    if commit != head {
        return Err(refuse(format!(
            "stale graph: it was indexed at {commit}, and your tree is at {head}; re-index the repo \
             at {head}, or work from a tree at {commit}"
        )));
    }
    if info.is_some_and(|i| i.dirty) {
        return Err(refuse(format!(
            "the graph was indexed at {commit} from a tree with uncommitted changes, so it is not \
             known to match that commit; re-index from a clean checkout"
        )));
    }
    Ok(commit)
}

fn too_many_err(name: &str) -> Error {
    refuse(format!(
        "the scope of '{name}' holds more than {EXPORT_MAX_NODES} nodes; it is refused rather than \
         cut. Lower `depth`, or narrow `edge_kinds`"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wicked_estate_core::{
        EdgeKind, GraphWrite, Language, Location, RepoInfo, ResolutionTier, Span,
    };
    use wicked_estate_store::SqliteStore;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn node(sym: &str, name: &str, kind: NodeKind, file: &str, line: u32) -> Node {
        Node::new(
            SymbolId(sym.into()),
            kind,
            name,
            Language::new("python"),
            Location::new(
                file,
                Span {
                    start_byte: 0,
                    end_byte: 10,
                    start_line: line,
                    start_col: 0,
                    end_line: line + 3,
                    end_col: 1,
                },
            ),
        )
    }

    fn edge(s: &str, t: &str, k: EdgeKind) -> Edge {
        Edge::new(
            SymbolId(s.into()),
            SymbolId(t.into()),
            k,
            ResolutionTier::Parsed,
            "test",
        )
    }

    fn binds() -> EdgeKind {
        EdgeKind::Other("binds_to".into())
    }

    /// Two `Order`s (a Python class and a TS interface), a two-hop caller chain plus a third hop
    /// past the horizon, a non-walked `contains` edge into the class, an injected `binds_to`
    /// relationship, and a Java-style dotted import whose file holds a class. Down from the class:
    /// a two-hop callee chain plus a third hop past the horizon, a non-walked `references` out of
    /// the depth-1 callee and a call INTO that callee from outside the scope.
    fn fixture(commit: Option<&str>, dirty: bool) -> SqliteStore {
        let mut s = SqliteStore::in_memory().unwrap();
        s.begin_batch().unwrap();
        s.upsert_nodes(&[
            node("f:app", "src/app.py", NodeKind::File, "src/app.py", 0),
            node("app/Order#", "Order", NodeKind::Class, "src/app.py", 3),
            node("app/make()", "make", NodeKind::Function, "src/app.py", 10),
            node("app/top()", "top", NodeKind::Function, "src/app.py", 20),
            node(
                "app/toptop()",
                "toptop",
                NodeKind::Function,
                "src/app.py",
                30,
            ),
            node(
                "util/Order#",
                "Order",
                NodeKind::Interface,
                "src/util.ts",
                0,
            ),
            node(
                "f:tmpl",
                "templates/order.jsp",
                NodeKind::File,
                "templates/order.jsp",
                0,
            ),
            node(
                "f:view",
                "src/View.java",
                NodeKind::File,
                "src/View.java",
                0,
            ),
            node(
                "import/com.acme.ORDER/",
                "com.acme.ORDER",
                NodeKind::Import,
                "src/View.java",
                1,
            ),
            node(
                "view/OrderView#",
                "OrderView",
                NodeKind::Class,
                "src/View.java",
                4,
            ),
            node(
                "view/OrderView#Row#",
                "Row",
                NodeKind::Class,
                "src/View.java",
                6,
            ),
            node(
                "ts/caller()",
                "caller",
                NodeKind::Function,
                "src/util.ts",
                9,
            ),
            node(
                "other/Unrelated#",
                "Unrelated",
                NodeKind::Class,
                "src/other.py",
                1,
            ),
            // Same file and name as the walked `make`, outside the walk; and a `make` elsewhere.
            node(
                "app/Audit#make()",
                "make",
                NodeKind::Method,
                "src/app.py",
                40,
            ),
            node("b/make()", "make", NodeKind::Function, "src/b.py", 1),
            node(
                "app/helper()",
                "helper",
                NodeKind::Function,
                "src/app.py",
                50,
            ),
            node("app/deep()", "deep", NodeKind::Function, "src/app.py", 60),
            node(
                "app/deeper()",
                "deeper",
                NodeKind::Function,
                "src/app.py",
                70,
            ),
            node(
                "x/outsider()",
                "outsider",
                NodeKind::Function,
                "src/x.py",
                1,
            ),
        ])
        .unwrap();
        s.upsert_edges(&[
            edge("f:app", "app/Order#", EdgeKind::Contains),
            edge("app/make()", "app/Order#", EdgeKind::Calls),
            edge("app/make()", "other/Unrelated#", EdgeKind::References),
            edge("app/top()", "app/make()", EdgeKind::Calls),
            edge("app/toptop()", "app/top()", EdgeKind::Calls),
            edge("f:tmpl", "app/Order#", binds()),
            edge("f:view", "import/com.acme.ORDER/", EdgeKind::Imports),
            edge("f:view", "view/OrderView#", EdgeKind::Contains),
            edge("view/OrderView#", "view/OrderView#Row#", EdgeKind::Contains),
            edge("ts/caller()", "util/Order#", EdgeKind::Calls),
            edge("app/Order#", "app/helper()", EdgeKind::Calls),
            edge("app/helper()", "app/deep()", EdgeKind::Calls),
            edge("app/deep()", "app/deeper()", EdgeKind::Calls),
            edge("app/helper()", "other/Unrelated#", EdgeKind::References),
            edge("x/outsider()", "app/helper()", EdgeKind::Calls),
        ])
        .unwrap();
        s.set_repo_info(&RepoInfo {
            commit: commit.map(str::to_string),
            dirty,
            ..Default::default()
        })
        .unwrap();
        s.commit_batch().unwrap();
        s
    }

    fn ask(extra: Value) -> Value {
        let mut req = json!({
            "name": "Order", "import_like": "%.Order", "edge_kinds": ["calls", "binds_to"],
            "depth": 2, "head": HEAD, "file": "src/app.py",
        });
        for (k, v) in extra.as_object().unwrap() {
            req[k] = v.clone();
        }
        req
    }

    /// Every page joined, as a garden reader joins them.
    fn all_pages(store: &dyn GraphRead, req: Value) -> (Vec<Value>, Vec<Value>, Value) {
        let (mut nodes, mut edges) = (Vec::new(), Vec::new());
        let mut req = req;
        loop {
            let page = ExportScope.invoke(store, &req).unwrap().content;
            nodes.extend(page["nodes"].as_array().unwrap().iter().cloned());
            edges.extend(page["edges"].as_array().unwrap().iter().cloned());
            match page["next_cursor"].as_str() {
                Some(c) => req["cursor"] = json!(c),
                None => return (nodes, edges, page),
            }
        }
    }

    fn syms(rows: &[Value]) -> Vec<String> {
        rows.iter()
            .map(|n| n["symbol"].as_str().unwrap().to_string())
            .collect()
    }

    fn has_edge(edges: &[Value], s: &str, t: &str) -> bool {
        edges.iter().any(|e| e["source"] == s && e["target"] == t)
    }

    #[test]
    fn exports_the_complete_scope_with_spans_revision_and_every_incident_edge() {
        let store = fixture(Some(HEAD), false);
        let (nodes, edges, last) = all_pages(&store, ask(json!({})));
        let got = syms(&nodes);
        for want in [
            "app/Order#",             // named
            "util/Order#",            // named (another language)
            "app/make()",             // walk depth 1
            "app/top()",              // walk depth 2
            "f:tmpl",                 // injected binds_to
            "import/com.acme.ORDER/", // LIKE '%.Order' is case-insensitive
            "view/OrderView#",        // contained by the import's file
            "view/OrderView#Row#",    // nested: the whole contains tree
            "f:view",
            "app/Audit#make()", // shares src/app.py and the name `make` with a walked node
            "app/helper()",     // callee leg, depth 1
            "app/deep()",       // callee leg, depth 2
        ] {
            assert!(
                got.contains(&want.to_string()),
                "{want} missing from {got:?}"
            );
        }
        for past in ["app/toptop()", "app/deeper()"] {
            assert!(
                !got.contains(&past.to_string()),
                "past the horizon: {got:?}"
            );
        }
        assert!(
            !got.contains(&"x/outsider()".to_string()),
            "the callee leg never turns around: {got:?}"
        );
        assert!(
            !got.contains(&"b/make()".to_string()),
            "a same-named node in another file is not a sibling: {got:?}"
        );
        // The walk starts at the target in `file`; the other `Order` is a row, not a seed.
        assert!(
            !got.contains(&"ts/caller()".to_string()),
            "walked from a non-target: {got:?}"
        );
        // The seed's edges both ways, of any kind: the non-walked `contains` into it is there.
        assert!(has_edge(&edges, "f:app", "app/Order#"), "{edges:?}");
        assert!(has_edge(&edges, "f:tmpl", "app/Order#"));
        assert!(has_edge(&edges, "app/Order#", "app/helper()"));
        // A caller-leg node short of the horizon: its incoming edges only.
        assert!(has_edge(&edges, "app/top()", "app/make()"));
        assert!(!has_edge(&edges, "app/make()", "other/Unrelated#"));
        // A callee-leg node short of the horizon: its outgoing edges only, of any kind.
        assert!(has_edge(&edges, "app/helper()", "app/deep()"));
        assert!(has_edge(&edges, "app/helper()", "other/Unrelated#"));
        assert!(!has_edge(&edges, "x/outsider()", "app/helper()"));
        // `top` and `deep` sit AT the horizon: they are not expanded.
        assert!(!has_edge(&edges, "app/toptop()", "app/top()"));
        assert!(!has_edge(&edges, "app/deep()", "app/deeper()"));
        let injected = edges.iter().find(|e| e["source"] == "f:tmpl").unwrap();
        assert_eq!(injected["kind"], json!({"other": "binds_to"}));
        // Full stored records: an edge carries its provenance and resolver.
        let full: Edge = serde_json::from_value(injected.clone()).unwrap();
        assert_eq!(full.resolved_by, "test");
        let order = nodes.iter().find(|n| n["symbol"] == "app/Order#").unwrap();
        assert_eq!(order["location"]["span"]["end_line"], json!(6));
        assert_eq!(last["revision"], json!({"commit": HEAD, "dirty": false}));
        assert_eq!(last["depth"], json!(2));
        // The request is echoed as sent, so a caller can compare it field by field.
        assert_eq!(last["edge_kinds"], json!(["calls", "binds_to"]));
        assert_eq!(last["file"], json!("src/app.py"));
        assert_eq!(last["import_like"], json!("%.Order"));
        assert_eq!(
            last["page"]["nodes"]["total"].as_u64().unwrap() as usize,
            nodes.len()
        );
        assert_eq!(
            last["page"]["edges"]["total"].as_u64().unwrap() as usize,
            edges.len()
        );
    }

    fn refusal(store: &dyn GraphRead, req: Value) -> String {
        match ExportScope.invoke(store, &req) {
            Err(e) => e.to_string(),
            Ok(r) => panic!("served instead of refused: {}", r.content),
        }
    }

    #[test]
    fn a_stale_dirty_or_unrecorded_graph_is_refused() {
        let other = "fedcba9876543210fedcba9876543210fedcba98";
        let stale = refusal(&fixture(Some(other), false), ask(json!({})));
        assert!(
            stale.contains("stale graph") && stale.contains(other),
            "{stale}"
        );
        let dirty = refusal(&fixture(Some(HEAD), true), ask(json!({})));
        assert!(dirty.contains("uncommitted changes"), "{dirty}");
        for commit in [None, Some("")] {
            let none = refusal(&fixture(commit, false), ask(json!({})));
            assert!(none.contains("records no commit"), "{none}");
        }
        let no_head = refusal(&fixture(Some(HEAD), false), ask(json!({"head": ""})));
        assert!(no_head.contains("'head' is required"), "{no_head}");
    }

    #[test]
    fn a_deep_walk_an_unknown_name_or_an_oversized_scope_is_refused_not_cut() {
        let store = fixture(Some(HEAD), false);
        for depth in [json!(17), json!(0), json!(-1), json!(2.5), json!("3")] {
            let bad = refusal(&store, ask(json!({ "depth": depth })));
            assert!(bad.contains("not an integer in 1..=16"), "{bad}");
        }
        for (key, value) in [
            ("file", json!("")),
            ("file", json!(3)),
            ("import_like", json!(["%.Order"])),
        ] {
            let bad = refusal(&store, ask(json!({ (key): value })));
            assert!(bad.contains("must be a non-empty string"), "{bad}");
        }
        let nul = refusal(&store, ask(json!({"import_like": "%.Order\u{0}x"})));
        assert!(nul.contains("must not contain NUL"), "{nul}");
        let unknown = refusal(&store, ask(json!({"name": "Nope"})));
        assert!(unknown.contains("no node is named 'Nope'"), "{unknown}");
        let elsewhere = refusal(&store, ask(json!({"file": "src/nowhere.py"})));
        assert!(
            elsewhere.contains("no node named 'Order' is in 'src/nowhere.py'"),
            "{elsewhere}"
        );

        let mut big = fixture(Some(HEAD), false);
        let callers: Vec<Node> = (0..EXPORT_MAX_NODES)
            .map(|i| {
                node(
                    &format!("c{i}"),
                    &format!("c{i}"),
                    NodeKind::Function,
                    "src/c.py",
                    1,
                )
            })
            .collect();
        let calls: Vec<Edge> = (0..EXPORT_MAX_NODES)
            .map(|i| edge(&format!("c{i}"), "app/Order#", EdgeKind::Calls))
            .collect();
        big.upsert_nodes(&callers).unwrap();
        big.upsert_edges(&calls).unwrap();
        let cut = refusal(&big, ask(json!({})));
        assert!(cut.contains("more than 2000 nodes"), "{cut}");
    }

    #[test]
    fn pages_join_into_one_answer_and_a_changed_graph_is_refused_mid_way() {
        let mut store = fixture(Some(HEAD), false);
        let callers: Vec<Node> = (0..300)
            .map(|i| {
                node(
                    &format!("c{i}"),
                    &format!("caller_{i}"),
                    NodeKind::Function,
                    "src/c.py",
                    i,
                )
            })
            .collect();
        let calls: Vec<Edge> = (0..300)
            .map(|i| edge(&format!("c{i}"), "app/Order#", EdgeKind::Calls))
            .collect();
        store.upsert_nodes(&callers).unwrap();
        store.upsert_edges(&calls).unwrap();
        let first = ExportScope.invoke(&store, &ask(json!({}))).unwrap().content;
        let cursor = first["next_cursor"]
            .as_str()
            .expect("more than one page")
            .to_string();
        assert!(serde_json::to_string(&first).unwrap().len() < R4_CHAR_BUDGET);
        let (nodes, edges, _) = all_pages(&store, ask(json!({})));
        let unique: HashSet<String> = syms(&nodes).into_iter().collect();
        assert_eq!(unique.len(), nodes.len(), "a row served twice");
        assert!(unique.contains("c299") && unique.contains("app/Order#"));
        assert!(edges.len() >= 300);
        // The graph changes between pages: the cursor is refused, never spliced.
        store
            .upsert_nodes(&[node(
                "c300",
                "caller_300",
                NodeKind::Function,
                "src/c.py",
                1,
            )])
            .unwrap();
        store
            .upsert_edges(&[edge("c300", "app/Order#", EdgeKind::Calls)])
            .unwrap();
        assert!(
            ExportScope
                .invoke(&store, &ask(json!({"cursor": cursor})))
                .is_err()
        );
    }

    #[test]
    fn sql_like_matches_sqlite_semantics() {
        assert!(sql_like("%.Order", "com.acme.Order"));
        assert!(
            sql_like("%.Order", "com.acme.ORDER"),
            "ASCII case-insensitive"
        );
        assert!(!sql_like("%.Order", "Order"), "the dot is literal");
        assert!(!sql_like("%.Order", "com.acme.SuperOrder"));
        assert!(
            sql_like("%.order_status", "x.order.status"),
            "_ is any one char"
        );
        assert!(sql_like("%.a", ".a"));
        assert!(sql_like("%", ""));
        assert!(!sql_like("_", ""));
    }
}
