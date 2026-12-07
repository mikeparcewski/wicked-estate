//! Same-stem JavaScript files are planned together before any current-file write.
//! The extractor still mints its stable legacy IDs; only actual losing contributors split.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use wicked_estate_core::{Extraction, GraphRead, NodeKind, NodeSemantics, SymbolId};

const LEGACY: &str = "ts-javascript . . . ";
const COLLISION: &str = "ts-javascript-collision-v1 . . . ";
const OWNED: [&str; 3] = [
    "value synthetic ",
    "route-param synthetic ",
    "angular-input synthetic ",
];

/// Path membership only: source buffers remain limited to the current extraction chunk.
#[derive(Default)]
pub(crate) struct Families {
    by_key: BTreeMap<String, BTreeSet<String>>,
    key_by_file: HashMap<String, String>,
}

impl Families {
    pub(crate) fn new(
        current: &HashSet<String>,
        previous: &HashSet<String>,
        pending_members: &HashSet<String>,
    ) -> Self {
        let extensions = wicked_estate_extract::by_name("javascript")
            .expect("javascript is a built-in language")
            .ext;
        let mut all: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for file in current.iter().chain(previous) {
            if let Some((stem, extension)) = file.rsplit_once('.')
                && extensions
                    .iter()
                    .any(|ext| ext.eq_ignore_ascii_case(extension))
            {
                all.entry(stem.to_string())
                    .or_default()
                    .insert(file.clone());
            }
        }
        let mut result = Self::default();
        for (key, members) in all {
            if members.len() < 2 && !members.iter().any(|file| pending_members.contains(file)) {
                continue;
            }
            for file in &members {
                result.key_by_file.insert(file.clone(), key.clone());
            }
            result.by_key.insert(
                key,
                members
                    .into_iter()
                    .filter(|file| current.contains(file))
                    .collect(),
            );
        }
        result
    }

    pub(crate) fn key(&self, file: &str) -> Option<&str> {
        self.key_by_file.get(file).map(String::as_str)
    }

    pub(crate) fn groups(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.by_key
    }

    pub(crate) fn expand(&self, seeds: &HashSet<String>) -> HashSet<String> {
        seeds
            .iter()
            .filter_map(|file| self.key(file))
            .flat_map(|key| self.by_key[key].iter().cloned())
            .collect()
    }

    pub(crate) fn unit<'a>(&'a self, file: &'a str) -> (bool, &'a str) {
        match self.key(file) {
            Some(key) => (false, key),
            None => (true, file),
        }
    }
}

#[derive(Default)]
pub(crate) struct Plan {
    pub(crate) final_ids: BTreeSet<SymbolId>,
    retired_slots: BTreeSet<SymbolId>,
    legacy_callables: BTreeSet<SymbolId>,
    possible_handoffs: BTreeMap<SymbolId, String>,
}

fn legacy_prefix(file: &str) -> String {
    format!(
        "{LEGACY}{}/",
        file.rsplit_once('.').map_or(file, |(stem, _)| stem)
    )
}

fn replacement(id: &str, mappings: &BTreeMap<SymbolId, SymbolId>) -> Option<String> {
    if let Some(next) = mappings.get(&SymbolId::from(id)) {
        return Some(next.0.clone());
    }
    for prefix in OWNED {
        let Some(owner) = id.strip_prefix(prefix) else {
            continue;
        };
        for (old, new) in mappings {
            if let Some(suffix) = owner.strip_prefix(old.as_str())
                && suffix.starts_with(':')
            {
                return Some(format!("{prefix}{new}{suffix}"));
            }
        }
    }
    None
}

fn rewrite_id(id: &mut SymbolId, mappings: &BTreeMap<SymbolId, SymbolId>) {
    if let Some(next) = replacement(id.as_str(), mappings) {
        *id = next.into();
    }
}

fn rewrite_value(value: &mut serde_json::Value, mappings: &BTreeMap<SymbolId, SymbolId>) {
    if let Some(symbol) = value.get_mut("symbol")
        && let Some(old) = symbol.as_str()
        && let Some(next) = replacement(old, mappings)
    {
        *symbol = serde_json::Value::String(next);
    }
}

/// The exact supported identity locations, including nodes emitted later by call_value_flow.
/// This is deliberately not a recursive search through arbitrary metadata strings.
fn extraction_ids(extraction: &Extraction) -> BTreeSet<SymbolId> {
    let mut ids: BTreeSet<_> = extraction
        .nodes
        .iter()
        .map(|node| node.symbol.clone())
        .collect();
    for edge in &extraction.local_edges {
        ids.extend([edge.source.clone(), edge.target.clone()]);
    }
    for reference in &extraction.refs {
        ids.insert(reference.from.clone());
        if let Some(binding) = reference.raw_name.strip_prefix("local-binding:")
            && let Some((_, symbol)) = binding.split_once(':')
        {
            ids.insert(SymbolId::from(symbol));
        }
        if let Some(flow) = reference.hints.get("value_flow") {
            let args = flow
                .get("args")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten();
            for endpoint in args.chain(flow.get("result")) {
                if let Some(symbol) = endpoint.get("symbol").and_then(|v| v.as_str()) {
                    ids.insert(SymbolId::from(symbol));
                } else if let Some(name) = endpoint.get("name").and_then(|v| v.as_str()) {
                    // The writer uses this exact fallback for endpoints without explicit IDs.
                    ids.insert(crate::value_symbol(&reference.from, "local", name));
                }
            }
        }
    }
    ids
}

/// All members have participated successfully before this is called. An error holds the family.
pub(crate) fn rewrite(
    extractions: &mut [(String, Extraction, String)],
    members: &BTreeSet<String>,
) -> Result<Plan, String> {
    let mut candidates: BTreeMap<SymbolId, BTreeMap<String, bool>> = BTreeMap::new();
    for (file, extraction, _) in extractions
        .iter_mut()
        .filter(|(f, _, _)| members.contains(f))
    {
        let prefix = legacy_prefix(file);
        // Match the writer's last same-file contribution, never count duplicate captures as files.
        let mut last = HashMap::new();
        for (index, node) in extraction.nodes.iter().enumerate() {
            if node.symbol.as_str().starts_with(&prefix)
                && !matches!(node.kind, NodeKind::File | NodeKind::Import)
            {
                last.insert(node.symbol.clone(), index);
            }
        }
        let mut index = 0;
        extraction.nodes.retain(|node| {
            let keep = last.get(&node.symbol).is_none_or(|last| *last == index);
            index += 1;
            keep
        });
        for node in &extraction.nodes {
            if last.contains_key(&node.symbol) {
                candidates
                    .entry(node.symbol.clone())
                    .or_default()
                    .insert(file.clone(), node.is_declaration());
            }
        }
    }
    let mut mappings: BTreeMap<String, BTreeMap<SymbolId, SymbolId>> = BTreeMap::new();
    let mut plan = Plan::default();
    for (id, files) in candidates {
        // A deleted representative may leave only one current contributor. Its legacy
        // codegraph ordinals still need the preservation check before they can retire.
        if id.as_str().ends_with("().") {
            plan.legacy_callables.insert(id.clone());
        }
        if files.len() < 2 {
            continue;
        }
        let representative = files
            .iter()
            .min_by_key(|(file, declaration)| (**declaration, *file))
            .expect("collision has contributors")
            .0;
        for file in files.keys().filter(|file| *file != representative) {
            let prefix = legacy_prefix(file);
            let descriptor = id
                .as_str()
                .strip_prefix(&prefix)
                .expect("checked legacy prefix");
            mappings.entry(file.clone()).or_default().insert(
                id.clone(),
                SymbolId::from(format!("{COLLISION}{file}/{descriptor}")),
            );
        }
    }
    for (file, extraction, _) in extractions
        .iter_mut()
        .filter(|(f, _, _)| members.contains(f))
    {
        let prefix = legacy_prefix(file);
        // A promoting bare definition can retire this file's former collision definition or slot.
        let mut old_collision = BTreeMap::new();
        for node in &extraction.nodes {
            if let Some(descriptor) = node.symbol.as_str().strip_prefix(&prefix)
                && !matches!(node.kind, NodeKind::File | NodeKind::Import)
            {
                old_collision.insert(
                    node.symbol.clone(),
                    SymbolId::from(format!("{COLLISION}{file}/{descriptor}")),
                );
            }
        }
        let before_ids = extraction_ids(extraction);
        for old in &before_ids {
            if let Some(id) = replacement(old.as_str(), &old_collision) {
                plan.possible_handoffs
                    .insert(SymbolId::from(id), file.clone());
            }
        }
        let Some(map) = mappings.get(file) else {
            plan.final_ids.extend(before_ids);
            continue;
        };
        for old in before_ids {
            if OWNED.iter().any(|prefix| old.as_str().starts_with(prefix))
                && replacement(old.as_str(), map).is_some()
            {
                plan.retired_slots.insert(old);
            }
        }
        for node in &mut extraction.nodes {
            rewrite_id(&mut node.symbol, map);
        }
        for edge in &mut extraction.local_edges {
            rewrite_id(&mut edge.source, map);
            rewrite_id(&mut edge.target, map);
        }
        for reference in &mut extraction.refs {
            rewrite_id(&mut reference.from, map);
            if let Some(binding) = reference.raw_name.strip_prefix("local-binding:")
                && let Some((name, symbol)) = binding.split_once(':')
                && let Some(next) = replacement(symbol, map)
            {
                reference.raw_name = format!("local-binding:{name}:{next}");
            }
            if let Some(flow) = reference.hints.get_mut("value_flow") {
                if let Some(args) = flow.get_mut("args").and_then(|args| args.as_array_mut()) {
                    for arg in args {
                        rewrite_value(arg, map);
                    }
                }
                if let Some(result) = flow.get_mut("result") {
                    rewrite_value(result, map);
                }
            }
        }
        let serialized = serde_json::to_string(&*extraction).map_err(|e| e.to_string())?;
        let mut leftovers = Vec::new();
        for old in map.keys() {
            let quoted = serde_json::to_string(old.as_str()).map_err(|e| e.to_string())?;
            let escaped = &quoted[1..quoted.len() - 1];
            if serialized.contains(&format!("{escaped}\""))
                || serialized.contains(&format!("{escaped}:"))
            {
                leftovers.push(old.to_string());
            }
        }
        if !leftovers.is_empty() {
            return Err(format!(
                "unmapped symbol references in {file}: {}",
                leftovers.join(", ")
            ));
        }
        plan.final_ids.extend(extraction_ids(extraction));
    }
    Ok(plan)
}

fn has_semantics(value: &NodeSemantics) -> bool {
    value != &NodeSemantics::default()
}

impl Plan {
    /// Reads only; no annotation is moved, deleted, or merged into another identity.
    pub(crate) fn protected_retirements(
        &self,
        store: &dyn GraphRead,
        members: &BTreeSet<String>,
    ) -> wicked_estate_core::Result<Vec<SymbolId>> {
        let mut candidates: BTreeMap<SymbolId, bool> = self
            .retired_slots
            .iter()
            .cloned()
            .map(|id| (id, false))
            .collect();
        for callable in &self.legacy_callables {
            let stem = callable
                .as_str()
                .strip_suffix("().")
                .expect("callable suffix checked");
            for ordinal in 1..=64 {
                candidates.insert(SymbolId::from(format!("{stem}(+{ordinal}).")), true);
            }
        }
        let mut protected = Vec::new();
        for (id, ordinal) in candidates {
            if self.final_ids.contains(&id) {
                continue;
            }
            let Some(node) = store.get_node(&id)? else {
                continue;
            };
            if !members.contains(&node.location.file)
                || (ordinal
                    && node.metadata.get("origin").and_then(|v| v.as_str()) != Some("codegraph"))
            {
                continue;
            }
            if store
                .node_semantics(&id)?
                .as_ref()
                .is_some_and(has_semantics)
                || !store.annotations(&id)?.is_empty()
            {
                protected.push(id);
            }
        }
        Ok(protected)
    }

    pub(crate) fn typed_handoffs(
        &self,
        store: &dyn GraphRead,
    ) -> wicked_estate_core::Result<Vec<SymbolId>> {
        let mut result = Vec::new();
        for (id, file) in &self.possible_handoffs {
            if !self.final_ids.contains(id)
                && store
                    .get_node(id)?
                    .is_some_and(|node| node.location.file == *file)
                && !store.annotations(id)?.is_empty()
            {
                result.push(id.clone());
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extracted(file: &str, source: &str) -> (String, Extraction, String) {
        let extension = file.rsplit_once('.').unwrap().1.to_ascii_lowercase();
        let cache = wicked_estate_extract::treesitter::ExtractorCache::for_extensions([&extension]);
        (
            file.into(),
            crate::base_extraction(file, &extension, source, &cache).unwrap(),
            source.into(),
        )
    }

    fn members(items: &[(String, Extraction, String)]) -> BTreeSet<String> {
        items.iter().map(|(file, _, _)| file.clone()).collect()
    }

    fn symbol(id: &str) -> SymbolId {
        SymbolId::from(id)
    }

    #[test]
    fn family_paths_use_manifest_extensions_and_keep_labels_and_dotted_stems() {
        let current: HashSet<String> = [
            "one/src/f.cjs",
            "one/src/f.JS",
            "one/src/f.ts",
            "two/src/f.js",
            "two/src/f.jsx",
            "one/src/f.js.cjs",
            "other/f.mjs",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let families = Families::new(&current, &HashSet::new(), &HashSet::new());
        assert_eq!(families.groups().len(), 2);
        assert_eq!(families.key("one/src/f.JS"), Some("one/src/f"));
        assert_eq!(families.key("one/src/f.ts"), None);
        assert_eq!(families.key("one/src/f.js.cjs"), None);
        assert_eq!(families.key("other/f.mjs"), None);
        let expanded = families.expand(&HashSet::from(["one/src/f.JS".into()]));
        assert_eq!(
            expanded,
            HashSet::from(["one/src/f.cjs".into(), "one/src/f.JS".into()])
        );
    }

    #[test]
    fn deleted_member_schedules_the_current_singleton() {
        let families = Families::new(
            &HashSet::from(["f.js".into()]),
            &HashSet::from(["f.js".into(), "f.cjs".into()]),
            &HashSet::new(),
        );
        assert_eq!(
            families.expand(&HashSet::from(["f.cjs".into()])),
            HashSet::from(["f.js".into()])
        );
        assert_eq!(families.unit("f.js"), (false, "f"));
    }

    #[test]
    fn pending_family_survivor_remains_a_unit_without_a_second_inventory_name() {
        let files = HashSet::from(["f.js".into(), "ordinary.js".into()]);
        let families = Families::new(&files, &files, &HashSet::from(["f.js".into()]));
        assert_eq!(families.key("f.js"), Some("f"));
        assert_eq!(families.key("ordinary.js"), None);
    }

    #[test]
    fn hint_only_result_keeps_its_exact_payload_and_retirement_candidates() {
        let source = "function f(x) { const unused = g(x); }\n";
        let mut items = vec![extracted("f.cjs", source), extracted("f.js", source)];
        let old = symbol("value synthetic ts-javascript . . . f/f().:local:unused:");
        assert!(!items[1].1.nodes.iter().any(|n| n.symbol == old));
        let flow = |extraction: &Extraction| {
            extraction
                .refs
                .iter()
                .find_map(|r| {
                    r.hints
                        .get("value_flow")
                        .filter(|v| v.get("result").is_some())
                })
                .unwrap()
                .clone()
        };
        let before = flow(&items[1].1);
        assert_eq!(before["result"]["symbol"], old.as_str());
        assert_eq!(before["args"][0]["name"], "x");
        assert_eq!(before["result"]["name"], "unused");
        let mut expected = before.clone();
        expected["args"][0]["symbol"] = serde_json::json!(
            "value synthetic ts-javascript-collision-v1 . . . f.js/f().:param:x:"
        );
        expected["result"]["symbol"] = serde_json::json!(
            "value synthetic ts-javascript-collision-v1 . . . f.js/f().:local:unused:"
        );
        let family = members(&items);
        let plan = rewrite(&mut items, &family).unwrap();
        assert_eq!(
            flow(&items[1].1),
            expected,
            "all other payload fields remain intact"
        );
        assert!(plan.retired_slots.contains(&old));
        assert!(plan.possible_handoffs.contains_key(&symbol(
            "value synthetic ts-javascript-collision-v1 . . . f.js/f().:local:unused:"
        )));
    }

    #[test]
    fn real_extractions_rewrite_local_bindings_and_structured_value_flow() {
        let source = "function f(x) { function local(y) { return y; } const output = local(x); return output; }\n";
        let mut items = vec![
            extracted("scope.cjs", source),
            extracted("scope.js", source),
        ];
        let old = items[1].1.clone();
        assert!(
            old.refs
                .iter()
                .any(|r| r.raw_name.starts_with("local-binding:local:"))
        );
        assert!(old.refs.iter().any(|r| {
            r.hints
                .get("value_flow")
                .and_then(|v| v.get("args"))
                .is_some()
        }));
        assert!(old.refs.iter().any(|r| {
            r.hints
                .get("value_flow")
                .and_then(|v| v.get("result"))
                .is_some()
        }));
        let family = members(&items);
        let plan = rewrite(&mut items, &family).unwrap();
        assert!(
            plan.final_ids
                .contains(&symbol("ts-javascript-collision-v1 . . . scope.js/f()."))
        );
        assert!(items[1].1.refs.iter().any(|r| r.raw_name
            == "local-binding:local:ts-javascript-collision-v1 . . . scope.js/local()."));
        let encoded = serde_json::to_string(&items[1].1).unwrap();
        assert!(!encoded.contains("ts-javascript . . . scope/f()."));
        assert!(!encoded.contains("ts-javascript . . . scope/local()."));
        assert!(
            encoded.contains(
                "value synthetic ts-javascript-collision-v1 . . . scope.js/f().:param:x:"
            )
        );
    }

    #[test]
    fn owned_slot_mapping_is_exact_and_does_not_rename_unique_nested_members() {
        let old = "ts-javascript . . . f/Foo#";
        let new = "ts-javascript-collision-v1 . . . f.js/Foo#";
        let map = BTreeMap::from([(symbol(old), symbol(new))]);
        for prefix in OWNED {
            let id = format!("{prefix}{old}:slot:x:");
            assert_eq!(
                replacement(&id, &map),
                Some(format!("{prefix}{new}:slot:x:"))
            );
        }
        assert_eq!(replacement(&format!("{old}bar()."), &map), None);
        assert_eq!(
            replacement(&format!("value synthetic {old}bar().:param:x:"), &map),
            None
        );
        for id in [
            "file . f.js:",
            "import synthetic f.js:lib:",
            "route synthetic GET:/f:",
            "topic synthetic f:",
        ] {
            assert_eq!(replacement(id, &map), None);
        }
    }

    #[test]
    fn colliding_class_keeps_a_unique_nested_method_literal() {
        let mut items = vec![
            extracted("f.cjs", "class Foo {}\n"),
            extracted("f.js", "class Foo { bar() { return 1; } }\n"),
        ];
        let method = symbol("ts-javascript . . . f/Foo#bar().");
        assert!(items[1].1.nodes.iter().any(|n| n.symbol == method));
        let family = members(&items);
        rewrite(&mut items, &family).unwrap();
        assert!(items[1].1.nodes.iter().any(|n| n.symbol == method));
        assert!(
            items[1]
                .1
                .nodes
                .iter()
                .any(|n| n.symbol == symbol("ts-javascript-collision-v1 . . . f.js/Foo#"))
        );
    }

    #[test]
    fn last_same_file_capture_wins_and_a_definition_beats_an_earlier_declaration() {
        let mut items = vec![
            extracted("f.cjs", "function f() {}\n"),
            extracted("f.js", "function f() {}\n"),
        ];
        let bare = symbol("ts-javascript . . . f/f().");
        let mut declaration = items[0]
            .1
            .nodes
            .iter()
            .find(|n| n.symbol == bare)
            .unwrap()
            .clone();
        declaration
            .metadata
            .insert("is_declaration".into(), serde_json::Value::Bool(true));
        declaration.signature = Some("last declaration capture".into());
        items[0].1.nodes.push(declaration);
        let family = members(&items);
        rewrite(&mut items, &family).unwrap();
        assert!(items[1].1.nodes.iter().any(|n| n.symbol == bare));
        let cjs = symbol("ts-javascript-collision-v1 . . . f.cjs/f().");
        let records: Vec<_> = items[0]
            .1
            .nodes
            .iter()
            .filter(|n| n.symbol == cjs)
            .collect();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].signature.as_deref(),
            Some("last declaration capture")
        );
    }

    #[test]
    fn tripwire_uses_json_escaping_and_reports_unrecognized_id_payloads() {
        for stem in ["f", "quote\"and\\slash"] {
            let mut items = vec![
                extracted(&format!("{stem}.cjs"), "function f() {}\n"),
                extracted(&format!("{stem}.js"), "function f() {}\n"),
            ];
            let old = items[1]
                .1
                .nodes
                .iter()
                .find(|n| n.kind == NodeKind::Function)
                .unwrap()
                .symbol
                .clone();
            items[1].1.nodes[0].metadata.insert(
                "unrecognized_symbol_payload".into(),
                serde_json::Value::String(format!("{old}:unmapped")),
            );
            let family = members(&items);
            let failure = rewrite(&mut items, &family)
                .err()
                .expect("leftover must hold the family");
            assert!(failure.contains(old.as_str()));
        }
    }

    #[test]
    fn unchanged_file_nodes_and_distinct_definition_ids_stay_literal() {
        let mut items = vec![
            extracted("f.cjs", "function left() {}\n"),
            extracted("f.js", "function right() {}\n"),
        ];
        let before = items.clone();
        let family = members(&items);
        rewrite(&mut items, &family).unwrap();
        assert_eq!(items, before);
    }

    #[test]
    fn every_present_semantic_field_protects_even_an_empty_string() {
        assert!(!has_semantics(&NodeSemantics::default()));
        for value in [
            NodeSemantics {
                description: Some(String::new()),
                ..Default::default()
            },
            NodeSemantics {
                requirement: Some(String::new()),
                ..Default::default()
            },
            NodeSemantics {
                requirement_validated: true,
                ..Default::default()
            },
            NodeSemantics {
                requirement_validated_by: Some(String::new()),
                ..Default::default()
            },
            NodeSemantics {
                requirement_validated_at: Some(0),
                ..Default::default()
            },
        ] {
            assert!(has_semantics(&value));
        }
    }
}
