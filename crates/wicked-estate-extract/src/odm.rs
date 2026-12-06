//! W15.12 — IBM ODM BAL/IRL regex extractor (bootstrap tier).
//!
//! No public grammar exists for ODM BAL or IRL. This extractor uses heuristic
//! regex patterns to identify rule names, conditions, and actions — sufficient
//! for reverse-engineering structural maps of ODM rule projects.
//!
//! Supported:
//! - IRL `rule "Name" { when {...} then {...} }` — primary target
//! - BAL `rule "Name"` / `conditions` / `actions` blocks — best-effort
//! - `package com.example...` → package-level RuleSet node
//!
//! All edges carry `ResolutionTier::Heuristic` (regex heuristics, not AST facts).
//! All IDs use `Symbol::synthetic` with stable logical keys (ADR-002).

use regex::Regex;
use std::sync::LazyLock;
use wicked_estate_core::{
    Edge, EdgeKind, Extraction, Extractor, Language, Location, Node, NodeKind, ResolutionTier,
    Result, SourceFile, Span, Symbol,
};

// ── Compiled regexes ──────────────────────────────────────────────────────────

/// Matches `package com.example.pkg;`
static RE_PACKAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*package\s+([\w.]+)\s*;").expect("RE_PACKAGE must compile")
});

/// Matches `rule "RuleName" {` in IRL
static RE_IRL_RULE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^[ \t]*rule\s+"([^"]+)"\s*\{"#).expect("RE_IRL_RULE must compile")
});

/// Matches `when {` block opener in IRL
static RE_IRL_WHEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*when\s*\{").expect("RE_IRL_WHEN must compile"));

/// Matches `then {` block opener in IRL
static RE_IRL_THEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*then\s*\{").expect("RE_IRL_THEN must compile"));

/// Matches `rule "RuleName"` in BAL (no `{` follows immediately)
static RE_BAL_RULE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*rule\s+"([^"]+)"\s*$"#).expect("RE_BAL_RULE must compile")
});

/// Matches the `conditions` section header in BAL
static RE_BAL_CONDITIONS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*conditions\s*$").expect("RE_BAL_CONDITIONS must compile")
});

/// Matches the `actions` section header in BAL
static RE_BAL_ACTIONS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*actions\s*$").expect("RE_BAL_ACTIONS must compile"));

// ── Extractor ─────────────────────────────────────────────────────────────────

/// Extractor for IBM ODM BAL and IRL rule files. Grammar-less; uses heuristic
/// regex patterns to identify rule structure.
pub struct OdmExtractor;

impl OdmExtractor {
    pub fn new() -> Self {
        Self
    }
}

impl Default for OdmExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl Extractor for OdmExtractor {
    fn languages(&self) -> Vec<Language> {
        vec![Language::new("ibm-odm-irl"), Language::new("ibm-odm-bal")]
    }

    fn extract(&self, file: &SourceFile) -> Result<Extraction> {
        if file.language == Language::new("ibm-odm-bal") {
            return extract_bal(file);
        }
        // Detect format by extension or content heuristic.
        // IRL files typically have `rule "Name" {` patterns; BAL files use `conditions` / `actions`.
        // IRL is read with its comments blanked, so a rule kept in a comment is not live
        // (estate#665).
        let content = crate::rules_text::blank_c_comments(&file.text);
        if file.path.ends_with(".irl") || RE_IRL_RULE.is_match(&content) {
            extract_irl(&file.path, &content)
        } else {
            extract_bal(file)
        }
    }
}

// ── IRL extractor ─────────────────────────────────────────────────────────────

/// `content` is the file's text with its comments blanked (same offsets). Names and signatures
/// are read from it; braces and the `when`/`then` openers are found on a copy with string
/// contents masked too, so a `}` in a string is text (estate#667).
fn extract_irl(path: &str, content: &str) -> Result<Extraction> {
    let mut nodes = Vec::new();
    let mut local_edges = Vec::new();
    let text = content;
    let scan = crate::rules_text::mask_strings(content);

    // 1. Package → RuleSet node
    // A package name is unquoted, so it is read on `scan`: one in a string is not live.
    let ruleset_sym = if let Some(caps) = RE_PACKAGE.captures(&scan) {
        let pkg = caps[1].to_string();
        let sym = Symbol::synthetic("odm", format!("{}::package::{}", path, pkg)).id();
        let mut node = Node::new(
            sym.clone(),
            NodeKind::RuleSet,
            pkg.clone(),
            Language::new("ibm-odm-irl"),
            Location::new(path, Span::ZERO),
        );
        node.signature = Some(format!("package {pkg}"));
        nodes.push(node);
        Some(sym)
    } else {
        None
    };

    // 2. Parse each `rule "Name" { when {...} then {...} }` block.
    let headers = irl_headers(text, &scan);
    for (k, (abs_rule_start, abs_rule_end, rule_name)) in headers.iter().enumerate() {
        let (abs_rule_start, abs_rule_end) = (*abs_rule_start, *abs_rule_end);
        let rule_name = rule_name.clone();
        let rule_sym = Symbol::synthetic("odm", format!("{}::rule::{}", path, rule_name)).id();

        let rule_loc = Location::new(path, byte_span(abs_rule_start, abs_rule_end));
        let mut rule_node = Node::new(
            rule_sym.clone(),
            NodeKind::Rule,
            rule_name.clone(),
            Language::new("ibm-odm-irl"),
            rule_loc,
        );
        rule_node.signature = Some(format!("rule \"{rule_name}\""));
        nodes.push(rule_node);

        // RuleSet → Rule (Contains)
        if let Some(rs) = &ruleset_sym {
            local_edges.push(Edge::new(
                rs.clone(),
                rule_sym.clone(),
                EdgeKind::Contains,
                ResolutionTier::Heuristic,
                "odm-irl",
            ));
        }

        // The rule body runs from just past the header's `{` to its matching `}`, and never past
        // the next rule header, so a rule without `then` cannot take the next rule's.
        let next_rule = headers.get(k + 1).map_or(text.len(), |h| h.0);
        let body_end = crate::rules_text::match_brace_end(&scan, abs_rule_end - 1).min(next_rule);
        let body_text = &text[abs_rule_end..body_end];
        let body_scan = &scan[abs_rule_end..body_end];

        // Extract `when { ... }` block content
        if let Some(when_content) = extract_block(body_scan, body_text, &RE_IRL_WHEN) {
            let cond_name = format!("{rule_name}::when");
            let cond_sym =
                Symbol::synthetic("odm", format!("{}::condition::{}", path, cond_name)).id();
            let mut cond_node = Node::new(
                cond_sym.clone(),
                NodeKind::Condition,
                cond_name,
                Language::new("ibm-odm-irl"),
                Location::new(path, Span::ZERO),
            );
            cond_node.signature = Some(when_content.trim().to_string());
            nodes.push(cond_node);

            local_edges.push(Edge::new(
                rule_sym.clone(),
                cond_sym,
                EdgeKind::Contains,
                ResolutionTier::Heuristic,
                "odm-irl",
            ));
        }

        // Extract `then { ... }` block content
        if let Some(then_content) = extract_block(body_scan, body_text, &RE_IRL_THEN) {
            let action_name = format!("{rule_name}::then");
            let action_sym =
                Symbol::synthetic("odm", format!("{}::action::{}", path, action_name)).id();
            let mut action_node = Node::new(
                action_sym.clone(),
                NodeKind::Action,
                action_name,
                Language::new("ibm-odm-irl"),
                Location::new(path, Span::ZERO),
            );
            action_node.signature = Some(then_content.trim().to_string());
            nodes.push(action_node);

            local_edges.push(Edge::new(
                rule_sym.clone(),
                action_sym,
                EdgeKind::Contains,
                ResolutionTier::Heuristic,
                "odm-irl",
            ));
        }
    }

    Ok(Extraction {
        nodes,
        local_edges,
        refs: Vec::new(),
    })
}

/// The live `rule "Name" {` headers in `text`, as (keyword start, end past the `{`, name). A header
/// counts only when its `rule` keyword and its `{` survive string masking in `scan`, so text in a
/// string that reads like a header is not one, and the span starts at the keyword, not on a
/// blanked comment line before it (#669 round 1).
fn irl_headers(text: &str, scan: &str) -> Vec<(usize, usize, String)> {
    let b = scan.as_bytes();
    RE_IRL_RULE
        .captures_iter(text)
        .filter_map(|c| {
            let m = c.get(0)?;
            let start = m.start() + (m.as_str().len() - m.as_str().trim_start().len());
            (b.get(start) == Some(&b'r') && b.get(m.end() - 1) == Some(&b'{'))
                .then(|| (start, m.end(), c[1].to_string()))
        })
        .collect()
}

/// The content of a `keyword { ... }` block in `text`: the opener and its matching brace are found
/// on `scan` (the same text with string contents masked), the content is sliced from `text`.
fn extract_block(scan: &str, text: &str, opener_re: &Regex) -> Option<String> {
    let m = opener_re.find(scan)?;
    let end = crate::rules_text::match_brace_end(scan, m.end() - 1);
    (end < scan.len()).then(|| text[m.end()..end].to_string())
}

// ── BAL extractor ─────────────────────────────────────────────────────────────

const MAX_ITEMS_PER_BLOCK: usize = 5;

fn extract_bal(file: &SourceFile) -> Result<Extraction> {
    let mut nodes = Vec::new();
    let mut local_edges = Vec::new();
    let (text, comments) = crate::rules_text::blank_english_comments_with_ranges(&file.text);
    let scan = crate::rules_text::mask_english_strings(&text);
    let lines: Vec<&str> = text.lines().collect();
    let scan_lines: Vec<&str> = scan.lines().collect();
    let mut offset = 0;
    let section_ends: Vec<bool> = file
        .text
        .split_inclusive('\n')
        .map(|line| {
            let comment = comments.partition_point(|span| span.end <= offset);
            let in_comment = comments
                .get(comment)
                .is_some_and(|span| span.contains(&offset));
            offset += line.len();
            line.trim().is_empty() && !in_comment
        })
        .collect();

    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i].trim();

        // Match `rule "Name"` — bare (no `{`)
        if let Some(caps) = RE_BAL_RULE
            .captures(line)
            .filter(|_| RE_BAL_RULE.is_match(scan_lines[i].trim()))
        {
            let rule_name = caps[1].to_string();
            let rule_sym =
                Symbol::synthetic("odm", format!("{}::rule::{}", file.path, rule_name)).id();

            let rule_loc = Location::new(&file.path, line_span(i));
            let mut rule_node = Node::new(
                rule_sym.clone(),
                NodeKind::Rule,
                rule_name.clone(),
                Language::new("ibm-odm-bal"),
                rule_loc,
            );
            rule_node.signature = Some(format!("rule \"{rule_name}\""));
            nodes.push(rule_node);

            // Scan ahead for `conditions` and `actions` blocks within this rule.
            let mut j = i + 1;
            while j < lines.len() {
                let inner = scan_lines[j].trim();

                // Stop at the start of the next rule
                if RE_BAL_RULE.is_match(inner) {
                    break;
                }

                if RE_BAL_CONDITIONS.is_match(inner) {
                    // Collect condition lines until `actions`, next `rule`, or end of text.
                    j += 1;
                    let mut count = 0usize;
                    while j < lines.len() && count < MAX_ITEMS_PER_BLOCK {
                        let cline = lines[j].trim();
                        let cscan = scan_lines[j].trim();
                        if section_ends[j]
                            || RE_BAL_ACTIONS.is_match(cscan)
                            || RE_BAL_RULE.is_match(cscan)
                        {
                            break;
                        }
                        if cscan.is_empty() {
                            j += 1;
                            continue;
                        }
                        // Each non-empty condition line → one Condition node
                        let cond_text = cline.trim_end_matches(';').trim().to_string();
                        if !cond_text.is_empty() {
                            let cond_name =
                                format!("{}::condition::{}", rule_name, sanitize(&cond_text));
                            let cond_sym = Symbol::synthetic(
                                "odm",
                                format!("{}::condition::{}", file.path, cond_name),
                            )
                            .id();
                            let mut cond_node = Node::new(
                                cond_sym.clone(),
                                NodeKind::Condition,
                                cond_name,
                                Language::new("ibm-odm-bal"),
                                Location::new(&file.path, Span::ZERO),
                            );
                            cond_node.signature = Some(cond_text);
                            nodes.push(cond_node);

                            local_edges.push(Edge::new(
                                rule_sym.clone(),
                                cond_sym,
                                EdgeKind::Contains,
                                ResolutionTier::Heuristic,
                                "odm-bal",
                            ));
                            count += 1;
                        }
                        j += 1;
                    }
                    continue;
                }

                if RE_BAL_ACTIONS.is_match(inner) {
                    // Collect action lines until next `rule` or end of text.
                    j += 1;
                    let mut count = 0usize;
                    while j < lines.len() && count < MAX_ITEMS_PER_BLOCK {
                        let aline = lines[j].trim();
                        let ascan = scan_lines[j].trim();
                        if section_ends[j] || RE_BAL_RULE.is_match(ascan) {
                            break;
                        }
                        if ascan.is_empty() {
                            j += 1;
                            continue;
                        }
                        let action_text = aline.trim_end_matches(';').trim().to_string();
                        if !action_text.is_empty() {
                            let action_name =
                                format!("{}::action::{}", rule_name, sanitize(&action_text));
                            let action_sym = Symbol::synthetic(
                                "odm",
                                format!("{}::action::{}", file.path, action_name),
                            )
                            .id();
                            let mut action_node = Node::new(
                                action_sym.clone(),
                                NodeKind::Action,
                                action_name,
                                Language::new("ibm-odm-bal"),
                                Location::new(&file.path, Span::ZERO),
                            );
                            action_node.signature = Some(action_text);
                            nodes.push(action_node);

                            local_edges.push(Edge::new(
                                rule_sym.clone(),
                                action_sym,
                                EdgeKind::Contains,
                                ResolutionTier::Heuristic,
                                "odm-bal",
                            ));
                            count += 1;
                        }
                        j += 1;
                    }
                    continue;
                }

                j += 1;
            }
            i = j;
            continue;
        }

        i += 1;
    }

    Ok(Extraction {
        nodes,
        local_edges,
        refs: Vec::new(),
    })
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// One-line span anchor (byte offsets set to 0; line numbers are the stable part).
fn line_span(line: usize) -> Span {
    let l = line as u32;
    Span {
        start_byte: 0,
        end_byte: 0,
        start_line: l,
        start_col: 0,
        end_line: l,
        end_col: 0,
    }
}

/// Byte-range span (for IRL, where we have byte offsets from regex matches).
fn byte_span(start: usize, end: usize) -> Span {
    Span {
        start_byte: start as u32,
        end_byte: end as u32,
        start_line: 0,
        start_col: 0,
        end_line: 0,
        end_col: 0,
    }
}

/// Produce a stable, compact identifier fragment from free-text (strip special chars, truncate).
fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Truncate to keep IDs from growing unboundedly.
    cleaned.chars().take(40).collect()
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn irl_file(text: &str) -> SourceFile {
        SourceFile {
            path: "test.irl".to_string(),
            language: Language::new("ibm-odm-irl"),
            text: text.to_string(),
        }
    }

    fn bal_file(text: &str) -> SourceFile {
        SourceFile {
            path: "test.brl".to_string(),
            language: Language::new("ibm-odm-bal"),
            text: text.to_string(),
        }
    }

    #[test]
    fn bal_keeps_live_children_after_comments_and_possessives_702() {
        let text = r#"message = '\é
rule "Ghost" { when { x } then { y } }
';
rule "Live"
conditions
  // threshold
  the applicant's score is greater than 700 ; // don't match rule Legacy { }
  /* explanation

     continues */
  the applicant's debt is less than 10 ;
actions
  // approval
  set the decision to "approved" ;
  /* keep both actions */
  set the note to "see rule Pretend {" ;
"#;
        let extraction = OdmExtractor::new().extract(&bal_file(text)).unwrap();
        let rules: Vec<_> = extraction
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Rule)
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(rules, ["Live"]);
        for kind in [NodeKind::Condition, NodeKind::Action] {
            assert_eq!(
                extraction.nodes.iter().filter(|n| n.kind == kind).count(),
                2
            );
        }
        assert!(
            extraction
                .nodes
                .iter()
                .any(|n| n.signature.as_deref() == Some("the applicant's debt is less than 10"))
        );
    }

    #[test]
    fn irl_escaped_unicode_does_not_unmask_rule_decoys_702() {
        let text = r#"message = '\é
rule "Ghost" { when { x } then { y } }
';
rule "Live" {
  when { Customer c(score > 1); }
  then { c.approve(); }
}
"#;
        let extraction = OdmExtractor::new().extract(&irl_file(text)).unwrap();
        let rules: Vec<_> = extraction
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Rule)
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(rules, ["Live"]);
        assert_eq!(
            extraction
                .nodes
                .iter()
                .filter(|n| n.kind == NodeKind::Action)
                .count(),
            1
        );
    }

    /// estate#665: a rule kept in a comment is not a live rule. Only the live rule, with its
    /// own condition and action, is extracted; a `/*` inside a string is not a comment.
    #[test]
    fn irl_rules_inside_comments_are_not_extracted_665() {
        let ex = OdmExtractor::new()
            .extract(&irl_file(
                r#"package com.example.lending;
/*
rule "Disabled" {
  when { Customer c(score < 300); }
  then { c.reject(); }
}
*/
// rule "AlsoDisabled" {
rule "CheckScore" {
  when { Customer c(note == "/* not a comment"); }
  then { c.approve(); }
}
"#,
            ))
            .unwrap();
        let rules: Vec<&str> = ex
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Rule)
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(rules, vec!["CheckScore"]);
        let actions = ex
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Action)
            .count();
        assert_eq!(actions, 1, "only the live rule's action: {:?}", ex.nodes);
    }

    /// estate#667: a brace inside a string does not open or close a block, and a rule's
    /// `when`/`then` are its own: a rule without `then` does not take the next rule's.
    #[test]
    fn irl_blocks_end_at_their_own_brace_and_stay_in_their_rule_667() {
        let ex = OdmExtractor::new()
            .extract(&irl_file(
                r#"package com.example.lending;
rule "NoAction" {
  when { Customer c(score > 1); }
}
rule "Quoted" {
  when { Customer c(note == "}"); }
  then { c.flag("{"); }
}
"#,
            ))
            .unwrap();
        let sig = |name: &str| {
            ex.nodes
                .iter()
                .find(|n| n.name == name)
                .and_then(|n| n.signature.clone())
        };
        assert_eq!(
            sig("Quoted::when").as_deref(),
            Some(r#"Customer c(note == "}");"#)
        );
        assert_eq!(sig("Quoted::then").as_deref(), Some(r#"c.flag("{");"#));
        assert_eq!(
            sig("NoAction::when").as_deref(),
            Some("Customer c(score > 1);")
        );
        assert_eq!(
            sig("NoAction::then"),
            None,
            "no then of its own: {:?}",
            ex.nodes
        );
    }

    /// estate#669 round 1: a rule's span starts at its own `rule` keyword, not in a comment
    /// before it; text in strings that reads like a header or a package is not one; an
    /// unbalanced quote does not panic.
    #[test]
    fn irl_headers_and_packages_are_read_outside_strings_and_comments_669() {
        let text = "/* disabled */\nrule \"Live\" {\n  when { Audit a(msg == \"package x;\"); }\n  \
                    then { log(\"rule \" + name + \" {\"); }\n}\n";
        let ex = OdmExtractor::new().extract(&irl_file(text)).unwrap();
        let rules: Vec<&Node> = ex
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Rule)
            .collect();
        assert_eq!(rules.len(), 1, "{:?}", ex.nodes);
        assert_eq!(
            rules[0].location.span.start_byte as usize,
            text.find("rule").unwrap()
        );
        assert!(
            !ex.nodes.iter().any(|n| n.kind == NodeKind::RuleSet),
            "no live package: {:?}",
            ex.nodes
        );
        let then = ex.nodes.iter().find(|n| n.name == "Live::then");
        assert_eq!(
            then.and_then(|n| n.signature.as_deref()),
            Some(r#"log("rule " + name + " {");"#)
        );
        // An unbalanced quote before a header leaves its brace masked: no panic.
        let _ = OdmExtractor::new().extract(&irl_file("\"\nrule \"R\" {\n\"\n}\n"));
    }

    #[test]
    fn irl_package_emits_ruleset() {
        let ex = OdmExtractor::new()
            .extract(&irl_file(
                r#"package com.example.lending;
rule "CheckScore" {
  when { Customer c(score >= 700); }
  then { c.approve(); }
}
"#,
            ))
            .unwrap();

        assert!(
            ex.nodes
                .iter()
                .any(|n| n.kind == NodeKind::RuleSet && n.name == "com.example.lending"),
            "expected a RuleSet node for the package"
        );
    }

    #[test]
    fn irl_single_rule_produces_rule_condition_action() {
        let ex = OdmExtractor::new()
            .extract(&irl_file(
                r#"package com.example;
rule "MyRule" {
  when { Foo f(x > 1); }
  then { f.doIt(); }
}
"#,
            ))
            .unwrap();

        assert!(
            ex.nodes
                .iter()
                .any(|n| n.kind == NodeKind::Rule && n.name == "MyRule"),
            "expected Rule node"
        );
        assert!(
            ex.nodes.iter().any(|n| n.kind == NodeKind::Condition),
            "expected Condition node"
        );
        assert!(
            ex.nodes.iter().any(|n| n.kind == NodeKind::Action),
            "expected Action node"
        );
    }

    #[test]
    fn irl_contains_edges_emitted() {
        let ex = OdmExtractor::new()
            .extract(&irl_file(
                r#"package com.example;
rule "R" {
  when { X x(a > 0); }
  then { x.run(); }
}
"#,
            ))
            .unwrap();

        let contains: Vec<_> = ex
            .local_edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Contains)
            .collect();
        assert!(
            contains.len() >= 3,
            "expected ≥3 Contains edges (ruleset→rule, rule→cond, rule→action), got {}",
            contains.len()
        );
    }

    #[test]
    fn bal_rule_emits_rule_node() {
        let ex = OdmExtractor::new()
            .extract(&bal_file(
                r#"rule "ApprovalRule"
  conditions
    the score is not less than 700 ;
  actions
    set the decision to "approved" ;
"#,
            ))
            .unwrap();

        assert!(
            ex.nodes
                .iter()
                .any(|n| n.kind == NodeKind::Rule && n.name == "ApprovalRule"),
            "expected Rule node for BAL"
        );
    }

    #[test]
    fn bal_conditions_and_actions_emitted() {
        let ex = OdmExtractor::new()
            .extract(&bal_file(
                r#"rule "TestRule"
  conditions
    the score is not less than 700 ;
  actions
    set the decision to "approved" ;
"#,
            ))
            .unwrap();

        assert!(
            ex.nodes.iter().any(|n| n.kind == NodeKind::Condition),
            "expected Condition node"
        );
        assert!(
            ex.nodes.iter().any(|n| n.kind == NodeKind::Action),
            "expected Action node"
        );
    }

    #[test]
    fn odm_extractor_languages() {
        let langs = OdmExtractor::new().languages();
        assert_eq!(langs.len(), 2);
        assert!(langs.contains(&Language::new("ibm-odm-irl")));
        assert!(langs.contains(&Language::new("ibm-odm-bal")));
    }
}
