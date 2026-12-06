//! W15.4 — Camunda DMN extractor.
//!
//! A thin wrapper around [`XmlRulesExtractor`] driven by an embedded TOML config.
//! Adding or adjusting element→node-kind mappings is a config change, zero Rust change.
//!
//! # Emitted graph elements
//!
//! | DMN element    | NodeKind          | notes |
//! |----------------|-------------------|-------|
//! | `definitions`  | `RuleSet`         | the DMN model root |
//! | `decision`     | `Rule`            | a named decision |
//! | `decisionTable`| `RuleSet`         | the table owned by a decision |
//! | `rule`         | `Rule`            | one row in a decision table |
//! | `input`        | `Condition`       | input column (test condition) |
//! | `output`       | `Action`          | output column (result action) |
//!
//! Edges:
//! - `definitions` → `decision` : `Governs`
//! - `decision` → `decisionTable` : `Contains`
//! - `decisionTable` → `rule` : `Contains`
//! - `decisionTable` → `input` : `Evaluates`
//! - `decisionTable` → `output` : `Produces`

#![cfg(feature = "xml-rules")]

use wicked_estate_core::{Extraction, Extractor, Language, Result, SourceFile};

use crate::xml_rules::XmlRulesExtractor;

/// TOML config embedded at compile time — the single source of truth for Camunda DMN extraction.
/// Namespace-agnostic: we match on local element names only (roxmltree strips the namespace).
const DMN_CONFIG: &str = r#"
[engine]
name       = "camunda-dmn"
file_globs = ["**/*.dmn"]

# ── Node mappings ─────────────────────────────────────────────────────────────

[[node_mappings]]
element   = "definitions"
emit_kind = "rule_set"
name_attr = "name"

[[node_mappings]]
element   = "decision"
emit_kind = "rule"
name_attr = "name"

[[node_mappings]]
element              = "decisionTable"
emit_kind            = "rule_set"
name_attr            = "id"

[[node_mappings]]
element   = "rule"
emit_kind = "rule"
name_attr = "id"

[[node_mappings]]
element   = "input"
emit_kind = "condition"
name_attr = "label"

[[node_mappings]]
element   = "output"
emit_kind = "action"
name_attr = "label"

# ── Edge mappings ─────────────────────────────────────────────────────────────

[[edge_mappings]]
parent_element = "definitions"
child_element  = "decision"
edge_kind      = "governs"

[[edge_mappings]]
parent_element = "decision"
child_element  = "decisionTable"
edge_kind      = "contains"

[[edge_mappings]]
parent_element = "decisionTable"
child_element  = "rule"
edge_kind      = "contains"

[[edge_mappings]]
parent_element = "decisionTable"
child_element  = "input"
edge_kind      = "evaluates"

[[edge_mappings]]
parent_element = "decisionTable"
child_element  = "output"
edge_kind      = "produces"
"#;

/// Extractor for Camunda DMN 1.x decision model files (`*.dmn`).
///
/// Delegates entirely to [`XmlRulesExtractor`] configured by [`DMN_CONFIG`].
/// Construct with [`CamundaDmnExtractor::new`].
pub struct CamundaDmnExtractor(XmlRulesExtractor);

impl CamundaDmnExtractor {
    /// Build the extractor from the embedded TOML config.
    ///
    /// # Panics
    ///
    /// Panics if the embedded config is malformed — a compile-time defect, never at runtime.
    pub fn new() -> Self {
        let mut inner = XmlRulesExtractor::from_toml(DMN_CONFIG)
            .expect("CamundaDmnExtractor embedded config must be valid");
        // DMN requires a model-unique `id` on each of these, and modellers keep it (#675).
        for element in [
            "definitions",
            "decision",
            "decisionTable",
            "rule",
            "input",
            "output",
        ] {
            inner = inner.with_id_attr(element, "id");
        }
        Self(inner)
    }
}

impl Default for CamundaDmnExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl Extractor for CamundaDmnExtractor {
    fn languages(&self) -> Vec<Language> {
        self.0.languages()
    }

    fn extract(&self, file: &SourceFile) -> Result<Extraction> {
        self.0.extract(file)
    }
}

#[cfg(test)]
mod tests {
    use wicked_estate_core::{Extractor, Language, NodeKind, SourceFile};

    use super::CamundaDmnExtractor;

    #[test]
    fn camunda_dmn_new_does_not_panic() {
        let _ = CamundaDmnExtractor::new();
    }

    #[test]
    fn camunda_dmn_extracts_decision_table_from_fixture() {
        const FIXTURE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="https://www.omg.org/spec/DMN/20191111/MODEL/"
             name="LoanApproval" id="loan-approval">
  <decision name="LoanDecision" id="loan-decision">
    <decisionTable id="loan-dt">
      <input label="Income"/>
      <output label="Approved"/>
      <rule id="rule-1">
        <inputEntry id="ie-1"><text>&gt;50000</text></inputEntry>
        <outputEntry id="oe-1"><text>true</text></outputEntry>
      </rule>
    </decisionTable>
  </decision>
</definitions>"#;

        let sf = SourceFile {
            path: "loan.dmn".to_string(),
            language: Language::new("xml-rules:camunda-dmn"),
            text: FIXTURE.to_string(),
        };
        let extraction = CamundaDmnExtractor::new()
            .extract(&sf)
            .expect("extraction must succeed");

        assert!(
            extraction.nodes.iter().any(|n| n.kind == NodeKind::RuleSet),
            "expected at least one RuleSet node"
        );
        assert!(
            extraction.nodes.iter().any(|n| n.kind == NodeKind::Rule),
            "expected at least one Rule node"
        );
    }

    fn ids(text: &str) -> Vec<(String, String)> {
        CamundaDmnExtractor::new()
            .extract(&SourceFile {
                path: "loans.dmn".to_string(),
                language: Language::new("xml-rules:camunda-dmn"),
                text: text.to_string(),
            })
            .expect("extraction must succeed")
            .nodes
            .into_iter()
            .map(|n| (n.name, n.symbol.0))
            .collect()
    }

    fn named<'a>(ids: &'a [(String, String)], name: &str) -> Vec<&'a str> {
        ids.iter()
            .filter(|(n, _)| n == name)
            .map(|(_, id)| id.as_str())
            .collect()
    }

    fn model(body: &str) -> String {
        format!(
            "<definitions xmlns=\"https://www.omg.org/spec/DMN/20191111/MODEL/\" \
             name=\"Loans\" id=\"loans\">\n{body}</definitions>\n"
        )
    }

    /// #673 (DES-675): two inputs with one label in one table are two nodes, each keyed by its
    /// DMN `id`, and inserting a third before them changes neither id.
    #[test]
    fn same_label_inputs_keep_their_own_ids_when_one_is_inserted_673() {
        let table = |inputs: &str| {
            model(&format!(
                "  <decision name=\"Eligibility\" id=\"elig\">\n    \
                 <decisionTable id=\"t1\">\n{inputs}    </decisionTable>\n  </decision>\n"
            ))
        };
        let two =
            "      <input id=\"in1\" label=\"Age\"/>\n      <input id=\"in2\" label=\"Age\"/>\n";
        let before = ids(&table(two));
        let before = named(&before, "Age");
        assert_eq!(before.len(), 2, "{before:?}");
        assert_ne!(before[0], before[1]);
        let three = format!("      <input id=\"in0\" label=\"Age\"/>\n{two}");
        let after = ids(&table(&three));
        let after = named(&after, "Age");
        assert_eq!(after.len(), 3, "{after:?}");
        assert!(
            before.iter().all(|id| after.contains(id)),
            "{before:?} -> {after:?}"
        );
    }

    /// DES-675 (c): a DMN `id` repeated in one file (a malformed model) never gives two
    /// elements one id: neither keeps it, and each is keyed under its own table.
    #[test]
    fn a_repeated_dmn_id_never_merges_two_elements_675() {
        let got = ids(&model(
            "  <decision name=\"A\" id=\"a\">\n    <decisionTable id=\"ta\">\n      \
             <input id=\"dup\" label=\"Age\"/>\n    </decisionTable>\n  </decision>\n  \
             <decision name=\"B\" id=\"b\">\n    <decisionTable id=\"tb\">\n      \
             <input id=\"dup\" label=\"Age\"/>\n    </decisionTable>\n  </decision>\n",
        ));
        let age = named(&got, "Age");
        assert_eq!(age.len(), 2, "{got:?}");
        assert_ne!(age[0], age[1]);
        assert!(age.iter().all(|id| !id.contains("input#dup")), "{age:?}");
        assert!(age[0].contains("decisionTable#ta/input:Age"), "{age:?}");
        assert!(age[1].contains("decisionTable#tb/input:Age"), "{age:?}");
    }

    fn one_table(inputs: &str) -> String {
        model(&format!(
            "  <decision name=\"A\" id=\"a\">\n    <decisionTable id=\"ta\">\n{inputs}    \
             </decisionTable>\n  </decision>\n"
        ))
    }

    fn input(id: &str, expr: &str) -> String {
        format!(
            "      <input id=\"{id}\" label=\"Age\"><inputExpression><text>{expr}</text>\
             </inputExpression></input>\n"
        )
    }

    /// Round 1 (codex P2-1): inserting an element that repeats an existing DMN id, earlier in
    /// the file, never hands the existing element's id to the newcomer. The annotated id
    /// leaves the model, so its annotation is reported dropped instead of moving.
    #[test]
    fn an_inserted_duplicate_id_never_takes_the_existing_elements_id_675() {
        let before = ids(&one_table(&input("dup", "age")));
        let before = named(&before, "Age");
        assert_eq!(before, [before[0]]);
        assert!(before[0].contains("input#dup"), "{before:?}");
        let after = ids(&one_table(&format!(
            "{}{}",
            input("dup", "applicant.age"),
            input("dup", "age")
        )));
        let after = named(&after, "Age");
        assert_eq!(after.len(), 2, "{after:?}");
        assert!(!after.contains(&before[0]), "{before:?} -> {after:?}");
    }

    /// Round 1 (codex P2-2, agy P2-2): three inputs repeating one id in one table all take
    /// the fallback key; differing content keeps them three nodes, and inserting one moves
    /// neither of the others.
    #[test]
    fn repeated_ids_in_one_table_stay_separate_nodes_675() {
        let two = format!("{}{}", input("dup", "a"), input("dup", "b"));
        let before = ids(&one_table(&two));
        let before = named(&before, "Age");
        assert_eq!(before.len(), 2, "{before:?}");
        assert_ne!(before[0], before[1]);
        let after = ids(&one_table(&format!("{}{two}", input("dup", "c"))));
        let after = named(&after, "Age");
        assert_eq!(after.len(), 3, "{after:?}");
        assert!(
            before.iter().all(|id| after.contains(id)),
            "{before:?} -> {after:?}"
        );
    }

    /// Round 1 (agy P1): a container without an id still scopes its children, so the id-less
    /// inputs of two id-less decisions are two nodes.
    #[test]
    fn children_of_id_less_containers_stay_apart_675() {
        let got = ids(&model(
            "  <decision name=\"Eligibility\">\n    <decisionTable>\n      \
             <input label=\"Age\"/>\n    </decisionTable>\n  </decision>\n  \
             <decision name=\"Pricing\">\n    <decisionTable>\n      \
             <input label=\"Age\"/>\n    </decisionTable>\n  </decision>\n",
        ));
        let age = named(&got, "Age");
        assert_eq!(age.len(), 2, "{got:?}");
        assert_ne!(age[0], age[1]);
    }

    /// Round 1 (agy tests): renaming an element's label keeps its id, the ADR-002 contract.
    #[test]
    fn a_renamed_input_keeps_its_id_675() {
        let before = ids(&one_table(&input("in1", "age")));
        let after = ids(&one_table(
            &input("in1", "age").replace("\"Age\"", "\"Applicant Age\""),
        ));
        assert_eq!(named(&before, "Age"), named(&after, "Applicant Age"));
    }

    /// Round 1 (agy P3): a DMN id is trimmed, and a blank one is no id.
    #[test]
    fn a_blank_dmn_id_is_no_id_675() {
        let got = ids(&one_table(
            "      <input id=\"  \" label=\"Age\"/>\n      <input id=\" in1 \" label=\"Rate\"/>\n",
        ));
        assert!(
            named(&got, "Age")[0].contains("decisionTable#ta/input:Age"),
            "{got:?}"
        );
        assert!(named(&got, "Rate")[0].ends_with("input#in1:"), "{got:?}");
    }

    /// #684 R-B: attribute order carries no meaning in XML, so moving an attribute of two
    /// id-less, same-label inputs keeps both ids.
    #[test]
    fn reordering_attributes_keeps_the_ids_684() {
        let table = |one: &str, two: &str| {
            ids(&model(&format!(
                "  <decision name=\"A\" id=\"a\">\n    <decisionTable id=\"ta\">\n      \
                 {one}<inputExpression typeRef=\"number\"/></input>\n      \
                 {two}<inputExpression typeRef=\"string\"/></input>\n    \
                 </decisionTable>\n  </decision>\n"
            )))
        };
        let before = table(
            "<input label=\"Age\" width=\"1\">",
            "<input label=\"Age\" width=\"2\">",
        );
        let after = table(
            "<input width=\"1\" label=\"Age\">",
            "<input width=\"2\" label=\"Age\">",
        );
        let mut want = named(&before, "Age");
        want.sort();
        assert_eq!(want.len(), 2, "{before:?}");
        let mut got = named(&after, "Age");
        got.sort();
        assert_eq!(got, want);
    }

    /// #684 R-B 2: an attribute's namespace is part of its name, so two same-label inputs that
    /// differ only in which namespace an attribute belongs to stay two nodes.
    #[test]
    fn attributes_in_different_namespaces_stay_apart_684() {
        let got = ids(
            "<definitions xmlns=\"https://www.omg.org/spec/DMN/20191111/MODEL/\" \
             xmlns:camunda=\"http://camunda.org/schema/1.0/dmn\" xmlns:other=\"urn:other\" \
             name=\"Loans\" id=\"loans\">\n  <decision name=\"A\" id=\"a\">\n    \
             <decisionTable id=\"ta\">\n      \
             <input label=\"Age\" camunda:inputVariable=\"currentAge\"/>\n      \
             <input label=\"Age\" other:inputVariable=\"currentAge\"/>\n    \
             </decisionTable>\n  </decision>\n</definitions>\n",
        );
        let age = named(&got, "Age");
        assert_eq!(age.len(), 2, "{got:?}");
        assert_ne!(age[0], age[1]);
    }

    /// DES-675 (d): a DMN input without an `id` is keyed under the nearest element that has
    /// one, so same-labelled inputs of two tables stay two nodes.
    #[test]
    fn an_input_without_an_id_is_keyed_under_its_table_675() {
        let got = ids(&model(
            "  <decision name=\"A\" id=\"a\">\n    <decisionTable id=\"ta\">\n      \
             <input label=\"Age\"/>\n    </decisionTable>\n  </decision>\n  \
             <decision name=\"B\" id=\"b\">\n    <decisionTable id=\"tb\">\n      \
             <input label=\"Age\"/>\n    </decisionTable>\n  </decision>\n",
        ));
        let age = named(&got, "Age");
        assert_eq!(age.len(), 2, "{got:?}");
        assert!(
            age.iter()
                .any(|id| id.contains("decisionTable#ta/input:Age")),
            "{age:?}"
        );
    }

    /// estate#685: a crafted model, two tables sharing one 30 KB id (so neither keeps it and both
    /// fall back to a name-bearing key) and many id-less inputs under the first, used to copy the
    /// 30 KB key into every input's id, its edge and the edge pass's dedupe set (83 KB of model,
    /// about 0.8 GB while indexing). Every id is now bounded, and the elements stay distinct.
    #[test]
    fn a_long_shared_key_is_not_copied_into_every_descendants_id_685() {
        const N: usize = 200;
        let long = "a".repeat(30_000);
        let inputs: String = (0..N)
            .map(|i| format!("<input label=\"in{i}\"/>"))
            .collect();
        let text = model(&format!(
            "<decision id=\"D\" name=\"dec\"><decisionTable id=\"{long}\">{inputs}\
             </decisionTable><decisionTable id=\"{long}\"/></decision>"
        ));
        let got = CamundaDmnExtractor::new()
            .extract(&SourceFile {
                path: "loans.dmn".to_string(),
                language: Language::new("xml-rules:camunda-dmn"),
                text,
            })
            .expect("extraction must succeed");
        assert_bounded(&got);
        let inputs: Vec<&str> = got
            .nodes
            .iter()
            .filter(|n| n.name.starts_with("in"))
            .map(|n| n.symbol.0.as_str())
            .collect();
        assert_eq!(inputs.len(), N);
        let distinct: std::collections::HashSet<&str> = inputs.iter().copied().collect();
        assert_eq!(distinct.len(), N, "bounded ids stay distinct");
        assert!(
            inputs.iter().all(|id| id.contains("decisionTable:aaaa")),
            "a bounded id still reads: {}",
            inputs[0]
        );
    }

    /// "<scheme> synthetic loans.dmn::" + a bounded key: 256 bytes plus the suffixes.
    const BOUND: usize = 400;

    fn extract(text: String) -> wicked_estate_core::Extraction {
        CamundaDmnExtractor::new()
            .extract(&SourceFile {
                path: "loans.dmn".to_string(),
                language: Language::new("xml-rules:camunda-dmn"),
                text,
            })
            .expect("extraction must succeed")
    }

    /// Every node id and every edge end is within [`BOUND`], and there are edges to check.
    fn assert_bounded(got: &wicked_estate_core::Extraction) {
        let longest = got.nodes.iter().map(|n| n.symbol.0.len()).max().unwrap();
        assert!(longest <= BOUND, "longest node id {longest} bytes");
        assert!(!got.local_edges.is_empty(), "the model has edges");
        let longest_end = got
            .local_edges
            .iter()
            .flat_map(|e| [e.source.0.len(), e.target.0.len()])
            .max()
            .unwrap();
        assert!(longest_end <= BOUND, "longest edge end {longest_end} bytes");
    }

    /// The key inside a node id: what follows the file, without the closing `:`.
    fn key_of(id: &str) -> &str {
        id.split("loans.dmn::")
            .nth(1)
            .unwrap()
            .strip_suffix(':')
            .unwrap()
    }

    /// estate#685, each place a key is built: a table's own unique 30 KB identifier, and a
    /// model with no identifiers at all (the 0.37 form) under a 30 KB unmapped tag and with a
    /// 30 KB label. Every id and edge end stays bounded, and the 50 inputs stay distinct.
    #[test]
    fn an_own_identifier_and_an_unanchored_path_are_bounded_too_685() {
        let long = "a".repeat(30_000);
        let inputs: String = (0..50)
            .map(|i| format!("<input label=\"in{i}\"/>"))
            .collect();
        let own = extract(model(&format!(
            "<decision id=\"D\" name=\"dec\"><decisionTable id=\"{long}\">{inputs}\
             </decisionTable></decision>"
        )));
        assert_bounded(&own);
        let table = own.nodes.iter().find(|n| n.name == long).unwrap();
        assert!(key_of(&table.symbol.0).starts_with("decisionTable#aaa"));
        let wrapper = format!("w{long}");
        let unanchored = extract(format!(
            "<definitions name=\"Loans\"><decision name=\"dec\"><decisionTable>\
             <{wrapper}>{inputs}</{wrapper}><input label=\"{long}\"/></decisionTable>\
             </decision></definitions>"
        ));
        assert_bounded(&unanchored);
        let ids: std::collections::HashSet<&str> = unanchored
            .nodes
            .iter()
            .filter(|n| n.name.starts_with("in"))
            .map(|n| n.symbol.0.as_str())
            .collect();
        assert_eq!(ids.len(), 50, "bounded unanchored ids stay distinct");
        assert!(unanchored.nodes.iter().any(|n| n.name == long));
    }

    /// estate#685: the digest covers the whole key, so keys that share their first 64 bytes stay
    /// apart, and a multi-byte character across byte 64 is never cut.
    #[test]
    fn the_digest_covers_the_whole_key_and_the_cut_keeps_characters_685() {
        // "decisionTable#" is 14 bytes; 49 more bytes put a 2-byte 'é' across byte 64.
        let head = format!("{}é", "t".repeat(49));
        let table = |tail: &str| {
            let got = ids(&model(&format!(
                "<decision id=\"D\" name=\"dec\"><decisionTable id=\"{head}{tail}\">\
                 <input label=\"Age\"/></decisionTable></decision>"
            )));
            key_of(named(&got, &format!("{head}{tail}"))[0]).to_string()
        };
        let a = table(&"x".repeat(300));
        let b = table(&"y".repeat(300));
        assert_ne!(a, b, "keys differing after byte 64 stay distinct");
        let whole = format!("decisionTable#{head}{}", "x".repeat(300));
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in whole.bytes() {
            h ^= u64::from(byte);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        assert_eq!(a, format!("decisionTable#{}~{h:016x}", "t".repeat(49)));
    }

    /// estate#685: a key at the bound keeps its spelling, so real models keep every id; one byte
    /// over is cut to its first 64 bytes and a digest of the whole key.
    #[test]
    fn keys_at_the_bound_keep_their_spelling_685() {
        let id_for = |table: &str| {
            let got = ids(&model(&format!(
                "<decision id=\"D\" name=\"dec\"><decisionTable id=\"{table}\">\
                 <input label=\"Age\"/></decisionTable></decision>"
            )));
            named(&got, "Age")[0].to_string()
        };
        // The input's key is "decisionTable#<table>/input:Age": 14 + table + 10 bytes.
        let at = "t".repeat(256 - 24);
        let id = id_for(&at);
        assert!(
            id.ends_with(&format!("decisionTable#{at}/input:Age:")),
            "{id}"
        );
        let over = "t".repeat(256 - 23);
        let id = id_for(&over);
        let key = id
            .split("loans.dmn::")
            .nth(1)
            .expect("the key follows the file");
        assert_eq!(key.len(), 64 + 1 + 16 + 1, "{id}");
        assert!(key.starts_with("decisionTable#ttt"), "{id}");
        assert_eq!(id_for(&over), id, "the bounded id is stable");
    }
}
