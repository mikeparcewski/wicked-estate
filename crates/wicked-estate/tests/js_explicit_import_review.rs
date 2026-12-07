//! R-A counterexamples through index_path/index_path_as and the real SQLite writer (#711).

use wicked_estate_core::{
    Edge, EdgeKind, GraphRead, GraphWrite, Node, NodeKind, Provenance, SymbolId, UnresolvedRef,
};
use wicked_estate_store::SqliteStore;

struct Fixture {
    store: SqliteStore,
    root: tempfile::TempDir,
    label: Option<&'static str>,
}

impl Fixture {
    fn new(files: &[(&str, &str)], label: Option<&'static str>) -> Self {
        let fixture = Self {
            store: SqliteStore::in_memory().unwrap(),
            root: tempfile::tempdir().unwrap(),
            label,
        };
        for (file, text) in files {
            fixture.write(file, text);
        }
        let mut fixture = fixture;
        fixture.index();
        fixture
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.root.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn index(&mut self) {
        wicked_estate::index_path_as(&mut self.store, self.root.path(), self.label).unwrap();
    }
}

fn definition(store: &SqliteStore, file: &str, name: &str, kind: NodeKind) -> Node {
    let mut nodes: Vec<_> = store
        .all_nodes()
        .unwrap()
        .into_iter()
        .filter(|node| {
            node.location.file == file
                && node.name == name
                && node.kind == kind
                && wicked_estate_core::is_structural_symbol(node)
        })
        .collect();
    assert_eq!(
        nodes.len(),
        1,
        "one exact definition: {file}::{name} {kind:?}"
    );
    nodes.remove(0)
}

fn calls(store: &SqliteStore, caller: &SymbolId) -> Vec<Edge> {
    store
        .all_edges()
        .unwrap()
        .into_iter()
        .filter(|edge| edge.kind == EdgeKind::Calls && edge.source == *caller)
        .collect()
}

fn assert_call_site(store: &SqliteStore, edge: &Edge, file: &str, expression: &str) {
    let source = store.file_content(file).unwrap().unwrap();
    assert_eq!(source.match_indices(expression).count(), 1);
    let start = source.find(expression).unwrap();
    let end = start + expression.len();
    let location = edge.location.as_ref().expect("Calls retain their site");
    assert_eq!(location.file, file);
    // Backfilled edges retain the seven-column parked site; nonpersisted columns are zero.
    assert_eq!(location.span.start_byte as usize, start);
    assert_eq!(location.span.end_byte as usize, end);
    assert_eq!(
        location.span.start_line as usize,
        source[..start].bytes().filter(|b| *b == b'\n').count()
    );
}

fn assert_exact_call(
    store: &SqliteStore,
    caller: &Node,
    target: &Node,
    expression: &str,
    imported: bool,
) {
    let edges = calls(store, &caller.symbol);
    assert_eq!(
        edges.len(),
        1,
        "one edge, without file-level deduplication: {edges:?}"
    );
    let edge = &edges[0];
    assert_eq!(edge.source, caller.symbol);
    assert_eq!(edge.target, target.symbol);
    let stored_target = store.get_node(&edge.target).unwrap().unwrap();
    assert_eq!(stored_target.name, target.name);
    assert_eq!(stored_target.kind, target.kind);
    assert_eq!(stored_target.location, target.location);
    assert_call_site(store, edge, &caller.location.file, expression);
    assert_eq!(edge.provenance, Provenance::ImportMap);
    if imported {
        assert_eq!(edge.resolved_by, "import-map-resolver");
        assert_eq!(edge.confidence.get(), 0.63);
        assert_eq!(
            edge.metadata.get("via").and_then(|v| v.as_str()),
            Some("import-map")
        );
    } else {
        assert_eq!(edge.resolved_by, "scoped-name-resolver");
        assert_eq!(edge.confidence.get(), 0.65);
        assert_eq!(
            edge.metadata.get("scope").and_then(|v| v.as_str()),
            Some("same-file")
        );
    }
}

fn parked(store: &SqliteStore, caller: &SymbolId, raw_name: &str) -> Vec<UnresolvedRef> {
    store
        .unresolved_refs_for_name(raw_name)
        .unwrap()
        .into_iter()
        .filter(|reference| reference.kind == EdgeKind::Calls && reference.from == *caller)
        .collect()
}

fn parked_keys(refs: Vec<UnresolvedRef>) -> Vec<String> {
    let mut keys: Vec<_> = refs
        .into_iter()
        .map(|r| {
            assert!(r.hints.is_empty());
            serde_json::to_string(&(
                r.from,
                r.raw_name,
                r.kind,
                r.location.file,
                r.location.span.start_line,
                r.location.span.start_byte,
                r.location.span.end_byte,
            ))
            .unwrap()
        })
        .collect();
    keys.sort();
    keys
}

#[test]
fn a_member_call_keeps_its_class_method_despite_a_same_named_import_711() {
    let fixture = Fixture::new(
        &[
            (
                "main.js",
                "import { pick } from './x.js';\nexport class C { pick() { return 1; } run() { return this.pick(); } }\n",
            ),
            ("x.js", "export function pick() { return 2; }\n"),
        ],
        None,
    );
    let caller = definition(&fixture.store, "main.js", "run", NodeKind::Method);
    let target = definition(&fixture.store, "main.js", "pick", NodeKind::Method);
    assert_exact_call(&fixture.store, &caller, &target, "this.pick()", false);
}

#[test]
fn recovered_member_context_does_not_turn_a_property_into_an_import_binding_711() {
    let mut fixture = Fixture::new(
        &[(
            "main.js",
            "import { pick } from './x.js';\nexport class C { run() { return this.pick(); } }\n",
        )],
        None,
    );
    let caller = definition(&fixture.store, "main.js", "run", NodeKind::Method);
    assert_eq!(parked(&fixture.store, &caller.symbol, "pick").len(), 1);
    let digest = fixture.store.file_digest("main.js").unwrap();
    // Adding distinct candidates forces name backfill for the unchanged caller.
    // With no receiver-aware method match, the two equal directory candidates must park;
    // the unrelated imported function must not gain priority from the property spelling.
    fixture.write("x.js", "export function pick() { return 2; }\n");
    fixture.write("other.js", "export function pick() { return 3; }\n");
    let original = parked_keys(parked(&fixture.store, &caller.symbol, "pick"));
    fixture.index();
    assert!(calls(&fixture.store, &caller.symbol).is_empty());
    assert_eq!(
        parked_keys(parked(&fixture.store, &caller.symbol, "pick")),
        original
    );
    assert_eq!(fixture.store.file_digest("main.js").unwrap(), digest);
}

#[test]
fn an_explicit_import_cannot_escape_and_reenter_the_same_repository_label_711() {
    let mut fixture = Fixture::new(
        &[
            (
                "main.js",
                "import { pick as choose } from '../app/lib/x.js';\nexport function useOutside(input) { const out = choose(input); return out; }\n",
            ),
            (
                "lib/x.js",
                "export function pick(value) { return value; }\n",
            ),
        ],
        Some("app"),
    );
    let caller = definition(
        &fixture.store,
        "app/main.js",
        "useOutside",
        NodeKind::Function,
    );
    assert!(calls(&fixture.store, &caller.symbol).is_empty());
    let original = parked_keys(parked(
        &fixture.store,
        &caller.symbol,
        "import-alias:choose:pick",
    ));
    assert_eq!(original.len(), 1);
    fixture.index();
    assert!(calls(&fixture.store, &caller.symbol).is_empty());
    assert_eq!(
        parked_keys(parked(
            &fixture.store,
            &caller.symbol,
            "import-alias:choose:pick"
        )),
        original
    );
}

#[test]
fn an_ordinary_labelled_explicit_import_binds_its_exact_export_711() {
    let fixture = Fixture::new(
        &[
            (
                "main.js",
                "import { pick as choose } from './lib/x.js';\nexport function useInside(input) { const out = choose(input); return out; }\n",
            ),
            (
                "lib/x.js",
                "export function pick(value) { return value; }\n",
            ),
        ],
        Some("app"),
    );
    let caller = definition(
        &fixture.store,
        "app/main.js",
        "useInside",
        NodeKind::Function,
    );
    let target = definition(&fixture.store, "app/lib/x.js", "pick", NodeKind::Function);
    assert_exact_call(&fixture.store, &caller, &target, "choose(input)", true);
}

#[test]
fn a_missing_original_export_cannot_bind_the_importers_local_alias_name_711() {
    let mut fixture = Fixture::new(
        &[
            (
                "main.js",
                "import { missing as pick } from './x.js';\nexport function useAlias(input) { const out = pick(input); return out; }\n",
            ),
            ("x.js", "export function pick(value) { return value; }\n"),
        ],
        None,
    );
    let caller = definition(&fixture.store, "main.js", "useAlias", NodeKind::Function);
    assert!(calls(&fixture.store, &caller.symbol).is_empty());
    let original = parked_keys(parked(
        &fixture.store,
        &caller.symbol,
        "import-alias:pick:missing",
    ));
    assert_eq!(original.len(), 1);
    fixture.index();
    assert!(calls(&fixture.store, &caller.symbol).is_empty());
    assert_eq!(
        parked_keys(parked(
            &fixture.store,
            &caller.symbol,
            "import-alias:pick:missing"
        )),
        original
    );
}

#[test]
fn an_explicit_constructor_call_keeps_the_class_target_711() {
    let fixture = Fixture::new(
        &[
            (
                "main.js",
                "import { Widget } from './widget.js';\nexport function makeWidget() { return new Widget(); }\n",
            ),
            ("widget.js", "export class Widget {}\n"),
        ],
        None,
    );
    let caller = definition(&fixture.store, "main.js", "makeWidget", NodeKind::Function);
    let target = definition(&fixture.store, "widget.js", "Widget", NodeKind::Class);
    assert_exact_call(&fixture.store, &caller, &target, "new Widget()", true);
}

#[test]
fn explicit_function_valued_constant_and_variable_bindings_remain_call_targets_711() {
    // Function expressions avoid the query's additional Function capture for arrow bindings.
    for (declaration, expected_kind) in [("const", NodeKind::Constant), ("let", NodeKind::Variable)]
    {
        let exported =
            format!("export {declaration} pick = function(value) {{ return value; }};\n");
        let fixture = Fixture::new(
            &[
                (
                    "main.js",
                    "import { pick } from './x.js';\nexport function useBinding(input) { const out = pick(input); return out; }\n",
                ),
                ("x.js", &exported),
            ],
            None,
        );
        let caller = definition(&fixture.store, "main.js", "useBinding", NodeKind::Function);
        let target = definition(&fixture.store, "x.js", "pick", expected_kind);
        assert_exact_call(&fixture.store, &caller, &target, "pick(input)", true);
    }
}

#[test]
fn a_new_higher_priority_file_without_the_export_invalidates_the_fallback_call_711() {
    // Exact source bytes from the captured published 0.39.1 priority sequence.
    const MAIN: &str = include_str!("fixtures/js-explicit-priority/main.js");
    const FALLBACK: &str = include_str!("fixtures/js-explicit-priority/x.ts");
    const HIGHER: &str = include_str!("fixtures/js-explicit-priority/x.js");
    let mut fixture = Fixture::new(&[("main.js", MAIN), ("x.ts", FALLBACK)], None);
    let caller = definition(&fixture.store, "main.js", "usePick", NodeKind::Function);
    let target = definition(&fixture.store, "x.ts", "pick", NodeKind::Function);
    let initial = calls(&fixture.store, &caller.symbol);
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].source, caller.symbol);
    assert_eq!(initial[0].target, target.symbol);
    assert_call_site(&fixture.store, &initial[0], "main.js", "pick(input)");
    assert_eq!(initial[0].provenance, Provenance::ImportMap);
    if initial[0].resolved_by == "scoped-name-resolver" {
        // Published 0.39.1 capture: exact fallback binding, ImportMap/0.62/same-dir.
        // This baseline setup is accepted only here so RED reaches the file-priority policy.
        assert_eq!(initial[0].confidence.get(), 0.62);
        assert_eq!(
            initial[0].metadata.get("scope").and_then(|v| v.as_str()),
            Some("same-dir")
        );
    } else {
        assert_eq!(initial[0].resolved_by, "import-map-resolver");
        assert_eq!(initial[0].confidence.get(), 0.63);
        assert_eq!(
            initial[0].metadata.get("via").and_then(|v| v.as_str()),
            Some("import-map")
        );
    }
    let digest = fixture.store.file_digest("main.js").unwrap();
    let recorded = fixture.store.file_call_refs("main.js").unwrap();
    fixture.write("x.js", HIGHER);
    fixture.index();
    // 0.39.1 parity, Known limit W5: the exportless higher-priority file triggers
    // the released name tiers, including their exact call-derived argument/result flows.
    let assert_released = |store: &SqliteStore| {
        let edges = calls(store, &caller.symbol);
        assert_eq!(edges.len(), 1, "one published-baseline call: {edges:?}");
        let edge = &edges[0];
        assert_eq!(edge.source, caller.symbol);
        assert_eq!(edge.target, target.symbol);
        assert_call_site(store, edge, "main.js", "pick(input)");
        assert_eq!(edge.resolved_by, "scoped-name-resolver");
        assert_eq!(edge.provenance, Provenance::ImportMap);
        assert_eq!(edge.confidence.get(), 0.62);
        assert_eq!(
            edge.metadata.get("scope").and_then(|value| value.as_str()),
            Some("same-dir")
        );
        assert!(parked(store, &caller.symbol, "pick").is_empty());
        let mut flows: Vec<_> = store
            .all_edges()
            .unwrap()
            .into_iter()
            .filter(|flow| {
                flow.kind == EdgeKind::Other("flows_to".into()) && flow.location == edge.location
            })
            .collect();
        assert_eq!(
            flows.len(),
            2,
            "published call argument and result: {flows:?}"
        );
        for (construct, source, target) in [
            (
                "call_argument",
                format!("value synthetic {}:param:value:", target.symbol),
                format!("value synthetic {}:param:input:", caller.symbol),
            ),
            (
                "call_result",
                format!("value synthetic {}:local:out:", caller.symbol),
                format!("value synthetic {}:return:value:", target.symbol),
            ),
        ] {
            let matching: Vec<_> = flows
                .iter()
                .filter(|flow| flow.source.as_str() == source && flow.target.as_str() == target)
                .collect();
            assert_eq!(matching.len(), 1, "one exact {construct} flow");
            let flow = matching[0];
            assert_eq!(flow.resolved_by, "scoped-name-resolver");
            assert_eq!(flow.provenance, Provenance::ImportMap);
            assert_eq!(flow.confidence.get(), 0.62);
            assert_eq!(flow.metadata["constructs"], serde_json::json!([construct]));
            assert_eq!(
                flow.metadata["flow_evidence"],
                serde_json::json!(["call_derived"])
            );
            assert_eq!(
                flow.metadata["flow_semantics"],
                serde_json::json!(["value_preserving"])
            );
        }
        flows.sort_by(|a, b| (&a.source, &a.target).cmp(&(&b.source, &b.target)));
        (edges, flows)
    };
    let incremental = assert_released(&fixture.store);
    assert_eq!(fixture.store.file_digest("main.js").unwrap(), digest);
    assert_eq!(fixture.store.file_call_refs("main.js").unwrap(), recorded);
    let mut full = SqliteStore::in_memory().unwrap();
    wicked_estate::index_path(&mut full, fixture.root.path()).unwrap();
    assert_eq!(assert_released(&full), incremental);
    fixture.index();
    assert_eq!(assert_released(&fixture.store), incremental);
    fixture.store.clear_file_digests().unwrap();
    fixture.index();
    assert_eq!(assert_released(&fixture.store), incremental);
}

#[test]
fn actual_0391_member_records_cannot_resurrect_import_associations_711() {
    const SOURCE: &str = include_str!("fixtures/js-explicit-old-member/main.js");
    const RECORDS: &str = include_str!("fixtures/js-explicit-old-member/file-call-refs.json");
    const ROWS: &str = include_str!("fixtures/js-explicit-old-member/parked-seven-columns.json");
    // Existing targets keep the later probe independent of newly-satisfiable import paths.
    let mut fixture = Fixture::new(
        &[
            ("main.js", SOURCE),
            (
                "lib/target.js",
                "export function pick(value) { return value; }\nexport function actual(value) { return value; }\n",
            ),
            (
                "other.js",
                "export function pick(value) { return value; }\nexport function choose(value) { return value; }\n",
            ),
            (
                "second.js",
                "export function pick(value) { return value + 1; }\nexport function choose(value) { return value + 1; }\n",
            ),
        ],
        None,
    );
    let caller = definition(&fixture.store, "main.js", "run", NodeKind::Method);
    let legacy: Vec<UnresolvedRef> = serde_json::from_str(RECORDS).unwrap();
    let old_rows: Vec<serde_json::Value> = serde_json::from_str(ROWS).unwrap();
    assert_eq!(legacy.len(), 2);
    let current: Vec<_> = ["pick", "choose", "import-alias:choose:actual"]
        .into_iter()
        .flat_map(|name| parked(&fixture.store, &caller.symbol, name))
        .collect();
    assert_eq!(current.len(), 2);
    for old in &legacy {
        assert_eq!(
            old.from, caller.symbol,
            "the archived writer and current extractor agree on owner"
        );
        assert!(
            current.iter().any(|r| {
                r.location.file == old.location.file
                    && r.location.span.start_line == old.location.span.start_line
                    && r.location.span.start_byte == old.location.span.start_byte
                    && r.location.span.end_byte == old.location.span.end_byte
            }),
            "each legacy record is a real current physical call site"
        );
        assert!(
            old_rows.iter().any(|row| {
                row["from"] == old.from.0
                    && row["raw_name"] == old.raw_name
                    && row["kind"] == serde_json::to_string(&old.kind).unwrap()
                    && row["file"] == old.location.file
                    && row["line"] == old.location.span.start_line
                    && row["start_byte"] == old.location.span.start_byte
                    && row["end_byte"] == old.location.span.end_byte
            }),
            "the exact seven columns were emitted by the published 0.39.1 CLI"
        );
    }
    // Rehydrate only captured wire rows through the public writer; all graph nodes came
    // from index_path. The archived byte-for-byte record deliberately carries the old bug.
    fixture.store.delete_unresolved_refs(&current).unwrap();
    fixture.store.upsert_unresolved_refs(&legacy).unwrap();
    fixture
        .store
        .set_file_call_refs("main.js", RECORDS)
        .unwrap();
    let original_pick = parked_keys(parked(&fixture.store, &caller.symbol, "pick"));
    let original_alias = parked_keys(parked(
        &fixture.store,
        &caller.symbol,
        "import-alias:choose:actual",
    ));
    assert_eq!(original_pick.len(), 1);
    assert_eq!(original_alias.len(), 1);
    // A plain name probe discovers the stale direct-member row without changing its
    // import target's file existence or forcing extraction of the caller.
    fixture.write(
        "probe.js",
        "export function pick(value) { return value + 2; }\n",
    );
    fixture.index();
    assert!(
        calls(&fixture.store, &caller.symbol).is_empty(),
        "an old member hint cannot justify a target in the imported module"
    );
    assert_eq!(
        parked_keys(parked(&fixture.store, &caller.symbol, "pick")),
        original_pick
    );
    // This is preservation coverage: plain name probes alone do not discover encoded aliases.
    assert_eq!(
        parked_keys(parked(
            &fixture.store,
            &caller.symbol,
            "import-alias:choose:actual"
        )),
        original_alias
    );
    assert_eq!(
        fixture.store.file_call_refs("main.js").unwrap().as_deref(),
        Some(RECORDS)
    );
    let changed = SOURCE.replace("export class Caller {", "export class Caller {\n    pick(value) { return value; }\n    choose(value) { return value; }");
    fixture.write("main.js", &changed);
    fixture.index();
    let edges = calls(&fixture.store, &caller.symbol);
    assert_eq!(
        edges.len(),
        2,
        "real extraction binds both methods and replaces stale parked rows"
    );
    for (name, expression) in [
        ("pick", "this.pick(input)"),
        ("choose", "this.choose(input)"),
    ] {
        let target = definition(&fixture.store, "main.js", name, NodeKind::Method);
        let matching: Vec<_> = edges
            .iter()
            .filter(|edge| edge.target == target.symbol)
            .collect();
        assert_eq!(matching.len(), 1);
        assert_call_site(&fixture.store, matching[0], "main.js", expression);
        assert_eq!(matching[0].resolved_by, "scoped-name-resolver");
        assert_eq!(matching[0].provenance, Provenance::ImportMap);
        assert_eq!(matching[0].confidence.get(), 0.65);
        assert_eq!(
            matching[0].metadata.get("scope").and_then(|v| v.as_str()),
            Some("same-file")
        );
    }
    for name in ["pick", "choose", "import-alias:choose:actual"] {
        assert!(parked(&fixture.store, &caller.symbol, name).is_empty());
    }
}

#[test]
fn explicit_import_calls_follow_tsx_and_module_extension_remaps_711() {
    // These are the configured IMPORTER-language remaps, including literal twins.
    // Twin exports deliberately have different names so this remains independent of #709.
    for (importer, spec, selected, export, twin_export, caller_language, target_language) in [
        (
            "main.tsx",
            "./lib/plain.js",
            "lib/plain.ts",
            "pickTsx",
            "plainJsOnly",
            "tsx",
            "typescript",
        ),
        (
            "main.ts",
            "./lib/module.mjs",
            "lib/module.mts",
            "pickModule",
            "moduleJsOnly",
            "typescript",
            "typescript",
        ),
        (
            "main.ts",
            "./lib/common.cjs",
            "lib/common.cts",
            "pickCommon",
            "commonJsOnly",
            "typescript",
            "typescript",
        ),
        (
            "main.tsx",
            "./lib/view.jsx",
            "lib/view.tsx",
            "pickView",
            "viewJsOnly",
            "tsx",
            "tsx",
        ),
    ] {
        // The TSX rows parse actual JSX; the intrinsic element adds no Calls candidate.
        let jsx = if caller_language == "tsx" {
            "const marker = <span />; "
        } else {
            ""
        };
        let caller_source = format!(
            "import {{ {export} }} from '{spec}';\nexport function useImport(input: number) {{ {jsx}const out = {export}(input); return out; }}\n"
        );
        let target_source =
            format!("export function {export}(value: number) {{ return value; }}\n");
        let literal_source =
            format!("export function {twin_export}(value) {{ return value + 1; }}\n");
        let homonym_source =
            format!("export function {export}(value: number) {{ return value + 2; }}\n");
        let fixture = Fixture::new(
            &[
                (importer, &caller_source),
                (selected, &target_source),
                (spec.strip_prefix("./").unwrap(), &literal_source),
                ("other.ts", &homonym_source),
            ],
            None,
        );
        let caller = definition(&fixture.store, importer, "useImport", NodeKind::Function);
        let target = definition(&fixture.store, selected, export, NodeKind::Function);
        assert_eq!(
            caller.language.as_str(),
            caller_language,
            "{importer} -> {spec}"
        );
        assert_eq!(
            target.language.as_str(),
            target_language,
            "{importer} -> {spec}"
        );
        assert_exact_call(
            &fixture.store,
            &caller,
            &target,
            &format!("{export}(input)"),
            true,
        );
        assert!(
            parked(&fixture.store, &caller.symbol, export).is_empty(),
            "the mapped import binds: {importer} -> {spec}"
        );
    }
}
