// SPDX-License-Identifier: MIT
//! #717: a default import must not call a same-named named export.
//! Real CLI indexing, edge export and blast-radius share one scratch SQLite store.

use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use wicked_estate_core::{
    Edge, EdgeKind, GraphRead, GraphWrite, Node, NodeKind, Provenance, SymbolId,
};
use wicked_estate_store::SqliteStore;

const DEFAULT_CONSUMER: &str =
    "import pick from './x.mjs';\nexport function run() { return pick(); }\n";
const EXPORTS: &str =
    "export default function actual() { return 1; }\nexport function pick() { return 2; }\n";

#[derive(Clone, Copy)]
struct Caller<'a> {
    file: &'a str,
    id: &'a str,
    expression: &'a str,
}

#[derive(Clone, Copy)]
struct Target {
    file: &'static str,
    name: &'static str,
    id: &'static str,
}

const CALLER: Caller<'static> = Caller {
    file: "main.js",
    id: "ts-javascript . . . main/run().",
    expression: "pick()",
};
const ACTUAL: Target = Target {
    file: "x.mjs",
    name: "actual",
    id: "ts-javascript . . . x/actual().",
};
const PICK: Target = Target {
    file: "x.mjs",
    name: "pick",
    id: "ts-javascript . . . x/pick().",
};

struct Fixture {
    scratch: tempfile::TempDir,
    input: PathBuf,
    home: PathBuf,
    db: PathBuf,
    label: Option<&'static str>,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let input = scratch.path().join("input");
        let home = scratch.path().join("home");
        fs::create_dir(&input).unwrap();
        for name in [
            "tmp",
            "config",
            "cache",
            "appdata",
            "localappdata",
            "wicked",
        ] {
            fs::create_dir_all(home.join(name)).unwrap();
        }
        let fixture = Self {
            db: scratch.path().join("graph.db"),
            scratch,
            input,
            home,
            label: None,
        };
        for (name, text) in files {
            fixture.write(name, text);
        }
        fixture
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.input.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn labelled(mut self, label: &'static str) -> Self {
        self.label = Some(label);
        self
    }

    fn source(&self, stored_file: &str) -> String {
        let file = self
            .label
            .and_then(|label| stored_file.strip_prefix(label)?.strip_prefix('/'))
            .unwrap_or(stored_file);
        fs::read_to_string(self.input.join(file)).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wicked-estate"));
        command.env_clear();
        for (key, value) in std::env::vars_os() {
            if matches!(
                key.to_string_lossy().to_ascii_uppercase().as_str(),
                "SYSTEMROOT" | "WINDIR" | "COMSPEC" | "PATHEXT" | "SYSTEMDRIVE"
            ) {
                command.env(key, value);
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            command.env(
                "PATH",
                std::env::join_paths(std::env::split_paths(&path).filter(|p| p.is_absolute()))
                    .expect("absolute PATH"),
            );
        }
        command.args(args);
        if args.first() == Some(&"index") {
            if let Some(label) = self.label {
                command.args(["--repo", label]);
            }
        }
        let output = command
            .current_dir(&self.input)
            .arg("--db")
            .arg(&self.db)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("APPDATA", self.home.join("appdata"))
            .env("LOCALAPPDATA", self.home.join("localappdata"))
            .env("TMPDIR", self.home.join("tmp"))
            .env("TMP", self.home.join("tmp"))
            .env("TEMP", self.home.join("tmp"))
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("WICKED_HOME", self.home.join("wicked"))
            .env("GIT_CEILING_DIRECTORIES", self.scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NoDefaultCurrentDirectoryInExePath", "1")
            .env(
                "WICKED_ESTATE_EMIT_PROGRAM",
                self.scratch.path().join("missing-bus-emitter"),
            )
            .env(
                "WICKED_ESTATE_EMIT_DEADLETTER",
                self.scratch.path().join("emit.ndjson"),
            )
            .output()
            .expect("spawn wicked-estate");
        assert!(
            output.status.success(),
            "{args:?}: status={}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn index(&self) {
        self.run(&["index", "."]);
    }

    fn store(&self) -> SqliteStore {
        SqliteStore::open_readonly(self.db.to_str().unwrap()).expect("CLI-created store")
    }

    fn calls(&self, caller: Caller<'_>) -> Vec<Edge> {
        let output = self.run(&["export", "--edges-only", "--format", "json"]);
        let exported: Value = serde_json::from_slice(&output.stdout).expect("CLI edge export");
        assert!(exported["nodes"].as_array().unwrap().is_empty());
        let edges: Vec<Edge> = serde_json::from_value(exported["edges"].clone()).unwrap();
        edges
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls && edge.source.as_str() == caller.id)
            .collect()
    }

    fn assert_blast(&self, caller: Caller<'_>, target: Target, includes_caller: bool) {
        self.assert_blast_kind(caller, target, includes_caller, NodeKind::Function);
    }

    fn assert_blast_kind(
        &self,
        caller: Caller<'_>,
        target: Target,
        includes_caller: bool,
        kind: NodeKind,
    ) {
        {
            let store = self.store();
            let node = store.get_node(&SymbolId::from(target.id)).unwrap().unwrap();
            assert_eq!(node.name, target.name);
            assert_eq!(node.kind, kind);
            assert_eq!(node.location.file, target.file);
        }
        let output = self.run(&["blast-radius", "--id", target.id, "--depth", "4", "--json"]);
        let blast: Value = serde_json::from_slice(&output.stdout).expect("CLI blast-radius");
        assert_eq!(blast["target"], target.id);
        assert_eq!(blast["truncated_dependents"], 0);
        let rows: Vec<_> = blast["dependents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["id"] == caller.id)
            .collect();
        if includes_caller {
            assert_eq!(rows.len(), 1, "exact caller is a direct dependent: {blast}");
            let row = rows[0];
            assert_eq!(row["name"], "run");
            assert_eq!(row["kind"], "function");
            assert_eq!(row["file"], caller.file);
            assert_eq!(row["depth"], 1);
            assert!(
                row["via"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|hop| hop["kind"] == "calls" && hop["id"] == target.id),
                "blast radius must follow the exact Calls edge: {row}"
            );
        } else {
            assert!(rows.is_empty(), "unrelated export has no caller: {blast}");
        }
    }

    fn assert_bound(&self, caller: Caller<'_>, target: Target, wrong: &[Target]) -> Edge {
        self.assert_bound_kind(caller, target, wrong, NodeKind::Function)
    }

    fn assert_bound_kind(
        &self,
        caller: Caller<'_>,
        target: Target,
        wrong: &[Target],
        kind: NodeKind,
    ) -> Edge {
        let mut calls = self.calls(caller);
        assert_eq!(calls.len(), 1, "one exact Calls edge: {calls:?}");
        let edge = calls.remove(0);
        // The baseline's wrong named-export target fails here before later assertions.
        assert_eq!(edge.target.as_str(), target.id);
        assert_eq!(edge.source.as_str(), caller.id);
        let source = self.source(caller.file);
        assert_eq!(source.match_indices(caller.expression).count(), 1);
        let start = source.find(caller.expression).unwrap();
        let site = edge
            .location
            .as_ref()
            .expect("Calls retain their exact site");
        assert_eq!(site.file, caller.file);
        assert_eq!(site.span.start_byte as usize, start);
        assert_eq!(site.span.end_byte as usize, start + caller.expression.len());
        assert_eq!(
            site.span.start_line as usize,
            source[..start]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
        );
        assert_eq!(edge.provenance, Provenance::ImportMap);
        assert_eq!(edge.resolved_by, "import-map-resolver");
        assert_eq!(edge.confidence.get(), 0.63);
        assert_eq!(
            edge.metadata.get("via").and_then(Value::as_str),
            Some("import-map")
        );
        {
            let store = self.store();
            let caller_id = SymbolId::from(caller.id);
            let node = store.get_node(&caller_id).unwrap().unwrap();
            assert_eq!(node.name, "run");
            assert_eq!(node.kind, NodeKind::Function);
            assert_eq!(node.location.file, caller.file);
            assert_eq!(
                store.file_content(caller.file).unwrap().as_deref(),
                Some(source.as_str())
            );
            assert_eq!(
                store.count_unresolved_refs_from(&[caller_id]).unwrap(),
                Some(0)
            );
        }
        self.assert_blast_kind(caller, target, true, kind);
        for other in wrong {
            self.assert_blast(caller, *other, false);
        }
        edge
    }

    fn assert_repeat_and_force(&self, caller: Caller<'_>, target: Target, wrong: &[Target]) {
        let initial = self.assert_bound(caller, target, wrong);
        self.index();
        assert_eq!(self.assert_bound(caller, target, wrong), initial);
        self.run(&["index", ".", "--force"]);
        // Backfill preserves byte-exact sites but may not persist the original columns.
        let forced = self.assert_bound(caller, target, wrong);
        assert_eq!(forced.source, initial.source);
        assert_eq!(forced.target, initial.target);
    }

    fn assert_parked(&self, caller: Caller<'_>, wrong: &[Target]) {
        assert!(self.calls(caller).is_empty(), "no substitute Calls edge");
        assert_eq!(
            self.store()
                .count_unresolved_refs_from(&[SymbolId::from(caller.id)])
                .unwrap(),
            Some(1),
            "the original single call remains unresolved"
        );
        for target in wrong {
            self.assert_blast(caller, *target, false);
        }
    }

    fn assert_default_metadata(&self) {
        let output = self.run(&["export", "--format", "json"]);
        let exported: Value = serde_json::from_slice(&output.stdout).expect("CLI graph export");
        let exported_nodes: Vec<Node> = serde_json::from_value(exported["nodes"].clone()).unwrap();
        let stored_nodes = self.store().all_nodes().unwrap();
        for nodes in [&exported_nodes, &stored_nodes] {
            for (file, key, expected) in [
                ("main.js", "default_imports", json!(["./x.mjs"])),
                ("x.mjs", "default_export", json!(["actual"])),
            ] {
                let matches: Vec<_> = nodes
                    .iter()
                    .filter(|node| node.kind == NodeKind::File && node.location.file == file)
                    .collect();
                assert_eq!(matches.len(), 1, "one File node for {file}");
                assert_eq!(matches[0].metadata.get(key), Some(&expected));
            }
            for node in nodes.iter().filter(|node| node.kind != NodeKind::File) {
                assert!(!node.metadata.contains_key("default_export"));
                assert!(!node.metadata.contains_key("default_imports"));
            }
        }
    }
}

#[test]
fn default_import_calls_the_default_export_not_a_same_named_export_717() {
    let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER), ("x.mjs", EXPORTS)]);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn named_import_keeps_the_named_export_beside_a_default_717() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { pick } from './x.mjs';\nexport function run() { return pick(); }\n",
        ),
        ("x.mjs", EXPORTS),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, PICK, &[ACTUAL]);
}

#[test]
fn named_default_alias_calls_the_default_export_not_its_local_name_717() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { default as pick } from './x.mjs';\nexport function run() { return pick(); }\n",
        ),
        ("x.mjs", EXPORTS),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn typescript_default_import_uses_the_configured_js_to_ts_path_717() {
    let caller = Caller {
        file: "main.ts",
        id: "ts-typescript . . . main/run().",
        expression: "pick()",
    };
    let actual = Target {
        file: "x.ts",
        name: "actual",
        id: "ts-typescript . . . x/actual().",
    };
    let pick = Target {
        file: "x.ts",
        name: "pick",
        id: "ts-typescript . . . x/pick().",
    };
    let fixture = Fixture::new(&[
        (
            "main.ts",
            "import pick from './x.js';\nexport function run(): number { return pick(); }\n",
        ),
        (
            "x.ts",
            "export default function actual(): number { return 1; }\nexport function pick(): number { return 2; }\n",
        ),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(caller, actual, &[pick]);
}

#[test]
fn a_later_default_export_binds_the_unchanged_parked_caller_717() {
    let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER)]);
    fixture.index();
    assert!(fixture.calls(CALLER).is_empty());
    assert_eq!(
        fixture
            .store()
            .count_unresolved_refs_from(&[SymbolId::from(CALLER.id)])
            .unwrap(),
        Some(1)
    );
    fixture.write("x.mjs", EXPORTS);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn changing_the_default_export_retargets_an_unchanged_caller_717() {
    // Keep every definition and its source span identical. Only the export designation changes,
    // so invalidation cannot depend on a newly added name or a changed definition signature.
    let before = "function actual() { return 1; }\nfunction replacement() { return 3; }\nexport function pick() { return 2; }\nexport default actual;\n";
    let after = before.replace("export default actual;", "export default replacement;");
    let replacement = Target {
        file: "x.mjs",
        name: "replacement",
        id: "ts-javascript . . . x/replacement().",
    };
    let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER), ("x.mjs", before)]);
    fixture.index();
    fixture.assert_bound(CALLER, ACTUAL, &[replacement, PICK]);
    fixture.write("x.mjs", &after);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, replacement, &[ACTUAL, PICK]);
}

#[test]
fn adding_a_default_to_an_existing_file_binds_the_unchanged_caller_717() {
    let fixture = Fixture::new(&[
        ("main.js", DEFAULT_CONSUMER),
        ("x.mjs", "export function pick() { return 2; }\n"),
    ]);
    fixture.index();
    assert!(fixture.calls(CALLER).is_empty());
    assert_eq!(
        fixture
            .store()
            .count_unresolved_refs_from(&[SymbolId::from(CALLER.id)])
            .unwrap(),
        Some(1)
    );
    fixture.assert_blast(CALLER, PICK, false);
    fixture.write("x.mjs", EXPORTS);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn a_local_export_alias_selects_the_default_definition_717() {
    let fixture = Fixture::new(&[
        ("main.js", DEFAULT_CONSUMER),
        (
            "x.mjs",
            "function actual() { return 1; }\nexport { actual as default };\nexport function pick() { return 2; }\n",
        ),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn an_extensionless_default_import_selects_the_default_definition_717() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import pick from './x';\nexport function run() { return pick(); }\n",
        ),
        ("x.js", EXPORTS),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(
        CALLER,
        Target {
            file: "x.js",
            ..ACTUAL
        },
        &[Target {
            file: "x.js",
            ..PICK
        }],
    );
}

#[test]
fn a_missing_default_export_does_not_bind_a_named_export_717() {
    let fixture = Fixture::new(&[
        ("main.js", DEFAULT_CONSUMER),
        ("x.mjs", "export function pick() { return 2; }\n"),
    ]);
    fixture.index();
    assert!(
        fixture.calls(CALLER).is_empty(),
        "the named pick is not a default export"
    );
    assert_eq!(
        fixture
            .store()
            .count_unresolved_refs_from(&[SymbolId::from(CALLER.id)])
            .unwrap(),
        Some(1)
    );
    fixture.assert_blast(CALLER, PICK, false);
}

#[test]
fn default_identity_metadata_survives_cli_export_and_store_reopen_717() {
    let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER), ("x.mjs", EXPORTS)]);
    fixture.index();
    fixture.assert_bound(CALLER, ACTUAL, &[PICK]);
    fixture.assert_default_metadata();
    fixture.index();
    fixture.assert_default_metadata();
    fixture.run(&["index", ".", "--force"]);
    fixture.assert_default_metadata();
}

#[test]
fn deleting_and_restoring_the_default_export_updates_an_unchanged_caller_717() {
    let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER), ("x.mjs", EXPORTS)]);
    fixture.index();
    fixture.assert_bound(CALLER, ACTUAL, &[PICK]);
    fixture.write(
        "x.mjs",
        &EXPORTS.replace("export default function", "export function"),
    );
    fixture.index();
    fixture.assert_parked(CALLER, &[ACTUAL, PICK]);
    fixture.write("x.mjs", EXPORTS);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn deleting_and_readding_the_module_updates_an_unchanged_default_caller_717() {
    let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER), ("x.mjs", EXPORTS)]);
    fixture.index();
    fixture.assert_bound(CALLER, ACTUAL, &[PICK]);
    fs::remove_file(fixture.input.join("x.mjs")).unwrap();
    fixture.index();
    fixture.assert_parked(CALLER, &[]);
    for target in [ACTUAL, PICK] {
        assert!(
            fixture
                .store()
                .get_node(&SymbolId::from(target.id))
                .unwrap()
                .is_none()
        );
    }
    fixture.write("x.mjs", EXPORTS);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn an_older_file_field_shape_parks_until_force_reextracts_the_dependency_717() {
    let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER), ("x.mjs", EXPORTS)]);
    fixture.index();
    fixture.assert_bound(CALLER, ACTUAL, &[PICK]);
    fixture.assert_default_metadata();
    {
        // Emulate only the absent File keys documented for the 0.39.1 writer. Every Node,
        // file digest and version marker comes from this actual CLI-created store; this is
        // not a claim that CI ran an older executable or an entire old-store upgrade.
        let mut store = SqliteStore::open(&fixture.db).unwrap();
        let originals = store.all_nodes().unwrap();
        let mut files: Vec<_> = originals
            .iter()
            .filter(|node| node.kind == NodeKind::File)
            .cloned()
            .collect();
        let mut removed = 0;
        for node in &mut files {
            removed += usize::from(node.metadata.remove("default_export").is_some());
            removed += usize::from(node.metadata.remove("default_imports").is_some());
        }
        assert_eq!(removed, 2, "exactly the two writer-added File fields");
        store.begin_batch().unwrap();
        store.upsert_nodes(&files).unwrap();
        store.commit_batch().unwrap();
        for mut expected in originals {
            if expected.kind == NodeKind::File {
                expected.metadata.remove("default_export");
                expected.metadata.remove("default_imports");
            }
            assert_eq!(
                store.get_node(&expected.symbol).unwrap().as_ref(),
                Some(&expected)
            );
        }
    }
    // Re-extract the caller with this version while leaving its dependency source unchanged.
    fixture.write("main.js", &DEFAULT_CONSUMER.replace("pick();", "pick(1);"));
    let caller = Caller {
        expression: "pick(1)",
        ..CALLER
    };
    fixture.index();
    fixture.assert_parked(caller, &[ACTUAL, PICK]);
    fixture.run(&["index", ".", "--force"]);
    fixture.assert_bound(caller, ACTUAL, &[PICK]);
    fixture.assert_default_metadata();
}

#[test]
fn a_bare_default_import_follows_the_existing_indexed_file_heuristic_717() {
    // This is the existing indexed-file heuristic for "x", not npm package resolution.
    let before = "function actual() { return 1; }\nfunction replacement() { return 3; }\nexport function pick() { return 2; }\nexport default actual;\n";
    let after = before.replace("export default actual;", "export default replacement;");
    let actual = Target {
        file: "x.js",
        ..ACTUAL
    };
    let pick = Target {
        file: "x.js",
        ..PICK
    };
    let replacement = Target {
        file: "x.js",
        name: "replacement",
        id: "ts-javascript . . . x/replacement().",
    };
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import pick from 'x';\nexport function run() { return pick(); }\n",
        ),
        ("x.js", before),
    ]);
    fixture.index();
    fixture.assert_bound(CALLER, actual, &[replacement, pick]);
    fixture.write("x.js", &after);
    fixture.index();
    fixture.assert_bound(CALLER, replacement, &[actual, pick]);
    fs::remove_file(fixture.input.join("x.js")).unwrap();
    fixture.index();
    fixture.assert_parked(CALLER, &[]);
    fixture.write("x.js", &after);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, replacement, &[actual, pick]);
}

#[test]
fn a_module_default_is_not_ambiguous_with_members_or_nested_bindings_717() {
    let fixture = Fixture::new(&[
        ("main.js", DEFAULT_CONSUMER),
        (
            "x.mjs",
            "export default function actual() { return 1; }\nclass Box { actual() { return 2; } }\nconst object = { actual() { return 3; } };\nfunction outer() { function actual() { return 4; } }\nexport function pick() { return 5; }\n",
        ),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn an_imported_local_default_ignores_member_and_nested_decoys_717() {
    let fixture = Fixture::new(&[
        ("main.js", DEFAULT_CONSUMER),
        (
            "x.mjs",
            "import { actual } from './impl.mjs';\nexport default actual;\nclass Box { actual() { return 2; } }\nfunction outer() { function actual() { return 3; } }\nexport function pick() { return 4; }\n",
        ),
        ("impl.mjs", "export function actual() { return 1; }\n"),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(
        CALLER,
        Target {
            file: "impl.mjs",
            name: "actual",
            id: "ts-javascript . . . impl/actual().",
        },
        &[PICK],
    );
}

#[test]
fn arrow_default_bindings_collapse_duplicate_callable_captures_717() {
    for declaration in ["const", "let", "export const", "export let"] {
        let source = format!(
            "{declaration} actual = () => 1;\nexport default actual;\nexport function pick() {{ return 2; }}\n"
        );
        let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER), ("x.mjs", &source)]);
        fixture.index();
        fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
    }
}

#[test]
fn an_unchanged_default_barrel_tracks_leaf_designation_and_removal_717() {
    let before = "function actual() { return 1; }\nfunction replacement() { return 3; }\nexport function pick() { return 2; }\nexport default actual;\n";
    let after = before.replace("export default actual;", "export default replacement;");
    let replacement = Target {
        file: "x.mjs",
        name: "replacement",
        id: "ts-javascript . . . x/replacement().",
    };
    let consumer = DEFAULT_CONSUMER.replace("./x.mjs", "./barrel.mjs");
    let fixture = Fixture::new(&[
        ("main.js", &consumer),
        ("barrel.mjs", "export { default } from './x.mjs';\n"),
        ("x.mjs", before),
    ]);
    fixture.index();
    fixture.assert_bound(CALLER, ACTUAL, &[replacement, PICK]);
    fixture.write("x.mjs", &after);
    fixture.index();
    fixture.assert_bound(CALLER, replacement, &[ACTUAL, PICK]);
    fixture.write("x.mjs", &after.replace("export default replacement;", ""));
    fixture.index();
    fixture.assert_parked(CALLER, &[ACTUAL, replacement, PICK]);
    fixture.write("x.mjs", &after);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, replacement, &[ACTUAL, PICK]);
}

#[test]
fn a_late_default_leaf_refreshes_the_unchanged_barrel_consumer_717() {
    let consumer = DEFAULT_CONSUMER.replace("./x.mjs", "./barrel.mjs");
    let fixture = Fixture::new(&[
        ("main.js", &consumer),
        ("barrel.mjs", "export { default } from './x.mjs';\n"),
    ]);
    fixture.index();
    fixture.assert_parked(CALLER, &[]);
    fixture.write("x.mjs", EXPORTS);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn legal_default_import_clauses_do_not_fall_back_to_named_decoys_717() {
    for (clause, expression, decoy_name, decoy_id) in [
        (
            "import pick, * as ns from './x.mjs';",
            "pick()",
            "pick",
            "ts-javascript . . . x/pick().",
        ),
        (
            "import $pick from './x.mjs';",
            "$pick()",
            "$pick",
            "ts-javascript . . . x/$pick().",
        ),
        (
            "import /* binding */ pick\nfrom /* module */ './x.mjs';",
            "pick()",
            "pick",
            "ts-javascript . . . x/pick().",
        ),
    ] {
        let consumer = format!("{clause}\nexport function run() {{ return {expression}; }}\n");
        let source = format!(
            "export default function actual() {{ return 1; }}\nexport function {decoy_name}() {{ return 2; }}\n"
        );
        let fixture = Fixture::new(&[("main.js", &consumer), ("x.mjs", &source)]);
        fixture.index();
        fixture.assert_repeat_and_force(
            Caller {
                expression,
                ..CALLER
            },
            ACTUAL,
            &[Target {
                name: decoy_name,
                id: decoy_id,
                ..PICK
            }],
        );
    }
}

#[test]
fn explicit_default_forwarding_and_transparent_wrappers_keep_real_targets_717() {
    for source in [
        "export { actual as default } from './impl.mjs';\nexport function pick() { return 2; }\n",
        "import actual from './impl.mjs';\nexport default actual;\nexport function pick() { return 2; }\n",
    ] {
        let fixture = Fixture::new(&[
            ("main.js", DEFAULT_CONSUMER),
            ("x.mjs", source),
            (
                "impl.mjs",
                "export function actual() { return 1; }\nexport default actual;\n",
            ),
        ]);
        fixture.index();
        fixture.assert_repeat_and_force(
            CALLER,
            Target {
                file: "impl.mjs",
                name: "actual",
                id: "ts-javascript . . . impl/actual().",
            },
            &[PICK],
        );
    }
    let fixture = Fixture::new(&[
        ("main.js", DEFAULT_CONSUMER),
        (
            "x.mjs",
            "function actual() { return 1; }\nexport default ((actual));\nexport function pick() { return 2; }\n",
        ),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn a_static_commonjs_default_is_not_the_named_decoy_717() {
    let consumer = DEFAULT_CONSUMER.replace("./x.mjs", "./x.cjs");
    let fixture = Fixture::new(&[
        ("main.js", &consumer),
        (
            "x.cjs",
            "function actual() { return 1; }\nfunction pick() { return 2; }\nmodule.exports = actual;\n",
        ),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(
        CALLER,
        Target {
            file: "x.cjs",
            ..ACTUAL
        },
        &[Target {
            file: "x.cjs",
            ..PICK
        }],
    );
}

#[test]
fn generator_and_class_default_exports_remain_callable_targets_717() {
    let fixture = Fixture::new(&[
        ("main.js", DEFAULT_CONSUMER),
        (
            "x.mjs",
            "export default function* actual() { yield 1; }\nexport function pick() { return 2; }\n",
        ),
    ]);
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, ACTUAL, &[PICK]);
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import Pick from './x.mjs';\nexport function run() { return new Pick(); }\n",
        ),
        (
            "x.mjs",
            "export default class Actual {}\nexport function Pick() {}\n",
        ),
    ]);
    fixture.index();
    let caller = Caller {
        expression: "new Pick()",
        ..CALLER
    };
    let target = Target {
        file: "x.mjs",
        name: "Actual",
        id: "ts-javascript . . . x/Actual#",
    };
    let decoy = Target {
        file: "x.mjs",
        name: "Pick",
        id: "ts-javascript . . . x/Pick().",
    };
    fixture.assert_bound_kind(caller, target, &[decoy], NodeKind::Class);
    fixture.index();
    fixture.assert_bound_kind(caller, target, &[decoy], NodeKind::Class);
    fixture.run(&["index", ".", "--force"]);
    fixture.assert_bound_kind(caller, target, &[decoy], NodeKind::Class);
}

#[test]
fn type_only_and_ambiguous_default_designations_do_not_create_calls_717() {
    let caller = Caller {
        file: "main.ts",
        id: "ts-typescript . . . main/run().",
        expression: "pick()",
    };
    let actual = Target {
        file: "x.ts",
        name: "actual",
        id: "ts-typescript . . . x/actual().",
    };
    let pick = Target {
        file: "x.ts",
        name: "pick",
        id: "ts-typescript . . . x/pick().",
    };
    for export in [
        "export type { actual as default };",
        "export { type actual as default };",
    ] {
        let source = format!(
            "function actual() {{ return 1; }}\nexport function pick() {{ return 2; }}\n{export}\n"
        );
        let fixture = Fixture::new(&[
            (
                "main.ts",
                "import pick from './x.js';\nexport function run() { return pick(); }\n",
            ),
            ("x.ts", &source),
        ]);
        fixture.index();
        fixture.assert_parked(caller, &[actual, pick]);
    }
    for extra_default in [
        "export default 42;",
        "export default function() {}",
        "export default missing;",
    ] {
        let source = format!("{EXPORTS}\n{extra_default}\n");
        let fixture = Fixture::new(&[("main.js", DEFAULT_CONSUMER), ("x.mjs", &source)]);
        fixture.index();
        fixture.assert_parked(CALLER, &[ACTUAL, PICK]);
    }
}

#[test]
fn higher_priority_default_twins_replace_and_restore_the_selected_target_717() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import pick from './x.js';\nexport function run() { return pick(); }\n",
        ),
        ("x.ts", "export default function typed() { return 1; }\n"),
    ]);
    let typed = Target {
        file: "x.ts",
        name: "typed",
        id: "ts-typescript . . . x/typed().",
    };
    let literal = Target {
        file: "x.js",
        name: "literal",
        id: "ts-javascript . . . x/literal().",
    };
    fixture.index();
    fixture.assert_bound(CALLER, typed, &[]);
    fixture.write("x.js", "export default function literal() { return 2; }\n");
    fixture.index();
    fixture.assert_bound(CALLER, literal, &[typed]);
    fs::remove_file(fixture.input.join("x.js")).unwrap();
    fixture.index();
    fixture.assert_repeat_and_force(CALLER, typed, &[]);
}

#[test]
fn directory_default_imports_are_rooted_and_refresh_with_repo_labels_717() {
    struct DirectoryCase {
        module: &'static str,
        source_file: &'static str,
        dependency: &'static str,
        caller: Caller<'static>,
        actual: Target,
        replacement: Target,
        label: Option<&'static str>,
    }
    let cases = [
        DirectoryCase {
            module: ".",
            source_file: "main.js",
            dependency: "index.js",
            caller: CALLER,
            actual: Target {
                file: "index.js",
                name: "actual",
                id: "ts-javascript . . . index/actual().",
            },
            replacement: Target {
                file: "index.js",
                name: "replacement",
                id: "ts-javascript . . . index/replacement().",
            },
            label: None,
        },
        DirectoryCase {
            module: ".",
            source_file: "src/sub/main.js",
            dependency: "src/sub/index.js",
            caller: Caller {
                file: "src/sub/main.js",
                id: "ts-javascript . . . src/sub/main/run().",
                expression: "pick()",
            },
            actual: Target {
                file: "src/sub/index.js",
                name: "actual",
                id: "ts-javascript . . . src/sub/index/actual().",
            },
            replacement: Target {
                file: "src/sub/index.js",
                name: "replacement",
                id: "ts-javascript . . . src/sub/index/replacement().",
            },
            label: None,
        },
        DirectoryCase {
            module: "..",
            source_file: "src/sub/main.js",
            dependency: "src/index.js",
            caller: Caller {
                file: "src/sub/main.js",
                id: "ts-javascript . . . src/sub/main/run().",
                expression: "pick()",
            },
            actual: Target {
                file: "src/index.js",
                name: "actual",
                id: "ts-javascript . . . src/index/actual().",
            },
            replacement: Target {
                file: "src/index.js",
                name: "replacement",
                id: "ts-javascript . . . src/index/replacement().",
            },
            label: None,
        },
        DirectoryCase {
            module: "..",
            source_file: "src/sub/main.js",
            dependency: "src/index.js",
            caller: Caller {
                file: "app/src/sub/main.js",
                id: "ts-javascript . . . app/src/sub/main/run().",
                expression: "pick()",
            },
            actual: Target {
                file: "app/src/index.js",
                name: "actual",
                id: "ts-javascript . . . app/src/index/actual().",
            },
            replacement: Target {
                file: "app/src/index.js",
                name: "replacement",
                id: "ts-javascript . . . app/src/index/replacement().",
            },
            label: Some("app"),
        },
    ];
    let before = "function actual() { return 1; }\nfunction replacement() { return 2; }\nexport default actual;\n";
    let after = before.replace("export default actual;", "export default replacement;");
    for case in cases {
        let source = format!(
            "import pick from '{}';\nexport function run() {{ return pick(); }}\n",
            case.module
        );
        let mut fixture = Fixture::new(&[
            (case.source_file, &source),
            (case.dependency, before),
            ("src/sub.js", "export default function decoy() {}\n"),
            (
                "other/src/sub/index.js",
                "export default function decoy() {}\n",
            ),
        ]);
        if let Some(label) = case.label {
            fixture = fixture.labelled(label);
        }
        fixture.index();
        fixture.assert_bound(case.caller, case.actual, &[case.replacement]);
        fixture.write(case.dependency, &after);
        fixture.index();
        fixture.assert_bound(case.caller, case.replacement, &[case.actual]);
        fs::remove_file(fixture.input.join(case.dependency)).unwrap();
        fixture.index();
        fixture.assert_parked(case.caller, &[]);
        fixture.write(case.dependency, &after);
        fixture.index();
        fixture.assert_repeat_and_force(case.caller, case.replacement, &[case.actual]);
    }
}

#[test]
fn an_embedded_bare_default_caller_refreshes_for_late_and_changed_targets_717() {
    let host = "region r (\n    js:\n        ```javascript-browser\n        import actual from 'x';\n        function run() { return actual(); }\n        ```\n)\n";
    let fixture = Fixture::new(&[("page.apx", host)]);
    fixture.index();
    let callers: Vec<_> = fixture
        .store()
        .all_nodes()
        .unwrap()
        .into_iter()
        .filter(|node| {
            node.kind == NodeKind::Function
                && node.name == "run"
                && node.location.file == "page.apx"
        })
        .collect();
    assert_eq!(callers.len(), 1, "one function in the real embedded region");
    let caller_id = callers[0].symbol.as_str();
    assert!(caller_id.starts_with("ts-javascript . . . page.apx/"));
    let caller = Caller {
        file: "page.apx",
        id: caller_id,
        expression: "actual()",
    };
    fixture.assert_parked(caller, &[]);
    let before = "function actual() { return 1; }\nfunction replacement() { return 2; }\nexport default actual;\n";
    let after = before.replace("export default actual;", "export default replacement;");
    let actual = Target {
        file: "x.js",
        ..ACTUAL
    };
    let replacement = Target {
        file: "x.js",
        name: "replacement",
        id: "ts-javascript . . . x/replacement().",
    };
    fixture.write("x.js", before);
    fixture.index();
    fixture.assert_bound(caller, actual, &[replacement]);
    fixture.write("x.js", &after);
    fixture.index();
    fixture.assert_repeat_and_force(caller, replacement, &[actual]);
}

#[test]
fn an_observed_older_plain_default_row_stays_parked_instead_of_binding_a_decoy_717() {
    let fixture = Fixture::new(&[
        ("main.js", DEFAULT_CONSUMER),
        ("x.mjs", "// target not yet available\n"),
    ]);
    fixture.index();
    fixture.assert_parked(CALLER, &[]);
    let old_key;
    {
        let mut store = SqliteStore::open(&fixture.db).unwrap();
        let current = store
            .unresolved_refs_for_name("import-alias:pick:default")
            .unwrap();
        assert_eq!(current.len(), 1);
        let mut old = current[0].clone();
        // Exact seven-column shape captured from published 0.39.1 (CLI binary SHA256
        // 3fcd28d59c040aa4e2d32478bc2451e3d3eae9096bad5375fae77b715afa34a5).
        // The old writer emitted plain pick, Calls, main/run, main.js, line 1, bytes 59..65,
        // and file_call_refs "[]". Nodes and the physical call site still come from the CLI.
        assert_eq!(old.from.as_str(), CALLER.id);
        assert_eq!(old.kind, EdgeKind::Calls);
        assert_eq!(old.location.file, "main.js");
        assert_eq!(old.location.span.start_line, 1);
        assert_eq!(old.location.span.start_byte, 59);
        assert_eq!(old.location.span.end_byte, 65);
        old.raw_name = "pick".into();
        old.hints.clear();
        let mut files: Vec<_> = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|node| node.kind == NodeKind::File)
            .collect();
        for node in &mut files {
            node.metadata.remove("default_export");
            node.metadata.remove("default_imports");
        }
        store.begin_batch().unwrap();
        store.upsert_nodes(&files).unwrap();
        assert_eq!(store.delete_unresolved_refs(&current).unwrap(), 1);
        store.upsert_unresolved_refs(&[old]).unwrap();
        store.set_file_call_refs("main.js", "[]").unwrap();
        store.set_file_call_refs("x.mjs", "[]").unwrap();
        store.commit_batch().unwrap();
        old_key = serde_json::to_value(store.unresolved_refs_for_name("pick").unwrap()).unwrap();
    }
    // Same-version absent-key simulation, not an assertion that this test ran an old binary.
    // Only the dependency changes; the old caller remains untouched and may not guess pick.
    fixture.write("x.mjs", EXPORTS);
    fixture.index();
    fixture.assert_parked(CALLER, &[ACTUAL, PICK]);
    assert_eq!(
        serde_json::to_value(fixture.store().unresolved_refs_for_name("pick").unwrap()).unwrap(),
        old_key
    );
    fixture.run(&["index", ".", "--force"]);
    fixture.assert_bound(CALLER, ACTUAL, &[PICK]);
}

#[test]
fn an_observed_older_bare_default_with_recorded_hints_stays_parked_717() {
    let source = "import pick from 'x';\nexport function run(input) { return pick(input); }\n";
    let caller = Caller {
        expression: "pick(input)",
        ..CALLER
    };
    let actual = Target {
        file: "x.js",
        ..ACTUAL
    };
    let pick = Target {
        file: "x.js",
        ..PICK
    };
    let fixture = Fixture::new(&[
        ("main.js", source),
        ("x.js", "// target not yet available\n"),
    ]);
    fixture.index();
    fixture.assert_parked(caller, &[]);
    // Exact recorded JSON from published 0.39.1, published-older-bare-recorded-r2 receipt
    // (binary SHA256 3fcd28d59c040aa4e2d32478bc2451e3d3eae9096bad5375fae77b715afa34a5).
    // A parameter producer makes the old record nonempty; pick(1) instead records [].
    let old_recorded = json!([{
        "from": "ts-javascript . . . main/run().",
        "raw_name": "pick",
        "kind": "calls",
        "location": {
            "file": "main.js",
            "span": {
                "start_byte": 58, "end_byte": 69,
                "start_line": 1, "start_col": 36, "end_line": 1, "end_col": 47
            }
        },
        "hints": {
            "imports": {"pick": "x"},
            "value_flow": {"args": [{
                "kind": "parameter", "name": "input", "slot": 0,
                "symbol": "value synthetic ts-javascript . . . main/run().:param:input:"
            }]}
        }
    }]);
    let old_key;
    {
        let mut store = SqliteStore::open(&fixture.db).unwrap();
        let current = store
            .unresolved_refs_for_name("import-alias:pick:default")
            .unwrap();
        assert_eq!(current.len(), 1);
        let mut old = current[0].clone();
        assert_eq!(old.from.as_str(), caller.id);
        assert_eq!(old.kind, EdgeKind::Calls);
        assert_eq!(old.location.file, "main.js");
        assert_eq!(old.location.span.start_line, 1);
        assert_eq!(old.location.span.start_byte, 58);
        assert_eq!(old.location.span.end_byte, 69);
        old.raw_name = "pick".into();
        old.hints.clear(); // Parked rows have seven columns; the hints live in file_call_refs.
        let mut recorded: Value =
            serde_json::from_str(&store.file_call_refs("main.js").unwrap().unwrap()).unwrap();
        assert_eq!(recorded.as_array().unwrap().len(), 1);
        assert_eq!(recorded[0]["raw_name"], "import-alias:pick:default");
        recorded[0]["raw_name"] = json!("pick");
        // Explicit old-field simulation: the observed 0.39.1 record predates this hint.
        assert_eq!(
            recorded[0]["hints"]
                .as_object_mut()
                .unwrap()
                .remove("plain_default_import"),
            Some(json!(true))
        );
        assert_eq!(
            recorded, old_recorded,
            "the real CLI retains the observed site and hints"
        );
        let mut files: Vec<_> = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|node| node.kind == NodeKind::File)
            .collect();
        for node in &mut files {
            node.metadata.remove("default_export");
            node.metadata.remove("default_imports");
        }
        store.begin_batch().unwrap();
        store.upsert_nodes(&files).unwrap();
        assert_eq!(store.delete_unresolved_refs(&current).unwrap(), 1);
        store.upsert_unresolved_refs(&[old]).unwrap();
        store
            .set_file_call_refs("main.js", &serde_json::to_string(&old_recorded).unwrap())
            .unwrap();
        store.commit_batch().unwrap();
        old_key = serde_json::to_value(store.unresolved_refs_for_name("pick").unwrap()).unwrap();
    }
    // Same-version old-field simulation, not execution of an older binary in this test.
    // Recorded bare scope must trigger fresh binding-kind recovery before plain-name backfill.
    fixture.write("x.js", EXPORTS);
    fixture.index();
    fixture.assert_parked(caller, &[actual, pick]);
    let store = fixture.store();
    assert_eq!(
        serde_json::to_value(store.unresolved_refs_for_name("pick").unwrap()).unwrap(),
        old_key
    );
    assert_eq!(
        serde_json::from_str::<Value>(&store.file_call_refs("main.js").unwrap().unwrap()).unwrap(),
        old_recorded
    );
    drop(store);
    fixture.run(&["index", ".", "--force"]);
    fixture.assert_bound(caller, actual, &[pick]);
}

#[test]
fn a_default_forwarded_named_export_ignores_private_and_default_only_locals_717() {
    for bridge in [
        "function actual() { return 2; }\nexport { actual } from './impl.mjs';\n",
        "function actual() { return 2; }\nexport * from './impl.mjs';\n",
        "export default function actual() { return 2; }\nexport * from './impl.mjs';\n",
    ] {
        let fixture = Fixture::new(&[
            (
                "main.js",
                "import pick from './entry.mjs';\nexport function run() { return pick(); }\n",
            ),
            (
                "entry.mjs",
                "export { actual as default } from './bridge.mjs';\nexport function pick() { return 4; }\n",
            ),
            ("bridge.mjs", bridge),
            ("impl.mjs", "export function actual() { return 1; }\n"),
        ]);
        fixture.index();
        fixture.assert_repeat_and_force(
            CALLER,
            Target {
                file: "impl.mjs",
                name: "actual",
                id: "ts-javascript . . . impl/actual().",
            },
            &[
                Target {
                    file: "entry.mjs",
                    name: "pick",
                    id: "ts-javascript . . . entry/pick().",
                },
                Target {
                    file: "bridge.mjs",
                    name: "actual",
                    id: "ts-javascript . . . bridge/actual().",
                },
            ],
        );
    }
}

#[test]
fn named_imports_preserve_the_accepted_default_local_and_opaque_default_limits_717() {
    let caller = Caller {
        expression: "actual()",
        ..CALLER
    };
    let retained_local = Target {
        file: "bridge.mjs",
        name: "actual",
        id: "ts-javascript . . . bridge/actual().",
    };
    let javascript_named_target = Target {
        file: "impl.mjs",
        name: "actual",
        id: "ts-javascript . . . impl/actual().",
    };
    for bridge in [
        // W5 default-local collision: the local default and forwarded named actual differ.
        "export default function actual() { return 2; }\nexport { actual } from './impl.mjs';\n",
        // W5 opaque-default limit: {} is not the local actual, but the opaque marker keeps it.
        "function actual() { return 2; }\nexport default {};\nexport * from './impl.mjs';\n",
    ] {
        let fixture = Fixture::new(&[
            (
                "main.js",
                "import { actual } from './bridge.mjs';\nexport function run() { return actual(); }\n",
            ),
            ("bridge.mjs", bridge),
            ("impl.mjs", "export function actual() { return 1; }\n"),
        ]);
        fixture.index();
        fixture.assert_repeat_and_force(caller, retained_local, &[javascript_named_target]);
    }
}

// Coordinator 18:44 compatibility rule: undesignatable direct defaults retain #721's
// opaque-default/main fallback unless an accepted #717 row already requires unresolved.
// Both defaults below evaluate to objects, so this local Calls edge is a preserved W5
// limitation, not a claim that JavaScript calls the private actual function.
#[test]
fn a_direct_opaque_default_preserves_the_accepted_local_fallback_717() {
    let caller = Caller {
        expression: "actual()",
        ..CALLER
    };
    let retained_local = Target {
        file: "bridge.mjs",
        name: "actual",
        id: "ts-javascript . . . bridge/actual().",
    };
    let named_route = Target {
        file: "impl.mjs",
        name: "actual",
        id: "ts-javascript . . . impl/actual().",
    };
    for bridge in [
        "function actual() { return 2; }\nexport default {};\nexport * from './impl.mjs';\n",
        "function actual() { return 2; }\nexport default (0, {});\nexport * from './impl.mjs';\n",
    ] {
        let fixture = Fixture::new(&[
            (
                "main.js",
                "import actual from './bridge.mjs';\nexport function run() { return actual(); }\n",
            ),
            ("bridge.mjs", bridge),
            ("impl.mjs", "export function actual() { return 1; }\n"),
        ]);
        fixture.index();
        fixture.assert_repeat_and_force(caller, retained_local, &[named_route]);
    }
}

#[test]
fn named_default_specifiers_and_forwarded_opaque_defaults_remain_parked_717() {
    let caller = Caller {
        expression: "actual()",
        ..CALLER
    };
    let local = Target {
        file: "bridge.mjs",
        name: "actual",
        id: "ts-javascript . . . bridge/actual().",
    };
    let named_route = Target {
        file: "impl.mjs",
        name: "actual",
        id: "ts-javascript . . . impl/actual().",
    };
    for (import, entry) in [
        ("import { default as actual } from './bridge.mjs';", None),
        (
            "import actual from './entry.mjs';",
            Some("export { default } from './bridge.mjs';\n"),
        ),
        (
            "import actual from './entry.mjs';",
            Some("import forwarded from './bridge.mjs';\nexport default forwarded;\n"),
        ),
    ] {
        let main_source = format!("{import}\nexport function run() {{ return actual(); }}\n");
        let fixture = Fixture::new(&[
            ("main.js", &main_source),
            (
                "bridge.mjs",
                "function actual() { return 2; }\nexport default {};\nexport * from './impl.mjs';\n",
            ),
            ("impl.mjs", "export function actual() { return 1; }\n"),
        ]);
        if let Some(entry) = entry {
            fixture.write("entry.mjs", entry);
        }
        assert_eq!(main_source.match_indices(caller.expression).count(), 1);
        let start = main_source.find(caller.expression).unwrap();
        // Initial index, unchanged repeat, and forced re-extraction must all refuse.
        for force in [false, false, true] {
            if force {
                fixture.run(&["index", ".", "--force"]);
            } else {
                fixture.index();
            }
            fixture.assert_parked(caller, &[local, named_route]);
            let store = fixture.store();
            let parked = store
                .unresolved_refs_for_name("import-alias:actual:default")
                .unwrap();
            assert_eq!(parked.len(), 1);
            let parked = &parked[0];
            assert_eq!(parked.from.as_str(), caller.id);
            assert_eq!(parked.raw_name, "import-alias:actual:default");
            assert_eq!(parked.kind, EdgeKind::Calls);
            assert_eq!(parked.location.file, caller.file);
            assert_eq!(parked.location.span.start_line, 1);
            assert_eq!(parked.location.span.start_byte as usize, start);
            assert_eq!(
                parked.location.span.end_byte as usize,
                start + caller.expression.len()
            );
        }
    }
}
