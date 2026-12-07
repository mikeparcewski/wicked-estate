//! Real extractor/indexer/SQLite controls for bounded re-export refusal (#715).

use wicked_estate_core::{Edge, EdgeKind, GraphRead, Node, NodeKind, Provenance};
use wicked_estate_store::SqliteStore;

struct Fixture {
    store: SqliteStore,
    _root: tempfile::TempDir,
}

fn indexed(files: &[(&str, &str)]) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    for (relative, source) in files {
        let path = root.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    let mut store = SqliteStore::in_memory().unwrap();
    wicked_estate::index_path(&mut store, root.path()).unwrap();
    Fixture { store, _root: root }
}

fn function(store: &SqliteStore, file: &str, name: &str) -> Node {
    let found: Vec<_> = store
        .all_nodes()
        .unwrap()
        .into_iter()
        .filter(|node| {
            node.kind == NodeKind::Function && node.location.file == file && node.name == name
        })
        .collect();
    assert_eq!(found.len(), 1, "one actual function {file}::{name}");
    found[0].clone()
}

fn file_node(store: &SqliteStore, file: &str) -> Node {
    let found: Vec<_> = store
        .all_nodes()
        .unwrap()
        .into_iter()
        .filter(|node| node.kind == NodeKind::File && node.location.file == file)
        .collect();
    assert_eq!(found.len(), 1, "one actual File node {file}");
    found[0].clone()
}

fn calls(store: &SqliteStore, caller: &Node) -> Vec<Edge> {
    store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| edge.kind == EdgeKind::Calls && edge.source == caller.symbol)
        .collect()
}

fn assert_bound(store: &SqliteStore, caller_name: &str, target_file: &str, name: &str) {
    let caller = function(store, "main.mjs", caller_name);
    let target = function(store, target_file, name);
    let edges = calls(store, &caller);
    assert_eq!(edges.len(), 1, "one exact edge, without deduplication");
    let edge = &edges[0];
    assert_eq!(edge.target, target.symbol);
    assert_eq!(edge.resolved_by, "import-map-resolver");
    assert_eq!(edge.provenance, Provenance::ImportMap);
    assert_eq!(edge.confidence.get(), 0.63);
    assert_eq!(
        edge.metadata.get("via"),
        Some(&serde_json::json!("import-map"))
    );
    let source = store.file_content("main.mjs").unwrap().unwrap();
    let expression = format!("{name}()");
    let start = source.find(&expression).unwrap();
    assert_eq!(source.match_indices(&expression).count(), 1);
    let location = edge.location.as_ref().unwrap();
    assert_eq!(location.file, "main.mjs");
    assert_eq!(location.span.start_byte as usize, start);
    assert_eq!(location.span.end_byte as usize, start + expression.len());
    assert!(
        store
            .unresolved_refs_for_name(name)
            .unwrap()
            .iter()
            .all(|reference| reference.from != caller.symbol || reference.kind != EdgeKind::Calls)
    );
}

fn assert_released_pick(store: &SqliteStore, target_file: &str) {
    // 0.39.1 parity, Known limit W5: the bounded route miss retains released name resolution.
    let caller = function(store, "main.mjs", "run");
    let target = function(store, target_file, "pick");
    let edges = calls(store, &caller);
    assert_eq!(edges.len(), 1, "one exact released Calls edge");
    let edge = &edges[0];
    assert_eq!(edge.source, caller.symbol);
    assert_eq!(edge.target, target.symbol);
    assert_eq!(edge.resolved_by, "scoped-name-resolver");
    assert_eq!(edge.provenance, Provenance::ImportMap);
    assert_eq!(edge.confidence.get(), 0.62);
    assert_eq!(
        serde_json::to_value(&edge.metadata).unwrap(),
        serde_json::json!({"scope": "same-dir"})
    );
    let source = store.file_content("main.mjs").unwrap().unwrap();
    let start = source.find("pick()").unwrap();
    assert_eq!(source.match_indices("pick()").count(), 1);
    let end = start + "pick()".len();
    let location = edge.location.as_ref().unwrap();
    assert_eq!(location.file, "main.mjs");
    assert_eq!(location.span.start_byte as usize, start);
    assert_eq!(location.span.end_byte as usize, end);
    assert_eq!(
        location.span.start_line as usize,
        source[..start].bytes().filter(|b| *b == b'\n').count()
    );
    assert_eq!(
        location.span.end_line as usize,
        source[..end].bytes().filter(|b| *b == b'\n').count()
    );
    assert_eq!(
        location.span.start_col as usize,
        source[..start].rsplit('\n').next().unwrap().len()
    );
    assert_eq!(
        location.span.end_col as usize,
        source[..end].rsplit('\n').next().unwrap().len()
    );
    assert!(
        store
            .unresolved_refs_for_name("pick")
            .unwrap()
            .iter()
            .all(|r| r.from != caller.symbol || r.kind != EdgeKind::Calls)
    );
}

#[test]
fn reexport_depth_limit_refuses_long_chain_and_keeps_short_chain_715() {
    for (depth, should_bind) in [(3, true), (40, false)] {
        let mut sources = vec![
            (
                "main.mjs".to_string(),
                "import { pick } from './hop-00.mjs'; export function run() { pick(); }\n"
                    .to_string(),
            ),
            (
                "leaf.mjs".to_string(),
                "export function pick() {}\n".to_string(),
            ),
        ];
        for step in 0..depth {
            let next = if step + 1 == depth {
                "leaf.mjs".to_string()
            } else {
                format!("hop-{:02}.mjs", step + 1)
            };
            sources.push((
                format!("hop-{step:02}.mjs"),
                format!("export {{ pick }} from './{next}';\n"),
            ));
        }
        let borrowed: Vec<_> = sources
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        let fixture = indexed(&borrowed);
        // Assert every hop came through the extractor/File writer, not synthetic metadata.
        for step in 0..depth {
            let file = file_node(&fixture.store, &format!("hop-{step:02}.mjs"));
            let next = if step + 1 == depth {
                "leaf.mjs".to_string()
            } else {
                format!("hop-{:02}.mjs", step + 1)
            };
            assert_eq!(
                file.metadata.get("js_reexports"),
                Some(&serde_json::json!([
                    { "exported": "pick", "imported": "pick", "module": format!("./{next}") }
                ]))
            );
            assert!(!file.metadata.contains_key("js_reexports_incomplete"));
        }
        function(&fixture.store, "leaf.mjs", "pick");
        if should_bind {
            assert_bound(&fixture.store, "run", "leaf.mjs", "pick");
        } else {
            // 0.39.1 parity, Known limit W5.
            assert_released_pick(&fixture.store, "leaf.mjs");
        }
    }
}

#[test]
fn namespace_reexport_shadows_only_its_name_in_a_wildcard_barrel_715() {
    let fixture = indexed(&[
        (
            "main.mjs",
            "import { pick, good } from './barrel.mjs'; export function run() { pick(); } export function ok() { good(); }\n",
        ),
        (
            "barrel.mjs",
            "export * from './values.mjs'; export * as pick from './namespace.mjs';\n",
        ),
        (
            "values.mjs",
            "export function pick() {} export function good() {}\n",
        ),
        ("namespace.mjs", "export function inside() {}\n"),
    ]);
    let barrel = file_node(&fixture.store, "barrel.mjs");
    assert_eq!(
        barrel.metadata.get("js_reexports"),
        Some(&serde_json::json!([
            { "exported": "*", "imported": "*", "module": "./values.mjs" },
            { "exported": "pick", "imported": null, "module": "./namespace.mjs" }
        ]))
    );
    assert!(!barrel.metadata.contains_key("js_reexports_incomplete"));
    // 0.39.1 parity, Known limit W5.
    assert_released_pick(&fixture.store, "values.mjs");
    assert_bound(&fixture.store, "ok", "values.mjs", "good");
}

#[test]
fn escaped_runtime_reexport_blocks_wildcard_traversal_but_keeps_direct_target_715() {
    let fixture = indexed(&[
        (
            "main.mjs",
            "import { pick, local } from './barrel.mjs'; export function run() { pick(); } export function ok() { local(); }\n",
        ),
        (
            "barrel.mjs",
            r#"export function local() {} export { actual as "\u0070ick" } from './hidden.mjs'; export * from './values.mjs';"#,
        ),
        ("hidden.mjs", "export function actual() {}\n"),
        ("values.mjs", "export function pick() {}\n"),
    ]);
    let barrel = file_node(&fixture.store, "barrel.mjs");
    assert_eq!(
        barrel.metadata.get("js_reexports_incomplete"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(
        barrel.metadata.get("js_reexports"),
        Some(&serde_json::json!([
            { "exported": "*", "imported": "*", "module": "./values.mjs" }
        ]))
    );
    // 0.39.1 parity, Known limit W5.
    assert_released_pick(&fixture.store, "values.mjs");
    assert_bound(&fixture.store, "ok", "barrel.mjs", "local");
}

#[test]
fn unavailable_wildcard_branch_prevents_a_unique_target_guess_715() {
    for branch_available in [false, true] {
        let mut files = vec![
            (
                "main.mjs",
                "import { pick } from './barrel.mjs'; export function run() { pick(); }\n",
            ),
            (
                "barrel.mjs",
                "export * from './available.mjs'; export * from './other.mjs';\n",
            ),
            ("available.mjs", "export function pick() {}\n"),
        ];
        if branch_available {
            files.push(("other.mjs", "export function different() {}\n"));
        }
        let fixture = indexed(&files);
        let barrel = file_node(&fixture.store, "barrel.mjs");
        assert_eq!(
            barrel.metadata.get("js_reexports"),
            Some(&serde_json::json!([
                { "exported": "*", "imported": "*", "module": "./available.mjs" },
                { "exported": "*", "imported": "*", "module": "./other.mjs" }
            ]))
        );
        assert!(!barrel.metadata.contains_key("js_reexports_incomplete"));
        function(&fixture.store, "available.mjs", "pick");
        if branch_available {
            assert_bound(&fixture.store, "run", "available.mjs", "pick");
        } else {
            assert!(
                fixture
                    .store
                    .all_nodes()
                    .unwrap()
                    .iter()
                    .all(|node| node.location.file != "other.mjs")
            );
            // 0.39.1 parity, Known limit W5.
            assert_released_pick(&fixture.store, "available.mjs");
        }
    }
}

#[test]
fn reexport_state_limit_refuses_wide_same_leaf_graph_and_keeps_narrow_graph_715() {
    for (width, should_bind) in [(3, true), (260, false)] {
        let mut sources = vec![
            (
                "main.mjs".to_string(),
                "import { pick } from './barrel.mjs'; export function run() { pick(); }\n"
                    .to_string(),
            ),
            (
                "leaf.mjs".to_string(),
                "export function pick() {}\n".to_string(),
            ),
        ];
        // The first route can produce the target immediately. The remaining distinct states
        // still require traversal before uniqueness is known, even though all reach that leaf.
        let mut barrel = "export * from './leaf.mjs';\n".to_string();
        for branch in 1..width {
            let path = format!("branch-{branch:03}.mjs");
            barrel.push_str(&format!("export * from './{path}';\n"));
            sources.push((path, "export { pick } from './leaf.mjs';\n".to_string()));
        }
        sources.push(("barrel.mjs".to_string(), barrel));
        let borrowed: Vec<_> = sources
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        let fixture = indexed(&borrowed);
        let barrel = file_node(&fixture.store, "barrel.mjs");
        let routes = barrel.metadata["js_reexports"].as_array().unwrap();
        assert_eq!(routes.len(), width);
        for (branch, route) in routes.iter().enumerate() {
            let module = if branch == 0 {
                "./leaf.mjs".to_string()
            } else {
                format!("./branch-{branch:03}.mjs")
            };
            assert_eq!(
                route,
                &serde_json::json!({
                    "exported": "*", "imported": "*", "module": module
                })
            );
        }
        assert!(!barrel.metadata.contains_key("js_reexports_incomplete"));
        let nodes = fixture.store.all_nodes().unwrap();
        let branches: Vec<_> = nodes
            .iter()
            .filter(|node| node.kind == NodeKind::File && node.location.file.starts_with("branch-"))
            .collect();
        assert_eq!(branches.len(), width - 1);
        for branch in branches {
            assert_eq!(
                branch.metadata.get("js_reexports"),
                Some(&serde_json::json!([
                    { "exported": "pick", "imported": "pick", "module": "./leaf.mjs" }
                ]))
            );
            assert!(!branch.metadata.contains_key("js_reexports_incomplete"));
        }
        function(&fixture.store, "leaf.mjs", "pick");
        if should_bind {
            assert_bound(&fixture.store, "run", "leaf.mjs", "pick");
        } else {
            // 0.39.1 parity, Known limit W5.
            assert_released_pick(&fixture.store, "leaf.mjs");
        }
    }
}
