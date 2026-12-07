// SPDX-License-Identifier: MIT
//! #715: preserve released Calls and blast-radius for seven explicit-import export forms.
//! The first assertion in each row requires the missing edge before repeat/force checks.
//! Published 0.39.1 uses scoped-name-resolver at 0.62, same-dir. Only the default-forward
//! row now has explicit default-import evidence at 0.63; the other rows retain that fallback.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use wicked_estate_core::{Edge, EdgeKind, GraphRead, NodeKind, Provenance, SymbolId};
use wicked_estate_store::SqliteStore;

struct Case {
    row: &'static str,
    files: &'static [(&'static str, &'static str)],
    caller_file: &'static str,
    caller_id: &'static str,
    target_file: &'static str,
    target_name: &'static str,
    target_id: &'static str,
    expression: &'static str,
}

#[derive(Clone, Copy)]
enum Evidence {
    ReleasedFallback,
    DefaultImport,
}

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
        SqliteStore::open_readonly(self.db.to_str().unwrap()).expect("actual CLI-created store")
    }

    fn assert_bound(&self, case: &Case, evidence: Evidence) -> Edge {
        let output = self.run(&["export", "--edges-only", "--format", "json"]);
        let exported: Value =
            serde_json::from_slice(&output.stdout).expect("actual CLI edge export");
        assert_eq!(exported["nodes"].as_array().unwrap().len(), 0);
        let edges: Vec<Edge> = serde_json::from_value(exported["edges"].clone()).unwrap();
        let mut calls: Vec<_> = edges
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls && edge.source.as_str() == case.caller_id)
            .collect();
        // Keep the initial failure here: the frozen runtime emits zero Calls for this row.
        assert_eq!(
            calls.len(),
            1,
            "{}: released fallback must retain exactly one run-to-target Calls edge: {calls:?}",
            case.row
        );
        let edge = calls.remove(0);
        assert_eq!(edge.source.as_str(), case.caller_id);
        assert_eq!(edge.target.as_str(), case.target_id);

        let source = fs::read_to_string(self.input.join(case.caller_file)).unwrap();
        assert_eq!(source.match_indices(case.expression).count(), 1);
        let start = source.find(case.expression).unwrap();
        let line = source[..start].bytes().filter(|b| *b == b'\n').count();
        let column = source[..start].rsplit('\n').next().unwrap().len();
        let location = edge.location.as_ref().expect("actual call-site location");
        assert_eq!(location.file, case.caller_file);
        assert_eq!(location.span.start_byte as usize, start);
        assert_eq!(
            location.span.end_byte as usize,
            start + case.expression.len()
        );
        assert_eq!(location.span.start_line as usize, line);
        assert_eq!(location.span.end_line as usize, line);
        assert_eq!(location.span.start_col as usize, column);
        assert_eq!(
            location.span.end_col as usize,
            column + case.expression.len()
        );

        assert_eq!(edge.provenance, Provenance::ImportMap);
        match evidence {
            Evidence::ReleasedFallback => {
                assert_eq!(edge.resolved_by, "scoped-name-resolver");
                assert_eq!(edge.confidence.get(), 0.62);
                assert_eq!(
                    edge.metadata.get("scope").and_then(Value::as_str),
                    Some("same-dir")
                );
                assert!(!edge.metadata.contains_key("via"));
            }
            Evidence::DefaultImport => {
                assert_eq!(edge.resolved_by, "import-map-resolver");
                assert_eq!(edge.confidence.get(), 0.63);
                assert_eq!(
                    edge.metadata.get("via").and_then(Value::as_str),
                    Some("import-map")
                );
                assert!(!edge.metadata.contains_key("scope"));
            }
        }

        {
            let store = self.store();
            let target = store
                .get_node(&SymbolId::from(case.target_id))
                .unwrap()
                .unwrap();
            assert_eq!(target.name, case.target_name);
            assert_eq!(target.kind, NodeKind::Function);
            assert_eq!(target.location.file, case.target_file);
            let caller = store
                .get_node(&SymbolId::from(case.caller_id))
                .unwrap()
                .unwrap();
            assert_eq!(caller.name, "run");
            assert_eq!(caller.kind, NodeKind::Function);
            assert_eq!(caller.location.file, case.caller_file);
            assert_eq!(
                store.file_content(case.caller_file).unwrap().as_deref(),
                Some(source.as_str())
            );
            assert!(
                !store
                    .unresolved_refs_for_name(case.target_name)
                    .unwrap()
                    .iter()
                    .any(|reference| reference.kind == EdgeKind::Calls
                        && reference.from.as_str() == case.caller_id),
                "a successful bind must not leave the caller's reference parked"
            );
        }

        let output = self.run(&[
            "blast-radius",
            "--id",
            case.target_id,
            "--depth",
            "4",
            "--json",
        ]);
        let blast: Value = serde_json::from_slice(&output.stdout).expect("actual CLI blast-radius");
        assert_eq!(blast["target"], case.target_id);
        assert_eq!(blast["truncated_dependents"], 0);
        let caller_rows: Vec<_> = blast["dependents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["id"] == case.caller_id)
            .collect();
        assert_eq!(
            caller_rows.len(),
            1,
            "{}: exact caller must be in target blast-radius: {blast}",
            case.row
        );
        let caller = caller_rows[0];
        assert_eq!(caller["name"], "run");
        assert_eq!(caller["kind"], "function");
        assert_eq!(caller["file"], case.caller_file);
        assert_eq!(caller["depth"], 1);
        assert!(
            caller["via"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hop| hop["kind"] == "calls" && hop["id"] == case.target_id),
            "the direct dependent must be reached through the exact Calls edge: {caller}"
        );
        edge
    }
}

fn check_released_case(case: Case) {
    check_case(case, Evidence::ReleasedFallback);
}

fn check_case(case: Case, evidence: Evidence) {
    let fixture = Fixture::new(case.files);
    fixture.index();
    let initial = fixture.assert_bound(&case, evidence);
    // Every CLI command reopens the actual store. Digest-skipped and forced indexing retain it.
    fixture.index();
    assert_eq!(fixture.assert_bound(&case, evidence), initial);
    fixture.run(&["index", ".", "--force"]);
    assert_eq!(fixture.assert_bound(&case, evidence), initial);
}

#[test]
fn local_export_restores_released_cli_call_and_blast_715() {
    check_released_case(Case {
        row: "R1",
        files: &[
            ("impl.mjs", "export function f(value) { return value; }\n"),
            (
                "barrel.mjs",
                "import { f } from './impl.mjs'; export { f };\n",
            ),
            (
                "main.mjs",
                "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
            ),
        ],
        caller_file: "main.mjs",
        caller_id: "ts-javascript . . . main/run().",
        target_file: "impl.mjs",
        target_name: "f",
        target_id: "ts-javascript . . . impl/f().",
        expression: "f(value)",
    });
}

#[test]
fn default_forward_restores_released_cli_call_and_blast_715() {
    check_case(
        Case {
            row: "R2",
            files: &[
                (
                    "impl.mjs",
                    "export default function f(value) { return value; }\n",
                ),
                ("barrel.mjs", "export { default } from './impl.mjs';\n"),
                (
                    "main.mjs",
                    "import f from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
                ),
            ],
            caller_file: "main.mjs",
            caller_id: "ts-javascript . . . main/run().",
            target_file: "impl.mjs",
            target_name: "f",
            target_id: "ts-javascript . . . impl/f().",
            expression: "f(value)",
        },
        Evidence::DefaultImport,
    );
}

#[test]
fn default_as_named_component_restores_released_cli_call_and_blast_715() {
    check_released_case(Case {
        row: "R3",
        files: &[
            (
                "Button.mjs",
                "export default function Button(value) { return value; }\n",
            ),
            (
                "index.mjs",
                "export { default as Button } from './Button.mjs';\n",
            ),
            (
                "main.mjs",
                "import { Button } from './index.mjs';\nexport function run(value) { const out = Button(value); return out; }\n",
            ),
        ],
        caller_file: "main.mjs",
        caller_id: "ts-javascript . . . main/run().",
        target_file: "Button.mjs",
        target_name: "Button",
        target_id: "ts-javascript . . . Button/Button().",
        expression: "Button(value)",
    });
}

#[test]
fn bare_wildcard_branch_restores_released_cli_call_and_blast_715() {
    check_released_case(Case {
        row: "R4",
        files: &[
            ("impl.mjs", "export function f(value) { return value; }\n"),
            (
                "barrel.mjs",
                "export * from './impl.mjs'; export * from 'somepkg';\n",
            ),
            (
                "main.mjs",
                "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
            ),
        ],
        caller_file: "main.mjs",
        caller_id: "ts-javascript . . . main/run().",
        target_file: "impl.mjs",
        target_name: "f",
        target_id: "ts-javascript . . . impl/f().",
        expression: "f(value)",
    });
}

#[test]
fn typescript_local_export_restores_released_cli_call_and_blast_715() {
    check_released_case(Case {
        row: "R5",
        files: &[
            (
                "impl.ts",
                "export function f(value: number) { return value; }\n",
            ),
            (
                "barrel.ts",
                "import { f } from './impl.js'; export { f };\n",
            ),
            (
                "main.ts",
                "import { f } from './barrel.js';\nexport function run(value: number) { const out = f(value); return out; }\n",
            ),
        ],
        caller_file: "main.ts",
        caller_id: "ts-typescript . . . main/run().",
        target_file: "impl.ts",
        target_name: "f",
        target_id: "ts-typescript . . . impl/f().",
        expression: "f(value)",
    });
}

#[test]
fn unindexed_wildcard_branch_restores_released_cli_call_and_blast_715() {
    check_released_case(Case {
        row: "R6",
        files: &[
            ("impl.mjs", "export function f(value) { return value; }\n"),
            (
                "barrel.mjs",
                "export * from './impl.mjs'; export * from './gen.mjs';\n",
            ),
            (
                "main.mjs",
                "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
            ),
        ],
        caller_file: "main.mjs",
        caller_id: "ts-javascript . . . main/run().",
        target_file: "impl.mjs",
        target_name: "f",
        target_id: "ts-javascript . . . impl/f().",
        expression: "f(value)",
    });
}

#[test]
fn typescript_type_name_restores_released_cli_call_and_blast_715() {
    check_released_case(Case {
        row: "R7",
        files: &[
            (
                "impl.ts",
                "export function type(value: number) { return value; }\n",
            ),
            ("barrel.ts", "export { type } from './impl.js';\n"),
            (
                "main.ts",
                "import { type } from './barrel.js';\nexport function run(value: number) { const out = type(value); return out; }\n",
            ),
        ],
        caller_file: "main.ts",
        caller_id: "ts-typescript . . . main/run().",
        target_file: "impl.ts",
        target_name: "type",
        target_id: "ts-typescript . . . impl/type().",
        expression: "type(value)",
    });
}
