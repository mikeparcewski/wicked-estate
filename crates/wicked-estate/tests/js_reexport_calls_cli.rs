// SPDX-License-Identifier: MIT
//! #711 / PR715 R-B: exact re-export chains through the actual CLI and SQLite writer.
//! Each test indexes source, exports real Calls edges, and queries blast-radius by exact ID.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use wicked_estate_core::{Edge, EdgeKind, GraphRead, GraphWrite, NodeKind, Provenance, SymbolId};
use wicked_estate_store::SqliteStore;

const CALLER: &str = "ts-javascript . . . main/run().";

#[derive(Clone, Copy)]
struct Expected {
    file: &'static str,
    name: &'static str,
    id: &'static str,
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

    fn calls(&self) -> Vec<Edge> {
        let output = self.run(&["export", "--edges-only", "--format", "json"]);
        let exported: Value =
            serde_json::from_slice(&output.stdout).expect("actual CLI edge export");
        assert_eq!(exported["nodes"].as_array().unwrap().len(), 0);
        let edges: Vec<Edge> = serde_json::from_value(exported["edges"].clone()).unwrap();
        edges
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls && edge.source.as_str() == CALLER)
            .collect()
    }

    fn assert_target_node(&self, expected: Expected) {
        let store = self.store();
        let node = store
            .get_node(&SymbolId::from(expected.id))
            .unwrap()
            .expect("the actual indexer emitted the expected definition");
        assert_eq!(node.name, expected.name);
        assert_eq!(node.kind, NodeKind::Function);
        assert_eq!(node.location.file, expected.file);
        let caller = store.get_node(&SymbolId::from(CALLER)).unwrap().unwrap();
        assert_eq!(caller.name, "run");
        assert_eq!(caller.kind, NodeKind::Function);
        assert_eq!(caller.location.file, "main.js");
    }

    fn assert_site(&self, location: &wicked_estate_core::Location, expression: &str) {
        let source = fs::read_to_string(self.input.join("main.js")).unwrap();
        assert_eq!(source.match_indices(expression).count(), 1);
        let start = source.find(expression).unwrap();
        assert_eq!(location.file, "main.js");
        assert_eq!(location.span.start_byte as usize, start);
        assert_eq!(location.span.end_byte as usize, start + expression.len());
        assert_eq!(
            location.span.start_line as usize,
            source[..start].bytes().filter(|b| *b == b'\n').count()
        );
        assert_eq!(
            self.store().file_content("main.js").unwrap().as_deref(),
            Some(source.as_str())
        );
    }

    fn assert_blast(&self, expected: Expected, includes_caller: bool) {
        self.assert_target_node(expected);
        let output = self.run(&[
            "blast-radius",
            "--id",
            expected.id,
            "--depth",
            "4",
            "--json",
        ]);
        let blast: Value =
            serde_json::from_slice(&output.stdout).expect("actual CLI blast-radius JSON");
        assert_eq!(blast["target"], expected.id);
        assert_eq!(blast["truncated_dependents"], 0);
        let dependents = blast["dependents"].as_array().unwrap();
        let caller_rows: Vec<_> = dependents
            .iter()
            .filter(|row| row["id"] == CALLER)
            .collect();
        if includes_caller {
            assert_eq!(
                caller_rows.len(),
                1,
                "blast-radius must include the exact main.run dependent: {blast}"
            );
            let row = caller_rows[0];
            assert_eq!(row["name"], "run");
            assert_eq!(row["kind"], "function");
            assert_eq!(row["file"], "main.js");
            assert_eq!(row["depth"], 1);
            assert!(
                row["via"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|hop| hop["kind"] == "calls" && hop["id"] == expected.id),
                "the caller is reached through its Calls edge: {row}"
            );
        } else {
            assert!(
                caller_rows.is_empty(),
                "a refused or stale target must not report main.run as its dependent: {blast}"
            );
        }
    }

    fn assert_bound(
        &self,
        expression: &str,
        raw_name: &str,
        expected: Expected,
        wrong: &[Expected],
    ) {
        self.assert_target_node(expected);
        let calls = self.calls();
        assert_eq!(
            calls.len(),
            1,
            "one exact Calls edge, without filename deduplication: {calls:?}"
        );
        let edge = &calls[0];
        assert_eq!(edge.target.as_str(), expected.id);
        assert_eq!(edge.source.as_str(), CALLER);
        self.assert_site(edge.location.as_ref().unwrap(), expression);
        assert_eq!(edge.provenance, Provenance::ImportMap);
        assert_eq!(edge.resolved_by, "import-map-resolver");
        assert_eq!(edge.confidence.get(), 0.63);
        assert_eq!(
            edge.metadata.get("via").and_then(|v| v.as_str()),
            Some("import-map")
        );
        let parked = self.store().unresolved_refs_for_name(raw_name).unwrap();
        assert!(
            !parked
                .iter()
                .any(|r| r.kind == EdgeKind::Calls && r.from.as_str() == CALLER),
            "a successful bind must not leave its call parked"
        );
        self.assert_blast(expected, true);
        for target in wrong {
            self.assert_blast(*target, false);
        }
    }

    fn assert_released_bound(
        &self,
        expression: &str,
        raw_name: &str,
        expected: Expected,
        wrong: &[Expected],
    ) -> Value {
        // 0.39.1 parity, Known limit W5: preserve the released name-tier result.
        self.assert_target_node(expected);
        let calls = self.calls();
        assert_eq!(calls.len(), 1, "one exact released Calls edge: {calls:?}");
        let edge = &calls[0];
        assert_eq!(edge.source.as_str(), CALLER);
        assert_eq!(edge.target.as_str(), expected.id);
        let location = edge.location.as_ref().unwrap();
        self.assert_site(location, expression);
        let source = fs::read_to_string(self.input.join("main.js")).unwrap();
        let start = source.find(expression).unwrap();
        let end = start + expression.len();
        assert_eq!(
            location.span.start_col as usize,
            source[..start].rsplit('\n').next().unwrap().len()
        );
        assert_eq!(
            location.span.end_col as usize,
            source[..end].rsplit('\n').next().unwrap().len()
        );
        assert_eq!(
            location.span.end_line as usize,
            source[..end].bytes().filter(|b| *b == b'\n').count()
        );
        assert_eq!(edge.provenance, Provenance::ImportMap);
        assert_eq!(edge.resolved_by, "scoped-name-resolver");
        assert_eq!(edge.confidence.get(), 0.62);
        assert_eq!(
            serde_json::to_value(&edge.metadata).unwrap(),
            serde_json::json!({"scope": "same-dir"})
        );
        let parked = self.store().unresolved_refs_for_name(raw_name).unwrap();
        assert!(
            !parked
                .iter()
                .any(|r| r.kind == EdgeKind::Calls && r.from.as_str() == CALLER)
        );
        self.assert_blast(expected, true);
        for target in wrong {
            self.assert_blast(*target, false);
        }
        serde_json::to_value(calls).unwrap()
    }

    fn assert_parked(&self, expression: &str, raw_name: &str, wrong: &[Expected]) -> Vec<String> {
        assert!(
            self.calls().is_empty(),
            "no global-name guess is allowed after a refused chain"
        );
        let rows: Vec<_> = self
            .store()
            .unresolved_refs_for_name(raw_name)
            .unwrap()
            .into_iter()
            .filter(|r| r.kind == EdgeKind::Calls && r.from.as_str() == CALLER)
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "the actual writer preserves one parked caller site"
        );
        assert!(
            rows[0].hints.is_empty(),
            "SQLite's real seven-column parked shape"
        );
        self.assert_site(&rows[0].location, expression);
        for target in wrong {
            self.assert_blast(*target, false);
        }
        rows.into_iter()
            .map(|r| {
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
            .collect()
    }
}

#[test]
fn named_export_from_keeps_exact_cli_call_and_blast_semantics_711() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
        ),
        ("barrel.mjs", "export { f } from './impl.mjs';\n"),
        ("impl.mjs", "export function f(value) { return value; }\n"),
    ]);
    fixture.index();
    let expected = Expected {
        file: "impl.mjs",
        name: "f",
        id: "ts-javascript . . . impl/f().",
    };
    fixture.assert_bound("f(value)", "f", expected, &[]);
    fixture.index();
    fixture.assert_bound("f(value)", "f", expected, &[]);
    let caller_digest = fixture.store().file_digest("main.js").unwrap();
    let caller_refs = fixture.store().file_call_refs("main.js").unwrap();
    fixture.write(
        "impl.mjs",
        "export function f(value) { return value + 7; }\n",
    );
    fixture.index();
    let expected = Expected {
        file: "impl.mjs",
        name: "f",
        id: "ts-javascript . . . impl/f().",
    };
    fixture.assert_bound("f(value)", "f", expected, &[]);
    assert_eq!(
        fixture.store().file_digest("main.js").unwrap(),
        caller_digest
    );
    assert_eq!(
        fixture.store().file_call_refs("main.js").unwrap(),
        caller_refs
    );
    assert_eq!(
        fixture.store().file_content("impl.mjs").unwrap().as_deref(),
        Some("export function f(value) { return value + 7; }\n")
    );
    fixture.index();
    fixture.assert_bound("f(value)", "f", expected, &[]);
    fixture.run(&["index", ".", "--force"]);
    fixture.assert_bound("f(value)", "f", expected, &[]);
    let caller_digest = fixture.store().file_digest("main.js").unwrap();
    let caller_refs = fixture.store().file_call_refs("main.js").unwrap();
    fixture.write(
        "replacement.mjs",
        "export function f(value) { return value + 1; }\n",
    );
    fixture.write("barrel.mjs", "export { f } from './replacement.mjs';\n");
    fixture.index();
    let expected = Expected {
        file: "replacement.mjs",
        name: "f",
        id: "ts-javascript . . . replacement/f().",
    };
    fixture.assert_bound(
        "f(value)",
        "f",
        expected,
        &[Expected {
            file: "impl.mjs",
            name: "f",
            id: "ts-javascript . . . impl/f().",
        }],
    );
    assert_eq!(
        fixture.store().file_digest("main.js").unwrap(),
        caller_digest
    );
    assert_eq!(
        fixture.store().file_call_refs("main.js").unwrap(),
        caller_refs
    );
    assert_eq!(
        fixture
            .store()
            .file_content("replacement.mjs")
            .unwrap()
            .as_deref(),
        Some("export function f(value) { return value + 1; }\n")
    );
    assert_eq!(
        fixture
            .store()
            .file_content("barrel.mjs")
            .unwrap()
            .as_deref(),
        Some("export { f } from './replacement.mjs';\n")
    );
    fixture.index();
    fixture.assert_bound(
        "f(value)",
        "f",
        expected,
        &[Expected {
            file: "impl.mjs",
            name: "f",
            id: "ts-javascript . . . impl/f().",
        }],
    );
    fixture.run(&["index", ".", "--force"]);
    fixture.assert_bound(
        "f(value)",
        "f",
        expected,
        &[Expected {
            file: "impl.mjs",
            name: "f",
            id: "ts-javascript . . . impl/f().",
        }],
    );
}

#[test]
fn wildcard_export_keeps_exact_cli_call_and_blast_semantics_711() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
        ),
        ("barrel.mjs", "export * from './impl.mjs';\n"),
        ("impl.mjs", "export function f(value) { return value; }\n"),
    ]);
    fixture.index();
    let expected = Expected {
        file: "impl.mjs",
        name: "f",
        id: "ts-javascript . . . impl/f().",
    };
    fixture.assert_bound("f(value)", "f", expected, &[]);
    fixture.index();
    fixture.assert_bound("f(value)", "f", expected, &[]);
}

#[test]
fn renamed_export_stays_parked_as_a_disclosed_limit_711() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { g } from './barrel.mjs';\nexport function run(value) { const out = g(value); return out; }\n",
        ),
        ("barrel.mjs", "export { f as g } from './impl.mjs';\n"),
        ("impl.mjs", "export function f(value) { return value; }\n"),
        (
            "replacement.mjs",
            "export function h(value) { return value + 1; }\n",
        ),
    ]);
    fixture.index();
    let original = fixture.assert_parked(
        "g(value)",
        "g",
        &[
            Expected {
                file: "impl.mjs",
                name: "f",
                id: "ts-javascript . . . impl/f().",
            },
            Expected {
                file: "replacement.mjs",
                name: "h",
                id: "ts-javascript . . . replacement/h().",
            },
        ],
    );
    fixture.index();
    assert_eq!(
        fixture.assert_parked(
            "g(value)",
            "g",
            &[
                Expected {
                    file: "impl.mjs",
                    name: "f",
                    id: "ts-javascript . . . impl/f()."
                },
                Expected {
                    file: "replacement.mjs",
                    name: "h",
                    id: "ts-javascript . . . replacement/h()."
                }
            ]
        ),
        original
    );
    fixture.run(&["index", ".", "--force"]);
    assert_eq!(
        fixture.assert_parked(
            "g(value)",
            "g",
            &[
                Expected {
                    file: "impl.mjs",
                    name: "f",
                    id: "ts-javascript . . . impl/f()."
                },
                Expected {
                    file: "replacement.mjs",
                    name: "h",
                    id: "ts-javascript . . . replacement/h()."
                }
            ]
        ),
        original
    );
}

#[test]
fn renamed_chain_with_homonyms_stays_parked_without_guessing_711() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { g } from './barrel.mjs';\nexport function run(value) { const out = g(value); return out; }\n",
        ),
        ("barrel.mjs", "export { g } from './inner.mjs';\n"),
        ("inner.mjs", "export { f as g } from './deep/impl.mjs';\n"),
        (
            "deep/impl.mjs",
            "export function f(value) { return value; }\n",
        ),
        (
            "other.js",
            "export function g(value) { return value + 2; }\n",
        ),
        (
            "otherimpl.js",
            "export function f(value) { return value + 3; }\n",
        ),
    ]);
    fixture.index();
    // 0.39.1 parity, Known limit W5: the existing barrel falls back to name resolution.
    let expected = Expected {
        file: "other.js",
        name: "g",
        id: "ts-javascript . . . other/g().",
    };
    let wrong = &[
        Expected {
            file: "deep/impl.mjs",
            name: "f",
            id: "ts-javascript . . . deep/impl/f().",
        },
        Expected {
            file: "otherimpl.js",
            name: "f",
            id: "ts-javascript . . . otherimpl/f().",
        },
    ];
    let original = fixture.assert_released_bound("g(value)", "g", expected, wrong);
    fixture.index();
    assert_eq!(
        fixture.assert_released_bound("g(value)", "g", expected, wrong),
        original
    );
    fixture.run(&["index", ".", "--force"]);
    assert_eq!(
        fixture.assert_released_bound("g(value)", "g", expected, wrong),
        original
    );
}

#[test]
fn named_two_hop_chain_keeps_exact_target_despite_homonyms_711() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
        ),
        ("barrel.mjs", "export { f } from './inner.mjs';\n"),
        ("inner.mjs", "export { f } from './deep/impl.mjs';\n"),
        (
            "deep/impl.mjs",
            "export function f(value) { return value; }\n",
        ),
        (
            "other.js",
            "export function f(value) { return value + 2; }\n",
        ),
        (
            "otherimpl.js",
            "export function f(value) { return value + 3; }\n",
        ),
    ]);
    fixture.index();
    let expected = Expected {
        file: "deep/impl.mjs",
        name: "f",
        id: "ts-javascript . . . deep/impl/f().",
    };
    fixture.assert_bound(
        "f(value)",
        "f",
        expected,
        &[
            Expected {
                file: "other.js",
                name: "f",
                id: "ts-javascript . . . other/f().",
            },
            Expected {
                file: "otherimpl.js",
                name: "f",
                id: "ts-javascript . . . otherimpl/f().",
            },
        ],
    );
    fixture.index();
    fixture.assert_bound(
        "f(value)",
        "f",
        expected,
        &[
            Expected {
                file: "other.js",
                name: "f",
                id: "ts-javascript . . . other/f().",
            },
            Expected {
                file: "otherimpl.js",
                name: "f",
                id: "ts-javascript . . . otherimpl/f().",
            },
        ],
    );
}

#[test]
fn cyclic_barrels_keeps_exact_cli_call_and_blast_semantics_711() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
        ),
        ("barrel.mjs", "export * from './inner.mjs';\n"),
        ("inner.mjs", "export * from './barrel.mjs';\n"),
        ("other.js", "export function f(value) { return value; }\n"),
    ]);
    fixture.index();
    // 0.39.1 parity, Known limit W5: the existing barrel falls back to name resolution.
    let expected = Expected {
        file: "other.js",
        name: "f",
        id: "ts-javascript . . . other/f().",
    };
    let wrong = &[];
    let original = fixture.assert_released_bound("f(value)", "f", expected, wrong);
    fixture.index();
    assert_eq!(
        fixture.assert_released_bound("f(value)", "f", expected, wrong),
        original
    );
    fixture.run(&["index", ".", "--force"]);
    assert_eq!(
        fixture.assert_released_bound("f(value)", "f", expected, wrong),
        original
    );
}

#[test]
fn missing_export_keeps_exact_cli_call_and_blast_semantics_711() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
        ),
        ("barrel.mjs", "export { different } from './impl.mjs';\n"),
        (
            "impl.mjs",
            "export function f(value) { return value; }\nexport function different(value) { return value + 1; }\n",
        ),
    ]);
    fixture.index();
    // 0.39.1 parity, Known limit W5: the existing barrel falls back to name resolution.
    let expected = Expected {
        file: "impl.mjs",
        name: "f",
        id: "ts-javascript . . . impl/f().",
    };
    let wrong = &[];
    let original = fixture.assert_released_bound("f(value)", "f", expected, wrong);
    fixture.index();
    assert_eq!(
        fixture.assert_released_bound("f(value)", "f", expected, wrong),
        original
    );
    fixture.run(&["index", ".", "--force"]);
    assert_eq!(
        fixture.assert_released_bound("f(value)", "f", expected, wrong),
        original
    );
}

#[test]
fn ambiguous_wildcards_keeps_exact_cli_call_and_blast_semantics_711() {
    let fixture = Fixture::new(&[
        (
            "main.js",
            "import { f } from './barrel.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
        ),
        (
            "barrel.mjs",
            "export * from './left.mjs';\nexport * from './right.mjs';\n",
        ),
        ("left.mjs", "export function f(value) { return value; }\n"),
        (
            "right.mjs",
            "export function f(value) { return value + 1; }\n",
        ),
    ]);
    fixture.index();
    let original = fixture.assert_parked(
        "f(value)",
        "f",
        &[
            Expected {
                file: "left.mjs",
                name: "f",
                id: "ts-javascript . . . left/f().",
            },
            Expected {
                file: "right.mjs",
                name: "f",
                id: "ts-javascript . . . right/f().",
            },
        ],
    );
    fixture.index();
    assert_eq!(
        fixture.assert_parked(
            "f(value)",
            "f",
            &[
                Expected {
                    file: "left.mjs",
                    name: "f",
                    id: "ts-javascript . . . left/f()."
                },
                Expected {
                    file: "right.mjs",
                    name: "f",
                    id: "ts-javascript . . . right/f()."
                }
            ]
        ),
        original
    );
    fixture.run(&["index", ".", "--force"]);
    assert_eq!(
        fixture.assert_parked(
            "f(value)",
            "f",
            &[
                Expected {
                    file: "left.mjs",
                    name: "f",
                    id: "ts-javascript . . . left/f()."
                },
                Expected {
                    file: "right.mjs",
                    name: "f",
                    id: "ts-javascript . . . right/f()."
                }
            ]
        ),
        original
    );
}

/// #720: the actual indexer's id for the one `kind` definition `name` in `file`.
fn defined(fixture: &Fixture, file: &str, name: &str, kind: NodeKind) -> &'static str {
    let found: Vec<_> = fixture
        .store()
        .all_nodes()
        .unwrap()
        .into_iter()
        .filter(|n| n.kind == kind && n.location.file == file && n.name == name)
        .collect();
    assert_eq!(found.len(), 1, "one actual {kind:?} {file}::{name}");
    Box::leak(found[0].symbol.as_str().to_string().into_boxed_str())
}

/// #720: the actual CLI's blast-radius for `id` never reports `main.run`. Unlike `assert_blast`,
/// this also takes a class method.
fn assert_not_a_dependent(fixture: &Fixture, id: &str) {
    let output = fixture.run(&["blast-radius", "--id", id, "--depth", "4", "--json"]);
    let blast: Value =
        serde_json::from_slice(&output.stdout).expect("actual CLI blast-radius JSON");
    assert_eq!(blast["target"], id);
    assert!(
        blast["dependents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != CALLER),
        "the bridge's own `f` must not report main.run as its dependent: {blast}"
    );
}

/// #720: the stored File node of `file` records an unreadable route.
fn assert_incomplete(fixture: &Fixture, file: &str) {
    let node = fixture
        .store()
        .all_nodes()
        .unwrap()
        .into_iter()
        .find(|n| n.kind == NodeKind::File && n.location.file == file)
        .unwrap();
    assert_eq!(
        node.metadata.get("js_reexports_incomplete"),
        Some(&serde_json::Value::Bool(true)),
        "{file} must be incomplete for this row"
    );
}

/// #720: `main.js` calls `f` imported from `bridge`, which re-exports `f` from `impl` and also
/// defines a same-named `local_kind` (a function or a class method) of its own. The local must
/// exist, never takes the edge, and its blast radius never reports `main.run`. With `routed` the
/// call binds the implementation exactly; without it the call stays parked.
fn assert_reexport_beats_local(
    files: &[(&'static str, &'static str)],
    bridge: &'static str,
    local_kind: NodeKind,
    impl_file: &'static str,
    routed: bool,
) {
    let fixture = Fixture::new(files);
    for _ in 0..2 {
        // Twice: a second index after a successful one keeps the same edge (standing row d).
        fixture.index();
        let local = defined(&fixture, bridge, "f", local_kind.clone());
        let calls = fixture.calls();
        assert!(
            calls.iter().all(|edge| edge.target.as_str() != local),
            "a local of the re-exporting module took the call: {calls:?}"
        );
        assert_not_a_dependent(&fixture, local);
        let implementation = Expected {
            file: impl_file,
            name: "f",
            id: defined(&fixture, impl_file, "f", NodeKind::Function),
        };
        if routed {
            fixture.assert_bound("f(value)", "f", implementation, &[]);
        } else {
            fixture.assert_parked("f(value)", "f", &[implementation]);
        }
    }
}

const MAIN_VIA_BARREL: &str = "import { f } from './barrel/bridge.mjs';\nexport function run(value) { const out = f(value); return out; }\n";
const MAIN_VIA_LIB: &str = "import { f } from './lib/bridge.mjs';\nexport function run(value) { const out = f(value); return out; }\n";
const IMPL_F: &str = "export function f(value) { return 'implementation'; }\n";

#[test]
fn a_named_reexport_wins_over_the_modules_unexported_local_720() {
    // The issue's three files: the barrel in a subdirectory, the implementation beside main.
    assert_reexport_beats_local(
        &[
            ("main.js", MAIN_VIA_BARREL),
            (
                "barrel/bridge.mjs",
                "function f(value) { return 'unexported local'; }\nexport { f } from '../impl.mjs';\n",
            ),
            ("impl.mjs", IMPL_F),
        ],
        "barrel/bridge.mjs",
        NodeKind::Function,
        "impl.mjs",
        true,
    );
}

#[test]
fn a_named_reexport_wins_over_a_class_method_of_the_same_name_720() {
    assert_reexport_beats_local(
        &[
            ("main.js", MAIN_VIA_BARREL),
            (
                "barrel/bridge.mjs",
                "class Box { f(value) { return 'method'; } }\nexport { f } from '../impl.mjs';\n",
            ),
            ("impl.mjs", IMPL_F),
        ],
        "barrel/bridge.mjs",
        NodeKind::Method,
        "impl.mjs",
        true,
    );
}

#[test]
fn a_named_reexport_wins_over_the_local_with_the_barrel_beside_the_implementation_720() {
    // The usual layout: the barrel sits next to the implementation, the consumer elsewhere.
    assert_reexport_beats_local(
        &[
            ("main.js", MAIN_VIA_LIB),
            (
                "lib/bridge.mjs",
                "function f(value) { return 'unexported local'; }\nexport { f } from './impl.mjs';\n",
            ),
            ("lib/impl.mjs", IMPL_F),
        ],
        "lib/bridge.mjs",
        NodeKind::Function,
        "lib/impl.mjs",
        true,
    );
}

#[test]
fn a_wildcard_reexport_wins_over_a_class_method_of_the_same_name_720() {
    assert_reexport_beats_local(
        &[
            ("main.js", MAIN_VIA_LIB),
            (
                "lib/bridge.mjs",
                "class Box { f(value) { return 'method'; } }\nexport * from './impl.mjs';\n",
            ),
            ("lib/impl.mjs", IMPL_F),
        ],
        "lib/bridge.mjs",
        NodeKind::Method,
        "lib/impl.mjs",
        true,
    );
}

const BRIDGE_UNEXPORTED_WILDCARD: &str =
    "function f(value) { return 'unexported local'; }\nexport * from './impl.mjs';\n";

#[test]
fn a_wildcard_reexport_with_an_unexported_local_never_binds_the_local_720() {
    // `export *` provides `f`; the local `f` is not exported, so it is not the module's `f`.
    assert_reexport_beats_local(
        &[
            ("main.js", MAIN_VIA_LIB),
            ("lib/bridge.mjs", BRIDGE_UNEXPORTED_WILDCARD),
            ("lib/impl.mjs", IMPL_F),
        ],
        "lib/bridge.mjs",
        NodeKind::Function,
        "lib/impl.mjs",
        true,
    );
}

#[test]
fn a_wildcard_reexport_wins_over_an_unexported_local_beside_the_consumer_720() {
    // Without the recorded local export names, the name tiers would pick the bridge's `f`
    // because it sits beside main.js.
    assert_reexport_beats_local(
        &[
            (
                "main.js",
                "import { f } from './bridge.mjs';\nexport function run(value) { const out = f(value); return out; }\n",
            ),
            (
                "bridge.mjs",
                "function f(value) { return 'unexported local'; }\nexport * from './lib/impl.mjs';\n",
            ),
            ("lib/impl.mjs", IMPL_F),
        ],
        "bridge.mjs",
        NodeKind::Function,
        "lib/impl.mjs",
        true,
    );
}

#[test]
fn an_unreadable_named_route_never_binds_the_unexported_local_720() {
    // The escaped module spelling hides the route, so nothing binds exactly; the local is not
    // exported, so it is not a stand-in either, and the name tiers see two `f`s and park.
    assert_reexport_beats_local(
        &[
            ("main.js", MAIN_VIA_LIB),
            (
                "lib/bridge.mjs",
                r#"function f(value) { return 'unexported local'; }
export { f } from './\u0069mpl.mjs';
"#,
            ),
            ("lib/impl.mjs", IMPL_F),
        ],
        "lib/bridge.mjs",
        NodeKind::Function,
        "lib/impl.mjs",
        false,
    );
}

#[test]
fn an_exported_local_shadows_a_wildcard_that_also_provides_the_name_720() {
    // ESM: a module's own export of `f` shadows `export *`'s `f`.
    let fixture = Fixture::new(&[
        ("main.js", MAIN_VIA_LIB),
        (
            "lib/bridge.mjs",
            "export function f(value) { return 'exported local'; }\nexport * from './impl.mjs';\n",
        ),
        ("lib/impl.mjs", IMPL_F),
    ]);
    for _ in 0..2 {
        fixture.index();
        let local = Expected {
            file: "lib/bridge.mjs",
            name: "f",
            id: defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Function),
        };
        let implementation = Expected {
            file: "lib/impl.mjs",
            name: "f",
            id: defined(&fixture, "lib/impl.mjs", "f", NodeKind::Function),
        };
        fixture.assert_bound("f(value)", "f", local, &[implementation]);
    }
}

#[test]
fn exporting_or_unexporting_the_bridge_local_moves_the_edge_on_the_next_index_720() {
    // Reader row: barrel invalidation refreshes the importer when only the bridge's local
    // export names change.
    let fixture = Fixture::new(&[
        ("main.js", MAIN_VIA_LIB),
        ("lib/bridge.mjs", BRIDGE_UNEXPORTED_WILDCARD),
        ("lib/impl.mjs", IMPL_F),
    ]);
    fixture.index();
    let implementation = Expected {
        file: "lib/impl.mjs",
        name: "f",
        id: defined(&fixture, "lib/impl.mjs", "f", NodeKind::Function),
    };
    fixture.assert_bound("f(value)", "f", implementation, &[]);
    fixture.write(
        "lib/bridge.mjs",
        &format!("export {BRIDGE_UNEXPORTED_WILDCARD}"),
    );
    fixture.index();
    let local = Expected {
        file: "lib/bridge.mjs",
        name: "f",
        id: defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Function),
    };
    fixture.assert_bound("f(value)", "f", local, &[implementation]);
    fixture.write("lib/bridge.mjs", BRIDGE_UNEXPORTED_WILDCARD);
    fixture.index();
    let local = defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Function);
    fixture.assert_bound("f(value)", "f", implementation, &[]);
    assert_not_a_dependent(&fixture, local);
}

#[test]
fn a_renamed_local_export_shadows_a_wildcard_without_an_exact_guess_720() {
    // `export { actual as f }` is the module's `f` and shadows `export *`'s `f`. Exact traversal
    // does not model renamed locals, so neither the wildcard's `f` nor the private `f` binds.
    assert_reexport_beats_local(
        &[
            ("main.js", MAIN_VIA_LIB),
            (
                "lib/bridge.mjs",
                "function f(value) { return 'unexported local'; }\nfunction actual(value) { return 'renamed local'; }\nexport { actual as f };\nexport * from './impl.mjs';\n",
            ),
            ("lib/impl.mjs", IMPL_F),
        ],
        "lib/bridge.mjs",
        NodeKind::Function,
        "lib/impl.mjs",
        false,
    );
}

#[test]
fn an_imported_binding_exported_again_shadows_a_wildcard_without_an_exact_guess_720() {
    // `import { f }` then `export { f }` makes the module's `f` the imported one, which shadows
    // `export *`'s `f`. Exact traversal does not follow it, so neither the wildcard's `f` nor a
    // same-named class member of the bridge may bind.
    let fixture = Fixture::new(&[
        ("main.js", MAIN_VIA_LIB),
        (
            "lib/bridge.mjs",
            "import { f } from './real.mjs';\nexport { f };\nexport * from './impl.mjs';\nclass Box { f = (value) => value; g(value) { return value; } }\n",
        ),
        (
            "lib/real.mjs",
            "export function f(value) { return 'real'; }\n",
        ),
        ("lib/impl.mjs", IMPL_F),
    ]);
    for _ in 0..2 {
        fixture.index();
        let implementation = Expected {
            file: "lib/impl.mjs",
            name: "f",
            id: defined(&fixture, "lib/impl.mjs", "f", NodeKind::Function),
        };
        let real = Expected {
            file: "lib/real.mjs",
            name: "f",
            id: defined(&fixture, "lib/real.mjs", "f", NodeKind::Function),
        };
        fixture.assert_parked("f(value)", "f", &[implementation, real]);
    }
}

#[test]
fn without_a_record_an_unreadable_route_never_binds_a_class_method_720() {
    // The destructuring export leaves `js_local_exports` absent, so this bridge takes the
    // fallback path; its class method still never takes the call.
    let fixture = Fixture::new(&[
        ("main.js", MAIN_VIA_LIB),
        (
            "lib/bridge.mjs",
            r#"class Box { f(value) { return 'method'; } }
export const { g } = { g: 1 };
export * from './\u0069mpl.mjs';
"#,
        ),
        ("lib/impl.mjs", IMPL_F),
    ]);
    for _ in 0..2 {
        fixture.index();
        assert_incomplete(&fixture, "lib/bridge.mjs");
        let bridge = fixture
            .store()
            .all_nodes()
            .unwrap()
            .into_iter()
            .find(|n| n.kind == NodeKind::File && n.location.file == "lib/bridge.mjs")
            .unwrap();
        assert!(!bridge.metadata.contains_key("js_local_exports"));
        let method = defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Method);
        let calls = fixture.calls();
        assert!(
            calls.iter().all(|edge| edge.target.as_str() != method),
            "a class method of the re-exporting module took the call: {calls:?}"
        );
        assert_not_a_dependent(&fixture, method);
    }
}

#[test]
fn a_store_without_local_export_names_keeps_the_fallback_720() {
    // Standing row (c): a bridge File node written before `js_local_exports` existed. The
    // current writer's node, minus that key, is exactly what the #715 writer stored.
    let fixture = Fixture::new(&[
        ("main.js", MAIN_VIA_LIB),
        ("lib/bridge.mjs", BRIDGE_UNEXPORTED_WILDCARD),
        ("lib/impl.mjs", IMPL_F),
    ]);
    fixture.index();
    let mut bridge = fixture
        .store()
        .all_nodes()
        .unwrap()
        .into_iter()
        .find(|n| n.kind == NodeKind::File && n.location.file == "lib/bridge.mjs")
        .unwrap();
    assert_eq!(
        bridge.metadata.remove("js_local_exports"),
        Some(serde_json::json!([]))
    );
    SqliteStore::open(&fixture.db)
        .unwrap()
        .upsert_nodes(&[bridge])
        .unwrap();
    // Re-resolve main.js against the stored bridge without re-extracting the bridge.
    fixture.write("main.js", &format!("{MAIN_VIA_LIB}// edited\n"));
    fixture.index();
    let stored = fixture
        .store()
        .all_nodes()
        .unwrap()
        .into_iter()
        .find(|n| n.kind == NodeKind::File && n.location.file == "lib/bridge.mjs")
        .unwrap();
    assert!(!stored.metadata.contains_key("js_local_exports"));
    let local = defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Function);
    assert!(
        fixture
            .calls()
            .iter()
            .all(|edge| edge.target.as_str() != local)
    );
    let implementation = Expected {
        file: "lib/impl.mjs",
        name: "f",
        id: defined(&fixture, "lib/impl.mjs", "f", NodeKind::Function),
    };
    fixture.assert_parked("f(value)", "f", &[implementation]);
}

#[test]
fn an_unreadable_route_does_not_let_a_class_method_join_the_exported_local_720() {
    // The escaped module spelling marks the bridge incomplete, so its readable local export still
    // binds (#715). The same-named class method is not a module binding and must not join it.
    let fixture = Fixture::new(&[
        ("main.js", MAIN_VIA_LIB),
        (
            "lib/bridge.mjs",
            r#"class Box { f(value) { return 'method'; } }
export function f(value) { return 'exported local'; }
export * from './\u0069mpl.mjs';
"#,
        ),
        ("lib/impl.mjs", "export function g() {}\n"),
    ]);
    for _ in 0..2 {
        fixture.index();
        let method = defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Method);
        let local = Expected {
            file: "lib/bridge.mjs",
            name: "f",
            id: defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Function),
        };
        fixture.assert_bound("f(value)", "f", local, &[]);
        assert_not_a_dependent(&fixture, method);
        assert_incomplete(&fixture, "lib/bridge.mjs");
    }
}

#[test]
fn an_unreadable_route_never_binds_a_class_method_of_the_same_name_720() {
    // The escaped module spelling marks the bridge incomplete with no readable route. Its class
    // method is not a module binding, so it never takes the call, whatever the name tiers do.
    let fixture = Fixture::new(&[
        ("main.js", MAIN_VIA_LIB),
        (
            "lib/bridge.mjs",
            r#"class Box { f(value) { return 'method'; } }
export * from './\u0069mpl.mjs';
"#,
        ),
        ("lib/impl.mjs", IMPL_F),
    ]);
    for _ in 0..2 {
        fixture.index();
        let method = defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Method);
        let calls = fixture.calls();
        assert!(
            calls.iter().all(|edge| edge.target.as_str() != method),
            "a class method of the re-exporting module took the call: {calls:?}"
        );
        assert_not_a_dependent(&fixture, method);
        assert_incomplete(&fixture, "lib/bridge.mjs");
    }
}

#[test]
fn an_exported_local_beside_a_wildcard_without_the_name_still_binds_720() {
    // The wildcard yields no `f`, so the bridge's own `f` is the only binding there is.
    let fixture = Fixture::new(&[
        ("main.js", MAIN_VIA_LIB),
        (
            "lib/bridge.mjs",
            "export function f(value) { return 'exported local'; }\nexport * from './other.mjs';\n",
        ),
        ("lib/other.mjs", "export function g() {}\n"),
    ]);
    for _ in 0..2 {
        fixture.index();
        let local = Expected {
            file: "lib/bridge.mjs",
            name: "f",
            id: defined(&fixture, "lib/bridge.mjs", "f", NodeKind::Function),
        };
        fixture.assert_bound("f(value)", "f", local, &[]);
    }
}

/// #720 R-B: `main.js` default-imports `f` from `bridge.mjs`, whose default export is its own
/// `f`, while `export * from './impl.mjs'` also provides a named `f`. The default export is the
/// module's own binding, so the call binds the bridge's `f` exactly, never the wildcard's.
fn assert_default_export_binds_the_bridge(bridge: &'static str, kind: NodeKind, call: &str) {
    let main =
        format!("import f from './bridge.mjs';\nexport function run() {{ return {call}; }}\n");
    let fixture = Fixture::new(&[
        ("main.js", main.as_str()),
        ("bridge.mjs", bridge),
        ("impl.mjs", "export function f() {}\n"),
    ]);
    for _ in 0..2 {
        // Twice: a second index after a successful one keeps the same edge (standing row d).
        fixture.index();
        let local = defined(&fixture, "bridge.mjs", "f", kind.clone());
        let implementation = defined(&fixture, "impl.mjs", "f", NodeKind::Function);
        let calls = fixture.calls();
        assert_eq!(calls.len(), 1, "one exact Calls edge: {calls:?}");
        let edge = &calls[0];
        assert_eq!(edge.target.as_str(), local, "{calls:?}");
        fixture.assert_site(edge.location.as_ref().unwrap(), call);
        assert_eq!(edge.provenance, Provenance::ImportMap);
        assert_eq!(edge.resolved_by, "import-map-resolver");
        assert_not_a_dependent(&fixture, implementation);
    }
}

#[test]
fn a_default_export_function_beside_a_wildcard_binds_the_default_import_720() {
    // The R-B repro, byte for byte in bridge.mjs and impl.mjs (main is main.js for the helpers).
    assert_default_export_binds_the_bridge(
        "export default function f(){}; export * from './impl.mjs';\n",
        NodeKind::Function,
        "f()",
    );
}

#[test]
fn a_default_export_class_beside_a_wildcard_binds_the_default_import_720() {
    assert_default_export_binds_the_bridge(
        "export default class f {}\nexport * from './impl.mjs';\n",
        NodeKind::Class,
        "new f()",
    );
}

#[test]
fn a_local_exported_as_default_beside_a_wildcard_binds_the_default_import_720() {
    assert_default_export_binds_the_bridge(
        "function f() {}\nexport { f as default };\nexport * from './impl.mjs';\n",
        NodeKind::Function,
        "f()",
    );
}

#[test]
fn a_default_exported_identifier_beside_a_wildcard_binds_the_default_import_720() {
    assert_default_export_binds_the_bridge(
        "function f() {}\nexport default f;\nexport * from './impl.mjs';\n",
        NodeKind::Function,
        "f()",
    );
}

#[test]
fn a_default_export_function_beside_a_named_route_binds_the_default_import_720() {
    // Not a duplicate export: the default is the bridge's own `f`, the named `f` is impl's. A
    // default import names the bridge's `f`.
    assert_default_export_binds_the_bridge(
        "export default function f() { return 2; }\nexport { f } from './impl.mjs';\n",
        NodeKind::Function,
        "f()",
    );
}

#[test]
fn a_parenthesized_default_export_beside_a_wildcard_keeps_the_local_binding_720() {
    // R-B round 2's repro: `(f)` is not a plain identifier, so the record cannot name the
    // default's local. The bridge's `f` stays bound, as on main.
    assert_default_export_binds_the_bridge(
        "function f(){}\nexport default (f);\nexport * from './impl.mjs';\n",
        NodeKind::Function,
        "f()",
    );
}

#[test]
fn a_sequence_default_export_beside_a_wildcard_keeps_the_local_binding_720() {
    assert_default_export_binds_the_bridge(
        "function f(){}\nexport default (0, f);\nexport * from './impl.mjs';\n",
        NodeKind::Function,
        "f()",
    );
}
