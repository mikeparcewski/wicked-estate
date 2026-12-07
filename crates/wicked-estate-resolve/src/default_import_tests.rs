//! Resolver-seam controls for default identity and malformed metadata. Real extractor,
//! persisted-reference and CLI coverage lives in wicked-estate's default-import tests.
use super::*;
use serde_json::{Value, json};
use wicked_estate_core::{Confidence, Descriptor, Language, Location, Span, Symbol, SymbolId};

struct Index(Vec<Node>);

impl SymbolIndex for Index {
    fn by_name(&self, name: &str) -> Vec<Node> {
        self.0
            .iter()
            .filter(|node| node.name == name)
            .cloned()
            .collect()
    }

    fn get(&self, id: &SymbolId) -> Option<Node> {
        self.0.iter().find(|node| &node.symbol == id).cloned()
    }

    fn all_nodes(&self) -> Result<Vec<Node>> {
        Ok(self.0.clone())
    }
}

fn file(path: &str, metadata: Value) -> Node {
    let mut node = Node::new(
        Symbol::file(path).id(),
        NodeKind::File,
        path,
        Language::new("javascript"),
        Location::new(path, Span::ZERO),
    );
    node.metadata.extend(metadata.as_object().unwrap().clone());
    node
}

fn binding(tag: &str, name: &str, path: &str, kind: NodeKind, canonical: bool) -> Node {
    let mut node = Node::new(
        Symbol::global("test", None, vec![Descriptor::method(tag, None)]).id(),
        kind,
        name,
        Language::new("javascript"),
        Location::new(path, Span::ZERO),
    );
    if canonical {
        node.metadata.insert("module_binding".into(), json!(true));
    }
    node
}

fn caller(path: &str) -> Node {
    binding("run", "run", path, NodeKind::Function, true)
}

fn reference(caller: &Node, module: &str) -> UnresolvedRef {
    let mut reference = UnresolvedRef::new(
        caller.symbol.clone(),
        "import-alias:pick:default",
        EdgeKind::Calls,
        caller.location.clone(),
    );
    reference
        .hints
        .insert("imports".into(), json!({"pick": module}));
    reference
}

fn resolve(reference: &UnresolvedRef, index: &Index) -> Vec<Edge> {
    resolve_all_with_coverage(
        &[
            &NameResolver,
            &ScopedNameResolver,
            &ImportMapResolver,
            &InfraResolver,
        ],
        std::slice::from_ref(reference),
        index,
    )
    .unwrap()
    .edges
}

fn assert_target(edges: &[Edge], reference: &UnresolvedRef, target: &Node) {
    assert_eq!(edges.len(), 1, "exactly one call: {edges:?}");
    assert_eq!(edges[0].source, reference.from);
    assert_eq!(edges[0].target, target.symbol);
    assert_eq!(edges[0].kind, EdgeKind::Calls);
    assert_eq!(edges[0].location.as_ref(), Some(&reference.location));
    assert_eq!(edges[0].confidence, Confidence::new(0.63));
    assert_eq!(edges[0].resolved_by, "import-map-resolver");
    assert_eq!(edges[0].metadata.get("via"), Some(&json!("import-map")));
    assert!(!edges[0].metadata.contains_key("overloads"));
}

#[test]
fn default_binding_excludes_member_and_duplicate_arrow_capture_717() {
    let caller = caller("main.js");
    let reference = reference(&caller, "./target.js");
    let target = binding("actual", "actual", "target.js", NodeKind::Function, true);
    let duplicate = binding(
        "arrow_value",
        "actual",
        "target.js",
        NodeKind::Constant,
        false,
    );
    let member = binding("member", "actual", "target.js", NodeKind::Method, false);
    let mut index = Index(vec![
        caller,
        file("target.js", json!({"default_export": ["actual"]})),
        target.clone(),
        duplicate,
        member,
    ]);
    assert_target(&resolve(&reference, &index), &reference, &target);
    index.0.retain(|node| node.symbol != target.symbol);
    assert!(
        resolve(&reference, &index).is_empty(),
        "members/captures cannot replace a missing binding"
    );
}

#[test]
fn default_canonical_class_and_value_binding_are_admissible_717() {
    for kind in [NodeKind::Class, NodeKind::Variable, NodeKind::Constant] {
        let caller = caller("main.js");
        let reference = reference(&caller, "./target.js");
        let target = binding("actual", "actual", "target.js", kind, true);
        let index = Index(vec![
            caller,
            file("target.js", json!({"default_export": ["actual"]})),
            target.clone(),
        ]);
        assert_target(&resolve(&reference, &index), &reference, &target);
    }
}

#[test]
fn default_invalid_local_designations_refuse_before_name_lookup_717() {
    for metadata in [
        json!({}),
        json!({"default_export": []}),
        json!({"default_export": "actual"}),
        json!({"default_export": null}),
        json!({"default_export": [null]}),
        json!({"default_export": [1]}),
        json!({"default_export": [""]}),
        json!({"default_export": ["actual", "actual"]}),
        json!({"default_export": ["actual", "missing"]}),
        json!({"default_export": [null, "actual"]}),
        json!({"default_export": ["actual", null]}),
    ] {
        let caller = caller("main.js");
        let reference = reference(&caller, "./target.js");
        let index = Index(vec![
            caller,
            file("target.js", metadata.clone()),
            binding("actual", "actual", "target.js", NodeKind::Function, true),
            binding("decoy", "pick", "other.js", NodeKind::Function, true),
            binding(
                "default_decoy",
                "default",
                "other.js",
                NodeKind::Function,
                true,
            ),
        ]);
        assert!(
            resolve(&reference, &index).is_empty(),
            "must refuse {metadata}"
        );
    }
}

#[test]
fn default_invalid_forward_shapes_and_incomplete_metadata_refuse_717() {
    let good_route = json!({"exported":"default", "imported":"actual", "module":"./impl.js"});
    for metadata in [
        json!({"default_export":["actual"], "js_reexports":[good_route.clone()]}),
        json!({"js_reexports":[good_route.clone(), good_route.clone()]}),
        json!({"js_reexports":good_route}),
        json!({"js_reexports":null}),
        json!({"js_reexports":[{"imported":"actual", "module":"./impl.js"}]}),
        json!({"js_reexports":[{"exported":3, "imported":"actual", "module":"./impl.js"}]}),
        json!({"js_reexports":[{"exported":"", "imported":"actual", "module":"./impl.js"}]}),
        json!({"js_reexports":[{"exported":"default", "module":"./impl.js"}]}),
        json!({"js_reexports":[{"exported":"default", "imported":null, "module":"./impl.js"}]}),
        json!({"js_reexports":[{"exported":"default", "imported":3, "module":"./impl.js"}]}),
        json!({"js_reexports":[{"exported":"default", "imported":"*", "module":"./impl.js"}]}),
        json!({"js_reexports":[{"exported":"default", "imported":"", "module":"./impl.js"}]}),
        json!({"js_reexports":[{"exported":"default", "imported":"actual", "module":""}]}),
        json!({"js_reexports":[{"exported":"default", "imported":"actual"}]}),
        json!({"js_reexports":[{"exported":"default", "imported":"actual", "module":3}]}),
        json!({"default_export":["actual"], "js_reexports_incomplete":true}),
        json!({"default_export":["actual"], "js_reexports_incomplete":"false"}),
        json!({"default_export":["actual"], "js_reexports_incomplete":null}),
        json!({"default_export":["actual"], "js_reexports":[{}]}),
    ] {
        let caller = caller("main.js");
        let reference = reference(&caller, "./target.js");
        let index = Index(vec![
            caller,
            file("target.js", metadata.clone()),
            file("impl.js", json!({})),
            binding(
                "actual_local",
                "actual",
                "target.js",
                NodeKind::Function,
                true,
            ),
            binding(
                "actual_forward",
                "actual",
                "impl.js",
                NodeKind::Function,
                true,
            ),
        ]);
        assert!(
            resolve(&reference, &index).is_empty(),
            "must refuse {metadata}"
        );
    }
}

#[test]
fn default_origin_follows_exact_renames_and_retains_module_binding_scope_717() {
    let caller = caller("main.js");
    let reference = reference(&caller, "./barrel.js");
    let target = binding("actual", "actual", "impl.js", NodeKind::Function, true);
    let mut index = Index(vec![
        caller,
        file(
            "barrel.js",
            json!({"js_reexports":[{"exported":"default", "imported":"forwarded", "module":"./next.js"}]}),
        ),
        file(
            "next.js",
            json!({"js_reexports":[{"exported":"forwarded", "imported":"actual", "module":"./impl.js"}]}),
        ),
        file("impl.js", json!({})),
        target.clone(),
        binding("member", "actual", "impl.js", NodeKind::Method, false),
        binding("decoy", "forwarded", "other.js", NodeKind::Function, true),
    ]);
    assert_target(&resolve(&reference, &index), &reference, &target);
    index.0.retain(|node| node.symbol != target.symbol);
    assert!(
        resolve(&reference, &index).is_empty(),
        "a renamed terminal cannot bind the member homonym"
    );
}

#[test]
fn default_forward_missing_escaping_cyclic_and_uncanonical_targets_refuse_717() {
    for (module, imported) in [
        ("./missing.js", "actual"),
        ("../impl.js", "actual"),
        ("missing-package", "actual"),
        ("./barrel.js", "default"),
        ("./impl.js", "actual"),
    ] {
        let caller = caller("main.js");
        let reference = reference(&caller, "./barrel.js");
        let index = Index(vec![
            caller,
            file(
                "barrel.js",
                json!({"js_reexports":[{"exported":"default", "imported":imported, "module":module}]}),
            ),
            file("impl.js", json!({})),
            binding("member", "actual", "impl.js", NodeKind::Method, false),
            binding("pick_decoy", "pick", "other.js", NodeKind::Function, true),
        ]);
        assert!(
            resolve(&reference, &index).is_empty(),
            "refuse {imported} from {module}"
        );
    }
}

#[test]
fn default_imported_local_forward_and_default_chain_use_same_route_717() {
    let caller = caller("main.js");
    let reference = reference(&caller, "./barrel.js");
    let target = binding("actual", "actual", "impl.js", NodeKind::Function, true);
    let index = Index(vec![
        caller,
        file(
            "barrel.js",
            json!({"js_reexports":[{"exported":"default", "imported":"default", "module":"./next.js"}]}),
        ),
        file(
            "next.js",
            json!({"js_reexports":[{"exported":"default", "imported":"actual", "module":"./impl.js"}]}),
        ),
        file("impl.js", json!({})),
        target.clone(),
    ]);
    assert_target(&resolve(&reference, &index), &reference, &target);
}

#[test]
fn ordinary_named_root_does_not_acquire_default_rename_routing_717() {
    let caller = caller("main.js");
    let mut reference = reference(&caller, "./barrel.js");
    reference.raw_name = "import-alias:pick:forwarded".into();
    let index = Index(vec![
        caller,
        file(
            "barrel.js",
            json!({"js_reexports":[{"exported":"forwarded", "imported":"actual", "module":"./impl.js"}]}),
        ),
        file("impl.js", json!({})),
        binding("actual", "actual", "impl.js", NodeKind::Function, true),
    ]);
    assert!(resolve(&reference, &index).is_empty());
}

#[test]
fn default_bare_converging_routes_deduplicate_before_overload_count_717() {
    let caller = caller("main.js");
    let reference = reference(&caller, "package");
    let target = binding("actual", "actual", "shared.js", NodeKind::Function, true);
    let index = Index(vec![
        caller,
        file(
            "a/package.js",
            json!({"js_reexports":[{"exported":"default", "imported":"actual", "module":"../shared.js"}]}),
        ),
        file(
            "b/package.js",
            json!({"js_reexports":[{"exported":"default", "imported":"actual", "module":"../shared.js"}]}),
        ),
        file("shared.js", json!({})),
        target.clone(),
    ]);
    assert_target(&resolve(&reference, &index), &reference, &target);
}

#[test]
fn default_bare_distinct_targets_remain_ambiguous_717() {
    let caller = caller("main.js");
    let reference = reference(&caller, "package");
    let index = Index(vec![
        caller,
        file("a/package.js", json!({"default_export":["actual"]})),
        file("b/package.js", json!({"default_export":["actual"]})),
        binding(
            "actual_a",
            "actual",
            "a/package.js",
            NodeKind::Function,
            true,
        ),
        binding(
            "actual_b",
            "actual",
            "b/package.js",
            NodeKind::Function,
            true,
        ),
    ]);
    assert!(resolve(&reference, &index).is_empty());
}

#[test]
fn default_bare_candidates_obey_repository_scope_717() {
    let caller = caller("one/main.js");
    let reference = reference(&caller, "package");
    let target = binding(
        "actual_one",
        "actual",
        "one/package.js",
        NodeKind::Function,
        true,
    );
    let mut index = Index(vec![
        caller,
        file("one/package.js", json!({"default_export":["actual"]})),
        target.clone(),
        file("two/package.js", json!({"default_export":["actual"]})),
        binding(
            "actual_two",
            "actual",
            "two/package.js",
            NodeKind::Function,
            true,
        ),
    ]);
    let resolver = ImportMapResolver::with_scope(Some("one/"));
    assert_target(
        &resolver
            .resolve(std::slice::from_ref(&reference), &index)
            .unwrap(),
        &reference,
        &target,
    );
    index
        .0
        .retain(|node| !node.location.file.eq("one/package.js"));
    assert!(
        resolver
            .resolve(std::slice::from_ref(&reference), &index)
            .unwrap()
            .is_empty()
    );
    assert!(
        ImportMapResolver::with_scope(Some("two/"))
            .resolve(&[reference], &index)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn default_bare_forward_uses_scoped_module_candidates_717() {
    let caller = caller("main.js");
    let reference = reference(&caller, "./barrel.js");
    let target = binding(
        "actual",
        "actual",
        "vendor/package.js",
        NodeKind::Function,
        true,
    );
    let index = Index(vec![
        caller,
        file(
            "barrel.js",
            json!({"js_reexports":[{"exported":"default", "imported":"actual", "module":"package"}]}),
        ),
        file("vendor/package.js", json!({})),
        target.clone(),
    ]);
    assert_target(&resolve(&reference, &index), &reference, &target);
}

#[test]
fn default_missing_bare_candidates_are_cached_per_module_and_scope_717() {
    let index = Index(
        (0..64)
            .map(|i| file(&format!("one/file{i}.js"), json!({})))
            .collect(),
    );
    let files = ImportFiles::build(&index).unwrap();
    for _ in 0..100 {
        assert!(files.bare_files("missing", Some("one/")).is_empty());
    }
    assert_eq!(
        files.bare_candidate_visits.get(),
        64,
        "one scan for repeated misses"
    );
    assert!(files.bare_files("missing", Some("two/")).is_empty());
    assert_eq!(
        files.bare_candidate_visits.get(),
        128,
        "scope is part of the cache key"
    );
    assert_eq!(
        files.bare_files("file1", Some("one/")),
        vec!["one/file1.js"]
    );
    assert_eq!(
        files.bare_files("file1", Some("one/")),
        vec!["one/file1.js"]
    );
    assert_eq!(
        files.bare_candidate_visits.get(),
        192,
        "successful lists are cached too"
    );
}

#[test]
fn default_directory_specs_bind_root_index_and_keep_root_guard_717() {
    for (path, module, prefix, target_path) in [
        ("main.js", ".", None, "index.js"),
        ("main.js", "./", None, "index.js"),
        ("src/main.js", "..", None, "index.js"),
        ("src/main.js", "../", None, "index.js"),
        ("one/src/main.js", "..", Some("one/"), "one/index.js"),
        ("src\\main.js", "..", None, "index.js"),
    ] {
        let caller = caller(path);
        let reference = reference(&caller, module);
        let target = binding("actual", "actual", target_path, NodeKind::Function, true);
        let index = Index(vec![
            caller,
            file(target_path, json!({"default_export":["actual"]})),
            target.clone(),
        ]);
        let edges = ImportMapResolver::with_scope(prefix)
            .resolve(std::slice::from_ref(&reference), &index)
            .unwrap();
        assert_target(&edges, &reference, &target);
    }
    for (path, module, prefix) in [("main.js", "..", None), ("one/main.js", "..", Some("one/"))] {
        let caller = caller(path);
        let reference = reference(&caller, module);
        let index = Index(vec![
            caller,
            file("index.js", json!({"default_export":["actual"]})),
            binding("actual", "actual", "index.js", NodeKind::Function, true),
        ]);
        assert!(
            ImportMapResolver::with_scope(prefix)
                .resolve(&[reference], &index)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn default_encoded_refs_with_missing_hints_never_use_name_tiers_717() {
    let caller = caller("main.js");
    let mut reference = reference(&caller, "./target.js");
    reference.hints.clear();
    let index = Index(vec![
        caller,
        binding(
            "encoded",
            "import-alias:pick:default",
            "main.js",
            NodeKind::Function,
            true,
        ),
        binding("default", "default", "other.js", NodeKind::Function, true),
        binding("pick", "pick", "main.js", NodeKind::Function, true),
    ]);
    assert!(resolve(&reference, &index).is_empty());
}

#[test]
fn module_predicate_handles_windows_and_dot_leading_bare_names_717() {
    assert!(file_matches_module(
        "vendor\\package\\index.js",
        "",
        "package"
    ));
    assert!(file_matches_module(
        "vendor\\package\\util.js",
        "",
        "package\\util"
    ));
    assert!(file_matches_module("vendor/.package.js", "src", ".package"));
    assert!(!file_matches_module("vendor/notpackage.js", "", "package"));
    assert!(file_matches_module("src/index.js", "src", "."));
    assert!(!file_matches_module("src/index.js", "elsewhere", "."));
}

#[test]
fn opaque_default_compatibility_requires_plain_syntax_and_complete_evidence_717() {
    let caller = caller("main.js");
    let mut reference = reference(&caller, "./target.js");
    reference
        .hints
        .insert("plain_default_import".into(), json!(true));
    let local = binding("local", "pick", "target.js", NodeKind::Function, true);
    let routed = binding("routed", "pick", "impl.js", NodeKind::Function, true);
    let metadata = json!({
        "default_export": [null],
        "js_local_exports": [{"exported": "default", "local": "*"}],
        "js_reexports": [{"exported": "*", "imported": "*", "module": "./impl.js"}]
    });
    let make_index = |metadata| {
        Index(vec![
            caller.clone(),
            file("target.js", metadata),
            file("impl.js", json!({})),
            local.clone(),
            routed.clone(),
        ])
    };
    assert_target(
        &resolve(&reference, &make_index(metadata.clone())),
        &reference,
        &local,
    );

    for hint in [
        None,
        Some(json!(false)),
        Some(json!("true")),
        Some(Value::Null),
    ] {
        let mut excluded = reference.clone();
        excluded.hints.remove("plain_default_import");
        if let Some(hint) = hint {
            excluded.hints.insert("plain_default_import".into(), hint);
        }
        assert!(
            resolve(&excluded, &make_index(metadata.clone())).is_empty(),
            "only explicit plain-import syntax evidence permits compatibility"
        );
    }

    for (key, invalid) in [
        ("default_export", json!(null)),
        ("default_export", json!([null, "pick"])),
        ("default_export", json!([null, null])),
        ("js_local_exports", json!([])),
        (
            "js_local_exports",
            json!({"exported": "default", "local": "*"}),
        ),
        ("js_reexports", json!([])),
        (
            "js_reexports",
            json!({"exported": "*", "imported": "*", "module": "./impl.js"}),
        ),
        ("js_reexports", json!([{"exported": "*", "imported": "*"}])),
        (
            "js_reexports",
            json!([{"exported": "default", "imported": "pick", "module": "./impl.js"}]),
        ),
        ("js_reexports_incomplete", json!(true)),
        ("js_reexports_incomplete", json!("false")),
    ] {
        let mut excluded = metadata.clone();
        excluded[key] = invalid;
        assert!(
            resolve(&reference, &make_index(excluded.clone())).is_empty(),
            "malformed, multiple, incomplete or conflicting evidence stays refused: {excluded}"
        );
    }
}
