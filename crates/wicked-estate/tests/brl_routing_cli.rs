//! estate#702: exercise `.brl` routing through the actual index/query CLI, not a
//! direct extractor call. Every graph is built from source in an isolated directory.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use wicked_estate_core::{Edge, EdgeKind, GraphRead, Node, NodeKind, Provenance, Symbol, SymbolId};
use wicked_estate_store::SqliteStore;

// Verbatim wicked-estate-extract/tests/fixtures/ibm_odm/loan_approval.brl at
// a7dbd7432a37a5fb107ed6a99f8522b9c05f7d01; SHA256:
// b621d18345ca4928beefc24d045a8bf213ea148d4160c3d7ad71e69546bd3f67.
// Inline so this integration test does not require a sibling crate's fixtures
// when wicked-estate is packaged.
const BAL: &str = r#"rule "PrimeBorrowerApproval"
  conditions
    the applicant's credit score is not less than 720 ;
    the applicant's debt to income ratio is less than 0.36 ;
  actions
    set the loan decision to "approved" ;
    set the interest rate to 4.5 ;

rule "SubprimeBorrowerReview"
  conditions
    the applicant's credit score is less than 720 ;
    the applicant's credit score is not less than 600 ;
  actions
    set the loan decision to "manual review" ;
    set the interest rate to 8.0 ;

rule "RejectLowCreditScore"
  conditions
    the applicant's credit score is less than 600 ;
  actions
    set the loan decision to "rejected" ;
"#;

const BAL_NAMES: &[&str] = &[
    "PrimeBorrowerApproval",
    "RejectLowCreditScore",
    "SubprimeBorrowerReview",
];

// Existing documented-SRL examples from wicked-estate-extract/src/blaze_brl.rs:
// SAMPLE and quoted_rule_names_and_no_ruleset_fall_back_to_stem. Synthetic public
// syntax examples, not a proprietary Blaze corpus.
const BLAZE: &str = r#"ruleset AccountRules {

  rule HighBalance {
    if customer.balance > 10000 then
      set customer.tier to "gold" ;
  }

  rule Overdrawn {
    whenever customer.balance < 0 then
      assign customer.status = "overdrawn" ;
  }
}
"#;

const QUOTED_BLAZE: &str = r#"rule "Risk Check" {
  if applicant.score < 500 then create flag ;
}
"#;

// Synthetic adversarial text: BAL-looking structure is not live inside either
// wrapper. The combined case below also checks the extractor after routing.
const COMMENT_DECOY: &str = r#"/*
rule "CommentGhost"
  conditions
    the score is less than 1 ;
  actions
    set the decision to "ghost" ;
*/
// don't match rule LineCommentGhost { if x then y }
"#;

const STRING_DECOY: &str = r#"message = '
rule "StringGhost"
  conditions
    the score is less than 1 ;
  actions
    set the decision to "ghost" ;
';
message = "rule BracedStringGhost { }";
"#;

struct Fixture {
    scratch: tempfile::TempDir,
    input: PathBuf,
    home: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let scratch = tempfile::tempdir().expect("scratch directory");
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
        // Retain OS loader/process settings, never credentials, store overrides,
        // telemetry destinations or plugin configuration from the developer's seat.
        for (key, value) in std::env::vars_os() {
            if matches!(
                key.to_string_lossy().to_ascii_uppercase().as_str(),
                "SYSTEMROOT" | "WINDIR" | "COMSPEC" | "PATHEXT" | "SYSTEMDRIVE"
            ) {
                command.env(key, value);
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            let entries = std::env::split_paths(&path).filter(|p| p.is_absolute());
            command.env(
                "PATH",
                std::env::join_paths(entries).expect("absolute PATH"),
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
            "{args:?} failed: status={}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn index(&self) -> String {
        String::from_utf8(self.run(&["index", "."]).stderr).unwrap()
    }

    fn nodes(&self) -> Value {
        serde_json::from_slice(&self.run(&["nodes", "--json"]).stdout).expect("nodes JSON array")
    }

    fn inventory(&self) -> (Value, String) {
        let output = self.run(&["rules-inventory", "--json"]);
        (
            serde_json::from_slice(&output.stdout).expect("inventory content JSON"),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    fn store(&self) -> SqliteStore {
        SqliteStore::open_readonly(self.db.to_str().expect("scratch path is UTF-8"))
            .expect("read the real CLI-created graph")
    }
}

fn assert_rule_names(nodes: &Value, file: &str, expected: &[&str]) {
    let actual: Vec<&str> = nodes
        .as_array()
        .expect("nodes is an array")
        .iter()
        .filter(|n| n["file"] == file && n["kind"] == "Rule")
        .map(|n| n["name"].as_str().expect("rule name"))
        .collect();
    assert_eq!(actual.len(), expected.len(), "{file}: {actual:?}");
    assert_eq!(
        actual.into_iter().collect::<BTreeSet<_>>(),
        expected.iter().copied().collect::<BTreeSet<_>>(),
        "{file}"
    );
}

fn assert_language(nodes: &[Node], file: &str, expected: &str) {
    let file_nodes: Vec<_> = nodes.iter().filter(|n| n.location.file == file).collect();
    assert_eq!(
        file_nodes
            .iter()
            .filter(|n| n.kind == NodeKind::File)
            .count(),
        1,
        "one indexed File node for {file}"
    );
    for node in file_nodes {
        assert_eq!(node.language.as_str(), expected, "{file}: {}", node.name);
    }
}

fn assert_owned_edge(
    edges: &[Edge],
    file: &str,
    owner: &SymbolId,
    child: &SymbolId,
    resolver: &str,
) {
    let file_id = Symbol::file(file).id();
    let owners: Vec<_> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Contains && &e.target == child && e.source != file_id)
        .collect();
    assert_eq!(
        owners.len(),
        1,
        "{child} must have exactly one non-File owner: {owners:?}"
    );
    let edge = owners[0];
    assert_eq!(&edge.source, owner, "wrong owner for {child}");
    assert_eq!(edge.provenance, Provenance::Heuristic);
    assert_eq!(edge.resolved_by, resolver);
    assert!((edge.confidence.get() - 0.5).abs() < 1e-6);

    // File containment is independently Parsed, never promoted/demoted to match
    // the extractor's heuristic RuleSet/Rule ownership.
    let file_edges: Vec<_> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Contains && e.source == file_id && &e.target == child)
        .collect();
    assert_eq!(file_edges.len(), 1, "File containment for {child}");
    assert_eq!(file_edges[0].provenance, Provenance::Parsed);
    assert_eq!(file_edges[0].resolved_by, "grammarless");
    assert!((file_edges[0].confidence.get() - 1.0).abs() < 1e-6);
}

fn assert_bal_children(
    nodes: &[Node],
    edges: &[Edge],
    file: &str,
    rule_name: &str,
    kind: NodeKind,
    signatures: &[&str],
) {
    let rule = Symbol::synthetic("odm", format!("{file}::rule::{rule_name}")).id();
    let actual_children = edges
        .iter()
        .filter(|e| {
            e.source == rule
                && e.kind == EdgeKind::Contains
                && nodes.iter().any(|n| n.symbol == e.target && n.kind == kind)
        })
        .count();
    assert_eq!(
        actual_children,
        signatures.len(),
        "{file}: {rule_name} {kind:?}"
    );
    for signature in signatures {
        let children: Vec<_> = nodes
            .iter()
            .filter(|n| {
                n.location.file == file
                    && n.kind == kind
                    && n.signature.as_deref() == Some(*signature)
            })
            .collect();
        assert_eq!(children.len(), 1, "{file}: exact child text {signature:?}");
        assert_owned_edge(edges, file, &rule, &children[0].symbol, "odm-bal");
    }
}

fn assert_bal_structure(store: &SqliteStore, file: &str) {
    let nodes = GraphRead::all_nodes(store).unwrap();
    let edges = GraphRead::all_edges(store).unwrap();
    assert_language(&nodes, file, "ibm-odm-bal");
    assert!(
        !nodes
            .iter()
            .any(|n| n.location.file == file && n.kind == NodeKind::RuleSet),
        "BAL has ungrouped rules, not a fabricated RuleSet"
    );
    for (name, conditions, actions) in [
        (
            "PrimeBorrowerApproval",
            &[
                "the applicant's credit score is not less than 720",
                "the applicant's debt to income ratio is less than 0.36",
            ][..],
            &[
                "set the loan decision to \"approved\"",
                "set the interest rate to 4.5",
            ][..],
        ),
        (
            "SubprimeBorrowerReview",
            &[
                "the applicant's credit score is less than 720",
                "the applicant's credit score is not less than 600",
            ][..],
            &[
                "set the loan decision to \"manual review\"",
                "set the interest rate to 8.0",
            ][..],
        ),
        (
            "RejectLowCreditScore",
            &["the applicant's credit score is less than 600"][..],
            &["set the loan decision to \"rejected\""][..],
        ),
    ] {
        let rule = Symbol::synthetic("odm", format!("{file}::rule::{name}")).id();
        assert!(
            nodes
                .iter()
                .any(|n| n.symbol == rule && n.kind == NodeKind::Rule)
        );
        assert_bal_children(&nodes, &edges, file, name, NodeKind::Condition, conditions);
        assert_bal_children(&nodes, &edges, file, name, NodeKind::Action, actions);
    }
}

#[test]
fn bal_brl_indexes_three_ungrouped_rules_through_cli() {
    let fixture = Fixture::new(&[("loan_approval.brl", BAL)]);
    let diagnostics = fixture.index();
    let nodes = fixture.nodes();
    let (inventory, inventory_diagnostics) = fixture.inventory();
    assert_rule_names(&nodes, "loan_approval.brl", BAL_NAMES);
    assert_eq!(inventory["engines"], json!([]));
    assert_eq!(inventory["total"], 0);
    assert_eq!(
        inventory["rule_nodes"],
        json!({"total": 3, "in_rule_sets": 0, "ungrouped": 3})
    );
    assert!(inventory_diagnostics.contains("3 ungrouped Rule node(s)"));
    assert!(inventory_diagnostics.contains("rules.recall"));
    assert!(!diagnostics.contains("RULES-PARSE:"), "{diagnostics}");
    assert_bal_structure(&fixture.store(), "loan_approval.brl");
}

#[test]
fn brl_keeps_supported_blaze_and_quoted_rule_routes() {
    let quoted_with_decoy = format!("message = '\nruleset FakeName\n';\n{QUOTED_BLAZE}");
    let fixture = Fixture::new(&[("accounts.brl", BLAZE), ("RISK.BRL", &quoted_with_decoy)]);
    let diagnostics = fixture.index();
    let nodes_json = fixture.nodes();
    let (inventory, _) = fixture.inventory();
    assert_rule_names(&nodes_json, "accounts.brl", &["HighBalance", "Overdrawn"]);
    assert_rule_names(&nodes_json, "RISK.BRL", &["Risk Check"]);
    assert_eq!(
        inventory["rule_nodes"],
        json!({"total": 3, "in_rule_sets": 3, "ungrouped": 0})
    );
    assert_eq!(inventory["total"], 2);
    assert!(!diagnostics.contains("RULES-PARSE:"), "{diagnostics}");
    let store = fixture.store();
    let nodes = GraphRead::all_nodes(&store).unwrap();
    let edges = GraphRead::all_edges(&store).unwrap();
    let mut expected_engines = Vec::new();
    for (file, ruleset, names) in [
        (
            "accounts.brl",
            "AccountRules",
            &["HighBalance", "Overdrawn"][..],
        ),
        ("RISK.BRL", "RISK.BRL", &["Risk Check"][..]),
    ] {
        assert_language(&nodes, file, "fico-blaze-brl");
        let ruleset_id = Symbol::synthetic("blaze", format!("{file}::ruleset::{ruleset}")).id();
        expected_engines.push(json!({
            "symbol": ruleset_id.as_str(), "name": ruleset, "kind": "rule_set",
            "file": file, "invoked_by": [],
        }));
        assert!(
            nodes
                .iter()
                .any(|n| n.symbol == ruleset_id && n.kind == NodeKind::RuleSet)
        );
        for name in names {
            let rule_id = Symbol::synthetic("blaze", format!("{file}::rule::{name}")).id();
            assert!(
                nodes
                    .iter()
                    .any(|n| n.symbol == rule_id && n.kind == NodeKind::Rule)
            );
            assert_owned_edge(&edges, file, &ruleset_id, &rule_id, "fico-blaze-brl");
            for (label, kind) in [
                ("condition", NodeKind::Condition),
                ("action", NodeKind::Action),
            ] {
                let child = Symbol::synthetic("blaze", format!("{file}::{label}::{name}")).id();
                assert!(nodes.iter().any(|n| n.symbol == child && n.kind == kind));
                assert_owned_edge(&edges, file, &rule_id, &child, "fico-blaze-brl");
            }
        }
        for kind in [NodeKind::Condition, NodeKind::Action] {
            assert_eq!(
                nodes
                    .iter()
                    .filter(|n| n.location.file == file && n.kind == kind)
                    .count(),
                names.len(),
                "{file}: {kind:?}"
            );
        }
    }
    let mut engines = inventory["engines"]
        .as_array()
        .expect("engine rows")
        .clone();
    engines.sort_by_key(|e| e["file"].as_str().unwrap().to_string());
    expected_engines.sort_by_key(|e| e["file"].as_str().unwrap().to_string());
    assert_eq!(
        engines, expected_engines,
        "exact engine identities, not only counts"
    );
}

#[test]
fn uppercase_brl_keeps_released_ruleset_id_and_requirement_after_reindex_704() {
    let fixture = Fixture::new(&[("RISK.BRL", QUOTED_BLAZE)]);
    fixture.index();
    // Literal emitted by the released 0.39 CLI and its writer:
    // blaze_brl.rs file_stem strips only lowercase ".brl"; Symbol::synthetic
    // receives "RISK.BRL::ruleset::RISK.BRL". Do not derive the oracle from
    // the current extractor, or a changed fallback could silently lose semantics.
    let released_id = "blaze synthetic RISK.BRL::ruleset::RISK.BRL:";
    assert!(
        GraphRead::all_nodes(&fixture.store())
            .unwrap()
            .iter()
            .any(|n| n.kind == NodeKind::RuleSet && n.symbol.as_str() == released_id)
    );
    fixture.run(&[
        "semantics",
        released_id,
        "--requirement",
        "REQ-BRL-IDENTITY",
        "--description",
        "Keep the released rule container",
    ]);
    fs::write(
        fixture.input.join("RISK.BRL"),
        format!("// Re-index after a source edit.\n{QUOTED_BLAZE}"),
    )
    .unwrap();
    let diagnostics = fixture.index();
    assert!(!diagnostics.contains("SEMANTICS-DROPPED"), "{diagnostics}");
    let semantics = String::from_utf8(fixture.run(&["semantics", released_id]).stdout).unwrap();
    assert!(semantics.contains("REQ-BRL-IDENTITY"), "{semantics}");
    assert!(
        semantics.contains("Keep the released rule container"),
        "{semantics}"
    );
}

#[test]
fn brl_bal_fallback_ignores_decoys_and_reports_final_empty_results() {
    let mixed = format!("{COMMENT_DECOY}\n{STRING_DECOY}\n{BAL}\n{COMMENT_DECOY}");
    let fixture = Fixture::new(&[
        ("comment_only.brl", COMMENT_DECOY),
        ("string_only.brl", STRING_DECOY),
        (
            "unknown.brl",
            "Unrelated prose mentions conditions and actions.\n",
        ),
        ("live_with_decoys.brl", &mixed),
    ]);
    let diagnostics = fixture.index();
    let nodes_json = fixture.nodes();
    let (inventory, _) = fixture.inventory();
    let store = fixture.store();
    let nodes = GraphRead::all_nodes(&store).unwrap();
    let empty_files = ["comment_only.brl", "string_only.brl", "unknown.brl"];
    for file in empty_files {
        assert_rule_names(&nodes_json, file, &[]);
        assert_language(&nodes, file, "fico-blaze-brl");
        assert_eq!(
            nodes
                .iter()
                .filter(|n| n.location.file == file && n.kind == NodeKind::RuleSet)
                .count(),
            1,
            "retain the existing empty Blaze RuleSet for {file}"
        );
    }
    assert_rule_names(&nodes_json, "live_with_decoys.brl", BAL_NAMES);
    assert_bal_structure(&store, "live_with_decoys.brl");
    assert_eq!(
        inventory["rule_nodes"],
        json!({"total": 3, "in_rule_sets": 0, "ungrouped": 3})
    );
    assert_eq!(inventory["total"], 3);
    let mut warnings: Vec<_> = diagnostics
        .lines()
        .filter(|line| line.starts_with("RULES-PARSE:"))
        .collect();
    warnings.sort_unstable();
    let expected: Vec<_> = empty_files.iter().map(|file| {
        format!("RULES-PARSE: {file}: no rules extracted from .brl; unsupported or empty rule content")
    }).collect();
    assert_eq!(
        warnings, expected,
        "one bounded warning per final empty file"
    );
}

#[test]
fn braced_blaze_decoys_do_not_veto_real_bal_rules() {
    let before = format!(
        "message = 'rule SingleGhost {{ }}';\nmessage = \"rule DoubleGhost {{ }}\";\n{BAL}"
    );
    // The committed fixture has an odd number of English possessives. A C-style
    // quote scan can leave these trailing comments/strings structurally visible.
    let after = format!(
        "{BAL}\n/* rule CommentGhost {{ if x then y }} */\nmessage = 'rule TrailingGhost {{ }}';\n"
    );
    let possessive_comment = BAL.replacen(
        "the applicant's credit score is not less than 720 ;",
        "the applicant's credit score is not less than 720 ; // don't match rule Legacy { if x then y }",
        1,
    );
    let fixture = Fixture::new(&[
        ("before.brl", &before),
        ("after.brl", &after),
        ("possessive.brl", &possessive_comment),
    ]);
    let diagnostics = fixture.index();
    let nodes = fixture.nodes();
    let (inventory, _) = fixture.inventory();
    let store = fixture.store();
    for file in ["before.brl", "after.brl", "possessive.brl"] {
        assert_rule_names(&nodes, file, BAL_NAMES);
        assert_bal_structure(&store, file);
    }
    assert_eq!(inventory["engines"], json!([]));
    assert_eq!(
        inventory["rule_nodes"],
        json!({"total": 9, "in_rule_sets": 0, "ungrouped": 9})
    );
    assert!(!diagnostics.contains("RULES-PARSE:"), "{diagnostics}");
}

#[test]
fn escaped_unicode_in_multiline_string_does_not_invent_bal_rules() {
    // Backslash followed by a multi-byte character used to invalidate the masked
    // UTF-8 and restore the complete unmasked input, including this quoted rule.
    let decoy = r#"message = '\é
rule "UnicodeGhost"
  conditions
    the score is less than 1 ;
  actions
    set the decision to "ghost" ;
';
"#;
    let mixed = format!("{decoy}\n{BAL}");
    let fixture = Fixture::new(&[("unicode_only.brl", decoy), ("unicode_live.brl", &mixed)]);
    let diagnostics = fixture.index();
    let nodes = fixture.nodes();
    let (inventory, _) = fixture.inventory();
    let store = fixture.store();
    assert_rule_names(&nodes, "unicode_only.brl", &[]);
    assert_rule_names(&nodes, "unicode_live.brl", BAL_NAMES);
    assert_language(
        &GraphRead::all_nodes(&store).unwrap(),
        "unicode_only.brl",
        "fico-blaze-brl",
    );
    assert_bal_structure(&store, "unicode_live.brl");
    assert_eq!(inventory["total"], 1);
    assert_eq!(
        inventory["rule_nodes"],
        json!({"total": 3, "in_rule_sets": 0, "ungrouped": 3})
    );
    let warnings: Vec<_> = diagnostics
        .lines()
        .filter(|line| line.starts_with("RULES-PARSE:"))
        .collect();
    assert_eq!(
        warnings,
        [
            "RULES-PARSE: unicode_only.brl: no rules extracted from .brl; unsupported or empty rule content"
        ]
    );
}

#[test]
fn bal_comment_lines_preserve_children_without_consuming_item_limit() {
    let text = r#"rule "Commented"
conditions
  // Explain the threshold before the first real condition.
  the first score is greater than 1 ;
  /* Explain the next condition.

     This blank comment line must not end the section. */
  the second score is greater than 2 ;
  // Another comment, not an item.
  the third score is greater than 3 ;
  the fourth score is greater than 4 ;
  the fifth score is greater than 5 ;
  the sixth score is greater than 6 ;
actions
  // Explain the action before the first real action.
  set first flag to true ;
  /* Between actions.

     Still only a comment. */
  set second flag to true ;
  // Another comment, not an item.
  set third flag to true ;
  set fourth flag to true ;
  set fifth flag to true ;
  set sixth flag to true ;
"#;
    let fixture = Fixture::new(&[("commented.brl", text)]);
    let diagnostics = fixture.index();
    let nodes_json = fixture.nodes();
    let (inventory, _) = fixture.inventory();
    assert_rule_names(&nodes_json, "commented.brl", &["Commented"]);
    let store = fixture.store();
    let nodes = GraphRead::all_nodes(&store).unwrap();
    let edges = GraphRead::all_edges(&store).unwrap();
    assert_language(&nodes, "commented.brl", "ibm-odm-bal");
    assert_bal_children(
        &nodes,
        &edges,
        "commented.brl",
        "Commented",
        NodeKind::Condition,
        &[
            "the first score is greater than 1",
            "the second score is greater than 2",
            "the third score is greater than 3",
            "the fourth score is greater than 4",
            "the fifth score is greater than 5",
        ],
    );
    assert_bal_children(
        &nodes,
        &edges,
        "commented.brl",
        "Commented",
        NodeKind::Action,
        &[
            "set first flag to true",
            "set second flag to true",
            "set third flag to true",
            "set fourth flag to true",
            "set fifth flag to true",
        ],
    );
    assert!(
        !nodes
            .iter()
            .any(|n| n.signature.as_deref().is_some_and(|s| s.contains("sixth"))),
        "the existing five-item limit still applies to live items"
    );
    assert_eq!(inventory["engines"], json!([]));
    assert_eq!(
        inventory["rule_nodes"],
        json!({"total": 1, "in_rule_sets": 0, "ungrouped": 1})
    );
    assert!(!diagnostics.contains("RULES-PARSE:"), "{diagnostics}");
}

#[cfg(unix)]
#[test]
fn empty_brl_warning_escapes_controls_and_bounds_original_path_characters() {
    // The prefix is 20 characters (22 UTF-8 bytes); escaping makes it longer.
    // A 128-original-character limit therefore retains exactly 108 trailing x's.
    let file = format!("中\nRULES-PARSE:\u{1b}[31m-{}.brl", "x".repeat(130));
    let fixture = Fixture::new(&[(&file, "unsupported content\n")]);
    let diagnostics = fixture.index();
    let warnings: Vec<_> = diagnostics
        .lines()
        .filter(|line| line.starts_with("RULES-PARSE:"))
        .collect();
    let expected = format!(
        "RULES-PARSE: 中\\nRULES-PARSE:\\u{{1b}}[31m-{}…: no rules extracted from .brl; unsupported or empty rule content",
        "x".repeat(108)
    );
    assert_eq!(
        warnings,
        [expected.as_str()],
        "one physical, bounded warning line"
    );
    assert!(
        !warnings[0].chars().any(char::is_control),
        "no raw terminal controls"
    );
}
