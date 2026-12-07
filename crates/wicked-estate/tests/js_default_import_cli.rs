// SPDX-License-Identifier: MIT
//! #717: a default import must not call a same-named named export.
//! Real CLI indexing, edge export and blast-radius share one scratch SQLite store.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use wicked_estate_core::{Edge, EdgeKind, GraphRead, NodeKind, Provenance, SymbolId};
use wicked_estate_store::SqliteStore;

const DEFAULT_CONSUMER: &str =
    "import pick from './x.mjs';\nexport function run() { return pick(); }\n";
const EXPORTS: &str =
    "export default function actual() { return 1; }\nexport function pick() { return 2; }\n";

#[derive(Clone, Copy)]
struct Caller {
    file: &'static str,
    id: &'static str,
    expression: &'static str,
}

#[derive(Clone, Copy)]
struct Target {
    file: &'static str,
    name: &'static str,
    id: &'static str,
}

const CALLER: Caller = Caller {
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
        let output = command
            .current_dir(&self.input)
            .args(args)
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

    fn calls(&self, caller: Caller) -> Vec<Edge> {
        let output = self.run(&["export", "--edges-only", "--format", "json"]);
        let exported: Value = serde_json::from_slice(&output.stdout).expect("CLI edge export");
        assert!(exported["nodes"].as_array().unwrap().is_empty());
        let edges: Vec<Edge> = serde_json::from_value(exported["edges"].clone()).unwrap();
        edges
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls && edge.source.as_str() == caller.id)
            .collect()
    }

    fn assert_blast(&self, caller: Caller, target: Target, includes_caller: bool) {
        {
            let store = self.store();
            let node = store.get_node(&SymbolId::from(target.id)).unwrap().unwrap();
            assert_eq!(node.name, target.name);
            assert_eq!(node.kind, NodeKind::Function);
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

    fn assert_bound(&self, caller: Caller, target: Target, wrong: &[Target]) -> Edge {
        let mut calls = self.calls(caller);
        assert_eq!(calls.len(), 1, "one exact Calls edge: {calls:?}");
        let edge = calls.remove(0);
        // The baseline's wrong named-export target fails here before later assertions.
        assert_eq!(edge.target.as_str(), target.id);
        assert_eq!(edge.source.as_str(), caller.id);
        let source = fs::read_to_string(self.input.join(caller.file)).unwrap();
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
        self.assert_blast(caller, target, true);
        for other in wrong {
            self.assert_blast(caller, *other, false);
        }
        edge
    }

    fn assert_repeat_and_force(&self, caller: Caller, target: Target, wrong: &[Target]) {
        let initial = self.assert_bound(caller, target, wrong);
        self.index();
        assert_eq!(self.assert_bound(caller, target, wrong), initial);
        self.run(&["index", ".", "--force"]);
        // Backfill preserves byte-exact sites but may not persist the original columns.
        let forced = self.assert_bound(caller, target, wrong);
        assert_eq!(forced.source, initial.source);
        assert_eq!(forced.target, initial.target);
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
