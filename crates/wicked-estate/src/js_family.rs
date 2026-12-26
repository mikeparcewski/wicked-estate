//! Same-stem JavaScript files are planned together before any current-file write.
//! Protected existing identities stay with their proven source definition.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use wicked_estate_core::{
    Direction, Edge, EdgeKind, Extraction, GraphRead, Node, NodeKind, NodeSemantics,
    ResolutionTier, Symbol, SymbolId,
};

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
            if let Some((stem, extension)) = file.rsplit_once('.') {
                if extensions
                    .iter()
                    .any(|ext| ext.eq_ignore_ascii_case(extension))
                {
                    all.entry(stem.to_string())
                        .or_default()
                        .insert(file.clone());
                }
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
    pub(crate) unavailable_ids: HashSet<SymbolId>,
    pub(crate) recovery_messages: Vec<String>,
}

pub(crate) fn family_key(file: &str) -> Option<&str> {
    // The existing migration seed must bypass singleton normalization as well as
    // family scheduling; extraction, resolution and persistence still run normally.
    #[cfg(test)]
    if crate::js_family_migration_tests::LEGACY_MODE.with(|mode| mode.get()) {
        return None;
    }
    let (stem, extension) = file.rsplit_once('.')?;
    wicked_estate_extract::by_name("javascript")?
        .ext
        .iter()
        .any(|ext| ext.eq_ignore_ascii_case(extension))
        .then_some(stem)
}

fn legacy_ordinal(id: &str) -> bool {
    id.starts_with(LEGACY)
        && id.rsplit_once("(+").is_some_and(|(_, suffix)| {
            suffix
                .strip_suffix(").")
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|n| (1..=64).contains(&n))
        })
}

pub(crate) fn has_noncanonical_output(
    store: &dyn GraphRead,
    file: &str,
) -> wicked_estate_core::Result<bool> {
    let file_id = Symbol::file(file).id();
    for edge in store.neighbors(&file_id, Direction::Dependencies)? {
        if edge.kind == EdgeKind::Contains
            && edge.source == file_id
            && (edge.target.as_str().starts_with(COLLISION) || legacy_ordinal(edge.target.as_str()))
            && store
                .get_node(&edge.target)?
                .is_some_and(|node| node.location.file == file)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Clone)]
struct Stored {
    node: Option<Node>,
    claimed: bool,
    pending_owners: BTreeSet<String>,
}

impl Stored {
    fn owned_by(&self, file: &str) -> bool {
        self.node
            .as_ref()
            .is_some_and(|node| node.location.file == file)
            && self.pending_owners.iter().all(|owner| owner == file)
    }
}

struct Preference {
    file: String,
    canonical: SymbolId,
    capture: usize,
    id: SymbolId,
    priority: u8,
}

#[derive(Default)]
pub(crate) struct Protection {
    stored: BTreeMap<SymbolId, Stored>,
    preferences: Vec<Preference>,
    reserved: HashSet<SymbolId>,
    slot_owners: BTreeMap<SymbolId, SymbolId>,
    recovery: BTreeSet<String>,
}

fn captures(extraction: &Extraction, file: &str) -> BTreeMap<SymbolId, Vec<usize>> {
    let prefix = legacy_prefix(file);
    let mut result: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (index, node) in extraction.nodes.iter().enumerate() {
        if node.symbol.as_str().starts_with(&prefix)
            && !matches!(node.kind, NodeKind::File | NodeKind::Import)
        {
            result.entry(node.symbol.clone()).or_default().push(index);
        }
    }
    result
}

fn collision_id(id: &SymbolId, file: &str) -> SymbolId {
    let prefix = legacy_prefix(file);
    let descriptor = id
        .as_str()
        .strip_prefix(&prefix)
        .expect("native candidate prefix");
    SymbolId::from(format!("{COLLISION}{file}/{descriptor}"))
}

fn source_body<'a>(text: &'a str, node: &Node) -> Option<&'a str> {
    text.get(node.location.span.start_byte as usize..node.location.span.end_byte as usize)
}

fn occurrence<'a>(node: &Node, candidates: &[&'a Node]) -> Option<&'a Node> {
    let mut on_line: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|candidate| candidate.location.span.start_line == node.location.span.start_line)
        .collect();
    if on_line.len() > 1 {
        on_line
            .retain(|candidate| candidate.location.span.start_col == node.location.span.start_col);
    }
    if on_line.is_empty() {
        on_line.extend(candidates.iter().copied().filter(|candidate| {
            candidate.location.span.start_line <= node.location.span.end_line
                && node.location.span.start_line <= candidate.location.span.end_line
        }));
    }
    match on_line.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

fn retained_capture(
    old: &Node,
    canonical: &SymbolId,
    previous: Option<&(String, Extraction)>,
    current: &Extraction,
    text: &str,
    indices: &[usize],
) -> Option<usize> {
    let (old_text, previous) = previous?;
    let old_captures: Vec<_> = previous
        .nodes
        .iter()
        .filter(|node| node.symbol == *canonical && node.kind == old.kind && node.name == old.name)
        .collect();
    let old_capture = occurrence(old, &old_captures)?;
    if old_captures.len() == 1 && indices.len() == 1 {
        return Some(indices[0]);
    }
    let body = source_body(old_text, old_capture)?;
    let current_captures: Vec<_> = indices.iter().map(|index| &current.nodes[*index]).collect();
    let sites = |nodes: &[&Node]| {
        let mut sites: Vec<_> = nodes
            .iter()
            .map(|node| {
                let span = &node.location.span;
                (span.start_line, span.start_col, span.end_line, span.end_col)
            })
            .collect();
        sites.sort_unstable();
        sites
    };
    let mut at_site: Vec<_> = current_captures
        .iter()
        .copied()
        .filter(|node| node.location.span.start_line == old_capture.location.span.start_line)
        .collect();
    if at_site.len() > 1 {
        at_site.retain(|node| node.location.span.start_col == old_capture.location.span.start_col);
    }
    // A whole-body line shift can put a different identical occurrence at the old site.
    // Positional identity is safe only while the complete occurrence population stays put.
    if sites(&old_captures) == sites(&current_captures) {
        if let [at_site] = at_site.as_slice() {
            if source_body(text, at_site) == Some(body) {
                return indices
                    .iter()
                    .copied()
                    .find(|index| std::ptr::eq(&current.nodes[*index], *at_site));
            }
        }
    }
    // A distinct unchanged body can move. Repeated identical bodies cannot identify which
    // historical definition survived a reorder or removal, even when only one remains now.
    if old_captures
        .iter()
        .filter(|node| source_body(old_text, node) == Some(body))
        .count()
        != 1
    {
        return None;
    }
    let matching: Vec<_> = indices
        .iter()
        .copied()
        .filter(|index| source_body(text, &current.nodes[*index]) == Some(body))
        .collect();
    match matching.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

impl Protection {
    fn inspect(
        &mut self,
        store: &dyn GraphRead,
        id: &SymbolId,
        pending: &BTreeMap<SymbolId, BTreeSet<String>>,
    ) -> wicked_estate_core::Result<Stored> {
        if let Some(value) = self.stored.get(id) {
            return Ok(value.clone());
        }
        let node = store.get_node(id)?;
        let pending_owners = pending.get(id).cloned().unwrap_or_default();
        let claimed = !pending_owners.is_empty()
            || store
                .node_semantics(id)?
                .as_ref()
                .is_some_and(has_semantics)
            || !store.annotations(id)?.is_empty();
        let value = Stored {
            node,
            claimed,
            pending_owners,
        };
        self.stored.insert(id.clone(), value.clone());
        Ok(value)
    }

    pub(crate) fn read(
        store: &dyn GraphRead,
        extractions: &[(String, Extraction, String)],
        members: &BTreeSet<String>,
        pending: &[(String, SymbolId, NodeSemantics)],
        scan_legacy: bool,
    ) -> wicked_estate_core::Result<Self> {
        let mut result = Self::default();
        let mut pending_by_id: BTreeMap<SymbolId, BTreeSet<String>> = BTreeMap::new();
        for (file, id, _) in pending
            .iter()
            .filter(|(_, _, fields)| has_semantics(fields))
        {
            pending_by_id
                .entry(id.clone())
                .or_default()
                .insert(file.clone());
        }
        for (file, extraction, text) in extractions
            .iter()
            .filter(|(file, _, _)| members.contains(file))
        {
            let groups = captures(extraction, file);
            let all_ids = extraction_ids(extraction);
            let mut previous = None;
            let mut previous_read = false;
            for (canonical, indices) in groups {
                let mut aliases = vec![canonical.clone(), collision_id(&canonical, file)];
                if scan_legacy {
                    if let Some(stem) = canonical.as_str().strip_suffix("().") {
                        aliases.extend(
                            (1..=64).map(|ordinal| SymbolId::from(format!("{stem}(+{ordinal})."))),
                        );
                    }
                }
                for id in aliases {
                    let state = result.inspect(store, &id, &pending_by_id)?;
                    let direct = state.claimed && state.owned_by(file);
                    let mut owned = false;
                    if !legacy_ordinal(id.as_str()) || state.node.is_some() {
                        let map = BTreeMap::from([(canonical.clone(), id.clone())]);
                        // IDs are already ordered. Look only at this exact owner's slots;
                        // scanning every file slot per definition would be quadratic.
                        for owned_prefix in OWNED {
                            let prefix = format!("{owned_prefix}{canonical}:");
                            for before in all_ids
                                .range(SymbolId::from(prefix.as_str())..)
                                .take_while(|candidate| candidate.as_str().starts_with(&prefix))
                            {
                                let Some(mapped) = replacement(before.as_str(), &map) else {
                                    continue;
                                };
                                let slot = SymbolId::from(mapped);
                                let slot_state = result.inspect(store, &slot, &pending_by_id)?;
                                if slot_state.claimed {
                                    result.slot_owners.insert(slot.clone(), id.clone());
                                    owned |= slot_state.owned_by(file);
                                }
                            }
                        }
                    }
                    if (!direct && !owned) || (state.claimed && !state.owned_by(file)) {
                        continue;
                    }
                    // Stored source proves prior multiplicity even when graph nodes were
                    // deduplicated. Read it only once, for an actually protected candidate.
                    if !previous_read {
                        previous_read = true;
                        if let Some(source) = store.file_content(file)? {
                            let extension = file
                                .rsplit_once('.')
                                .map_or("", |(_, ext)| ext)
                                .to_ascii_lowercase();
                            let cache =
                                wicked_estate_extract::treesitter::ExtractorCache::for_extensions(
                                    [&extension],
                                );
                            if let Some(parsed) =
                                crate::base_extraction(file, &extension, &source, &cache)
                            {
                                previous = Some((source, parsed));
                            }
                        }
                    }
                    let capture = state
                        .node
                        .as_ref()
                        .filter(|node| node.location.file == *file)
                        .and_then(|old| {
                            retained_capture(
                                old,
                                &canonical,
                                previous.as_ref(),
                                extraction,
                                text,
                                &indices,
                            )
                        });
                    if let Some(capture) = capture {
                        result.preferences.push(Preference {
                            file: file.clone(),
                            canonical: canonical.clone(),
                            capture,
                            id,
                            priority: u8::from(!direct),
                        });
                    } else {
                        // Slot-only claims also reserve their ambiguous owner; otherwise a
                        // new same-file definition could inherit those slots by name alone.
                        result.reserved.insert(id.clone());
                        let kind = if legacy_ordinal(id.as_str()) {
                            "legacy"
                        } else {
                            "protected"
                        };
                        result.recovery.insert(format!(
                            "JS-ID-PRESERVATION-RECOVERY {}: ambiguous {kind} identity {id}; annotations remain on the old ID; inspect surviving definitions and reattach explicitly",
                            family_key(file).unwrap_or(file)));
                    }
                }
            }
        }
        Ok(result)
    }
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
            if let Some(suffix) = owner.strip_prefix(old.as_str()) {
                if suffix.starts_with(':') {
                    return Some(format!("{prefix}{new}{suffix}"));
                }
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
    if let Some(symbol) = value.get_mut("symbol") {
        if let Some(old) = symbol.as_str() {
            if let Some(next) = replacement(old, mappings) {
                *symbol = serde_json::Value::String(next);
            }
        }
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
        if let Some(binding) = reference.raw_name.strip_prefix("local-binding:") {
            if let Some((_, symbol)) = binding.split_once(':') {
                ids.insert(SymbolId::from(symbol));
            }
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

fn endpoint_id(value: &serde_json::Value, from: &SymbolId) -> Option<SymbolId> {
    value
        .get("symbol")
        .and_then(|value| value.as_str())
        .map(SymbolId::from)
        .or_else(|| {
            value
                .get("name")
                .and_then(|value| value.as_str())
                .map(|name| crate::value_symbol(from, "local", name))
        })
}

fn belongs_to(id: &SymbolId, owner: &SymbolId) -> bool {
    id == owner
        || OWNED.iter().any(|prefix| {
            id.as_str()
                .strip_prefix(prefix)
                .and_then(|id| id.strip_prefix(owner.as_str()))
                .is_some_and(|suffix| suffix.starts_with(':'))
        })
}

fn omit_blocked(
    extraction: &mut Extraction,
    blocked: &HashSet<SymbolId>,
    roots: &BTreeSet<SymbolId>,
) {
    let is_blocked =
        |id: &SymbolId| blocked.contains(id) || roots.iter().any(|root| belongs_to(id, root));
    extraction.nodes.retain(|node| !is_blocked(&node.symbol));
    extraction
        .local_edges
        .retain(|edge| !is_blocked(&edge.source) && !is_blocked(&edge.target));
    extraction.refs.retain(|reference| {
        !is_blocked(&reference.from)
            && !reference
                .raw_name
                .strip_prefix("local-binding:")
                .and_then(|binding| binding.split_once(':'))
                .is_some_and(|(_, id)| is_blocked(&SymbolId::from(id)))
    });
    for reference in &mut extraction.refs {
        if let Some(flow) = reference.hints.get_mut("value_flow") {
            if let Some(args) = flow.get_mut("args").and_then(|value| value.as_array_mut()) {
                args.retain(|arg| {
                    endpoint_id(arg, &reference.from).is_none_or(|id| !is_blocked(&id))
                });
            }
            if flow
                .get("result")
                .and_then(|value| endpoint_id(value, &reference.from))
                .is_some_and(|id| is_blocked(&id))
            {
                if let Some(flow) = flow.as_object_mut() {
                    flow.remove("result");
                }
            }
        }
    }
}

/// Every member participated successfully before planning. Unknown identity locations still fail loudly.
pub(crate) fn rewrite(
    extractions: &mut [(String, Extraction, String)],
    members: &BTreeSet<String>,
    protection: &Protection,
) -> Result<Plan, String> {
    let mut selected: BTreeMap<(String, SymbolId, usize), SymbolId> = BTreeMap::new();
    let mut assigned = HashSet::new();
    let mut preferences: Vec<_> = protection.preferences.iter().collect();
    preferences.sort_by(|a, b| {
        (a.priority, &a.id, &a.file, &a.canonical, a.capture).cmp(&(
            b.priority,
            &b.id,
            &b.file,
            &b.canonical,
            b.capture,
        ))
    });
    for preference in preferences {
        let key = (
            preference.file.clone(),
            preference.canonical.clone(),
            preference.capture,
        );
        if !selected.contains_key(&key) && assigned.insert(preference.id.clone()) {
            selected.insert(key, preference.id.clone());
        }
    }
    let mut candidates: BTreeMap<SymbolId, BTreeMap<String, (bool, usize)>> = BTreeMap::new();
    for (file, extraction, _) in extractions
        .iter()
        .filter(|(file, _, _)| members.contains(file))
    {
        for (id, indices) in captures(extraction, file) {
            let last = *indices.last().expect("capture group is nonempty");
            candidates.entry(id).or_default().insert(
                file.clone(),
                (extraction.nodes[last].is_declaration(), last),
            );
        }
    }
    let claimed = |id: &SymbolId| {
        protection.reserved.contains(id)
            || protection.stored.get(id).is_some_and(|state| state.claimed)
    };
    let mut omitted: BTreeMap<String, BTreeSet<SymbolId>> = BTreeMap::new();
    let mut recovery = protection.recovery.clone();
    for (canonical, files) in &candidates {
        let representative = files
            .iter()
            .filter(|(file, (_, index))| {
                !selected.contains_key(&((*file).clone(), canonical.clone(), *index))
            })
            .min_by_key(|(file, (declaration, _))| (*declaration, *file))
            .map(|(file, _)| file);
        for (file, (_, index)) in files {
            let key = (file.clone(), canonical.clone(), *index);
            if selected.contains_key(&key) {
                continue;
            }
            let collision = collision_id(canonical, file);
            // The collision ID embeds this file: its orphan claim may reattach when the
            // same definition returns. Bare IDs remain reserved across file owners.
            let orphan_collision = !protection.reserved.contains(&collision)
                && protection.stored.get(&collision).is_some_and(|state| {
                    state.claimed
                        && state.node.is_none()
                        && state.pending_owners.iter().all(|owner| owner == file)
                });
            let next = if representative == Some(file)
                && !assigned.contains(canonical)
                && !claimed(canonical)
            {
                Some(canonical.clone())
            } else if !assigned.contains(&collision) && (!claimed(&collision) || orphan_collision) {
                Some(collision)
            } else {
                None
            };
            if let Some(next) = next {
                assigned.insert(next.clone());
                selected.insert(key, next);
            } else {
                omitted
                    .entry(file.clone())
                    .or_default()
                    .insert(canonical.clone());
                recovery.insert(format!("JS-ID-PRESERVATION-RECOVERY {}: no unclaimed identity for {canonical} in {file}; protected IDs: {canonical}, {}; annotations remain on their old IDs; save the annotation rows, use GraphWrite::delete_annotations to release the chosen typed key, re-index with --force, then explicitly reattach the saved rows", family_key(file).unwrap_or(file), collision_id(canonical, file)));
            }
        }
    }
    let mut plan = Plan {
        unavailable_ids: protection.reserved.clone(),
        ..Plan::default()
    };
    let mut authorized = HashSet::new();
    for (file, extraction, _) in extractions
        .iter_mut()
        .filter(|(file, _, _)| members.contains(file))
    {
        let groups = captures(extraction, file);
        let mut map = BTreeMap::new();
        let mut extras = Vec::new();
        let mut keep = HashSet::new();
        for (canonical, indices) in &groups {
            let last = *indices.last().expect("capture group is nonempty");
            for index in indices {
                if let Some(id) = selected.get(&(file.clone(), canonical.clone(), *index)) {
                    authorized.insert(id.clone());
                    if *index == last {
                        keep.insert(*index);
                        if id != canonical {
                            map.insert(canonical.clone(), id.clone());
                        }
                    } else {
                        let mut node = extraction.nodes[*index].clone();
                        node.symbol = id.clone();
                        extras.push(node);
                    }
                }
            }
        }
        let all_capture_indices: HashSet<_> = groups.values().flatten().copied().collect();
        let mut index = 0;
        extraction.nodes.retain(|_| {
            let retain = !all_capture_indices.contains(&index) || keep.contains(&index);
            index += 1;
            retain
        });
        let roots = omitted.get(file).cloned().unwrap_or_default();
        for root in &roots {
            plan.unavailable_ids.insert(root.clone());
            let mut aliases = vec![collision_id(root, file)];
            if let Some(stem) = root.as_str().strip_suffix("().") {
                // Otherwise the existing codegraph allocator could resurrect an omitted
                // native definition under a fresh ordinal instead of honoring recovery.
                aliases.extend((1..=64).map(|n| SymbolId::from(format!("{stem}(+{n})."))));
            }
            for id in extraction_ids(extraction)
                .into_iter()
                .filter(|id| belongs_to(id, root))
            {
                plan.unavailable_ids.insert(id.clone());
                for alias in &aliases {
                    if let Some(mapped) = replacement(
                        id.as_str(),
                        &BTreeMap::from([(root.clone(), alias.clone())]),
                    ) {
                        plan.unavailable_ids.insert(SymbolId::from(mapped));
                    }
                }
            }
            plan.unavailable_ids.extend(aliases);
        }
        omit_blocked(extraction, &HashSet::new(), &roots);
        for node in &mut extraction.nodes {
            rewrite_id(&mut node.symbol, &map);
        }
        for edge in &mut extraction.local_edges {
            rewrite_id(&mut edge.source, &map);
            rewrite_id(&mut edge.target, &map);
        }
        for reference in &mut extraction.refs {
            rewrite_id(&mut reference.from, &map);
            if let Some(binding) = reference.raw_name.strip_prefix("local-binding:") {
                if let Some((name, symbol)) = binding.split_once(':') {
                    if let Some(next) = replacement(symbol, &map) {
                        reference.raw_name = format!("local-binding:{name}:{next}");
                    }
                }
            }
            if let Some(flow) = reference.hints.get_mut("value_flow") {
                if let Some(args) = flow.get_mut("args").and_then(|args| args.as_array_mut()) {
                    for arg in args {
                        rewrite_value(arg, &map);
                    }
                }
                if let Some(result) = flow.get_mut("result") {
                    rewrite_value(result, &map);
                }
            }
        }
        let mut blocked = HashSet::new();
        for id in extraction_ids(extraction) {
            if OWNED.iter().any(|prefix| id.as_str().starts_with(prefix)) {
                if let Some(state) = protection.stored.get(&id).filter(|state| state.claimed) {
                    if state.owned_by(file) {
                        authorized.insert(id);
                    } else {
                        blocked.insert(id);
                    }
                }
            }
        }
        omit_blocked(extraction, &blocked, &BTreeSet::new());
        let serialized = serde_json::to_string(&*extraction).map_err(|e| e.to_string())?;
        let mut leftovers = Vec::new();
        for old in map.keys().chain(&roots) {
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
        for node in extras {
            extraction.local_edges.push(
                Edge::new(
                    Symbol::file(file.as_str()).id(),
                    node.symbol.clone(),
                    EdgeKind::Contains,
                    ResolutionTier::Parsed,
                    "tree-sitter",
                )
                .with_location(node.location.clone()),
            );
            extraction.nodes.push(node);
        }
        plan.final_ids.extend(extraction_ids(extraction));
    }
    for (id, state) in &protection.stored {
        if state.claimed && !authorized.contains(id) {
            plan.unavailable_ids.insert(id.clone());
            if let Some(owner) = protection.slot_owners.get(id) {
                let file = state
                    .node
                    .as_ref()
                    .map(|node| node.location.file.as_str())
                    .or_else(|| members.first().map(String::as_str))
                    .unwrap_or("");
                recovery.insert(format!("JS-ID-PRESERVATION-RECOVERY {}: protected slot {id} conflicts with protected owner {owner}; annotations remain on the old ID; inspect surviving definitions and reattach explicitly", family_key(file).unwrap_or(file)));
            }
        }
    }
    plan.unavailable_ids.retain(|id| !authorized.contains(id));
    plan.recovery_messages = recovery.into_iter().collect();
    Ok(plan)
}

fn has_semantics(value: &NodeSemantics) -> bool {
    value != &NodeSemantics::default()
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
    fn hint_only_result_keeps_its_exact_payload_and_rewritten_identity() {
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
        let plan = rewrite(&mut items, &family, &Protection::default()).unwrap();
        assert_eq!(
            flow(&items[1].1),
            expected,
            "all other payload fields remain intact"
        );
        assert!(plan.final_ids.contains(&symbol(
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
        let plan = rewrite(&mut items, &family, &Protection::default()).unwrap();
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
        rewrite(&mut items, &family, &Protection::default()).unwrap();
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
        rewrite(&mut items, &family, &Protection::default()).unwrap();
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
            let failure = rewrite(&mut items, &family, &Protection::default())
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
        rewrite(&mut items, &family, &Protection::default()).unwrap();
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
