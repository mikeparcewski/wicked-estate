//! `wicked-estate-resolve` — `Resolver` implementations and the on-demand LSP tier (W3.3).
//!
//! [`NameResolver`] is the Tier-2 import-map-style resolver: it binds an unresolved call/import
//! reference to a project symbol by **name**, emitting an edge only when the name resolves
//! **uniquely**. Ambiguous names are left for the precise tiers (SCIP/TSG/LSP — W2.2/W3.2/W3.3),
//! which is the honest "cheap-broad over precise-narrow" layering from the design notes.
//!
//! [`ScopedNameResolver`] improves precision when multiple same-name candidates exist: it
//! prefers the candidate in the **same file** as the reference, then the same directory
//! (approximating module scope). The disambiguation reason is recorded in the edge metadata.
//!
//! [`ImportMapResolver`] uses the per-file import map recorded in `UnresolvedRef.hints["imports"]`
//! by `wicked-estate-extract` to bind a call to the specific file the symbol was imported from, cutting through
//! same-name ambiguity without requiring a precise-tier tool. Confidence 0.63, `via=import-map`.
//!
//! [`resolve_all_with_coverage`] runs multiple resolvers, deduplicates edges by
//! `(source, target, kind)` keeping the highest-confidence edge, and returns the per-reference
//! unresolved set (`docs/ENGINE-CONTRACT.md` §2.1).
//!
//! [`lsp`] is the on-demand LSP tier: a minimal JSON-RPC stdio client that drives installed
//! language servers (`typescript-language-server`, `rust-analyzer`, `pyright-langserver`) for
//! precise single-symbol queries (definition / references / hover). ON DEMAND only.

// (estate#333, wicked-core#957) A diagnostic line never kills the thread that writes it. std's
// `eprintln!` PANICS when the write fails, and a Node host (wicked-crew loading wicked-core through
// its napi addon, which links this crate) hands the process a stderr that is a non-blocking pipe:
// when the reader lags, the write fails with EAGAIN and the thread dies with no trace. This
// crate-wide shadow (textual scope: every module declared below) writes the same line and drops it
// when stderr refuses it. Unit tests keep std's macro, whose output the test harness captures.
#[cfg(not(test))]
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

pub mod link;
pub mod lsp;

pub mod estate;
pub use estate::estate_edges;

pub mod relative_import;
pub use relative_import::RelativeImportResolver;

pub mod mainframe;
pub use mainframe::DynamicCallResolver;

pub mod apexlang;
pub use apexlang::ApexlangRefResolver;

pub mod scip;
pub use scip::{ScipEvidence, scip_evidence};

use wicked_estate_core::{
    Edge, EdgeKind, Node, NodeKind, ResolutionTier, Resolver, Result, SymbolIndex, UnresolvedRef,
};

/// Resolve references to unique same-name project symbols. Confidence comes from the tier
/// (`ImportMap` = 0.6). Self-edges and names spanning multiple overload families are skipped.
#[derive(Debug, Default, Clone, Copy)]
pub struct NameResolver;

impl Resolver for NameResolver {
    fn id(&self) -> &str {
        "name-resolver"
    }

    fn tier(&self) -> ResolutionTier {
        ResolutionTier::ImportMap
    }

    fn resolve(&self, refs: &[UnresolvedRef], index: &dyn SymbolIndex) -> Result<Vec<Edge>> {
        let mut out = Vec::new();
        for r in refs {
            if routed_elsewhere(r, index) {
                continue;
            }
            let mut candidates = index.by_name(&r.raw_name);
            // Kind admissibility (D1) runs PRE-uniqueness — deliberately recall-widening:
            // dropping a deny-listed homonym (e.g. an html type_alias) can make a legitimate
            // same-family callable unique. Every edge this mints is measured (Q4b).
            candidates.retain(|n| admissible_target(&r.kind, n) && visible_by_name(&r.kind, n));
            // Overloads of one logical definition are one name candidate (#377).
            if !one_overload_family(candidates.iter()) {
                continue;
            }
            let overloads = candidates.len();
            for candidate in &candidates {
                if candidate.symbol != r.from {
                    // Family guard (D5) runs POST-uniqueness on each member.
                    if !family_compatible(index, from_family(index, &r.from).as_deref(), candidate)
                    {
                        continue;
                    }
                    let mut edge = Edge::new(
                        r.from.clone(),
                        candidate.symbol.clone(),
                        r.kind.clone(),
                        self.tier(),
                        self.id(),
                    )
                    .with_location(r.location.clone());
                    record_overloads(&mut edge, overloads);
                    out.push(edge);
                }
            }
        }
        Ok(out)
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// Normalize only a trailing SCIP ordinal method disambiguator (#377).
fn overload_identity(symbol: &wicked_estate_core::SymbolId) -> std::borrow::Cow<'_, str> {
    let text = symbol.0.as_str();
    if let Some((base, ordinal)) = text.strip_suffix(").").and_then(|s| s.rsplit_once("(+")) {
        if !ordinal.is_empty() && ordinal.bytes().all(|b| b.is_ascii_digit()) {
            return std::borrow::Cow::Owned(format!("{base}()."));
        }
    }
    std::borrow::Cow::Borrowed(text)
}

fn one_overload_family<'a>(
    mut candidates: impl Iterator<Item = &'a wicked_estate_core::Node>,
) -> bool {
    let Some(first) = candidates.next() else {
        return false;
    };
    let identity = overload_identity(&first.symbol);
    candidates.all(|candidate| overload_identity(&candidate.symbol) == identity)
}

fn record_overloads(edge: &mut Edge, count: usize) {
    if count > 1 {
        edge.metadata
            .insert("overloads".into(), serde_json::json!(count));
    }
}

/// Refs whose `raw_name` is a reserved encoding owned by a dedicated resolver (APEXlang
/// `apexlang-ref:` / `apexlang-in:`). The name tiers skip them outright: an encoded name is not a
/// written name, and a quoted APEXlang id can spell anything, so "no node is named that" is not
/// isolation.
///
/// A COBOL ref tagged with its role (wicked-estate#545) is skipped too: only `ScopedNameResolver`
/// binds it, by role ([`cobol_targets`]).
///
/// A `local-binding:` ref (wicked-estate#486) is skipped too: a local's name is not a global
/// name. `ScopedNameResolver` binds its `<symbol>` form through [`bind_local`] before this check.
/// An `import-alias:` ref likewise belongs only to `ImportMapResolver`, within its hinted module.
/// A recognized explicit relative import belongs to `ImportMapResolver`. It hands the ref to
/// the name tiers only when the named file exists but yields no single definition. A missing
/// or root-escaping target cannot be satisfied by a homonym elsewhere (#711).
/// A `codegraph:` ref is one codegraph left unresolved in a file it owns; nothing here binds it.
fn routed_elsewhere(r: &UnresolvedRef, index: &dyn SymbolIndex) -> bool {
    use wicked_estate_core::refs::apexlang_ref::{CONTAINER_PREFIX, PREFIX};
    use wicked_estate_core::refs::{
        CODEGRAPH_REF_PREFIX, IMPORT_ALIAS_PREFIX, LOCAL_BINDING_PREFIX,
    };
    r.raw_name.starts_with(PREFIX)
        || r.raw_name.starts_with(CONTAINER_PREFIX)
        || r.raw_name.starts_with(LOCAL_BINDING_PREFIX)
        || r.raw_name.starts_with(IMPORT_ALIAS_PREFIX)
        || r.raw_name.starts_with(CODEGRAPH_REF_PREFIX)
        || cobol_role(r).is_some()
        || import_call(r)
            .is_some_and(|(_, _, module)| explicit_relative_conventions(r, index, module).is_some())
}

/// The target of a `local-binding:<name>:<symbol>` ref: exactly that symbol, the definition the
/// local binding names in the calling file (wicked-estate#486). `None` for any other ref, for the
/// symbol-less form (a parameter, a prop: never bound), for a self-reference and for an
/// inadmissible target.
fn bind_local(r: &UnresolvedRef, index: &dyn SymbolIndex) -> Option<wicked_estate_core::Node> {
    let rest = r
        .raw_name
        .strip_prefix(wicked_estate_core::refs::LOCAL_BINDING_PREFIX)?;
    let (_, symbol) = rest.split_once(':')?;
    let target = index.get(&wicked_estate_core::SymbolId(symbol.to_string()))?;
    (target.symbol != r.from && admissible_target(&r.kind, &target)).then_some(target)
}

/// A nested JS definition is reachable only through its local binding (wicked-estate#495): the
/// extractor's scope walk runs for calls, so a call that names one by name is out of its scope.
/// Other ref kinds (a local class's `extends Local`) are not walked and keep name resolution.
fn visible_by_name(kind: &EdgeKind, cand: &wicked_estate_core::Node) -> bool {
    !matches!(kind, EdgeKind::Calls)
        || cand.metadata.get("js_scope").and_then(|v| v.as_str()) != Some("local")
}

/// Parent directory of a file path, or `""` when the path has no separator (a root-level file).
///
/// Root-level files share the empty directory, so `ScopedNameResolver`'s same-dir tier ranks two
/// root-level files as same-dir, and `ImportMapResolver`'s relative-path resolution binds a
/// root-level `./x` import (`file_matches_module` special-cases `ref_dir.is_empty()`).
fn dir_of(file: &str) -> &str {
    // Works for both Unix (`/`) and Windows (`\`) paths in repo-relative strings.
    if let Some(pos) = file.rfind(['/', '\\']) {
        &file[..pos]
    } else {
        ""
    }
}

/// Whether a node kind is a method or function (used for bare method-name matching).
fn is_callable(kind: &NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Function | NodeKind::Method | NodeKind::Constructor
    )
}

/// Target-kind admissibility (the D1 deny-list — shared by every name-based resolver).
///
/// - [`NodeKind::Import`] nodes are never edge targets, for ANY ref kind: an import node is a
///   *reference site*, not a definition (a TS `res.json()` call must not bind to a Python
///   `import json` node).
/// - For [`EdgeKind::Calls`] refs, kinds that are definitively not call targets are rejected:
///   type-level declarations (`Interface`/`Trait`/`TypeAlias`/`Enum`), value slots
///   (`Field`/`Parameter`), containers (`File`/`Namespace`) and rules-engine entities (those
///   bind through `RulesBridgeResolver`, not by name).
/// - Kept for Calls: `Function`/`Method`/`Constructor`, `Class`/`Struct` (a `new X()`
///   construction site is captured as `@call.function` by design), `Module` (JCL/HLASM/COBOL
///   program calls target `Module` nodes — pinned by `tests/cross_language_estate.rs`),
///   `Constant`/`Variable` (function-valued bindings: `const f = () => …`, `vi.fn()`),
///   `Macro`, `Synthetic`, and `Other(_)`.
/// - **Synthetic value-flow slots** ([`wicked_estate_core::VALUE_ROLE_METADATA_KEY`]) are never
///   edge targets, for ANY ref kind: they are value *slots* inside a callable (a local, a
///   parameter, a return value), named with the bare source identifier and minted with ordinary
///   kinds (a local is a `Variable`, which Calls deliberately keeps for `const f = () => …`).
///   Admitting them let a local named `map` absorb 519 `Calls` edges and become the top-ranked
///   symbol of a real repo (wicked-estate#207 review, C1). They are reached by exact
///   [`wicked_estate_core::SymbolId`] only, never by name.
fn admissible_target(ref_kind: &EdgeKind, cand: &wicked_estate_core::Node) -> bool {
    if !wicked_estate_core::is_structural_symbol(cand) {
        return false;
    }
    let cand_kind = &cand.kind;
    if matches!(cand_kind, NodeKind::Import) {
        return false;
    }
    // Shared-id DATA nodes of the mainframe extractors are never the target of a name-bound call
    // or data use: a COBOL data reference names a Field, not the copybook, table or map that
    // happens to share its spelling (`01 CUSTOMER.` inside `CUSTOMER.cpy` is a common layout).
    if matches!(ref_kind, EdgeKind::Calls | EdgeKind::References) {
        if let NodeKind::Other(tag) = cand_kind {
            if NOT_NAME_TARGET_TAGS.contains(&tag.as_str()) {
                return false;
            }
        }
    }
    if *ref_kind != EdgeKind::Calls {
        return true;
    }
    !matches!(
        cand_kind,
        NodeKind::Interface
            | NodeKind::Trait
            | NodeKind::TypeAlias
            | NodeKind::Enum
            | NodeKind::Field
            | NodeKind::Parameter
            | NodeKind::File
            | NodeKind::Namespace
            | NodeKind::Rule
            | NodeKind::RuleSet
            | NodeKind::Condition
            | NodeKind::Action
            | NodeKind::Fact
    )
}

/// `NodeKind::Other` tags that are data or JCL procedures, never the target of a name-bound
/// `Calls` or `References` ref (see [`admissible_target`]). JCL `EXEC proc` links to its PROC by a
/// shared id, so `EXEC PGM=X` can never bind a PROC named X.
const NOT_NAME_TARGET_TAGS: &[&str] = &[
    "jcl_proc",
    "copybook",
    "db2_table",
    "cics_map",
    "bms_map",
    "bms_mapset",
    "dd_binding",
    "dataset",
];

/// Language family of the ref's source node, when both the node and a manifest family exist.
fn from_family(index: &dyn SymbolIndex, from: &wicked_estate_core::SymbolId) -> Option<String> {
    index
        .get(from)
        .and_then(|n| index.language_family(n.language.as_str()))
}

/// Cross-family guard (D5): block a candidate only when BOTH ends carry a **known** family and
/// the families differ. The family table is data: every `languages.toml` row (json included —
/// admissibility F-A) plus the IaC logical languages (kubernetes/cloudformation, own-name
/// families via `wicked-estate-extract`'s `LOGICAL_LANGUAGES`). Unknown/absent family
/// (mainframe langs registered outside the manifest, `synthetic`/`tfstate` tags) or a missing
/// from-node ⇒ allow — a strict guard would kill the shipped JCL/HLASM→COBOL joins.
fn family_compatible(
    index: &dyn SymbolIndex,
    from_family: Option<&str>,
    cand: &wicked_estate_core::Node,
) -> bool {
    match (from_family, index.language_family(cand.language.as_str())) {
        (Some(f), Some(c)) => f == c,
        _ => true,
    }
}

// ── ScopedNameResolver ───────────────────────────────────────────────────────

/// A scope-aware resolver that improves on [`NameResolver`] when multiple same-name candidates
/// exist.
///
/// **Resolution priority** (within the `ImportMap` tier):
/// 1. Candidate in the **same file** as the reference → `confidence 0.65`,
///    metadata `{"scope":"same-file"}`.
/// 2. Candidate in the **same directory** (same module / namespace approximation) →
///    `confidence 0.62`, metadata `{"scope":"same-dir"}`.
/// 3. Unique cross-file candidate → `confidence 0.60` (standard ImportMap, no metadata).
/// 4. Multiple equally-ranked overload families → skip; left for precise tiers.
///
/// All overloads of the winning definition bind, with `overloads` recording the member count.
///
/// For method-style references the candidate pool is additionally filtered to callable nodes
/// (Function / Method / Constructor) before the scope ranking is applied.
///
/// Self-edges are never emitted.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScopedNameResolver;

/// Whether a scoped binding is unaffected by candidates added or removed in these files.
/// Other resolver tiers must be re-evaluated whenever their name's candidate set changes.
pub fn scoped_binding_survives(
    edge: &Edge,
    owner_file: &str,
    changed_candidate_files: &[&str],
) -> bool {
    if edge.resolved_by != ScopedNameResolver.id() {
        return false;
    }
    match edge.metadata.get("scope").and_then(|value| value.as_str()) {
        Some("same-file" | "local-binding") => !changed_candidate_files.contains(&owner_file),
        Some("same-dir") => changed_candidate_files
            .iter()
            .all(|file| dir_of(file) != dir_of(owner_file)),
        _ => false,
    }
}

/// Scope tier assigned to a candidate during disambiguation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ScopeTier {
    CrossFile = 0,
    SameDir = 1,
    SameFile = 2,
}

impl ScopeTier {
    fn confidence(self) -> f32 {
        match self {
            ScopeTier::SameFile => 0.65,
            ScopeTier::SameDir => 0.62,
            ScopeTier::CrossFile => 0.60,
        }
    }

    fn label(self) -> Option<&'static str> {
        match self {
            ScopeTier::SameFile => Some("same-file"),
            ScopeTier::SameDir => Some("same-dir"),
            ScopeTier::CrossFile => None,
        }
    }
}

impl Resolver for ScopedNameResolver {
    fn id(&self) -> &str {
        "scoped-name-resolver"
    }

    fn tier(&self) -> ResolutionTier {
        ResolutionTier::ImportMap
    }

    fn resolve(&self, refs: &[UnresolvedRef], index: &dyn SymbolIndex) -> Result<Vec<Edge>> {
        let mut out = Vec::new();

        for r in refs {
            // A local binding that names a definition of the calling file binds exactly that
            // definition, at the same-file confidence (#486).
            if let Some(target) = bind_local(r, index) {
                let mut edge = Edge::new(
                    r.from.clone(),
                    target.symbol.clone(),
                    r.kind.clone(),
                    self.tier(),
                    self.id(),
                )
                .with_location(r.location.clone());
                edge.confidence =
                    wicked_estate_core::Confidence::new(ScopeTier::SameFile.confidence());
                edge.metadata.insert(
                    "scope".to_string(),
                    serde_json::Value::String("local-binding".to_string()),
                );
                out.push(edge);
                continue;
            }
            if let Some(role) = cobol_role(r) {
                if let Some((winners, tier)) = cobol_targets(r, role, index) {
                    let overloads = winners.len();
                    for winner in winners {
                        let mut edge = Edge::new(
                            r.from.clone(),
                            winner.symbol.clone(),
                            r.kind.clone(),
                            self.tier(),
                            self.id(),
                        )
                        .with_location(r.location.clone());
                        edge.confidence = wicked_estate_core::Confidence::new(tier.confidence());
                        if let Some(label) = tier.label() {
                            edge.metadata.insert(
                                "scope".to_string(),
                                serde_json::Value::String(label.to_string()),
                            );
                        }
                        record_overloads(&mut edge, overloads);
                        out.push(edge);
                    }
                }
                continue;
            }
            if routed_elsewhere(r, index) {
                continue;
            }
            let mut candidates = index.by_name(&r.raw_name);

            // Kind admissibility (D1): Import nodes are never targets, for any ref kind.
            candidates.retain(|n| admissible_target(&r.kind, n) && visible_by_name(&r.kind, n));

            // For method-like edge kinds, narrow the pool to callable nodes.
            if matches!(r.kind, EdgeKind::Calls) {
                candidates.retain(|n| is_callable(&n.kind));
            }

            // Remove self-candidates immediately.
            candidates.retain(|n| n.symbol != r.from);

            if candidates.is_empty() {
                continue;
            }

            // Cross-family guard (D5), PRE-ranking — recall-widening within scope tiers by
            // design: a same-family candidate in a scope tier is exactly what this resolver
            // exists to bind, so dropping a cross-family homonym can flip tie→park into a
            // unique winner. Measured by Q4b; pinned by
            // scoped_family_retain_unshadows_same_family_homonym.
            let from_fam = from_family(index, &r.from);
            candidates.retain(|n| family_compatible(index, from_fam.as_deref(), n));

            if candidates.is_empty() {
                continue;
            }

            // Score every candidate by scope tier.
            let ref_file = r.location.file.as_str();
            let ref_dir = dir_of(ref_file);

            let scored: Vec<(ScopeTier, &wicked_estate_core::Node)> = candidates
                .iter()
                .map(|n| {
                    let cand_file = n.location.file.as_str();
                    let tier = if cand_file == ref_file {
                        ScopeTier::SameFile
                    } else if dir_of(cand_file) == ref_dir {
                        ScopeTier::SameDir
                    } else {
                        ScopeTier::CrossFile
                    };
                    (tier, n)
                })
                .collect();

            // Find the best (highest) scope tier among candidates.
            let best_tier = scored
                .iter()
                .map(|(t, _)| *t)
                .max()
                .expect("scored is non-empty");

            // Collect all candidates at the best tier.
            let best: Vec<&wicked_estate_core::Node> = scored
                .iter()
                .filter(|(t, _)| *t == best_tier)
                .map(|(_, n)| *n)
                .collect();

            // Distinct overload ids at the winning tier belong to one definition (#377).
            if !one_overload_family(best.iter().copied()) {
                continue;
            }

            let confidence = wicked_estate_core::Confidence::new(best_tier.confidence());
            let overloads = best.len();
            for winner in best {
                let mut edge = Edge::new(
                    r.from.clone(),
                    winner.symbol.clone(),
                    r.kind.clone(),
                    self.tier(),
                    self.id(),
                )
                .with_location(r.location.clone());

                // Override the tier-default confidence with the scope-adjusted value.
                edge.confidence = confidence;

                // Record the disambiguation reason in edge metadata.
                if let Some(label) = best_tier.label() {
                    edge.metadata.insert(
                        "scope".to_string(),
                        serde_json::Value::String(label.to_string()),
                    );
                }
                record_overloads(&mut edge, overloads);
                out.push(edge);
            }
        }

        Ok(out)
    }
}

// ── COBOL refs by role (wicked-estate#545) ───────────────────────────────────

/// Where a role-tagged COBOL ref found its target; the scoped tiers' confidences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CobolTier {
    /// In the ref's own file (the program's own storage or paragraphs).
    SameFile,
    /// In a copybook the ref's program COPYs.
    Copied,
    /// In another copybook (a copybook COPYd by a copybook), or a program anywhere.
    Elsewhere,
}

impl CobolTier {
    fn confidence(self) -> f32 {
        match self {
            CobolTier::SameFile => ScopeTier::SameFile.confidence(),
            CobolTier::Copied => ScopeTier::SameDir.confidence(),
            CobolTier::Elsewhere => ScopeTier::CrossFile.confidence(),
        }
    }

    fn label(self) -> Option<&'static str> {
        match self {
            CobolTier::SameFile => ScopeTier::SameFile.label(),
            CobolTier::Copied => Some("copybook"),
            CobolTier::Elsewhere => None,
        }
    }
}

/// The role the COBOL extractor tagged a ref with ([`wicked_estate_core::refs::cobol_ref`]).
fn cobol_role(r: &UnresolvedRef) -> Option<&str> {
    r.hints
        .get(wicked_estate_core::refs::cobol_ref::ROLE)
        .and_then(|v| v.as_str())
}

fn string_list(v: Option<&serde_json::Value>) -> Option<Vec<String>> {
    Some(
        v?.as_array()?
            .iter()
            .filter_map(|s| s.as_str().map(str::to_string))
            .collect(),
    )
}

fn meta_str<'a>(n: &'a wicked_estate_core::Node, key: &str) -> Option<&'a str> {
    n.metadata.get(key).and_then(|v| v.as_str())
}

/// How data item `n` meets a data use's `OF`/`IN` qualifiers (innermost first): `Some(true)` when
/// each names one of its groups, in order; `Some(false)` when only an item of a copybook fragment
/// (`cobol_open`) can meet them, through the groups of the program that COPYs it; `None` when it
/// cannot. An item indexed before groups were recorded carries none and is not ruled out.
fn qualifier_match(n: &wicked_estate_core::Node, qualifiers: &[String]) -> Option<bool> {
    use wicked_estate_core::refs::cobol_ref::{OPEN, PARENTS};
    let Some(parents) = string_list(n.metadata.get(PARENTS)) else {
        return Some(true);
    };
    let mut groups = parents.iter();
    if qualifiers.iter().all(|q| groups.any(|g| g == q)) {
        return Some(true);
    }
    (n.metadata.get(OPEN).and_then(|v| v.as_bool()) == Some(true)).then_some(false)
}

/// The targets of a role-tagged COBOL ref, or `None` (it parks) when there is none or the best
/// tier holds more than one definition.
///
/// - **data** binds a COBOL data item (`Field`) that meets its `OF`/`IN` qualifiers: first one
///   of its own program (or of a program that contains it), else one in a copybook its program
///   COPYs, else one in any other copybook; within that tier, items whose own groups meet the
///   qualifiers beat copybook fragments that only might. Another program's storage is a candidate only for a ref written in a
///   copybook, and a paragraph of the same spelling never is.
/// - **label** binds a COBOL paragraph or section, by the same tiers.
/// - **program** binds the unique program `Module` (COBOL, HLASM, PL/I, C, C++), never a
///   paragraph: two programs of that name are ambiguous, even when one of them is the caller's.
///
/// Ownership comes from the extractor: items and paragraphs carry `cobol_program` or
/// `cobol_copybook`, refs carry `cobol_programs` or `cobol_copybook` and `cobol_copies`.
fn cobol_targets(
    r: &UnresolvedRef,
    role: &str,
    index: &dyn SymbolIndex,
) -> Option<(Vec<wicked_estate_core::Node>, CobolTier)> {
    use wicked_estate_core::refs::cobol_ref::{
        COPIES, COPYBOOK, DATA, LABEL, OWNER_PROGRAM, PROGRAM, PROGRAMS, QUALIFIERS,
    };
    let cobol = |n: &wicked_estate_core::Node, kind: NodeKind| {
        n.kind == kind && n.language.as_str() == "cobol"
    };
    let mut candidates: Vec<_> = index
        .by_name(&r.raw_name)
        .into_iter()
        .filter(wicked_estate_core::is_structural_symbol)
        .filter(|n| match role {
            DATA => cobol(n, NodeKind::Field),
            LABEL => cobol(n, NodeKind::Function),
            PROGRAM => {
                n.kind == NodeKind::Module
                    && mainframe::PROGRAM_LANGUAGES.contains(&n.language.as_str())
            }
            _ => false,
        })
        .collect();
    if role == PROGRAM {
        // A call starts from the paragraph that makes it, so a program's call of itself binds its
        // own Module: a recursive call, not a self-edge. (The extractor drops one made before the
        // first paragraph, where the program itself would be the source.)
        return (candidates.len() == 1).then_some((candidates, CobolTier::Elsewhere));
    }
    candidates.retain(|n| n.symbol != r.from);
    // How each candidate meets a data use's qualifiers: `true` by its own groups, `false` only as
    // a copybook fragment; a candidate that cannot meet them is gone.
    let qualifiers = (role == DATA)
        .then(|| string_list(r.hints.get(QUALIFIERS)))
        .flatten();
    let met: Vec<(bool, wicked_estate_core::Node)> = candidates
        .into_iter()
        .filter_map(|n| match &qualifiers {
            Some(q) => qualifier_match(&n, q).map(|own| (own, n)),
            None => Some((true, n)),
        })
        .collect();
    let copies: std::collections::HashSet<String> = string_list(r.hints.get(COPIES))
        .unwrap_or_default()
        .into_iter()
        .collect();
    // Code in a copybook (a COPY in the PROCEDURE DIVISION) sees the storage and paragraphs of
    // whichever program COPYs it, so for its refs any unique definition stands.
    let in_copybook = r.hints.contains_key(COPYBOOK);
    let programs = string_list(r.hints.get(PROGRAMS)).unwrap_or_default();
    let tier_of = |n: &wicked_estate_core::Node| {
        let copybook = meta_str(n, COPYBOOK);
        if n.location.file == r.location.file
            && (in_copybook
                || meta_str(n, OWNER_PROGRAM).is_none_or(|p| programs.iter().any(|q| q == p)))
        {
            Some(CobolTier::SameFile)
        } else if copybook.is_some_and(|c| copies.contains(c)) {
            Some(CobolTier::Copied)
        } else if copybook.is_some() || in_copybook {
            Some(CobolTier::Elsewhere)
        } else {
            None
        }
    };
    let scored: Vec<_> = met
        .into_iter()
        .filter_map(|(own, n)| tier_of(&n).map(|t| (t, own, n)))
        .collect();
    // The best tier wins; within it, items whose own groups meet the qualifiers beat fragments.
    for tier in [CobolTier::SameFile, CobolTier::Copied, CobolTier::Elsewhere] {
        let in_tier: Vec<_> = scored.iter().filter(|(t, ..)| *t == tier).collect();
        if in_tier.is_empty() {
            continue;
        }
        let own = in_tier.iter().any(|(_, own, _)| *own);
        let best: Vec<_> = in_tier
            .into_iter()
            .filter(|(_, o, _)| *o == own)
            .map(|(.., n)| n.clone())
            .collect();
        return one_overload_family(best.iter()).then_some((best, tier));
    }
    None
}

// ── ImportMapResolver ─────────────────────────────────────────────────────────

/// The extractor's relevant import entry, including its encoded local/export alias.
fn import_call(r: &UnresolvedRef) -> Option<(&str, &str, &str)> {
    if r.kind != EdgeKind::Calls {
        return None;
    }
    let (local, original) = if let Some(alias) = r
        .raw_name
        .strip_prefix(wicked_estate_core::refs::IMPORT_ALIAS_PREFIX)
    {
        let (local, original) = alias.split_once(':')?;
        if local.is_empty() || original.is_empty() {
            return None;
        }
        (local, original)
    } else {
        (r.raw_name.as_str(), r.raw_name.as_str())
    };
    let module = r.hints.get("imports")?.get(local)?.as_str()?;
    Some((local, original, module))
}

/// Recognized explicit relative imports own their call's resolution (#711). A name-only
/// guess must not compete with the imported file, even when that file has not been indexed.
/// No convention is inferred from a filename; unknown and extensionless imports keep their
/// existing behavior, including Python's dotted modules.
fn explicit_relative_conventions(
    r: &UnresolvedRef,
    index: &dyn SymbolIndex,
    module: &str,
) -> Option<&'static relative_import::LanguageConventions> {
    use relative_import::{SpecExt, parse_spec_ext};
    if !(module.starts_with("./") || module.starts_with("../")) {
        return None;
    }
    let conv = caller_import_conventions(r, index)?;
    matches!(parse_spec_ext(module, conv).1, SpecExt::Known(_)).then_some(conv)
}

fn caller_import_conventions(
    r: &UnresolvedRef,
    index: &dyn SymbolIndex,
) -> Option<&'static relative_import::LanguageConventions> {
    let caller = index.get(&r.from)?;
    embedded_import_conventions().for_language(caller.language.as_str())
}

fn embedded_import_conventions() -> &'static relative_import::ImportConventions {
    static CONVENTIONS: std::sync::OnceLock<relative_import::ImportConventions> =
        std::sync::OnceLock::new();
    CONVENTIONS.get_or_init(relative_import::ImportConventions::embedded)
}

/// Select the first EXISTING file in the configured extension order, before looking for an
/// export in it. A later twin's matching symbol cannot replace a missing export in that file.
fn explicit_relative_file(
    file: &str,
    module: &str,
    conv: &relative_import::LanguageConventions,
    files: &std::collections::HashSet<String>,
    scope_prefix: Option<&str>,
) -> Option<String> {
    use relative_import::{
        SpecExt, directory_spec, index_path, join_with_root_guard, normalise_seps, parse_spec_ext,
    };
    let module = directory_spec(module);
    let file = normalise_seps(file);
    // Match RelativeImportResolver: a repository label is not a directory that `..` may pop.
    let relative_file = match scope_prefix {
        Some(prefix) => file.strip_prefix(prefix)?,
        None => file.as_str(),
    };
    let joined = join_with_root_guard(dir_of(relative_file), module)?;
    let root_directory = joined.is_empty();
    let joined = match scope_prefix {
        Some(prefix) => format!("{prefix}{joined}"),
        None => joined,
    };
    let mut probes = Vec::new();
    if module.ends_with('/') || root_directory {
        for base in &conv.index_names {
            for extension in &conv.probe_exts {
                probes.push(index_path(&joined, base, extension));
            }
        }
    } else {
        let (stem, extension) = parse_spec_ext(&joined, conv);
        match extension {
            SpecExt::Known(extension) => {
                if let Some(remapped) = conv.remap.get(&extension) {
                    probes.extend(
                        remapped
                            .iter()
                            .map(|extension| format!("{stem}.{extension}")),
                    );
                } else {
                    probes.push(joined);
                }
            }
            SpecExt::Unknown => probes.push(joined),
            SpecExt::None => {
                for extension in &conv.probe_exts {
                    probes.push(format!("{joined}.{extension}"));
                }
                for base in &conv.index_names {
                    for extension in &conv.probe_exts {
                        probes.push(index_path(&joined, base, extension));
                    }
                }
            }
        }
    }
    probes
        .into_iter()
        .find(|candidate| files.contains(candidate))
}

type BareModuleCandidates = std::collections::HashMap<(String, Option<String>), Vec<String>>;

/// File facts are captured by the actual extractor. A re-export is a route to another file,
/// never permission to search the whole repository for a matching name.
struct ImportFiles {
    paths: std::collections::HashSet<String>,
    files: std::collections::HashMap<String, Node>,
    bare_candidates: std::cell::RefCell<BareModuleCandidates>,
    #[cfg(test)]
    bare_candidate_visits: std::cell::Cell<usize>,
}

enum DefaultDesignation<'a> {
    Local(&'a str),
    Forward { imported: &'a str, module: &'a str },
}

/// Validate the complete designation before resolving any surviving name. Null means an
/// unsupported designation, not permission to discard it and select another default.
fn default_designation(owner: &Node) -> Option<DefaultDesignation<'_>> {
    if owner
        .metadata
        .get("js_reexports_incomplete")
        .is_some_and(|value| value.as_bool() != Some(false))
    {
        return None;
    }
    let locals = match owner.metadata.get("default_export") {
        Some(serde_json::Value::Array(values)) => values.as_slice(),
        None => &[],
        _ => return None,
    };
    let routes = match owner.metadata.get("js_reexports") {
        Some(serde_json::Value::Array(values)) => values.as_slice(),
        None => &[],
        _ => return None,
    };
    let mut designation = None;
    for local in locals {
        let name = local.as_str().filter(|name| !name.is_empty())?;
        if designation.is_some() {
            return None;
        }
        designation = Some(DefaultDesignation::Local(name));
    }
    for route in routes {
        let exported = route
            .get("exported")?
            .as_str()
            .filter(|name| !name.is_empty())?;
        let imported = route.get("imported")?;
        let module = route
            .get("module")?
            .as_str()
            .filter(|module| !module.is_empty())?;
        if !imported.is_null() && imported.as_str().is_none_or(str::is_empty) {
            return None;
        }
        if exported == "default" {
            if designation.is_some() {
                return None;
            }
            let imported = imported.as_str().filter(|name| *name != "*")?;
            designation = Some(DefaultDesignation::Forward { imported, module });
        }
    }
    designation
}

/// Retain #720's opaque-default compatibility only for the original plain import syntax.
/// Missing syntax evidence, conflicting defaults, and malformed routes cannot authorize it.
fn plain_opaque_default_local<'a>(owner: &Node, reference: &'a UnresolvedRef) -> Option<&'a str> {
    if reference
        .hints
        .get("plain_default_import")
        .and_then(|value| value.as_bool())
        != Some(true)
        || !matches!(
            owner
                .metadata
                .get("default_export")
                .and_then(|value| value.as_array())
                .map(Vec::as_slice),
            Some([serde_json::Value::Null])
        )
        || !owner
            .metadata
            .get("js_reexports")
            .and_then(|value| value.as_array())
            .is_some_and(|routes| !routes.is_empty())
        || !owner
            .metadata
            .get("js_local_exports")
            .and_then(|value| value.as_array())
            .is_some_and(|exports| {
                exports.iter().any(|export| {
                    export.get("exported").and_then(|value| value.as_str()) == Some("default")
                        && export.get("local").and_then(|value| value.as_str()) == Some("*")
                })
            })
    {
        return None;
    }
    let (local, original, _) = import_call(reference)?;
    if original != "default" {
        return None;
    }
    // Reuse complete route/default validation. Replacing the one opaque value is the only
    // concession; a second default route or incomplete/malformed route still refuses.
    let mut checked = owner.clone();
    checked
        .metadata
        .insert("default_export".into(), serde_json::json!([local]));
    match default_designation(&checked) {
        Some(DefaultDesignation::Local(name)) if name == local => Some(local),
        _ => None,
    }
}

impl ImportFiles {
    fn build(index: &dyn SymbolIndex) -> Result<Self> {
        let mut paths = std::collections::HashSet::new();
        let mut files = std::collections::HashMap::new();
        for node in index.all_nodes()? {
            if node.location.file.is_empty() {
                continue;
            }
            let path = relative_import::normalise_seps(&node.location.file);
            if node.kind == NodeKind::File || wicked_estate_core::is_structural_symbol(&node) {
                paths.insert(path.clone());
            }
            if node.kind == NodeKind::File {
                files.insert(path, node);
            }
        }
        Ok(Self {
            paths,
            files,
            bare_candidates: Default::default(),
            #[cfg(test)]
            bare_candidate_visits: Default::default(),
        })
    }

    /// A bare module's file inventory is independent of the caller's local alias. Cache
    /// misses too, and scope before matching so another repository cannot supply a default.
    fn bare_files(&self, module: &str, scope_prefix: Option<&str>) -> Vec<String> {
        let key = (module.to_string(), scope_prefix.map(str::to_string));
        if let Some(candidates) = self.bare_candidates.borrow().get(&key) {
            return candidates.clone();
        }
        let mut candidates: Vec<_> = self
            .files
            .keys()
            .filter(|file| {
                #[cfg(test)]
                self.bare_candidate_visits
                    .set(self.bare_candidate_visits.get() + 1);
                scope_prefix.is_none_or(|prefix| file.starts_with(prefix))
                    && file_matches_module(file, "", module)
            })
            .cloned()
            .collect();
        candidates.sort();
        self.bare_candidates
            .borrow_mut()
            .insert(key, candidates.clone());
        candidates
    }

    fn route_files(
        &self,
        file: &str,
        module: &str,
        conv: &relative_import::LanguageConventions,
        scope_prefix: Option<&str>,
        default_origin: bool,
    ) -> Vec<String> {
        let module = relative_import::directory_spec(module);
        if module.starts_with("./") || module.starts_with("../") {
            explicit_relative_file(file, module, conv, &self.paths, scope_prefix)
                .into_iter()
                .collect()
        } else if default_origin {
            self.bare_files(module, scope_prefix)
        } else {
            Vec::new()
        }
    }

    fn call_targets(
        &self,
        target: &str,
        name: &str,
        r: &UnresolvedRef,
        index: &dyn SymbolIndex,
        scope_prefix: Option<&str>,
        from_family: Option<&str>,
    ) -> Vec<Node> {
        const MAX_DEPTH: usize = 32;
        const MAX_STATES: usize = 256;
        let conventions = embedded_import_conventions();
        let default_origin = name == "default";
        let mut pending =
            std::collections::VecDeque::from([(target.to_string(), name.to_string(), 0)]);
        let mut visited = std::collections::HashSet::new();
        let mut found = std::collections::BTreeMap::new();
        // (#720) Local definitions of a module whose routes do not name them and whose local
        // export names are not recorded (an older store, or a form the extractor cannot read).
        // Beside a wildcard route, one wins only if the module exports it, which is unknown.
        let mut shadowing = std::collections::BTreeMap::new();
        while let Some((file, name, depth)) = pending.pop_front() {
            if !visited.insert((file.clone(), name.clone())) {
                continue;
            }
            // A partial walk could hide another wildcard target. Refuse the entire result
            // if the bounded walk cannot establish uniqueness.
            if depth > MAX_DEPTH || visited.len() > MAX_STATES {
                return Vec::new();
            }
            // A default request keeps module-binding identity through renamed forwards.
            // The extractor marks only the canonical capture, excluding member homonyms
            // and the Constant/Variable capture that can accompany one arrow Function.
            let mut forward = None;
            let local_name = if name == "default" {
                match self.files.get(&file).and_then(default_designation) {
                    Some(DefaultDesignation::Local(local)) => Some(local),
                    Some(DefaultDesignation::Forward { imported, module }) => {
                        forward = Some((imported, module));
                        None
                    }
                    None => {
                        let legacy_local = (depth == 0)
                            .then(|| {
                                self.files
                                    .get(&file)
                                    .and_then(|owner| plain_opaque_default_local(owner, r))
                            })
                            .flatten();
                        match legacy_local {
                            Some(local) => Some(local),
                            None => return Vec::new(),
                        }
                    }
                }
            } else {
                Some(name.as_str())
            };
            let mut local: Vec<_> = local_name
                .into_iter()
                .flat_map(|name| index.by_name(name))
                .filter(|n| {
                    n.symbol != r.from
                        && admissible_target(&r.kind, n)
                        && visible_by_name(&r.kind, n)
                        && family_compatible(index, from_family, n)
                        && relative_import::normalise_seps(&n.location.file) == file
                        && (!default_origin
                            || n.metadata.get("module_binding").and_then(|v| v.as_bool())
                                == Some(true))
                })
                .collect();
            let owner = self.files.get(&file);
            let incomplete = owner
                .and_then(|o| o.metadata.get("js_reexports_incomplete"))
                .and_then(|v| v.as_bool())
                == Some(true);
            let routes = owner
                .and_then(|o| o.metadata.get("js_reexports"))
                .and_then(|v| v.as_array());
            // A designated default binds through #717's own evidence above. Named hops still
            // need #720's route/local shadowing rules, even when the walk began as default.
            if name != "default" {
                // (#720) A module that re-exports names binds them through its routes, not through a
                // same-named definition of its own, and a class member is never a module binding.
                if routes.is_some() || incomplete {
                    local.retain(|n| n.kind != NodeKind::Method);
                }
                let exports = owner
                    .and_then(|o| o.metadata.get("js_local_exports"))
                    .and_then(|v| v.as_array());
                // Preserve #720's raw-name compatibility only for ordinary named-root lookups.
                // A default-origin walk has explicit export identity: after a named forward,
                // a default-only local is not evidence that the requested named export is local.
                let default_local = !default_origin
                    && exports.is_some_and(|exports| {
                        exports.iter().any(|e| {
                            e["exported"].as_str() == Some("default")
                                && e["local"].as_str() == Some(name.as_str())
                        })
                    });
                // A default export the extractor could not read as a plain identifier (`(f)`,
                // `(0, f)`, `f as any`) may be this local.
                let opaque_default = !default_origin
                    && !local.is_empty()
                    && exports.is_some_and(|exports| {
                        exports.iter().any(|e| {
                            e["exported"].as_str() == Some("default")
                                && e["local"].as_str() == Some("*")
                        })
                    });
                if opaque_default {
                    // The local stays bound, as it was before #720.
                } else if !default_local
                    && routes.is_some_and(|routes| {
                        routes
                            .iter()
                            .any(|route| route["exported"].as_str() == Some(name.as_str()))
                    })
                {
                    // `export { f } from` beside an exported local `f` is a duplicate export, so a
                    // local `f` here is never the module's `f`.
                    local.clear();
                } else if let Some(exports) = exports {
                    let own: Vec<_> = exports
                        .iter()
                        .filter(|e| {
                            e["exported"].as_str() == Some(name.as_str())
                                || (!default_origin
                                    && e["exported"].as_str() == Some("default")
                                    && e["local"].as_str() == Some(name.as_str()))
                        })
                        .collect();
                    if own.is_empty() {
                        // An unexported local gives way to the routes.
                        local.clear();
                    } else if local.is_empty()
                        || own
                            .iter()
                            .any(|e| e["local"].as_str() != Some(name.as_str()))
                    {
                        // The module's own export of `N` shadows every wildcard, but it is a renamed
                        // local, an imported binding or a value with no callable definition here,
                        // which exact traversal does not model.
                        return Vec::new();
                    }
                    // Otherwise the exported local binds and shadows any wildcard.
                } else if routes.is_some() && !incomplete {
                    shadowing.extend(local.drain(..).map(|n| (n.symbol.clone(), n)));
                }
            }
            if !local.is_empty() {
                for node in local {
                    found.insert(node.symbol.clone(), node);
                }
                continue;
            }
            if name == "default" && forward.is_none() {
                continue; // A designated local with no canonical definition cannot guess.
            }
            let Some(owner) = self.files.get(&file) else {
                continue;
            };
            if incomplete {
                return Vec::new();
            }
            let Some(conv) = conventions.for_language(owner.language.as_str()) else {
                continue;
            };
            let mut selected_routes = Vec::new();
            if let Some(route) = forward {
                selected_routes.push(route);
            } else {
                let Some(routes) = owner
                    .metadata
                    .get("js_reexports")
                    .and_then(|v| v.as_array())
                else {
                    continue;
                };
                // Ordinary named-root routing is unchanged. Only a default-origin walk
                // may follow exact renamed steps, retaining canonical binding checks.
                let has_named = routes
                    .iter()
                    .any(|route| route["exported"].as_str() == Some(name.as_str()));
                for route in routes {
                    if route["exported"].as_str() == Some(name.as_str())
                        && route["imported"].is_null()
                    {
                        return Vec::new();
                    }
                    let (Some(exported), Some(imported), Some(module)) = (
                        route["exported"].as_str(),
                        route["imported"].as_str(),
                        route["module"].as_str(),
                    ) else {
                        if default_origin {
                            return Vec::new();
                        }
                        continue;
                    };
                    let next_name = if has_named {
                        if exported != name {
                            continue;
                        }
                        if imported != exported && !default_origin {
                            return Vec::new();
                        }
                        imported
                    } else if exported == "*" && imported == "*" && name != "default" {
                        &name
                    } else {
                        continue;
                    };
                    selected_routes.push((next_name, module));
                }
            }
            for (next_name, module) in selected_routes {
                let next_files =
                    self.route_files(&file, module, conv, scope_prefix, default_origin);
                if next_files.is_empty() {
                    // An unavailable branch could hide another target. Do not choose from
                    // an incomplete module inventory, including in default-origin walks.
                    return Vec::new();
                }
                for next_file in next_files {
                    if pending.len() >= MAX_STATES {
                        return Vec::new();
                    }
                    pending.push_back((next_file, next_name.to_string(), depth + 1));
                }
            }
        }
        // (#720) An unexported local loses to `export *`, an exported one wins, and the index
        // cannot tell them apart: with both a local and a routed target, the caller falls back to
        // the name tiers (#715). A local with no routed rival is the only binding there is.
        if !shadowing.is_empty() {
            return if found.is_empty() {
                shadowing.into_values().collect()
            } else {
                Vec::new()
            };
        }
        found.into_values().collect()
    }
}

/// Strip a leading `./` or `../` from a path component so bare file stems can be compared.
fn stem_of(path: &str) -> &str {
    // Trim optional leading path separators and dots.
    let mut s = path;
    while let Some(rest) = s.strip_prefix("./").or_else(|| s.strip_prefix("../")) {
        s = rest;
    }
    s
}

/// Whether a candidate file path "plausibly matches" a module specifier.
///
/// Matching rules (applied in order; first match wins):
/// 1. After resolving `module_spec` against `ref_dir`:
///    - For relative specs (`./x`, `../x`): compute the logical path by joining `ref_dir/module_spec`,
///      then check if `cand_file` (without extension) ends with that logical stem, or equals it.
/// 2. Other specifiers are bare module names: match if `cand_file`'s path (without extension)
///    has a component equal to the module name (suffix match), or ends with it after the last `/`.
///
/// Returns `true` when the candidate is a plausible definition site for `module_spec`.
/// The indexer also uses this predicate to refresh bare-module default imports. Exact relative
/// imports use `RelativeImportResolver` and its configured probes/root guard instead.
/// `.`/`..` are relative directory specs; a dot-leading name such as `.package` is bare.
/// Both stored `/` paths and Windows `\` paths are accepted. Bare matching with already
/// normalized paths allocates nothing.
pub fn file_matches_module(cand_file: &str, ref_dir: &str, module_spec: &str) -> bool {
    fn slash_path(path: &str) -> std::borrow::Cow<'_, str> {
        if path.contains('\\') {
            path.replace('\\', "/").into()
        } else {
            path.into()
        }
    }
    let cand_file = slash_path(cand_file);
    let ref_dir = slash_path(ref_dir);
    let module_spec = slash_path(module_spec);
    let module_spec = relative_import::directory_spec(&module_spec);
    // Strip extension from candidate file path — we compare path stems.
    let cand_stem = match cand_file.rsplit_once('.') {
        Some((stem, _)) => stem,
        None => cand_file.as_ref(),
    };
    // Also strip a trailing `/index` component (JS index file convention).
    let cand_stem = cand_stem.trim_end_matches("/index");

    if module_spec.starts_with("./") || module_spec.starts_with("../") {
        // Relative import: resolve against ref_dir.
        // Build a logical path by joining ref_dir + "/" + module_spec, then normalise.
        let joined = if ref_dir.is_empty() {
            module_spec.to_string()
        } else {
            format!("{ref_dir}/{module_spec}")
        };
        // Normalise: collapse `./` and `../` segments (best-effort, not full VFS).
        let logical = normalise_relative_path(&joined);
        // The logical path is already extension-free (module_spec has no extension).
        // Match if the candidate stem equals the logical path or ends with it after a '/'.
        cand_stem
            .strip_suffix(logical.as_str())
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
    } else {
        // Bare module name (e.g. "react", "lodash", "mypackage/utils").
        // Match by suffix: the candidate file path (without ext) ends with the module name,
        // or a path component equals it — handles monorepo package structures.
        let spec_stem = stem_of(module_spec);
        cand_stem
            .strip_suffix(spec_stem)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
    }
}

/// Collapse `./` and `../` in a joined path string (best-effort, not full VFS traversal).
fn normalise_relative_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => {
                parts.push(other);
            }
        }
    }
    parts.join("/")
}

/// Resolve cross-file `Calls` references using the import-map recorded in `ref.hints["imports"]`.
///
/// **Resolution logic for a ref with `raw_name = N`:**
/// 1. Look up `hints["imports"][N]` to find the module source `M` the name was imported from.
/// 2. Collect admissible Calls candidates named `N`; legacy module matching remains
///    restricted to Function/Method/Constructor targets.
/// 3. Remove self-candidates.
/// 4. Recognized explicit relative extensions select the first existing full path from the
///    importer's configured extension order. Follow the selected file's parsed named or wildcard
///    re-exports through exact rooted paths (32 hops/256 states maximum), and require one final
///    definition family. A re-exporting file's own definition of `N` is never its route's stand-in
///    (#720). Beside a named route for `N` it is not the module's `N` unless it is the module's
///    default export (a default import looks that up by the local's name), and a class member never
///    is. Otherwise the file's recorded `js_local_exports` decide: an exported local `N` (also one
///    exported as `default`) binds, an unexported one gives way to the routes, and an own export of
///    `N` that is not a local `N` here (a rename, an imported binding) refuses the exact result,
///    since it shadows the routes but is not modeled. A default export that is not a plain
///    identifier (`(f)`, `(0, f)`, `f as any`) may be the local `N`, so `N` stays bound. Without
///    that record, a local beside wildcard routes counts only when they yield no target (with
///    both, step 6 applies), and in a file whose routes cannot all be read a definition other than
///    a class member still binds. Other specs retain [`file_matches_module`]'s existing stem/suffix
///    behavior.
/// 5. If one overload family matches → emit an edge per member at `ImportMap` confidence with
///    `metadata["via"] = "import-map"`.
/// 6. If an explicit file exists but yields zero or multiple overload families, resolve through
///    the released name tiers (`NameResolver` and `ScopedNameResolver`), preserving their
///    provenance and confidence. Missing/root-escaping files never take this fallback. Other
///    specifiers with no single family are skipped (left for precise tiers).
///
/// For `import-alias:<local>:<original>`, look up the module by `<local>` and search for
/// `<original>` only within that module. Recognized explicit paths require that original name:
/// a matching local name is not evidence of an export alias. Legacy module matching still tries
/// `<local>` when no original-name candidate matches; ambiguity never triggers that fallback.
/// Neither bare name is exposed to the name-only tiers.
///
/// If `hints["imports"]` is absent, the ref is skipped (nothing to contribute).
/// Explicit-file selection requires `SymbolIndex::all_nodes` enumeration: nonempty file paths
/// on File nodes or structural symbols establish the indexed file set. File nodes retain
/// priority for empty/exportless files; an index using the default empty enumeration cannot
/// supply this evidence. Re-export metadata comes from actual JS/TS export-from syntax on
/// File nodes. When the named file exists but yields no single definition, resolution falls
/// back to 0.39.1's name resolution, including its known wrong targets for unexported names,
/// cyclic barrels and renamed re-exports whose aliases name unrelated definitions. The fallback
/// does not invoke `InfraResolver`. Default imports instead retain the export name `default`
/// and require one complete File designation. Only canonical `module_binding` definitions may
/// satisfy it; exact forwarding may rename steps while retaining that requirement. Default
/// requests never use the local-name fallback. Bare candidate file lists (including misses)
/// are cached per invocation and repository scope. This is not a complete export table.
#[derive(Debug, Default, Clone, Copy)]
pub struct ImportMapResolver;

impl wicked_estate_core::Resolver for ImportMapResolver {
    fn id(&self) -> &str {
        "import-map-resolver"
    }

    fn tier(&self) -> wicked_estate_core::ResolutionTier {
        wicked_estate_core::ResolutionTier::ImportMap
    }

    fn resolve(
        &self,
        refs: &[wicked_estate_core::UnresolvedRef],
        index: &dyn wicked_estate_core::SymbolIndex,
    ) -> wicked_estate_core::Result<Vec<wicked_estate_core::Edge>> {
        self.resolve_in_scope(refs, index, None)
    }
}

impl ImportMapResolver {
    /// Resolve against a repo labelled with `"<label>/"`, or an unlabelled repo with `None`.
    /// The unit `ImportMapResolver` remains the unlabelled constructor for existing callers.
    pub fn with_scope(scope_prefix: Option<&str>) -> impl Resolver + 'static {
        ScopedImportMapResolver {
            prefix: scope_prefix.map(str::to_string),
        }
    }

    fn resolve_in_scope(
        &self,
        refs: &[UnresolvedRef],
        index: &dyn SymbolIndex,
        scope_prefix: Option<&str>,
    ) -> Result<Vec<Edge>> {
        let mut out = Vec::new();
        let mut files = None;

        for r in refs {
            let Some((local, original, module_src)) = import_call(r) else {
                continue;
            };
            let module_src = relative_import::directory_spec(module_src);
            let default_import =
                original == "default" && caller_import_conventions(r, index).is_some();
            if default_import
                && scope_prefix.is_some_and(|prefix| {
                    !relative_import::normalise_seps(&r.location.file).starts_with(prefix)
                })
            {
                continue;
            }
            let conventions = if default_import {
                caller_import_conventions(r, index)
                    .filter(|_| module_src.starts_with("./") || module_src.starts_with("../"))
            } else {
                explicit_relative_conventions(r, index, module_src)
            };
            let explicit_file = if let Some(conv) = conventions {
                if files.is_none() {
                    files = Some(ImportFiles::build(index)?);
                }
                let Some(target) = explicit_relative_file(
                    &r.location.file,
                    module_src,
                    conv,
                    &files.as_ref().expect("built above").paths,
                    scope_prefix,
                ) else {
                    continue;
                };
                Some(target)
            } else {
                None
            };

            // Exact-file imports retain the D1 Calls keep-set (including classes and
            // function-valued bindings). Legacy module guessing stays callable-only.
            // Admissibility, visibility and family checks still run before ranking.
            let from_fam = from_family(index, &r.from);
            let ref_dir = dir_of(r.location.file.as_str());
            let module_candidates = |name: &str| {
                let mut candidates = index.by_name(name);
                candidates.retain(|n| admissible_target(&r.kind, n) && visible_by_name(&r.kind, n));
                if explicit_file.is_none() {
                    candidates.retain(|n| is_callable(&n.kind));
                }
                candidates.retain(|n| n.symbol != r.from); // no self-edges
                candidates.retain(|n| family_compatible(index, from_fam.as_deref(), n));
                candidates.retain(|n| match &explicit_file {
                    Some(target) => relative_import::normalise_seps(&n.location.file) == *target,
                    None => file_matches_module(n.location.file.as_str(), ref_dir, module_src),
                });
                candidates
            };
            let mut matched = if let Some(target) = &explicit_file {
                files.as_ref().expect("built above").call_targets(
                    target,
                    original,
                    r,
                    index,
                    scope_prefix,
                    from_fam.as_deref(),
                )
            } else if default_import {
                if files.is_none() {
                    files = Some(ImportFiles::build(index)?);
                }
                let files = files.as_ref().expect("built above");
                files
                    .bare_files(module_src, scope_prefix)
                    .iter()
                    .flat_map(|file| {
                        files.call_targets(
                            file,
                            "default",
                            r,
                            index,
                            scope_prefix,
                            from_fam.as_deref(),
                        )
                    })
                    .map(|node| (node.symbol.clone(), node))
                    .collect::<std::collections::BTreeMap<_, _>>()
                    .into_values()
                    .collect()
            } else {
                module_candidates(original)
            };
            if !default_import && explicit_file.is_none() && matched.is_empty() && original != local
            {
                matched = module_candidates(local);
            }

            // Emit every overload when import-scoping leaves one logical definition (#377).
            if !one_overload_family(matched.iter()) {
                // The named file exists but yields no single definition: an export form this
                // lookup does not model, or one it refuses. Resolve exactly as 0.39.1 did, through
                // the name tiers, so no released edge is lost (#715). A missing or root-escaping
                // file never reaches this point (`explicit_relative_file` returned None above).
                if !default_import && explicit_file.is_some() {
                    let mut released = r.clone();
                    released.hints.remove("imports");
                    let one = std::slice::from_ref(&released);
                    out.extend(NameResolver.resolve(one, index)?);
                    out.extend(ScopedNameResolver.resolve(one, index)?);
                }
                continue;
            }

            let overloads = matched.len();
            for winner in &matched {
                let mut edge = wicked_estate_core::Edge::new(
                    r.from.clone(),
                    winner.symbol.clone(),
                    r.kind.clone(),
                    self.tier(),
                    self.id(),
                )
                .with_location(r.location.clone());

                // Explicit import evidence stays below the same-file confidence (0.65).
                edge.confidence = wicked_estate_core::Confidence::new(0.63);
                edge.metadata.insert(
                    "via".to_string(),
                    serde_json::Value::String("import-map".to_string()),
                );
                record_overloads(&mut edge, overloads);
                out.push(edge);
            }
        }

        Ok(out)
    }
}

// Own the optional scope without changing the public unit resolver's construction syntax.
struct ScopedImportMapResolver {
    prefix: Option<String>,
}

impl Resolver for ScopedImportMapResolver {
    fn id(&self) -> &str {
        ImportMapResolver.id()
    }

    fn tier(&self) -> ResolutionTier {
        ImportMapResolver.tier()
    }

    fn resolve(&self, refs: &[UnresolvedRef], index: &dyn SymbolIndex) -> Result<Vec<Edge>> {
        ImportMapResolver.resolve_in_scope(refs, index, self.prefix.as_deref())
    }
}

// ── InfraResolver ─────────────────────────────────────────────────────────────

/// Resolver for IaC/estate dependency references (W9.4).
///
/// Binds [`UnresolvedRef`]s whose `raw_name` matches a resource node (i.e. a node with
/// [`NodeKind::Other("resource")`]) to that node, emitting the declared dependency as a
/// graph edge.
///
/// ## Which refs are handled
///
/// A ref is handled when **at least one** of these is true:
/// 1. The ref's `from` symbol resolves to a resource node (the referencing side is itself a
///    resource — tfstate cross-module dependencies, HCL `depends_on`).
/// 2. The `raw_name` resolves exclusively to resource nodes and **not** to any code nodes
///    (CFN `!Ref <LogicalId>` from a file-scope symbol into resource space).
///
/// The second condition lets CFN refs emitted from a `file_symbol` (not a resource node itself)
/// reach their targets.  Without it, CFN template wiring would be silently dropped.
///
/// ## Edge kind and confidence
///
/// - The edge kind is taken directly from the ref (`r.kind`), which for tfstate is already
///   `EdgeKind::Other("depends_on")`.  For CFN `!Ref` the extractor uses `EdgeKind::Calls`
///   as a proxy (documented limitation in `wicked-estate-extract`).
/// - Confidence: [`ResolutionTier::Parsed`] (confidence 1.0) — these are explicit, declared
///   dependencies, not heuristic inferences.
///
/// ## Direction invariant (ADR-001)
///
/// `source = dependent`, `target = dependency` — matching the invariant in `docs/ENGINE-CONTRACT.md`.
/// So blast-radius on `aws_s3_bucket.app` walks edges where `target == aws_s3_bucket.app`.
///
/// ## Non-interference with code resolvers
///
/// [`ScopedNameResolver`] and legacy import-map name guessing keep **callable** candidates
/// only for `Calls` refs (Function/Method/Constructor). Explicit relative import routing
/// instead selects one file first and applies the D1 admissibility contract, preserving
/// Class/Constant/Variable bindings while refusing unrelated infrastructure resources.
/// [`NameResolver`] rejects the D1 deny-list (`Import` for every ref kind; for `Calls` also
/// Interface/Trait/TypeAlias/Enum/Field/Parameter/File/Namespace and the rules-engine kinds) —
/// the deny-list does NOT include `Other(..)`, but kubernetes/cloudformation resource nodes now
/// carry OWN-NAME families (`wicked-estate-extract`'s `LOGICAL_LANGUAGES`, admissibility F-A),
/// so the cross-family guard blocks the **name-resolver path** for code→resource binds. What
/// remains is `InfraResolver`'s own exclusive-resource-name carve-out below: a code Calls ref
/// whose raw name resolves EXCLUSIVELY to resource nodes still binds here at Parsed/1.0 with no
/// family check (the deliberate CFN-`!Ref` path) — a separate, pre-existing behavior. Resource
/// nodes from OTHER origins (`tfstate`) stay family-None by design (D5/F7: drift joins must
/// keep resolving). `InfraResolver` in turn requires at least one candidate to be a resource
/// node before it acts, so it will not fire on code refs.
///
/// ## Ambiguity rule
///
/// If `by_name(raw_name)` returns multiple resource nodes with the same name, the ref is skipped
/// (left for a future precise IaC resolver — analogous to how `NameResolver` handles ambiguous
/// code names).
///
/// ## Recommended resolver set for `resolve_all_with_coverage`
///
/// ```rust,no_run
/// use wicked_estate_resolve::{InfraResolver, NameResolver, ScopedNameResolver, ImportMapResolver};
/// use wicked_estate_resolve::resolve_all_with_coverage;
/// use wicked_estate_core::{Resolver, SymbolIndex, UnresolvedRef};
///
/// // Code pipeline (no InfraResolver — it does not interfere but adds noise):
/// // let code_resolvers: &[&dyn Resolver] = &[&NameResolver, &ScopedNameResolver, &ImportMapResolver];
///
/// // IaC/estate pipeline:
/// // let iac_resolvers: &[&dyn Resolver] = &[&InfraResolver];
///
/// // Combined (safe to run both together; InfraResolver only fires on resource targets):
/// // let all_resolvers: &[&dyn Resolver] = &[&NameResolver, &ScopedNameResolver, &ImportMapResolver, &InfraResolver];
/// ```
#[derive(Debug, Default, Clone, Copy)]
pub struct InfraResolver;

impl Resolver for InfraResolver {
    fn id(&self) -> &str {
        "infra-resolver"
    }

    fn tier(&self) -> ResolutionTier {
        // Explicit declared dependencies → Parsed tier (confidence 1.0).
        ResolutionTier::Parsed
    }

    fn resolve(&self, refs: &[UnresolvedRef], index: &dyn SymbolIndex) -> Result<Vec<Edge>> {
        let mut out = Vec::new();

        for r in refs {
            if routed_elsewhere(r, index) {
                continue;
            }
            // Look up all nodes that have this name.
            let candidates = index.by_name(&r.raw_name);

            // Partition into resource nodes and code nodes.
            let resource_candidates: Vec<_> = candidates
                .iter()
                .filter(|n| matches!(&n.kind, NodeKind::Other(k) if k == "resource"))
                .collect();

            if resource_candidates.is_empty() {
                // No resource node with this name — not an infra ref, skip.
                continue;
            }

            // Check whether the referencing side is itself a resource node.
            let from_is_resource = index
                .get(&r.from)
                .map(|n| matches!(&n.kind, NodeKind::Other(k) if k == "resource"))
                .unwrap_or(false);

            // Guard: only act when the ref is resource-to-resource, OR when the raw_name
            // resolves *exclusively* to resource nodes (CFN !Ref from a file-scope symbol).
            // This prevents a code ref whose name accidentally matches a resource from being
            // bound here.
            let has_any_code_candidate = candidates
                .iter()
                .any(|n| !matches!(&n.kind, NodeKind::Other(k) if k == "resource"));

            if !from_is_resource && has_any_code_candidate {
                // Mixed — raw_name hits both code nodes and resource nodes. Ambiguous origin;
                // leave for code resolvers and a future precise IaC tier.
                continue;
            }

            // Ambiguity rule: if multiple resource nodes share this name, skip.
            if resource_candidates.len() != 1 {
                continue;
            }

            let target_node = resource_candidates[0];

            // Self-edges are never emitted.
            if target_node.symbol == r.from {
                continue;
            }

            let edge = Edge::new(
                r.from.clone(),
                target_node.symbol.clone(),
                r.kind.clone(),
                self.tier(),
                self.id(),
            )
            .with_location(r.location.clone());

            out.push(edge);
        }

        Ok(out)
    }
}

// ── RulesBridgeResolver ────────────────────────────────────────────────────────

/// Post-extraction resolver that links code call sites to real [`NodeKind::RuleSet`] nodes (W15.13).
///
/// ## Purpose
///
/// When `ExtraEdgeExtractor` detects a rules engine API call (e.g. `IlrContext.execute()` in Java
/// calling IBM ODM), it emits an [`UnresolvedRef`] with `raw_name = "rules-engine:{scheme}"` (e.g.
/// `"rules-engine:odm"`). This resolver handles those refs by scanning the symbol index for all
/// [`NodeKind::RuleSet`] nodes and emitting an [`EdgeKind::InvokedBy`] edge from each call site to
/// each discovered ruleset.
///
/// ## Confidence
///
/// [`ResolutionTier::Heuristic`] (confidence 0.5) — the connection is inferred from the presence
/// of a rules engine API call, not from type analysis. A single call site might invoke any ruleset
/// deployed to that engine.
///
/// ## Self-edge and dedup guards
///
/// Self-edges (source == target) are dropped. Duplicate `(source, target, kind)` triples produced
/// within a single call are deduplicated before returning.
///
/// ## Short-circuit
///
/// If no ref has a `raw_name` that starts with `"rules-engine:"`, the method returns immediately
/// without scanning the index — important for large graphs where `all_nodes()` is expensive.
#[derive(Debug, Default, Clone, Copy)]
pub struct RulesBridgeResolver;

impl Resolver for RulesBridgeResolver {
    fn id(&self) -> &str {
        "rules-bridge-resolver"
    }

    fn tier(&self) -> ResolutionTier {
        ResolutionTier::Heuristic
    }

    fn resolve(&self, refs: &[UnresolvedRef], index: &dyn SymbolIndex) -> Result<Vec<Edge>> {
        // Short-circuit: skip the expensive all_nodes() scan if there are no bridge refs.
        let bridge_refs: Vec<&UnresolvedRef> = refs
            .iter()
            .filter(|r| r.raw_name.starts_with("rules-engine:"))
            .collect();

        if bridge_refs.is_empty() {
            return Ok(vec![]);
        }

        // Scan the entire index for RuleSet nodes.
        let ruleset_nodes: Vec<_> = index
            .all_nodes()?
            .into_iter()
            .filter(|n| n.kind == NodeKind::RuleSet)
            .collect();

        let mut out: Vec<Edge> = Vec::new();
        let mut seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();

        for r in bridge_refs {
            for ruleset in &ruleset_nodes {
                // Skip self-edges.
                if ruleset.symbol == r.from {
                    continue;
                }

                // Deduplicate (source, target) pairs — kind is always InvokedBy here.
                let key = (r.from.to_string(), ruleset.symbol.to_string());
                if !seen.insert(key) {
                    continue;
                }

                let edge = Edge::new(
                    r.from.clone(),
                    ruleset.symbol.clone(),
                    EdgeKind::InvokedBy,
                    self.tier(),
                    self.id(),
                )
                .with_location(r.location.clone());

                out.push(edge);
            }
        }

        Ok(out)
    }
}

// ── resolve_all_with_coverage ───────────────────────────────────────────────────────────────

/// The full output of a resolve pass: the deduplicated edges plus the references no resolver
/// bound — computed once, from the same attribution, so persistence and telemetry can never
/// disagree about what "unresolved" means (`docs/ENGINE-CONTRACT.md` §2.1).
/// Adding a field here would otherwise be a semver break for every downstream that builds a
/// `Resolution` with a struct literal or destructures it (`site_edges` did exactly that —
/// `error[E0063]`/`error[E0027]` against 0.16.7 callers). `Default` is derived, so downstreams
/// construct with `..Default::default()` and future fields stay additive.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct Resolution {
    /// Deduplicated edges, one per `(source, target, kind)`, highest confidence kept.
    pub edges: Vec<Edge>,
    /// Resolver output before `(source, target, kind)` deduplication. Consumers that need
    /// syntax-site evidence, such as call-derived value flow, must use this while exact
    /// locations are still present.
    pub site_edges: Vec<Edge>,
    /// References no resolver emitted an edge for (per site — one entry per reference).
    pub unresolved: Vec<UnresolvedRef>,
}

/// Run multiple resolvers over the same `refs` + `index`; return the deduplicated edges **and**
/// the unresolved references, under one definition (`docs/ENGINE-CONTRACT.md` §2.1):
///
/// > A reference is **unresolved** iff no resolver emitted an edge attributed to it — an edge
/// > carrying the reference's exact `(location, kind)` — after per-ref re-resolution of
/// > references that share `(location, kind)`.
///
/// Attribution is per reference (`bound: Vec<bool>` by ref index): an output edge whose
/// `(location, kind)` matches exactly one reference binds that reference. When several
/// references share one `(location, kind)` (multi-target heritage clauses, rules-engine refs at
/// `Span::ZERO`), a single edge at that key is ambiguous; the **collision pass** re-runs
/// `resolver.resolve` with a single-ref slice for each still-unbound reference of that key and
/// binds the ones that yield an edge at their `(location, kind)`. Cost bound: one extra resolve
/// call per (resolver, unbound shared-key ref) — exact because `Resolver::resolve` is per-ref
/// deterministic (the contract on the trait).
///
/// Edges with `location: None`, or whose kind matches no reference at their location, attribute
/// to nothing — they are still returned and may survive dedup.
///
/// Edge dedup is unchanged: by `(source, target, kind)`, keeping the **highest-confidence** edge
/// (strict `>`, first-seen wins ties). A precise tier resolver (SCIP/TSG/LSP) added later
/// naturally wins because its edges carry higher confidence.
///
/// **The production `index`/`watch` slice** (`wicked-estate`'s `index_path`; the activation table
/// in `docs/ENGINE-CONTRACT.md` §3.1 is the drift-guarded source of truth — this listing is
/// unguarded and informative only):
/// ```text
/// NameResolver → ScopedNameResolver → ImportMapResolver → RelativeImportResolver
///     → InfraResolver → RulesBridgeResolver
/// ```
/// Dedup keeps the max-confidence edge per key, so resolver ORDER is irrelevant to the result
/// (pinned by `resolve_all_dedup_keeps_higher_confidence_regardless_of_order`).
///
/// `MethodResolutionSynthesizer` (a Heuristic-0.5 unique-callable Calls synthesizer) was retired
/// 2026-08-28: its emit set was a strict subset of `ScopedNameResolver`'s Calls path at lower
/// confidence, so it could never add an edge (see ADR-007's superseding note; pinned by
/// `slice_plus_unique_callable_heuristic_adds_no_edge`).
pub fn resolve_all_with_coverage(
    resolvers: &[&dyn Resolver],
    refs: &[UnresolvedRef],
    index: &dyn SymbolIndex,
) -> Result<Resolution> {
    use std::collections::{HashMap, HashSet};

    // Bucket refs once by (file, span, kind). No JSON serialisation on this path — EdgeKind and
    // Span derive Hash + Eq. bucket_ids maps a key to an index into `buckets`.
    let mut bucket_ids: HashMap<(&str, wicked_estate_core::Span, &EdgeKind), usize> =
        HashMap::new();
    let mut buckets: Vec<Vec<usize>> = Vec::new();
    for (i, r) in refs.iter().enumerate() {
        let key = (r.location.file.as_str(), r.location.span, &r.kind);
        let id = *bucket_ids.entry(key).or_insert_with(|| {
            buckets.push(Vec::new());
            buckets.len() - 1
        });
        buckets[id].push(i);
    }

    let mut bound: Vec<bool> = vec![false; refs.len()];
    // (resolver_idx, bucket_id) pairs whose bucket holds >1 refs and received an edge — each
    // pair is re-run at most once in the collision pass.
    let mut collided: HashSet<(usize, usize)> = HashSet::new();

    let mut best: HashMap<(String, String, String), Edge> = HashMap::new();
    let mut site_edges = Vec::new();

    for (resolver_idx, resolver) in resolvers.iter().enumerate() {
        let edges = resolver.resolve(refs, index)?;
        for edge in edges {
            // Attribution: an edge binds the ref(s) at its exact (location, kind).
            if let Some(loc) = &edge.location {
                if let Some(&bucket_id) = bucket_ids.get(&(loc.file.as_str(), loc.span, &edge.kind))
                {
                    match buckets[bucket_id].as_slice() {
                        [only] => bound[*only] = true,
                        _ => {
                            collided.insert((resolver_idx, bucket_id));
                        }
                    }
                }
            }
            let key = edge.dedup_key();
            best.entry(key)
                .and_modify(|incumbent| {
                    if edge.confidence > incumbent.confidence {
                        *incumbent = edge.clone();
                    }
                })
                .or_insert_with(|| edge.clone());
            site_edges.push(edge);
        }
    }

    // Collision pass: shared-(location, kind) refs are attributed individually by re-running the
    // resolver with a single-ref slice. Cost: one resolve call per (resolver, unbound
    // shared-key ref). The edges it returns are already in `best` (per-ref determinism), so
    // only the binding is recorded here.
    #[cfg(any(test, debug_assertions))]
    let mut collision_calls: usize = 0;
    for &(resolver_idx, bucket_id) in &collided {
        for &i in &buckets[bucket_id] {
            if bound[i] {
                continue;
            }
            let r = &refs[i];
            #[cfg(any(test, debug_assertions))]
            {
                collision_calls += 1;
            }
            let edges = resolvers[resolver_idx].resolve(std::slice::from_ref(r), index)?;
            if edges
                .iter()
                .any(|e| e.kind == r.kind && e.location.as_ref().is_some_and(|l| *l == r.location))
            {
                bound[i] = true;
            }
        }
    }

    let unresolved: Vec<UnresolvedRef> = refs
        .iter()
        .enumerate()
        .filter(|(i, _)| !bound[*i])
        .map(|(_, r)| r.clone())
        .collect();

    // Debug-only instrumentation (bucket-size histogram + collision-pass call count) for the
    // measurement protocol; silent unless WICKED_ESTATE_COVERAGE_DEBUG is set.
    #[cfg(any(test, debug_assertions))]
    if std::env::var_os("WICKED_ESTATE_COVERAGE_DEBUG").is_some() {
        let mut histogram: std::collections::BTreeMap<usize, usize> =
            std::collections::BTreeMap::new();
        for b in &buckets {
            *histogram.entry(b.len()).or_insert(0) += 1;
        }
        eprintln!(
            "coverage-debug: refs={} buckets={} bucket_size_histogram={:?} collision_calls={}",
            refs.len(),
            buckets.len(),
            histogram,
            collision_calls
        );
    }

    let resolved_edges: Vec<Edge> = best.into_values().collect();

    // Emit resolution counters (best-effort; telemetry failure must never abort resolution).
    {
        let sink = wicked_estate_observe::init_sink_from_env();
        let resource = wicked_estate_core::observability::Resource::service(
            "wicked_estate_resolve",
            env!("CARGO_PKG_VERSION"),
        );
        let scope =
            wicked_estate_core::observability::InstrumentationScope::new("wicked_estate.resolve");
        use wicked_estate_core::observability::*;
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;

        // Counter: resolved edges by tier.
        let mut tier_counts: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        for edge in &resolved_edges {
            let tier = edge.resolved_by.clone();
            *tier_counts.entry(tier).or_insert(0) += 1;
        }
        for (tier, count) in &tier_counts {
            let metric = Metric {
                name: "wicked_estate.resolve.resolved".to_string(),
                description: String::new(),
                unit: "1".to_string(),
                data: MetricData::Sum {
                    data_points: vec![NumberDataPoint {
                        attributes: vec![KeyValue::str("tier", tier.as_str())],
                        start_time_unix_nano: t,
                        time_unix_nano: t,
                        value: MetricValue::I64(*count),
                    }],
                    temporality: AggregationTemporality::Delta,
                    is_monotonic: true,
                },
            };
            if let Err(e) = sink.export_metrics(&resource, &scope, &[metric]) {
                eprintln!("telemetry: {e}");
            }
        }

        // Counter: unresolved refs — the same per-ref attribution the caller persists
        // (docs/ENGINE-CONTRACT.md §2.1), so the counter and the store can never disagree.
        let unresolved_count = unresolved.len() as i64;
        if unresolved_count > 0 {
            let metric = Metric {
                name: "wicked_estate.resolve.unresolved".to_string(),
                description: String::new(),
                unit: "1".to_string(),
                data: MetricData::Sum {
                    data_points: vec![NumberDataPoint {
                        attributes: vec![KeyValue::str("language", "unknown")],
                        start_time_unix_nano: t,
                        time_unix_nano: t,
                        value: MetricValue::I64(unresolved_count),
                    }],
                    temporality: AggregationTemporality::Delta,
                    is_monotonic: true,
                },
            };
            if let Err(e) = sink.export_metrics(&resource, &scope, &[metric]) {
                eprintln!("telemetry: {e}");
            }
        }
    }

    Ok(Resolution {
        edges: resolved_edges,
        site_edges,
        unresolved,
    })
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod default_import_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use wicked_estate_core::{
        Confidence, Descriptor, EdgeKind, Language, Location, Metadata, Node, NodeKind, Span,
        Symbol, SymbolId,
    };

    // ── shared test helpers ──────────────────────────────────────────────────

    fn sym(name: &str) -> SymbolId {
        Symbol::global("test", None, vec![Descriptor::method(name, None)]).id()
    }

    /// Minimal in-memory index for unit tests (avoids depending on wicked-estate-store).
    /// No family table — `language_family` stays the trait default (`None`), so the
    /// cross-family guard allows everything (the pre-guard behaviour existing tests pin).
    struct VecIndex(Vec<Node>);

    impl SymbolIndex for VecIndex {
        fn by_name(&self, name: &str) -> Vec<Node> {
            self.0.iter().filter(|n| n.name == name).cloned().collect()
        }
        fn get(&self, id: &SymbolId) -> Option<Node> {
            self.0.iter().find(|n| &n.symbol == id).cloned()
        }
        fn all_nodes(&self) -> wicked_estate_core::Result<Vec<Node>> {
            Ok(self.0.clone())
        }
    }

    impl VecIndex {
        /// The existing shape, named (FEAS-5).
        fn plain(nodes: Vec<Node>) -> Self {
            VecIndex(nodes)
        }
        /// Family-aware index for the D5 guard tests: `families` = (language, family) rows,
        /// mirroring what `languages.toml` provides in production.
        fn with_families(nodes: Vec<Node>, families: &[(&str, &str)]) -> FamilyIndex {
            FamilyIndex {
                inner: VecIndex(nodes),
                families: families
                    .iter()
                    .map(|(l, f)| (l.to_string(), f.to_string()))
                    .collect(),
            }
        }
    }

    /// VecIndex + a language→family table (overrides `language_family`).
    struct FamilyIndex {
        inner: VecIndex,
        families: std::collections::HashMap<String, String>,
    }

    impl SymbolIndex for FamilyIndex {
        fn by_name(&self, name: &str) -> Vec<Node> {
            self.inner.by_name(name)
        }
        fn get(&self, id: &SymbolId) -> Option<Node> {
            self.inner.get(id)
        }
        fn all_nodes(&self) -> wicked_estate_core::Result<Vec<Node>> {
            self.inner.all_nodes()
        }
        fn language_family(&self, language: &str) -> Option<String> {
            self.families.get(language).cloned()
        }
    }

    /// A node with an explicit language and a symbol id derived from `sym_tag` (so homonyms get
    /// distinct ids), kind `Function` unless overridden via [`node_kind_lang`].
    fn node_lang(sym_tag: &str, name: &str, file: &str, lang: &str) -> Node {
        node_kind_lang(sym_tag, name, file, lang, NodeKind::Function)
    }

    fn node_kind_lang(sym_tag: &str, name: &str, file: &str, lang: &str, kind: NodeKind) -> Node {
        Node::new(
            Symbol::global("test", None, vec![Descriptor::method(sym_tag, None)]).id(),
            kind,
            name,
            Language::new(lang),
            Location::new(file, Span::ZERO),
        )
    }

    fn node_at(name: &str, file: &str) -> Node {
        Node::new(
            sym(name),
            NodeKind::Function,
            name,
            Language::new("rust"),
            Location::new(file, Span::ZERO),
        )
    }

    fn node(name: &str) -> Node {
        node_at(name, "f.rs")
    }

    fn call_ref(from: &str, to_name: &str) -> UnresolvedRef {
        UnresolvedRef::new(
            sym(from),
            to_name,
            EdgeKind::Calls,
            Location::new("f.rs", Span::ZERO),
        )
    }

    fn assert_overload_resolution(resolver: &dyn Resolver) {
        let first = Node::new(
            SymbolId("test . . . I#m().".into()),
            NodeKind::Method,
            "m",
            Language::new("java"),
            Location::new("src/I.java", Span::ZERO),
        );
        let mut second = first.clone();
        second.symbol = SymbolId("test . . . I#m(+1).".into());
        let r = import_ref("caller", "src/Caller.java", "m", "./I");
        let index = VecIndex(vec![first.clone(), second.clone()]);
        let edges = resolver.resolve(std::slice::from_ref(&r), &index).unwrap();
        assert_eq!(edges.len(), 2, "{} must bind every overload", resolver.id());
        for target in [&first.symbol, &second.symbol] {
            let edge = edges.iter().find(|e| &e.target == target).unwrap();
            assert_eq!(edge.metadata.get("overloads"), Some(&serde_json::json!(2)));
            assert_eq!(edge.location.as_ref(), Some(&r.location));
        }

        let mut third = second.clone();
        third.symbol = SymbolId("test . . . I#m(+2).".into());
        let index = VecIndex(vec![second.clone(), third]);
        let edges = resolver.resolve(std::slice::from_ref(&r), &index).unwrap();
        assert_eq!(
            edges.len(),
            2,
            "a surviving overload family needs no base id"
        );

        let index = VecIndex(vec![first.clone()]);
        let edges = resolver.resolve(std::slice::from_ref(&r), &index).unwrap();
        assert_eq!(edges.len(), 1);
        assert!(!edges[0].metadata.contains_key("overloads"));

        // Another owner and a non-ordinal suffix are still separate definitions.
        for symbol in ["test . . . J#m().", "test . . . I#m(+type)."] {
            let mut unrelated = first.clone();
            unrelated.symbol = SymbolId(symbol.into());
            let index = VecIndex(vec![first.clone(), second.clone(), unrelated]);
            assert!(
                resolver
                    .resolve(std::slice::from_ref(&r), &index)
                    .unwrap()
                    .is_empty(),
                "{} must park unrelated same-name definitions: {symbol}",
                resolver.id(),
            );
        }
    }

    #[test]
    fn name_resolver_binds_every_overload_of_one_definition() {
        assert_overload_resolution(&NameResolver);
    }

    #[test]
    fn scoped_resolver_binds_every_overload_at_the_best_tier() {
        assert_overload_resolution(&ScopedNameResolver);
        let first = node_kind_lang("m", "m", "src/I.java", "java", NodeKind::Method);
        let mut second = first.clone();
        second.symbol = Symbol::global(
            "test",
            None,
            vec![Descriptor::method("m", Some("+1".into()))],
        )
        .id();
        let unrelated = node_kind_lang("other_m", "m", "other/J.java", "java", NodeKind::Method);
        let index = VecIndex(vec![first, second, unrelated]);
        let r = import_ref("caller", "src/I.java", "m", "./I");
        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 2, "only the best scope tier participates");
        assert!(edges.iter().all(|e| {
            e.metadata.get("scope").and_then(|v| v.as_str()) == Some("same-file")
                && e.metadata.get("overloads") == Some(&serde_json::json!(2))
        }));
    }

    #[test]
    fn import_map_resolver_binds_every_overload_in_the_module() {
        assert_overload_resolution(&ImportMapResolver);
    }

    // ── NameResolver tests ───────────────────────────────────────────────────

    #[test]
    fn resolves_unique_name_to_an_edge() {
        let index = VecIndex(vec![node("alpha"), node("beta")]);
        let edges = NameResolver
            .resolve(&[call_ref("alpha", "beta")], &index)
            .unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].source, sym("alpha"));
        assert_eq!(edges[0].target, sym("beta"));
        assert_eq!(edges[0].kind, EdgeKind::Calls);
        assert!((edges[0].confidence.get() - 0.6).abs() < 1e-6);
    }

    /// C1 (wicked-estate#207 review): a synthetic value-flow slot is never a name-resolution
    /// target. The node is a `Variable` (a kind `Calls` deliberately keeps for `const f = () =>
    /// …`) named with the bare source identifier, so without the `value_role` guard a local named
    /// `map` becomes the unique candidate for every `map(...)` call in the repo.
    #[test]
    fn mainframe_data_homonyms_are_not_call_targets() {
        // `COPY SHIPPGM` + `EXEC CICS LINK PROGRAM('SHIPPGM')`: the copybook node must not make the
        // program name ambiguous (it did with the old `cics_program` node, and would again here).
        let program = node_kind_lang(
            "hlasm",
            "SHIPPGM",
            "asm/SHIPPGM.asm",
            "hlasm",
            NodeKind::Module,
        );
        let copybook = node_kind_lang(
            "cobol-copybook",
            "SHIPPGM",
            "cpy/SHIPPGM.cpy",
            "cobol",
            NodeKind::Other("copybook".into()),
        );
        let table = node_kind_lang(
            "db2",
            "SHIPPGM",
            "cbl/A.cbl",
            "cobol",
            NodeKind::Other("db2_table".into()),
        );
        let idx = VecIndex::plain(vec![program.clone(), copybook, table]);
        let edges = NameResolver
            .resolve(&[call_ref("ORDPGM", "SHIPPGM")], &idx)
            .unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target, program.symbol);
    }

    #[test]
    fn value_flow_slots_are_never_resolution_targets() {
        let local = node_kind_lang(
            "local_map",
            "map",
            "src/takes.ts",
            "typescript",
            NodeKind::Variable,
        )
        .with_value_role("Local");
        let index = VecIndex(vec![node("caller"), local.clone()]);

        // Unique candidate, admissible kind, same family — only the marker can stop it.
        let edges = NameResolver
            .resolve(&[call_ref("caller", "map")], &index)
            .unwrap();
        assert!(
            edges.is_empty(),
            "a Calls ref must not bind to a synthetic value slot, got {edges:?}"
        );

        // Not Calls-specific: a value slot is a slot, not a definition, for every ref kind.
        for kind in [EdgeKind::Extends, EdgeKind::Imports, EdgeKind::References] {
            let r = UnresolvedRef::new(
                sym("caller"),
                "map",
                kind.clone(),
                Location::new("f.rs", Span::ZERO),
            );
            assert!(
                NameResolver.resolve(&[r], &index).unwrap().is_empty(),
                "{kind:?} ref must not bind to a synthetic value slot"
            );
        }

        // The same node WITHOUT the marker still resolves — the guard is the marker, not the kind.
        let mut real = local;
        real.metadata.clear();
        let index = VecIndex(vec![node("caller"), real]);
        assert_eq!(
            NameResolver
                .resolve(&[call_ref("caller", "map")], &index)
                .unwrap()
                .len(),
            1,
            "a real function-valued Variable binding must still resolve"
        );
    }

    #[test]
    fn skips_ambiguous_and_self_and_unknown() {
        // two "beta" defs → ambiguous → skip; a self-call → skip; unknown name → skip.
        let mut other_beta = node("beta");
        other_beta.symbol = sym("other_beta");
        let index = VecIndex(vec![node("alpha"), node("beta"), other_beta]);
        let refs = vec![
            call_ref("alpha", "beta"),  // ambiguous
            call_ref("alpha", "alpha"), // self
            call_ref("alpha", "ghost"), // unknown
        ];
        let edges = NameResolver.resolve(&refs, &index).unwrap();
        assert!(
            edges.is_empty(),
            "no confident edge should be emitted, got {}",
            edges.len()
        );
    }

    #[test]
    fn scoped_binding_survives_only_outside_its_winning_scope() {
        let mut edge = Edge::new(
            SymbolId("caller".into()),
            SymbolId("target".into()),
            EdgeKind::Calls,
            ResolutionTier::ImportMap,
            "scoped-name-resolver",
        );
        for scope in ["same-file", "local-binding"] {
            edge.metadata
                .insert("scope".into(), serde_json::json!(scope));
            assert!(scoped_binding_survives(&edge, "src/a.rs", &["other/b.rs"]));
            assert!(!scoped_binding_survives(&edge, "src/a.rs", &["src/a.rs"]));
        }
        edge.metadata
            .insert("scope".into(), serde_json::json!("same-dir"));
        assert!(scoped_binding_survives(&edge, "src/a.rs", &["other/b.rs"]));
        assert!(!scoped_binding_survives(&edge, "src/a.rs", &["src/b.rs"]));
        assert!(!scoped_binding_survives(&edge, "a.rs", &["b.rs"]));
        edge.metadata.clear();
        assert!(!scoped_binding_survives(&edge, "src/a.rs", &["other/b.rs"]));
        edge.metadata
            .insert("scope".into(), serde_json::json!("same-file"));
        edge.resolved_by = "name-resolver".into();
        assert!(!scoped_binding_survives(&edge, "src/a.rs", &["other/b.rs"]));
    }

    // ── ScopedNameResolver tests ─────────────────────────────────────────────

    /// Two `foo` definitions in different files; the reference is in `src/a.rs`.
    /// The `foo` defined in `src/a.rs` should win with scope = "same-file".
    #[test]
    fn same_file_candidate_wins_over_cross_file() {
        // Two distinct symbol ids for two `foo` defs.
        let foo_a = {
            let mut n = node_at("foo", "src/a.rs");
            // Give it a unique symbol id to distinguish from foo_b.
            n.symbol =
                Symbol::global("test", None, vec![Descriptor::method("foo_in_a", None)]).id();
            n
        };
        let foo_b = {
            let mut n = node_at("foo", "src/b.rs");
            n.symbol =
                Symbol::global("test", None, vec![Descriptor::method("foo_in_b", None)]).id();
            n
        };
        // The caller lives in src/a.rs.
        let caller = {
            let mut n = node_at("caller", "src/a.rs");
            n.symbol = Symbol::global("test", None, vec![Descriptor::method("caller", None)]).id();
            n
        };

        let index = VecIndex(vec![foo_a.clone(), foo_b.clone(), caller.clone()]);
        // Construct the ref with caller's actual symbol id.
        let r = UnresolvedRef {
            from: caller.symbol.clone(),
            raw_name: "foo".to_string(),
            kind: EdgeKind::Calls,
            location: Location::new("src/a.rs", Span::ZERO),
            hints: Default::default(),
        };

        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();

        assert_eq!(edges.len(), 1, "expected exactly one edge");
        assert_eq!(
            edges[0].target, foo_a.symbol,
            "should resolve to same-file foo"
        );
        assert!(
            (edges[0].confidence.get() - 0.65).abs() < 1e-6,
            "same-file confidence should be 0.65, got {}",
            edges[0].confidence.get()
        );
        assert_eq!(
            edges[0].metadata.get("scope").and_then(|v| v.as_str()),
            Some("same-file"),
            "metadata should record scope=same-file"
        );
    }

    /// Two `bar` definitions: one in same dir, one in a different dir.
    /// Same-dir candidate wins when there's no same-file candidate.
    #[test]
    fn same_dir_candidate_wins_over_cross_dir() {
        let bar_same_dir = {
            let mut n = node_at("bar", "src/util.rs");
            n.symbol =
                Symbol::global("test", None, vec![Descriptor::method("bar_util", None)]).id();
            n
        };
        let bar_other_dir = {
            let mut n = node_at("bar", "other/bar.rs");
            n.symbol =
                Symbol::global("test", None, vec![Descriptor::method("bar_other", None)]).id();
            n
        };
        let caller_sym =
            Symbol::global("test", None, vec![Descriptor::method("caller2", None)]).id();

        let index = VecIndex(vec![bar_same_dir.clone(), bar_other_dir]);
        // caller lives in src/main.rs (same dir "src" as bar_same_dir)
        let r = UnresolvedRef {
            from: caller_sym,
            raw_name: "bar".to_string(),
            kind: EdgeKind::Calls,
            location: Location::new("src/main.rs", Span::ZERO),
            hints: Default::default(),
        };

        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();

        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target, bar_same_dir.symbol);
        assert!(
            (edges[0].confidence.get() - 0.62).abs() < 1e-6,
            "same-dir confidence should be 0.62, got {}",
            edges[0].confidence.get()
        );
        assert_eq!(
            edges[0].metadata.get("scope").and_then(|v| v.as_str()),
            Some("same-dir")
        );
    }

    /// Two same-file candidates of the same name — still ambiguous, should be skipped.
    #[test]
    fn ambiguous_within_same_file_is_skipped() {
        let foo1 = {
            let mut n = node_at("foo", "src/a.rs");
            n.symbol = Symbol::global("test", None, vec![Descriptor::method("foo1", None)]).id();
            n
        };
        let foo2 = {
            let mut n = node_at("foo", "src/a.rs");
            n.symbol = Symbol::global("test", None, vec![Descriptor::method("foo2", None)]).id();
            n
        };
        let caller_sym =
            Symbol::global("test", None, vec![Descriptor::method("caller3", None)]).id();

        let index = VecIndex(vec![foo1, foo2]);
        let r = UnresolvedRef {
            from: caller_sym,
            raw_name: "foo".to_string(),
            kind: EdgeKind::Calls,
            location: Location::new("src/a.rs", Span::ZERO),
            hints: Default::default(),
        };

        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();
        assert!(
            edges.is_empty(),
            "truly ambiguous within same file should be skipped"
        );
    }

    /// Self-edges are never emitted.
    #[test]
    fn scoped_resolver_skips_self_edges() {
        let foo_sym = Symbol::global("test", None, vec![Descriptor::method("foo_self", None)]).id();
        let mut foo_node = node_at("foo", "src/a.rs");
        foo_node.symbol = foo_sym.clone();

        let index = VecIndex(vec![foo_node]);
        let r = UnresolvedRef {
            from: foo_sym,
            raw_name: "foo".to_string(),
            kind: EdgeKind::Calls,
            location: Location::new("src/a.rs", Span::ZERO),
            hints: Default::default(),
        };
        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();
        assert!(edges.is_empty(), "self-edge should not be emitted");
    }

    // ── resolve_all_with_coverage dedup tests ────────────────────────────────────────────────────

    /// resolve_all_with_coverage deduplicates by (source, target, kind) and keeps the MAX-confidence edge.
    #[test]
    fn resolve_all_keeps_max_confidence_edge() {
        // A unique `beta` in the index — both NameResolver and ScopedNameResolver will
        // resolve it, but ScopedNameResolver's edge carries confidence 0.65 (same-file),
        // while NameResolver emits 0.60.
        let beta_sym =
            Symbol::global("test", None, vec![Descriptor::method("beta_all", None)]).id();
        let alpha_sym =
            Symbol::global("test", None, vec![Descriptor::method("alpha_all", None)]).id();

        let mut beta_node = node_at("beta", "src/a.rs");
        beta_node.symbol = beta_sym.clone();
        let mut alpha_node = node_at("alpha", "src/a.rs");
        alpha_node.symbol = alpha_sym.clone();

        let index = VecIndex(vec![beta_node, alpha_node]);

        let r = UnresolvedRef {
            from: alpha_sym.clone(),
            raw_name: "beta".to_string(),
            kind: EdgeKind::Calls,
            location: Location::new("src/a.rs", Span::ZERO),
            hints: Default::default(),
        };

        let resolvers: &[&dyn Resolver] = &[&NameResolver, &ScopedNameResolver];
        let edges = resolve_all_with_coverage(resolvers, &[r], &index)
            .unwrap()
            .edges;

        // Exactly one deduplicated edge.
        assert_eq!(edges.len(), 1, "dedup should yield one edge");
        assert_eq!(edges[0].source, alpha_sym);
        assert_eq!(edges[0].target, beta_sym);

        // The ScopedNameResolver's same-file edge (0.65) wins over NameResolver's (0.60).
        assert!(
            edges[0].confidence.get() > 0.60 + 1e-6,
            "higher-confidence (scoped) edge should win, got {}",
            edges[0].confidence.get()
        );
    }

    // ── ImportMapResolver tests ──────────────────────────────────────────────

    /// Build an UnresolvedRef with an `imports` hint mapping `name` → `module_src`.
    fn import_ref(
        from_name: &str,
        from_file: &str,
        callee_name: &str,
        module_src: &str,
    ) -> UnresolvedRef {
        let mut hints = Metadata::new();
        let mut imports = serde_json::Map::new();
        imports.insert(
            callee_name.to_string(),
            serde_json::Value::String(module_src.to_string()),
        );
        hints.insert("imports".to_string(), serde_json::Value::Object(imports));
        let from_sym = Symbol::global("test", None, vec![Descriptor::method(from_name, None)]).id();
        UnresolvedRef {
            from: from_sym,
            raw_name: callee_name.to_string(),
            kind: EdgeKind::Calls,
            location: Location::new(from_file, Span::ZERO),
            hints,
        }
    }

    fn fn_node_at(name: &str, file: &str) -> Node {
        let sym = Symbol::global(
            "test",
            None,
            vec![Descriptor::method(format!("{name}_in_{file}"), None)],
        )
        .id();
        Node::new(
            sym,
            NodeKind::Function,
            name,
            Language::new("typescript"),
            Location::new(file, Span::ZERO),
        )
    }

    #[test]
    fn explicit_import_enumerates_structural_paths_and_keeps_exportless_file_priority_711() {
        let caller = node_lang("minimal_caller", "run", "src/main.js", "javascript");
        let target = node_lang("minimal_pick", "pick", "src/target.ts", "typescript");
        let mut reference = import_ref("minimal_caller", "src/main.js", "pick", "./target.js");
        reference.from = caller.symbol.clone();
        let mut index = VecIndex(vec![caller, target.clone()]);
        assert!(index.0.iter().all(|node| node.kind != NodeKind::File));

        let edges = ImportMapResolver
            .resolve(std::slice::from_ref(&reference), &index)
            .unwrap();
        assert_eq!(
            edges.len(),
            1,
            "structural paths must support a minimal index"
        );
        let edge = &edges[0];
        assert_eq!(edge.source, reference.from);
        assert_eq!(edge.target, target.symbol);
        assert_eq!(edge.kind, EdgeKind::Calls);
        assert_eq!(edge.location.as_ref(), Some(&reference.location));
        assert_eq!(edge.resolved_by, "import-map-resolver");
        assert_eq!(edge.confidence, Confidence::new(0.63));
        assert_eq!(
            edge.metadata.get("via"),
            Some(&serde_json::json!("import-map"))
        );

        // A real File node is still file-existence evidence when it has no matching definition.
        index.0.push(Node::new(
            Symbol::file("src/target.js").id(),
            NodeKind::File,
            "target.js",
            Language::new("javascript"),
            Location::new("src/target.js", Span::ZERO),
        ));
        // 0.39.1 parity, Known limit W5: the existing exportless file allows name-tier fallback.
        // This raw resolver seam returns both tiers; the production pipeline deduplicates them.
        let fallback = ImportMapResolver
            .resolve(std::slice::from_ref(&reference), &index)
            .unwrap();
        assert_eq!(fallback.len(), 2, "both released name tiers: {fallback:?}");
        for (resolver, confidence, scope) in [
            ("name-resolver", 0.6, None),
            ("scoped-name-resolver", 0.62, Some("same-dir")),
        ] {
            let matched: Vec<_> = fallback
                .iter()
                .filter(|edge| edge.resolved_by == resolver)
                .collect();
            assert_eq!(matched.len(), 1);
            let edge = matched[0];
            assert_eq!(edge.source, reference.from);
            assert_eq!(edge.target, target.symbol);
            assert_eq!(edge.kind, EdgeKind::Calls);
            assert_eq!(edge.location.as_ref(), Some(&reference.location));
            assert_eq!(edge.provenance, wicked_estate_core::Provenance::ImportMap);
            assert_eq!(edge.confidence, Confidence::new(confidence));
            assert_eq!(edge.metadata.get("scope").and_then(|v| v.as_str()), scope);
        }
    }

    #[test]
    fn name_tiers_skip_local_js_definitions_but_exact_binding_reaches_them() {
        let mut local = fn_node_at("Card", "src/caller.tsx");
        local
            .metadata
            .insert("js_scope".to_string(), serde_json::json!("local"));
        let index = VecIndex(vec![local.clone()]);
        let mut r = import_ref("Page", "src/caller.tsx", "Card", "./caller");
        for resolver in [
            &NameResolver as &dyn Resolver,
            &ScopedNameResolver,
            &ImportMapResolver,
        ] {
            assert!(
                resolver
                    .resolve(std::slice::from_ref(&r), &index)
                    .unwrap()
                    .is_empty(),
                "{} must exclude a local JS definition by name",
                resolver.id(),
            );
        }
        r.raw_name = format!("local-binding:Card:{}", local.symbol);
        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target, local.symbol);
        assert_eq!(edges[0].metadata["scope"], "local-binding");
    }

    #[test]
    fn local_js_definitions_stay_reachable_for_non_call_refs() {
        // The scope walk runs for calls only: a local class's `extends Local` keeps name
        // resolution (#495).
        let mut local = node_kind_lang("Local", "Local", "src/p.ts", "typescript", NodeKind::Class);
        local
            .metadata
            .insert("js_scope".to_string(), serde_json::json!("local"));
        let index = VecIndex(vec![local.clone()]);
        let mut r = import_ref("Child", "src/p.ts", "Local", "./p");
        r.kind = EdgeKind::Extends;
        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target, local.symbol);
    }

    #[test]
    fn name_tiers_filter_local_js_definitions_before_uniqueness() {
        let global = fn_node_at("Card", "src/caller.tsx");
        let mut local = global.clone();
        local.symbol =
            Symbol::global("test", None, vec![Descriptor::method("nested_Card", None)]).id();
        local
            .metadata
            .insert("js_scope".to_string(), serde_json::json!("local"));
        let index = VecIndex(vec![global.clone(), local]);
        let r = import_ref("Page", "src/caller.tsx", "Card", "./caller");
        for resolver in [
            &NameResolver as &dyn Resolver,
            &ScopedNameResolver,
            &ImportMapResolver,
        ] {
            let edges = resolver.resolve(std::slice::from_ref(&r), &index).unwrap();
            assert_eq!(
                edges.len(),
                1,
                "{} must filter before uniqueness",
                resolver.id(),
            );
            assert_eq!(edges[0].target, global.symbol);
        }
    }

    #[test]
    fn import_alias_excludes_local_js_for_original_and_export_alias() {
        let mut original = fn_node_at("Actual", "src/a.tsx");
        original
            .metadata
            .insert("js_scope".to_string(), serde_json::json!("local"));
        let mut fallback = fn_node_at("Card", "src/a.tsx");
        let mut r = import_ref("Page", "src/caller.tsx", "Card", "./a");
        r.raw_name = "import-alias:Card:Actual".to_string();
        let index = VecIndex(vec![original.clone(), fallback.clone()]);
        let edges = ImportMapResolver
            .resolve(std::slice::from_ref(&r), &index)
            .unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target, fallback.symbol);

        fallback
            .metadata
            .insert("js_scope".to_string(), serde_json::json!("local"));
        let index = VecIndex(vec![original, fallback]);
        assert!(ImportMapResolver.resolve(&[r], &index).unwrap().is_empty());
    }

    #[test]
    fn import_alias_binds_only_inside_its_module_with_export_alias_fallback() {
        let original = fn_node_at("Actual", "src/a.tsx");
        let local = fn_node_at("Card", "src/a.tsx");
        let global_original = fn_node_at("Actual", "src/caller.tsx");
        let global_local = fn_node_at("Card", "src/other.tsx");
        let mut r = import_ref("Page", "src/caller.tsx", "Card", "./a");
        r.raw_name = "import-alias:Card:Actual".to_string();

        for (module_nodes, expected) in [
            (
                vec![original.clone(), local.clone()],
                Some(original.symbol.clone()),
            ),
            (vec![local.clone()], Some(local.symbol.clone())),
            (vec![], None),
        ] {
            let mut nodes = vec![global_original.clone(), global_local.clone()];
            nodes.extend(module_nodes);
            let index = VecIndex(nodes);
            // Name-only tiers must not produce a second, unrelated edge.
            let edges = resolve_all_with_coverage(
                &[
                    &NameResolver,
                    &ScopedNameResolver,
                    &ImportMapResolver,
                    &InfraResolver,
                ],
                std::slice::from_ref(&r),
                &index,
            )
            .unwrap()
            .edges;
            assert_eq!(edges.len(), usize::from(expected.is_some()));
            if let Some(target) = expected {
                assert_eq!(edges[0].target, target);
                assert_eq!(edges[0].resolved_by, "import-map-resolver");
            }
        }

        // Persisted refs retain the encoding but lose the hints. Neither homonym may bind.
        r.hints.clear();
        let index = VecIndex(vec![original, local, global_original, global_local]);
        let edges = resolve_all_with_coverage(
            &[
                &NameResolver,
                &ScopedNameResolver,
                &ImportMapResolver,
                &InfraResolver,
            ],
            &[r],
            &index,
        )
        .unwrap()
        .edges;
        assert!(edges.is_empty());
    }

    #[test]
    fn import_alias_ambiguity_does_not_fall_back_to_local_name() {
        let first = fn_node_at("Actual", "src/a.tsx");
        let second = fn_node_at("Actual", "src/a/index.tsx");
        let local = fn_node_at("Card", "src/a.tsx");
        let index = VecIndex(vec![first, second, local]);
        let mut r = import_ref("Page", "src/caller.tsx", "Card", "./a");
        r.raw_name = "import-alias:Card:Actual".to_string();
        assert!(ImportMapResolver.resolve(&[r], &index).unwrap().is_empty());
    }

    #[test]
    fn import_alias_preserves_candidate_filters_for_both_names() {
        let caller = fn_node_at("Page", "src/caller.tsx");
        for name in ["Actual", "Card"] {
            let target = fn_node_at(name, "src/a.tsx");
            let mut non_callable = target.clone();
            non_callable.kind = NodeKind::Class;
            let mut inadmissible = target.clone();
            inadmissible.kind = NodeKind::Import;
            let mut other_family = target.clone();
            other_family.language = Language::new("python");
            let mut self_target = target;
            self_target.symbol = caller.symbol.clone();
            for rejected in [non_callable, inadmissible, other_family, self_target] {
                let mut r = import_ref("Page", "src/caller.tsx", "Card", "./a");
                r.raw_name = "import-alias:Card:Actual".to_string();
                r.from = caller.symbol.clone();
                let index = VecIndex::with_families(
                    vec![caller.clone(), rejected],
                    &[("typescript", "javascript"), ("python", "python")],
                );
                assert!(ImportMapResolver.resolve(&[r], &index).unwrap().is_empty());
            }
        }
    }

    #[test]
    fn encoded_import_alias_cannot_bind_an_arbitrarily_named_node() {
        let r = import_ref("Page", "src/caller.tsx", "import-alias:Card:Actual", "./a");
        for target in [
            fn_node_at(&r.raw_name, "src/a.tsx"),
            resource_node(&r.raw_name),
        ] {
            let index = VecIndex(vec![target]);
            for resolver in [
                &NameResolver as &dyn Resolver,
                &ScopedNameResolver,
                &InfraResolver,
            ] {
                assert!(
                    resolver
                        .resolve(std::slice::from_ref(&r), &index)
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    /// Core scenario: `a.ts` imports `helper` from `./b`, calls `helper()`.
    /// `helper` is defined in `b.ts` and also (unrelated) in `c.ts`.
    /// ImportMapResolver must choose the `b.ts` definition, not `c.ts`.
    #[test]
    fn import_map_resolver_binds_to_imported_file_not_unrelated() {
        let helper_b = fn_node_at("helper", "src/b.ts");
        let helper_c = fn_node_at("helper", "src/c.ts");
        let index = VecIndex(vec![helper_b.clone(), helper_c.clone()]);

        // a.ts imports helper from ./b and calls it
        let r = import_ref("main_a", "src/a.ts", "helper", "./b");

        let edges = ImportMapResolver.resolve(&[r], &index).unwrap();
        assert_eq!(
            edges.len(),
            1,
            "expected exactly one edge, got {}",
            edges.len()
        );
        assert_eq!(
            edges[0].target, helper_b.symbol,
            "should resolve to helper in b.ts (import-scoped), not c.ts"
        );
        assert_eq!(
            edges[0].metadata.get("via").and_then(|v| v.as_str()),
            Some("import-map"),
            "edge should carry via=import-map metadata"
        );
        // Confidence should be set (the import-map boost)
        assert!(
            edges[0].confidence.get() > 0.6 - 1e-6,
            "import-map confidence should be >= 0.6, got {}",
            edges[0].confidence.get()
        );
    }

    /// When the name is not in hints["imports"], ImportMapResolver skips.
    #[test]
    fn import_map_resolver_skips_when_name_not_in_hint() {
        let helper = fn_node_at("helper", "src/b.ts");
        let index = VecIndex(vec![helper]);

        // ref for `doSomething` but imports only map `helper`
        let _r = import_ref("main_a", "src/a.ts", "doSomething", "./b");
        // But doSomething is not in the imports map — we built a map with "doSomething"→"./b"
        // Actually the helper above builds the map with the callee_name, so let's use a diff ref.
        // Build a ref where the name is not in the imports map.
        let mut hints = Metadata::new();
        let mut imports = serde_json::Map::new();
        imports.insert(
            "helper".to_string(),
            serde_json::Value::String("./b".to_string()),
        );
        hints.insert("imports".to_string(), serde_json::Value::Object(imports));
        let from_sym =
            Symbol::global("test", None, vec![Descriptor::method("main_a_skip", None)]).id();
        let r = UnresolvedRef {
            from: from_sym,
            raw_name: "doSomething".to_string(), // NOT in imports map
            kind: EdgeKind::Calls,
            location: Location::new("src/a.ts", Span::ZERO),
            hints,
        };

        let edges = ImportMapResolver.resolve(&[r], &index).unwrap();
        assert!(
            edges.is_empty(),
            "resolver should skip refs not in the import map; got {}",
            edges.len()
        );
    }

    /// When hints["imports"] is absent, ImportMapResolver skips (leaves for other resolvers).
    #[test]
    fn import_map_resolver_skips_refs_without_hints() {
        let helper = fn_node_at("helper", "src/b.ts");
        let index = VecIndex(vec![helper]);

        // A plain call ref with no hints (e.g. produced by older extraction).
        let r = call_ref("main_a", "helper");
        let edges = ImportMapResolver.resolve(&[r], &index).unwrap();
        assert!(
            edges.is_empty(),
            "no hints → ImportMapResolver should skip; got {}",
            edges.len()
        );
    }

    /// Self-edges are never emitted even with a matching import map.
    #[test]
    fn import_map_resolver_skips_self_edges() {
        let from_sym =
            Symbol::global("test", None, vec![Descriptor::method("helper_self", None)]).id();
        let mut helper_node = fn_node_at("helper", "src/b.ts");
        helper_node.symbol = from_sym.clone();
        let index = VecIndex(vec![helper_node]);

        let mut hints = Metadata::new();
        let mut imports = serde_json::Map::new();
        imports.insert(
            "helper".to_string(),
            serde_json::Value::String("./b".to_string()),
        );
        hints.insert("imports".to_string(), serde_json::Value::Object(imports));

        let r = UnresolvedRef {
            from: from_sym,
            raw_name: "helper".to_string(),
            kind: EdgeKind::Calls,
            location: Location::new("src/b.ts", Span::ZERO),
            hints,
        };
        let edges = ImportMapResolver.resolve(&[r], &index).unwrap();
        assert!(edges.is_empty(), "self-edge must not be emitted");
    }

    /// Bare module name (non-relative) matches by suffix on candidate file path.
    #[test]
    fn import_map_resolver_bare_module_suffix_match() {
        let helper = fn_node_at("compute", "packages/math/src/index.ts");
        let other = fn_node_at("compute", "packages/other/index.ts");
        let index = VecIndex(vec![helper.clone(), other]);

        // Import from bare "math" package — should match `packages/math/src/index.ts` suffix.
        // Actually the file path after stripping ext and /index: packages/math/src
        // bare module "math" — ends with "math"? "packages/math/src" ends with "math/src" not "math"
        // Let's use a simpler file path.
        let helper2 = fn_node_at("fmt", "vendor/fmt/lib.ts");
        let index2 = VecIndex(vec![helper2.clone()]);

        let r = import_ref("main", "src/a.ts", "fmt", "fmt");
        let edges = ImportMapResolver.resolve(&[r], &index2).unwrap();
        // "vendor/fmt/lib" stem — "fmt" matches if cand_stem ends with "/fmt" (no) or == "fmt" (no).
        // This is a package directory match: bare "fmt" matches "vendor/fmt/lib" ?
        // Actually our current matching requires the stem (sans ext, sans /index) to end with "/fmt"
        // or equal "fmt". "vendor/fmt/lib" → strip ext → "vendor/fmt/lib", no "/index" to strip.
        // "vendor/fmt/lib".ends_with("/fmt") = false. So this won't match — correct behavior.
        // Let's use a file that IS a direct match.
        let helper3 = fn_node_at("parse", "fmt.ts");
        let index3 = VecIndex(vec![helper3.clone()]);
        let r3 = import_ref("main", "src/a.ts", "parse", "fmt");
        let edges3 = ImportMapResolver.resolve(&[r3], &index3).unwrap();
        // "fmt.ts" → stem "fmt", matches bare module "fmt" exactly. Should resolve.
        assert_eq!(
            edges3.len(),
            1,
            "bare module 'fmt' should match file 'fmt.ts' (stem equality)"
        );
        let _ = (edges, index); // suppress unused warnings
    }

    /// `resolve_all_with_coverage` with ImportMapResolver in the slice: import-scoped edge wins over name-only.
    #[test]
    fn resolve_all_with_import_map_resolver_wins_over_name_only() {
        // Two `process` functions: one in b.ts, one in c.ts.
        // a.ts imports `process` from `./b` and calls it.
        // ScopedNameResolver (cross-file, conf 0.60) would be ambiguous.
        // ImportMapResolver should resolve unambiguously to b.ts (conf 0.63).
        let process_b = fn_node_at("process", "src/b.ts");
        let process_c = fn_node_at("process", "src/c.ts");
        let index = VecIndex(vec![process_b.clone(), process_c]);

        let r = import_ref("main_a", "src/a.ts", "process", "./b");

        let resolvers: &[&dyn wicked_estate_core::Resolver] =
            &[&NameResolver, &ScopedNameResolver, &ImportMapResolver];
        let edges = resolve_all_with_coverage(resolvers, &[r], &index)
            .unwrap()
            .edges;

        assert_eq!(edges.len(), 1, "expected exactly one deduplicated edge");
        assert_eq!(
            edges[0].target, process_b.symbol,
            "ImportMapResolver should have picked process in b.ts"
        );
        assert_eq!(
            edges[0].metadata.get("via").and_then(|v| v.as_str()),
            Some("import-map"),
        );
    }

    /// resolve_all_with_coverage with two independent (source,target,kind) edges keeps both.
    #[test]
    fn resolve_all_preserves_distinct_edges() {
        let a_sym = Symbol::global("test", None, vec![Descriptor::method("ra", None)]).id();
        let b_sym = Symbol::global("test", None, vec![Descriptor::method("rb", None)]).id();
        let c_sym = Symbol::global("test", None, vec![Descriptor::method("rc", None)]).id();

        let mut a_node = node("ra");
        a_node.symbol = a_sym.clone();
        let mut b_node = node("rb");
        b_node.symbol = b_sym.clone();
        let mut c_node = node("rc");
        c_node.symbol = c_sym.clone();

        let index = VecIndex(vec![a_node, b_node, c_node]);

        // a calls b (unique), a calls c (unique) — two distinct edges.
        let refs = vec![
            UnresolvedRef {
                from: a_sym.clone(),
                raw_name: "rb".to_string(),
                kind: EdgeKind::Calls,
                location: Location::new("f.rs", Span::ZERO),
                hints: Default::default(),
            },
            UnresolvedRef {
                from: a_sym.clone(),
                raw_name: "rc".to_string(),
                kind: EdgeKind::Calls,
                location: Location::new("f.rs", Span::ZERO),
                hints: Default::default(),
            },
        ];

        let resolvers: &[&dyn Resolver] = &[&NameResolver];
        let mut edges = resolve_all_with_coverage(resolvers, &refs, &index)
            .unwrap()
            .edges;
        edges.sort_by_key(|e| e.target.0.clone());

        assert_eq!(edges.len(), 2, "two distinct edges should be preserved");
    }

    /// Confidence values injected by a mock resolver override lower ones from a real resolver.
    #[test]
    fn resolve_all_higher_confidence_wins_regardless_of_resolver_order() {
        // Build two resolvers that emit the same (source, target, Calls) edge but with
        // different confidences via a hand-crafted edge approach: we use a tiny mock.
        struct MockResolver {
            conf: f32,
            id_str: &'static str,
        }
        impl Resolver for MockResolver {
            fn id(&self) -> &str {
                self.id_str
            }
            fn tier(&self) -> ResolutionTier {
                ResolutionTier::ImportMap
            }
            fn resolve(
                &self,
                _refs: &[UnresolvedRef],
                _index: &dyn SymbolIndex,
            ) -> Result<Vec<Edge>> {
                let src =
                    Symbol::global("test", None, vec![Descriptor::method("mock_src", None)]).id();
                let tgt =
                    Symbol::global("test", None, vec![Descriptor::method("mock_tgt", None)]).id();
                let mut e = Edge::new(
                    src,
                    tgt,
                    EdgeKind::Calls,
                    ResolutionTier::ImportMap,
                    self.id_str,
                );
                e.confidence = Confidence::new(self.conf);
                Ok(vec![e])
            }
        }

        let high = MockResolver {
            conf: 0.9,
            id_str: "high",
        };
        let low = MockResolver {
            conf: 0.3,
            id_str: "low",
        };
        let index = VecIndex(vec![]);

        // Run low-confidence first.
        let resolvers_lo_hi: &[&dyn Resolver] = &[&low, &high];
        let edges = resolve_all_with_coverage(resolvers_lo_hi, &[], &index)
            .unwrap()
            .edges;
        assert_eq!(edges.len(), 1);
        assert!(
            (edges[0].confidence.get() - 0.9).abs() < 1e-6,
            "high-conf should win"
        );

        // Run high-confidence first.
        let resolvers_hi_lo: &[&dyn Resolver] = &[&high, &low];
        let edges2 = resolve_all_with_coverage(resolvers_hi_lo, &[], &index)
            .unwrap()
            .edges;
        assert_eq!(edges2.len(), 1);
        assert!(
            (edges2[0].confidence.get() - 0.9).abs() < 1e-6,
            "high-conf should still win"
        );
    }

    // ── InfraResolver tests ──────────────────────────────────────────────────

    /// Build a resource node mimicking what tfstate/CFN extractors emit.
    ///
    /// `name` is the terraform address or CFN logical id.
    /// The symbol uses `Symbol::synthetic("tfstate", name)` matching TfstateCollector.
    fn resource_node(name: &str) -> Node {
        let sym = Symbol::synthetic("tfstate", name).id();
        Node::new(
            sym,
            NodeKind::Other("resource".to_string()),
            name,
            Language::new("tfstate"),
            Location::new(name, Span::ZERO),
        )
    }

    /// Build the `SymbolId` for a resource node, matching `resource_node` above.
    fn resource_sym(name: &str) -> SymbolId {
        Symbol::synthetic("tfstate", name).id()
    }

    /// Build an `UnresolvedRef` representing a tfstate `depends_on` reference.
    ///
    /// `from_addr` is the dependent resource address; `target_addr` is the raw dependency name.
    fn depends_on_ref(from_addr: &str, target_addr: &str) -> UnresolvedRef {
        UnresolvedRef::new(
            resource_sym(from_addr),
            target_addr,
            EdgeKind::Other("depends_on".to_string()),
            Location::new(from_addr, Span::ZERO),
        )
    }

    #[test]
    fn explicit_import_missing_file_does_not_bind_an_unrelated_infra_resource_711() {
        let caller = node_lang("infra_import_caller", "run", "src/main.js", "javascript");
        let target = resource_node("pick");
        let dependent = resource_node("consumer");
        let index = VecIndex(vec![caller.clone(), target.clone(), dependent.clone()]);
        let mut imported = import_ref(
            "infra_import_caller",
            "src/main.js",
            "pick",
            "./lib/target.js",
        );
        imported.from = caller.symbol.clone();
        assert!(
            index
                .all_nodes()
                .unwrap()
                .iter()
                .all(|node| node.location.file != "src/lib/target.js"),
            "the intended explicit-import file is absent"
        );
        assert_eq!(index.by_name("pick").len(), 1);
        assert!(
            InfraResolver
                .resolve(std::slice::from_ref(&imported), &index)
                .unwrap()
                .is_empty(),
            "an exclusive resource-name match cannot override an explicit JavaScript import"
        );

        // The same resource remains a valid declared infrastructure dependency. Running both
        // refs together makes an unconditional refusal fail this control as well.
        let dependency = depends_on_ref("consumer", "pick");
        let edges = InfraResolver
            .resolve(&[imported, dependency.clone()], &index)
            .unwrap();
        assert_eq!(edges.len(), 1);
        let edge = &edges[0];
        assert_eq!(edge.source, dependent.symbol);
        assert_eq!(edge.target, target.symbol);
        assert_eq!(edge.kind, dependency.kind);
        assert_eq!(edge.location.as_ref(), Some(&dependency.location));
        assert_eq!(edge.resolved_by, "infra-resolver");
        assert_eq!(edge.confidence, Confidence::new(1.0));
        assert_eq!(edge.provenance, wicked_estate_core::Provenance::Parsed);
    }

    /// Core scenario (W9.4): `aws_eip.ip` depends_on `aws_instance.web`.
    ///
    /// Both nodes are in the index. The resolver should emit exactly one
    /// `EdgeKind::Other("depends_on")` edge from `aws_eip.ip` → `aws_instance.web`.
    #[test]
    fn infra_resolver_emits_depends_on_edge_for_matching_resource() {
        let web = resource_node("aws_instance.web");
        let eip = resource_node("aws_eip.ip");
        let index = VecIndex(vec![web.clone(), eip.clone()]);

        let r = depends_on_ref("aws_eip.ip", "aws_instance.web");
        let edges = InfraResolver.resolve(&[r], &index).unwrap();

        assert_eq!(
            edges.len(),
            1,
            "expected exactly one edge, got {}",
            edges.len()
        );
        assert_eq!(
            edges[0].source,
            resource_sym("aws_eip.ip"),
            "source must be the dependent"
        );
        assert_eq!(
            edges[0].target,
            resource_sym("aws_instance.web"),
            "target must be the dependency"
        );
        assert_eq!(
            edges[0].kind,
            EdgeKind::Other("depends_on".to_string()),
            "edge kind must be depends_on"
        );
        // ResolutionTier::Parsed → confidence 1.0.
        assert!(
            (edges[0].confidence.get() - 1.0).abs() < 1e-6,
            "Parsed tier must give confidence 1.0, got {}",
            edges[0].confidence.get()
        );
        assert_eq!(edges[0].resolved_by, "infra-resolver");
    }

    /// Blast-radius direction invariant (ADR-001):
    /// `source = dependent`, `target = dependency`.
    /// Blast-radius on `aws_instance.web` must return `aws_eip.ip` as a dependent.
    #[test]
    fn infra_resolver_edge_direction_source_is_dependent() {
        let web = resource_node("aws_instance.web");
        let eip = resource_node("aws_eip.ip");
        let index = VecIndex(vec![web.clone(), eip.clone()]);

        let r = depends_on_ref("aws_eip.ip", "aws_instance.web");
        let edges = InfraResolver.resolve(&[r], &index).unwrap();

        assert_eq!(edges.len(), 1);
        // Blast-radius query: find edges where target == aws_instance.web.
        // The dependent (aws_eip.ip) is found as the source.
        assert_eq!(
            edges[0].target,
            resource_sym("aws_instance.web"),
            "target must be aws_instance.web for blast-radius to work"
        );
        assert_eq!(
            edges[0].source,
            resource_sym("aws_eip.ip"),
            "source (dependent) must be aws_eip.ip"
        );
    }

    /// Non-matching ref (the raw_name names a resource that is NOT in the index) is skipped.
    #[test]
    fn infra_resolver_skips_non_matching_ref() {
        let web = resource_node("aws_instance.web");
        let index = VecIndex(vec![web]);

        // This ref targets "aws_vpc.external" which is not in the index.
        let r = depends_on_ref("aws_instance.web", "aws_vpc.external");
        let edges = InfraResolver.resolve(&[r], &index).unwrap();

        assert!(
            edges.is_empty(),
            "ref to unknown resource must be skipped; got {} edges",
            edges.len()
        );
    }

    /// A code ref (raw_name matches a Function node) is not picked up by InfraResolver.
    #[test]
    fn infra_resolver_does_not_fire_on_code_refs() {
        // The index has both a Function node and no resource node named "helper".
        let fn_node = node("helper"); // NodeKind::Function (from the shared test helpers above)
        let index = VecIndex(vec![fn_node]);

        let r = call_ref("caller", "helper"); // EdgeKind::Calls, resolves to a code node
        let edges = InfraResolver.resolve(&[r], &index).unwrap();

        assert!(
            edges.is_empty(),
            "InfraResolver must not fire on refs that resolve only to code nodes; got {} edges",
            edges.len()
        );
    }

    /// Self-edges are never emitted (resource referencing itself).
    #[test]
    fn infra_resolver_skips_self_edges() {
        let web = resource_node("aws_instance.web");
        let index = VecIndex(vec![web]);

        // The from symbol is the same as the target resource.
        let r = UnresolvedRef::new(
            resource_sym("aws_instance.web"),
            "aws_instance.web",
            EdgeKind::Other("depends_on".to_string()),
            Location::new("aws_instance.web", Span::ZERO),
        );
        let edges = InfraResolver.resolve(&[r], &index).unwrap();

        assert!(
            edges.is_empty(),
            "self-edge must not be emitted; got {} edges",
            edges.len()
        );
    }

    /// Ambiguous resource names (two resource nodes with the same name) are skipped.
    #[test]
    fn infra_resolver_skips_ambiguous_resource_names() {
        // Two resource nodes with the same name "aws_instance.web" — ambiguous.
        let web1 = {
            let mut n = resource_node("aws_instance.web");
            n.symbol = Symbol::synthetic("tfstate", "aws_instance.web[0]").id();
            n
        };
        let web2 = {
            let mut n = resource_node("aws_instance.web");
            n.symbol = Symbol::synthetic("tfstate", "aws_instance.web[1]").id();
            n
        };
        let eip = resource_node("aws_eip.ip");
        let index = VecIndex(vec![web1, web2, eip.clone()]);

        let r = depends_on_ref("aws_eip.ip", "aws_instance.web");
        let edges = InfraResolver.resolve(&[r], &index).unwrap();

        assert!(
            edges.is_empty(),
            "ambiguous resource name must be skipped; got {} edges",
            edges.len()
        );
    }

    /// CFN-style ref: `from` is a file-scope symbol (not a resource node), but `raw_name`
    /// resolves exclusively to a resource node. InfraResolver must still bind it.
    #[test]
    fn infra_resolver_binds_cfn_ref_from_file_symbol_to_resource() {
        // Simulate a CFN file symbol (the `from` in CFN !Ref extraction).
        let file_sym = Symbol::file("template.yaml").id();
        let web_resource = resource_node("WebServer");

        // The index does NOT contain the file node itself, but that's fine —
        // `index.get(&file_sym)` will return None, so `from_is_resource = false`.
        // Since the raw_name resolves ONLY to resource nodes (no code nodes),
        // InfraResolver must act.
        let index = VecIndex(vec![web_resource.clone()]);

        let r = UnresolvedRef::new(
            file_sym,
            "WebServer",
            EdgeKind::Calls, // CFN extractor uses Calls as proxy for !Ref
            Location::new("template.yaml", Span::ZERO),
        );
        let edges = InfraResolver.resolve(&[r], &index).unwrap();

        assert_eq!(
            edges.len(),
            1,
            "CFN !Ref must be bound to the resource node; got {} edges",
            edges.len()
        );
        assert_eq!(
            edges[0].target,
            resource_sym("WebServer"),
            "target must be the WebServer resource"
        );
        assert_eq!(
            edges[0].kind,
            EdgeKind::Calls,
            "edge kind must preserve the ref's kind"
        );
    }

    /// When raw_name hits BOTH a code node and a resource node, InfraResolver skips
    /// (leaves for code resolvers + future precise IaC tier).
    #[test]
    fn infra_resolver_skips_mixed_code_and_resource_candidates() {
        // A function named "helper" AND a resource named "helper".
        let code_helper = node("helper"); // NodeKind::Function
        let resource_helper = resource_node("helper"); // NodeKind::Other("resource")
        let index = VecIndex(vec![code_helper, resource_helper]);

        // from is NOT a resource (code caller).
        let r = call_ref("caller", "helper");
        let edges = InfraResolver.resolve(&[r], &index).unwrap();

        assert!(
            edges.is_empty(),
            "mixed code+resource candidates must be skipped; got {} edges",
            edges.len()
        );
    }

    /// resolve_all_with_coverage with InfraResolver: infra edges are kept, code edges are kept,
    /// no cross-contamination.
    #[test]
    fn resolve_all_with_infra_resolver_keeps_both_infra_and_code_edges() {
        // Code graph: alpha calls beta (unique function).
        let beta = node("beta");
        let alpha = node("alpha");

        // Infra graph: aws_eip.ip depends_on aws_instance.web.
        let web = resource_node("aws_instance.web");
        let eip = resource_node("aws_eip.ip");

        let index = VecIndex(vec![beta.clone(), alpha.clone(), web.clone(), eip.clone()]);

        let refs = vec![
            call_ref("alpha", "beta"),                        // code ref
            depends_on_ref("aws_eip.ip", "aws_instance.web"), // infra ref
        ];

        let resolvers: &[&dyn Resolver] = &[&NameResolver, &InfraResolver];
        let mut edges = resolve_all_with_coverage(resolvers, &refs, &index)
            .unwrap()
            .edges;
        edges.sort_by_key(|e| e.source.0.clone());

        assert_eq!(
            edges.len(),
            2,
            "expected one code edge + one infra edge; got {}",
            edges.len()
        );
        // The code edge (alpha → beta) was resolved by NameResolver.
        let code_edge = edges.iter().find(|e| e.kind == EdgeKind::Calls).unwrap();
        assert_eq!(code_edge.source, sym("alpha"));
        assert_eq!(code_edge.target, sym("beta"));

        // The infra edge (aws_eip.ip → aws_instance.web) was resolved by InfraResolver.
        let infra_edge = edges
            .iter()
            .find(|e| e.kind == EdgeKind::Other("depends_on".to_string()))
            .unwrap();
        assert_eq!(infra_edge.source, resource_sym("aws_eip.ip"));
        assert_eq!(infra_edge.target, resource_sym("aws_instance.web"));
        assert!(
            (infra_edge.confidence.get() - 1.0).abs() < 1e-6,
            "infra edge confidence must be 1.0"
        );
    }

    // ── RulesBridgeResolver tests ─────────────────────────────────────────────

    /// Build a RuleSet node mimicking what the rules engine extractor emits.
    fn ruleset_node(name: &str, scheme: &str) -> Node {
        let id = Symbol::synthetic(scheme, name).id();
        Node::new(
            id,
            NodeKind::RuleSet,
            name,
            Language::new(scheme),
            Location::new(name, Span::ZERO),
        )
    }

    fn ruleset_sym(name: &str, scheme: &str) -> SymbolId {
        Symbol::synthetic(scheme, name).id()
    }

    /// An `UnresolvedRef` emitted by `ExtraEdgeExtractor` when it detects a rules engine call.
    fn rules_engine_ref(from_name: &str, scheme: &str) -> UnresolvedRef {
        UnresolvedRef::new(
            sym(from_name),
            format!("rules-engine:{scheme}"),
            EdgeKind::InvokedBy,
            Location::new("Caller.java", Span::ZERO),
        )
    }

    /// Happy path (W15.13): a code file node emits a "rules-engine:odm" ref → one InvokedBy
    /// edge is produced pointing to the RuleSet node in the index.
    #[test]
    fn rules_bridge_resolver_emits_invoked_by_edges() {
        let rs = ruleset_node("LoanApproval", "odm");
        // File node — the referencing side (not a RuleSet itself).
        let file_node = Node::new(
            sym("Caller"),
            NodeKind::File,
            "Caller",
            Language::new("java"),
            Location::new("Caller.java", Span::ZERO),
        );
        let index = VecIndex(vec![file_node, rs.clone()]);

        let r = rules_engine_ref("Caller", "odm");
        let edges = RulesBridgeResolver.resolve(&[r], &index).unwrap();

        assert_eq!(
            edges.len(),
            1,
            "expected exactly 1 InvokedBy edge, got {}",
            edges.len()
        );
        assert_eq!(
            edges[0].source,
            sym("Caller"),
            "source must be the call site"
        );
        assert_eq!(
            edges[0].target,
            ruleset_sym("LoanApproval", "odm"),
            "target must be the RuleSet node"
        );
        assert_eq!(
            edges[0].kind,
            EdgeKind::InvokedBy,
            "edge kind must be InvokedBy"
        );
        // ResolutionTier::Heuristic → confidence 0.5.
        assert!(
            (edges[0].confidence.get() - 0.5).abs() < 1e-6,
            "Heuristic tier must give confidence 0.5, got {}",
            edges[0].confidence.get()
        );
        assert_eq!(edges[0].resolved_by, "rules-bridge-resolver");
    }

    /// A ref whose `raw_name` is a plain class name (not "rules-engine:…") must be ignored by
    /// `RulesBridgeResolver` — it is not a bridge ref.
    #[test]
    fn rules_bridge_resolver_ignores_non_bridge_refs() {
        let rs = ruleset_node("LoanApproval", "odm");
        let file_node = Node::new(
            sym("Caller"),
            NodeKind::File,
            "Caller",
            Language::new("java"),
            Location::new("Caller.java", Span::ZERO),
        );
        let index = VecIndex(vec![file_node, rs]);

        // A plain call-site ref — NOT a bridge ref.
        let r = call_ref("Caller", "SomeClass");
        let edges = RulesBridgeResolver.resolve(&[r], &index).unwrap();

        assert_eq!(
            edges.len(),
            0,
            "RulesBridgeResolver must not fire on non-bridge refs; got {} edges",
            edges.len()
        );
    }

    // ── dir_of / root-level file tests (D6) ──────────────────────────────────

    #[test]
    fn dir_of_root_level_is_empty() {
        assert_eq!(
            dir_of("a.ts"),
            "",
            "separator-less path has the empty (root) directory"
        );
        assert_eq!(dir_of("src/a.ts"), "src");
        assert_eq!(dir_of("src\\a.ts"), "src", "Windows separator");
    }

    /// Two root-level files must rank as same-dir (0.62), beating a sub-directory homonym.
    /// Under the old `dir_of` ("path itself when no separator") both candidates scored
    /// CrossFile and the tie parked the ref.
    #[test]
    fn scoped_resolver_ranks_two_root_files_same_dir() {
        let caller = {
            let mut n = node_at("caller", "a.ts");
            n.symbol =
                Symbol::global("test", None, vec![Descriptor::method("root_caller", None)]).id();
            n
        };
        let foo_root = {
            let mut n = node_at("foo", "b.ts");
            n.symbol =
                Symbol::global("test", None, vec![Descriptor::method("foo_root", None)]).id();
            n
        };
        let foo_sub = {
            let mut n = node_at("foo", "sub/c.ts");
            n.symbol = Symbol::global("test", None, vec![Descriptor::method("foo_sub", None)]).id();
            n
        };
        let index = VecIndex(vec![caller.clone(), foo_root.clone(), foo_sub]);
        let r = UnresolvedRef {
            from: caller.symbol,
            raw_name: "foo".to_string(),
            kind: EdgeKind::Calls,
            location: Location::new("a.ts", Span::ZERO),
            hints: Default::default(),
        };
        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1, "root-level same-dir candidate must win");
        assert_eq!(edges[0].target, foo_root.symbol);
        assert!(
            (edges[0].confidence.get() - 0.62).abs() < 1e-6,
            "same-dir confidence must be 0.62, got {}",
            edges[0].confidence.get()
        );
        assert_eq!(
            edges[0].metadata.get("scope").and_then(|v| v.as_str()),
            Some("same-dir")
        );
    }

    /// A root-level `./b` import-map hint must bind: `file_matches_module` joins the (now empty)
    /// ref dir with the spec instead of producing the bogus `a.ts/./b`.
    #[test]
    fn import_map_resolver_binds_root_level_relative_import() {
        let caller_sym = Symbol::global(
            "test",
            None,
            vec![Descriptor::method("rootimp_caller", None)],
        )
        .id();
        let foo_root = {
            let mut n = node_at("foo", "b.ts");
            n.symbol = Symbol::global(
                "test",
                None,
                vec![Descriptor::method("rootimp_foo_b", None)],
            )
            .id();
            n
        };
        let foo_sub = {
            let mut n = node_at("foo", "sub/c.ts");
            n.symbol = Symbol::global(
                "test",
                None,
                vec![Descriptor::method("rootimp_foo_c", None)],
            )
            .id();
            n
        };
        let index = VecIndex(vec![foo_root.clone(), foo_sub]);
        let mut r = UnresolvedRef::new(
            caller_sym,
            "foo",
            EdgeKind::Calls,
            Location::new("a.ts", Span::ZERO),
        );
        r.hints
            .insert("imports".to_string(), serde_json::json!({ "foo": "./b" }));
        let edges = ImportMapResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1, "root-level ./b relative import must bind");
        assert_eq!(edges[0].target, foo_root.symbol);
        assert!(
            (edges[0].confidence.get() - 0.63).abs() < 1e-6,
            "import-map confidence must be 0.63, got {}",
            edges[0].confidence.get()
        );
        assert_eq!(
            edges[0].metadata.get("via").and_then(|v| v.as_str()),
            Some("import-map")
        );
    }

    // ── admissibility + family-guard tests (D1/D5, engine defect #2) ──────────

    /// A TS `res.json()` call must not bind to a Python `import json` node — Import nodes are
    /// reference sites, never definitions (rejected for EVERY ref kind).
    #[test]
    fn name_resolver_never_binds_calls_to_import_node() {
        let caller = node_lang("nrimp_caller", "caller", "client.ts", "typescript");
        let import_node =
            node_kind_lang("nrimp_json", "json", "api.py", "python", NodeKind::Import);
        let index = VecIndex::plain(vec![caller.clone(), import_node]);
        let r = UnresolvedRef::new(
            caller.symbol.clone(),
            "json",
            EdgeKind::Calls,
            Location::new("client.ts", Span::ZERO),
        );
        assert!(NameResolver.resolve(&[r], &index).unwrap().is_empty());

        // Import rejection applies to non-Calls kinds too.
        let r2 = UnresolvedRef::new(
            caller.symbol,
            "json",
            EdgeKind::References,
            Location::new("client.ts", Span::ZERO),
        );
        assert!(NameResolver.resolve(&[r2], &index).unwrap().is_empty());
    }

    /// `new Notification()` must not bind to `interface Notification` (deny-listed for Calls).
    #[test]
    fn name_resolver_never_binds_calls_to_interface() {
        let caller = node_lang("nrif_caller", "caller", "app.ts", "typescript");
        let iface = node_kind_lang(
            "nrif_notif",
            "Notification",
            "types.ts",
            "typescript",
            NodeKind::Interface,
        );
        let index = VecIndex::plain(vec![caller.clone(), iface]);
        let r = UnresolvedRef::new(
            caller.symbol,
            "Notification",
            EdgeKind::Calls,
            Location::new("app.ts", Span::ZERO),
        );
        assert!(NameResolver.resolve(&[r], &index).unwrap().is_empty());
    }

    /// D1 keep-set: `new X()` construction sites (Class) and function-valued bindings (Constant)
    /// stay legitimate unique Calls targets.
    #[test]
    fn name_resolver_keeps_class_and_constant_targets_for_calls() {
        let caller = node_lang("nrkeep_caller", "caller", "app.ts", "typescript");
        let class_node = node_kind_lang(
            "nrkeep_api",
            "ApiError",
            "errors.ts",
            "typescript",
            NodeKind::Class,
        );
        let const_node = node_kind_lang(
            "nrkeep_store",
            "useRuntimeStore",
            "store.ts",
            "typescript",
            NodeKind::Constant,
        );
        let index = VecIndex::plain(vec![caller.clone(), class_node.clone(), const_node.clone()]);
        let refs = vec![
            UnresolvedRef::new(
                caller.symbol.clone(),
                "ApiError",
                EdgeKind::Calls,
                Location::new("app.ts", Span::ZERO),
            ),
            UnresolvedRef::new(
                caller.symbol,
                "useRuntimeStore",
                EdgeKind::Calls,
                Location::new("app.ts", Span::ZERO),
            ),
        ];
        let edges = NameResolver.resolve(&refs, &index).unwrap();
        assert_eq!(edges.len(), 2, "Class and Constant Calls targets are kept");
        let targets: Vec<_> = edges.iter().map(|e| e.target.clone()).collect();
        assert!(targets.contains(&class_node.symbol));
        assert!(targets.contains(&const_node.symbol));
    }

    /// The Calls deny-list must not leak into other ref kinds: `extends → interface` is legal
    /// (crew ships 2 such name-resolver edges).
    #[test]
    fn name_resolver_keeps_extends_to_interface() {
        let sub = node_kind_lang("nrext_sub", "Sub", "sub.ts", "typescript", NodeKind::Class);
        let iface = node_kind_lang(
            "nrext_base",
            "Base",
            "base.ts",
            "typescript",
            NodeKind::Interface,
        );
        let index = VecIndex::plain(vec![sub.clone(), iface.clone()]);
        let r = UnresolvedRef::new(
            sub.symbol,
            "Base",
            EdgeKind::Extends,
            Location::new("sub.ts", Span::ZERO),
        );
        let edges = NameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(
            edges.len(),
            1,
            "Extends → Interface must survive the deny-list"
        );
        assert_eq!(edges[0].target, iface.symbol);
    }

    /// D5: python → typescript is cross-family (both known, different) → blocked.
    #[test]
    fn family_guard_blocks_python_ref_to_typescript_node() {
        let caller = node_lang("fg_py_caller", "caller", "api.py", "python");
        let target = node_lang("fg_ts_fn", "handle", "app.ts", "typescript");
        let index = VecIndex::with_families(
            vec![caller.clone(), target],
            &[("python", "python"), ("typescript", "javascript")],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "handle",
            EdgeKind::Calls,
            Location::new("api.py", Span::ZERO),
        );
        assert!(NameResolver.resolve(&[r], &index).unwrap().is_empty());
    }

    /// D5: tsx → typescript share family `javascript` → allowed.
    #[test]
    fn family_guard_allows_tsx_ref_to_typescript_node() {
        let caller = node_lang("fg_tsx_caller", "caller", "App.tsx", "tsx");
        let target = node_lang("fg_ts_target", "handle", "app.ts", "typescript");
        let index = VecIndex::with_families(
            vec![caller.clone(), target.clone()],
            &[("tsx", "javascript"), ("typescript", "javascript")],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "handle",
            EdgeKind::Calls,
            Location::new("App.tsx", Span::ZERO),
        );
        let edges = NameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1, "same-family (javascript) must bind");
        assert_eq!(edges[0].target, target.symbol);
    }

    /// D5/F7: jcl and cobol have NO manifest row (unknown family) → guard allows; the target is
    /// a `Module` node (a COBOL program), which the D1 keep-set admits for Calls.
    #[test]
    fn family_guard_allows_unknown_family_jcl_to_cobol() {
        let step = node_kind_lang(
            "fg_jcl_step",
            "STEP1",
            "payroll.jcl",
            "jcl",
            NodeKind::Other("job_step".to_string()),
        );
        let program = node_kind_lang(
            "fg_cobol_prog",
            "PAYROLL",
            "payroll.cbl",
            "cobol",
            NodeKind::Module,
        );
        // Families table deliberately does NOT know jcl/cobol (like the real manifest).
        let index = VecIndex::with_families(
            vec![step.clone(), program.clone()],
            &[("typescript", "javascript")],
        );
        let r = UnresolvedRef::new(
            step.symbol,
            "PAYROLL",
            EdgeKind::Calls,
            Location::new("payroll.jcl", Span::ZERO),
        );
        let edges = NameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1, "unknown-family mainframe join must survive");
        assert_eq!(edges[0].target, program.symbol);
    }

    /// D5: a ref whose `from` symbol has no node in the index (extractor-synthetic sources) has
    /// no source family → allow.
    #[test]
    fn family_guard_allows_missing_from_node() {
        let target = node_lang("fg_missing_target", "helper", "util.ts", "typescript");
        let index = VecIndex::with_families(
            vec![target.clone()],
            &[("typescript", "javascript"), ("python", "python")],
        );
        let ghost_from =
            Symbol::global("test", None, vec![Descriptor::method("fg_ghost", None)]).id();
        let r = UnresolvedRef::new(
            ghost_from,
            "helper",
            EdgeKind::Calls,
            Location::new("ghost.py", Span::ZERO),
        );
        let edges = NameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1, "missing from-node must not block");
        assert_eq!(edges[0].target, target.symbol);
    }

    /// Admissibility F-A sibling (k8s leg, unit-pinned — no end-to-end fixture can observe this:
    /// `InfraResolver`'s exclusive-resource-name bind fires at 1.0 with no family check and
    /// dedupes the 0.6 edge away): with kubernetes registered as its OWN family, a js/ts Calls
    /// ref whose unique surviving candidate is a k8s resource node must NOT bind on the
    /// name-resolver path. `Other("resource")` passes the D1 deny-list, so the family guard is
    /// the only thing standing.
    #[test]
    fn family_guard_blocks_javascript_ref_to_kubernetes_resource() {
        let caller = node_lang("fg_js_caller", "caller", "app.ts", "typescript");
        let resource = node_kind_lang(
            "fg_k8s_res",
            "payments",
            "deploy.yaml",
            "kubernetes",
            NodeKind::Other("resource".to_string()),
        );
        let index = VecIndex::with_families(
            vec![caller.clone(), resource],
            &[("typescript", "javascript"), ("kubernetes", "kubernetes")],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "payments",
            EdgeKind::Calls,
            Location::new("app.ts", Span::ZERO),
        );
        assert!(
            NameResolver.resolve(&[r], &index).unwrap().is_empty(),
            "code→k8s-resource name-bind must be blocked by the family guard"
        );
    }

    /// Same-family k8s→k8s refs must keep resolving after the own-name family registration
    /// (the guard narrows cross-family only — rule-B over-blocking is the failure mode).
    #[test]
    fn family_guard_allows_kubernetes_to_kubernetes() {
        let dep = node_kind_lang(
            "fg_k8s_dep",
            "web",
            "web.yaml",
            "kubernetes",
            NodeKind::Other("resource".to_string()),
        );
        let svc = node_kind_lang(
            "fg_k8s_svc",
            "web-svc",
            "svc.yaml",
            "kubernetes",
            NodeKind::Other("resource".to_string()),
        );
        let index = VecIndex::with_families(
            vec![dep.clone(), svc.clone()],
            &[("kubernetes", "kubernetes")],
        );
        let r = UnresolvedRef::new(
            dep.symbol,
            "web-svc",
            EdgeKind::Calls,
            Location::new("web.yaml", Span::ZERO),
        );
        let edges = NameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1, "same-family k8s→k8s must survive the guard");
        assert_eq!(edges[0].target, svc.symbol);
    }

    /// ScopedNameResolver applies the same family guard (shared helper, D3).
    #[test]
    fn scoped_resolver_applies_family_guard() {
        let caller = node_lang("sfg_caller", "caller", "app.ts", "typescript");
        let target = node_lang("sfg_pyfn", "compute", "calc.py", "python");
        let index = VecIndex::with_families(
            vec![caller.clone(), target],
            &[("typescript", "javascript"), ("python", "python")],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "compute",
            EdgeKind::Calls,
            Location::new("app.ts", Span::ZERO),
        );
        assert!(ScopedNameResolver.resolve(&[r], &index).unwrap().is_empty());
    }

    // ── F16 shape tests (FEAS-1: recall-widening placements pinned) ───────────

    /// Crew `code` shape: candidates = a deny-listed css type_alias + a cross-family bash
    /// variable. The deny-list makes the bash variable the unique survivor; ONLY the
    /// post-uniqueness family guard stops the wrong edge → 0 edges.
    #[test]
    fn deny_list_survivor_blocked_by_family_guard() {
        let caller = node_lang("f16_code_caller", "caller", "src/api.ts", "typescript");
        let css_alias = node_kind_lang(
            "f16_code_css",
            "code",
            "site/src/styles/crew.css",
            "css",
            NodeKind::TypeAlias,
        );
        let bash_var = node_kind_lang(
            "f16_code_bash",
            "code",
            "scripts/verify-ecosystem.sh",
            "bash",
            NodeKind::Variable,
        );
        let index = VecIndex::with_families(
            vec![caller.clone(), css_alias, bash_var],
            &[
                ("typescript", "javascript"),
                ("css", "css"),
                ("bash", "bash"),
            ],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "code",
            EdgeKind::Calls,
            Location::new("src/api.ts", Span::ZERO),
        );
        assert!(
            NameResolver.resolve(&[r], &index).unwrap().is_empty(),
            "the deny-list unshadows the bash variable; the family guard must block it"
        );
    }
    // ── resolve_all_with_coverage tests (unresolved accounting, ENGINE-CONTRACT §2.1) ────────
    //
    // T2-T9 use a mock resolver with an explicit binding table — accounting tests must not
    // encode NameResolver kind semantics (owned by the resolver-precision lane). T1 is the
    // single real-slice smoke test.

    /// A span whose only distinguishing feature is its start line — enough for distinct
    /// `(location, kind)` bucket keys.
    fn span_at(line: u32) -> Span {
        Span {
            start_byte: line * 100,
            end_byte: line * 100 + 10,
            start_line: line,
            start_col: 0,
            end_line: line,
            end_col: 10,
        }
    }

    /// Mock resolver driven by an explicit binding table: it emits one edge per ref that
    /// matches a `(raw_name, location, kind)` row, at that ref's `(location, kind)` — unless
    /// `emit_kind` overrides the kind (T9) or `strip_location` drops the location (T7).
    /// Stateless per-ref loop, so it satisfies the `Resolver` per-ref determinism contract.
    struct BindingMock {
        table: Vec<(String, Location, EdgeKind)>,
        emit_kind: Option<EdgeKind>,
        strip_location: bool,
    }

    impl BindingMock {
        fn binding(table: Vec<(&str, Location, EdgeKind)>) -> Self {
            Self {
                table: table
                    .into_iter()
                    .map(|(n, l, k)| (n.to_string(), l, k))
                    .collect(),
                emit_kind: None,
                strip_location: false,
            }
        }
    }

    impl Resolver for BindingMock {
        fn id(&self) -> &str {
            "binding-mock"
        }
        fn tier(&self) -> ResolutionTier {
            ResolutionTier::ImportMap
        }
        fn resolve(
            &self,
            refs: &[UnresolvedRef],
            _index: &dyn SymbolIndex,
        ) -> wicked_estate_core::Result<Vec<Edge>> {
            let mut out = Vec::new();
            for r in refs {
                let bound = self
                    .table
                    .iter()
                    .any(|(n, l, k)| *n == r.raw_name && *l == r.location && *k == r.kind);
                if bound {
                    let kind = self.emit_kind.clone().unwrap_or_else(|| r.kind.clone());
                    let mut e = Edge::new(
                        r.from.clone(),
                        sym(&format!("target_{}", r.raw_name)),
                        kind,
                        ResolutionTier::ImportMap,
                        "binding-mock",
                    );
                    if !self.strip_location {
                        e = e.with_location(r.location.clone());
                    }
                    out.push(e);
                }
            }
            Ok(out)
        }
    }

    fn calls_ref_at(from: &str, to_name: &str, file: &str, line: u32) -> UnresolvedRef {
        UnresolvedRef::new(
            sym(from),
            to_name,
            EdgeKind::Calls,
            Location::new(file, span_at(line)),
        )
    }

    /// T1 — real-slice smoke test: three call sites of one bound relationship are all
    /// attributed; none is "unresolved" (the engine-defect-#3 over-count).
    #[test]
    fn coverage_repeat_call_sites_are_not_unresolved() {
        let index = VecIndex(vec![node("g")]);
        let refs = vec![
            calls_ref_at("f", "g", "main.ts", 3),
            calls_ref_at("f", "g", "main.ts", 4),
            calls_ref_at("f", "g", "main.ts", 5),
        ];
        let resolvers: &[&dyn Resolver] = &[&NameResolver];
        let res = resolve_all_with_coverage(resolvers, &refs, &index).unwrap();
        assert_eq!(res.edges.len(), 1, "one deduped Calls edge f→g");
        assert!(
            res.unresolved.is_empty(),
            "no site of a bound relationship is unresolved; got {:?}",
            res.unresolved
        );
    }

    /// T2 — honest coverage: every site of an UNBOUND relationship stays unresolved (per site).
    #[test]
    fn coverage_keeps_every_site_of_an_unbound_relationship() {
        let index = VecIndex(vec![]);
        let refs = vec![
            calls_ref_at("f", "h", "main.ts", 3),
            calls_ref_at("f", "h", "main.ts", 7),
        ];
        let mock = BindingMock::binding(vec![]);
        let resolvers: &[&dyn Resolver] = &[&mock];
        let res = resolve_all_with_coverage(resolvers, &refs, &index).unwrap();
        assert!(res.edges.is_empty());
        assert_eq!(res.unresolved.len(), 2, "rows are per site");
    }

    /// T3 — the attribution key includes kind: a Calls edge at L binds the Calls ref at L,
    /// never the Imports ref at the same location.
    #[test]
    fn attribution_key_includes_kind() {
        let index = VecIndex(vec![]);
        let loc = Location::new("main.ts", span_at(1));
        let calls = UnresolvedRef::new(sym("f"), "x", EdgeKind::Calls, loc.clone());
        let imports = UnresolvedRef::new(sym("f"), "x", EdgeKind::Imports, loc.clone());
        let mock = BindingMock::binding(vec![("x", loc.clone(), EdgeKind::Calls)]);
        let resolvers: &[&dyn Resolver] = &[&mock];
        let res = resolve_all_with_coverage(resolvers, &[calls, imports], &index).unwrap();
        assert_eq!(res.edges.len(), 1);
        assert_eq!(res.unresolved.len(), 1);
        assert_eq!(res.unresolved[0].kind, EdgeKind::Imports);
    }

    /// T4 — the collision pass attributes shared-`(location, kind)` refs individually
    /// (multi-target heritage clause shape: `class C implements A, B` with only `A` bound).
    #[test]
    fn collision_pass_attributes_shared_key_refs_individually() {
        let index = VecIndex(vec![]);
        let loc = Location::new("c1.ts", span_at(1));
        let ref_a = UnresolvedRef::new(sym("C"), "A", EdgeKind::Implements, loc.clone());
        let ref_b = UnresolvedRef::new(sym("C"), "B", EdgeKind::Implements, loc.clone());
        let mock = BindingMock::binding(vec![("A", loc.clone(), EdgeKind::Implements)]);
        let resolvers: &[&dyn Resolver] = &[&mock];
        let res = resolve_all_with_coverage(resolvers, &[ref_a, ref_b], &index).unwrap();
        assert_eq!(res.edges.len(), 1, "the edge for A survives");
        assert_eq!(
            res.unresolved.len(),
            1,
            "exactly the unbound sibling stays unresolved"
        );
        assert_eq!(res.unresolved[0].raw_name, "B");
    }

    /// T5 — repeat import statements of one module are one relationship: 1 edge, 0 unresolved.
    #[test]
    fn repeat_import_statements_are_not_unresolved() {
        let index = VecIndex(vec![]);
        let loc0 = Location::new("main.ts", span_at(0));
        let loc1 = Location::new("main.ts", span_at(1));
        let r0 = UnresolvedRef::new(sym("main"), "'./mod'", EdgeKind::Imports, loc0.clone());
        let r1 = UnresolvedRef::new(sym("main"), "'./mod'", EdgeKind::Imports, loc1.clone());
        let mock = BindingMock::binding(vec![
            ("'./mod'", loc0, EdgeKind::Imports),
            ("'./mod'", loc1, EdgeKind::Imports),
        ]);
        let resolvers: &[&dyn Resolver] = &[&mock];
        let res = resolve_all_with_coverage(resolvers, &[r0, r1], &index).unwrap();
        assert_eq!(
            res.edges.len(),
            1,
            "same (source, target, kind) dedups to one"
        );
        assert!(res.unresolved.is_empty());
    }

    /// T6 — accounting is scoped per ref: a bound `sa/` ref never cancels an `sb/` ref that
    /// shares its raw_name and kind (multi-repo labelled graphs, D4).
    #[test]
    fn accounting_is_scoped_per_ref() {
        let index = VecIndex(vec![]);
        let loc_sa = Location::new("sa/src/x.ts", span_at(2));
        let loc_sb = Location::new("sb/src/x.ts", span_at(2));
        let r_sa = UnresolvedRef::new(sym("sa_f"), "g", EdgeKind::Calls, loc_sa.clone());
        let r_sb = UnresolvedRef::new(sym("sb_f"), "g", EdgeKind::Calls, loc_sb.clone());
        let mock = BindingMock::binding(vec![("g", loc_sa, EdgeKind::Calls)]);
        let resolvers: &[&dyn Resolver] = &[&mock];
        let res = resolve_all_with_coverage(resolvers, &[r_sa, r_sb], &index).unwrap();
        assert_eq!(res.unresolved.len(), 1);
        assert_eq!(res.unresolved[0].location.file, "sb/src/x.ts");
    }

    /// T7 — an edge with `location: None` attributes to nothing but is still returned
    /// (Resolver contract, location half).
    #[test]
    fn edges_without_location_attribute_nothing() {
        let index = VecIndex(vec![]);
        let loc = Location::new("main.ts", span_at(1));
        let r = UnresolvedRef::new(sym("f"), "g", EdgeKind::Calls, loc.clone());
        let mock = BindingMock {
            strip_location: true,
            ..BindingMock::binding(vec![("g", loc, EdgeKind::Calls)])
        };
        let resolvers: &[&dyn Resolver] = &[&mock];
        let res = resolve_all_with_coverage(resolvers, &[r], &index).unwrap();
        assert_eq!(res.edges.len(), 1, "the edge is still returned");
        assert_eq!(res.unresolved.len(), 1, "but it binds nothing");
    }

    /// T8 — a bound site never cancels a sibling site sharing `(from, raw_name, kind)` at a
    /// different location (`this.save()` vs `cache.save()` — the receiver-inference safety
    /// that rejects the relationship-keyed definition, A1).
    #[test]
    fn a_bound_site_does_not_cancel_a_sibling_site() {
        let index = VecIndex(vec![]);
        let loc1 = Location::new("svc.ts", span_at(10));
        let loc2 = Location::new("svc.ts", span_at(20));
        let r1 = UnresolvedRef::new(sym("f"), "save", EdgeKind::Calls, loc1.clone());
        let r2 = UnresolvedRef::new(sym("f"), "save", EdgeKind::Calls, loc2.clone());
        let mock = BindingMock::binding(vec![("save", loc1, EdgeKind::Calls)]);
        let resolvers: &[&dyn Resolver] = &[&mock];
        let res = resolve_all_with_coverage(resolvers, &[r1, r2], &index).unwrap();
        assert_eq!(res.unresolved.len(), 1);
        assert_eq!(res.unresolved[0].location, loc2);
    }

    /// T9 — an edge whose kind differs from the ref at its location binds nothing
    /// (Resolver contract, kind half).
    #[test]
    fn edge_kind_must_match_ref_kind() {
        let index = VecIndex(vec![]);
        let loc = Location::new("main.ts", span_at(1));
        let r = UnresolvedRef::new(sym("f"), "g", EdgeKind::Calls, loc.clone());
        let mock = BindingMock {
            emit_kind: Some(EdgeKind::Imports),
            ..BindingMock::binding(vec![("g", loc, EdgeKind::Calls)])
        };
        let resolvers: &[&dyn Resolver] = &[&mock];
        let res = resolve_all_with_coverage(resolvers, &[r], &index).unwrap();
        assert_eq!(res.edges.len(), 1, "the edge is still returned");
        assert_eq!(res.unresolved.len(), 1, "but it binds nothing");
    }

    /// Studio `p` shape: a deny-listed html type_alias homonym shadows a same-family tsx
    /// function. Dropping the type_alias pre-uniqueness is the INTENDED recovery → exactly one
    /// new name-resolver edge at 0.60.
    #[test]
    fn deny_list_unshadows_same_family_callable() {
        let caller = node_lang("f16_p_caller", "caller", "src/App.tsx", "tsx");
        let html_alias = node_kind_lang(
            "f16_p_html",
            "p",
            "e2e/fixtures/doc-fixture.html",
            "html",
            NodeKind::TypeAlias,
        );
        let tsx_fn = node_lang("f16_p_fn", "p", "src/components/RunTimeline.tsx", "tsx");
        let index = VecIndex::with_families(
            vec![caller.clone(), html_alias, tsx_fn.clone()],
            &[("tsx", "javascript"), ("html", "html")],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "p",
            EdgeKind::Calls,
            Location::new("src/App.tsx", Span::ZERO),
        );
        let edges = NameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1, "the tsx function must be unshadowed");
        assert_eq!(edges[0].target, tsx_fn.symbol);
        assert_eq!(edges[0].resolved_by, "name-resolver");
        assert!((edges[0].confidence.get() - 0.60).abs() < 1e-6);
    }

    /// Scoped pre-ranking family retain: a python-Function + typescript-Function cross-file
    /// homonym pair flips tie→park into unique→0.60 — deliberate recall-widening (D3).
    #[test]
    fn scoped_family_retain_unshadows_same_family_homonym() {
        let caller = node_lang("f16_sc_caller", "caller", "src/a.ts", "typescript");
        let py_fn = node_lang("f16_sc_py", "process", "jobs/run.py", "python");
        let ts_fn = node_lang("f16_sc_ts", "process", "lib/process.ts", "typescript");
        let index = VecIndex::with_families(
            vec![caller.clone(), py_fn, ts_fn.clone()],
            &[("typescript", "javascript"), ("python", "python")],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "process",
            EdgeKind::Calls,
            Location::new("src/a.ts", Span::ZERO),
        );
        let edges = ScopedNameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(
            edges.len(),
            1,
            "dropping the cross-family homonym must leave a unique cross-file winner"
        );
        assert_eq!(edges[0].target, ts_fn.symbol);
        assert!((edges[0].confidence.get() - 0.60).abs() < 1e-6);
    }

    // ── D14 pinning tests (FEAS-2: the corpora have zero svelte/vue files) ────

    /// A function declared in a `.vue` script block is a legitimate target for a typescript
    /// Calls ref — vue is in the javascript family.
    #[test]
    fn family_guard_allows_vue_to_typescript_node() {
        let caller = node_lang("d14_vue_caller", "caller", "src/main.ts", "typescript");
        let vue_fn = node_lang("d14_vue_fn", "mount", "src/App.vue", "vue");
        let index = VecIndex::with_families(
            vec![caller.clone(), vue_fn.clone()],
            &[("typescript", "javascript"), ("vue", "javascript")],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "mount",
            EdgeKind::Calls,
            Location::new("src/main.ts", Span::ZERO),
        );
        let edges = NameResolver.resolve(&[r], &index).unwrap();
        assert_eq!(edges.len(), 1, "vue is javascript-family; must bind");
        assert_eq!(edges[0].target, vue_fn.symbol);
    }

    /// html is its OWN family (D14): even a callable-kinded symbol minted from markup must not
    /// bind from a typescript Calls ref.
    #[test]
    fn family_guard_blocks_html_to_typescript_ref() {
        let caller = node_lang("d14_html_caller", "caller", "src/main.ts", "typescript");
        let html_sym = node_lang("d14_html_fn", "render", "docs/page.html", "html");
        let index = VecIndex::with_families(
            vec![caller.clone(), html_sym],
            &[("typescript", "javascript"), ("html", "html")],
        );
        let r = UnresolvedRef::new(
            caller.symbol,
            "render",
            EdgeKind::Calls,
            Location::new("src/main.ts", Span::ZERO),
        );
        assert!(
            NameResolver.resolve(&[r], &index).unwrap().is_empty(),
            "html is its own family; a TS Calls ref must not bind into markup"
        );
    }

    // ── resolve_all_with_coverage structural regressions (D02-9 / FEAS-4) ───────────────────

    /// A resolver that emits unique-callable Calls at Heuristic 0.5 — exactly the retired
    /// `MethodResolutionSynthesizer`'s algorithm, inlined so the structural theorem stays
    /// testable without shipping the dead code.
    struct UniqueCallableHeuristic;

    impl Resolver for UniqueCallableHeuristic {
        fn id(&self) -> &str {
            "test-unique-callable-heuristic"
        }
        fn tier(&self) -> ResolutionTier {
            ResolutionTier::Heuristic
        }
        fn resolve(&self, refs: &[UnresolvedRef], index: &dyn SymbolIndex) -> Result<Vec<Edge>> {
            let mut out = Vec::new();
            for r in refs {
                if r.kind != EdgeKind::Calls {
                    continue;
                }
                let mut candidates = index.by_name(&r.raw_name);
                candidates.retain(|n| is_callable(&n.kind));
                candidates.retain(|n| n.symbol != r.from);
                if let [only] = candidates.as_slice() {
                    out.push(
                        Edge::new(
                            r.from.clone(),
                            only.symbol.clone(),
                            EdgeKind::Calls,
                            ResolutionTier::Heuristic,
                            self.id(),
                        )
                        .with_location(r.location.clone()),
                    );
                }
            }
            Ok(out)
        }
    }

    /// D02-9: a unique-callable Heuristic-0.5 synthesizer adds NOTHING to the production slice —
    /// its emit set is a strict subset of `ScopedNameResolver`'s Calls path (same by_name, same
    /// callable retain, same self-drop, lower confidence). This is the structural reason
    /// `MethodResolutionSynthesizer` was retired.
    #[test]
    fn slice_plus_unique_callable_heuristic_adds_no_edge() {
        // A homonym population: unique callables, ambiguous callables, non-callables, self-calls.
        let caller = node_lang("d029_caller", "caller", "src/a.ts", "typescript");
        let unique_fn = node_lang("d029_unique", "unique_fn", "src/b.ts", "typescript");
        let amb1 = node_lang("d029_amb1", "amb", "src/c.ts", "typescript");
        let amb2 = node_lang("d029_amb2", "amb", "src/d.ts", "typescript");
        let konst = node_kind_lang(
            "d029_const",
            "cfg",
            "src/e.ts",
            "typescript",
            NodeKind::Constant,
        );
        let nodes = vec![caller.clone(), unique_fn, amb1, amb2, konst];
        let index = VecIndex::plain(nodes);
        let mk = |name: &str| {
            UnresolvedRef::new(
                caller.symbol.clone(),
                name,
                EdgeKind::Calls,
                Location::new("src/a.ts", Span::ZERO),
            )
        };
        let refs = vec![
            mk("unique_fn"),
            mk("amb"),
            mk("cfg"),
            mk("caller"),
            mk("ghost"),
        ];

        let base: &[&dyn Resolver] = &[
            &NameResolver,
            &ScopedNameResolver,
            &ImportMapResolver,
            &InfraResolver,
        ];
        let with_synth: &[&dyn Resolver] = &[
            &NameResolver,
            &ScopedNameResolver,
            &ImportMapResolver,
            &InfraResolver,
            &UniqueCallableHeuristic,
        ];

        let mut a = resolve_all_with_coverage(base, &refs, &index)
            .unwrap()
            .edges;
        let mut b = resolve_all_with_coverage(with_synth, &refs, &index)
            .unwrap()
            .edges;
        let key = |e: &Edge| {
            (
                e.source.to_string(),
                e.target.to_string(),
                format!("{:?}", e.kind),
                e.resolved_by.clone(),
            )
        };
        a.sort_by_key(&key);
        b.sort_by_key(&key);
        assert_eq!(
            a.iter().map(&key).collect::<Vec<_>>(),
            b.iter().map(&key).collect::<Vec<_>>(),
            "the heuristic must add no edge and win no dedup over the production slice"
        );
    }

    /// FEAS-4: `resolve_all_with_coverage`'s max-confidence dedup is order-independent — the surviving edge
    /// keeps the higher tier's confidence and resolved_by whether the Heuristic-0.5 resolver runs
    /// FIRST (exercises the `>`-not-`>=` replace branch) or LAST (exercises or_insert-then-keep).
    /// This replaces the coverage the retired synthesizer's resolve_all_with_coverage test provided.
    #[test]
    fn resolve_all_dedup_keeps_higher_confidence_regardless_of_order() {
        let caller = node_lang("feas4_caller", "caller", "src/a.ts", "typescript");
        let target = node_lang("feas4_target", "zap", "src/b.ts", "typescript");
        let index = VecIndex::plain(vec![caller.clone(), target.clone()]);
        let r = UnresolvedRef::new(
            caller.symbol.clone(),
            "zap",
            EdgeKind::Calls,
            Location::new("src/a.ts", Span::ZERO),
        );

        for resolvers in [
            &[&UniqueCallableHeuristic as &dyn Resolver, &NameResolver] as &[&dyn Resolver],
            &[&NameResolver as &dyn Resolver, &UniqueCallableHeuristic],
        ] {
            let edges = resolve_all_with_coverage(resolvers, std::slice::from_ref(&r), &index)
                .unwrap()
                .edges;
            assert_eq!(edges.len(), 1, "dedup must yield one edge");
            assert_eq!(edges[0].target, target.symbol);
            assert_eq!(
                edges[0].resolved_by, "name-resolver",
                "the higher-confidence resolver must win regardless of order"
            );
            assert!(
                (edges[0].confidence.get() - 0.6).abs() < 1e-6,
                "the surviving edge must keep the higher confidence, got {}",
                edges[0].confidence.get()
            );
        }
    }

    // ── wicked-estate#545: COBOL refs by role ────────────────────────────────────────────

    /// The COBOL extractor's own output for `tests/fixtures/cobol_roles` (pinned by
    /// `wicked-estate-extract`'s `role_fixture_extractions_are_this_extractors_output`), resolved by
    /// the production name tiers plus the dynamic-call resolver, with the extractor's local calls
    /// from paragraphs (a PERFORM or GO TO of its own division, wicked-estate#579). A paragraph
    /// source is labelled with its program, the owner a row speaks of; a program's own local edges
    /// to the paragraphs it runs are left out.
    fn cobol_role_edges(strip_hints: bool) -> Vec<(String, String, EdgeKind, NodeKind)> {
        let raw = include_str!("../tests/fixtures/cobol_roles/extractions.json");
        let all: Vec<wicked_estate_core::Extraction> = serde_json::from_str(raw).unwrap();
        let nodes: Vec<Node> = all.iter().flat_map(|e| e.nodes.clone()).collect();
        let mut refs: Vec<UnresolvedRef> = all.iter().flat_map(|e| e.refs.clone()).collect();
        if strip_hints {
            refs.iter_mut().for_each(|r| r.hints.clear());
        }
        let index = VecIndex(nodes.clone());
        let edges = resolve_all_with_coverage(
            &[
                &NameResolver,
                &ScopedNameResolver,
                &ImportMapResolver,
                &InfraResolver,
                &DynamicCallResolver,
            ],
            &refs,
            &index,
        )
        .unwrap()
        .edges;
        let node = |id: &SymbolId| nodes.iter().find(|n| &n.symbol == id).unwrap();
        let label = |id: &SymbolId| {
            let n = node(id);
            (format!("{}:{}", n.location.file, n.name), n.kind.clone())
        };
        let source = |id: &SymbolId| {
            let n = node(id);
            match n
                .metadata
                .get(wicked_estate_core::refs::cobol_ref::OWNER_PROGRAM)
                .and_then(|v| v.as_str())
            {
                Some(program) if n.kind == NodeKind::Function => {
                    format!("{}:{program}", n.location.file)
                }
                _ => label(id).0,
            }
        };
        let local = all
            .iter()
            .flat_map(|e| e.local_edges.iter())
            .filter(|e| e.kind == EdgeKind::Calls && node(&e.source).kind == NodeKind::Function);
        let mut out: Vec<_> = edges
            .iter()
            .chain(local)
            .map(|e| {
                let (target, kind) = label(&e.target);
                (source(&e.source), target, e.kind.clone(), kind)
            })
            .collect();
        out.sort_by_key(|e| format!("{e:?}"));
        out.dedup();
        out
    }

    fn targets_of(
        edges: &[(String, String, EdgeKind, NodeKind)],
        kind: EdgeKind,
        name: &str,
    ) -> Vec<String> {
        edges
            .iter()
            .filter(|(src, t, k, _)| {
                src == "cbl/CUSTPGM.cbl:CUSTPGM" && *k == kind && t.rsplit(':').next() == Some(name)
            })
            .map(|(_, t, _, _)| t.clone())
            .collect()
    }

    /// Row 3: `ID OF CUSTOMER` / `ID IN ORDER-REC` bind the item of each record, and an unqualified
    /// use binds the copybook the program COPYs, not a same-directory copybook it does not.
    #[test]
    fn cobol_row_3_qualified_data_uses_bind_the_copied_record() {
        let edges = cobol_role_edges(false);
        let mut ids = targets_of(&edges, EdgeKind::References, "ID");
        ids.sort();
        assert_eq!(
            ids,
            ["cpy/CUSTREC.cpy:ID", "cpy/ORDREC.cpy:ID"],
            "{edges:#?}"
        );
        assert_eq!(
            targets_of(&edges, EdgeKind::References, "CUST-NAME"),
            ["cpy/CUSTREC.cpy:CUST-NAME"]
        );
        // Before: an OF-qualified use was its first word only, and same-dir ranking won: both
        // uses bound the copybook the program does not COPY.
        let before = cobol_role_edges(true);
        assert_eq!(
            targets_of(&before, EdgeKind::References, "ID"),
            ["cbl/OTHREC.cpy:ID"]
        );
        // The same-directory homonyms (a copybook it does not COPY, another program's item) made
        // the unqualified use miss the copybook it does COPY.
        assert!(
            !targets_of(&before, EdgeKind::References, "CUST-NAME")
                .contains(&"cpy/CUSTREC.cpy:CUST-NAME".to_string())
        );
    }

    /// Row 4: a data use never binds another program's paragraph of the same spelling.
    #[test]
    fn cobol_row_4_data_use_never_binds_a_paragraph() {
        let edges = cobol_role_edges(false);
        assert!(
            targets_of(&edges, EdgeKind::References, "WS-DONE").is_empty(),
            "{edges:#?}"
        );
        assert!(
            edges
                .iter()
                .all(|(_, _, k, t)| *k != EdgeKind::References || *t == NodeKind::Field)
        );
        let before = cobol_role_edges(true);
        assert_eq!(
            targets_of(&before, EdgeKind::References, "WS-DONE"),
            ["cbl/OTHPGM.cbl:WS-DONE"]
        );
    }

    /// Row 14: a data item spelled like a paragraph of its program: the data use binds the item,
    /// the PERFORM binds the paragraph.
    #[test]
    fn cobol_row_14_data_use_and_label_of_one_spelling_bind_by_role() {
        let edges = cobol_role_edges(false);
        assert_eq!(
            targets_of(&edges, EdgeKind::References, "CALC"),
            ["cbl/CUSTPGM.cbl:CALC"]
        );
        let calc: Vec<_> = edges
            .iter()
            .filter(|(_, t, _, _)| t == "cbl/CUSTPGM.cbl:CALC")
            .map(|(_, _, k, n)| (k.clone(), n.clone()))
            .collect();
        assert!(
            calc.contains(&(EdgeKind::References, NodeKind::Field)),
            "{calc:?}"
        );
        assert!(
            calc.contains(&(EdgeKind::Calls, NodeKind::Function)),
            "{calc:?}"
        );
        for label in ["CHECK-PARA", "CHECK-EXIT"] {
            assert_eq!(
                targets_of(&edges, EdgeKind::Calls, label),
                [format!("cbl/CUSTPGM.cbl:{label}")]
            );
        }
    }

    /// Row 17: `CALL 'SHIPPGM'` and `LINK PROGRAM('SHIPPGM')` bind the program, not the local
    /// paragraph SHIPPGM.
    #[test]
    fn cobol_row_17_program_calls_bind_the_program_module() {
        let edges = cobol_role_edges(false);
        let ship: Vec<_> = edges
            .iter()
            .filter(|(src, t, k, _)| {
                src == "cbl/CUSTPGM.cbl:CUSTPGM" && *k == EdgeKind::Calls && t.ends_with(":SHIPPGM")
            })
            .map(|(_, t, _, n)| (t.clone(), n.clone()))
            .collect();
        assert_eq!(
            ship,
            [("cbl/SHIPPGM.cbl:SHIPPGM".to_string(), NodeKind::Module)],
            "{edges:#?}"
        );
        let before = cobol_role_edges(true);
        assert!(
            before
                .iter()
                .any(|(_, t, k, n)| t == "cbl/CUSTPGM.cbl:SHIPPGM"
                    && *k == EdgeKind::Calls
                    && *n == NodeKind::Function)
        );
    }

    fn edges_from(
        edges: &[(String, String, EdgeKind, NodeKind)],
        source: &str,
        kind: EdgeKind,
        name: &str,
    ) -> Vec<String> {
        edges
            .iter()
            .filter(|(src, t, k, _)| {
                src == source && *k == kind && t.rsplit(':').next() == Some(name)
            })
            .map(|(_, t, _, _)| t.clone())
            .collect()
    }

    /// An item whose own groups meet the qualifiers beats a copybook fragment that only might
    /// (through the program's group it is COPYd under).
    #[test]
    fn cobol_qualified_use_prefers_the_fragment_whose_own_groups_match() {
        let edges = cobol_role_edges(false);
        assert_eq!(
            targets_of(&edges, EdgeKind::References, "FID"),
            ["cpy/CUSTFRAG.cpy:FID"],
            "{edges:#?}"
        );
    }

    /// Two programs in one file: each use binds its own program's storage or its own COPY, never
    /// the other program's item.
    #[test]
    fn cobol_programs_in_one_file_do_not_share_storage() {
        let edges = cobol_role_edges(false);
        assert_eq!(
            edges_from(
                &edges,
                "cbl/TWOPGM.cbl:FIRSTPGM",
                EdgeKind::References,
                "CUST-NAME"
            ),
            ["cpy/CUSTREC.cpy:CUST-NAME"],
            "{edges:#?}"
        );
        assert_eq!(
            edges_from(
                &edges,
                "cbl/TWOPGM.cbl:SECONDPGM",
                EdgeKind::References,
                "CUST-NAME"
            ),
            ["cbl/TWOPGM.cbl:CUST-NAME"]
        );
    }

    /// A label binds a paragraph, never a data item of the same spelling. AMBPGM performs, from a
    /// third section, a STEP-PARA that two sections define (a label ref by name) and has a
    /// STEP-PARA data item. Since #580 the two paragraphs are two nodes (`STEP-PARA(FIRST-SECT).`,
    /// `STEP-PARA(SECOND-SECT).`), so the unqualified name is ambiguous (COBOL requires it
    /// qualified) and parks, as any label with two candidates does, rather than taking the
    /// one data item of that spelling. Each paragraph is still reached as a Function: its
    /// section falls into it (#585). DATEPGM performs paragraphs of a procedure copybook (not
    /// nodes, as CSUTLDPY in CardDemo's COACTUPC) and COPYs a data item EDIT-DATE.
    #[test]
    fn cobol_a_label_binds_a_paragraph_never_a_field() {
        let edges = cobol_role_edges(false);
        let calls_to = |source: &str, name: &str| {
            let mut t: Vec<(String, NodeKind)> = edges
                .iter()
                .filter(|(src, t, k, _)| {
                    src == source && *k == EdgeKind::Calls && t.rsplit(':').next() == Some(name)
                })
                .map(|(_, t, _, n)| (t.clone(), n.clone()))
                .collect();
            t.dedup();
            t
        };
        assert_eq!(
            calls_to("cbl/AMBPGM.cbl:AMBPGM", "STEP-PARA"),
            [("cbl/AMBPGM.cbl:STEP-PARA".to_string(), NodeKind::Function)],
            "{edges:#?}"
        );
        for name in ["EDIT-DATE", "EDIT-DATE-EXIT"] {
            assert!(
                calls_to("cbl/DATEPGM.cbl:DATEPGM", name).is_empty(),
                "{edges:#?}"
            );
        }
        assert!(
            edges
                .iter()
                .all(|(_, _, k, t)| *k != EdgeKind::Calls || *t != NodeKind::Field),
            "{edges:#?}"
        );
    }

    /// A program that CALLs itself from a paragraph binds its own Module (a recursive call).
    #[test]
    fn cobol_a_program_calling_itself_from_a_paragraph_binds_its_module() {
        let edges = cobol_role_edges(false);
        assert!(
            edges.contains(&(
                "cbl/SELFPGM.cbl:SELFPGM".to_string(),
                "cbl/SELFPGM.cbl:SELFPGM".to_string(),
                EdgeKind::Calls,
                NodeKind::Module
            )),
            "{edges:#?}"
        );
    }

    /// `CALL 'RECUR'` with two programs named RECUR is ambiguous, even though one is the caller.
    #[test]
    fn cobol_program_call_checks_uniqueness_before_self() {
        let edges = cobol_role_edges(false);
        assert!(
            edges
                .iter()
                .all(|(_, t, k, _)| *k != EdgeKind::Calls || !t.ends_with(":RECUR")),
            "{edges:#?}"
        );
    }

    /// The tier comes first: a COPYd fragment beats an item whose own groups meet the qualifiers
    /// but sits in a copybook the program does not COPY, or in another program.
    #[test]
    fn cobol_qualifier_preference_stays_inside_the_winning_tier() {
        let edges = cobol_role_edges(false);
        assert_eq!(
            edges_from(
                &edges,
                "cbl/FRAGPGM.cbl:FRAGPGM",
                EdgeKind::References,
                "BAL"
            ),
            ["cpy/ACCTFRAG.cpy:BAL"],
            "{edges:#?}"
        );
    }
}
