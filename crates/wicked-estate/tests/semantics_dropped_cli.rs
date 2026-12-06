// SPDX-License-Identifier: MIT
//! #438/#705: real CLI writes create the graph and semantics; reindex preserves
//! surviving fields and reports complete recovery text for genuinely lost symbols.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use wicked_estate_core::{GraphRead, NodeSemantics, SymbolId};
use wicked_estate_store::{GraphStoreMutExt, SqliteStore};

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
            "claude",
            "codex",
            "wicked",
        ] {
            fs::create_dir_all(home.join(name)).unwrap();
        }
        for (name, text) in files {
            fs::write(input.join(name), text).unwrap();
        }
        let db = scratch.path().join("graph.db");
        Self {
            scratch,
            input,
            home,
            db,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wicked-estate"));
        command.env_clear();
        // Same isolation as brl_routing_cli: retain OS loader settings, but no
        // credentials, store/runtime/plugin overrides or telemetry destinations.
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
            .env("CLAUDE_CONFIG_DIR", self.home.join("claude"))
            .env("CODEX_HOME", self.home.join("codex"))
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

    fn index(&self, force: bool) -> String {
        let args: &[&str] = if force {
            &["index", ".", "--force"]
        } else {
            &["index", "."]
        };
        String::from_utf8(self.run(args).stderr).unwrap()
    }

    fn symbol_of(&self, name: &str) -> String {
        let output = self.run(&["resolve", name, "--json"]);
        let value: Value = serde_json::from_slice(&output.stdout).expect("resolve JSON");
        let rows = value.as_array().expect("resolve array");
        assert_eq!(
            rows.len(),
            1,
            "one unambiguous fixture symbol named {name}: {value}"
        );
        rows[0]
            .get("symbol_id")
            .or_else(|| rows[0].get("symbol"))
            .and_then(Value::as_str)
            .expect("symbol id")
            .to_string()
    }

    fn store(&self) -> SqliteStore {
        SqliteStore::open_readonly(self.db.to_str().unwrap()).expect("reopen CLI-created store")
    }

    fn annotate(
        &self,
        symbol: &str,
        requirement: Option<&str>,
        description: Option<&str>,
        actor: Option<&str>,
    ) -> NodeSemantics {
        let mut args = vec!["semantics", symbol];
        if let Some(value) = requirement {
            args.extend(["--requirement", value]);
        }
        if let Some(value) = description {
            args.extend(["--description", value]);
        }
        if let Some(value) = actor {
            args.extend(["--validated", "true", "--validated-by", value]);
        }
        self.run(&args);
        let stored = self
            .store()
            .node_semantics(&SymbolId::from(symbol))
            .unwrap()
            .expect("CLI wrote semantic fields");
        assert_eq!(stored.requirement.as_deref(), requirement);
        assert_eq!(stored.description.as_deref(), description);
        assert_eq!(stored.requirement_validated, actor.is_some());
        assert_eq!(stored.requirement_validated_by.as_deref(), actor);
        assert_eq!(stored.requirement_validated_at.is_some(), actor.is_some());
        stored
    }

    fn assert_kept_and_removed(&self, keep: &str, before: &NodeSemantics, removed: &[&str]) {
        let output = self.run(&["nodes", "--json"]);
        let value: Value = serde_json::from_slice(&output.stdout).expect("nodes JSON");
        let nodes = value.as_array().expect("nodes array");
        assert_eq!(nodes.iter().filter(|n| n["symbol_id"] == keep).count(), 1);
        for id in removed {
            assert!(
                !nodes.iter().any(|n| n["symbol_id"] == *id),
                "removed node resurrected: {id}"
            );
        }
        let store = self.store();
        assert_eq!(
            store
                .node_semantics(&SymbolId::from(keep))
                .unwrap()
                .as_ref(),
            Some(before),
            "all five kept fields, including validator and original time, must survive"
        );
        for id in removed {
            let id = SymbolId::from(*id);
            assert!(store.get_node(&id).unwrap().is_none());
            assert!(store.node_semantics(&id).unwrap().is_none());
        }
        assert!(
            store
                .meta_get_key("index.pending_semantics")
                .is_none_or(|value| value.is_empty()),
            "completed index must retire its pending recovery snapshot"
        );
    }

    fn assert_no_repeat(&self) {
        let diagnostics = self.index(false);
        assert!(!diagnostics.contains("SEMANTICS-DROPPED:"), "{diagnostics}");
        assert!(
            !diagnostics
                .lines()
                .any(|line| line.starts_with("  symbol:")),
            "{diagnostics}"
        );
    }
}

/// Expectations for field values are independently spelled escaped text, never
/// produced by the production formatter. Simple fixture IDs need only quotation.
type RecoveryRecord<'a> = (&'a str, &'a str, &'a str);

fn assert_recovery(diagnostics: &str, expected_files: &[(&str, &[RecoveryRecord<'_>])]) {
    let lines: Vec<_> = diagnostics.lines().collect();
    let counts: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("SEMANTICS-DROPPED:"))
        .collect();
    assert_eq!(
        counts.len(),
        expected_files.len(),
        "one unchanged count line per dropped file: {diagnostics}"
    );
    let details = lines
        .iter()
        .filter(|line| {
            line.starts_with("  symbol:")
                || line.starts_with("  requirement:")
                || line.starts_with("  description:")
        })
        .count();
    assert_eq!(
        details,
        expected_files
            .iter()
            .map(|(_, records)| records.len() * 3)
            .sum::<usize>(),
        "count-only output is insufficient; recover every id and both fields: {diagnostics}"
    );
    for &(file, records) in expected_files {
        let count_line = format!("SEMANTICS-DROPPED: {} symbol(s) in {file}", records.len());
        let count_positions: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| **line == count_line)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            count_positions.len(),
            1,
            "exactly one committed count for {file}: {diagnostics}"
        );
        let mut ordered = records.to_vec();
        ordered.sort_unstable_by_key(|record| record.0);
        for (rank, (symbol, requirement_line, description_line)) in ordered.iter().enumerate() {
            assert!(
                !symbol
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '"' | '\\')),
                "fixture IDs deliberately need no escape transformation"
            );
            let symbol_line = format!("  symbol: \"{symbol}\"");
            assert_eq!(
                lines.iter().filter(|line| **line == symbol_line).count(),
                1,
                "exactly one record for {symbol}: {diagnostics}"
            );
            let index = count_positions[0] + 1 + rank * 3;
            assert_eq!(
                lines.get(index).copied(),
                Some(symbol_line.as_str()),
                "records must be contiguous directly under {file}'s count, sorted by symbol id: {diagnostics}"
            );
            assert_eq!(lines.get(index + 1), Some(requirement_line), "{symbol}");
            assert_eq!(lines.get(index + 2), Some(description_line), "{symbol}");
        }
    }
}

#[test]
fn reindex_reports_dropped_symbols_and_keeps_the_rest() {
    let fixture = Fixture::new(&[("a.rs", "pub fn keep() {}\npub fn gone() {}\n")]);
    fixture.index(false);
    let keep = fixture.symbol_of("keep");
    let gone = fixture.symbol_of("gone");
    let before = fixture.annotate(
        &keep,
        Some("REQ-KEEP"),
        Some("Kept Rust control"),
        Some("alice"),
    );
    let requirement = "REQ-LOAN-1\n条件\t\"quoted\"";
    let description = format!(
        "Loan approval — café\nsecond line\tC:\\rules \"quoted\" {}END-705",
        "detail ".repeat(48)
    );
    fixture.annotate(&gone, Some(requirement), Some(&description), None);

    fs::write(fixture.input.join("a.rs"), "pub fn keep() {}\n").unwrap();
    let diagnostics = fixture.index(true);
    // Establish durable deletion, kept-field preservation and cleanup BEFORE the
    // expected RED assertion about missing recovery detail on the old engine.
    fixture.assert_kept_and_removed(&keep, &before, &[&gone]);
    fixture.assert_no_repeat();
    let expected_description = format!(
        "  description: \"Loan approval — café\\nsecond line\\tC:\\\\rules \\\"quoted\\\" {}END-705\"",
        "detail ".repeat(48)
    );
    assert_recovery(
        &diagnostics,
        &[(
            "a.rs",
            &[(
                &gone,
                "  requirement: \"REQ-LOAN-1\\n条件\\t\\\"quoted\\\"\"",
                &expected_description,
            )],
        )],
    );
}

/// The existing deletion-only regression stays distinct: a.rs remains byte-for-
/// byte unchanged while annotated b.rs and c.rs both disappear.
#[test]
fn deleting_an_annotated_file_reports_dropped_symbols() {
    let fixture = Fixture::new(&[
        ("a.rs", "pub fn keep() {}\n"),
        ("b.rs", "pub fn doomed() {}\n"),
        ("c.rs", "pub fn also_doomed() {}\n"),
    ]);
    let unchanged_source = fs::read(fixture.input.join("a.rs")).unwrap();
    fixture.index(false);
    let keep = fixture.symbol_of("keep");
    let doomed = fixture.symbol_of("doomed");
    let also_doomed = fixture.symbol_of("also_doomed");
    let before = fixture.annotate(
        &keep,
        Some("REQ-KEPT-FILE"),
        Some("Unchanged file control"),
        Some("alice"),
    );
    fixture.annotate(
        &doomed,
        Some("REQ-FILE"),
        Some("Deleted file description"),
        None,
    );
    fixture.annotate(
        &also_doomed,
        Some("REQ-SECOND-FILE"),
        Some("Other deleted file description"),
        None,
    );

    fs::remove_file(fixture.input.join("b.rs")).unwrap();
    fs::remove_file(fixture.input.join("c.rs")).unwrap();
    let diagnostics = fixture.index(false);
    assert_eq!(
        fs::read(fixture.input.join("a.rs")).unwrap(),
        unchanged_source
    );
    fixture.assert_kept_and_removed(&keep, &before, &[&doomed, &also_doomed]);
    fixture.assert_no_repeat();
    assert_recovery(
        &diagnostics,
        &[
            (
                "b.rs",
                &[(
                    &doomed,
                    "  requirement: \"REQ-FILE\"",
                    "  description: \"Deleted file description\"",
                )],
            ),
            (
                "c.rs",
                &[(
                    &also_doomed,
                    "  requirement: \"REQ-SECOND-FILE\"",
                    "  description: \"Other deleted file description\"",
                )],
            ),
        ],
    );
}

#[test]
fn typescript_drops_recover_optional_fields_and_exclude_unannotated_symbols() {
    let fixture = Fixture::new(&[(
        "b.ts",
        "export function keep() {}\nexport function requirementOnly() {}\nexport function descriptionOnly() {}\nexport function unannotated() {}\n",
    )]);
    fixture.index(false);
    let keep = fixture.symbol_of("keep");
    let requirement_only = fixture.symbol_of("requirementOnly");
    let description_only = fixture.symbol_of("descriptionOnly");
    let unannotated = fixture.symbol_of("unannotated");
    let before = fixture.annotate(
        &keep,
        Some("REQ-TS-KEEP"),
        Some("Kept TypeScript control"),
        Some("alice"),
    );
    fixture.annotate(&requirement_only, Some("REQ-TS-ONLY"), None, None);
    fixture.annotate(
        &description_only,
        None,
        Some("説明 only\nsecond line\t\"quoted\""),
        None,
    );
    assert!(
        fixture
            .store()
            .node_semantics(&SymbolId::from(unannotated.as_str()))
            .unwrap()
            .is_none()
    );

    fs::write(fixture.input.join("b.ts"), "export function keep() {}\n").unwrap();
    let diagnostics = fixture.index(false);
    fixture.assert_kept_and_removed(
        &keep,
        &before,
        &[&requirement_only, &description_only, &unannotated],
    );
    fixture.assert_no_repeat();
    assert_recovery(
        &diagnostics,
        &[(
            "b.ts",
            &[
                (
                    &requirement_only,
                    "  requirement: \"REQ-TS-ONLY\"",
                    "  description: (none)",
                ),
                (
                    &description_only,
                    "  requirement: (none)",
                    "  description: \"説明 only\\nsecond line\\t\\\"quoted\\\"\"",
                ),
            ],
        )],
    );
}
