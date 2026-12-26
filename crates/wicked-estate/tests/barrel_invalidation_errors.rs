//! Authentic SQLite decode failures at the barrel-invalidation reads (#715).
//! The adapter observes/delegates; only the actual writer's persisted TEXT type is faulted.

use rusqlite::{Connection, params};
use std::cell::RefCell;
use std::path::PathBuf;
use wicked_estate_core::{
    Annotation, Change, ChangeOp, Direction, Edge, EdgeKind, EdgeSupport, Error, GraphRead,
    GraphStats, GraphWrite, HistoricalEdge, Node, NodeKind, NodeSemantics, RepoInfo, Result,
    StoreCapabilities, Subgraph, SupportFact, SupportOwner, SupportOwnerState, SupportReplacement,
    Symbol, SymbolId, SymbolQuery, TraversalSpec, UnresolvedRef, ValidationClaim,
};
use wicked_estate_store::{GraphStoreMutExt, RedactionReport, SqliteStore};

#[derive(Debug, Clone)]
struct ReadFailure {
    operation: String,
    error: String,
    calls_at_failure: usize,
}

struct ObservedSqlite {
    inner: SqliteStore,
    calls: RefCell<Vec<String>>,
    failure: RefCell<Option<ReadFailure>>,
}

impl ObservedSqlite {
    fn new(inner: SqliteStore) -> Self {
        Self {
            inner,
            calls: RefCell::new(Vec::new()),
            failure: RefCell::new(None),
        }
    }

    fn record(&self, operation: &str) {
        self.calls.borrow_mut().push(operation.to_string());
    }

    fn read_result<T>(&self, operation: String, result: Result<T>) -> Result<T> {
        if let Err(error) = &result {
            if self.failure.borrow().is_none() {
                *self.failure.borrow_mut() = Some(ReadFailure {
                    operation,
                    error: error.to_string(),
                    calls_at_failure: self.calls.borrow().len(),
                });
            }
        }
        result
    }

    fn reset_observation(&self) {
        self.calls.borrow_mut().clear();
        *self.failure.borrow_mut() = None;
    }
}

// Same delegating test-store pattern as lib.rs::tests::UnsupportedSemanticsStore. Every
// method of all three traits is forwarded, including defaults, so no adapter fallback changes
// the real SQLite behavior and a later read cannot conceal a swallowed invalidation error.
macro_rules! delegate_read {
    ($trait:ident; $(fn $method:ident(&self $(, $argument:ident: $ty:ty)*) -> $ret:ty;)*) => {
        $(fn $method(&self $(, $argument: $ty)*) -> $ret {
            self.record(stringify!($method));
            $trait::$method(&self.inner $(, $argument)*)
        })*
    };
}

macro_rules! delegate_write {
    ($trait:ident; $(fn $method:ident(&mut self $(, $argument:ident: $ty:ty)*) $(-> $ret:ty)?;)*) => {
        $(fn $method(&mut self $(, $argument: $ty)*) $(-> $ret)? {
            self.record(stringify!($method));
            $trait::$method(&mut self.inner $(, $argument)*)
        })*
    };
}

impl GraphRead for ObservedSqlite {
    fn find_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>> {
        let operation = format!("find_symbols({:?})", query.kinds);
        self.record(&operation);
        self.read_result(operation, GraphRead::find_symbols(&self.inner, query))
    }

    fn get_node(&self, id: &SymbolId) -> Result<Option<Node>> {
        let operation = format!("get_node({})", id.as_str());
        self.record(&operation);
        self.read_result(operation, GraphRead::get_node(&self.inner, id))
    }

    fn neighbors(&self, id: &SymbolId, dir: Direction) -> Result<Vec<Edge>> {
        let operation = format!("neighbors({}, {dir:?})", id.as_str());
        self.record(&operation);
        self.read_result(operation, GraphRead::neighbors(&self.inner, id, dir))
    }
    delegate_read! { GraphRead;
        fn capabilities(&self) -> StoreCapabilities;
        fn count_symbols(&self, query: &SymbolQuery) -> Result<usize>;
        fn find_structural_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>>;
        fn find_symbols_by_name_prefix(&self, prefix: &str, limit: Option<usize>) -> Result<Vec<Node>>;
        fn traverse(&self, start: &SymbolId, spec: &TraversalSpec) -> Result<Subgraph>;
        fn traverse_multi(&self, starts: &[SymbolId], spec: &TraversalSpec) -> Result<Subgraph>;
        fn all_nodes(&self) -> Result<Vec<Node>>;
        fn all_edges(&self) -> Result<Vec<Edge>>;
        fn unresolved_refs_for_name(&self, name: &str) -> Result<Vec<UnresolvedRef>>;
        fn count_unresolved_refs_from(&self, from: &[SymbolId]) -> Result<Option<u64>>;
        fn file_digest(&self, file: &str) -> Result<Option<String>>;
        fn indexed_files(&self) -> Result<Vec<String>>;
        fn file_git_sha(&self, file: &str) -> Result<Option<String>>;
        fn repo_info(&self) -> Result<Option<RepoInfo>>;
        fn edge_history(&self, file: &str) -> Result<Vec<HistoricalEdge>>;
        fn file_content(&self, file: &str) -> Result<Option<String>>;
        fn file_call_refs(&self, file: &str) -> Result<Option<String>>;
        fn symbol_source(&self, node: &Node) -> Result<Option<String>>;
        fn changes_since(&self, cursor: u64) -> Result<Vec<Change>>;
        fn node_semantics(&self, symbol: &SymbolId) -> Result<Option<NodeSemantics>>;
        fn semantics_in_files(&self, files: &[&str]) -> Result<Vec<(String, SymbolId, NodeSemantics)>>;
        fn find_by_requirement(&self, requirement: &str) -> Result<Vec<Node>>;
        fn annotations(&self, symbol: &SymbolId) -> Result<Vec<Annotation>>;
        fn annotations_by_type(&self, ty: &str) -> Result<Vec<(SymbolId, Annotation)>>;
        fn annotations_stale_since(&self, cutoff: i64) -> Result<Vec<(SymbolId, Annotation)>>;
        fn symbol_epoch(&self, id: &SymbolId) -> Result<Option<u64>>;
        fn edge_supports(&self, source: &SymbolId, target: &SymbolId, kind: &EdgeKind) -> Result<Vec<EdgeSupport>>;
        fn support_generation(&self, owner: &SupportOwner) -> Result<Option<u64>>;
        fn support_owners(&self) -> Result<Vec<SupportOwnerState>>;
        fn stats(&self) -> Result<GraphStats>;
    }
}

impl GraphWrite for ObservedSqlite {
    delegate_read! { GraphWrite;
        fn can_restore_node_semantics(&self) -> bool;
    }
    delegate_write! { GraphWrite;
        fn begin_batch(&mut self) -> Result<()>;
        fn commit_batch(&mut self) -> Result<()>;
        fn upsert_nodes(&mut self, nodes: &[Node]) -> Result<()>;
        fn upsert_edges(&mut self, edges: &[Edge]) -> Result<()>;
        fn upsert_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> Result<()>;
        fn record_search_miss(&mut self, _query: &str, _searched_at: i64, _session_id: Option<&str>) -> Result<()>;
        fn remove_file(&mut self, file: &str) -> Result<()>;
        fn set_file_digest(&mut self, file: &str, digest: &str) -> Result<()>;
        fn set_repo_info(&mut self, info: &RepoInfo) -> Result<()>;
        fn set_file_content(&mut self, file: &str, text: &str) -> Result<()>;
        fn set_file_call_refs(&mut self, file: &str, refs_json: &str) -> Result<()>;
        fn prune_dangling_edges(&mut self) -> Result<usize>;
        fn log_change(&mut self, op: ChangeOp, target: &str) -> Result<()>;
        fn set_node_semantics(&mut self, symbol: &SymbolId, description: Option<&str>, requirement: Option<&str>, validation: Option<&ValidationClaim>) -> Result<()>;
        fn restore_node_semantics(&mut self, _symbol: &SymbolId, _semantics: &NodeSemantics) -> Result<()>;
        fn annotate(&mut self, symbol: &SymbolId, annotation: Annotation) -> Result<()>;
        fn delete_annotations(&mut self, symbol: &SymbolId, ty: Option<&str>, key: &str) -> Result<usize>;
        fn replace_edge_supports(&mut self, owner: &SupportOwner, generation: u64, facts: &[SupportFact]) -> Result<SupportReplacement>;
    }
}

impl GraphStoreMutExt for ObservedSqlite {
    delegate_read! { GraphStoreMutExt;
        fn meta_get_key(&self, key: &str) -> Option<String>;
        fn cache_get_key(&self, key: &str) -> Option<String>;
        fn redaction_pending(&self) -> bool;
        fn redaction_cleanup_pending(&self) -> bool;
        fn parked_relative_import_refs(&self) -> wicked_estate_core::Result<Vec<UnresolvedRef>>;
        fn parked_import_refs(&self, _file_prefix: &str) -> wicked_estate_core::Result<Vec<(String, String)>>;
    }
    delegate_write! { GraphStoreMutExt;
        fn version_bump(&mut self);
        fn meta_set_key(&mut self, key: &str, value: &str);
        fn meta_put(&mut self, key: &str, value: &str) -> wicked_estate_core::Result<()>;
        fn cache_put_key(&mut self, key: &str, value: &str);
        fn upsert_nodes_skip_fts(&mut self, nodes: &[wicked_estate_core::Node]) -> wicked_estate_core::Result<()>;
        fn bulk_rebuild_fts_for_files(&mut self, files: &[&str]) -> wicked_estate_core::Result<()>;
        fn incremental_vacuum(&mut self) -> wicked_estate_core::Result<()>;
        fn migrate_redaction(&mut self, _redact_file: &dyn Fn(&str, &str) -> String, _rules_digest: &str) -> wicked_estate_core::Result<Option<RedactionReport>>;
        fn migrate_text_redaction(&mut self) -> wicked_estate_core::Result<Option<RedactionReport>>;
        fn finish_redaction_cleanup(&mut self) -> wicked_estate_core::Result<bool>;
        fn rollback_batch(&mut self) -> wicked_estate_core::Result<()>;
        fn delete_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> wicked_estate_core::Result<usize>;
    }
}

const MAIN: &str = "import { pick } from './barrel.mjs';\nexport function run(input) { const out = pick(input); return out; }\n";
const LEFT_BARREL: &str = "export { pick } from './left.mjs';\n";
const RIGHT_BARREL: &str = "export { pick } from './right.mjs';\n";

#[derive(Clone, Copy)]
enum Fault {
    BarrelFile,
    ReverseImports,
    ImporterFile,
}

struct Fixture {
    store: ObservedSqlite,
    root: tempfile::TempDir,
    _state: tempfile::TempDir,
    db: PathBuf,
    caller: SymbolId,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("index.db");
        for (file, source) in [
            ("main.mjs", MAIN),
            ("barrel.mjs", LEFT_BARREL),
            (
                "left.mjs",
                "export function pick(value) { return value; }\n",
            ),
            (
                "right.mjs",
                "export function pick(value) { return value; }\n",
            ),
        ] {
            std::fs::write(root.path().join(file), source).unwrap();
        }
        let mut store = SqliteStore::open(&db).unwrap();
        wicked_estate::index_path(&mut store, root.path()).unwrap();
        assert!(matches!(
            wicked_estate::ensure_redacted(&mut store).unwrap(),
            wicked_estate::RedactionOutcome::Current
        ));
        assert_eq!(store.meta_get("indexing").unwrap().as_deref(), Some(""));
        if let Some(pending) = store.meta_get("index.pending_semantics").unwrap() {
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&pending).unwrap(),
                serde_json::json!([])
            );
        }
        let caller = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .find(|node| {
                node.kind == NodeKind::Function
                    && node.location.file == "main.mjs"
                    && node.name == "run"
            })
            .unwrap()
            .symbol;
        let barrel_id = Symbol::file("barrel.mjs").id();
        let barrel = store.get_node(&barrel_id).unwrap().unwrap();
        assert_eq!(
            barrel.metadata.get("js_reexports"),
            Some(&serde_json::json!([
                { "exported": "pick", "imported": "pick", "module": "./left.mjs" }
            ]))
        );
        let incoming = store.neighbors(&barrel_id, Direction::Dependents).unwrap();
        assert_eq!(
            incoming.len(),
            1,
            "one actual reverse edge isolates the read"
        );
        assert_eq!(incoming[0].kind, EdgeKind::Imports);
        assert_eq!(incoming[0].source, Symbol::file("main.mjs").id());
        assert_eq!(incoming[0].target, barrel_id);
        let recorded: Vec<UnresolvedRef> =
            serde_json::from_str(&store.file_call_refs("main.mjs").unwrap().unwrap()).unwrap();
        assert!(recorded.iter().any(|reference| {
            reference.kind == EdgeKind::Calls
                && reference.from == caller
                && reference.raw_name == "pick"
                && reference.hints["imports"]["pick"] == "./barrel.mjs"
                && reference.hints.contains_key("value_flow")
        }));
        let fixture = Self {
            store: ObservedSqlite::new(store),
            root,
            _state: state,
            db,
            caller,
        };
        fixture.assert_target("left.mjs");
        fixture
    }

    fn connection(&self) -> Connection {
        let connection = Connection::open(&self.db).unwrap();
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        connection
    }

    fn assert_target(&self, expected_file: &str) {
        let calls: Vec<_> = self
            .store
            .inner
            .all_edges()
            .unwrap()
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls && edge.source == self.caller)
            .collect();
        assert_eq!(calls.len(), 1);
        let target = self
            .store
            .inner
            .get_node(&calls[0].target)
            .unwrap()
            .unwrap();
        assert_eq!(target.location.file, expected_file);
        assert_eq!(target.kind, NodeKind::Function);
        assert_eq!(target.name, "pick");
        assert_eq!(calls[0].resolved_by, "import-map-resolver");
        assert_eq!(calls[0].confidence.get(), 0.63);
        assert_eq!(
            calls[0].provenance,
            wicked_estate_core::Provenance::ImportMap
        );
        let location = calls[0].location.as_ref().unwrap();
        let start = MAIN.find("pick(input)").unwrap();
        assert_eq!(location.file, "main.mjs");
        assert_eq!(location.span.start_byte as usize, start);
        assert_eq!(location.span.end_byte as usize, start + "pick(input)".len());
    }

    fn change_barrel(&self) {
        // No file addition/deletion, pending semantics or codegraph mode. The default
        // dependency inventory reads File payloads before the reverse-barrel preflight.
        std::fs::write(self.root.path().join("barrel.mjs"), RIGHT_BARREL).unwrap();
    }

    fn set_fault_type(&self, fault: Fault, blob: bool) {
        let connection = self.connection();
        let storage_type = if blob { "BLOB" } else { "TEXT" };
        let changed = match fault {
            Fault::BarrelFile | Fault::ImporterFile => {
                let file = if matches!(fault, Fault::BarrelFile) { "barrel.mjs" } else { "main.mjs" };
                connection.execute(
                    &format!("UPDATE nodes SET data=CAST(data AS {storage_type}) WHERE symbol=(SELECT sid FROM symbols WHERE sym=?1)"),
                    [Symbol::file(file).id().as_str()],
                ).unwrap()
            }
            Fault::ReverseImports => connection.execute(
                &format!("UPDATE edges SET data=CAST(data AS {storage_type}) WHERE source=(SELECT sid FROM symbols WHERE sym=?1) AND target=(SELECT sid FROM symbols WHERE sym=?2) AND kind=?3"),
                params![
                    Symbol::file("main.mjs").id().as_str(),
                    Symbol::file("barrel.mjs").id().as_str(),
                    serde_json::to_string(&EdgeKind::Imports).unwrap(),
                ],
            ).unwrap(),
        };
        assert_eq!(
            changed, 1,
            "only the actual writer's selected row changes SQL type"
        );
    }

    fn data_snapshot(&self) -> Vec<Vec<String>> {
        let connection = self.connection();
        // hex preserves the exact writer bytes while ignoring only the deliberate TEXT/BLOB
        // type fault. Calls, all other graph payloads, parked rows, records, digests and source
        // content are covered. Indexing/version meta are intentionally not a transaction claim.
        [
            "SELECT json_array(symbol,hex(data)) FROM nodes ORDER BY symbol",
            "SELECT json_array(source,target,kind,hex(data)) FROM edges ORDER BY source,target,kind",
            "SELECT json_array(rowid,from_sym,raw_name,kind,file,line,start_byte,end_byte) FROM unresolved_refs ORDER BY rowid",
            "SELECT json_array(path,refs) FROM file_call_refs ORDER BY path",
            "SELECT json_array(path,digest,git_sha) FROM files ORDER BY path",
            "SELECT json_array(git_sha,hex(blob)) FROM content ORDER BY git_sha",
        ].into_iter().map(|sql| {
            connection.prepare(sql).unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
                .collect::<std::result::Result<Vec<_>, _>>().unwrap()
        }).collect()
    }
}

fn exercise(fault: Fault) {
    let mut fixture = Fixture::new();
    let before = fixture.data_snapshot();
    let old_digest = fixture.store.inner.file_digest("barrel.mjs").unwrap();
    let main_digest = fixture.store.inner.file_digest("main.mjs").unwrap();
    fixture.change_barrel();
    fixture.set_fault_type(fault, true);
    assert_eq!(
        fixture.data_snapshot(),
        before,
        "the injected type change preserves writer bytes"
    );
    fixture.store.reset_observation();
    let error = wicked_estate::index_path(&mut fixture.store, fixture.root.path()).unwrap_err();
    assert!(
        matches!(&error, Error::Storage(_)),
        "authentic SQLite type/decode error: {error}"
    );
    assert!(
        error.to_string().to_ascii_lowercase().contains("blob"),
        "{error}"
    );
    let failure = fixture
        .store
        .failure
        .borrow()
        .clone()
        .expect("the first invalidation read returns the SQLite error");
    let inventory = format!(
        "find_symbols({:?})",
        [
            NodeKind::File,
            NodeKind::Other(wicked_estate_extract::embedded::REGION_KIND.to_string()),
        ]
    );
    let barrel = format!("get_node({})", Symbol::file("barrel.mjs").id().as_str());
    let reverse = format!(
        "neighbors({}, Dependents)",
        Symbol::file("barrel.mjs").id().as_str()
    );
    let expected = match fault {
        Fault::BarrelFile | Fault::ImporterFile => vec![inventory],
        Fault::ReverseImports => vec![inventory, barrel, reverse],
    };
    assert_eq!(failure.operation, *expected.last().unwrap());
    assert_eq!(
        failure.error,
        error.to_string(),
        "the read's original error is returned unchanged"
    );
    let observed = fixture.store.calls.borrow().clone();
    let relevant: Vec<_> = observed
        .iter()
        .filter(|call| {
            call.starts_with("find_symbols(")
                || call.starts_with("get_node(")
                || call.starts_with("neighbors(")
        })
        .cloned()
        .collect();
    assert_eq!(
        relevant, expected,
        "no earlier unrelated node/edge read consumes this fault"
    );
    assert_eq!(
        &observed[failure.calls_at_failure..],
        &["rollback_batch".to_string()],
        "return immediately through index_path_with's existing rollback; no later all_nodes/read/write may mask the error"
    );
    assert_eq!(
        fixture.data_snapshot(),
        before,
        "no call, record, digest, source or graph payload changes"
    );
    assert_eq!(
        fixture
            .store
            .inner
            .file_content("barrel.mjs")
            .unwrap()
            .as_deref(),
        Some(LEFT_BARREL)
    );
    assert!(
        fixture
            .store
            .inner
            .meta_get("indexing")
            .unwrap()
            .is_some_and(|value| !value.is_empty())
    );

    fixture.set_fault_type(fault, false);
    assert_eq!(
        fixture.data_snapshot(),
        before,
        "repair restores the original actual writer row"
    );
    fixture.assert_target("left.mjs");
    fixture.store.reset_observation();
    // A failed index retains its normal interruption marker; retry may fully rebuild. This
    // proves successful repair/retry, not that retry necessarily repeats the incremental walk.
    wicked_estate::index_path(&mut fixture.store, fixture.root.path()).unwrap();
    assert!(fixture.store.failure.borrow().is_none());
    fixture.assert_target("right.mjs");
    assert_ne!(
        fixture.store.inner.file_digest("barrel.mjs").unwrap(),
        old_digest
    );
    assert_eq!(
        fixture.store.inner.file_digest("main.mjs").unwrap(),
        main_digest
    );
    assert_eq!(
        fixture
            .store
            .inner
            .file_content("barrel.mjs")
            .unwrap()
            .as_deref(),
        Some(RIGHT_BARREL)
    );
    assert_eq!(
        fixture.store.inner.meta_get("indexing").unwrap().as_deref(),
        Some("")
    );
}

#[test]
fn changed_barrel_file_decode_error_returns_before_invalidation_mutations_715() {
    exercise(Fault::BarrelFile);
}

#[test]
fn reverse_imports_decode_error_returns_before_invalidation_mutations_715() {
    exercise(Fault::ReverseImports);
}

#[test]
fn upstream_importer_file_decode_error_returns_before_invalidation_mutations_715() {
    exercise(Fault::ImporterFile);
}
