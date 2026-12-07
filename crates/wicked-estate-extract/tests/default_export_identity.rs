// SPDX-License-Identifier: MIT
//! #717: preserve default-export identity in real extraction output.

use serde_json::{Value, json};
use wicked_estate_core::{
    EdgeKind, Extraction, Extractor, Language, Metadata, NodeKind, SourceFile,
};
use wicked_estate_extract::TreeSitterExtractor;

const LANGUAGES: [&str; 3] = ["javascript", "typescript", "tsx"];

fn extract(language: &str, source: &str) -> Extraction {
    let extension = match language {
        "javascript" => "js",
        "typescript" => "ts",
        "tsx" => "tsx",
        "python" => "py",
        _ => panic!("unexpected fixture language {language}"),
    };
    TreeSitterExtractor::for_language(language)
        .unwrap()
        .extract(&SourceFile {
            path: format!("src/module.{extension}"),
            language: Language::new(language),
            text: source.to_owned(),
        })
        .expect("real source extraction")
}

fn file_metadata(extraction: &Extraction) -> &Metadata {
    let files: Vec<_> = extraction
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::File)
        .collect();
    assert_eq!(files.len(), 1);
    for node in extraction
        .nodes
        .iter()
        .filter(|node| node.kind != NodeKind::File)
    {
        assert!(!node.metadata.contains_key("default_export"));
        assert!(!node.metadata.contains_key("default_imports"));
    }
    &files[0].metadata
}

fn call_at<'a>(
    extraction: &'a Extraction,
    source: &str,
    expression: &str,
) -> &'a wicked_estate_core::UnresolvedRef {
    assert_eq!(source.match_indices(expression).count(), 1);
    let start = source.find(expression).unwrap();
    let calls: Vec<_> = extraction
        .refs
        .iter()
        .filter(|reference| {
            reference.kind == EdgeKind::Calls
                && reference.location.span.start_byte as usize == start
                && reference.location.span.end_byte as usize == start + expression.len()
        })
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "one real call capture at {expression}: {:?}",
        extraction.refs
    );
    calls[0]
}

#[test]
fn local_default_export_forms_record_local_names_on_the_file_717() {
    for language in LANGUAGES {
        for source in [
            "export default function actual() { return 1; }",
            "export default function* actual() { yield 1; }",
            "export default class actual {}",
            "function actual() {}\nexport default actual;",
            "function actual() {}\nexport default (/* value */ ((actual)));",
            "function actual() {}\nexport { actual as default };",
        ] {
            let extraction = extract(language, source);
            let metadata = file_metadata(&extraction);
            assert_eq!(
                metadata.get("default_export"),
                Some(&json!(["actual"])),
                "{language}: {source}"
            );
            assert!(!metadata.contains_key("default_imports"));
            assert_eq!(
                file_metadata(&extract(language, source)),
                metadata,
                "deterministic metadata"
            );
        }
    }
}

#[test]
fn default_import_bindings_keep_the_default_name_and_module_association_717() {
    let source = "import first from './a.js';\nimport { default as second, named as third } from './b.js';\nimport duplicate from './a.js';\nexport function run() { first(1); second(2); third(3); duplicate(4); }\n";
    for language in LANGUAGES {
        let extraction = extract(language, source);
        let metadata = file_metadata(&extraction);
        assert_eq!(
            metadata.get("default_imports"),
            Some(&json!(["./a.js", "./b.js"]))
        );
        assert!(!metadata.contains_key("default_export"));
        for (expression, local, original, module) in [
            ("first(1)", "first", "default", "./a.js"),
            ("second(2)", "second", "default", "./b.js"),
            ("third(3)", "third", "named", "./b.js"),
            ("duplicate(4)", "duplicate", "default", "./a.js"),
        ] {
            let reference = call_at(&extraction, source, expression);
            assert_eq!(
                reference.raw_name,
                format!("import-alias:{local}:{original}"),
                "{language}"
            );
            let imports = reference.hints["imports"].as_object().unwrap();
            assert_eq!(imports.len(), 1, "one association per call");
            assert_eq!(
                imports.get(local).and_then(Value::as_str),
                Some(module),
                "{language}"
            );
        }
    }
}

#[test]
fn default_import_encoding_does_not_escape_its_binding_scope_717() {
    let source = "import pick from './x.js';\nexport function direct() { return pick(10); }\nexport function member(object) { return object.pick(20); }\nexport function shadow(pick) { return pick(30); }\nexport function local() { function pick() { return 1; } return pick(40); }\nclass Receiver { pick() {} use() { return this.pick(50); } }\n";
    for language in LANGUAGES {
        let extraction = extract(language, source);
        assert_eq!(
            file_metadata(&extraction).get("default_imports"),
            Some(&json!(["./x.js"]))
        );
        let direct = call_at(&extraction, source, "pick(10)");
        assert_eq!(direct.raw_name, "import-alias:pick:default");
        assert_eq!(
            direct.hints.get("imports"),
            Some(&json!({"pick": "./x.js"}))
        );
        for expression in ["object.pick(20)", "this.pick(50)"] {
            let member = call_at(&extraction, source, expression);
            assert_eq!(member.raw_name, "pick", "{language}: {expression}");
            assert!(!member.hints.contains_key("imports"));
        }
        let parameter = call_at(&extraction, source, "pick(30)");
        assert_eq!(parameter.raw_name, "local-binding:pick");
        assert!(!parameter.hints.contains_key("imports"));
        let local = call_at(&extraction, source, "pick(40)");
        assert!(
            local.raw_name.starts_with("local-binding:pick:"),
            "{}",
            local.raw_name
        );
        assert!(!local.hints.contains_key("imports"));
    }
}

#[test]
fn unsupported_defaults_keep_refusal_evidence_and_forwarded_defaults_keep_routes_717() {
    for language in LANGUAGES {
        for source in [
            "export default function() {}",
            "export default class {}",
            "export default () => 1;",
            "export default 42;",
            "export default (actual());",
            "export default ({ actual });",
        ] {
            let extraction = extract(language, source);
            assert_eq!(
                file_metadata(&extraction).get("default_export"),
                Some(&json!([null])),
                "{language}: {source}"
            );
        }
        for source in [
            "export function actual() {}",
            "export { default } from './elsewhere.js';",
            "export { actual as default } from './elsewhere.js';",
        ] {
            assert!(
                !file_metadata(&extract(language, source)).contains_key("default_export"),
                "{language}: {source}"
            );
        }
    }
}

#[test]
fn comments_strings_and_nested_exports_do_not_supply_a_file_default_717() {
    let source = "// export default function comment() {}\nconst text = 'export default text;';\nconst template = `export { fake as default };`;\nfunction outer() { export default function nested() {} }\n";
    for language in LANGUAGES {
        let extraction = extract(language, source);
        assert!(
            !file_metadata(&extraction).contains_key("default_export"),
            "{language}"
        );
    }
    for language in ["typescript", "tsx"] {
        let extraction = extract(
            language,
            "declare module 'ambient' { export default function hidden(): void; }\n",
        );
        assert!(
            !file_metadata(&extraction).contains_key("default_export"),
            "{language}: ambient module"
        );
    }
}

#[test]
fn literal_unicode_default_names_are_exact_and_escaped_names_are_not_guessed_717() {
    for language in LANGUAGES {
        let extraction = extract(language, "function café() {}\nexport default café;\n");
        assert_eq!(
            file_metadata(&extraction).get("default_export"),
            Some(&json!(["café"]))
        );
        for source in [
            r"export default function \u0061ctual() {}",
            r"function actual() {} export default \u0061ctual;",
            r"function actual() {} export { \u0061ctual as default };",
        ] {
            let extraction = extract(language, source);
            assert_eq!(
                file_metadata(&extraction).get("default_export"),
                Some(&json!([null])),
                "{language}: {source}"
            );
        }
    }
}

#[test]
fn named_imports_and_python_aliases_keep_their_existing_shapes_717() {
    let source = "import { actual as pick } from './x.js';\nimport * as ns from './space.js';\nimport './side.js';\nexport function run() { return pick(1); }\n";
    for language in LANGUAGES {
        let extraction = extract(language, source);
        let metadata = file_metadata(&extraction);
        assert!(!metadata.contains_key("default_export"));
        assert!(!metadata.contains_key("default_imports"));
        let reference = call_at(&extraction, source, "pick(1)");
        assert_eq!(reference.raw_name, "import-alias:pick:actual");
        assert_eq!(
            reference.hints.get("imports"),
            Some(&json!({"pick": "./x.js"}))
        );
    }
    let source = "from package import actual as pick\ndef run():\n    return pick(1)\n";
    let extraction = extract("python", source);
    let metadata = file_metadata(&extraction);
    assert!(!metadata.contains_key("default_export"));
    assert!(!metadata.contains_key("default_imports"));
    let calls: Vec<_> = extraction
        .refs
        .iter()
        .filter(|reference| reference.kind == EdgeKind::Calls)
        .collect();
    assert_eq!(calls.len(), 1);
    let reference = calls[0];
    // python.scm captures the callee identifier, rather than JS/TS's complete call value.
    let start = source.rfind("pick(1)").unwrap();
    assert_eq!(reference.location.span.start_byte as usize, start);
    assert_eq!(
        reference.location.span.end_byte as usize,
        start + "pick".len()
    );
    assert_eq!(reference.raw_name, "import-alias:pick:actual");
    assert_eq!(
        reference
            .hints
            .get("imports")
            .and_then(Value::as_object)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(reference.hints["imports"]["pick"], "package");
}

#[test]
fn grammar_import_clauses_preserve_each_default_binding_717() {
    for language in LANGUAGES {
        for (clause, local) in [
            ("import pick, * as ns from './x.js';", "pick"),
            ("import $pick from './x.js';", "$pick"),
            ("import $ from './x.js';", "$"),
            ("import café from './x.js';", "café"),
            (
                "import /* default */ pick /* separator */, * as ns from /* module */ './x.js';",
                "pick",
            ),
            ("import\npick\nfrom\n'./x.js';", "pick"),
            (
                "import { default /* original */ as /* alias */ pick, named } from './x.js';",
                "pick",
            ),
            ("import pick, { named as other } from './x.js';", "pick"),
        ] {
            let expression = format!("{local}(1)");
            let source = format!("{clause}\nexport function run() {{ return {expression}; }}");
            let extraction = extract(language, &source);
            let reference = call_at(&extraction, &source, &expression);
            assert_eq!(
                reference.raw_name,
                format!("import-alias:{local}:default"),
                "{language}: {clause}"
            );
            assert_eq!(
                reference.hints.get("imports"),
                Some(&json!({(local): "./x.js"})),
                "{language}: {clause}"
            );
            assert_eq!(
                file_metadata(&extraction).get("default_imports"),
                Some(&json!(["./x.js"]))
            );
        }
    }
}

#[test]
fn only_canonical_module_bindings_can_supply_default_identity_717() {
    for language in LANGUAGES {
        for declaration in [
            "function actual() {}",
            "function* actual() { yield 1; }",
            "const actual = () => 1;",
            "let actual = () => 1;",
            "var actual = () => 1;",
            "const actual = class {};",
        ] {
            let source = format!(
                "{declaration}\nclass Box {{ actual() {{}} }}\nconst object = {{ actual() {{}} }};\nfunction outer() {{ function actual() {{}} }}\nexport default actual;"
            );
            let extraction = extract(language, &source);
            let marked: Vec<_> = extraction
                .nodes
                .iter()
                .filter(|node| {
                    node.name == "actual"
                        && node.metadata.get("module_binding") == Some(&json!(true))
                })
                .collect();
            assert_eq!(marked.len(), 1, "{language}: {declaration}: {marked:?}");
            assert!(
                matches!(marked[0].kind, NodeKind::Function | NodeKind::Class),
                "{language}: {declaration}"
            );
            assert_eq!(marked[0].location.span.start_line, 0);
            assert_eq!(
                file_metadata(&extraction).get("default_export"),
                Some(&json!(["actual"]))
            );
            assert!(
                extraction
                    .nodes
                    .iter()
                    .filter(|node| node.name == "actual")
                    .count()
                    > 1,
                "fixture must contain competing member/local definitions"
            );
        }
    }
    for language in ["typescript", "tsx"] {
        let extraction = extract(
            language,
            "export default abstract class actual {}\nnamespace Box { export function actual() {} }",
        );
        let marked: Vec<_> = extraction
            .nodes
            .iter()
            .filter(|node| {
                node.name == "actual" && node.metadata.get("module_binding") == Some(&json!(true))
            })
            .collect();
        assert_eq!(marked.len(), 1, "{language}");
        assert_eq!(marked[0].kind, NodeKind::Class);
        assert_eq!(
            file_metadata(&extraction).get("default_export"),
            Some(&json!(["actual"]))
        );
    }
}

#[test]
fn imported_local_defaults_use_exact_existing_forward_routes_717() {
    for language in LANGUAGES {
        for (clause, original, local) in [
            ("import { actual } from './impl.js';", "actual", "actual"),
            (
                "import { actual as renamed } from './impl.js';",
                "actual",
                "renamed",
            ),
            ("import actual from './impl.js';", "default", "actual"),
            (
                "import { default as actual } from './impl.js';",
                "default",
                "actual",
            ),
        ] {
            for designation in [
                format!("export default (({local}));"),
                format!("export {{ {local} as default }};"),
            ] {
                let source = format!(
                    "{clause}\n{designation}\nclass Box {{ {local}() {{}} }}\nfunction outer() {{ function {local}() {{}} }}"
                );
                let extraction = extract(language, &source);
                let metadata = file_metadata(&extraction);
                assert!(
                    !metadata.contains_key("default_export"),
                    "{language}: {source}"
                );
                assert_eq!(
                    metadata.get("js_reexports"),
                    Some(&json!([
                        {"exported":"default", "imported": original, "module":"./impl.js"}
                    ])),
                    "{language}: {source}"
                );
                assert!(!extraction.nodes.iter().any(|node| node.name == local
                    && node.metadata.get("module_binding") == Some(&json!(true))));
            }
        }
    }
}

#[test]
fn every_default_designation_survives_for_strict_ambiguity_refusal_717() {
    for language in LANGUAGES {
        for (source, expected) in [
            (
                "function actual() {} export default actual; export default actual;",
                json!(["actual", "actual"]),
            ),
            (
                "function actual() {} export { actual as default, actual as default };",
                json!(["actual", "actual"]),
            ),
            (
                "function actual() {} export default actual; export default missing;",
                json!(["actual", "missing"]),
            ),
            (
                "function actual() {} export default actual; export default () => 1;",
                json!(["actual", null]),
            ),
            (
                "export default 42; function actual() {} export default actual;",
                json!([null, "actual"]),
            ),
            (
                "import actual from './a.js'; import actual from './b.js'; export default actual;",
                json!([null]),
            ),
            (
                "import actual from './a.js'; function actual() {} export default actual;",
                json!([null]),
            ),
            (
                "import * as actual from './a.js'; export default actual;",
                json!([null]),
            ),
        ] {
            assert_eq!(
                file_metadata(&extract(language, source)).get("default_export"),
                Some(&expected),
                "{language}: {source}"
            );
        }
        let source =
            "import actual from './impl.js'; export default actual; export default actual;";
        let extraction = extract(language, source);
        let routes = file_metadata(&extraction)["js_reexports"]
            .as_array()
            .unwrap();
        assert_eq!(
            routes.len(),
            2,
            "{language}: duplicate forwards must stay ambiguous"
        );
        assert_eq!(routes[0], routes[1]);
    }
}

#[test]
fn type_only_imports_and_exports_never_supply_runtime_defaults_717() {
    for language in ["typescript", "tsx"] {
        for clause in [
            "export type { Actual as default };",
            "export { type Actual as default };",
            "export default interface Actual {}",
        ] {
            let extraction = extract(language, clause);
            assert!(
                !file_metadata(&extraction).contains_key("default_export"),
                "{language}: {clause}"
            );
        }
        for clause in [
            "import type Actual from './impl.js';",
            "import { type default as Actual } from './impl.js';",
            "import type { actual as Actual } from './impl.js';",
        ] {
            let source = format!("{clause} export default Actual; function run() {{ Actual(1); }}");
            let extraction = extract(language, &source);
            let metadata = file_metadata(&extraction);
            assert_eq!(
                metadata.get("default_export"),
                Some(&json!([null])),
                "{language}: {clause}"
            );
            assert!(!metadata.contains_key("default_imports"));
            assert!(!metadata.contains_key("js_reexports"));
            let reference = call_at(&extraction, &source, "Actual(1)");
            assert_eq!(
                reference.raw_name, "local-binding:Actual",
                "{language}: {clause}"
            );
            assert!(!reference.hints.contains_key("imports"));
        }
        let source = "class Actual {} function actual() {} export { type Actual as default, actual as default };";
        assert_eq!(
            file_metadata(&extract(language, source)).get("default_export"),
            Some(&json!(["actual"]))
        );
    }
}

#[test]
fn commonjs_default_assignments_are_static_and_preserve_competing_writes_717() {
    for language in LANGUAGES {
        for (suffix, expected) in [
            ("module.exports = actual;", json!(["actual"])),
            (
                "module.exports = (/* value */ (actual));",
                json!(["actual"]),
            ),
            (
                "module.exports = actual; module.exports = actual;",
                json!(["actual", "actual"]),
            ),
            (
                "module.exports = actual; module.exports = () => 1;",
                json!(["actual", null]),
            ),
            (
                "module.exports = actual; if (flag) module.exports = replacement;",
                json!(["actual", null]),
            ),
            (
                "module.exports = actual; module.exports ||= replacement;",
                json!(["actual", null]),
            ),
            (
                "module.exports = actual; module['exports'] = replacement;",
                json!(["actual", null]),
            ),
            ("const module = {}; module.exports = actual;", json!([null])),
            (
                "const { module } = object; module.exports = actual;",
                json!([null]),
            ),
            (
                "if (flag) { var module = {}; } module.exports = actual;",
                json!([null]),
            ),
            (
                "import module from './object.js'; module.exports = actual;",
                json!([null]),
            ),
        ] {
            let source = format!("function actual() {{}} function replacement() {{}} {suffix}");
            assert_eq!(
                file_metadata(&extract(language, &source)).get("default_export"),
                Some(&expected),
                "{language}: {suffix}"
            );
        }
    }
}

#[test]
fn embedded_markers_keep_dependencies_without_sharing_export_identity_717() {
    use wicked_estate_core::{Span, Symbol};
    use wicked_estate_extract::embedded::{
        EmbedTable, EmbeddedRegion, REGION_KIND, extract_regions,
    };
    let first =
        "import pick from 'first'; export default function actual() {} function run() { pick(1); }";
    let second = "import { actual } from 'second'; export default actual;";
    let host = SourceFile {
        path: "host.apx".into(),
        language: Language::new("apexlang"),
        text: format!("{first}\n{second}"),
    };
    let region = |key: &str, start: usize, end: usize, line| EmbeddedRegion {
        owner: Symbol::file(&host.path).id(),
        key: key.into(),
        tag: Some("javascript".into()),
        span: Span {
            start_byte: start as u32,
            end_byte: end as u32,
            start_line: line,
            end_line: line,
            start_col: 0,
            end_col: (end - start) as u32,
        },
    };
    let out = extract_regions(
        &host,
        &[
            region("one", 0, first.len(), 0),
            region("two", first.len() + 1, host.text.len(), 1),
        ],
        EmbedTable::builtin(),
    );
    let markers: Vec<_> = out
        .extraction
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Other(REGION_KIND.into()))
        .collect();
    assert_eq!(markers.len(), 2);
    for (marker, module) in markers.into_iter().zip(["first", "second"]) {
        assert_eq!(
            marker.metadata.get("default_imports"),
            Some(&json!([module]))
        );
        assert!(!marker.metadata.contains_key("default_export"));
        assert!(!marker.metadata.contains_key("js_reexports"));
        assert_eq!(marker.language, Language::new("javascript"));
        assert_eq!(marker.location.file, "host.apx");
    }
    assert!(
        !out.extraction
            .nodes
            .iter()
            .any(|node| node.kind == NodeKind::File)
    );
    let call = out
        .extraction
        .refs
        .iter()
        .find(|reference| {
            reference.kind == EdgeKind::Calls && reference.raw_name == "import-alias:pick:default"
        })
        .unwrap();
    assert_eq!(call.hints.get("imports"), Some(&json!({"pick":"first"})));
    assert_eq!(call.location.file, "host.apx");
}

/// CLI #717 found that merely emitting a marked node was insufficient: the index/store use
/// the last contribution when an object method or nested function has the same existing id.
#[test]
fn the_final_same_id_contribution_keeps_the_module_default_definition_717() {
    let source = "export default function actual() { return 1; }\nclass Box { actual() { return 2; } }\nconst object = { actual() { return 3; } };\nfunction outer() { function actual() { return 4; } }\nexport function pick() { return 5; }\n";
    for language in LANGUAGES {
        let extraction = extract(language, source);
        let canonical: Vec<_> = extraction
            .nodes
            .iter()
            .filter(|node| {
                node.name == "actual" && node.metadata.get("module_binding") == Some(&json!(true))
            })
            .collect();
        assert_eq!(canonical.len(), 1, "{language}");
        let canonical = canonical[0];
        let contributions: Vec<_> = extraction
            .nodes
            .iter()
            .filter(|node| node.symbol == canonical.symbol)
            .collect();
        assert!(
            contributions.len() > 1,
            "fixture must exercise the existing same-id collision: {language}"
        );
        let surviving = contributions.last().unwrap();
        assert_eq!(surviving.kind, NodeKind::Function, "{language}");
        assert_eq!(surviving.location.span.start_line, 0, "{language}");
        assert_eq!(surviving.location, canonical.location, "{language}");
        assert_eq!(
            surviving.metadata.get("module_binding"),
            Some(&json!(true)),
            "{language}"
        );
        assert!(
            !surviving.metadata.contains_key("js_scope"),
            "nested/local scope must not replace the module contribution: {language}"
        );
        assert_eq!(
            file_metadata(&extraction).get("default_export"),
            Some(&json!(["actual"]))
        );
    }
}

/// Accepted #721's sequence default must retain its value identity under #722's strict reader.
#[test]
fn sequence_default_values_designate_only_a_plain_final_identifier_717() {
    for language in LANGUAGES {
        for expression in [
            "(0, actual)",
            "(0, 1, actual)",
            "(((0, actual)))",
            "(/* prefix */ 0, /* last */ actual /* trailing */)",
        ] {
            let source = format!(
                "function actual() {{}}\nexport default {expression};\nexport * from './impl.mjs';\n"
            );
            let extraction = extract(language, &source);
            assert_eq!(
                file_metadata(&extraction).get("default_export"),
                Some(&json!(["actual"])),
                "{language}: {expression} must retain the plain final identifier's default identity"
            );
        }
        // Existing unsupported-default metadata remains null. These assertions do NOT pin
        // Calls unresolved: the accepted #721 opaque-default fallback is a resolver contract.
        // In particular the sequence's final element is not itself transparently unwrapped.
        for expression in [
            "(actual, 42)",
            "(actual, () => 1)",
            "(actual, actual())",
            "(actual, { actual })",
            "(0, (actual))",
        ] {
            let source = format!(
                "function actual() {{}}\nexport default {expression};\nexport * from './impl.mjs';\n"
            );
            let extraction = extract(language, &source);
            assert_eq!(
                file_metadata(&extraction).get("default_export"),
                Some(&json!([null])),
                "{language}: {expression} retains unsupported designation metadata"
            );
        }
        // Exhaustion likewise supplies no new designation; it does not suppress legacy fallback.
        let expression = format!("{}0, actual{}", "(".repeat(80), ")".repeat(80));
        let source = format!(
            "function actual() {{}}\nexport default {expression};\nexport * from './impl.mjs';\n"
        );
        assert_eq!(
            file_metadata(&extract(language, &source)).get("default_export"),
            Some(&json!([null])),
            "{language}: exhausted designation walk supplies no name"
        );
    }
}

#[test]
fn plain_default_import_hint_preserves_the_original_import_syntax_717() {
    for language in LANGUAGES {
        for (declaration, plain) in [
            ("import pick from './x.js';", true),
            ("import pick, * as ns from './x.js';", true),
            ("import pick, { named } from './x.js';", true),
            ("import /* local */ pick\nfrom /* module */ './x.js';", true),
            ("import { default as pick } from './x.js';", false),
            (
                "import { default /* original */ as pick } from './x.js';",
                false,
            ),
        ] {
            let source = format!("{declaration}\nexport function run() {{ return pick(1); }}\n");
            let extraction = extract(language, &source);
            let reference = call_at(&extraction, &source, "pick(1)");
            // Both syntaxes retain the same established identity and one-entry import context.
            assert_eq!(
                reference.raw_name, "import-alias:pick:default",
                "{language}: {declaration}"
            );
            assert_eq!(
                reference.hints.get("imports"),
                Some(&json!({"pick":"./x.js"}))
            );
            assert_eq!(
                reference
                    .hints
                    .get("plain_default_import")
                    .and_then(Value::as_bool),
                plain.then_some(true),
                "{language}: {declaration}"
            );
        }
    }
}

#[test]
fn plain_default_import_hint_excludes_shadows_members_invalid_and_type_only_bindings_717() {
    let source = "import pick from './x.js';\nimport * as ns from './namespace.js';\nfunction direct() { pick(1); }\nfunction parameter(pick) { pick(2); }\nfunction local() { function pick() {} pick(3); }\nfunction member(object) { object.pick(4); ns.pick(5); }\nfunction alias() { const indirect = pick; indirect(6); }\n";
    for language in LANGUAGES {
        let extraction = extract(language, source);
        assert_eq!(
            call_at(&extraction, source, "pick(1)")
                .hints
                .get("plain_default_import"),
            Some(&json!(true))
        );
        for expression in [
            "pick(2)",
            "pick(3)",
            "object.pick(4)",
            "ns.pick(5)",
            "indirect(6)",
        ] {
            assert!(
                !call_at(&extraction, source, expression)
                    .hints
                    .contains_key("plain_default_import"),
                "{language}: {expression} is not an unshadowed direct import call"
            );
        }
        for declarations in [
            "import pick from './x.js'; import pick from './other.js';",
            "import pick from './x.js'; import { default as pick } from './x.js';",
            "import pick from './x.js'; function pick() {}",
            r"import pick from './\u0078.js';",
        ] {
            let source = format!("{declarations}\nfunction run() {{ pick(7); }}\n");
            let extraction = extract(language, &source);
            assert!(
                !call_at(&extraction, &source, "pick(7)")
                    .hints
                    .contains_key("plain_default_import"),
                "{language}: {declarations} does not establish one usable plain binding"
            );
        }
    }
    for language in ["typescript", "tsx"] {
        for declaration in [
            "import type pick from './x.js';",
            "import { type default as pick } from './x.js';",
        ] {
            let source = format!("{declaration}\nfunction run() {{ pick(8); }}\n");
            let extraction = extract(language, &source);
            assert!(
                !call_at(&extraction, &source, "pick(8)")
                    .hints
                    .contains_key("plain_default_import"),
                "{language}: type-only binding must not enable compatibility fallback"
            );
        }
    }
}
