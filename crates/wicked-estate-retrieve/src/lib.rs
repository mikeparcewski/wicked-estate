//! `wicked-estate-retrieve` — RetrievalTool impls: 4-tool agent API + RRF hybrid (Wave 4.3, 5.3).
//!
//! # Tools
//!
//! | Tool name          | Purpose                                               |
//! |--------------------|-------------------------------------------------------|
//! | `SearchEntity`     | Find symbols by exact / substring name                |
//! | `RetrieveEntity`   | Full detail for a single symbol id                    |
//! | `TraverseGraph`    | Bounded multi-hop walk from a start symbol            |
//! | `ExportScope`      | Complete, revision-checked scope of one name (paged)  |
//! | `BlastRadius`      | Transitive dependents (reverse-reachability on Calls) |
//! | `Lineage`          | Transitive dependencies (what a symbol depends on)    |
//! | `RankHotspots`     | Most central symbols by PageRank (W4.1)               |
//! | `Communities`      | Louvain communities + summaries (W4.1)                |
//! | `ContextPack`      | Token-budgeted ranked elided-stub context (W4.2)      |
//! | `SemanticSearch`   | Embedding-based ANN search (W5.2)                     |
//! | `RulesInventory`   | List RuleSet engines + invoking code, count Rule nodes (W15) |
//! | `rules.recall`     | Faceted, severity-ordered conformance-rule recall (arch-R2) |
//!
//! Agent-behavior rules honored:
//! * R1 — never `isError: true`; empty results come back as empty `content` + diagnostic.
//! * R3 — coverage noted in `diagnostics` when a MemStore has no FTS support.
//! * R4 — output capped via `limit` / `max_nodes` / `token_budget`.
//! * R5 — placeholder staleness note emitted (full git-rev check is the MCP layer's job).
//! * R7 — low-confidence edges flagged in diagnostics when present in traversals.

// (estate#333, wicked-core#957) A diagnostic line never kills the thread that writes it. std's
// `eprintln!` PANICS when the write fails, and a Node host (wicked-crew loading wicked-core through
// its napi addon, which links this crate) hands the process a stderr that is a non-blocking pipe:
// when the reader lags, the write fails with EAGAIN and the thread dies with no trace. This
// crate-wide shadow (textual scope: every module declared below) writes the same line and drops it
// when stderr refuses it. Unit tests keep std's macro, whose output the test harness captures.
// Its only diagnostic is the fastembed fallback, so the shadow exists exactly when that call does.
#[cfg(all(not(test), feature = "fastembed"))]
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use wicked_estate_core::{
    Annotation, Direction, EdgeKind, GraphRead, Node, NodeKind, Result, RetrievalResult,
    RetrievalTool, SymbolId, SymbolQuery, TraversalSpec, edge_tags, is_advisory,
    is_structural_symbol,
};

// W12 — one-shot context bundle tool (seed + ranked neighbours + budgeted stubs). Lives in its
// own module; reuses `render_stub` / `render_context` below for budgeting (no reinvention).
pub mod context_bundle;
// wicked-garden#1652 — the complete, revision-checked scope of one name (garden's patch flow on a
// container seat). Complete-or-refused, paged under R4.
pub mod export_scope;
pub mod paging;
pub use context_bundle::ContextBundle;
pub use export_scope::ExportScope;

// arch-R2 — faceted conformance-rule recall over MCP (the wire twin of wicked-governance's
// Rust-only `recall_rules`).
pub mod rules_recall;
pub mod suggest;
pub use rules_recall::RulesRecall;

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Parse an optional `u64` field from the request JSON.
fn opt_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key)?.as_u64()
}

/// The R5 staleness line every tool emits: a placeholder this layer cannot fill (it has no git
/// root or db path), addressed to the transport. Public so a transport that computes the real
/// commits-behind (the CLI bridge) can replace it rather than print both.
pub const STALENESS_PLACEHOLDER: &str = "STALENESS: commits_behind not available at this layer — embed git rev-list delta in the MCP response";

/// The staleness note every tool emits to remind the hosting layer (the MCP server, the CLI) to
/// embed `commits_behind`: the retrieval layer cannot see git. Public so a host that runs the real
/// check can recognise the cue by value instead of by a copied literal.
pub fn staleness_note() -> String {
    STALENESS_PLACEHOLDER.to_string()
}

// Source inlining is **unbounded by default**: when a caller opts into `include_source`, it gets
// the full source unless it sets a budget. The engine does not decide the payload size — the caller
// owns its context window (agents range from small to 200K–1M tokens), so policy lives with the
// consumer, not here. R4 still governs the *default* path (source is opt-in; without it the payload
// stays tight). Callers that want a tight response set `max_source_chars` (per slice) and/or
// `max_total_source_chars` (across matches); when either bites, truncation is **loud**
// (`source_truncated: true` + `byte_range`) so an agent never silently reasons over a cut body.
const SOURCE_UNBOUNDED: usize = usize::MAX;

/// JSON value for `node.kind`, falling back to `null` on the (impossible) serialize failure.
fn kind_json(kind: &wicked_estate_core::NodeKind) -> Value {
    serde_json::to_value(kind).unwrap_or(Value::Null)
}

/// 1-based start line (the field the CLI prints as `line+1`). The on-disk span is 0-based.
fn line_1based(node: &wicked_estate_core::Node) -> u64 {
    node.location.span.start_line as u64 + 1
}

/// Denormalize a [`SymbolId`] endpoint into `{symbol, name, kind, file, line, line_1based}` so graph-tool
/// callers don't need an N+1 `RetrieveEntity` round-trip per edge endpoint.
///
/// `cache` memoizes node lookups within a single tool invocation: an edge's two endpoints, and the
/// endpoints shared across many edges, resolve with at most one `get_node` per distinct id. A
/// `None` cache entry records a confirmed miss (id not in the graph) so we never re-query it.
///
/// When the id is **not** a node in the graph (e.g. a dangling edge to a symbol from another file),
/// only `{symbol}` is emitted — the caller still gets the id, just without the denormalized detail.
fn endpoint_json(
    store: &dyn GraphRead,
    id: &SymbolId,
    cache: &mut HashMap<SymbolId, Option<wicked_estate_core::Node>>,
) -> Result<Value> {
    if !cache.contains_key(id) {
        let node = store.get_node(id)?;
        cache.insert(id.clone(), node);
    }
    match cache.get(id).and_then(|o| o.as_ref()) {
        Some(node) => Ok(json!({
            "symbol": node.symbol.as_str(),
            "name": node.name,
            "kind": kind_json(&node.kind),
            "file": node.location.file,
            "line": node.location.span.start_line as u64,
            "line_1based": line_1based(node),
        })),
        // Endpoint not in the graph — return the bare id so the edge is still traceable.
        None => Ok(json!({ "symbol": id.as_str() })),
    }
}

/// Provenance rendered as the serde snake_case tag (R7 — provenance visible on every edge).
fn provenance_json(p: &wicked_estate_core::Provenance) -> Value {
    serde_json::to_value(p).unwrap_or(Value::Null)
}

/// Denormalize one [`wicked_estate_core::Edge`] into a self-contained JSON object: both endpoints
/// expanded (via [`endpoint_json`]) plus the edge's `{confidence, provenance, resolved_by}` inline,
/// so an agent reading a traversal never has to look an endpoint up or guess an edge's trust (R7).
fn edge_json(
    store: &dyn GraphRead,
    edge: &wicked_estate_core::Edge,
    cache: &mut HashMap<SymbolId, Option<wicked_estate_core::Node>>,
) -> Result<Value> {
    Ok(json!({
        "source": endpoint_json(store, &edge.source, cache)?,
        "target": endpoint_json(store, &edge.target, cache)?,
        "kind": kind_json_edge(&edge.kind),
        "confidence": edge.confidence.get(),
        "provenance": provenance_json(&edge.provenance),
        "resolved_by": edge.resolved_by,
    }))
}

/// JSON value for an [`wicked_estate_core::EdgeKind`].
fn kind_json_edge(kind: &EdgeKind) -> Value {
    serde_json::to_value(kind).unwrap_or(Value::Null)
}

/// Parse the source-inlining options from a request:
/// * `include_source` (default `false`),
/// * `max_source_chars` — optional per-slice cap; **unbounded** if omitted,
/// * `max_total_source_chars` — optional across-matches total budget; **unbounded** if omitted.
///
/// Defaults are unbounded ("all") so the caller — which knows its own context window — owns the
/// budget; the engine does not impose one. When a cap is set and bites, truncation is loud
/// (`source_truncated` + `byte_range`). Returns `(include, per_slice_cap, total_budget)`.
fn parse_source_opts(request: &Value) -> (bool, usize, usize) {
    let include = request
        .get("include_source")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_chars = opt_u64(request, "max_source_chars")
        .map(|v| v as usize)
        .unwrap_or(SOURCE_UNBOUNDED);
    let total_budget = opt_u64(request, "max_total_source_chars")
        .map(|v| v as usize)
        .unwrap_or(SOURCE_UNBOUNDED);
    (include, max_chars, total_budget)
}

/// Attach source/provenance fields to a node's JSON payload, in place, honoring the per-node and
/// total-payload char budgets (R4). Mutates `obj`, returns the number of source chars charged
/// against the running `total_budget_remaining`.
///
/// Behavior:
/// * Always adds `blob_sha` when the store has a git blob SHA for the node's file (Deliverable 5;
///   file-granularity — see the report note). Absent otherwise.
/// * When `include_source` and the store can produce a slice (`symbol_source`), adds:
///   - `source` — the byte slice, truncated to `min(max_source_chars, total_budget_remaining)`;
///   - `byte_range` — `[start_byte, end_byte]` from the span (always, when source is attempted);
///   - `source_truncated` — `true` iff the stored slice was longer than what was emitted.
/// * When `include_source` but no slice is available (zero span / content not stored), adds
///   `source: null` + the `byte_range` so the caller can fetch the bytes itself, and pushes a
///   diagnostic.
fn attach_source(
    obj: &mut serde_json::Map<String, Value>,
    store: &dyn GraphRead,
    node: &wicked_estate_core::Node,
    include_source: bool,
    max_source_chars: usize,
    total_budget_remaining: &mut usize,
    diag: &mut Vec<String>,
) -> Result<()> {
    // blob_sha is independent of include_source: it is a cheap, content-addressed file-version id.
    if let Some(sha) = store.file_git_sha(&node.location.file)? {
        obj.insert("blob_sha".to_string(), json!(sha));
    }

    if !include_source {
        return Ok(());
    }

    let span = node.location.span;
    let byte_range = json!([span.start_byte, span.end_byte]);

    match store.symbol_source(node)? {
        Some(src) => {
            let per_node_cap = max_source_chars.min(*total_budget_remaining);
            // Truncate on a char boundary so we never split a multi-byte UTF-8 scalar.
            let (slice, truncated) = if src.chars().count() > per_node_cap {
                let taken: String = src.chars().take(per_node_cap).collect();
                (taken, true)
            } else {
                (src, false)
            };
            *total_budget_remaining = total_budget_remaining.saturating_sub(slice.chars().count());
            // Once per answer that returns stored source text: what redaction does and does not
            // cover (#405, D1 residuals).
            if !diag
                .iter()
                .any(|d| d == wicked_estate_core::redact::PRIVACY_NOTE)
            {
                diag.push(wicked_estate_core::redact::PRIVACY_NOTE.to_string());
            }
            obj.insert("source".to_string(), json!(slice));
            obj.insert("byte_range".to_string(), byte_range);
            if truncated {
                obj.insert("source_truncated".to_string(), json!(true));
            }
        }
        None => {
            // Source requested but unavailable — be honest (R3/R5): emit null + the byte range so
            // the agent can still locate the bytes, and say why once.
            obj.insert("source".to_string(), Value::Null);
            obj.insert("byte_range".to_string(), byte_range);
            diag.push(format!(
                "source unavailable for '{}' (file content not stored or zero-span span); \
                 byte_range provided — re-run 'index' to populate content",
                node.symbol.as_str()
            ));
        }
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Annotations in structured payloads  (Chunk 3 — typed-annotation consumer surface)
// ─────────────────────────────────────────────────────────────────────────────

/// R4 payload cap: at most this many annotation **items** are inlined per entity in a structured
/// payload — MCP `RetrieveEntity` and the CLI's `nodes --json` / `source --json`, which all build
/// their lists through [`payload_annotations_json`]. `annotation_summary.count` / `by_type` always
/// reflect the TRUE totals so a consumer sees it was capped. The CLI `annotations` query is **not**
/// capped — only payloads.
pub const MAX_PAYLOAD_ANNOTATIONS: usize = 20;

/// Render one [`Annotation`] as the payload JSON object the consumer spec fixes:
/// `{ type, key, value, confidence, provenance, author, ts, advisory, source_type,
/// extraction_method, last_verified }`. `advisory` is computed from the type via [`is_advisory`]
/// (gate "is this a fact?" off the computed field, never the type string — a custom advisory-like
/// type can opt in later without consumer changes). The evidence-envelope trio (`source_type` /
/// `extraction_method` / `last_verified`) is surfaced so a consuming agent can answer "what kind of
/// source backed this, by what method, and is it still fresh?" — the audit-traceability the
/// envelope adds. Additive: existing consumers that ignore the new keys are unaffected.
///
/// The ONE annotation renderer: the MCP payloads here and every CLI `--json` arm (`annotations`,
/// `stale-annotations`, `nodes`, `source`) call it, so the two surfaces cannot drift apart (#204 —
/// the CLI's private copy dropped the envelope, and `stale-annotations --json` showed only `ts`).
pub fn annotation_json(a: &Annotation) -> Value {
    json!({
        "type": a.r#type,
        "key": a.key,
        "value": a.value,
        "confidence": a.confidence,
        "provenance": a.provenance,
        "author": a.author,
        "ts": a.ts,
        "advisory": is_advisory(&a.r#type),
        "source_type": a.source_type,
        "extraction_method": a.extraction_method,
        "last_verified": a.last_verified,
    })
}

/// The `annotation_summary` object — `{count, by_type, has_advisory}` — over the FULL annotation
/// set, never the capped slice. `count` is the true total; `by_type` a per-`type` tally
/// (deterministic key order); `has_advisory` is true iff any annotation is advisory-class. The
/// cheap-triage field a consumer reads instead of pulling every value.
pub fn annotation_summary(anns: &[Annotation]) -> Value {
    let mut by_type: BTreeMap<&str, u64> = BTreeMap::new();
    let mut has_advisory = false;
    for a in anns {
        *by_type.entry(a.r#type.as_str()).or_insert(0) += 1;
        has_advisory |= is_advisory(&a.r#type);
    }
    json!({
        "count": anns.len(),
        "by_type": by_type,
        "has_advisory": has_advisory,
    })
}

/// The inline `annotations` list for a payload: ranked **advisory-class first, then `ts`
/// descending** (newest first), truncated to [`MAX_PAYLOAD_ANNOTATIONS`], each item rendered by
/// [`annotation_json`]. Ranked at every size, not only over the cap, so the order does not flip
/// when an entity crosses 20 and the trust-relevant rows (R7) always lead. The sort is stable:
/// equal-`ts` rows keep the store's insertion order.
///
/// The ONE cap/rank rule for every payload surface — before this, the CLI kept its own copy that
/// ranked always while this crate ranked only over the cap, so the same entity listed its
/// annotations in different orders over MCP and `nodes --json`.
pub fn payload_annotations_json(anns: &[Annotation]) -> Vec<Value> {
    let mut ranked: Vec<&Annotation> = anns.iter().collect();
    ranked.sort_by(|a, b| {
        let adv = is_advisory(&b.r#type).cmp(&is_advisory(&a.r#type)); // advisory (true) first
        adv.then_with(|| b.ts.cmp(&a.ts)) // then newest first
    });
    ranked
        .into_iter()
        .take(MAX_PAYLOAD_ANNOTATIONS)
        .map(annotation_json)
        .collect()
}

/// Build the `(annotations, annotation_summary)` payload pair for a symbol, or `None` when the
/// symbol has **no** annotations (so callers omit both fields — additive, R4-friendly). The list
/// is [`payload_annotations_json`]; the summary is [`annotation_summary`] over the TRUE totals.
fn annotation_payload(store: &dyn GraphRead, id: &SymbolId) -> Result<Option<(Value, Value)>> {
    let anns = store.annotations(id)?;
    if anns.is_empty() {
        return Ok(None);
    }
    Ok(Some((
        Value::Array(payload_annotations_json(&anns)),
        annotation_summary(&anns),
    )))
}

/// Name/FTS candidates **for a symbol seed**, with synthetic value-flow slots excluded.
///
/// Value slots (a callable's locals, parameters and return values) reuse ordinary node kinds and
/// carry the BARE source identifier, so for a common name they displace every real symbol: on a
/// real repo `name:"id"` returned 20 of 20 synthetic locals where it had returned `SHORT_ID`,
/// `short7`, … (wicked-estate#207 review, C4). Every tool that turns a NAME into a symbol seeds
/// through here — `SearchEntity`, `ContextPack`, `ContextBundle`, `budget_context` — so the rule
/// lives in one place rather than in four copies. Value slots stay addressable by exact
/// [`SymbolId`], and `SearchEntity` re-admits them with `include_values=true`.
///
/// The exclusion runs in the store, before `limit` ([`GraphRead::find_structural_symbols`], #218),
/// so the `want` real symbols are exact — no over-fetch, no escalation. The hidden count is the
/// number of value slots among the first `want` raw matches: the slots that WOULD have displaced a
/// real symbol in an unfiltered answer (one more bounded query), which is what the
/// `include_values=true` hint is about.
///
/// Returns the surviving nodes (at most `want`) and the number of slots hidden.
pub(crate) fn find_seed_symbols(
    store: &dyn GraphRead,
    base: &SymbolQuery,
    want: usize,
) -> Result<(Vec<Node>, usize)> {
    let mut query = base.clone();
    query.limit = Some(want);
    let kept = store.find_structural_symbols(&query)?;
    let hidden = store
        .find_symbols(&query)?
        .iter()
        .filter(|n| !is_structural_symbol(n))
        .count();
    Ok((kept, hidden))
}

// ─────────────────────────────────────────────────────────────────────────────
// SearchEntity
// ─────────────────────────────────────────────────────────────────────────────

/// Search symbols by exact or substring name.
///
/// **Request shape**
/// ```json
/// { "name": "foo", "limit": 20 }
/// ```
/// * `name` (required) — searched as both an exact match and a substring match against `name +
///   signature`.  If the store has native FTS the text field drives it; otherwise the in-process
///   filter is used.
/// * `limit` (optional, default 20, max 100) — max results.
/// * `include_source` (optional, default `false`) — attach each match's exact byte slice, bounded
///   by `max_source_chars` per match plus a total-payload budget across matches (R4).
/// * `max_source_chars` (optional) — per-match char cap; **unbounded** if omitted.
/// * `max_total_source_chars` (optional) — total source budget across all matches; **unbounded** if
///   omitted. Set either to constrain output for a small-context caller; when a cap bites, source is
///   truncated first and marked loudly (`source_truncated` + `byte_range`). `limit` bounds match count.
///
/// **Response `content` shape**
/// ```json
/// { "matches": [ { "symbol": "…", "name": "foo", "kind": "function", "file": "src/lib.rs",
///                  "line": 11, "line_1based": 12, "end_line": 14, "end_line_1based": 15,
///                  "signature": "fn foo() -> u32",
///                  "blob_sha": "…",                       // present iff file has a git blob SHA
///                  "source": "fn foo() …",                // present iff include_source
///                  "byte_range": [120, 168], "source_truncated": false }, … ], "total": 3 }
/// ```
/// `line` stays 0-based for compat; `line_1based` matches the CLI's printed line.
#[derive(Debug, Default)]
pub struct SearchEntity;

impl RetrievalTool for SearchEntity {
    fn name(&self) -> &str {
        "SearchEntity"
    }

    fn description(&self) -> &str {
        "Search the code graph for symbols matching a name (exact or substring). \
         Returns ranked matches with name, kind, file:line, and signature."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        let name_val = match request.get("name").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                return Ok(RetrievalResult {
                    content: json!({ "matches": [], "total": 0 }),
                    diagnostics: vec![
                        "SearchEntity: 'name' field is required and must be a non-empty string"
                            .to_string(),
                    ],
                });
            }
        };

        let raw_limit = opt_u64(request, "limit")
            .unwrap_or(20)
            .min(SEARCH_LIMIT_CEILING) as usize;

        // Synthetic value-flow slots (a callable's locals, parameters, returns) carry ordinary
        // kinds and BARE source identifiers, so for a common name they displace every real symbol:
        // on a real repo `{"name":"id"}` returned 20 of 20 synthetic locals where it had returned
        // `SHORT_ID`, `short7`, … (wicked-estate#207 review, C4). They are excluded unless the
        // caller opts in — the same opt-in shape `Lineage`'s `relation` uses — and the store is
        // over-fetched so the exclusion costs recall, not matches.
        let include_values = request
            .get("include_values")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Two-pass: exact first, then substring (deduplicated).
        let exact_query = SymbolQuery {
            exact_name: Some(name_val.clone()),
            limit: Some(raw_limit),
            ..Default::default()
        };
        let text_query = SymbolQuery {
            text: Some(name_val.clone()),
            limit: Some(raw_limit),
            ..Default::default()
        };
        let (mut exact_hits, text_hits, hidden) = if include_values {
            (
                store.find_symbols(&exact_query)?,
                store.find_symbols(&text_query)?,
                0,
            )
        } else {
            let (exact, hidden_exact) = find_seed_symbols(store, &exact_query, raw_limit)?;
            let (text, hidden_text) = find_seed_symbols(store, &text_query, raw_limit)?;
            (exact, text, hidden_exact + hidden_text)
        };

        // Merge: exact first, then text hits not already present.
        let exact_ids: std::collections::HashSet<_> =
            exact_hits.iter().map(|n| n.symbol.clone()).collect();
        for n in text_hits {
            if !exact_ids.contains(&n.symbol) {
                exact_hits.push(n);
            }
        }

        let mut diag = Vec::new();
        diag.extend(clamp_note(request, "limit", SEARCH_LIMIT_CEILING));
        if hidden > 0 {
            // R7/R5: never silently drop matches — name the count and the way back in.
            diag.push(format!(
                "SearchEntity: hid {hidden} synthetic value-flow slot(s) matching \'{name_val}\'; \
                 pass include_values=true to search them (they are queried by SymbolId, e.g. \
                 Lineage relation=flows_to)"
            ));
        }
        exact_hits.truncate(raw_limit);

        // (#358) A miss says so — `resolved: false` + ranked suggestions — never a bare empty.
        // Resolution is decided independently of `limit`: `limit: 0` asks for no rows, it does
        // not make an indexed name a miss (codex review of #367).
        let resolves = !exact_hits.is_empty()
            || (raw_limit == 0 && {
                let any = |q: &SymbolQuery| -> Result<bool> {
                    let mut one = q.clone();
                    one.limit = Some(1);
                    Ok(!find_seed_symbols(store, &one, 1)?.0.is_empty())
                };
                any(&exact_query)? || any(&text_query)?
            });
        let miss = if !resolves {
            let found = suggest::suggest(store, &name_val, suggest::SUGGEST_K_DEFAULT)?;
            diag.push(suggest::name_miss_diagnostic(&name_val, &found.0));
            Some(found)
        } else {
            None
        };
        if !store.capabilities().full_text_search {
            diag.push(
                "COVERAGE: store does not support native FTS; using in-process substring filter"
                    .to_string(),
            );
        }
        diag.push(staleness_note());

        let (include_source, max_source_chars, total_source_budget) = parse_source_opts(request);
        // Unbounded by default (the caller owns its context budget); `max_total_source_chars`
        // constrains total source across matches, `max_source_chars` per slice. `limit` already
        // bounds the match count. Only consumed when include_source is set; truncation is loud.
        let mut budget_remaining: usize = total_source_budget;

        let mut matches: Vec<Value> = Vec::with_capacity(exact_hits.len());
        for n in &exact_hits {
            let mut obj = serde_json::Map::new();
            obj.insert("symbol".to_string(), json!(n.symbol.as_str()));
            obj.insert("name".to_string(), json!(n.name));
            obj.insert("kind".to_string(), kind_json(&n.kind));
            obj.insert("file".to_string(), json!(n.location.file));
            // Existing 0-based `line` kept for compat; 1-based + end lines added additively.
            obj.insert("line".to_string(), json!(n.location.span.start_line));
            obj.insert("line_1based".to_string(), json!(line_1based(n)));
            obj.insert("end_line".to_string(), json!(n.location.span.end_line));
            obj.insert(
                "end_line_1based".to_string(),
                json!(n.location.span.end_line as u64 + 1),
            );
            obj.insert(
                "signature".to_string(),
                json!(n.signature.as_deref().unwrap_or("")),
            );
            attach_source(
                &mut obj,
                store,
                n,
                include_source,
                max_source_chars,
                &mut budget_remaining,
                &mut diag,
            )?;
            matches.push(Value::Object(obj));
        }

        let total = matches.len();
        let mut content = json!({ "matches": matches, "total": total, "resolved": miss.is_none() });
        if let Some((found, truncated)) = &miss {
            suggest::mark_miss(&mut content, &name_val, found, *truncated);
        }
        Ok(RetrievalResult {
            content,
            diagnostics: diag,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RetrieveEntity
// ─────────────────────────────────────────────────────────────────────────────

/// Full detail for a single symbol id.
///
/// **Request shape**
/// ```json
/// { "symbol": "<id>", "include_source": false, "max_source_chars": 2000 }
/// ```
/// * `symbol` (required) — stable [`SymbolId`].
/// * `include_source` (optional, default `false`) — when `true`, attach the symbol's exact byte
///   slice (full body by default). Default-off keeps the payload small (R4).
/// * `max_source_chars` (optional) — per-slice char cap; **unbounded** if omitted. When set and it
///   bites, the slice is truncated and marked loudly (`source_truncated` + `byte_range`).
///
/// **Response `content` shape**
/// ```json
/// { "found": true, "symbol": "…", "name": "foo", "kind": "function",
///   "language": "rust", "file": "src/lib.rs",
///   "line": 11, "line_1based": 12, "end_line": 14, "end_line_1based": 15,
///   "signature": "fn foo() -> u32", "doc": "…",
///   "blob_sha": "…",                                  // present iff the file has a git blob SHA
///   "source": "fn foo() -> u32 { … }",                // present iff include_source
///   "byte_range": [120, 168], "source_truncated": false,
///   "annotations": [ { "type":"assumption", "key":"…", "value":"…", "confidence":0.7,
///                      "provenance":"…", "author":"…", "ts":1718500000,
///                      "advisory":true } ],            // present iff the symbol has annotations
///   "annotation_summary": { "count": 3, "by_type": {"note":2,"assumption":1},
///                           "has_advisory": true } }   // present iff the symbol has annotations
/// ```
/// `line` stays 0-based for backward compatibility; `line_1based` matches what the CLI prints.
/// `annotations` / `annotation_summary` are additive and emitted **only when the symbol has
/// annotations**. `annotations` is R4-capped at 20 items (advisory-class first, then `ts` desc);
/// `annotation_summary.count` / `by_type` always reflect the TRUE totals, so a consumer can tell
/// the inline list was capped. Per-item `advisory` is computed from the type (assumption/question).
/// When the symbol is not found `found` is `false` and the other fields are absent; a diagnostic
/// is emitted instead of an error (R1).
#[derive(Debug, Default)]
pub struct RetrieveEntity;

impl RetrievalTool for RetrieveEntity {
    fn name(&self) -> &str {
        "RetrieveEntity"
    }

    fn description(&self) -> &str {
        "Retrieve full detail for a single symbol by its stable id. \
         Returns name, kind, language, file:line, signature, and doc comment."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        let id_str = match request.get("symbol").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                return Ok(RetrievalResult {
                    content: json!({ "found": false }),
                    diagnostics: vec!["RetrieveEntity: 'symbol' field is required".to_string()],
                });
            }
        };

        let id = SymbolId(id_str.clone());
        let mut diag = vec![staleness_note()];

        match store.get_node(&id)? {
            None => {
                diag.push(format!(
                    "RetrieveEntity: symbol '{id_str}' not found in graph"
                ));
                Ok(RetrievalResult {
                    content: json!({ "found": false, "symbol": id_str }),
                    diagnostics: diag,
                })
            }
            Some(node) => {
                // Single node: the per-slice cap is the only bound (no across-matches total).
                // Unbounded by default; `max_source_chars` constrains if the caller sets it.
                let (include_source, max_source_chars, _total) = parse_source_opts(request);
                let mut budget_remaining: usize = SOURCE_UNBOUNDED;

                let mut obj = serde_json::Map::new();
                obj.insert("found".to_string(), json!(true));
                obj.insert("symbol".to_string(), json!(node.symbol.as_str()));
                obj.insert("name".to_string(), json!(node.name));
                obj.insert("kind".to_string(), kind_json(&node.kind));
                obj.insert("language".to_string(), json!(node.language.as_str()));
                obj.insert("file".to_string(), json!(node.location.file));
                // Existing 0-based `line` preserved for compat; richer line fields added additively.
                obj.insert("line".to_string(), json!(node.location.span.start_line));
                obj.insert("line_1based".to_string(), json!(line_1based(&node)));
                obj.insert("end_line".to_string(), json!(node.location.span.end_line));
                obj.insert(
                    "end_line_1based".to_string(),
                    json!(node.location.span.end_line as u64 + 1),
                );
                obj.insert(
                    "signature".to_string(),
                    json!(node.signature.as_deref().unwrap_or("")),
                );
                obj.insert("doc".to_string(), json!(node.doc.as_deref().unwrap_or("")));
                attach_source(
                    &mut obj,
                    store,
                    &node,
                    include_source,
                    max_source_chars,
                    &mut budget_remaining,
                    &mut diag,
                )?;

                // Typed annotations (Chunk 3): inline `annotations` + `annotation_summary`, but
                // only when the symbol actually has annotations (additive — absent otherwise). The
                // inline list is R4-capped; the summary always carries the true totals.
                if let Some((annotations, summary)) = annotation_payload(store, &node.symbol)? {
                    obj.insert("annotations".to_string(), annotations);
                    obj.insert("annotation_summary".to_string(), summary);
                }

                Ok(RetrievalResult {
                    content: Value::Object(obj),
                    diagnostics: diag,
                })
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// TraverseGraph
// ─────────────────────────────────────────────────────────────────────────────

/// Bounded multi-hop traversal from a start symbol.
///
/// **Request shape**
/// ```json
/// { "symbol": "<id-name-or-path>", "depth": 4, "direction": "dependencies",
///   "edge_kinds": ["calls", "imports"], "max_nodes": 200 }
/// ```
/// * `symbol`     — required; a `SymbolId`, an exact symbol name, or a file path (resolved like
///   the CLI's `traverse` operand). A name several symbols share is refused with the candidate
///   ids; a start that resolves to nothing and reaches nothing answers `resolved: false` with
///   ranked `suggestions` (#358), never a bare empty subgraph.
/// * `depth`      — optional, default 4, max 16.
/// * `direction`  — `"dependencies"` (default) | `"dependents"` | `"both"`.
/// * `edge_kinds` — optional array of edge kinds; absent or empty = all kinds. A built-in by its
///   stored spelling (`calls`), a tag bare (`flows_to`), as `other:flows_to` or as
///   `{"other":"flows_to"}`. A case variant of a built-in (`Calls`), an empty string or any other
///   JSON shape is `Error::Invalid` naming the entry — never dropped (#361). The reply echoes the
///   effective `edge_kinds`.
/// * `max_nodes`  — optional, default 200, max 1 000.
///
/// **Response `content` shape**
/// ```json
/// { "nodes": [ { "symbol": "…", "name": "…", "kind": "…",
///                "file": "…", "line": 11, "line_1based": 12 }, … ],
///   "edges": [ { "source": { "symbol": "…", "name": "…", "kind": "…",
///                            "file": "…", "line": 11, "line_1based": 12 },
///                "target": { … }, "kind": "calls",
///                "confidence": 1.0, "provenance": "parsed",
///                "resolved_by": "scip-rust" }, … ],
///   "depths": { "<id>": 1, … }, "truncated": false }
/// ```
/// Edge endpoints are **denormalized** (name/kind/file/line inline) so an agent never needs an
/// N+1 `RetrieveEntity` per endpoint; each edge also carries `{confidence, provenance, resolved_by}`
/// so heuristic edges are never mistaken for facts (R7).
#[derive(Debug, Default)]
pub struct TraverseGraph;

fn parse_direction(v: &Value) -> Direction {
    match v.get("direction").and_then(|d| d.as_str()) {
        Some("dependents") => Direction::Dependents,
        Some("both") => Direction::Both,
        _ => Direction::Dependencies,
    }
}

/// `edge_kinds`, parsed by the one core parser ([`EdgeKind::parse_user_value`]). An absent or
/// `null` key, or an empty array, is "no filter". Every other input either parses entry-for-entry
/// or is refused naming the bad entry — no entry is ever dropped, so a non-empty request can never
/// collapse to the empty list every store reads as "all kinds" (#361).
fn parse_edge_kinds(tool: &str, v: &Value) -> std::result::Result<Vec<EdgeKind>, String> {
    let arr = match v.get("edge_kinds") {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Array(arr)) => arr,
        Some(other) => {
            return Err(format!(
                "{tool}: edge_kinds must be an array of edge kinds, got {other}"
            ));
        }
    };
    arr.iter()
        .map(|item| {
            EdgeKind::parse_user_value(item)
                .map_err(|e| format!("{tool}: edge_kinds entry {item} refused — {e}"))
        })
        .collect()
}

/// The honesty clause naming WHICH cap cut a traversal, for a tool diagnostic.
///
/// The pre-#190 messages named both caps unconditionally ("truncated at depth=8 / max_nodes=5000")
/// while the flag gating them only ever tracked the node cap — so the one cause the message could
/// have reported was the one it never fired on. Now the cause is read from the subgraph and the
/// message states only the cap that actually bit. Returns `None` when nothing was cut.
///
/// `depth_ceiling` is the tool's clamp on `depth`: at the ceiling, "raise `depth`" is advice the
/// caller cannot act on, so the message says the ceiling was hit instead.
fn truncation_cause(
    sub: &wicked_estate_core::Subgraph,
    max_depth: u32,
    depth_ceiling: u32,
    max_nodes: usize,
) -> Option<String> {
    let remedy = if max_depth < depth_ceiling {
        "raise `depth`".to_string()
    } else {
        format!("`depth` is already at this tool's ceiling ({depth_ceiling}) and cannot go further")
    };
    match (sub.depth_horizon_reached, sub.node_cap_reached) {
        (false, false) => None,
        (true, false) => Some(format!(
            "cut at depth={max_depth} (the depth horizon; more results exist further out — \
             {remedy})"
        )),
        (false, true) => Some(format!(
            "cut by the node cap (max_nodes={max_nodes}); more results exist"
        )),
        (true, true) => Some(format!(
            "cut at depth={max_depth} AND by the node cap (max_nodes={max_nodes}); more results \
             exist — {remedy}"
        )),
    }
}

/// `depth` ceilings of the graph tools. Named so `truncation_cause` and the clamps cannot drift.
const TRAVERSE_DEPTH_CEILING: u32 = 16;
/// `max_nodes` ceiling of [`TraverseGraph`]. Named so the clamp and its diagnostic cannot drift.
const TRAVERSE_MAX_NODES_CEILING: usize = 1_000;
/// Each tool's caller-value ceilings, read by both its clamp and its `clamp_note` call so the
/// `CLAMPED:` line can never name a different ceiling than the one applied.
const SEARCH_LIMIT_CEILING: u64 = 100;
const PATH_DEPTH_CEILING: u64 = 16;
const PATH_MAX_NODES_CEILING: u64 = 5_000;
const RANK_LIMIT_CEILING: u64 = 200;
const COMMUNITIES_LIMIT_CEILING: u64 = 200;
const SEMANTIC_K_CEILING: u64 = 100;

/// A `CLAMPED:` diagnostic when the request's `key` exceeds `ceiling` and was clamped to it;
/// `None` when the value is absent or within bounds. Every tool that lowers a caller-supplied
/// value to a ceiling pushes this, so a cap is never silent (wicked-estate#190), whichever
/// transport serves it. Floor clamps (`0` → `1`) are not reported. `Lineage` is the exception
/// until WAVE-PLAN W8.5.
fn clamp_note(request: &Value, key: &str, ceiling: u64) -> Option<String> {
    let asked = opt_u64(request, key)?;
    (asked > ceiling).then(|| {
        format!("CLAMPED: {key}={asked} is above this tool's ceiling; used {key}={ceiling}")
    })
}
/// The deepest BlastRadius / Lineage walk the MCP tools accept. Public so the CLI's
/// `blast-radius --depth` enforces the same ceiling (a cyclic graph's recursive walk grows with
/// depth: `--depth 100000` ran past 20 s and 397 MB on estate's own graph).
pub const BLAST_DEPTH_CEILING: u32 = 24;

impl RetrievalTool for TraverseGraph {
    fn name(&self) -> &str {
        "TraverseGraph"
    }

    fn description(&self) -> &str {
        "Bounded multi-hop walk from a start symbol. Returns the subgraph (nodes, edges, depths) \
         reachable within the given depth and node caps. Supports forward (dependencies), \
         reverse (dependents), and bidirectional traversal. \
         For rules engine connections: use edge_kinds=[\"invoked_by\"] to trace code→rules, \
         [\"governs\"] for ruleset→rule structure, [\"evaluates\"] for rule→condition. \
         `symbol` takes a SymbolId, an exact symbol name, or a file path; a name several \
         symbols share is an error listing their ids. `resolved: false` means the start is not \
         in the graph: the empty subgraph is a miss, not an answer (read `suggestions`)."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        let edge_kinds = parse_edge_kinds("TraverseGraph", request)
            .map_err(wicked_estate_core::Error::Invalid)?;
        // The effective filter, echoed in every reply (#361, as #211 did for Lineage): a tag that
        // matches no edge then reads as a labelled empty result, never as a silent widening.
        // `[]` = every kind. Stored spelling, the form `export` / `path --json` print.
        let edge_kinds_echo = serde_json::to_value(&edge_kinds).unwrap_or_else(|_| json!([]));
        let id_str = match request.get("symbol").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                return Ok(RetrievalResult {
                    // (#227) The cause keys every other reply carries.
                    content: json!({
                        "nodes": [], "edges": [], "depths": {}, "truncated": false,
                        "edge_kinds": edge_kinds_echo,
                        "depth_horizon_reached": false,
                        "node_cap_reached": false,
                        "searched_depth": opt_u64(request, "depth").unwrap_or(4).min(TRAVERSE_DEPTH_CEILING as u64),
                    }),
                    diagnostics: vec!["TraverseGraph: 'symbol' field is required".to_string()],
                });
            }
        };

        let max_depth = opt_u64(request, "depth")
            .unwrap_or(4)
            .min(TRAVERSE_DEPTH_CEILING as u64) as u32;
        let max_nodes = opt_u64(request, "max_nodes")
            .unwrap_or(200)
            .min(TRAVERSE_MAX_NODES_CEILING as u64) as usize;
        let direction = parse_direction(request);

        let spec = TraversalSpec {
            direction,
            edge_kinds,
            max_depth,
            max_nodes,
            min_confidence: 0.0,
        };

        let (start, start_resolved) = resolve_single_start(store, self.name(), &id_str)?;
        let mut diag = vec![staleness_note()];
        // A clamp the caller cannot see is worse than the clamp (the #190 lesson): asking for
        // depth 99 and silently getting 16 reads as "searched everything". `searched_depth` in
        // the payload carries the effective value; this names the clamp in words.
        diag.extend(clamp_note(request, "depth", TRAVERSE_DEPTH_CEILING as u64));
        diag.extend(clamp_note(
            request,
            "max_nodes",
            TRAVERSE_MAX_NODES_CEILING as u64,
        ));

        let subgraph = store.traverse(&start, &spec)?;

        // A start that is no symbol and reaches nothing is a NAME MISS, not an isolated node
        // (#358): an empty subgraph for a name the graph does not hold reads as "nothing
        // connects to it". The reply says `resolved: false` with ranked suggestions.
        let miss = !start_resolved && subgraph.nodes.is_empty() && subgraph.edges.is_empty();
        let miss_suggestions = if miss {
            let found = suggest::suggest(store, &id_str, suggest::SUGGEST_K_DEFAULT)?;
            diag.push(suggest::name_miss_diagnostic(&id_str, &found.0));
            Some(found)
        } else {
            if subgraph.nodes.is_empty() {
                diag.push(format!(
                    "TraverseGraph: no nodes reachable from '{}' under given spec",
                    echo_name(&id_str)
                ));
            }
            None
        };
        if let Some(cause) =
            truncation_cause(&subgraph, max_depth, TRAVERSE_DEPTH_CEILING, max_nodes)
        {
            diag.push(format!("TraverseGraph: result truncated — {cause}"));
        }
        // A name that is not a built-in kind is taken as a tag (#361), so a typo (`call`) follows
        // nothing. Say which one matched no edge (#768); a missed start has its own note above.
        for kind in spec.edge_kinds.iter().filter(|_| !miss) {
            if let EdgeKind::Other(tag) = kind {
                if !subgraph.edges.iter().any(|e| e.kind == *kind) {
                    diag.push(format!(
                        "TraverseGraph: this walk reached no edge of kind '{}'. It is not a \
                         built-in kind, so it was taken as a tag; the built-in kinds are: {}",
                        echo_name(tag),
                        EdgeKind::builtin_spellings()
                    ));
                }
            }
        }

        // R7 — flag any low-confidence edges.
        let low_conf: usize = subgraph
            .edges
            .iter()
            .filter(|e| e.confidence.get() < 0.5)
            .count();
        if low_conf > 0 {
            diag.push(format!(
                "R7-CONFIDENCE: {low_conf} edge(s) below 0.5 confidence in result set"
            ));
        }

        let nodes_json: Vec<Value> = subgraph
            .nodes
            .iter()
            .map(|n| {
                json!({
                    "symbol": n.symbol.as_str(),
                    "name": n.name,
                    "kind": kind_json(&n.kind),
                    "file": n.location.file,
                    "line": n.location.span.start_line,
                    "line_1based": line_1based(n),
                })
            })
            .collect();

        // Denormalize edge endpoints (Deliverable 1): each endpoint expands to
        // {symbol,name,kind,file,line_1based} and the edge carries {confidence,provenance,
        // resolved_by} inline (R7) — no N+1 RetrieveEntity follow-ups. Endpoint lookups are
        // memoized for the whole result set.
        let mut node_cache: HashMap<SymbolId, Option<wicked_estate_core::Node>> = HashMap::new();
        // Seed the cache with nodes already in hand (avoids re-querying for endpoints).
        for n in &subgraph.nodes {
            node_cache.insert(n.symbol.clone(), Some(n.clone()));
        }
        let mut edges_json: Vec<Value> = Vec::with_capacity(subgraph.edges.len());
        for e in &subgraph.edges {
            edges_json.push(edge_json(store, e, &mut node_cache)?);
        }

        let mut content = json!({
            "resolved": !miss,
            "nodes": nodes_json,
            "edges": edges_json,
            "depths": subgraph.depths,
            "truncated": subgraph.truncated,
            // WHICH cap bit, in the payload and not only the diagnostic — an agent that
            // branches on completeness reads `content`, not prose (wicked-estate#190).
            "depth_horizon_reached": subgraph.depth_horizon_reached,
            "node_cap_reached": subgraph.node_cap_reached,
            "searched_depth": max_depth,
            "edge_kinds": edge_kinds_echo,
        });
        if let Some((found, truncated)) = &miss_suggestions {
            suggest::mark_miss(&mut content, &id_str, found, *truncated);
        }
        Ok(RetrievalResult {
            content,
            diagnostics: diag,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Path
// ─────────────────────────────────────────────────────────────────────────────

/// The ordered hops from one symbol to another — the route, not the reachable set.
///
/// A peer of [`TraverseGraph`], not a mode of it: that tool's request and response shapes are
/// a published contract, and threading a `to` field through it would change the envelope every
/// existing consumer parses.
///
/// **Request shape**
/// ```json
/// { "from": "<name-or-id>", "to": "<name-or-id>", "depth": 8, "max_nodes": 1000 }
/// ```
/// * `from` / `to` — required; an exact symbol name, or a `SymbolId` (the form
///   `SearchEntity` and `TraverseGraph` hand back).
/// * `depth`     — optional, default 8, min 1, max 16. A depth below 1 would expand
///   nothing while reporting an unbounded search, so it is floored rather than honoured.
/// * `max_nodes` — optional, default 1 000, min 1, max 5 000.
///
/// **Response `content` shape**
/// ```json
/// { "hops": [ { "source": { "symbol": "…", "name": "…", "kind": "…",
///                           "file": "…", "line": 11, "line_1based": 12 },
///               "target": { … }, "kind": "calls",
///               "confidence": 1.0, "provenance": "parsed",
///               "resolved_by": "scip-rust" }, … ],
///   "found": true, "depth_bounded": false, "node_bounded": false,
///   "unresolved": null, "unresolved_on_frontier": null }
/// ```
/// `found: false` with both bound flags clear and `unresolved_on_frontier: 0` is a **proven**
/// absence. With either flag set it is a **bounded** one; a positive or unknown unresolved count
/// means absence in the RESOLVED graph only. The diagnostics distinguish these cases (R3).
#[derive(Debug, Default)]
pub struct Path;

impl RetrievalTool for Path {
    fn name(&self) -> &str {
        "Path"
    }

    fn description(&self) -> &str {
        "The ordered hops from one symbol to another — how A reaches B, not merely that it \
         does. Each hop carries its edge kind, confidence, provenance and resolving tier, and \
         both endpoints are denormalized (name, file, line), so an agent can name the \
         intermediate functions and open only those files. `site` is where the hop happens \
         ({file, line_1based, representative: true}: one site per relationship, a caller that \
         calls three times keeps one), or null when the edge carries no location. Use this instead of reconstructing \
         a route from TraverseGraph's edge list. `from` and `to` accept a symbol name or a \
         SymbolId. `found: false` is a PROVEN absence only when `depth_bounded` and \
         `node_bounded` are both false and `unresolved_on_frontier` is 0 (a positive count \
         means unresolved call sites on the reached set could carry a route; null means the \
         store cannot tell); when either bound flag is set, raise `depth` / `max_nodes` (the \
         defaults are smaller than the CLI's) before concluding anything from the absence."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        // Builds every reply that is decided BEFORE resolution — the unusable-operand
        // branches below — and requires the reason, so none of them can hand-build
        // `unresolved: null`. Proven absence also requires a known zero unresolved frontier
        // count (estate#348). Replies decided AFTER resolution come from the terminal
        // return at the end of this function, where the same keys are built from
        // `PathResult`'s own earned values. Round 1 fixed `depth: 0` emitting an unearned
        // proven absence; round 2 found the same class one branch over, which is what moving
        // the pre-resolution branches behind one constructor prevents (AGENTS.md §11).
        // Every Path reply carries the same key set (#358 adds the miss keys): an unusable
        // operand did not resolve either, but it is not a name miss — no `query`, no
        // suggestions; the diagnostic says what was wrong with the input.
        let no_route = |unresolved: Option<&str>, diag: Vec<String>| RetrievalResult {
            content: json!({
                "hops": [], "found": false,
                "depth_bounded": false, "node_bounded": false,
                "unresolved_on_frontier": null,
                "unresolved": unresolved,
                "resolved": false, "query": null, "suggestions": [],
                "suggestions_truncated": false, "crossings": [],
            }),
            diagnostics: diag,
        };

        // An operand is unusable if it is absent, not a string, or empty. All three are
        // unresolved INPUT, not absence of a route. The advertised schema types these as
        // strings but places no lower bound on their length, and a non-conforming client
        // reaches this code regardless — so the check belongs here on its own terms, not as
        // a backstop to something the schema promises.
        let operand = |key: &str| -> Option<&str> {
            match request.get(key) {
                Some(Value::String(v)) if !v.is_empty() => Some(v.as_str()),
                _ => None,
            }
        };
        let (from, to) = match (operand("from"), operand("to")) {
            (Some(f), Some(t)) => (f, t),
            (None, _) => {
                return Ok(no_route(
                    Some("from"),
                    vec![
                        staleness_note(),
                        "Path: the 'from' operand is missing, empty, or not a string — this \
                         is an unusable input, not a proven absence"
                            .to_string(),
                    ],
                ));
            }
            (_, None) => {
                return Ok(no_route(
                    Some("to"),
                    vec![
                        staleness_note(),
                        "Path: the 'to' operand is missing, empty, or not a string — this is \
                         an unusable input, not a proven absence"
                            .to_string(),
                    ],
                ));
            }
        };

        // Floor as well as clamp. A `depth` of 0 expands nothing, so no node ever reaches
        // the frontier and `depth_bounded` stays false — the response would then claim the
        // whole reachable set was searched for a search that visited nothing, which is the
        // R3 proven-absence failure. `as_u64` also yields None for a negative or fractional
        // value, which falls back to the default rather than silently searching at 0.
        let max_depth = opt_u64(request, "depth")
            .unwrap_or(8)
            .clamp(1, PATH_DEPTH_CEILING) as u32;
        let max_nodes = opt_u64(request, "max_nodes")
            .unwrap_or(1_000)
            .clamp(1, PATH_MAX_NODES_CEILING) as usize;

        let result = wicked_estate_core::path_between(store, from, to, max_depth, max_nodes)?;
        let mut diag = vec![staleness_note()];
        diag.extend(clamp_note(request, "depth", PATH_DEPTH_CEILING));
        diag.extend(clamp_note(request, "max_nodes", PATH_MAX_NODES_CEILING));

        // (#358) The unresolved operand is a NAME MISS: `resolved: false`, the operand as `query`,
        // and ranked suggestions — the one `NAME-MISS:` line every name-addressed tool emits.
        let mut miss: Option<(&str, Vec<suggest::Suggestion>, bool)> = None;
        if let Some(side) = result.unresolved {
            let operand = if side == wicked_estate_core::Unresolved::From {
                from
            } else {
                to
            };
            let (found, truncated) = suggest::suggest(store, operand, suggest::SUGGEST_K_DEFAULT)?;
            diag.push(format!(
                "Path: the '{}' operand '{}' matched no symbol name and no live node id — \
                 this is an unresolved input, not a proven absence",
                side.as_str(),
                echo_name(operand)
            ));
            diag.push(suggest::name_miss_diagnostic(operand, &found));
            miss = Some((operand, found, truncated));
        } else if !result.found {
            if result.depth_bounded || result.node_bounded {
                // R3: the search was cut off, so absence here is not proof of absence.
                diag.push(format!(
                    "Path: no route found WITHIN THE BOUND (depth_bounded={}, \
                     node_bounded={}, max_depth={max_depth}, max_nodes={max_nodes}) — the \
                     search was cut off and a route may exist beyond it",
                    result.depth_bounded, result.node_bounded
                ));
            } else {
                diag.push(match result.unresolved_on_frontier {
                    Some(0) => format!(
                        "Path: no route from '{from}' to '{to}'; the whole reachable set was \
                         searched, so no route exists"
                    ),
                    Some(n) => format!(
                        "Path: no route from '{from}' to '{to}' in the RESOLVED graph; {n} \
                         unresolved reference site(s) from reached symbols could carry one, \
                         so this is not a proven absence"
                    ),
                    None => format!(
                        "Path: no route from '{from}' to '{to}' in the RESOLVED graph; the \
                         unresolved references on the reached set could not be counted here, so \
                         this is not a proven absence"
                    ),
                });
            }
        }

        // R7 — never let a heuristic route read as a fact.
        let low_conf = result
            .hops
            .iter()
            .filter(|e| e.confidence.get() < 0.5)
            .count();
        if low_conf > 0 {
            diag.push(format!(
                "R7-CONFIDENCE: {low_conf} hop(s) below 0.5 confidence on this route"
            ));
        }

        // Seed the denormalization cache from the traversal's own nodes, exactly as
        // `TraverseGraph` seeds from `subgraph.nodes`. Unseeded, `endpoint_json` falls through
        // to `store.get_node` once per endpoint — up to 17 queries on a 16-hop path.
        let mut node_cache: HashMap<SymbolId, Option<wicked_estate_core::Node>> = HashMap::new();
        for n in &result.endpoints {
            node_cache.insert(n.symbol.clone(), Some(n.clone()));
        }
        let mut hops_json: Vec<Value> = Vec::with_capacity(result.hops.len());
        for e in &result.hops {
            let mut hop = edge_json(store, e, &mut node_cache)?;
            // #357: the line where this hop happens, not only the two declarations.
            hop["site"] = e.site_json();
            hops_json.push(hop);
        }

        let mut content = json!({
            "hops": hops_json,
            "found": result.found,
            "depth_bounded": result.depth_bounded,
            "node_bounded": result.node_bounded,
            "unresolved_on_frontier": result.unresolved_on_frontier,
            "unresolved": result.unresolved.map(|u| u.as_str()),
            "resolved": true, "query": null, "suggestions": [],
            "suggestions_truncated": false,
            // X1 (DES-S2 §5): the route's steps from one repo into another, with evidence.
            "crossings": wicked_estate_core::crossing::path_crossings(&result.hops),
        });
        if let Some((operand, found, truncated)) = &miss {
            suggest::mark_miss(&mut content, operand, found, *truncated);
        }
        Ok(RetrievalResult {
            content,
            diagnostics: diag,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BlastRadius
// ─────────────────────────────────────────────────────────────────────────────

/// Transitive dependents (reverse-reachability on `Calls` edges).
///
/// **Request shape**
/// ```json
/// { "symbol": "<id-name-or-path>", "depth": 8, "cursor": "<next_cursor>" }
/// ```
/// * `symbol` — required; a `SymbolId`, an exact symbol name, or a file path, resolved like the
///   CLI's `blast-radius`: every symbol with that name is a start, and the answer is the union
///   of their dependents. A start that resolves to nothing and reaches nothing answers
///   `resolved: false` with ranked `suggestions` (#358).
/// * `depth` — optional, default 8, max 24.
/// * `cursor` — optional, a previous page's `next_cursor`, for the next dependents (#279).
///
/// **Response `content` shape**
/// ```json
/// { "dependents": [ { "symbol": "…", "name": "…", "kind": "…", "file": "…",
///                     "line": 11, "line_1based": 12, "depth": 1,
///                     "via": [{"id": "…", "kind": "calls"}], "via_omitted": 0 }, … ],
///   "total": 5, "truncated": false, "next_cursor": null,
///   "page": { "from": 0, "count": 5, "total": 5 },
///   "unresolved_callers": 2,
///   "confidence": { "min": 0.6, "avg": 0.9, "edge_count": 3 },
///   "summary": { "total": 5,
///                "by_kind": { "function": 4, "method": 1 },
///                "top_files": [ { "file": "src/a.rs", "count": 3 }, … ],
///                "top_by_pagerank": [ { "symbol": "…", "name": "…", "score": 0.12 }, … ] } }
/// ```
/// The start symbol itself is excluded from `dependents`.
/// `unresolved_callers` counts call-site references to the symbol's name that the resolver
/// could not bind — potential dependents that may be missing from `dependents`.  Always
/// present, even when zero.  Unresolved is defined once in `docs/ENGINE-CONTRACT.md` §2.1
/// (per unresolved reference); the number of call sites of a *bound* relationship is
/// persisted nowhere, so this count never includes repeat sites of resolved calls.
/// `summary` gives an at-a-glance picture (counts by kind, hottest files, highest-PageRank
/// dependents) so an agent can triage a large blast without reading every entry (R4-friendly).
#[derive(Debug, Default)]
pub struct BlastRadius;

impl RetrievalTool for BlastRadius {
    fn name(&self) -> &str {
        "BlastRadius"
    }

    fn description(&self) -> &str {
        "Transitive dependents of a symbol (reverse-reachability on Calls edges). \
         Answers 'what breaks if I change this symbol?' \
         Reports coverage: resolved dependents plus the count of unresolved call-site \
         references that could not be bound (potential missing dependents). The answer is \
         paged: while `next_cursor` is non-null, call again with `cursor` set to it. \
         `symbol` takes a SymbolId, an exact symbol name, or a file path (a file returns its \
         importers); a name several symbols share answers the union of their dependents. \
         `resolved: false` means the target is not in the graph: zero dependents is then a \
         miss, not a leaf (read `suggestions`)."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        let id_str = match request.get("symbol").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                return Ok(RetrievalResult {
                    content: json!({
                        "dependents": [],
                        "total": 0,
                        "truncated": false,
                        "next_cursor": null,
                        "unresolved_callers": 0,
                        "confidence": { "min": null, "avg": null, "edge_count": 0 },
                        // (#227) The cause keys every other reply carries.
                        "depth_horizon_reached": false,
                        "node_cap_reached": false,
                        "searched_depth": opt_u64(request, "depth").unwrap_or(8).min(BLAST_DEPTH_CEILING as u64),
                    }),
                    diagnostics: vec!["BlastRadius: 'symbol' field is required".to_string()],
                });
            }
        };

        let max_depth = opt_u64(request, "depth")
            .unwrap_or(8)
            .min(BLAST_DEPTH_CEILING as u64) as u32;

        let spec = TraversalSpec::blast_radius(max_depth);
        let mut diag = vec![staleness_note()];
        diag.extend(clamp_note(request, "depth", BLAST_DEPTH_CEILING as u64));

        // `symbol` is a SymbolId, a symbol name, or a file path (a File node is named by its
        // path), resolved the way the CLI's `blast-radius` resolves it: an exact id first, else
        // every symbol with that exact name, and the answer is the union of their dependents
        // (`wicked_estate::blast_radius_by_name`). Walking the raw string as an id answered a
        // name or a path with `resolved: false` and zero dependents while the CLI found them.
        // Nothing resolved: the raw string is walked as an id exactly as before, so an id that
        // only edges name still reports what reaches it.
        let resolved_ids = wicked_estate_core::resolve_operand(store, &id_str)?;
        let starts: Vec<SymbolId> = if resolved_ids.is_empty() {
            vec![SymbolId(id_str.clone())]
        } else {
            resolved_ids
        };
        if starts.len() > 1 {
            diag.push(format!(
                "BlastRadius: '{}' names {} symbols; dependents are the union of all of them \
                 (pass one SymbolId to scope the answer to one)",
                echo_name(&id_str),
                starts.len()
            ));
        }

        // One walk per start, folded into one union: reached nodes deduped, every cut ORed (a
        // cut on any walk makes the union a floor), and each dependent's depth the smallest
        // across walks.
        let mut subgraph = wicked_estate_core::Subgraph::default();
        let mut start_nodes: Vec<Node> = Vec::new();
        let mut dependent_nodes: Vec<Node> = Vec::new();
        let mut dependent_depths: BTreeMap<String, u32> = BTreeMap::new();
        let mut seen_nodes: HashSet<SymbolId> = HashSet::new();
        let mut crossing_set = wicked_estate_core::crossing::CrossingSet::default();
        // The dependency evidence behind the answer, deduped across walks (two same-named
        // starts can share a caller) — the CLI's `blast_radius_by_name` rule, so both surfaces
        // state one confidence for one answer.
        let mut evidence: HashMap<(SymbolId, SymbolId, EdgeKind), f32> = HashMap::new();
        let mut row_edges = HashMap::new();
        for start in &starts {
            let mut sub = store.traverse(start, &spec)?;
            let start_node = store.get_node(start)?;
            // The store probed the horizon on the raw walk; re-derive it for the
            // code_dependents projection returned below, so import-transit Files past the
            // horizon (which that projection drops) do not raise a false "more dependents
            // exist" flag.
            sub.refine_code_dependents_horizon(store, start_node.as_ref().map(|n| &n.kind), &spec)?;
            // Dependent nodes (start excluded), classified through the contains-aware transit
            // rule (Subgraph::code_dependents): a symbol start keeps only Files that Contain a
            // reached non-File node (exact pre-File→File-edge parity); a File start keeps every
            // importer.
            let answer = sub.code_dependents(start, start_node.as_ref().map(|n| &n.kind));
            // Admission evidence: an edge `row → x` is WHY `row` is in the answer, so count
            // dependency edges whose source is a returned row and whose target is the start or
            // any node this walk reached (an import-transit File dropped as a row included).
            // Structural `Contains` / `Defines` say where a symbol lives, not that it depends
            // on the target: counted, a file's 1.0 containment edges made a name-guess impact
            // set look compiler-verified.
            let rows: HashSet<&SymbolId> = answer.iter().map(|n| &n.symbol).collect();
            let reached: HashSet<&SymbolId> = sub
                .nodes
                .iter()
                .map(|n| &n.symbol)
                .chain(std::iter::once(start))
                .collect();
            for e in &sub.edges {
                if rows.contains(&e.source) {
                    row_edges
                        .entry((e.source.clone(), e.target.clone(), e.kind.clone()))
                        .or_insert_with(|| e.clone());
                }
                if !matches!(e.kind, EdgeKind::Contains | EdgeKind::Defines)
                    && rows.contains(&e.source)
                    && reached.contains(&e.target)
                {
                    evidence
                        .entry((e.source.clone(), e.target.clone(), e.kind.clone()))
                        .or_insert(e.confidence.get());
                }
            }
            for n in answer {
                let depth = sub.depths.get(n.symbol.as_str()).copied().unwrap_or(0);
                match dependent_depths.get_mut(n.symbol.as_str()) {
                    Some(d) => *d = (*d).min(depth),
                    None => {
                        dependent_depths.insert(n.symbol.as_str().to_string(), depth);
                        dependent_nodes.push(n.clone());
                    }
                }
            }
            // X1: crossings per walk (the union below keeps nodes only).
            crossing_set.add_walk(&sub);
            subgraph.absorb_truncation(&sub);
            for n in sub.nodes {
                if seen_nodes.insert(n.symbol.clone()) {
                    subgraph.nodes.push(n);
                }
            }
            if let Some(n) = start_node {
                start_nodes.push(n);
            }
        }

        // Resolve the symbol's simple name (for unresolved-ref lookup).  If the symbol is in
        // the graph, use its recorded name; otherwise fall back to the last segment of the id.
        let symbol_name: String =
            start_nodes
                .first()
                .map(|n| n.name.clone())
                .unwrap_or_else(|| {
                    // Best-effort: strip package prefix and use the last "."-delimited segment.
                    id_str
                        .rsplit('.')
                        .next()
                        .unwrap_or(id_str.as_str())
                        .to_string()
                });

        // Unresolved-ref coverage: calls/imports to `symbol_name` the resolver could not bind.
        let unresolved_callers = store.unresolved_refs_for_name(&symbol_name)?.len();

        // Files cut by the rule (import transit) — surfaced loudly, never silently (R7/R3):
        // every reached node that is neither a start nor a dependent row.
        let transit_files_cut = subgraph
            .nodes
            .iter()
            .filter(|n| {
                !starts.contains(&n.symbol) && !dependent_depths.contains_key(n.symbol.as_str())
            })
            .count();
        if transit_files_cut > 0 {
            diag.push(format!(
                "blast-radius: {transit_files_cut} importing file(s) excluded from dependents \
                 (File transit; a file-node start returns them)"
            ));
        }

        // X1 (DES-S2 §5): crossings, shallowest first and capped (`crossings_total` counts all),
        // decided BEFORE the rows are budgeted so the R4 bound counts them: the list sits in the
        // envelope and each row carries its own `via_crossing`.
        let (crossings, crossings_total, via) =
            crossing_set.finish(wicked_estate_core::crossing::CROSSINGS_CAP);
        let start_ids = starts.iter().map(|s| s.0.clone()).collect();
        let predecessor_edges = wicked_estate_core::crossing::predecessor_edges(
            &row_edges.into_values().collect::<Vec<_>>(),
            &dependent_depths,
            &start_ids,
            wicked_estate_core::crossing::VIA_CAP,
        );
        let mut dependents: Vec<Value> = dependent_nodes
            .iter()
            .map(|n| {
                let depth = dependent_depths
                    .get(n.symbol.as_str())
                    .copied()
                    .unwrap_or(0);
                let mut row = json!({
                    "symbol": n.symbol.as_str(),
                    "name": n.name,
                    "kind": kind_json(&n.kind),
                    "file": n.location.file,
                    "line": n.location.span.start_line,
                    "line_1based": line_1based(n),
                    "depth": depth,
                    "via": predecessor_edges.get(n.symbol.as_str())
                        .map(|(edges, _)| edges.as_slice()).unwrap_or(&[]),
                    "via_omitted": predecessor_edges.get(n.symbol.as_str())
                        .map_or(0, |(_, omitted)| *omitted),
                });
                if let Some(c) = via.get(n.symbol.as_str()) {
                    row["via_crossing"] = json!(c);
                    if !crossings.iter().any(|x| &x.id == c) {
                        row["via_crossing_omitted"] = json!(true);
                    }
                }
                row
            })
            .collect();
        let crossings_json = json!(crossings);
        // (depth, symbol): nearest first, and one order in every process, so pages join (#279).
        dependents.sort_by(|a, b| {
            (a["depth"].as_u64(), a["symbol"].as_str())
                .cmp(&(b["depth"].as_u64(), b["symbol"].as_str()))
        });

        // Compact summary (Deliverable 4): counts by kind, top files by member count, and
        // (best-effort) top members by personalized PageRank seeded on the start symbol.
        let dependent_refs: Vec<&Node> = dependent_nodes.iter().collect();
        let summary = blast_summary(store, &starts, &dependent_refs, &mut diag)?;

        // Confidence stats over the dependency evidence (above): min, and an average summed in
        // f64, exactly as the CLI's `EdgeConfidence` states it.
        let (conf_min, conf_avg, edge_count) = {
            let confs: Vec<f32> = evidence.into_values().collect();
            if confs.is_empty() {
                (None, None, 0usize)
            } else {
                let min = confs.iter().cloned().fold(f32::INFINITY, f32::min);
                let sum: f64 = confs.iter().map(|c| f64::from(*c)).sum();
                let avg = (sum / confs.len() as f64) as f32;
                (Some(min), Some(avg), confs.len())
            }
        };

        let conf_json = json!({
            "min": conf_min,
            "avg": conf_avg,
            "edge_count": edge_count,
        });

        if dependents.is_empty() {
            diag.push(format!(
                "BlastRadius: no dependents found for '{}' (it may be a leaf or not yet indexed)",
                echo_name(&id_str)
            ));
        }
        if let Some(cause) =
            truncation_cause(&subgraph, max_depth, BLAST_DEPTH_CEILING, spec.max_nodes)
        {
            diag.push(format!("BlastRadius: result truncated — {cause}"));
        }

        // R4 (DoD-A8) — a File-node start returns every transitive importer at depth 8, so the
        // dependents array can blow the 25K-char budget on a wide graph. The budget bounds ONE
        // reply; #279 pages the answer: a page that does not carry every remaining dependent says
        // so (`truncated`) and returns `next_cursor` (crate::paging). The summary/confidence
        // envelope is measured, not guessed, so the cap accounts for the real payload.
        let total_dependents = dependents.len();
        let query = format!("{id_str}|{max_depth}");
        let fp = paging::fingerprint(self.name(), &query, &[&dependents]);
        let from = paging::start_offsets(self.name(), request, &[total_dependents], fp)?[0];
        // The note echoes the start's name for a human; a name of any length is cut to 200
        // chars here (the echo only: the row data and the lookup use the full name), so the
        // diagnostics can never by themselves exceed the budget.
        let shown_name = echo_name(&symbol_name);
        let coverage_note = format!(
            "coverage: {total_dependents} dependent(s) via resolved calls; \
             {unresolved_callers} unresolved call(s) reference '{shown_name}' — \
             blast-radius is best-effort static resolution and MAY be incomplete \
             (precise tier pending)."
        );
        // The diagnostics are measured, not guessed: the lines already pushed (they can repeat a
        // caller's id or the start's name at any length) and the coverage note, plus the reserve
        // for the page line still to come.
        let diag_len: usize = diag.iter().map(|d| d.len() + 1).sum::<usize>() + coverage_note.len();
        let envelope_overhead = 640
            + DIAGNOSTICS_RESERVE
            + LINK_RESERVE
            + diag_len
            + crossings_json.to_string().len()
            + serde_json::to_string(&summary)
                .map(|s| s.len())
                .unwrap_or(0)
            + serde_json::to_string(&conf_json)
                .map(|s| s.len())
                .unwrap_or(0);
        let (mut page, _) = cap_rows_to_budget(dependents[from..].to_vec(), envelope_overhead);
        if page.is_empty() && from < total_dependents {
            // Progress: a page always carries at least one remaining row, whole, never cut.
            page.push(dependents[from].clone());
            diag.push(format!(
                "BlastRadius: one row is wider than the {R4_CHAR_BUDGET}-char budget; this page \
                 carries it whole rather than cut it"
            ));
        }
        let to = from + page.len();
        let next_cursor = (to < total_dependents).then(|| paging::encode(&[to], fp));
        if let Some(next) = &next_cursor {
            diag.push(format!(
                "BlastRadius: page holds dependents {from}..{to} of {total_dependents} (the \
                 {R4_CHAR_BUDGET}-char budget bounds one reply, not the answer); pass `cursor`: \
                 \"{next}\" for the rest"
            ));
        }
        let dependents = page;
        let total = total_dependents;

        // (#358) A start that is no live node AND reaches nothing is a NAME MISS, not a leaf:
        // "no dependents" for a symbol the graph does not hold reads as "safe to change". The
        // reply says `resolved: false` with ranked suggestions, and the coverage note — a
        // statement about a resolved symbol — is replaced by the `NAME-MISS:` line.
        let miss = start_nodes.is_empty() && total_dependents == 0;
        let miss_suggestions = if miss {
            let found = suggest::suggest(store, &id_str, suggest::SUGGEST_K_DEFAULT)?;
            diag.push(suggest::name_miss_diagnostic(&id_str, &found.0));
            // Calls to the name the resolver could not bind are potential dependents even when
            // no symbol holds the name: the coverage note stays, or the miss would hide them.
            if unresolved_callers > 0 {
                diag.push(coverage_note);
            }
            Some(found)
        } else {
            // Coverage note — always emitted for a resolved start (even when
            // unresolved_callers == 0) so callers always know the completeness posture of the
            // result. Built before paging (above).
            diag.push(coverage_note);
            None
        };

        let mut content = json!({
                "resolved": !miss,
                "dependents": dependents,
                "total": total,
                "truncated": subgraph.truncated || next_cursor.is_some(),
                "next_cursor": next_cursor,
                "page": { "from": from, "count": to - from, "total": total_dependents },
                // `truncated` folds a partial page too, so it cannot say WHY. These
                // name the traversal-side causes (wicked-estate#190); `searched_depth` tells a
                // caller what to raise.
                "depth_horizon_reached": subgraph.depth_horizon_reached,
                "node_cap_reached": subgraph.node_cap_reached,
                "searched_depth": max_depth,
                "unresolved_callers": unresolved_callers,
                "confidence": conf_json,
                "summary": summary,
        });
        // X1 (DES-S2 §5): the cross-repo crossings the walk traversed, with their evidence, and
        // for each dependent the crossing it was reached through. Empty in a single-repo graph.
        content["crossings_truncated"] = json!(crossings_total > crossings.len());
        content["crossings_total"] = json!(crossings_total);
        content["crossings"] = crossings_json;
        if let Some((found, truncated)) = &miss_suggestions {
            suggest::mark_miss(&mut content, &id_str, found, *truncated);
        }
        Ok(RetrievalResult {
            content,
            diagnostics: diag,
        })
    }
}

/// Top-N cap for the per-file and per-PageRank lists in the blast-radius summary (R4 — keep it
/// compact regardless of blast size).
const BLAST_SUMMARY_TOP_N: usize = 10;

/// Build the compact `summary` object for a blast radius:
/// ```json
/// { "total": 12,
///   "by_kind": { "function": 9, "method": 3 },
///   "top_files": [ { "file": "src/a.rs", "count": 4 }, … ],     // ≤ BLAST_SUMMARY_TOP_N
///   "top_by_pagerank": [ { "symbol": "…", "name": "…", "score": 0.12 }, … ] }  // ≤ N, optional
/// ```
/// `top_by_pagerank` is best-effort: personalized PageRank is seeded on the changed symbol, then
/// filtered to the dependent set. It is omitted (absent) only if ranking errors, and then a
/// `RANKING-UNAVAILABLE:` line in `diag` names the error (#754); an empty graph yields an empty
/// array. Counts are exact over the resolved dependents.
fn blast_summary(
    store: &dyn GraphRead,
    starts: &[SymbolId],
    dependents: &[&wicked_estate_core::Node],
    diag: &mut Vec<String>,
) -> Result<Value> {
    use std::collections::BTreeMap;

    // by_kind — BTreeMap for deterministic key order in the JSON.
    let mut by_kind: BTreeMap<String, u64> = BTreeMap::new();
    // file -> member count.
    let mut file_counts: HashMap<String, u64> = HashMap::new();
    for n in dependents {
        let kind_key = match kind_json(&n.kind) {
            Value::String(s) => s,
            other => other.to_string(),
        };
        *by_kind.entry(kind_key).or_insert(0) += 1;
        *file_counts.entry(n.location.file.clone()).or_insert(0) += 1;
    }

    // top_files — by count desc, then path asc for determinism.
    let mut file_vec: Vec<(String, u64)> = file_counts.into_iter().collect();
    file_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_files: Vec<Value> = file_vec
        .iter()
        .take(BLAST_SUMMARY_TOP_N)
        .map(|(file, count)| json!({ "file": file, "count": count }))
        .collect();

    // top_by_pagerank — personalized PR seeded on the changed symbol, filtered to dependents.
    let dependent_ids: HashSet<&str> = dependents.iter().map(|n| n.symbol.as_str()).collect();
    let name_by_id: HashMap<&str, &str> = dependents
        .iter()
        .map(|n| (n.symbol.as_str(), n.name.as_str()))
        .collect();
    let top_by_pagerank: Value = match wicked_estate_rank::ranked_symbols(store, starts, usize::MAX)
    {
        Ok(ranked) => {
            let list: Vec<Value> = ranked
                .into_iter()
                .filter(|(id, _)| dependent_ids.contains(id.as_str()))
                .take(BLAST_SUMMARY_TOP_N)
                .map(|(id, score)| {
                    json!({
                        "symbol": id.as_str(),
                        "name": name_by_id.get(id.as_str()).copied().unwrap_or(""),
                        "score": score,
                    })
                })
                .collect();
            Value::Array(list)
        }
        // Ranking is an enrichment, not load-bearing: degrade to absent rather than failing the
        // whole tool (R1) if PageRank errors, and say why (#754). The store's error text carries
        // no URL or credentials (the drivers' errors name the failure, not the connection).
        Err(e) => {
            diag.push(format!("RANKING-UNAVAILABLE: {e}"));
            Value::Null
        }
    };

    let mut summary = serde_json::Map::new();
    summary.insert("total".to_string(), json!(dependents.len()));
    summary.insert(
        "by_kind".to_string(),
        serde_json::to_value(&by_kind).unwrap_or(Value::Null),
    );
    summary.insert("top_files".to_string(), Value::Array(top_files));
    if !top_by_pagerank.is_null() {
        summary.insert("top_by_pagerank".to_string(), top_by_pagerank);
    }
    Ok(Value::Object(summary))
}

// ─────────────────────────────────────────────────────────────────────────────
// Lineage  (W12 — transitive dependencies; complement of BlastRadius)
// ─────────────────────────────────────────────────────────────────────────────

/// Transitive **dependencies** of a symbol (what it depends on — forward-reachability on
/// `Calls` + `Imports` edges), or opt-in semantic value flow over `flows_to`.
///
/// This is the directional complement of [`BlastRadius`]: where `BlastRadius` walks
/// *Dependents* (who calls *me*?), `Lineage` walks *Dependencies* (what do *I* call?).
/// The full transitive closure lets agents understand the dependency chain before a refactor.
///
/// **Request shape**
/// ```json
/// { "symbol": "<id>", "depth": <n>, "relation": "flows_to", "cursor": "<next_cursor>" }
/// ```
/// * `symbol` (required) — a [`SymbolId`], an exact symbol name, or a file path, resolved like
///   the CLI's `lineage` operand. A name several symbols share is refused with the candidate ids;
///   a start that resolves to nothing and reaches nothing answers `resolved: false` with ranked
///   `suggestions` (#358).
/// * `depth`  (optional, default 24 = max) — maximum traversal hops (#279: the default answer is
///   the deepest walk the tool accepts).
/// * `cursor` (optional) — a previous page's `next_cursor`, for the next rows of the same answer.
/// * `relation` (optional) — when set to `"flows_to"`, walks stored semantic value-flow edges
///   from producer to consumer. Omit it for the existing dependency-lineage behavior.
///
/// **Response `content` shape**
/// ```json
/// { "dependencies": [ { "symbol": "…", "name": "…", "kind": "…",
///                        "file": "…", "line": 0, "depth": 1 }, … ],
///   "total": 5, "truncated": false, "next_cursor": null,
///   "page": { "dependencies": { "from": 0, "count": 5, "total": 5 },
///             "flows": { "from": 0, "count": 0, "total": 0 } },
///   "confidence": { "min": 0.6, "avg": 0.9, "edge_count": 3 } }
/// ```
/// The start symbol itself is **excluded** from `dependencies`. `total` counts the whole answer;
/// a page whose rows do not complete it has `truncated: true` and a `next_cursor` (#279).
/// Agent-behavior rules honored: R1 (no error on empty), R5 (staleness note), R7 (low-confidence
/// flag), R4 (depth + node caps).
#[derive(Debug, Default)]
pub struct Lineage;

impl RetrievalTool for Lineage {
    fn name(&self) -> &str {
        "Lineage"
    }

    fn description(&self) -> &str {
        "Transitive dependencies of a symbol (forward-reachability on Calls+Imports edges). \
         Optional relation='flows_to' traces semantic value flow from producer to consumer; the \
         reply echoes the effective `relation` ('dependency' | 'flows_to'), any other value is \
         an error, and in flows_to mode a `flows` array classifies each hop (the rows under \
         `dependencies` are then the consumers). \
         Answers 'what does this symbol depend on?' — the complement of BlastRadius. \
         Use to understand the full dependency chain before a refactor or to build a \
         change-impact picture from the dependency side. The answer is paged: while \
         `next_cursor` is non-null, call again with `cursor` set to it to get the rest; \
         the answer is complete only when `next_cursor` is null. `symbol` takes a SymbolId, \
         an exact symbol name, or a file path; a name several symbols share is an error \
         listing their ids. `resolved: false` means the start is not in the graph: zero \
         dependencies is then a miss, not a leaf (read `suggestions`)."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        // (#211) The relation is decided — and an unsupported one REFUSED — before anything else:
        // a near-miss (`flow_to`) used to fall back to dependency lineage and answer with the same
        // keys as the real thing, so 11 confident rows and 0 were indistinguishable on the wire.
        let semantic_flow = match request.get("relation") {
            None | Some(Value::Null) => false,
            Some(Value::String(r)) if r.is_empty() => false,
            Some(Value::String(r)) if r == edge_tags::FLOWS_TO => true,
            // A wrong string AND a wrong type (`123`, `true`, an object) are refused alike —
            // a non-string used to read as "absent" and fall open (Codex on #266).
            Some(other) => {
                return Err(wicked_estate_core::Error::Invalid(format!(
                    "Lineage: unsupported relation {other} — omit it for dependency lineage \
                     (Calls + Imports) or pass \"{}\"",
                    edge_tags::FLOWS_TO
                )));
            }
        };
        // Echoed in every reply: its absence identifies an older server, its value the mode.
        let relation_echo = if semantic_flow {
            edge_tags::FLOWS_TO
        } else {
            "dependency"
        };

        // #279 operator ruling ("I want the full graph"): a Lineage answer defaults to the deepest
        // walk the tool accepts, so the default query is not cut at a horizon the caller never
        // chose. A horizon or node cap that still bites is reported (`depth_horizon_reached`,
        // `node_cap_reached`), never silent.
        let max_depth = opt_u64(request, "depth")
            .unwrap_or(BLAST_DEPTH_CEILING as u64)
            .min(BLAST_DEPTH_CEILING as u64) as u32;

        let id_str = match request.get("symbol").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                // (#227) The same cause keys as every other reply — all false, the effective
                // default depth — so a reader of the documented shape never meets `null`.
                return Ok(RetrievalResult {
                    content: json!({
                        "relation": relation_echo,
                        "dependencies": [],
                        "total": 0,
                        "truncated": false,
                        "next_cursor": null,
                        "depth_horizon_reached": false,
                        "node_cap_reached": false,
                        "searched_depth": max_depth,
                        "confidence": { "min": null, "avg": null, "edge_count": 0 },
                    }),
                    diagnostics: std::iter::once("Lineage: 'symbol' field is required".to_string())
                        .chain(clamp_note(request, "depth", BLAST_DEPTH_CEILING as u64))
                        .collect(),
                });
            }
        };

        // Stored flows_to edges preserve the engine invariant: source=consumer, target=producer.
        // A semantic-forward query therefore walks dependents from the producer to consumers.
        let (direction, edge_kinds, empty_label) = if semantic_flow {
            (
                Direction::Dependents,
                vec![edge_tags::other(edge_tags::FLOWS_TO)],
                "flows_to consumers",
            )
        } else {
            (
                Direction::Dependencies,
                vec![EdgeKind::Calls, EdgeKind::Imports],
                "dependencies",
            )
        };

        // Walk the selected relation — bounded.
        let spec = TraversalSpec {
            direction,
            edge_kinds,
            max_depth,
            max_nodes: 5_000,
            min_confidence: 0.0,
        };

        let (start, start_resolved) = resolve_single_start(store, self.name(), &id_str)?;
        let mut diag = vec![staleness_note()];

        let subgraph = store.traverse(&start, &spec)?;

        // Exclude the start node itself. Rows are ordered (depth, symbol): nearest first, and the
        // same order in every process, so the pages of one answer join into exactly that answer.
        let mut dependencies: Vec<Value> = subgraph
            .nodes
            .iter()
            .filter(|n| n.symbol != start)
            .map(|n| {
                let depth = subgraph.depths.get(n.symbol.as_str()).copied().unwrap_or(0);
                json!({
                    "symbol": n.symbol.as_str(),
                    "name": n.name,
                    "kind": serde_json::to_value(&n.kind).unwrap_or(Value::Null),
                    "file": n.location.file,
                    "line": n.location.span.start_line,
                    "depth": depth,
                })
            })
            .collect();
        dependencies.sort_by(|a, b| {
            (a["depth"].as_u64(), a["symbol"].as_str())
                .cmp(&(b["depth"].as_u64(), b["symbol"].as_str()))
        });

        // The edges this answer describes. Default lineage keeps its historical summary over the
        // whole traversal. In `flows_to` mode it is the flow hops between admitted nodes only:
        // a store's traverse also returns the frontier's incident edges (SQLite's `b → c` when
        // `depth` stopped at `b`) and the visited nodes' other edges (a value slot's
        // `File`→value `Contains`). Those carry no classification, and emitting them as flow
        // evidence — or counting them in its confidence — would be exactly the unlabelled claim
        // this wave exists to remove.
        let admitted: HashSet<&str> = subgraph.nodes.iter().map(|n| n.symbol.as_str()).collect();
        let described: Vec<&wicked_estate_core::Edge> = if semantic_flow {
            subgraph
                .edges
                .iter()
                .filter(|edge| {
                    wicked_estate_core::is_flow_edge(edge)
                        && admitted.contains(edge.source.as_str())
                        && admitted.contains(edge.target.as_str())
                })
                .collect()
        } else {
            subgraph.edges.iter().collect()
        };

        // Confidence stats over the described edges.
        let (conf_min, conf_avg, edge_count) = {
            let confs: Vec<f32> = described.iter().map(|e| e.confidence.get()).collect();
            if confs.is_empty() {
                (None, None, 0usize)
            } else {
                let min = confs.iter().cloned().fold(f32::INFINITY, f32::min);
                let avg = confs.iter().sum::<f32>() / confs.len() as f32;
                (Some(min), Some(avg), confs.len())
            }
        };

        let conf_json = json!({
            "min": conf_min,
            "avg": conf_avg,
            "edge_count": edge_count,
        });

        // A start that is no symbol and reaches nothing is a NAME MISS, not a leaf (#358): "no
        // dependencies" for a name the graph does not hold reads as "depends on nothing".
        let miss = !start_resolved && dependencies.is_empty();
        let miss_suggestions = if miss {
            let found = suggest::suggest(store, &id_str, suggest::SUGGEST_K_DEFAULT)?;
            diag.push(suggest::name_miss_diagnostic(&id_str, &found.0));
            Some(found)
        } else {
            if dependencies.is_empty() {
                diag.push(format!(
                    "Lineage: no {empty_label} found for '{}' \
                     (it may be a leaf or not yet indexed)",
                    echo_name(&id_str)
                ));
            }
            None
        };
        let node_truncated = subgraph.truncated;
        if let Some(cause) =
            truncation_cause(&subgraph, max_depth, BLAST_DEPTH_CEILING, spec.max_nodes)
        {
            diag.push(format!("Lineage: result truncated — {cause}"));
        }

        // R7 — flag any low-confidence edges.
        let low_conf: usize = described
            .iter()
            .filter(|e| e.confidence.get() < 0.5)
            .count();
        if low_conf > 0 {
            diag.push(format!(
                "R7-CONFIDENCE: {low_conf} edge(s) below 0.5 confidence in lineage"
            ));
        }

        // TS-S1 / R7: in `flows_to` mode the hop LIST alone is not an answer — "a flows to b" is
        // a different claim depending on whether the value is preserved or merely contributes,
        // and on whether the fact came from syntax, a 0.5-confidence resolved call, or a
        // framework naming convention. The node rows carry none of that, so the flow edges ride
        // alongside them with their classification, evidence and site — the `described` hops.
        let flow_rows: Option<Vec<Value>> = semantic_flow.then(|| {
            let mut rows: Vec<Value> = described.iter().map(|edge| flow_hop_row(edge)).collect();
            rows.sort_by_cached_key(Value::to_string);
            rows
        });

        // R4 (DoD-A8) bounds ONE reply at the 25K-char budget; #279 makes the ANSWER complete
        // through paging. A page that cannot carry every remaining row says so (`truncated`) and
        // returns `next_cursor`; the caller passes it back as `cursor` for the next rows of the
        // same answer (crate::paging). Within a page, the `dependencies` and `flows` arrays share
        // the budget: each is guaranteed half when both overflow, and either may use what the
        // other leaves.
        let empty: Vec<Value> = Vec::new();
        let all_flows: &[Value] = flow_rows.as_deref().unwrap_or(&empty);
        let total_deps = dependencies.len();
        let total_flows = all_flows.len();
        let query = format!("{relation_echo}|{id_str}|{max_depth}");
        let fp = paging::fingerprint(self.name(), &query, &[&dependencies, all_flows]);
        let starts = paging::start_offsets(self.name(), request, &[total_deps, total_flows], fp)?;
        let (dep_from, flow_from) = (starts[0], starts[1]);
        let deps_rest: Vec<Value> = dependencies[dep_from..].to_vec();
        let flows_rest: Option<Vec<Value>> =
            flow_rows.as_ref().map(|_| all_flows[flow_from..].to_vec());
        let available =
            R4_CHAR_BUDGET.saturating_sub(LINEAGE_ENVELOPE_OVERHEAD + DIAGNOSTICS_RESERVE);
        let serialized_len =
            |rows: &[Value]| serde_json::to_string(rows).map_or(usize::MAX, |s| s.len());
        let deps_budget = match &flows_rest {
            None => available,
            Some(flows) => {
                let flows_len = serialized_len(flows);
                if serialized_len(&deps_rest).saturating_add(flows_len) <= available {
                    available
                } else {
                    (available / 2).max(available.saturating_sub(flows_len))
                }
            }
        };
        let deps_rest_len = deps_rest.len();
        let (mut page_deps, _) =
            cap_rows_to_budget(deps_rest, R4_CHAR_BUDGET.saturating_sub(deps_budget));
        let mut page_flows = flows_rest.map(|rows| {
            let used = (LINEAGE_ENVELOPE_OVERHEAD + DIAGNOSTICS_RESERVE)
                .saturating_add(serialized_len(&page_deps));
            cap_rows_to_budget(rows, used).0
        });
        // Progress: a page always carries at least one remaining row, so paging terminates even
        // if a single row were wider than the budget.
        let flows_left = total_flows - flow_from;
        if page_deps.is_empty() && page_flows.as_ref().is_none_or(Vec::is_empty) {
            if deps_rest_len > 0 {
                page_deps.push(dependencies[dep_from].clone());
            } else if flows_left > 0 {
                page_flows = Some(vec![all_flows[flow_from].clone()]);
            }
            if deps_rest_len > 0 || flows_left > 0 {
                diag.push(format!(
                    "Lineage: one row is wider than the {R4_CHAR_BUDGET}-char budget; this page \
                     carries it whole rather than cut it"
                ));
            }
        }
        let page_flow_count = page_flows.as_ref().map_or(0, Vec::len);
        let (dep_to, flow_to) = (dep_from + page_deps.len(), flow_from + page_flow_count);
        let more = dep_to < total_deps || flow_to < total_flows;
        let next_cursor = more.then(|| paging::encode(&[dep_to, flow_to], fp));
        if let Some(next) = &next_cursor {
            diag.push(format!(
                "Lineage: page holds dependencies {dep_from}..{dep_to} of {total_deps} and flow \
                 rows {flow_from}..{flow_to} of {total_flows} (the {R4_CHAR_BUDGET}-char budget \
                 bounds one reply, not the answer); pass `cursor`: \"{next}\" for the rest"
            ));
        }
        let truncated = node_truncated || more;
        let dependencies = page_deps;
        let flow_rows = page_flows;
        let total = total_deps;

        let mut content = json!({
            "resolved": !miss,
            "relation": relation_echo,
            "dependencies": dependencies,
            "total": total,
            "truncated": truncated,
            "next_cursor": next_cursor,
            "page": {
                "dependencies": { "from": dep_from, "count": dep_to - dep_from, "total": total_deps },
                "flows": { "from": flow_from, "count": flow_to - flow_from, "total": total_flows },
            },
            "depth_horizon_reached": subgraph.depth_horizon_reached,
            "node_cap_reached": subgraph.node_cap_reached,
            "searched_depth": max_depth,
            "confidence": conf_json,
        });
        if let Some(rows) = flow_rows {
            content["flows"] = Value::Array(rows);
        }
        if let Some((found, truncated)) = &miss_suggestions {
            suggest::mark_miss(&mut content, &id_str, found, *truncated);
        }

        // W8.5: the tool owns its depth ceiling and says when it applied it, like every other
        // clamping RetrievalTool (the CLI no longer refuses `--depth > 24` at argv).
        diag.extend(clamp_note(request, "depth", BLAST_DEPTH_CEILING as u64));
        Ok(RetrievalResult {
            content,
            diagnostics: diag,
        })
    }
}

/// A caller-supplied name as a diagnostic echoes it: at most 200 chars, then `…`. The echo is for
/// a human; the lookup and every row use the full name. Bounding it means the diagnostics alone
/// can never exceed the R4 budget (#279 review).
fn echo_name(name: &str) -> String {
    if name.chars().count() > 200 {
        format!("{}…", name.chars().take(200).collect::<String>())
    } else {
        name.to_string()
    }
}

/// The start a single-root graph tool (`TraverseGraph`, `Lineage`) walks, resolved the way the
/// CLI's bridged `traverse` / `lineage` resolve their operand: an exact `SymbolId` first, else
/// the one symbol with that exact name (a File node is named by its path), by
/// [`wicked_estate_core::resolve_operand`]. A name several symbols share is refused naming the
/// candidates, as the CLI refuses it, rather than walked from one of them silently.
///
/// Returns the start and whether it resolved. Nothing resolved: the raw string is walked as an
/// id exactly as before (an id only edges name still reports what it reaches), and the caller
/// reports a NAME MISS when that walk reaches nothing.
fn resolve_single_start(
    store: &dyn GraphRead,
    tool: &str,
    given: &str,
) -> Result<(SymbolId, bool)> {
    let mut ids = wicked_estate_core::resolve_operand(store, given)?;
    match ids.len() {
        0 => Ok((SymbolId(given.to_string()), false)),
        1 => Ok((ids.remove(0), true)),
        n => {
            const SHOWN: usize = 20;
            let joined = ids
                .iter()
                .take(SHOWN)
                .map(|id| id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let more = n.saturating_sub(SHOWN);
            let tail = if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            };
            Err(wicked_estate_core::Error::Invalid(format!(
                "{tool}: '{}' names {n} symbols — pass one SymbolId: {joined}{tail}",
                echo_name(given)
            )))
        }
    }
}

/// One `flows_to` hop, rendered with everything a caller needs to judge it: the two orthogonal
/// classifications (what the edge CLAIMS vs. HOW we know), the evidence strength the engine
/// contract already required on every edge, and the exact site.
///
/// `producer`/`consumer` are the semantic-forward names, not the stored ones: the stored edge is
/// `source = consumer`, `target = producer` (engine invariant), and `Lineage` presents lineage in
/// the direction the value actually travels.
fn flow_hop_row(edge: &wicked_estate_core::Edge) -> Value {
    let mut row = json!({
        "producer": edge.target.as_str(),
        "consumer": edge.source.as_str(),
        "confidence": edge.confidence.get(),
        "provenance": serde_json::to_value(&edge.provenance).unwrap_or(Value::Null),
        "resolved_by": edge.resolved_by,
    });
    for key in [
        wicked_estate_core::flow::FLOW_SEMANTICS_KEY,
        wicked_estate_core::flow::FLOW_EVIDENCE_KEY,
        wicked_estate_core::flow::FLOW_CONSTRUCTS_KEY,
        wicked_estate_core::flow::FLOW_RULES_KEY,
        wicked_estate_core::flow::FLOW_SUPPORT_KEY,
        wicked_estate_core::flow::FLOW_SUPPORT_TRUNCATED_KEY,
        wicked_estate_core::flow::FLOW_CONFIDENCE_MIN_KEY,
    ] {
        if let Some(value) = edge.metadata.get(key) {
            row[key] = value.clone();
        }
    }
    if let Some(location) = &edge.location {
        row["file"] = Value::String(location.file.clone());
        row["line"] = json!(location.span.start_line);
    }
    row
}

// ─────────────────────────────────────────────────────────────────────────────
// R4 char-budget cap (shared by the graph-summary tools)
// ─────────────────────────────────────────────────────────────────────────────

/// Hard ceiling on a tool's serialized `content` (R4, AGENTS.md runtime contract: output < 25K
/// chars). The graph-summary tools (`RankHotspots`, `Communities`) can return one row per node on a
/// wide graph, so they cap the row count to keep the payload under this budget and emit a loud
/// truncation diagnostic when the cap bites — an agent must never silently reason over a cut body.
pub const R4_CHAR_BUDGET: usize = 25_000;

/// Room a reply sized to [`R4_CHAR_BUDGET`] leaves for what the TRANSPORT adds after the tool
/// runs (wicked-estate#351): the `freshness` block in its compact form and its `STALENESS:` lines.
/// Every capped tool reserves it (`cap_rows_to_budget`); a transport that sizes its own reply
/// (the CLI's `blast-radius`) reserves it too.
pub const TRANSPORT_RESERVE: usize = 700;

/// Room BlastRadius leaves for the live project-link block added by the transport after caching.
pub const LINK_RESERVE: usize = 1_500;

/// Headroom for Lineage's non-array keys: `total`, `truncated`, the three #222 horizon keys,
/// `confidence` (two f32s rendered at full precision plus `edge_count`), the `flows` key, and the
/// #279 paging keys (`next_cursor`, `page`), with margin. Everything else in the payload is one of
/// the two paged row arrays.
const LINEAGE_ENVELOPE_OVERHEAD: usize = 640;

/// Room a paged reply keeps for its diagnostics block (the content block plus diagnostics is what
/// an agent receives, R4): the staleness note, the R7 confidence line, the page line naming the
/// cursor, a clamp note and a cut cause, with margin (#279 review).
const DIAGNOSTICS_RESERVE: usize = 1_200;

/// Trim `items` (already in priority order: best first) until the serialized JSON array fits under
/// [`R4_CHAR_BUDGET`], leaving headroom for the surrounding envelope keys. Returns the kept rows and
/// the number dropped. Binary-search on length keeps this O(log n · serialize), not O(n) re-serialize
/// per drop, on a wide graph.
fn cap_rows_to_budget(items: Vec<Value>, envelope_overhead: usize) -> (Vec<Value>, usize) {
    // The transport adds to every reply after the tool runs (#351); reserve its room here, once,
    // for every capped tool.
    let budget = R4_CHAR_BUDGET.saturating_sub(envelope_overhead + TRANSPORT_RESERVE);
    let fits =
        |rows: &[Value]| -> bool { serde_json::to_string(rows).is_ok_and(|s| s.len() <= budget) };
    if fits(&items) {
        return (items, 0);
    }
    // Largest prefix length `keep` (0..=items.len()) whose serialization fits.
    let (mut lo, mut hi) = (0usize, items.len());
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(&items[..mid]) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let keep = lo;
    let dropped = items.len() - keep;
    let mut kept = items;
    kept.truncate(keep);
    (kept, dropped)
}

// ─────────────────────────────────────────────────────────────────────────────
// RankHotspots — global PageRank importance ranking (W4.1 promotion)
// ─────────────────────────────────────────────────────────────────────────────

/// **`RankHotspots`** — the most central symbols in the graph by (personalized) PageRank over
/// Calls + Imports edges.
///
/// Answers *"what are the load-bearing symbols here?"* — the functions/types the most code flows
/// through. Use to orient in an unfamiliar repo, to pick refactor targets, or to seed a
/// change-impact review. Wraps [`wicked_estate_rank::ranked_symbols`] (the `Ranker`/PageRank
/// backing) and denormalizes each ranked id into `{symbol,name,kind,file,line,score}`.
///
/// **Request shape**
/// ```json
/// { "limit": <n>, "seeds": ["<id>", …] }
/// ```
/// * `limit` (optional, default 20, max 200) — how many top symbols to return.
/// * `seeds` (optional) — symbol ids to bias the ranking toward (personalized PageRank, Aider
///   repo-map pattern); omit for standard global PageRank.
///
/// **Response `content` shape**
/// ```json
/// { "hotspots": [ { "symbol": "…", "name": "…", "kind": "…",
///                    "file": "…", "line": 0, "score": 0.0123 }, … ],
///   "total": 20, "truncated": false }
/// ```
/// Agent-behavior rules honored: R1 (empty graph → empty list, no error), R4 (`limit` + the
/// [`R4_CHAR_BUDGET`] char cap), R5 (staleness note).
#[derive(Debug, Default)]
pub struct RankHotspots;

impl RetrievalTool for RankHotspots {
    fn name(&self) -> &str {
        "RankHotspots"
    }

    fn description(&self) -> &str {
        "Most central symbols by PageRank over Calls+Imports edges. \
         Answers 'what are the load-bearing symbols here?' — the code the most paths flow through. \
         Use to orient in an unfamiliar repo, pick refactor targets, or seed a change-impact \
         review. Optionally bias toward `seeds` for a personalized (subsystem-local) ranking."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        let limit = opt_u64(request, "limit")
            .unwrap_or(20)
            .clamp(1, RANK_LIMIT_CEILING) as usize;

        // Optional personalization seeds.
        let seeds: Vec<SymbolId> = request
            .get("seeds")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| SymbolId(s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let mut diag = vec![staleness_note()];
        diag.extend(clamp_note(request, "limit", RANK_LIMIT_CEILING));

        // Global / personalized PageRank, top-`limit` symbols (already sorted high-score first).
        let ranked = wicked_estate_rank::ranked_symbols(store, &seeds, limit)?;

        // Denormalize each id into a row; a single get_node cache avoids N+1 churn on shared ids.
        let mut cache: HashMap<String, Option<wicked_estate_core::Node>> = HashMap::new();
        let mut hotspots: Vec<Value> = Vec::with_capacity(ranked.len());
        for (id, score) in &ranked {
            let node = match cache.get(id.as_str()) {
                Some(n) => n.clone(),
                None => {
                    let n = store.get_node(id)?;
                    cache.insert(id.0.clone(), n.clone());
                    n
                }
            };
            let (name, kind, file, line, line1) = match &node {
                Some(n) => (
                    Value::String(n.name.clone()),
                    kind_json(&n.kind),
                    Value::String(n.location.file.clone()),
                    json!(n.location.span.start_line),
                    json!(line_1based(n)),
                ),
                None => (
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ),
            };
            hotspots.push(json!({
                "symbol": id.as_str(),
                "name": name,
                "kind": kind,
                "file": file,
                "line": line,
                "line_1based": line1,
                "score": score,
            }));
        }

        if hotspots.is_empty() {
            diag.push(
                "RankHotspots: graph is empty or has no Calls/Imports edges (nothing to rank)"
                    .to_string(),
            );
        }

        // R4 — cap the payload under 25K chars. `ranked_symbols` is bounded by `limit` (≤200), but
        // wide rows (long ids/paths) can still push the array over budget; trim loudly if so.
        let envelope_overhead = 96; // {"hotspots":[…],"total":N,"truncated":true} scaffolding.
        let (hotspots, dropped) = cap_rows_to_budget(hotspots, envelope_overhead);
        let truncated = dropped > 0;
        if truncated {
            diag.push(format!(
                "RankHotspots: result truncated to {} row(s) to stay under the {}-char R4 budget \
                 ({} dropped); raise specificity or lower `limit`",
                hotspots.len(),
                R4_CHAR_BUDGET,
                dropped
            ));
        }

        let total = hotspots.len();
        Ok(RetrievalResult {
            content: json!({
                "hotspots": hotspots,
                "total": total,
                "truncated": truncated,
            }),
            diagnostics: diag,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Communities — graph-structural community detection (Louvain, W4.1)
// ─────────────────────────────────────────────────────────────────────────────

/// **`Communities`** — modularity communities over the Calls + Imports graph, each summarized with
/// its top-PageRank members and dominant files.
///
/// Answers *"what are the natural subsystems here?"* — clusters of symbols more tightly connected
/// to each other than to the rest of the graph. Use to map an unfamiliar codebase into modules or
/// to scope a refactor to a cohesive unit.
///
/// Wraps [`wicked_estate_rank::detect_communities`] (multi-level **Louvain** over the graph) +
/// [`wicked_estate_rank::summarize_communities`]. This is the **graph-structural** (unconditional,
/// `GraphRead`-only) community tool; embedding-proximity clustering (`semantic_clusters`) needs the
/// semantic sidecar and is **not** part of the read-only MCP surface (see the design's §2.3).
///
/// **Request shape**
/// ```json
/// { "limit": <n>, "min_size": <m>, "resolution": <γ> }
/// ```
/// * `limit` (optional, default 20, max 200) — how many communities to return (largest first).
/// * `min_size` (optional, default 2) — drop communities smaller than this.
/// * `resolution` (optional, default 1.0) — Louvain γ; `> 1.0` yields smaller, tighter communities.
///
/// **Response `content` shape**
/// ```json
/// { "communities": [ { "size": 12, "top_symbols": ["…"], "dominant_files": ["…"],
///                       "modularity_contribution": 0.07 }, … ],
///   "total": 8, "truncated": false }
/// ```
/// Agent-behavior rules honored: R1 (empty graph → empty list), R4 (`limit` + [`R4_CHAR_BUDGET`]),
/// R5 (staleness note).
#[derive(Debug, Default)]
pub struct Communities;

impl RetrievalTool for Communities {
    fn name(&self) -> &str {
        "Communities"
    }

    fn description(&self) -> &str {
        "Modularity (Louvain) communities over Calls+Imports edges, each summarized with its \
         top-PageRank members and dominant files. Answers 'what are the natural subsystems here?' \
         — clusters of symbols more tightly connected to each other than to the rest of the graph. \
         Use to map an unfamiliar codebase into modules or scope a refactor to a cohesive unit."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        let limit = opt_u64(request, "limit")
            .unwrap_or(20)
            .clamp(1, COMMUNITIES_LIMIT_CEILING) as usize;
        let min_size = opt_u64(request, "min_size").unwrap_or(2).max(1) as usize;
        let resolution = request
            .get("resolution")
            .and_then(|v| v.as_f64())
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or(1.0);

        let mut diag = vec![staleness_note()];
        diag.extend(clamp_note(request, "limit", COMMUNITIES_LIMIT_CEILING));

        let params = wicked_estate_rank::CommunityParams {
            min_size,
            include_singletons: false,
            resolution,
            hierarchical: false,
            package_bias: 0.0,
        };

        // Detect (Louvain) then summarize (top-PageRank members + dominant files per community).
        let partition = wicked_estate_rank::detect_communities(store, &params)?;
        let summaries = wicked_estate_rank::summarize_communities(store, &partition, resolution)?;

        if summaries.is_empty() {
            diag.push(format!(
                "Communities: no communities of size >= {min_size} found \
                 (graph may be empty, edgeless, or fully fragmented)"
            ));
        }

        // summarize_communities returns largest-first; take the top `limit` before serializing.
        let total_detected = summaries.len();
        let mut rows: Vec<Value> = summaries
            .iter()
            .take(limit)
            .map(|s| {
                json!({
                    "size": s.size,
                    "top_symbols": s.top_symbols,
                    "dominant_files": s.dominant_files,
                    "modularity_contribution": s.modularity_contribution,
                })
            })
            .collect();

        let mut dropped_by_limit = total_detected.saturating_sub(rows.len());

        // R4 — cap under 25K chars; community rows carry up to 5 symbols + 3 files each, so a wide
        // graph with many communities can exceed budget even after `limit`. Trim loudly if so.
        let envelope_overhead = 96;
        let (capped, dropped_by_budget) = cap_rows_to_budget(rows, envelope_overhead);
        rows = capped;
        dropped_by_limit += dropped_by_budget;
        let truncated = dropped_by_limit > 0;
        if dropped_by_budget > 0 {
            diag.push(format!(
                "Communities: result truncated to {} community/communities to stay under the \
                 {}-char R4 budget ({} dropped); lower `limit`",
                rows.len(),
                R4_CHAR_BUDGET,
                dropped_by_budget
            ));
        }

        let total = rows.len();
        Ok(RetrievalResult {
            content: json!({
                "communities": rows,
                "total": total,
                "truncated": truncated,
            }),
            diagnostics: diag,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Reciprocal Rank Fusion
// ─────────────────────────────────────────────────────────────────────────────

/// Reciprocal Rank Fusion over multiple ranked lists of [`SymbolId`]s.
///
/// RRF score for a symbol appearing at rank `r` (1-based) in a list:
/// `score += 1 / (k + r)`
///
/// The combined score is the sum across all lists.  `k` defaults to 60 (the value from the
/// original Cormack/Clarke paper; pass `60.0` unless you have tuned data).
///
/// Returns a `Vec<(SymbolId, f64)>` sorted descending by score, deduplicated.  Symbols that
/// appear high in **multiple** lists are ranked first, which is the desired property for fusing
/// graph-hop results with name-search results.
pub fn reciprocal_rank_fusion(lists: &[Vec<SymbolId>], k: f64) -> Vec<(SymbolId, f64)> {
    let mut scores: HashMap<SymbolId, f64> = HashMap::new();
    for list in lists {
        for (idx, id) in list.iter().enumerate() {
            let rank = (idx + 1) as f64;
            *scores.entry(id.clone()).or_insert(0.0) += 1.0 / (k + rank);
        }
    }
    let mut out: Vec<(SymbolId, f64)> = scores.into_iter().collect();
    // Stable descending sort (higher score = better rank).
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// render_context  (W4.2 — token-budgeted elided-stub context)
// ─────────────────────────────────────────────────────────────────────────────

/// Default token budget when the caller does not supply one.
const DEFAULT_TOKEN_BUDGET: usize = 2_000;

/// Hard cap on the token budget — R4 (output < ~25K chars).
/// 6 000 tokens × 4 chars/token ≈ 24 000 chars — safely under the 25 K limit.
const MAX_TOKEN_BUDGET: usize = 6_000;

/// Candidate neighbourhood depth when gathering context around seeds.
/// Small on purpose: we want immediate callers/callees, not the whole graph.
const CONTEXT_DEPTH: u32 = 2;

/// Candidate node cap for the neighbourhood traversal.
const CONTEXT_MAX_NODES: usize = 200;

/// How many candidate symbols to feed to the ranker.
const RANK_CANDIDATE_CAP: usize = 500;

/// Estimate the number of tokens in a string (chars / 4, rounding up).
fn estimate_tokens(s: &str) -> usize {
    s.len().div_ceil(4)
}

/// Render a single [`wicked_estate_core::Node`] as an elided stub:
///
/// ```text
/// <kind> <name><signature>
///   /// <first line of doc>
///   // <file>:<line>
/// ```
///
/// Full bodies are never included — only the signature + first doc line.
fn render_stub(node: &wicked_estate_core::Node) -> String {
    use wicked_estate_core::NodeKind;

    let kind_str = match &node.kind {
        NodeKind::Function => "fn",
        NodeKind::Method => "fn",
        NodeKind::Constructor => "fn",
        NodeKind::Class => "class",
        NodeKind::Struct => "struct",
        NodeKind::Enum => "enum",
        NodeKind::Interface => "interface",
        NodeKind::Trait => "trait",
        NodeKind::Module => "mod",
        NodeKind::Namespace => "namespace",
        NodeKind::TypeAlias => "type",
        NodeKind::Constant => "const",
        NodeKind::Variable => "var",
        NodeKind::Macro => "macro",
        NodeKind::Field => "field",
        NodeKind::Parameter => "param",
        NodeKind::Import => "import",
        NodeKind::File => "file",
        NodeKind::Synthetic => "synthetic",
        NodeKind::Rule => "rule",
        NodeKind::RuleSet => "ruleset",
        NodeKind::Condition => "condition",
        NodeKind::Action => "action",
        NodeKind::Fact => "fact",
        NodeKind::Other(s) => s.as_str(),
    };

    let sig = node.signature.as_deref().unwrap_or("");
    let header = if sig.is_empty() {
        format!("{kind_str} {}", node.name)
    } else {
        format!("{kind_str} {sig}")
    };

    let mut lines = vec![header];

    // First line of doc comment only — never the full body.
    if let Some(doc) = &node.doc {
        let first_line = doc.lines().next().unwrap_or("").trim();
        if !first_line.is_empty() {
            lines.push(format!("  /// {first_line}"));
        }
    }

    lines.push(format!(
        "  // {}:{}",
        node.location.file, node.location.span.start_line
    ));

    lines.join("\n")
}

/// Token-budgeted, ranked, elided-stub context renderer (W4.2).
///
/// # Algorithm
///
/// 1. **Gather candidates** — the seeds themselves plus their bounded neighbourhood
///    (both directions, depth [`CONTEXT_DEPTH`], cap [`CONTEXT_MAX_NODES`]).
///    This pulls in immediate callers and callees.
///
/// 2. **Rank** — personalised PageRank via [`wicked_estate_rank::ranked_symbols`] seeded on the
///    supplied `seeds`, capped at [`RANK_CANDIDATE_CAP`].  Seeds themselves score very
///    high (100× teleport weight), followed by their neighbourhood symbols.
///
/// 3. **Render highest-rank first** — each symbol is rendered as an *elided stub*
///    (`<kind> <name><sig>` + first doc line + `// <file>:<line>`), never a full body.
///
/// 4. **Pack until budget** — tokens ≈ chars / 4.  When the next stub would exceed the
///    budget, stop and record how many symbols were omitted.
///
/// # Returns
///
/// A `String` containing the packed context.  The last line is always a comment
/// reporting how many symbols were included and how many were omitted.
///
/// Empty seeds return an empty string (no panic).
pub fn render_context(
    store: &dyn GraphRead,
    seeds: &[SymbolId],
    token_budget: usize,
) -> Result<String> {
    if seeds.is_empty() {
        return Ok(String::new());
    }

    let budget = token_budget.clamp(1, MAX_TOKEN_BUDGET);

    // ── 1. Gather candidate set ──────────────────────────────────────────────
    // Start with the seeds, then pull in both-direction neighbours.
    let mut candidate_ids: HashSet<SymbolId> = seeds.iter().cloned().collect();

    let neighbour_spec = TraversalSpec {
        direction: Direction::Both,
        edge_kinds: vec![],
        max_depth: CONTEXT_DEPTH,
        max_nodes: CONTEXT_MAX_NODES,
        min_confidence: 0.0,
    };

    for seed in seeds {
        let subgraph = store.traverse(seed, &neighbour_spec)?;
        for node in &subgraph.nodes {
            candidate_ids.insert(node.symbol.clone());
        }
    }

    // ── 2. Rank ───────────────────────────────────────────────────────────────
    // ranked_symbols returns ALL nodes in the store ranked by personalized PR.
    // We keep only the candidates we gathered above, preserving their rank order.
    let ranked = wicked_estate_rank::ranked_symbols(store, seeds, RANK_CANDIDATE_CAP)?;

    // Build an ordered list: ranked entries that are in our candidate set.
    let mut ordered: Vec<SymbolId> = ranked
        .into_iter()
        .filter_map(|(id, _score)| {
            if candidate_ids.contains(&id) {
                Some(id)
            } else {
                None
            }
        })
        .collect();

    // Append any candidates not yet in the ranked list (they scored below the cap).
    // Seeds are guaranteed to appear in the ranked list because of their high teleport weight,
    // but neighbourhood nodes may not be. File/Import nodes gathered by the Both-direction
    // traversal are filtered here (BR-3, lane relative-imports): once File→File import edges
    // exist, every importer/imported File of a seed's file lands in the candidate set and
    // would pad the pack tail with path stubs instead of code.
    let ranked_set: HashSet<SymbolId> = ordered.iter().cloned().collect();
    for id in &candidate_ids {
        if !ranked_set.contains(id) {
            // TS-S1: the same applies to synthetic value-flow slots. `render_context` expands
            // with an all-edge-kind `Both` traversal, so a seed's `File`→value `Contains` edges
            // drag every local in the file into the tail; the ContextPack SEEDS were isolated in
            // wicked-estate#207 but its BODY was not.
            if let Some(n) = store.get_node(id)? {
                if matches!(n.kind, NodeKind::File | NodeKind::Import) || !is_structural_symbol(&n)
                {
                    continue;
                }
            }
            ordered.push(id.clone());
        }
    }

    // ── 3 & 4. Render highest-rank first, pack until budget ──────────────────
    let mut output_lines: Vec<String> = Vec::new();
    let mut chars_used: usize = 0;
    let mut included: usize = 0;
    let mut omitted: usize = 0;

    for id in &ordered {
        let Some(node) = store.get_node(id)? else {
            // Node not in store (stale candidate from traversal); skip silently.
            continue;
        };

        let stub = render_stub(&node);
        // +1 for the newline separator between stubs.
        let stub_tokens = estimate_tokens(&stub) + 1;

        if chars_used > 0 && estimate_tokens(&stub) + chars_used.div_ceil(4) > budget {
            omitted += 1;
            continue;
        }

        // Check if adding this stub would exceed the budget.
        let new_chars = chars_used + stub.len() + 1; // +1 for '\n'
        if estimate_tokens(&"\n".repeat(new_chars)) + stub_tokens > budget && chars_used > 0 {
            omitted += 1;
            continue;
        }

        output_lines.push(stub);
        chars_used += output_lines.last().unwrap().len() + 1;
        included += 1;

        // Early exit once we've clearly exceeded the budget.
        if estimate_tokens(&" ".repeat(chars_used)) >= budget {
            // Count remaining as omitted.
            omitted += ordered.len().saturating_sub(included + omitted);
            break;
        }
    }

    // Trailing summary comment.
    let summary = format!("// {included} symbol(s) shown; {omitted} omitted (token budget)");
    output_lines.push(summary);

    Ok(output_lines.join("\n"))
}

// ─────────────────────────────────────────────────────────────────────────────
// ContextPack  RetrievalTool
// ─────────────────────────────────────────────────────────────────────────────

/// Token-budgeted ranked elided-stub context pack (W4.2).
///
/// **Request shape**
/// ```json
/// { "seeds": ["<symbol-id>", …], "token_budget": 2000 }
/// ```
/// OR resolve by name:
/// ```json
/// { "name": "<symbol name>", "token_budget": 2000 }
/// ```
/// * `seeds` — one or more stable [`SymbolId`] strings.
/// * `name`  — symbol name to resolve; all matching symbols become seeds (alternative to `seeds`).
/// * `token_budget` — optional, default [`DEFAULT_TOKEN_BUDGET`], capped at [`MAX_TOKEN_BUDGET`].
///
/// **Response `content` shape**
/// ```json
/// { "context": "fn foo(x: i32) -> u32\n  // src/lib.rs:12\n…", "included": 5, "omitted": 3 }
/// ```
/// * `context` — the packed stub text, ready to paste into an LLM prompt.
/// * `included` — count of symbols rendered.
/// * `omitted`  — count of candidate symbols that did not fit in the budget.
#[derive(Debug, Default)]
pub struct ContextPack;

impl RetrievalTool for ContextPack {
    fn name(&self) -> &str {
        "ContextPack"
    }

    fn description(&self) -> &str {
        "Produce a token-budgeted, ranked, elided-stub context block for the given seed symbols. \
         Renders signature + first doc line (never full bodies), highest-PageRank symbols first, \
         packed within the requested token budget. \
         Use this to efficiently fill an LLM context window with the most relevant code."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        // ── parse seeds ──────────────────────────────────────────────────────
        let mut seeds: Vec<SymbolId> = Vec::new();
        let mut diag: Vec<String> = Vec::new();
        // (#358) Set when `name` resolved to no symbol: the reply is a labelled miss.
        let mut name_miss: Option<(String, Vec<suggest::Suggestion>, bool)> = None;
        diag.extend(clamp_note(request, "token_budget", MAX_TOKEN_BUDGET as u64));

        // Accept either explicit `seeds` array or a `name` to resolve.
        if let Some(arr) = request.get("seeds").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        seeds.push(SymbolId(s.to_string()));
                    }
                }
            }
        }

        if seeds.is_empty() {
            if let Some(name) = request.get("name").and_then(|v| v.as_str()) {
                if !name.is_empty() {
                    let q = SymbolQuery {
                        text: Some(name.to_string()),
                        limit: Some(20),
                        ..Default::default()
                    };
                    // A NAME seeds on real symbols only — see `find_seed_symbols`.
                    let mut hits = find_seed_symbols(store, &q, 20)?.0;
                    hits.truncate(20);
                    for node in &hits {
                        seeds.push(node.symbol.clone());
                    }
                    if seeds.is_empty() {
                        let found = suggest::suggest(store, name, suggest::SUGGEST_K_DEFAULT)?;
                        diag.push(suggest::name_miss_diagnostic(name, &found.0));
                        name_miss = Some((name.to_string(), found.0, found.1));
                    }
                }
            }
        }

        if seeds.is_empty() {
            let mut content =
                json!({ "context": "", "included": 0, "omitted": 0, "resolved": false });
            match &name_miss {
                Some((name, found, truncated)) => {
                    suggest::mark_miss(&mut content, name, found, *truncated);
                }
                None => diag.push(
                    "ContextPack: provide 'seeds' (array of symbol ids) or 'name' (symbol name)"
                        .to_string(),
                ),
            }
            diag.push(staleness_note());
            return Ok(RetrievalResult {
                content,
                diagnostics: diag,
            });
        }

        // ── parse token_budget ───────────────────────────────────────────────
        let token_budget = opt_u64(request, "token_budget")
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_TOKEN_BUDGET)
            .min(MAX_TOKEN_BUDGET);

        // ── render ───────────────────────────────────────────────────────────
        let context_text = render_context(store, &seeds, token_budget)?;

        // Count included/omitted from the summary line in the rendered text.
        // The last line is always "// N symbol(s) shown; M omitted (token budget)".
        let (included, omitted) = parse_summary_line(&context_text);

        // R4 size note.
        let char_count = context_text.len();
        if char_count > 20_000 {
            diag.push(format!(
                "R4-SIZE: context is {char_count} chars — approaching the ~25K agent cap"
            ));
        }
        diag.push(staleness_note());

        Ok(RetrievalResult {
            content: json!({
                "context": context_text,
                "included": included,
                "omitted": omitted,
                "resolved": true,
            }),
            diagnostics: diag,
        })
    }
}

/// Parse `included` and `omitted` from the final summary line rendered by `render_context`.
/// Returns `(0, 0)` on any parse failure.
fn parse_summary_line(text: &str) -> (usize, usize) {
    // Line format: "// N symbol(s) shown; M omitted (token budget)"
    let Some(last) = text.lines().last() else {
        return (0, 0);
    };
    let stripped = last.trim_start_matches("// ");
    // "N symbol(s) shown; M omitted (token budget)"
    let parts: Vec<&str> = stripped.split(';').collect();
    if parts.len() < 2 {
        return (0, 0);
    }
    let included = parts[0]
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let omitted = parts[1]
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    (included, omitted)
}

// ─────────────────────────────────────────────────────────────────────────────
// FetchContent
// ─────────────────────────────────────────────────────────────────────────────

/// Return the exact source slice for a single symbol.
///
/// **Request shape**
/// ```json
/// { "symbol": "<id>" }
/// ```
///
/// **Response `content` shape**
/// ```json
/// { "found": true, "symbol": "…", "name": "foo",
///   "file": "src/lib.rs", "line": 12,
///   "source": "fn foo() -> u32 { … }" }
/// ```
/// When the symbol is not found, or the file's source has not been stored,
/// `found` is `false` and `source` is absent; a diagnostic is emitted instead
/// of an error (R1).
#[derive(Debug, Default)]
pub struct FetchContent;

impl RetrievalTool for FetchContent {
    fn name(&self) -> &str {
        "FetchContent"
    }

    fn description(&self) -> &str {
        "Return the exact source slice for a symbol (requires content to have been stored \
         during indexing). Returns the raw source text extracted from the symbol's byte span, \
         plus file:line for provenance. Returns found=false (no error) when the symbol is \
         absent or its file content has not been stored."
    }

    fn invoke(&self, store: &dyn GraphRead, request: &Value) -> Result<RetrievalResult> {
        let id_str = match request.get("symbol").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                return Ok(RetrievalResult {
                    content: json!({ "found": false }),
                    diagnostics: vec!["FetchContent: 'symbol' field is required".to_string()],
                });
            }
        };

        let id = SymbolId(id_str.clone());
        let mut diag = vec![staleness_note()];

        let node = match store.get_node(&id)? {
            None => {
                diag.push(format!(
                    "FetchContent: symbol '{id_str}' not found in graph"
                ));
                return Ok(RetrievalResult {
                    content: json!({ "found": false, "symbol": id_str }),
                    diagnostics: diag,
                });
            }
            Some(n) => n,
        };

        let source = store.symbol_source(&node)?;

        if source.is_none() {
            diag.push(format!(
                "FetchContent: source not available for '{id_str}' \
                 (file content not stored or span is zero — re-run 'index' to populate)"
            ));
        } else {
            // #405, D1 residuals: what redaction of the returned text does and does not cover.
            diag.push(wicked_estate_core::redact::PRIVACY_NOTE.to_string());
        }

        Ok(RetrievalResult {
            content: json!({
                "found": true,
                "symbol": node.symbol.as_str(),
                "name": node.name,
                "file": node.location.file,
                "line": node.location.span.start_line,
                "source": source,
            }),
            diagnostics: diag,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// W5.2 — Embedder abstraction + HashEmbedder + VectorStore + SemanticSearch
// ─────────────────────────────────────────────────────────────────────────────

/// Embed text into a fixed-dimensional vector for semantic (ANN) search.
///
/// **Object-safe**: implementations must be `Send + Sync` so the trait can be used behind `dyn`.
///
/// # Provided implementations
///
/// * [`HashEmbedder`] — deterministic, dependency-free, no model download.  Not semantic-quality
///   but proves the wiring and passes the test suite.
/// * (Optional, `fastembed` feature) `FastEmbedder` — real semantic quality via the
///   `fastembed` crate; gated behind `#[cfg(feature = "fastembed")]` so the default build and
///   test run download nothing.
pub trait Embedder: Send + Sync {
    /// Stable identity of this embedder (model family + variant), e.g. `"hash:v1"`,
    /// `"fastembed:bge-small-en-v1.5"`, `"model2vec:minishlab/potion-base-8M"`.
    ///
    /// **Identity, not dimension, is the correctness key**: two distinct 384-d models produce
    /// incomparable vectors, so a store embedded with one cannot be queried with the other even
    /// though the dims match. The dim-guard (`index --embeddings` writes this to store meta; the
    /// MCP server compares it against the runtime embedder) keys on this string, not `dim()`.
    fn id(&self) -> &str;

    /// Embed `text` into a `dim()`-dimensional L2-normalised vector.
    fn embed(&self, text: &str) -> Vec<f32>;

    /// Dimensionality of the output vector.
    fn dim(&self) -> usize;

    /// Whether this embedder carries real semantic signal (`true` for model-backed embedders —
    /// the default) or is a lexical fallback whose nearest-neighbour lists must NOT be fused as a
    /// peer semantic retriever (`false`; overridden by [`HashEmbedder`]).
    ///
    /// Recall pipelines gate their vector candidate list on this: fusing a hash fallback's
    /// "nearest" as if it were semantics injects rank noise that degrades every query class
    /// (measured: the S3 parity bench, keyword-only vs hash-fused on 60 queries × 5 classes).
    fn is_semantic(&self) -> bool {
        true
    }
}

/// Forwarding impl so a `Box<dyn Embedder>` — the runtime-selected embedder (`FastEmbedder` under
/// the `fastembed` feature, else `HashEmbedder`) — satisfies the `impl Embedder` call sites
/// (`SemanticSearch::new`, `compute_embeddings`) without monomorphising per concrete type.
impl Embedder for Box<dyn Embedder> {
    fn id(&self) -> &str {
        (**self).id()
    }
    fn embed(&self, text: &str) -> Vec<f32> {
        (**self).embed(text)
    }
    fn dim(&self) -> usize {
        (**self).dim()
    }
    fn is_semantic(&self) -> bool {
        (**self).is_semantic()
    }
}

// ── HashEmbedder ─────────────────────────────────────────────────────────────

/// Deterministic, zero-dependency bag-of-words embedder.
///
/// Splits text into whitespace-delimited tokens, hashes each token into a bucket in a
/// fixed-dimension vector via FNV-1a (no external dep), accumulates TF-style counts, then
/// L2-normalises the result.  Output is reproducible across runs and platforms.
///
/// Quality: not semantically meaningful — exists to prove the wiring and serve as the default
/// in tests and in `SemanticSearch` when no real embedder is provided.  Swap for `FastEmbedder`
/// (feature `fastembed`) or any other `Embedder` impl for production use.
#[derive(Debug, Clone)]
pub struct HashEmbedder {
    dim: usize,
}

impl HashEmbedder {
    /// Create a `HashEmbedder` with `dim` output dimensions.
    /// Panics if `dim` is zero.
    pub fn new(dim: usize) -> Self {
        assert!(dim > 0, "HashEmbedder: dim must be > 0");
        Self { dim }
    }
}

impl Default for HashEmbedder {
    fn default() -> Self {
        Self::new(128)
    }
}

/// FNV-1a 32-bit hash of a byte slice.  No external dep, no `std::collections::HashMap`.
fn fnv1a(bytes: &[u8]) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(16_777_619);
    }
    h
}

impl Embedder for HashEmbedder {
    fn id(&self) -> &str {
        // Dimension-independent: every HashEmbedder shares the same FNV-1a bag-of-words algorithm,
        // so identity is the algorithm version. The dim is tagged separately in store meta.
        "hash:v1"
    }

    fn embed(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0.0_f32; self.dim];
        for token in text.split_whitespace() {
            let h = fnv1a(token.as_bytes()) as usize;
            v[h % self.dim] += 1.0;
        }
        // L2-normalise.
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in &mut v {
                *x /= norm;
            }
        }
        v
    }

    fn dim(&self) -> usize {
        self.dim
    }

    /// A hashed bag-of-words is a lexical proxy, not semantics ("not semantically meaningful —
    /// exists to prove the wiring", above). Recall pipelines must not fuse its neighbours as a
    /// peer semantic retriever.
    fn is_semantic(&self) -> bool {
        false
    }
}

// ── FastEmbedder (optional, feature `fastembed`) ────────────────────────────────

/// Real semantic embedder backed by an ONNX model (BAAI/bge-small-en-v1.5, 384-dim) via the
/// `fastembed` crate. Gated behind the `fastembed` feature so the default build pulls no ONNX
/// runtime and downloads no model. The model is fetched from HuggingFace on first construction
/// and cached on disk thereafter, so [`FastEmbedder::new`] is fallible (network / disk).
///
/// Output vectors are L2-normalised, matching [`HashEmbedder`], so the same cosine path applies.
/// IMPORTANT: index-time and query-time must use the SAME embedder — this model's dimension (384)
/// differs from `HashEmbedder`'s default (128), so a store embedded with one cannot be queried
/// with the other. The feature flag fixes the embedder per-binary, keeping that consistent.
///
/// `fastembed::TextEmbedding::embed` takes `&mut self`, so the model lives behind a `Mutex` to
/// satisfy the `&self` + `Send + Sync` contract of [`Embedder`].
#[cfg(feature = "fastembed")]
pub struct FastEmbedder {
    model: std::sync::Mutex<fastembed::TextEmbedding>,
    dim: usize,
}

#[cfg(feature = "fastembed")]
impl FastEmbedder {
    /// Load the default model (bge-small-en-v1.5); downloads + caches it on first use.
    pub fn new() -> wicked_estate_core::Result<Self> {
        use fastembed::{EmbeddingModel, InitOptions, TextEmbedding};
        let mut model = TextEmbedding::try_new(
            InitOptions::new(EmbeddingModel::BGESmallENV15).with_show_download_progress(false),
        )
        .map_err(|e| {
            wicked_estate_core::Error::Invalid(format!("fastembed: model load failed: {e}"))
        })?;
        // Probe the output dimensionality once so `dim()` reflects the model, not a hard-coded guess.
        let probe = model.embed(vec!["probe"], None).map_err(|e| {
            wicked_estate_core::Error::Invalid(format!("fastembed: probe embed failed: {e}"))
        })?;
        let dim = probe.first().map_or(384, Vec::len);
        Ok(Self {
            model: std::sync::Mutex::new(model),
            dim,
        })
    }
}

#[cfg(feature = "fastembed")]
impl Embedder for FastEmbedder {
    fn id(&self) -> &str {
        // The default model is fixed to BGE-small-en-v1.5 in `FastEmbedder::new`; the id names it
        // so a store embedded with BGE is never silently queried with a different model.
        "fastembed:bge-small-en-v1.5"
    }

    fn embed(&self, text: &str) -> Vec<f32> {
        let result = self
            .model
            .lock()
            .expect("FastEmbedder mutex poisoned")
            .embed(vec![text], None);
        match result {
            Ok(mut batch) if !batch.is_empty() => {
                let mut v = batch.swap_remove(0);
                // L2-normalise (bge output is already unit-norm; enforce for cosine parity).
                let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm > 0.0 {
                    for x in &mut v {
                        *x /= norm;
                    }
                }
                v
            }
            // Post-load inference failure is rare; degrade visibly to a zero vector (sorts last in
            // cosine) rather than panicking in the infallible trait method.
            Ok(_) => vec![0.0; self.dim],
            Err(err) => {
                eprintln!("EMBED-FALLBACK: fastembed inference failed: {err}");
                vec![0.0; self.dim]
            }
        }
    }

    fn dim(&self) -> usize {
        self.dim
    }
}

// ── Model2VecEmbedder (optional, feature `model2vec`) ───────────────────────────

/// Static semantic embedder backed by a distilled model2vec model (default `minishlab/potion-base-8M`)
/// via the `model2vec-rs` crate. Gated behind the `model2vec` feature. Unlike [`FastEmbedder`] it
/// pulls NO ONNX runtime — embeddings are a token→vector lookup + pooling, so it is far lighter and
/// ~10-100× faster, at the cost of being non-contextual (quality below BGE, well above the lexical
/// [`HashEmbedder`]).
///
/// Configurable: set `CI_MODEL2VEC_MODEL` to any model2vec HF repo id or local path to swap the
/// model without recompiling. Output is L2-normalised (`normalize = true`), matching the other
/// embedders + the cosine path. `StaticModel` is `Send + Sync` and `encode_single` takes `&self`,
/// so no interior mutability is needed. The model is fetched on first construction (fallible).
#[cfg(feature = "model2vec")]
pub struct Model2VecEmbedder {
    model: model2vec_rs::model::StaticModel,
    dim: usize,
    /// Stable identity `"model2vec:<repo_or_path>"` — the model is configurable (`CI_MODEL2VEC_MODEL`),
    /// so the id must carry the actual loaded model, not a hard-coded default. Cached at construction
    /// because [`Embedder::id`] returns a borrowed `&str`.
    id: String,
}

#[cfg(feature = "model2vec")]
impl Model2VecEmbedder {
    /// Default model (`minishlab/potion-base-8M`), or `CI_MODEL2VEC_MODEL` if set.
    pub fn new() -> wicked_estate_core::Result<Self> {
        let model_id = std::env::var("CI_MODEL2VEC_MODEL")
            .unwrap_or_else(|_| "minishlab/potion-base-8M".to_string());
        Self::from_model(&model_id)
    }

    /// Load a specific model2vec model by HuggingFace repo id or local path.
    pub fn from_model(repo_or_path: &str) -> wicked_estate_core::Result<Self> {
        use model2vec_rs::model::StaticModel;
        // normalize = true → unit vectors, matching HashEmbedder/FastEmbedder + the cosine path.
        let model =
            StaticModel::from_pretrained(repo_or_path, None, Some(true), None).map_err(|e| {
                wicked_estate_core::Error::Invalid(format!(
                    "model2vec: load '{repo_or_path}' failed: {e}"
                ))
            })?;
        let dim = model.encode_single("probe").len();
        if dim == 0 {
            return Err(wicked_estate_core::Error::Invalid(
                "model2vec: model produced a zero-dimension embedding".into(),
            ));
        }
        Ok(Self {
            model,
            dim,
            id: format!("model2vec:{repo_or_path}"),
        })
    }
}

#[cfg(feature = "model2vec")]
impl Embedder for Model2VecEmbedder {
    fn id(&self) -> &str {
        &self.id
    }

    fn embed(&self, text: &str) -> Vec<f32> {
        let v = self.model.encode_single(text);
        // Empty/blank input can yield an empty vector; keep dim consistent for storage + cosine.
        if v.is_empty() { vec![0.0; self.dim] } else { v }
    }

    fn dim(&self) -> usize {
        self.dim
    }
}

// ── VectorStore ───────────────────────────────────────────────────────────────

/// Object-safe, `Send`-only wrapper around the concrete-store `nearest` method.
///
/// `nearest` lives as an *inherent* method on `SqliteStore` and `MemStore` (not on the
/// `GraphRead` trait, which must stay object-safe and topology-only).  `VectorStore` is the
/// thin bridge trait that lets `SemanticSearch` hold a `Box<dyn VectorStore>` without
/// knowing which concrete store it has.
///
/// # Thread-safety note
///
/// `VectorStore` requires only `Send` (not `Sync`) because `rusqlite::Connection` is `Send`
/// but not `Sync`.  `SemanticSearch` wraps the `Box<dyn VectorStore>` in a `Mutex` so the
/// whole struct is `Send + Sync` as required by `RetrievalTool`.
pub trait VectorStore: Send {
    /// Retrieve the `k` nearest symbols to `query_vec` by cosine similarity.
    fn nearest(
        &self,
        query_vec: &[f32],
        k: usize,
    ) -> wicked_estate_core::Result<Vec<(SymbolId, f32)>>;

    /// Return every stored `(symbol, embedding)` pair. Order is unspecified.
    ///
    /// Powers whole-corpus analyses (semantic clustering) that need the full vector set rather
    /// than a top-k query. A store with no vector layer returns an empty `Vec`.
    fn all_embeddings(&self) -> wicked_estate_core::Result<Vec<(SymbolId, Vec<f32>)>>;
}

impl VectorStore for wicked_estate_store::MemStore {
    fn nearest(
        &self,
        query_vec: &[f32],
        k: usize,
    ) -> wicked_estate_core::Result<Vec<(SymbolId, f32)>> {
        wicked_estate_store::MemStore::nearest(self, query_vec, k)
    }

    fn all_embeddings(&self) -> wicked_estate_core::Result<Vec<(SymbolId, Vec<f32>)>> {
        wicked_estate_store::MemStore::all_embeddings(self)
    }
}

impl VectorStore for wicked_estate_store::SqliteStore {
    fn nearest(
        &self,
        query_vec: &[f32],
        k: usize,
    ) -> wicked_estate_core::Result<Vec<(SymbolId, f32)>> {
        wicked_estate_store::SqliteStore::nearest(self, query_vec, k)
    }

    fn all_embeddings(&self) -> wicked_estate_core::Result<Vec<(SymbolId, Vec<f32>)>> {
        wicked_estate_store::SqliteStore::all_embeddings(self)
    }
}

// ── semantic_search free function ─────────────────────────────────────────────

/// Find the `k` semantically nearest symbols to `query` text.
///
/// Embeds `query` with `embedder`, calls `store.nearest`, and resolves the returned
/// `SymbolId`s to nodes by looking them up in `graph`.
///
/// # Design note
///
/// `S: VectorStore` is a concrete bound rather than `&dyn GraphRead` because the `nearest`
/// method lives on the concrete types, not on the `GraphRead` trait.  Pass the same store
/// for both `graph` and the `S` parameter — they just need different types since we call
/// different method sets.  Alternatively, use [`SemanticSearch`] as a `RetrievalTool`.
pub fn semantic_search<S: VectorStore>(
    graph: &dyn GraphRead,
    store: &S,
    embedder: &dyn Embedder,
    query: &str,
    k: usize,
) -> wicked_estate_core::Result<Vec<(SymbolId, f32)>> {
    let qvec = embedder.embed(query);
    let hits = store.nearest(&qvec, k)?;
    // Filter to symbols that actually exist in the graph (embeddings may be stale).
    let mut out = Vec::with_capacity(hits.len());
    for (id, sim) in hits {
        if graph.get_node(&id)?.is_some() {
            out.push((id, sim));
        }
    }
    Ok(out)
}

// ── hybrid_search ─────────────────────────────────────────────────────────────

/// Fuse name/graph search results with semantic-nearest results via RRF.
///
/// # Arguments
///
/// * `name_results`     — ordered `SymbolId`s from a name/FTS search.
/// * `graph_results`    — ordered `SymbolId`s from a graph-hop traversal.
/// * `semantic_results` — ordered `SymbolId`s from [`semantic_search`] / `nearest`.
/// * `k`                — RRF constant (60.0 per the Cormack/Clarke paper).
///
/// Returns the RRF-fused ranked list via [`reciprocal_rank_fusion`].
pub fn hybrid_search(
    name_results: Vec<SymbolId>,
    graph_results: Vec<SymbolId>,
    semantic_results: Vec<SymbolId>,
    k: f64,
) -> Vec<(SymbolId, f64)> {
    reciprocal_rank_fusion(&[name_results, graph_results, semantic_results], k)
}

// ── SemanticSearch RetrievalTool ──────────────────────────────────────────────

/// Semantic (embedding-based) search over indexed symbols.
///
/// **Request shape**
/// ```json
/// { "query": "<natural language text>", "k": 10 }
/// ```
/// * `query` (required) — text to embed and search.
/// * `k`     (optional, default 10, max 100) — number of results.
///
/// **Response `content` shape**
/// ```json
/// { "matches": [ { "symbol": "…", "name": "…", "kind": "…",
///                  "file": "…", "line": 0, "similarity": 0.92 }, … ],
///   "total": N }
/// ```
///
/// # `&dyn GraphRead` constraint
///
/// `RetrievalTool::invoke` receives `&dyn GraphRead`, but `nearest` lives on the *concrete*
/// store types (not on the trait).  `SemanticSearch` therefore stores a `Mutex<Box<dyn
/// VectorStore>>` alongside the embedder.  Construct via [`SemanticSearch::new`] passing the
/// concrete store.  The same physical store is passed to `invoke` as `&dyn GraphRead` for
/// node resolution.
pub struct SemanticSearch {
    embedder: Box<dyn Embedder>,
    // Mutex: VectorStore is Send but not Sync (rusqlite::Connection is Send-only).
    // Wrapping in Mutex<Box<...>> makes SemanticSearch Send + Sync as required by RetrievalTool.
    vector_store: std::sync::Mutex<Box<dyn VectorStore>>,
}

impl std::fmt::Debug for SemanticSearch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SemanticSearch").finish_non_exhaustive()
    }
}

impl SemanticSearch {
    /// Create a `SemanticSearch` tool backed by `store` for vector lookup and `embedder` for
    /// query embedding.
    ///
    /// Pass the same physical store to `invoke` as the `&dyn GraphRead` argument for node
    /// resolution.  The store is wrapped in a `Mutex` internally so `invoke` can be called
    /// from multiple threads (each call locks briefly only during the `nearest` scan).
    pub fn new(embedder: impl Embedder + 'static, store: impl VectorStore + 'static) -> Self {
        Self {
            embedder: Box::new(embedder),
            vector_store: std::sync::Mutex::new(Box::new(store)),
        }
    }

    /// Create a `SemanticSearch` tool using the default [`HashEmbedder`] (128-dim, deterministic).
    pub fn with_hash_embedder(store: impl VectorStore + 'static) -> Self {
        Self::new(HashEmbedder::default(), store)
    }
}

impl RetrievalTool for SemanticSearch {
    fn name(&self) -> &str {
        "SemanticSearch"
    }

    fn description(&self) -> &str {
        "Semantic (embedding-based) symbol search. Embeds the query text and returns the \
         k nearest symbols by cosine similarity. Complements name/FTS search when the caller \
         knows the concept but not the exact symbol name. Fuse with name results via hybrid_search."
    }

    fn invoke(
        &self,
        store: &dyn GraphRead,
        request: &Value,
    ) -> wicked_estate_core::Result<RetrievalResult> {
        let query_str = match request.get("query").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                return Ok(RetrievalResult {
                    content: json!({ "matches": [], "total": 0 }),
                    diagnostics: vec![
                        "SemanticSearch: 'query' field is required and must be a non-empty string"
                            .to_string(),
                    ],
                });
            }
        };

        let k = opt_u64(request, "k").unwrap_or(10).min(SEMANTIC_K_CEILING) as usize;
        let qvec = self.embedder.embed(&query_str);

        // TS-S1: embeddings are computed over every node, so synthetic value slots are in the
        // ANN index. Filtering at READ needs no embeddings-table backfill; the storage-level
        // residual is named in the visibility matrix (ENGINE-CONTRACT §3.3). The filter must run
        // BEFORE `k` is applied, or slots nearest the query consume the whole window: over-fetch
        // (the same bounded escalation as `find_seed_symbols`) and keep the first `k` eligible.
        const ESCALATED_CANDIDATES: usize = 5_000;
        let mut matches = Vec::with_capacity(k);
        let mut candidate_cap_hit = false;
        for (round, limit) in [k.saturating_mul(10).clamp(k, 500), ESCALATED_CANDIDATES]
            .into_iter()
            .enumerate()
        {
            let hits = {
                let vs = self
                    .vector_store
                    .lock()
                    .expect("VectorStore mutex poisoned");
                vs.nearest(&qvec, limit)?
            }; // the mutex is released before the graph node lookups
            let saturated = hits.len() >= limit;
            matches.clear();
            for (id, sim) in &hits {
                if matches.len() == k {
                    break;
                }
                let Some(node) = store.get_node(id)? else {
                    continue;
                };
                if !is_structural_symbol(&node) {
                    continue;
                }
                matches.push(json!({
                    "symbol": node.symbol.as_str(),
                    "name": node.name,
                    "kind": serde_json::to_value(&node.kind).unwrap_or(Value::Null),
                    "file": node.location.file,
                    "line": node.location.span.start_line,
                    "similarity": sim,
                }));
            }
            candidate_cap_hit = saturated && matches.len() < k;
            if !candidate_cap_hit || round == 1 {
                break;
            }
        }

        let mut diag = vec![staleness_note()];
        diag.extend(clamp_note(request, "k", SEMANTIC_K_CEILING));
        if candidate_cap_hit {
            diag.push(format!(
                "SemanticSearch: returned {} of k={k}; the nearest {ESCALATED_CANDIDATES} \
                 candidates were mostly synthetic value-flow slots, so more structural matches \
                 may exist further out",
                matches.len()
            ));
        }
        if matches.is_empty() {
            diag.push(format!(
                "SemanticSearch: no symbols found for query '{query_str}' \
                 (embeddings may not have been populated yet)"
            ));
        }
        if !store.capabilities().vector_search {
            diag.push(
                "COVERAGE: store does not advertise vector_search capability; \
                 embeddings may not be stored"
                    .to_string(),
            );
        }

        let total = matches.len();
        Ok(RetrievalResult {
            content: json!({ "matches": matches, "total": total }),
            diagnostics: diag,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RulesInventory
// ─────────────────────────────────────────────────────────────────────────────

/// Inventory of all rules-engine nodes and the code that invokes them (W15).
///
/// **Request shape** — no required parameters; the scan is whole-graph.
/// ```json
/// {}
/// ```
///
/// **Response `content` shape**
/// ```json
/// { "engines": [
///     { "symbol": "…", "name": "…", "kind": "rule_set", "file": "…",
///       "invoked_by": [ "src/caller.rs::run_rules", … ] }
///   ],
///   "total": 1,
///   "rule_nodes": { "total": 3, "in_rule_sets": 2, "ungrouped": 1 }
/// }
/// ```
/// * `engines` — one entry per `NodeKind::RuleSet` node in the graph.
/// * `invoked_by` — symbols that carry an `InvokedBy` edge whose **target** is this
///   RuleSet (i.e. code → rules engine boundary).
/// * `rule_nodes` — count of individual `NodeKind::Rule` nodes (arch-R2 blindness fix:
///   these were previously invisible here despite the description claiming otherwise).
///   `in_rule_sets` counts rules reachable from a RuleSet via a `Contains` edge;
///   `ungrouped` counts the rest — recall them faceted via `rules.recall`.
/// * The result is bounded by the graph size; no pagination parameter is needed because
///   real codebases seldom have more than a handful of rules engines.
#[derive(Debug, Default)]
pub struct RulesInventory;

impl RetrievalTool for RulesInventory {
    fn name(&self) -> &str {
        "RulesInventory"
    }

    fn description(&self) -> &str {
        "List the rules-engine RuleSet nodes in the graph with the code that invokes them, plus \
         counts of individual Rule nodes (grouped vs ungrouped). Use this to discover what \
         business rules engines and conformance rules are present; use rules.recall for faceted, \
         severity-ordered recall of the Rule nodes themselves. Returns: {engines: [{name, kind, \
         file, invoked_by: [code_files]}], total, rule_nodes: {total, in_rule_sets, ungrouped}}"
    }

    fn invoke(&self, store: &dyn GraphRead, _request: &Value) -> Result<RetrievalResult> {
        let all_nodes = store.all_nodes()?;
        let all_edges = store.all_edges()?;

        let rule_sets: Vec<_> = all_nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::RuleSet))
            .collect();

        let engines: Vec<Value> = rule_sets
            .iter()
            .map(|rs| {
                // Find all edges where kind == InvokedBy AND target == this RuleSet.
                // Edge direction convention: source = dependent, target = dependency.
                // An InvokedBy edge records: source = code call site, target = RuleSet.
                let invokers: Vec<String> = all_edges
                    .iter()
                    .filter(|e| e.kind == EdgeKind::InvokedBy && e.target == rs.symbol)
                    .map(|e| e.source.0.clone())
                    .collect();

                json!({
                    "symbol": rs.symbol.as_str(),
                    "name": rs.name,
                    "kind": "rule_set",
                    "file": rs.location.file,
                    "invoked_by": invokers,
                })
            })
            .collect();

        let total = engines.len();

        // arch-R2 blindness fix: individual `NodeKind::Rule` nodes (e.g. conformance rules minted
        // by wicked-governance, or rules-engine extractor output) were previously invisible here
        // even though the tool description claimed to cover them. Count them — grouped (reachable
        // from a RuleSet via a `Contains` edge, either direction) vs ungrouped — and point at
        // `rules.recall` for the faceted recall of the nodes themselves.
        let rule_set_ids: HashSet<&SymbolId> = rule_sets.iter().map(|rs| &rs.symbol).collect();
        let grouped_rule_ids: HashSet<&SymbolId> = all_edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Contains)
            .filter_map(|e| {
                if rule_set_ids.contains(&e.source) {
                    Some(&e.target)
                } else if rule_set_ids.contains(&e.target) {
                    Some(&e.source)
                } else {
                    None
                }
            })
            .collect();
        let rule_nodes: Vec<_> = all_nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Rule))
            .collect();
        let rules_total = rule_nodes.len();
        let rules_grouped = rule_nodes
            .iter()
            .filter(|n| grouped_rule_ids.contains(&n.symbol))
            .count();
        let rules_ungrouped = rules_total - rules_grouped;

        let mut diag = vec![staleness_note()];
        if engines.is_empty() {
            diag.push(
                "RulesInventory: no RuleSet nodes found — \
                 rules engine nodes are populated by the W15 extractor"
                    .to_string(),
            );
        }
        if rules_ungrouped > 0 {
            diag.push(format!(
                "RulesInventory: {rules_ungrouped} ungrouped Rule node(s) present (not contained \
                 in any RuleSet) — recall them faceted via rules.recall"
            ));
        }

        Ok(RetrievalResult {
            content: json!({
                "engines": engines,
                "total": total,
                "rule_nodes": {
                    "total": rules_total,
                    "in_rule_sets": rules_grouped,
                    "ungrouped": rules_ungrouped,
                },
            }),
            diagnostics: diag,
        })
    }
}

// budget_context
// ─────────────────────────────────────────────────────────────────────────────

/// Returns the highest-ranked graph neighbors of `name` that fit within `max_chars`.
///
/// Algorithm:
/// 1. Find all nodes matching `name` via `find_symbols`.
/// 2. For each match, collect direct callers (in-edges) and callees (out-edges); score them 2.0.
///    Also collect up to 10 FTS-ranked symbols from a name-based search; score them 1.0.
/// 3. Sort candidates by score descending.
/// 4. Pack into the budget by accumulating `node.name.len() + node.location.file.len() + 100`
///    per node (a lightweight proxy that avoids deserializing the data field).
/// 5. Return the packed list (seed node excluded).
pub fn budget_context(
    store: &dyn wicked_estate_core::traits::GraphRead,
    name: &str,
    max_chars: usize,
) -> wicked_estate_core::Result<Vec<wicked_estate_core::Node>> {
    if max_chars == 0 {
        return Ok(Vec::new());
    }

    let seed_query = SymbolQuery {
        text: Some(name.to_string()),
        limit: Some(20),
        ..Default::default()
    };
    // A NAME seeds on real symbols only — see `find_seed_symbols`.
    let mut seeds = find_seed_symbols(store, &seed_query, 20)?.0;
    seeds.truncate(20);
    if seeds.is_empty() {
        return Ok(Vec::new());
    }

    let seed_ids: HashSet<SymbolId> = seeds.iter().map(|n| n.symbol.clone()).collect();

    let mut scores: HashMap<SymbolId, f64> = HashMap::new();

    for seed in &seeds {
        let out_edges = store.neighbors(&seed.symbol, Direction::Dependencies)?;
        for e in out_edges {
            if !seed_ids.contains(&e.target) {
                *scores.entry(e.target.clone()).or_insert(0.0) += 2.0;
            }
        }
        let in_edges = store.neighbors(&seed.symbol, Direction::Dependents)?;
        for e in in_edges {
            if !seed_ids.contains(&e.source) {
                *scores.entry(e.source.clone()).or_insert(0.0) += 2.0;
            }
        }
    }

    let fts_query = SymbolQuery {
        text: Some(name.to_string()),
        limit: Some(10),
        ..Default::default()
    };
    // TS-S1: `budget_context`'s seeds route through `find_seed_symbols`, but this supplementary
    // FTS pass went to the store raw — for a common identifier it re-admitted exactly the
    // synthetic value slots the seed filter had just excluded.
    let (fts_hits, _) = find_seed_symbols(store, &fts_query, 10)?;
    for node in fts_hits.into_iter().take(10) {
        if !seed_ids.contains(&node.symbol) {
            scores.entry(node.symbol.clone()).or_insert(1.0);
        }
    }

    let mut ranked: Vec<(SymbolId, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.0.cmp(&b.0.0))
    });

    let mut out: Vec<wicked_estate_core::Node> = Vec::new();
    let mut chars_used: usize = 0;

    for (id, _) in &ranked {
        let Some(node) = store.get_node(id)? else {
            continue;
        };
        // TS-S1: the neighbour pass above walks ALL edge kinds, so a seed's `File`→value
        // `Contains` and `flows_to` edges reach synthetic slots. Context is a structural answer.
        if !is_structural_symbol(&node) {
            continue;
        }
        let node_size = node.name.len() + node.location.file.len() + 100;
        if chars_used + node_size > max_chars {
            break;
        }
        chars_used += node_size;
        out.push(node);
    }

    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wicked_estate_core::{
        Confidence, EdgeKind, Language, Location, Node, NodeKind, ResolutionTier, Span, SymbolId,
    };
    use wicked_estate_core::{Edge, GraphWrite};
    use wicked_estate_store::MemStore;

    // ── Fixture helpers ──────────────────────────────────────────────────────

    fn span(line: u32) -> Span {
        Span {
            start_byte: 0,
            end_byte: 0,
            start_line: line,
            start_col: 0,
            end_line: line,
            end_col: 0,
        }
    }

    fn make_node(id: &str, name: &str, kind: NodeKind, file: &str, line: u32) -> Node {
        Node::new(
            SymbolId(id.to_string()),
            kind,
            name,
            Language::new("rust"),
            Location::new(file, span(line)),
        )
    }

    fn make_call_edge(src: &str, tgt: &str) -> Edge {
        Edge::new(
            SymbolId(src.to_string()),
            SymbolId(tgt.to_string()),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test-fixture",
        )
    }

    /// Build a call chain: `caller` → `middle` → `leaf`
    ///
    ///  Blast-radius of `leaf` should include `middle` and `caller`.
    fn fixture_store() -> MemStore {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("caller", "caller_fn", NodeKind::Function, "src/a.rs", 1),
                make_node("middle", "middle_fn", NodeKind::Function, "src/b.rs", 10),
                make_node("leaf", "leaf_fn", NodeKind::Function, "src/c.rs", 20),
            ])
            .unwrap();
        store
            .upsert_edges(&[
                make_call_edge("caller", "middle"), // caller calls middle
                make_call_edge("middle", "leaf"),   // middle calls leaf
            ])
            .unwrap();
        store.commit_batch().unwrap();
        store
    }

    // ── SearchEntity ─────────────────────────────────────────────────────────

    #[test]
    fn search_entity_exact_hit() {
        let store = fixture_store();
        let tool = SearchEntity;
        let res = tool.invoke(&store, &json!({"name": "middle_fn"})).unwrap();

        let matches = res.content["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1, "exactly one match");
        assert_eq!(matches[0]["name"].as_str().unwrap(), "middle_fn");
        assert_eq!(matches[0]["file"].as_str().unwrap(), "src/b.rs");
        assert_eq!(matches[0]["line"].as_u64().unwrap(), 10);
    }

    #[test]
    fn search_entity_substring_hit() {
        let store = fixture_store();
        let tool = SearchEntity;
        let res = tool.invoke(&store, &json!({"name": "_fn"})).unwrap();

        let matches = res.content["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 3, "all three *_fn symbols match substring");
    }

    /// C4 (wicked-estate#207 review): a real repo has hundreds of synthetic locals named `id`;
    /// unfiltered they took all 20 result slots and the real `SHORT_ID` / `short7` symbols were
    /// gone. `limit` must bound REAL matches, so the store is over-fetched and the slots filtered.
    #[test]
    fn search_entity_hides_value_flow_slots_unless_opted_in() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        // The id sorts AFTER every slot below (MemStore orders by SymbolId), so the first,
        // bounded over-fetch is 100% slots and only the escalation can surface the real symbol.
        let mut nodes = vec![make_node(
            "zz_real::SHORT_ID",
            "SHORT_ID",
            NodeKind::Constant,
            "src/id.rs",
            1,
        )];
        // Enough slots to SATURATE the bounded over-fetch (a codex-cli review finding: 10x the
        // limit is not a guarantee), so only the escalation can surface the real symbol.
        for i in 0..600 {
            nodes.push(
                make_node(
                    &format!("value::owner{i}().:local:id:"),
                    "id",
                    NodeKind::Variable,
                    "src/takes.ts",
                    i,
                )
                .with_value_role("Local"),
            );
        }
        store.upsert_nodes(&nodes).unwrap();
        store.commit_batch().unwrap();

        let res = SearchEntity.invoke(&store, &json!({"name": "id"})).unwrap();
        let matches = res.content["matches"].as_array().unwrap();
        assert_eq!(
            matches.len(),
            1,
            "only the real symbol may be returned by default; got {matches:?}"
        );
        assert_eq!(matches[0]["name"].as_str(), Some("SHORT_ID"));
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.contains("include_values=true")),
            "hidden slots must be reported with the way back in; got {:?}",
            res.diagnostics
        );

        let opted_in = SearchEntity
            .invoke(&store, &json!({"name": "id", "include_values": true}))
            .unwrap();
        assert_eq!(
            opted_in.content["matches"].as_array().unwrap().len(),
            20,
            "opting in restores the slots (default limit)"
        );

        // The same rule holds for the other name→seed entry points (ContextPack / ContextBundle /
        // budget_context all route through `find_seed_symbols`).
        let q = SymbolQuery {
            text: Some("id".to_string()),
            limit: Some(20),
            ..Default::default()
        };
        let (seeds, hidden) = find_seed_symbols(&store, &q, 20).unwrap();
        assert!(
            !seeds.is_empty() && seeds.iter().all(|n| !n.is_value_flow_node()),
            "seeds must be real symbols only; got {seeds:?}"
        );
        assert!(hidden > 0, "the hidden count must be reported");
    }

    #[test]
    fn search_entity_no_results_returns_empty_not_error() {
        let store = fixture_store();
        let tool = SearchEntity;
        let res = tool
            .invoke(&store, &json!({"name": "does_not_exist_xyz"}))
            .unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap(), 0);
        assert!(
            !res.diagnostics.is_empty(),
            "diagnostic expected for no results"
        );
    }

    #[test]
    fn search_entity_missing_name_field_returns_diagnostic() {
        let store = fixture_store();
        let tool = SearchEntity;
        let res = tool.invoke(&store, &json!({})).unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap_or(0), 0);
        assert!(
            res.diagnostics.iter().any(|d| d.contains("'name' field")),
            "should explain missing field"
        );
    }

    #[test]
    fn search_entity_respects_limit() {
        let store = fixture_store();
        let tool = SearchEntity;
        let res = tool
            .invoke(&store, &json!({"name": "_fn", "limit": 2}))
            .unwrap();

        let matches = res.content["matches"].as_array().unwrap();
        assert!(matches.len() <= 2, "limit must be respected");
    }

    // ── RetrieveEntity ───────────────────────────────────────────────────────

    #[test]
    fn retrieve_entity_found() {
        let store = fixture_store();
        let tool = RetrieveEntity;
        let res = tool.invoke(&store, &json!({"symbol": "leaf"})).unwrap();

        assert!(res.content["found"].as_bool().unwrap());
        assert_eq!(res.content["name"].as_str().unwrap(), "leaf_fn");
        assert_eq!(res.content["file"].as_str().unwrap(), "src/c.rs");
    }

    #[test]
    fn retrieve_entity_not_found_returns_found_false_not_error() {
        let store = fixture_store();
        let tool = RetrieveEntity;
        let res = tool
            .invoke(&store, &json!({"symbol": "nonexistent"}))
            .unwrap();

        assert!(!res.content["found"].as_bool().unwrap());
        assert!(
            res.diagnostics.iter().any(|d| d.contains("not found")),
            "should note symbol not found"
        );
    }

    #[test]
    fn retrieve_entity_missing_field_returns_diagnostic() {
        let store = fixture_store();
        let tool = RetrieveEntity;
        let res = tool.invoke(&store, &json!({})).unwrap();

        assert!(!res.content["found"].as_bool().unwrap());
        assert!(!res.diagnostics.is_empty());
    }

    // ── Path ─────────────────────────────────────────────────────────────────

    /// A chain of `len` hops whose node names are `f0…flen`, each identifier padded to
    /// `pad` characters so the R4 budget can be measured at a realistic worst case.
    fn path_chain_store(len: usize, pad: usize) -> MemStore {
        let wide = |s: &str| -> String {
            let mut out = s.to_string();
            while out.len() < pad {
                out.push('x');
            }
            out
        };
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let nodes: Vec<Node> = (0..=len)
            .map(|i| {
                make_node(
                    &wide(&format!("id_f{i}_")),
                    &wide(&format!("name_f{i}_")),
                    NodeKind::Function,
                    &wide(&format!("src/f{i}_")),
                    i as u32,
                )
            })
            .collect();
        let edges: Vec<Edge> = (0..len)
            .map(|i| {
                make_call_edge(
                    &wide(&format!("id_f{i}_")),
                    &wide(&format!("id_f{}_", i + 1)),
                )
            })
            .collect();
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();
        store
    }

    #[test]
    fn path_returns_hops_in_order_with_denormalized_endpoints() {
        let store = fixture_store();
        let res = Path
            .invoke(&store, &json!({"from": "caller_fn", "to": "leaf_fn"}))
            .unwrap();

        assert_eq!(res.content["found"], true);
        let hops = res.content["hops"].as_array().unwrap();
        assert_eq!(hops.len(), 2, "caller → middle → leaf");
        assert_eq!(hops[0]["source"]["name"], "caller_fn");
        assert_eq!(hops[0]["target"]["name"], "middle_fn");
        assert_eq!(hops[1]["target"]["name"], "leaf_fn");
        for hop in hops {
            for end in ["source", "target"] {
                for field in ["symbol", "name", "kind", "file", "line", "line_1based"] {
                    assert!(
                        !hop[end][field].is_null(),
                        "{end}.{field} must be denormalized — no N+1 RetrieveEntity"
                    );
                }
            }
            assert!(hop["confidence"].is_number());
            assert!(!hop["provenance"].is_null());
            assert!(!hop["resolved_by"].is_null());
        }
    }

    /// #357: every hop carries the line where the relationship happens (the edge's location),
    /// not only the two declarations; an edge with no location says `null`, never a guess.
    #[test]
    fn path_hops_carry_the_call_site_357() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("caller", "caller_fn", NodeKind::Function, "src/a.rs", 1),
                make_node("middle", "middle_fn", NodeKind::Function, "src/b.rs", 10),
                make_node("leaf", "leaf_fn", NodeKind::Function, "src/c.rs", 20),
            ])
            .unwrap();
        let mut sited = make_call_edge("caller", "middle");
        // A real site is bytes wide; `span()` here is zero-width, which `Edge::site` reads as none.
        let mut at = span(41);
        at.end_byte = 12;
        sited.location = Some(Location::new("src/a.rs", at));
        store
            .upsert_edges(&[sited, make_call_edge("middle", "leaf")])
            .unwrap();
        store.commit_batch().unwrap();

        let res = Path
            .invoke(&store, &json!({"from": "caller_fn", "to": "leaf_fn"}))
            .unwrap();
        let hops = res.content["hops"].as_array().unwrap();
        assert_eq!(hops.len(), 2);
        assert_eq!(
            hops[0]["site"],
            json!({"file": "src/a.rs", "line_1based": 42, "representative": true}),
            "{}",
            hops[0]
        );
        // Present and null: the key is the contract, the value says the edge has no site.
        assert!(hops[1].as_object().unwrap().contains_key("site"));
        assert!(hops[1]["site"].is_null(), "{}", hops[1]);
    }

    /// Round 2's R3 defect: an operand that is present but empty (or not a string) used to
    /// return `unresolved: null` — byte-identical to the wire shape the spec licenses a
    /// reader to treat as "no route exists in the graph" — while the diagnostic called a
    /// present operand "required". Every no-route reply now goes through one constructor
    /// that requires the reason, so no branch can fabricate that shape.
    #[test]
    fn path_unusable_operand_is_never_a_proven_absence() {
        let store = fixture_store();
        let cases = [
            (json!({"from": "caller_fn", "to": ""}), "to"),
            (json!({"from": "", "to": "leaf_fn"}), "from"),
            (json!({"from": "caller_fn", "to": 42}), "to"),
            (json!({"from": null, "to": "leaf_fn"}), "from"),
            (json!({"to": "leaf_fn"}), "from"),
        ];
        for (req, side) in cases {
            let res = Path.invoke(&store, &req).unwrap();
            assert_eq!(res.content["found"], false, "{req}");
            assert_eq!(
                res.content["unresolved"], side,
                "an unusable '{side}' operand must be distinguishable from a proven \
                 absence in the structured content: {req}"
            );
            let diag = res.diagnostics.join("\n");
            assert!(diag.contains("not a proven absence"), "{req}: {diag}");
            assert!(
                !diag.contains("no route exists"),
                "{req} must not claim the reachable set was searched: {diag}"
            );
        }
    }

    #[test]
    fn path_missing_required_field_names_it() {
        let store = fixture_store();
        for (req, missing) in [
            (json!({"to": "leaf_fn"}), "from"),
            (json!({"from": "caller_fn"}), "to"),
        ] {
            let res = Path.invoke(&store, &req).unwrap();
            assert_eq!(res.content["found"], false);
            assert!(
                res.diagnostics
                    .iter()
                    .any(|d| d.contains(&format!("the '{missing}' operand"))),
                "must name the unusable operand, got {:?}",
                res.diagnostics
            );
        }
    }

    /// Distinct from the missing-field case above: the field is present, its value just
    /// names nothing. Reporting these identically is the R3 failure.
    #[test]
    fn path_unresolvable_value_is_not_a_proven_absence() {
        let store = fixture_store();
        let res = Path
            .invoke(&store, &json!({"from": "no_such_fn", "to": "leaf_fn"}))
            .unwrap();
        assert_eq!(res.content["found"], false);
        assert_eq!(res.content["unresolved"], "from");
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.contains("unresolved input, not a proven absence")),
            "got {:?}",
            res.diagnostics
        );
    }

    #[test]
    fn path_flags_low_confidence_hops() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("a", "a_fn", NodeKind::Function, "src/a.rs", 1),
                make_node("b", "b_fn", NodeKind::Function, "src/b.rs", 2),
            ])
            .unwrap();
        // Tags tier = 0.3 confidence, below the 0.5 R7 threshold.
        store
            .upsert_edges(&[Edge::new(
                SymbolId("a".into()),
                SymbolId("b".into()),
                EdgeKind::Calls,
                ResolutionTier::Tags,
                "tags",
            )])
            .unwrap();
        store.commit_batch().unwrap();

        let res = Path
            .invoke(&store, &json!({"from": "a_fn", "to": "b_fn"}))
            .unwrap();
        assert_eq!(res.content["found"], true);
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.starts_with("R7-CONFIDENCE: 1 hop(s)")),
            "a heuristic route must not read as a fact: {:?}",
            res.diagnostics
        );
    }

    #[test]
    fn path_reached_unresolved_site_is_not_a_proven_absence() {
        use wicked_estate_core::UnresolvedRef;

        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("start", "start", NodeKind::Function, "src/lib.rs", 0),
                make_node("mid", "mid", NodeKind::Function, "src/lib.rs", 0),
                make_node("goal", "goal", NodeKind::Function, "src/lib.rs", 0),
            ])
            .unwrap();
        store
            .upsert_edges(&[make_call_edge("start", "mid")])
            .unwrap();
        store
            .upsert_unresolved_refs(&[UnresolvedRef::new(
                SymbolId("mid".into()),
                "goal_like",
                EdgeKind::Calls,
                Location::new("src/lib.rs", Span::ZERO),
            )])
            .unwrap();
        store.commit_batch().unwrap();

        let res = Path
            .invoke(&store, &json!({"from": "start", "to": "goal"}))
            .unwrap();
        assert_eq!(res.content["found"], false);
        assert_eq!(res.content["unresolved_on_frontier"], 1);
        assert!(
            !res.diagnostics
                .iter()
                .any(|d| d.contains("no route exists"))
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.contains("not a proven absence"))
        );
    }

    #[test]
    fn path_bounded_absence_says_so_and_proven_absence_does_not() {
        let store = path_chain_store(6, 0);
        let bounded = Path
            .invoke(
                &store,
                &json!({"from": "name_f0_", "to": "name_f6_", "depth": 2}),
            )
            .unwrap();
        assert_eq!(bounded.content["found"], false);
        assert_eq!(bounded.content["depth_bounded"], true);
        assert!(
            bounded
                .diagnostics
                .iter()
                .any(|d| d.contains("WITHIN THE BOUND")),
            "{:?}",
            bounded.diagnostics
        );

        // Reverse direction over the same chain: genuinely nothing to find, nothing cut off.
        let proven = Path
            .invoke(
                &store,
                &json!({"from": "name_f6_", "to": "name_f0_", "depth": 16}),
            )
            .unwrap();
        assert_eq!(proven.content["found"], false);
        assert_eq!(proven.content["unresolved_on_frontier"], 0);
        assert_eq!(proven.content["depth_bounded"], false);
        assert!(
            proven
                .diagnostics
                .iter()
                .any(|d| d.contains("no route exists")),
            "{:?}",
            proven.diagnostics
        );
        assert!(
            !proven
                .diagnostics
                .iter()
                .any(|d| d.contains("WITHIN THE BOUND")),
            "a proven absence must not carry the bounded-absence line"
        );
    }

    #[test]
    fn path_every_response_carries_the_staleness_note() {
        let store = fixture_store();
        for req in [
            json!({"from": "caller_fn", "to": "leaf_fn"}), // found
            json!({"from": "leaf_fn", "to": "caller_fn"}), // not found
            json!({"from": "nope", "to": "leaf_fn"}),      // unresolved
            json!({"to": "leaf_fn"}),                      // missing field
        ] {
            let res = Path.invoke(&store, &req).unwrap();
            assert!(
                res.diagnostics.iter().any(|d| d.starts_with("STALENESS")),
                "R5: every response reports staleness — {req}"
            );
        }
    }

    /// The depth clamp must be OBSERVABLE. A 16-hop chain found at `depth: 99` proves
    /// nothing — it is found whether 99 clamps to 16 or passes through raw. A 20-hop chain
    /// must NOT be found, which is true only if the clamp applies.
    #[test]
    fn path_depth_clamp_is_falsifiable() {
        let store = path_chain_store(20, 0);
        let res = Path
            .invoke(
                &store,
                &json!({"from": "name_f0_", "to": "name_f20_", "depth": 99}),
            )
            .unwrap();
        assert_eq!(
            res.content["found"], false,
            "depth 99 must clamp to 16, leaving a 20-hop chain out of reach; without the \
             clamp this route is found and the R4 budget has no enforcement mechanism"
        );
        assert_eq!(res.content["depth_bounded"], true);

        // And the ceiling itself is reachable: 16 hops at the clamped depth.
        let at_ceiling = path_chain_store(16, 0);
        let ok = Path
            .invoke(
                &at_ceiling,
                &json!({"from": "name_f0_", "to": "name_f16_", "depth": 99}),
            )
            .unwrap();
        assert_eq!(ok.content["found"], true);
        assert_eq!(ok.content["hops"].as_array().unwrap().len(), 16);
    }

    /// The node-budget clamp, likewise observable: an over-ceiling request must behave as
    /// the ceiling, not as the number asked for.
    #[test]
    fn path_node_budget_clamp_is_falsifiable() {
        // A hub with 6 000 leaves: at max_nodes 5 000 the walk is capped; unclamped at
        // 99 999 it would not be.
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let mut nodes = vec![make_node("hub", "hub", NodeKind::Function, "src/h.rs", 0)];
        let mut edges = Vec::new();
        for i in 0..6_000 {
            let id = format!("leaf{i}");
            nodes.push(make_node(&id, &id, NodeKind::Function, "src/l.rs", 1));
            edges.push(make_call_edge("hub", &id));
        }
        nodes.push(make_node(
            "island",
            "island",
            NodeKind::Function,
            "src/i.rs",
            2,
        ));
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();

        let res = Path
            .invoke(
                &store,
                &json!({"from": "hub", "to": "island", "max_nodes": 99_999}),
            )
            .unwrap();
        assert_eq!(res.content["found"], false);
        assert_eq!(
            res.content["node_bounded"], true,
            "max_nodes 99 999 must clamp to 5 000, so the 6 000-leaf walk is capped; \
             unclamped it would complete and report an unbounded absence"
        );
    }

    /// The R3 defect the post-gates review caught: `depth: 0` expands nothing, so no node
    /// reaches the frontier and `depth_bounded` stays false — without a floor the response
    /// claims the whole reachable set was searched for a search that visited nothing.
    #[test]
    fn path_depth_zero_never_claims_a_proven_absence() {
        let store = fixture_store();
        for depth in [json!(0), json!(-3), json!("nonsense")] {
            let res = Path
                .invoke(
                    &store,
                    &json!({"from": "caller_fn", "to": "leaf_fn", "depth": depth}),
                )
                .unwrap();
            assert!(
                !res.diagnostics
                    .iter()
                    .any(|d| d.contains("no route exists")),
                "depth {depth} must not produce a proven-absence claim: {:?}",
                res.diagnostics
            );
        }
        // depth 0 floors to 1, which is enough for the one-hop leg.
        let one = Path
            .invoke(
                &store,
                &json!({"from": "caller_fn", "to": "middle_fn", "depth": 0}),
            )
            .unwrap();
        assert_eq!(one.content["found"], true, "floored to depth 1");
    }

    /// The `to` side of the unresolved branch. Both surfaces pick which operand to name
    /// with a ternary; collapsing it tells an agent the symbol it DID resolve is missing.
    #[test]
    fn path_unresolvable_to_names_the_to_operand() {
        let store = fixture_store();
        let res = Path
            .invoke(&store, &json!({"from": "caller_fn", "to": "no_such_fn"}))
            .unwrap();
        assert_eq!(res.content["unresolved"], "to");
        let diag = res.diagnostics.join("\n");
        assert!(
            diag.contains("'to' operand 'no_such_fn'"),
            "the diagnostic must name the side AND the offending value, not the resolved \
             one: {diag}"
        );
        assert!(
            !diag.contains("'caller_fn'"),
            "must not name the resolved operand: {diag}"
        );
    }

    /// `from == to` is a found route of zero hops, not a bug and not an absence.
    #[test]
    fn path_same_symbol_is_found_with_zero_hops() {
        let store = fixture_store();
        let res = Path
            .invoke(&store, &json!({"from": "caller_fn", "to": "caller_fn"}))
            .unwrap();
        assert_eq!(res.content["found"], true);
        assert_eq!(res.content["hops"].as_array().unwrap().len(), 0);
        assert_eq!(res.content["unresolved"], serde_json::Value::Null);
        assert!(
            !res.diagnostics.iter().any(|d| d.contains("no route")),
            "a zero-hop identity route is found, not absent: {:?}",
            res.diagnostics
        );
    }

    /// The R7 threshold is `< 0.5`; the boundary value itself must not be flagged, or
    /// flipping to `<=` would be free.
    #[test]
    fn path_r7_boundary_confidence_is_not_flagged() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("a", "a_fn", NodeKind::Function, "src/a.rs", 1),
                make_node("b", "b_fn", NodeKind::Function, "src/b.rs", 2),
            ])
            .unwrap();
        // Heuristic tier is exactly 0.5 — the boundary the threshold was chosen against.
        store
            .upsert_edges(&[Edge::new(
                SymbolId("a".into()),
                SymbolId("b".into()),
                EdgeKind::Calls,
                ResolutionTier::Heuristic,
                "heuristic",
            )])
            .unwrap();
        store.commit_batch().unwrap();

        let res = Path
            .invoke(&store, &json!({"from": "a_fn", "to": "b_fn"}))
            .unwrap();
        assert_eq!(res.content["found"], true);
        assert!(
            !res.diagnostics
                .iter()
                .any(|d| d.starts_with("R7-CONFIDENCE")),
            "0.5 is not below 0.5: {:?}",
            res.diagnostics
        );
    }

    /// The advertised `"default": 8` must be the code's default. Every other test passes
    /// `depth` explicitly, so raising the default was free.
    #[test]
    fn path_depth_default_is_eight() {
        let at_default = path_chain_store(8, 0);
        let ok = Path
            .invoke(&at_default, &json!({"from": "name_f0_", "to": "name_f8_"}))
            .unwrap();
        assert_eq!(
            ok.content["found"], true,
            "an 8-hop chain is reachable at the advertised default"
        );

        let one_deeper = path_chain_store(9, 0);
        let past = Path
            .invoke(&one_deeper, &json!({"from": "name_f0_", "to": "name_f9_"}))
            .unwrap();
        assert_eq!(
            past.content["found"], false,
            "a 9-hop chain is not — which is what distinguishes a default of 8 from any \
             larger value"
        );
    }

    /// The advertised `"default": 1000` for `max_nodes`, likewise.
    #[test]
    fn path_node_budget_default_is_one_thousand() {
        // A hub with 1 200 leaves: capped at the 1 000 default, not capped at 5 000.
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let mut nodes = vec![make_node("hub", "hub", NodeKind::Function, "src/h.rs", 0)];
        let mut edges = Vec::new();
        for i in 0..1_200 {
            let id = format!("leaf{i}");
            nodes.push(make_node(&id, &id, NodeKind::Function, "src/l.rs", 1));
            edges.push(make_call_edge("hub", &id));
        }
        nodes.push(make_node(
            "island",
            "island",
            NodeKind::Function,
            "src/i.rs",
            2,
        ));
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();

        let defaulted = Path
            .invoke(&store, &json!({"from": "hub", "to": "island"}))
            .unwrap();
        assert_eq!(
            defaulted.content["node_bounded"], true,
            "1 200 leaves exceed the advertised default budget of 1 000"
        );

        let raised = Path
            .invoke(
                &store,
                &json!({"from": "hub", "to": "island", "max_nodes": 5_000}),
            )
            .unwrap();
        assert_eq!(
            raised.content["node_bounded"], false,
            "and do not exceed 5 000 — so the first assertion is about the DEFAULT, not \
             about the graph"
        );
    }

    /// The two reply constructors — `no_route` for pre-resolution branches and the terminal
    /// return for everything after — must emit the same key set, or an agent reading
    /// `depth_bounded` on an unusable-operand reply gets `null` where the documented shape
    /// promises `false`.
    #[test]
    fn every_path_reply_carries_the_same_key_set() {
        let store = fixture_store();
        let deep = path_chain_store(6, 0);
        let replies = [
            // found
            Path.invoke(&store, &json!({"from": "caller_fn", "to": "leaf_fn"})),
            // proven absence
            Path.invoke(&store, &json!({"from": "leaf_fn", "to": "caller_fn"})),
            // bounded absence
            Path.invoke(
                &deep,
                &json!({"from": "name_f0_", "to": "name_f6_", "depth": 2}),
            ),
            // unusable operand (pre-resolution branch)
            Path.invoke(&store, &json!({"from": "caller_fn", "to": ""})),
            // unresolvable value (post-resolution branch)
            Path.invoke(&store, &json!({"from": "caller_fn", "to": "nope"})),
        ];

        let mut expected: Option<Vec<String>> = None;
        for (i, r) in replies.into_iter().enumerate() {
            let content = r.unwrap().content;
            let mut keys: Vec<String> = content
                .as_object()
                .expect("content is an object")
                .keys()
                .cloned()
                .collect();
            keys.sort();
            match &expected {
                None => expected = Some(keys),
                Some(first) => assert_eq!(
                    &keys, first,
                    "reply {i} has a different key set; the two constructors have drifted"
                ),
            }
        }
        assert_eq!(
            expected.unwrap(),
            // (#358) `query`/`resolved`/`suggestions`/`suggestions_truncated`: the name-miss keys,
            // on every reply so a parser never meets a key set it has not seen. (#348)
            // `unresolved_on_frontier`: an int or null on every reply, additive.
            vec![
                "crossings".to_string(),
                "depth_bounded".to_string(),
                "found".to_string(),
                "hops".to_string(),
                "node_bounded".to_string(),
                "query".to_string(),
                "resolved".to_string(),
                "suggestions".to_string(),
                "suggestions_truncated".to_string(),
                "unresolved".to_string(),
                "unresolved_on_frontier".to_string(),
            ]
        );
    }

    /// R4: the budget governs what the agent receives — the content block PLUS the
    /// diagnostics block the MCP layer appends alongside it, not content alone.
    #[test]
    fn path_worst_case_response_stays_under_the_r4_budget() {
        let store = path_chain_store(16, 200);
        let res = Path
            .invoke(
                &store,
                &json!({
                    "from": "name_f0_".to_string() + &"x".repeat(192),
                    "to": "name_f16_".to_string() + &"x".repeat(191),
                    "depth": 16
                }),
            )
            .unwrap();
        assert_eq!(
            res.content["found"], true,
            "the fixture must actually route"
        );
        assert_eq!(res.content["hops"].as_array().unwrap().len(), 16);

        let content_len = serde_json::to_string(&res.content).unwrap().len();
        let diag_len = res.diagnostics.join("\n").len();
        let total = content_len + diag_len;
        // Measured 2026-09-30: content 23 423 + diagnostics 102 = 23 525, ~5.9% headroom.
        // The `max_depth <= 16` clamp is what keeps this bounded; there is no truncation
        // step, so if this ever exceeds the budget the clamp is the thing to revisit.
        assert!(
            total < 25_000,
            "R4 budget is measured over content + diagnostics: {content_len} + {diag_len} \
             = {total}, which must stay under 25000"
        );
    }

    /// Rendering a route must issue **zero** `get_node` calls: the endpoints come from the
    /// traversal that found the route, seeded into `edge_json`'s cache. Unseeded,
    /// `endpoint_json` falls through to the store once per endpoint — up to 17 queries on a
    /// 16-hop path, which the no-per-node-query rule forbids.
    ///
    /// This assertion belongs here and not at the `path_between` seam: that layer never
    /// denormalizes, so its own call counter cannot observe an unseeded cache.
    struct GetNodeCounter<'a> {
        inner: &'a MemStore,
        get_node_calls: std::cell::Cell<usize>,
    }

    impl GraphRead for GetNodeCounter<'_> {
        fn capabilities(&self) -> wicked_estate_core::StoreCapabilities {
            self.inner.capabilities()
        }
        fn get_node(&self, id: &SymbolId) -> Result<Option<Node>> {
            self.get_node_calls.set(self.get_node_calls.get() + 1);
            self.inner.get_node(id)
        }
        fn find_symbols(&self, q: &SymbolQuery) -> Result<Vec<Node>> {
            self.inner.find_symbols(q)
        }
        fn neighbors(&self, id: &SymbolId, d: Direction) -> Result<Vec<Edge>> {
            self.inner.neighbors(id, d)
        }
        fn traverse(
            &self,
            s: &SymbolId,
            spec: &wicked_estate_core::TraversalSpec,
        ) -> Result<wicked_estate_core::Subgraph> {
            self.inner.traverse(s, spec)
        }
        fn all_nodes(&self) -> Result<Vec<Node>> {
            self.inner.all_nodes()
        }
        fn all_edges(&self) -> Result<Vec<Edge>> {
            self.inner.all_edges()
        }
        fn unresolved_refs_for_name(
            &self,
            n: &str,
        ) -> Result<Vec<wicked_estate_core::UnresolvedRef>> {
            self.inner.unresolved_refs_for_name(n)
        }
        fn file_digest(&self, f: &str) -> Result<Option<String>> {
            self.inner.file_digest(f)
        }
        fn indexed_files(&self) -> Result<Vec<String>> {
            GraphRead::indexed_files(self.inner)
        }
        fn file_git_sha(&self, f: &str) -> Result<Option<String>> {
            self.inner.file_git_sha(f)
        }
        fn repo_info(&self) -> Result<Option<wicked_estate_core::RepoInfo>> {
            self.inner.repo_info()
        }
        fn edge_history(&self, f: &str) -> Result<Vec<wicked_estate_core::HistoricalEdge>> {
            self.inner.edge_history(f)
        }
        fn file_content(&self, f: &str) -> Result<Option<String>> {
            self.inner.file_content(f)
        }
        fn symbol_source(&self, n: &Node) -> Result<Option<String>> {
            self.inner.symbol_source(n)
        }
        fn changes_since(&self, c: u64) -> Result<Vec<wicked_estate_core::Change>> {
            self.inner.changes_since(c)
        }
        fn node_semantics(
            &self,
            s: &SymbolId,
        ) -> Result<Option<wicked_estate_core::NodeSemantics>> {
            self.inner.node_semantics(s)
        }
        fn find_by_requirement(&self, r: &str) -> Result<Vec<Node>> {
            self.inner.find_by_requirement(r)
        }
        fn annotations(&self, s: &SymbolId) -> Result<Vec<Annotation>> {
            self.inner.annotations(s)
        }
        fn annotations_by_type(&self, t: &str) -> Result<Vec<(SymbolId, Annotation)>> {
            self.inner.annotations_by_type(t)
        }
        fn annotations_stale_since(&self, c: i64) -> Result<Vec<(SymbolId, Annotation)>> {
            self.inner.annotations_stale_since(c)
        }
        fn symbol_epoch(&self, id: &SymbolId) -> Result<Option<u64>> {
            self.inner.symbol_epoch(id)
        }
        fn edge_supports(
            &self,
            source: &SymbolId,
            target: &SymbolId,
            kind: &wicked_estate_core::EdgeKind,
        ) -> Result<Vec<wicked_estate_core::EdgeSupport>> {
            self.inner.edge_supports(source, target, kind)
        }
        fn support_generation(
            &self,
            owner: &wicked_estate_core::SupportOwner,
        ) -> Result<Option<u64>> {
            self.inner.support_generation(owner)
        }
        fn support_owners(&self) -> Result<Vec<wicked_estate_core::SupportOwnerState>> {
            self.inner.support_owners()
        }
        fn stats(&self) -> Result<wicked_estate_core::GraphStats> {
            self.inner.stats()
        }
    }

    #[test]
    fn path_renders_a_16_hop_route_with_zero_get_node_calls() {
        let inner = path_chain_store(16, 0);
        let counting = GetNodeCounter {
            inner: &inner,
            get_node_calls: std::cell::Cell::new(0),
        };
        let res = Path
            .invoke(
                &counting,
                &json!({"from": "name_f0_", "to": "name_f16_", "depth": 16}),
            )
            .unwrap();
        assert_eq!(res.content["found"], true);
        assert_eq!(res.content["hops"].as_array().unwrap().len(), 16);
        // Exactly one `get_node` per OPERAND, spent by `resolve_operand`'s exact-id check (an id
        // wins over a same-spelled name, W8.5). Rendering adds none: the endpoints come from the
        // traversal, and an unseeded cache would cost one more query per endpoint (4, not 2).
        assert_eq!(
            counting.get_node_calls.get(),
            2,
            "endpoints come from the traversal; only operand resolution may call get_node"
        );
    }

    /// estate#348: a store that cannot count unresolved references by source (the trait default,
    /// which `GetNodeCounter` keeps) never yields a proven absence, and the key is present as null.
    #[test]
    fn path_unknown_unresolved_count_is_not_a_proven_absence() {
        let inner = path_chain_store(6, 0);
        let counting = GetNodeCounter {
            inner: &inner,
            get_node_calls: std::cell::Cell::new(0),
        };
        // Reverse direction over the chain: nothing to find and nothing cut off.
        let res = Path
            .invoke(
                &counting,
                &json!({"from": "name_f6_", "to": "name_f0_", "depth": 16}),
            )
            .unwrap();
        assert_eq!(res.content["found"], false);
        assert_eq!(res.content["depth_bounded"], false);
        assert_eq!(res.content["node_bounded"], false);
        assert!(res.content.get("unresolved_on_frontier").is_some());
        assert!(res.content["unresolved_on_frontier"].is_null());
        let diag = res.diagnostics.join("\n");
        assert!(!diag.contains("no route exists"), "{diag}");
        assert!(diag.contains("not a proven absence"), "{diag}");
    }

    // ── TraverseGraph ────────────────────────────────────────────────────────

    #[test]
    fn traverse_graph_dependencies() {
        let store = fixture_store();
        let tool = TraverseGraph;
        // Follow dependencies (forward): caller → middle → leaf
        let res = tool
            .invoke(
                &store,
                &json!({"symbol": "caller", "depth": 4, "direction": "dependencies"}),
            )
            .unwrap();

        let nodes = res.content["nodes"].as_array().unwrap();
        let names: Vec<&str> = nodes.iter().map(|n| n["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"middle_fn"), "middle reachable from caller");
        assert!(
            names.contains(&"leaf_fn"),
            "leaf reachable from caller via middle"
        );
    }

    #[test]
    fn traverse_graph_dependents_from_middle() {
        let store = fixture_store();
        let tool = TraverseGraph;
        let res = tool
            .invoke(
                &store,
                &json!({"symbol": "middle", "direction": "dependents", "depth": 4}),
            )
            .unwrap();

        let nodes = res.content["nodes"].as_array().unwrap();
        let names: Vec<&str> = nodes.iter().map(|n| n["name"].as_str().unwrap()).collect();
        assert!(
            names.contains(&"caller_fn"),
            "caller is a dependent of middle"
        );
    }

    #[test]
    fn traverse_graph_depths_recorded() {
        let store = fixture_store();
        let tool = TraverseGraph;
        let res = tool
            .invoke(
                &store,
                &json!({"symbol": "caller", "direction": "dependencies", "depth": 4}),
            )
            .unwrap();

        let depths = &res.content["depths"];
        // middle is at depth 1, leaf at depth 2
        assert_eq!(depths["middle"].as_u64().unwrap_or(99), 1);
        assert_eq!(depths["leaf"].as_u64().unwrap_or(99), 2);
    }

    #[test]
    fn traverse_graph_missing_symbol_returns_empty_not_error() {
        let store = fixture_store();
        let tool = TraverseGraph;
        let res = tool.invoke(&store, &json!({"symbol": "ghost"})).unwrap();

        let nodes = res.content["nodes"].as_array().unwrap();
        assert!(nodes.is_empty());
        assert!(!res.diagnostics.is_empty());
    }

    /// #361 fixture: `root` reaches `mid` and `leaf` over BOTH `calls` and `flows_to`, so a filter
    /// that fails open to all kinds shows up as a `calls` edge in a `flows_to` answer.
    fn mixed_kinds_fixture(store: &mut dyn wicked_estate_core::GraphStore) {
        use wicked_estate_core::{ResolutionTier, edge_tags};
        let e = |s: &str, t: &str, k: EdgeKind| {
            Edge::new(
                SymbolId(s.to_string()),
                SymbolId(t.to_string()),
                k,
                ResolutionTier::Parsed,
                "test-fixture",
            )
        };
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("root", "root_fn", NodeKind::Function, "src/root.rs", 1),
                make_node("mid", "mid_fn", NodeKind::Function, "src/mid.rs", 10),
                make_node("leaf", "leaf_fn", NodeKind::Function, "src/leaf.rs", 20),
                make_node(
                    "callee",
                    "callee_fn",
                    NodeKind::Function,
                    "src/callee.rs",
                    30,
                ),
            ])
            .unwrap();
        store
            .upsert_edges(&[
                e("root", "mid", EdgeKind::Calls),
                e("root", "callee", EdgeKind::Calls),
                e("root", "mid", edge_tags::other(edge_tags::FLOWS_TO)),
                e("mid", "leaf", edge_tags::other(edge_tags::FLOWS_TO)),
            ])
            .unwrap();
        store.commit_batch().unwrap();
    }

    /// #361 falsifier: `edge_kinds:["flows_to"]` follows ONLY `flows_to` edges, in every input
    /// form and on both the reference and the default store. Before the fix the bare tag was
    /// dropped, the list went empty, and the store walked every kind — `callee` and the `calls`
    /// edges came back as if they answered the question.
    #[test]
    fn traverse_graph_edge_kinds_filters_tag_kinds_and_never_widens() {
        let mut mem = MemStore::new();
        mixed_kinds_fixture(&mut mem);
        let mut sqlite = wicked_estate_store::SqliteStore::in_memory().unwrap();
        mixed_kinds_fixture(&mut sqlite);
        let stores: [(&str, &dyn GraphRead); 2] = [("mem", &mem), ("sqlite", &sqlite)];
        for (label, store) in stores {
            for form in [
                json!("flows_to"),
                json!("other:flows_to"),
                json!({"other": "flows_to"}),
            ] {
                let res = TraverseGraph
                    .invoke(
                        store,
                        &json!({"symbol": "root", "depth": 4, "edge_kinds": [form]}),
                    )
                    .unwrap();
                let edges = res.content["edges"].as_array().unwrap();
                assert_eq!(edges.len(), 2, "{label} {form}: {}", res.content);
                for edge in edges {
                    assert_eq!(edge["kind"], json!({"other": "flows_to"}), "{label} {form}");
                }
                let names: Vec<&str> = res.content["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|n| n["name"].as_str())
                    .collect();
                assert!(!names.contains(&"callee_fn"), "{label} {form}: {names:?}");
                assert_eq!(
                    res.content["edge_kinds"],
                    json!([{"other": "flows_to"}]),
                    "{label} {form}: the effective filter is echoed"
                );
            }

            // A tag no edge carries: an honest, labelled empty walk — never all kinds.
            let res = TraverseGraph
                .invoke(store, &json!({"symbol": "root", "edge_kinds": ["emits"]}))
                .unwrap();
            assert_eq!(res.content["edges"], json!([]), "{label}: {}", res.content);
            assert_eq!(res.content["edge_kinds"], json!([{"other": "emits"}]));

            // Absent and empty both mean every kind, and say so.
            for req in [
                json!({"symbol": "root"}),
                json!({"symbol": "root", "edge_kinds": []}),
            ] {
                let res = TraverseGraph.invoke(store, &req).unwrap();
                assert_eq!(res.content["edge_kinds"], json!([]), "{label}");
                assert_eq!(
                    res.content["edges"].as_array().unwrap().len(),
                    4,
                    "{label} {req}"
                );
            }

            // Refused, naming the entry: never dropped, never widened.
            for (bad, named) in [
                (json!(["Calls"]), "\"Calls\""),
                (json!(["flows_to", ""]), "\"\""),
                (json!([42]), "42"),
                (json!("flows_to"), "array"),
            ] {
                match TraverseGraph.invoke(store, &json!({"symbol": "root", "edge_kinds": bad})) {
                    Err(wicked_estate_core::Error::Invalid(msg)) => {
                        assert!(msg.contains(named), "{label} {bad}: {msg}")
                    }
                    other => panic!("{label} {bad} must be Error::Invalid, got {other:?}"),
                }
            }
        }
    }

    /// estate#768: a kind that is not built in and matched no edge is named, alone or beside kinds
    /// that matched; a tag that matched, a built-in that did not, and a missed start are not.
    #[test]
    fn traverse_graph_names_a_requested_tag_that_matched_no_edge_768() {
        let mut store = MemStore::new();
        mixed_kinds_fixture(&mut store);
        let notes = |symbol: &str, kinds: Value| -> (usize, Vec<String>) {
            let res = TraverseGraph
                .invoke(&store, &json!({"symbol": symbol, "edge_kinds": kinds}))
                .unwrap();
            let notes = res
                .diagnostics
                .into_iter()
                .filter(|d| d.contains("reached no edge of kind"))
                .collect();
            (res.content["edges"].as_array().unwrap().len(), notes)
        };
        for (kinds, edges) in [(json!(["call"]), 0), (json!(["calls", "call"]), 2)] {
            let (found, notes) = notes("root", kinds);
            assert_eq!(found, edges, "the result is unchanged");
            assert_eq!(notes.len(), 1, "{notes:?}");
            assert!(notes[0].contains("'call'"), "{notes:?}");
            assert!(notes[0].contains("calls"), "lists the built-ins: {notes:?}");
        }
        for (symbol, kinds) in [
            ("root", json!(["flows_to"])),
            ("root", json!(["imports"])),
            ("root", json!([])),
            ("no_such_symbol", json!(["call"])),
        ] {
            assert_eq!(notes(symbol, kinds).1, Vec::<String>::new(), "{symbol}");
        }
    }

    /// A request above a ceiling is clamped by the tool AND says so — the effective value in
    /// `searched_depth`, the clamp itself in a diagnostic. A silent clamp reads as "searched
    /// everything you asked for" (wicked-estate#190).
    #[test]
    fn traverse_graph_reports_clamp_above_ceiling() {
        let store = fixture_store();
        let res = TraverseGraph
            .invoke(
                &store,
                &json!({"symbol": "caller", "depth": 99, "max_nodes": 5000}),
            )
            .unwrap();
        assert_eq!(res.content["searched_depth"], json!(TRAVERSE_DEPTH_CEILING));
        let clamps: Vec<&String> = res
            .diagnostics
            .iter()
            .filter(|d| d.starts_with("CLAMPED:"))
            .collect();
        assert_eq!(clamps.len(), 2, "depth and max_nodes clamps: {clamps:?}");
        assert!(clamps[0].contains("depth=99") && clamps[0].contains("depth=16"));
        assert!(clamps[1].contains("max_nodes=5000") && clamps[1].contains("max_nodes=1000"));

        // At or under the ceiling nothing is clamped, so nothing is reported.
        let res = TraverseGraph
            .invoke(
                &store,
                &json!({"symbol": "caller", "depth": 16, "max_nodes": 1000}),
            )
            .unwrap();
        assert!(
            !res.diagnostics.iter().any(|d| d.starts_with("CLAMPED:")),
            "{:?}",
            res.diagnostics
        );
    }

    /// The clamp report is a property of every clamping tool, not of TraverseGraph alone
    /// (AGENTS.md §11). SemanticSearch needs an embedder + vector store, so it is covered by
    /// the same one-line `clamp_note` call rather than this table.
    #[test]
    fn sibling_tools_report_clamps_above_their_ceilings() {
        let store = fixture_store();
        let cases: [(&dyn RetrievalTool, Value, &str); 8] = [
            (
                &SearchEntity,
                json!({"name": "caller", "limit": 101}),
                "limit=101",
            ),
            (
                &Path,
                json!({"from": "caller", "to": "leaf", "depth": 17}),
                "depth=17",
            ),
            (
                &Path,
                json!({"from": "caller", "to": "leaf", "max_nodes": 5001}),
                "max_nodes=5001",
            ),
            (
                &BlastRadius,
                json!({"symbol": "leaf", "depth": 25}),
                "depth=25",
            ),
            (&RankHotspots, json!({"limit": 201}), "limit=201"),
            (&Communities, json!({"limit": 201}), "limit=201"),
            (&RulesRecall, json!({"limit": 501}), "limit=501"),
            (
                &ContextPack,
                json!({"seeds": ["caller"], "token_budget": MAX_TOKEN_BUDGET + 1}),
                "token_budget=",
            ),
        ];
        for (tool, req, asked) in cases {
            let res = tool.invoke(&store, &req).unwrap();
            assert!(
                res.diagnostics
                    .iter()
                    .any(|d| d.starts_with("CLAMPED:") && d.contains(asked)),
                "{} did not report clamping {asked}: {:?}",
                tool.name(),
                res.diagnostics
            );
        }
    }

    // ── BlastRadius ───────────────────────────────────────────────────────────

    #[test]
    fn blast_radius_of_leaf_includes_callers() {
        let store = fixture_store();
        let tool = BlastRadius;
        let res = tool
            .invoke(&store, &json!({"symbol": "leaf", "depth": 8}))
            .unwrap();

        let deps = res.content["dependents"].as_array().unwrap();
        let names: Vec<&str> = deps.iter().map(|d| d["name"].as_str().unwrap()).collect();

        // Both middle (direct) and caller (transitive) call leaf.
        assert!(names.contains(&"middle_fn"), "middle calls leaf directly");
        assert!(
            names.contains(&"caller_fn"),
            "caller transitively reaches leaf"
        );

        // Leaf itself should NOT appear in its own blast radius.
        assert!(
            !names.contains(&"leaf_fn"),
            "start symbol excluded from blast radius"
        );

        // Total matches.
        assert_eq!(res.content["total"].as_u64().unwrap(), 2);

        // Coverage fields are always present.
        assert!(
            res.content.get("unresolved_callers").is_some(),
            "unresolved_callers field present"
        );
        assert!(
            res.content.get("confidence").is_some(),
            "confidence field present"
        );
    }

    #[test]
    fn blast_radius_leaf_fn_depth_field() {
        let store = fixture_store();
        let tool = BlastRadius;
        let res = tool.invoke(&store, &json!({"symbol": "leaf"})).unwrap();

        let deps = res.content["dependents"].as_array().unwrap();
        let middle = deps
            .iter()
            .find(|d| d["name"].as_str().unwrap() == "middle_fn")
            .unwrap();
        assert_eq!(middle["depth"].as_u64().unwrap(), 1);
    }

    #[test]
    fn blast_radius_of_top_level_caller_is_empty() {
        let store = fixture_store();
        let tool = BlastRadius;
        let res = tool.invoke(&store, &json!({"symbol": "caller"})).unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap(), 0);
        assert!(
            res.diagnostics.iter().any(|d| d.contains("no dependents")),
            "diagnostic expected for empty blast radius"
        );
        // Coverage note emitted even when there are zero dependents.
        assert!(
            res.diagnostics.iter().any(|d| d.contains("coverage:")),
            "coverage diagnostic always emitted"
        );
    }

    /// The 20-file import-only chain (`m01` imports `m00`, `m02` imports `m01`, …; `m00`
    /// contains `targetFn`). The all-kinds walk from `targetFn` leaves the depth horizon through
    /// File→File `Imports` edges, but every node it would add is an import-transit File that the
    /// blast-radius projection drops. The depth flag must describe the returned rows: a deeper
    /// walk returns the same set, so nothing was cut. (On a 905-file TypeScript repo, 426 of 434
    /// flags were this false alarm.)
    fn import_chain_store(files: usize) -> MemStore {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let mut nodes = vec![make_node(
            "targetFn",
            "targetFn",
            NodeKind::Function,
            "m00.ts",
            1,
        )];
        let mut edges = Vec::new();
        for i in 0..files {
            let file = format!("m{i:02}.ts");
            nodes.push(make_node(&file, &file, NodeKind::File, &file, 0));
            if i == 0 {
                edges.push(Edge::new(
                    SymbolId(file.clone()),
                    SymbolId("targetFn".into()),
                    EdgeKind::Contains,
                    ResolutionTier::Parsed,
                    "test-fixture",
                ));
            } else {
                edges.push(Edge::new(
                    SymbolId(file.clone()),
                    SymbolId(format!("m{:02}.ts", i - 1)),
                    EdgeKind::Imports,
                    ResolutionTier::Parsed,
                    "test-fixture",
                ));
            }
        }
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();
        store
    }

    #[test]
    fn blast_radius_diamond_rows_carry_all_predecessor_edges() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let nodes: Vec<Node> = ["t", "a", "b", "c"]
            .iter()
            .map(|id| make_node(id, id, NodeKind::Function, "diamond.rs", 0))
            .collect();
        store.upsert_nodes(&nodes).unwrap();
        store
            .upsert_edges(&[
                make_call_edge("a", "t"),
                make_call_edge("b", "t"),
                make_call_edge("c", "a"),
                make_call_edge("c", "b"),
            ])
            .unwrap();
        store.commit_batch().unwrap();
        let r = BlastRadius.invoke(&store, &json!({"symbol": "t"})).unwrap();
        let rows = r.content["dependents"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        for id in ["a", "b", "c"] {
            let row = rows.iter().find(|row| row["symbol"] == id).unwrap();
            let expected = if id == "c" {
                json!([{"id": "a", "kind": "calls"}, {"id": "b", "kind": "calls"}])
            } else {
                json!([{"id": "t", "kind": "calls"}])
            };
            assert_eq!(row["via"], expected, "{row}");
            assert_eq!(row["via_omitted"], 0, "{row}");
        }
    }

    /// X1 review K1: the MCP answer carries the crossing a walk traversed and names it on the
    /// dependent reached through it (the union of walks used to keep only nodes, so this was
    /// always empty).
    #[test]
    fn blast_radius_mcp_reports_crossings_and_via_crossing() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node(
                    "crew/index.d.ts",
                    "index.d.ts",
                    NodeKind::File,
                    "crew/index.d.ts",
                    0,
                ),
                make_node("studio/a.ts", "a.ts", NodeKind::File, "studio/a.ts", 0),
                make_node("studio/b.ts", "b.ts", NodeKind::File, "studio/b.ts", 0),
            ])
            .unwrap();
        let mut link = Edge::new(
            SymbolId("studio/a.ts".into()),
            SymbolId("crew/index.d.ts".into()),
            EdgeKind::Imports,
            ResolutionTier::ImportMap,
            wicked_estate_core::crossing::LINK_RESOLVED_BY,
        );
        link.metadata
            .insert("link.consumer_label".into(), "studio".into());
        link.metadata
            .insert("link.provider_label".into(), "crew".into());
        link.metadata
            .insert("link.identity".into(), "registry-source".into());
        let plain = Edge::new(
            SymbolId("studio/b.ts".into()),
            SymbolId("studio/a.ts".into()),
            EdgeKind::Imports,
            ResolutionTier::Parsed,
            "test-fixture",
        );
        store.upsert_edges(&[link, plain]).unwrap();
        store.commit_batch().unwrap();
        let r = BlastRadius
            .invoke(&store, &json!({"symbol": "crew/index.d.ts"}))
            .unwrap();
        let cs = r.content["crossings"].as_array().unwrap();
        assert_eq!(cs.len(), 1, "{}", r.content);
        assert_eq!(cs[0]["evidence"]["identity"], json!("registry-source"));
        assert_eq!(r.content["crossings_total"], json!(1));
        let id = cs[0]["id"].clone();
        let rows = r.content["dependents"].as_array().unwrap();
        for f in ["studio/a.ts", "studio/b.ts"] {
            let row = rows
                .iter()
                .find(|x| x["id"] == json!(f) || x["symbol"] == json!(f))
                .unwrap_or_else(|| panic!("{f} missing: {}", r.content));
            assert_eq!(row["via_crossing"], id, "{f}: {row}");
        }
    }

    #[test]
    fn blast_radius_depth_flag_ignores_import_transit_files() {
        let store = import_chain_store(20);
        let shallow = BlastRadius
            .invoke(&store, &json!({"symbol": "targetFn", "depth": 5}))
            .unwrap();
        let deep = BlastRadius
            .invoke(&store, &json!({"symbol": "targetFn", "depth": 24}))
            .unwrap();
        assert_eq!(
            shallow.content["dependents"], deep.content["dependents"],
            "fixture premise: the deeper walk returns the identical set"
        );
        assert_eq!(
            shallow.content["total"],
            json!(1),
            "only m00.ts: {shallow:?}"
        );
        assert_eq!(
            shallow.content["depth_horizon_reached"],
            json!(false),
            "an import-transit-only horizon is not a cut: {shallow:?}"
        );
        assert_eq!(shallow.content["truncated"], json!(false));
    }

    /// No false "complete": an import-transit File past the horizon is followed, not ignored.
    /// `m00.ts` contains `targetFn`, `m01.ts` imports `m00.ts`, and a function `g` points at
    /// `m01.ts` with a non-`Imports` edge. At depth 1 the walk stops at `m00.ts`; a deeper walk
    /// reaches `m01.ts` (dropped) and then `g` (kept). The cut must stay reported.
    #[test]
    fn blast_radius_depth_flag_follows_import_transit_to_a_kept_dependent() {
        let mut store = import_chain_store(2);
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[make_node("g", "g", NodeKind::Function, "z.ts", 1)])
            .unwrap();
        store
            .upsert_edges(&[make_call_edge("g", "m01.ts")])
            .unwrap();
        store.commit_batch().unwrap();
        let shallow = BlastRadius
            .invoke(&store, &json!({"symbol": "targetFn", "depth": 1}))
            .unwrap();
        let deep = BlastRadius
            .invoke(&store, &json!({"symbol": "targetFn", "depth": 8}))
            .unwrap();
        let names = |r: &RetrievalResult| -> Vec<String> {
            r.content["dependents"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert!(
            names(&deep).contains(&"g".to_string()),
            "fixture premise: the deeper walk keeps g: {:?}",
            names(&deep)
        );
        assert!(!names(&shallow).contains(&"g".to_string()));
        assert_eq!(
            shallow.content["depth_horizon_reached"],
            json!(true),
            "g lies past the horizon behind an import-transit File: {shallow:?}"
        );
    }

    /// A File past the horizon that IMPORTS one frontier node and CALLS another is a kept row
    /// (it is the source of a non-`Imports` edge). Seeing its import edge first must not hide
    /// the call edge. Frontier at depth 1: `a_file.ts` (contains the start) and `b_fn` (calls
    /// the start). `f.ts` imports `a_file.ts` and has a file-scope call to `b_fn`.
    #[test]
    fn blast_radius_depth_flag_keeps_a_file_that_imports_one_frontier_node_and_calls_another() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("start", "start", NodeKind::Function, "a_file.ts", 1),
                make_node("a_file.ts", "a_file.ts", NodeKind::File, "a_file.ts", 0),
                make_node("b_fn", "b_fn", NodeKind::Function, "b.ts", 1),
                make_node("f.ts", "f.ts", NodeKind::File, "f.ts", 0),
            ])
            .unwrap();
        let edge = |s: &str, t: &str, k: EdgeKind| {
            Edge::new(
                SymbolId(s.into()),
                SymbolId(t.into()),
                k,
                ResolutionTier::Parsed,
                "test-fixture",
            )
        };
        store
            .upsert_edges(&[
                edge("a_file.ts", "start", EdgeKind::Contains),
                edge("b_fn", "start", EdgeKind::Calls),
                edge("f.ts", "a_file.ts", EdgeKind::Imports),
                edge("f.ts", "b_fn", EdgeKind::Calls),
            ])
            .unwrap();
        store.commit_batch().unwrap();
        let deep = BlastRadius
            .invoke(&store, &json!({"symbol": "start", "depth": 8}))
            .unwrap();
        assert!(
            deep.content["dependents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["symbol"] == json!("f.ts")),
            "fixture premise: the deeper walk keeps f.ts: {deep:?}"
        );
        let shallow = BlastRadius
            .invoke(&store, &json!({"symbol": "start", "depth": 1}))
            .unwrap();
        assert_eq!(
            shallow.content["depth_horizon_reached"],
            json!(true),
            "f.ts lies past the horizon and is kept: {shallow:?}"
        );
    }

    /// A File the shallow walk reached only through an import (so the projection drops it) and
    /// that also calls a FRONTIER node becomes a row once a deeper walk expands that node. At
    /// depth 2: `c` calls the start (depth 1); `a.ts` imports `c` and `x` calls `c` (both depth
    /// 2, the frontier); `a.ts` calls `x`; `b.ts` imports `x` and leads nowhere. The edge
    /// `a.ts -> x` is behind the horizon, so the cut must stay reported.
    #[test]
    fn blast_radius_depth_flag_keeps_a_dropped_file_that_calls_a_frontier_node() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("start", "start", NodeKind::Function, "s.ts", 1),
                make_node("c", "c", NodeKind::Function, "c.ts", 1),
                make_node("x", "x", NodeKind::Function, "x.ts", 1),
                make_node("a.ts", "a.ts", NodeKind::File, "a.ts", 0),
                make_node("b.ts", "b.ts", NodeKind::File, "b.ts", 0),
            ])
            .unwrap();
        let edge = |s: &str, t: &str, k: EdgeKind| {
            Edge::new(
                SymbolId(s.into()),
                SymbolId(t.into()),
                k,
                ResolutionTier::Parsed,
                "test-fixture",
            )
        };
        store
            .upsert_edges(&[
                edge("c", "start", EdgeKind::Calls),
                edge("a.ts", "c", EdgeKind::Imports),
                edge("x", "c", EdgeKind::Calls),
                edge("a.ts", "x", EdgeKind::Calls),
                edge("b.ts", "x", EdgeKind::Imports),
            ])
            .unwrap();
        store.commit_batch().unwrap();
        let has_a = |r: &RetrievalResult| {
            r.content["dependents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["symbol"] == json!("a.ts"))
        };
        let deep = BlastRadius
            .invoke(&store, &json!({"symbol": "start", "depth": 8}))
            .unwrap();
        let shallow = BlastRadius
            .invoke(&store, &json!({"symbol": "start", "depth": 2}))
            .unwrap();
        assert!(
            has_a(&deep),
            "fixture premise: the deeper walk keeps a.ts: {deep:?}"
        );
        if has_a(&shallow) {
            // A backend that collects edges between two frontier-depth nodes already returns
            // a.ts; then nothing is missing and either flag value is honest.
            return;
        }
        assert_eq!(
            shallow.content["depth_horizon_reached"],
            json!(true),
            "a.ts becomes a row past the horizon: {shallow:?}"
        );
    }

    /// Depth 0 stops at the start itself, which `depths` does not record, so there is no
    /// frontier to re-check: the store's cut must be reported as it is.
    #[test]
    fn blast_radius_depth_zero_keeps_the_cut() {
        let store = fixture_store();
        let res = BlastRadius
            .invoke(&store, &json!({"symbol": "leaf", "depth": 0}))
            .unwrap();
        assert_eq!(res.content["total"], json!(0));
        assert_eq!(res.content["depth_horizon_reached"], json!(true), "{res:?}");
    }

    /// The control: a real call chain past the horizon is still reported as cut.
    #[test]
    fn blast_radius_depth_flag_still_reports_a_real_call_chain_cut() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let nodes: Vec<Node> = (0..10)
            .map(|i| {
                make_node(
                    &format!("f{i}"),
                    &format!("f{i}"),
                    NodeKind::Function,
                    "a.rs",
                    i,
                )
            })
            .collect();
        let edges: Vec<Edge> = (1..10)
            .map(|i| make_call_edge(&format!("f{i}"), &format!("f{}", i - 1)))
            .collect();
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();
        let res = BlastRadius
            .invoke(&store, &json!({"symbol": "f0", "depth": 3}))
            .unwrap();
        assert_eq!(res.content["total"], json!(3));
        assert_eq!(res.content["depth_horizon_reached"], json!(true), "{res:?}");
        assert_eq!(res.content["truncated"], json!(true));
    }

    #[test]
    fn blast_radius_missing_field() {
        let store = fixture_store();
        let tool = BlastRadius;
        let res = tool.invoke(&store, &json!({})).unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap_or(0), 0);
        assert!(!res.diagnostics.is_empty());
    }

    #[test]
    fn blast_radius_reports_unresolved_callers_and_coverage_diagnostic() {
        use wicked_estate_core::{EdgeKind, Location, Span, UnresolvedRef};

        // Build: resolved call chain AND an unresolved ref to the same target name.
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node(
                    "target",
                    "target_fn",
                    NodeKind::Function,
                    "src/target.rs",
                    1,
                ),
                make_node(
                    "known_caller",
                    "known_caller_fn",
                    NodeKind::Function,
                    "src/a.rs",
                    5,
                ),
            ])
            .unwrap();
        // Resolved edge: known_caller → target
        store
            .upsert_edges(&[make_call_edge("known_caller", "target")])
            .unwrap();
        // Unresolved ref: something called "target_fn" from a site that the resolver could not bind.
        let unresolved = UnresolvedRef::new(
            SymbolId("mystery_caller".to_string()),
            "target_fn",
            EdgeKind::Calls,
            Location::new("src/mystery.rs", Span::ZERO),
        );
        store.upsert_unresolved_refs(&[unresolved]).unwrap();
        store.commit_batch().unwrap();

        let tool = BlastRadius;
        let res = tool.invoke(&store, &json!({"symbol": "target"})).unwrap();

        // Resolved callers appear in dependents.
        let deps = res.content["dependents"].as_array().unwrap();
        let names: Vec<&str> = deps.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert!(
            names.contains(&"known_caller_fn"),
            "resolved caller in dependents"
        );

        // unresolved_callers >= 1 (the mystery ref).
        let unresolved_callers = res.content["unresolved_callers"].as_u64().unwrap();
        assert!(
            unresolved_callers >= 1,
            "at least one unresolved caller reported"
        );

        // Coverage diagnostic is present.
        assert!(
            res.diagnostics.iter().any(|d| d.contains("coverage:")),
            "coverage diagnostic emitted"
        );

        // The diagnostic names the symbol and mentions unresolved callers.
        let cov_diag = res
            .diagnostics
            .iter()
            .find(|d| d.contains("coverage:"))
            .unwrap();
        assert!(
            cov_diag.contains("target_fn"),
            "coverage note names the symbol"
        );
        assert!(
            cov_diag.contains("unresolved"),
            "coverage note mentions unresolved"
        );

        // Confidence stats are present and non-null (there is at least one edge).
        let conf = &res.content["confidence"];
        assert!(conf["edge_count"].as_u64().unwrap() >= 1, "edge count >= 1");
        assert!(conf["min"].as_f64().is_some(), "min confidence populated");
        assert!(conf["avg"].as_f64().is_some(), "avg confidence populated");
    }

    #[test]
    fn blast_radius_coverage_note_present_when_zero_unresolved() {
        // Even with no unresolved refs, a coverage note must be emitted.
        let store = fixture_store();
        let tool = BlastRadius;
        let res = tool.invoke(&store, &json!({"symbol": "leaf"})).unwrap();

        assert!(
            res.diagnostics.iter().any(|d| d.contains("coverage:")),
            "coverage diagnostic emitted even when unresolved_callers == 0"
        );
        assert_eq!(
            res.content["unresolved_callers"].as_u64().unwrap(),
            0,
            "zero unresolved callers for a well-known fixture"
        );
    }

    // ── Lineage ───────────────────────────────────────────────────────────────

    /// Build a chain with imports too: `root` calls `mid`, `mid` imports `leaf`.
    fn lineage_fixture() -> MemStore {
        use wicked_estate_core::ResolutionTier;
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("root", "root_fn", NodeKind::Function, "src/root.rs", 1),
                make_node("mid", "mid_fn", NodeKind::Function, "src/mid.rs", 10),
                make_node("leaf", "leaf_fn", NodeKind::Function, "src/leaf.rs", 20),
            ])
            .unwrap();
        // root --calls--> mid --imports--> leaf
        let call_edge = Edge::new(
            SymbolId("root".to_string()),
            SymbolId("mid".to_string()),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test-fixture",
        );
        let import_edge = Edge::new(
            SymbolId("mid".to_string()),
            SymbolId("leaf".to_string()),
            EdgeKind::Imports,
            ResolutionTier::Parsed,
            "test-fixture",
        );
        store.upsert_edges(&[call_edge, import_edge]).unwrap();
        store.commit_batch().unwrap();
        store
    }

    #[test]
    fn lineage_of_root_includes_mid_and_leaf() {
        let store = lineage_fixture();
        let tool = Lineage;
        let res = tool
            .invoke(&store, &json!({"symbol": "root", "depth": 8}))
            .unwrap();

        let deps = res.content["dependencies"].as_array().unwrap();
        let names: Vec<&str> = deps.iter().map(|d| d["name"].as_str().unwrap()).collect();

        assert!(
            names.contains(&"mid_fn"),
            "direct call target must be in lineage"
        );
        assert!(
            names.contains(&"leaf_fn"),
            "transitive import target must be in lineage"
        );
        // Root itself must NOT appear.
        assert!(
            !names.contains(&"root_fn"),
            "start symbol excluded from lineage"
        );
        assert_eq!(res.content["total"].as_u64().unwrap(), 2);
    }

    #[test]
    fn lineage_depth_field_is_accurate() {
        let store = lineage_fixture();
        let tool = Lineage;
        let res = tool.invoke(&store, &json!({"symbol": "root"})).unwrap();

        let deps = res.content["dependencies"].as_array().unwrap();
        let mid = deps
            .iter()
            .find(|d| d["name"].as_str().unwrap() == "mid_fn")
            .unwrap();
        let leaf = deps
            .iter()
            .find(|d| d["name"].as_str().unwrap() == "leaf_fn")
            .unwrap();
        assert_eq!(mid["depth"].as_u64().unwrap(), 1, "mid is at depth 1");
        assert_eq!(leaf["depth"].as_u64().unwrap(), 2, "leaf is at depth 2");
    }

    #[test]
    fn lineage_of_leaf_is_empty() {
        let store = lineage_fixture();
        let tool = Lineage;
        let res = tool.invoke(&store, &json!({"symbol": "leaf"})).unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap(), 0);
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.contains("no dependencies")),
            "diagnostic expected for leaf with no dependencies"
        );
    }

    #[test]
    fn lineage_missing_symbol_returns_empty_not_error() {
        let store = lineage_fixture();
        let tool = Lineage;
        let res = tool
            .invoke(&store, &json!({"symbol": "ghost_xyz"}))
            .unwrap();

        // R1: must be Ok, never Err. A symbol the graph does not hold is a labelled NAME MISS
        // (#358), not a leaf with "no dependencies".
        assert_eq!(res.content["total"].as_u64().unwrap(), 0);
        assert_eq!(res.content["resolved"], json!(false), "{}", res.content);
        assert_eq!(res.content["query"], json!("ghost_xyz"), "{}", res.content);
        assert!(
            res.diagnostics.iter().any(|d| d.starts_with("NAME-MISS:")),
            "a NAME-MISS diagnostic must be present for a missing symbol: {:?}",
            res.diagnostics
        );
        assert!(
            !res.diagnostics
                .iter()
                .any(|d| d.contains("no dependencies")),
            "a miss must not read as a leaf: {:?}",
            res.diagnostics
        );
    }

    #[test]
    fn lineage_missing_field_returns_diagnostic() {
        let store = lineage_fixture();
        let tool = Lineage;
        let res = tool.invoke(&store, &json!({})).unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap_or(0), 0);
        assert!(
            res.diagnostics.iter().any(|d| d.contains("Lineage")),
            "diagnostic must name the tool"
        );
    }

    /// #211: a `relation` that is not `flows_to` is `Error::Invalid`, never a silent fall-back to
    /// dependency lineage — the near-miss typo is the whole point.
    #[test]
    fn lineage_rejects_an_unsupported_relation_with_error_invalid() {
        let store = lineage_fixture();
        for bad in [
            json!("flow_to"),
            json!("flows-to"),
            json!("FLOWS_TO"),
            json!("dependency"),
            json!("calls"),
            json!(123),
            json!(true),
            json!({"relation": "flows_to"}),
        ] {
            let err = match Lineage.invoke(&store, &json!({"symbol": "root", "relation": bad})) {
                Err(e) => e,
                Ok(res) => panic!("relation {bad} must be refused, got {}", res.content),
            };
            assert!(
                matches!(err, wicked_estate_core::Error::Invalid(_)),
                "{bad}: {err:?}"
            );
            let msg = err.to_string();
            let shown = bad.as_str().map_or_else(|| bad.to_string(), str::to_string);
            assert!(
                msg.contains(&shown) && msg.contains("flows_to"),
                "the error names the bad value and the supported one: {msg}"
            );
        }
        // An empty string and JSON null are "not set", like an absent key.
        for unset in [json!(""), json!(null)] {
            let res = Lineage
                .invoke(&store, &json!({"symbol": "root", "relation": unset}))
                .unwrap();
            assert_eq!(res.content["relation"], json!("dependency"), "{unset}");
        }
    }

    /// #211: every reply echoes the EFFECTIVE relation, so an older server (no key) and an
    /// ignored argument (mismatch) are both visible on the wire.
    #[test]
    fn lineage_echoes_the_effective_relation() {
        let store = lineage_fixture();
        let dep = Lineage.invoke(&store, &json!({"symbol": "root"})).unwrap();
        assert_eq!(
            dep.content["relation"],
            json!("dependency"),
            "{}",
            dep.content
        );
        assert!(dep.content.get("flows").is_none());
        let flow = Lineage
            .invoke(&store, &json!({"symbol": "root", "relation": "flows_to"}))
            .unwrap();
        assert_eq!(
            flow.content["relation"],
            json!("flows_to"),
            "{}",
            flow.content
        );
        assert!(flow.content["flows"].is_array(), "{}", flow.content);
    }

    /// #227: the missing-`symbol` replies of TraverseGraph, BlastRadius and Lineage carry the #190
    /// cause keys like every other reply — all false, `searched_depth` = the effective default —
    /// so a reader of the documented shape never meets `null` on that path.
    #[test]
    fn missing_symbol_replies_carry_the_cause_keys() {
        let store = lineage_fixture();
        let cases: Vec<(&str, RetrievalResult, u64)> = vec![
            (
                "TraverseGraph",
                TraverseGraph.invoke(&store, &json!({})).unwrap(),
                4,
            ),
            (
                "BlastRadius",
                BlastRadius.invoke(&store, &json!({})).unwrap(),
                8,
            ),
            // #279: Lineage defaults to its depth ceiling, so its default answer is not cut at a
            // horizon the caller never chose.
            ("Lineage", Lineage.invoke(&store, &json!({})).unwrap(), 24),
        ];
        for (tool, res, default_depth) in cases {
            let c = &res.content;
            assert_eq!(c["depth_horizon_reached"], json!(false), "{tool}: {c}");
            assert_eq!(c["node_cap_reached"], json!(false), "{tool}: {c}");
            assert_eq!(c["searched_depth"], json!(default_depth), "{tool}: {c}");
            assert_eq!(c["truncated"], json!(false), "{tool}: {c}");
        }
        // A caller-supplied depth is the effective one, clamped.
        let deep = Lineage.invoke(&store, &json!({"depth": 3})).unwrap();
        assert_eq!(deep.content["searched_depth"], json!(3));
        assert_eq!(deep.content["relation"], json!("dependency"));
    }

    #[test]
    fn lineage_staleness_note_always_present() {
        let store = lineage_fixture();
        let tool = Lineage;
        let res = tool.invoke(&store, &json!({"symbol": "root"})).unwrap();
        assert!(
            res.diagnostics.iter().any(|d| d.contains("STALENESS")),
            "R5 staleness note must always be present"
        );
    }

    #[test]
    fn lineage_confidence_fields_populated() {
        let store = lineage_fixture();
        let tool = Lineage;
        let res = tool.invoke(&store, &json!({"symbol": "root"})).unwrap();

        let conf = &res.content["confidence"];
        assert!(
            conf["edge_count"].as_u64().unwrap() >= 1,
            "at least one edge in lineage"
        );
        assert!(conf["min"].as_f64().is_some(), "min confidence populated");
        assert!(conf["avg"].as_f64().is_some(), "avg confidence populated");
    }

    #[test]
    fn lineage_flows_to_walks_from_producer_to_consumer_without_changing_default() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("producer", "route_id", NodeKind::Variable, "fixture.ts", 1),
                make_node("consumer", "customer_id", NodeKind::Field, "fixture.ts", 2),
            ])
            .unwrap();
        store
            .upsert_edges(&[Edge::new(
                SymbolId("consumer".to_string()),
                SymbolId("producer".to_string()),
                edge_tags::other(edge_tags::FLOWS_TO),
                ResolutionTier::Parsed,
                "test-fixture",
            )])
            .unwrap();
        store.commit_batch().unwrap();

        let semantic = Lineage
            .invoke(
                &store,
                &json!({"symbol": "producer", "depth": 8, "relation": "flows_to"}),
            )
            .unwrap();
        let semantic_names: Vec<_> = semantic.content["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["name"].as_str().unwrap())
            .collect();
        assert_eq!(semantic_names, vec!["customer_id"]);
        assert_eq!(
            semantic.content["confidence"]["edge_count"].as_u64(),
            Some(1)
        );

        let default = Lineage
            .invoke(&store, &json!({"symbol": "producer", "depth": 8}))
            .unwrap();
        assert_eq!(default.content["total"].as_u64(), Some(0));
    }

    /// #222 (0.18.0) published `depth_horizon_reached`, `node_cap_reached` and `searched_depth`
    /// on Lineage. The flows_to rework rebuilt Lineage's content object; pin the three keys in
    /// BOTH modes so a rebuild cannot silently drop them again (no test caught it before).
    #[test]
    fn lineage_carries_horizon_keys_in_default_and_flows_to_modes() {
        let store = flow_fan_out_store(1);
        for args in [
            json!({"symbol": "producer", "depth": 8}),
            json!({"symbol": "producer", "depth": 8, "relation": "flows_to"}),
        ] {
            let res = Lineage.invoke(&store, &args).unwrap();
            assert_eq!(
                res.content["searched_depth"],
                json!(8),
                "searched_depth missing or wrong for {args}: {}",
                res.content
            );
            assert_eq!(
                res.content["depth_horizon_reached"],
                json!(false),
                "depth_horizon_reached missing for {args}: {}",
                res.content
            );
            assert_eq!(
                res.content["node_cap_reached"],
                json!(false),
                "node_cap_reached missing for {args}: {}",
                res.content
            );
        }
    }

    /// `producer` flows into `n` wide-named consumers (stored `consumer → producer`, the engine
    /// invariant), each a Variable so both arrays carry one row per consumer.
    fn flow_fan_out_store(n: usize) -> MemStore {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let mut nodes: Vec<Node> = (0..n).map(wide_node).collect();
        nodes.push(make_node(
            "producer",
            "route_id",
            NodeKind::Variable,
            "fixture.ts",
            1,
        ));
        store.upsert_nodes(&nodes).unwrap();
        let edges: Vec<Edge> = (0..n)
            .map(|i| {
                Edge::new(
                    SymbolId(wide_id(i)),
                    SymbolId("producer".to_string()),
                    edge_tags::other(edge_tags::FLOWS_TO),
                    ResolutionTier::Parsed,
                    "test-fixture",
                )
            })
            .collect();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();
        store
    }

    /// R4 holds for the WHOLE `flows_to` payload, and a dropped `flows` row is reported in
    /// `truncated`. Before the fix, `flows` had its own ~12.5K budget on top of `dependencies`
    /// (37K+ chars on a 300-way fan-out), and on a 60-way fan-out all 60 dependencies fit while
    /// 42 flow rows were dropped under `truncated:false`.
    #[test]
    fn lineage_flows_to_shares_one_r4_budget_and_reports_dropped_flows() {
        for n in [60usize, 300] {
            let store = flow_fan_out_store(n);
            let res = Lineage
                .invoke(
                    &store,
                    &json!({"symbol": "producer", "depth": 1, "relation": "flows_to"}),
                )
                .unwrap();
            let payload = serde_json::to_string(&res.content).unwrap();
            assert!(
                payload.len() <= R4_CHAR_BUDGET,
                "n={n}: Lineage flows_to payload must be <= {R4_CHAR_BUDGET} chars, got {}",
                payload.len()
            );
            let deps = res.content["dependencies"].as_array().unwrap().len();
            let flows = res.content["flows"].as_array().unwrap().len();
            assert!(
                deps < n || flows < n,
                "n={n}: fixture must actually overflow the budget (deps={deps}, flows={flows})"
            );
            assert_eq!(
                res.content["truncated"],
                json!(true),
                "n={n}: deps={deps}/{n} flows={flows}/{n} dropped rows must set truncated"
            );
            assert!(
                flows > 0 && deps > 0,
                "n={n}: neither array may be starved (deps={deps}, flows={flows})"
            );
        }
    }

    /// The fixed `LINEAGE_ENVELOPE_OVERHEAD` must cover the real non-array keys at their widest:
    /// full-precision f32 confidences, a node-capped `total`, the depth ceiling and a 9-digit
    /// edge count. If a key is added to Lineage's content, this is the test that must grow.
    #[test]
    fn lineage_envelope_overhead_covers_the_widest_envelope() {
        let widest = json!({
            "dependencies": [],
            "total": 5_000,
            "truncated": false,
            "depth_horizon_reached": false,
            "node_cap_reached": false,
            "searched_depth": BLAST_DEPTH_CEILING,
            "confidence": {
                "min": 0.123_456_79_f32,
                "avg": 0.987_654_3_f32,
                "edge_count": 999_999_999u64,
            },
            "flows": [],
        });
        let len = serde_json::to_string(&widest).unwrap().len();
        assert!(
            len < LINEAGE_ENVELOPE_OVERHEAD,
            "widest Lineage envelope is {len} chars; LINEAGE_ENVELOPE_OVERHEAD is {LINEAGE_ENVELOPE_OVERHEAD}"
        );
    }

    /// Copilot review of #231: SQLite's traverse also returns the frontier's incident edges, so
    /// `a → b → c` at `depth=1` reported the `b → c` hop in `flows` although `c` is not in
    /// `dependencies`, and the confidence summary counted the slots' `File` `Contains` edges.
    /// In flows_to mode both are now drawn from flow edges whose ends were both admitted.
    #[test]
    fn lineage_flows_to_reports_only_hops_inside_the_answer() {
        let mut store = wicked_estate_store::SqliteStore::in_memory().unwrap();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("f", "fixture.ts", NodeKind::File, "fixture.ts", 0),
                make_node("a", "a", NodeKind::Variable, "fixture.ts", 1),
                make_node("b", "b", NodeKind::Variable, "fixture.ts", 2),
                make_node("c", "c", NodeKind::Variable, "fixture.ts", 3),
            ])
            .unwrap();
        let flow = |consumer: &str, producer: &str| {
            Edge::new(
                SymbolId(consumer.to_string()),
                SymbolId(producer.to_string()),
                edge_tags::other(edge_tags::FLOWS_TO),
                ResolutionTier::Parsed,
                "test-fixture",
            )
        };
        let contains = |child: &str| {
            Edge::new(
                SymbolId("f".to_string()),
                SymbolId(child.to_string()),
                EdgeKind::Contains,
                ResolutionTier::Heuristic,
                "test-fixture",
            )
        };
        store
            .upsert_edges(&[
                flow("b", "a"),
                flow("c", "b"),
                contains("a"),
                contains("b"),
                contains("c"),
            ])
            .unwrap();
        store.commit_batch().unwrap();

        let res = Lineage
            .invoke(
                &store,
                &json!({"symbol": "a", "depth": 1, "relation": "flows_to"}),
            )
            .unwrap();
        let deps: Vec<&str> = res.content["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["symbol"].as_str().unwrap())
            .collect();
        assert_eq!(deps, vec!["b"], "{}", res.content);
        let hops: Vec<(String, String)> = res.content["flows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["producer"].as_str().unwrap().to_string(),
                    f["consumer"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            hops,
            vec![("a".to_string(), "b".to_string())],
            "only the hop between admitted nodes: {}",
            res.content
        );
        assert_eq!(
            res.content["confidence"]["edge_count"],
            json!(1),
            "the summary must describe the same hops: {}",
            res.content
        );
    }

    /// Falsifier for the shared budget: a small flows_to answer keeps every row of both arrays
    /// and reports `truncated:false`.
    #[test]
    fn lineage_flows_to_small_fan_out_keeps_everything() {
        let store = flow_fan_out_store(5);
        let res = Lineage
            .invoke(
                &store,
                &json!({"symbol": "producer", "depth": 1, "relation": "flows_to"}),
            )
            .unwrap();
        assert_eq!(res.content["dependencies"].as_array().unwrap().len(), 5);
        assert_eq!(res.content["flows"].as_array().unwrap().len(), 5);
        assert_eq!(res.content["truncated"], json!(false));
    }

    // ── Reciprocal Rank Fusion ───────────────────────────────────────────────

    fn id(s: &str) -> SymbolId {
        SymbolId(s.to_string())
    }

    #[test]
    fn rrf_single_list_preserves_order() {
        let list = vec![id("a"), id("b"), id("c")];
        let ranked = reciprocal_rank_fusion(&[list], 60.0);
        let ids: Vec<&str> = ranked.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(
            ids,
            ["a", "b", "c"],
            "order preserved in single-list fusion"
        );
    }

    #[test]
    fn rrf_item_in_multiple_lists_ranks_first() {
        // "shared" appears rank-1 in list A and rank-2 in list B.
        // "only_a" appears rank-2 in A; "only_b" appears rank-1 in B.
        let list_a = vec![id("shared"), id("only_a")];
        let list_b = vec![id("only_b"), id("shared")];

        let ranked = reciprocal_rank_fusion(&[list_a, list_b], 60.0);
        let ids: Vec<&str> = ranked.iter().map(|(s, _)| s.as_str()).collect();

        // "shared" gets 1/(60+1) + 1/(60+2) > either solo entry.
        assert_eq!(
            ids[0], "shared",
            "'shared' should rank first (appears in both lists)"
        );
    }

    #[test]
    fn rrf_scores_decrease_with_rank() {
        let list = vec![id("first"), id("second"), id("third")];
        let ranked = reciprocal_rank_fusion(&[list], 60.0);

        // Score at rank 1 > rank 2 > rank 3 with k=60.
        assert!(ranked[0].1 > ranked[1].1);
        assert!(ranked[1].1 > ranked[2].1);
    }

    #[test]
    fn rrf_empty_lists_returns_empty() {
        let ranked = reciprocal_rank_fusion(&[], 60.0);
        assert!(ranked.is_empty());
    }

    #[test]
    fn rrf_deduplicates_across_lists() {
        let list_a = vec![id("x"), id("y")];
        let list_b = vec![id("x"), id("z")];
        let ranked = reciprocal_rank_fusion(&[list_a, list_b], 60.0);

        let ids: Vec<&str> = ranked.iter().map(|(s, _)| s.as_str()).collect();
        let count_x = ids.iter().filter(|&&s| s == "x").count();
        assert_eq!(count_x, 1, "x should appear exactly once after dedup");
        assert_eq!(ranked.len(), 3, "total unique symbols = 3");
    }

    #[test]
    fn rrf_k_affects_score_magnitude() {
        let list = vec![id("a")];
        let r60 = reciprocal_rank_fusion(std::slice::from_ref(&list), 60.0);
        let r1 = reciprocal_rank_fusion(std::slice::from_ref(&list), 1.0);

        // With k=1, rank-1 score = 1/(1+1)=0.5; with k=60 it's 1/(60+1)≈0.016.
        assert!(r1[0].1 > r60[0].1, "smaller k yields larger scores");
    }

    // ── ContextPack / render_context ─────────────────────────────────────────

    /// Build a richer fixture: `hub` is called by both `alpha` and `beta`; `leaf` is called
    /// only by `alpha`.  Hub should rank higher than leaf (more in-edges in the PageRank graph).
    fn context_fixture() -> MemStore {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();

        let mut hub = make_node("hub", "hub_fn", NodeKind::Function, "src/hub.rs", 1);
        hub.signature = Some("fn hub_fn(x: i32) -> u32".to_string());
        hub.doc =
            Some("The central hub function.\nExtra doc line that should not appear.".to_string());

        let mut alpha = make_node("alpha", "alpha_fn", NodeKind::Function, "src/alpha.rs", 10);
        alpha.signature = Some("fn alpha_fn()".to_string());

        let mut beta = make_node("beta", "beta_fn", NodeKind::Function, "src/beta.rs", 20);
        beta.signature = Some("fn beta_fn()".to_string());

        let mut leaf = make_node("leaf", "leaf_fn", NodeKind::Function, "src/leaf.rs", 30);
        leaf.signature = Some("fn leaf_fn() -> bool".to_string());
        leaf.doc = Some("A leaf function.".to_string());

        store.upsert_nodes(&[hub, alpha, beta, leaf]).unwrap();
        store
            .upsert_edges(&[
                make_call_edge("alpha", "hub"),
                make_call_edge("beta", "hub"),
                make_call_edge("alpha", "leaf"),
            ])
            .unwrap();
        store.commit_batch().unwrap();
        store
    }

    #[test]
    fn render_context_respects_token_budget() {
        let store = context_fixture();
        // A very small budget — only a few tokens.
        let budget = 20usize;
        let result = render_context(&store, &[SymbolId("hub".into())], budget).unwrap();
        // chars should be roughly budget * 4.
        assert!(
            result.len() <= budget * 4 + 200,
            "output chars ({}) should be within ~budget*4 ({}) chars; summary line allowed overhead",
            result.len(),
            budget * 4
        );
    }

    #[test]
    fn render_context_stubs_contain_signatures_not_bodies() {
        let store = context_fixture();
        let result =
            render_context(&store, &[SymbolId("hub".into())], DEFAULT_TOKEN_BUDGET).unwrap();

        // Signature present.
        assert!(
            result.contains("fn hub_fn(x: i32) -> u32"),
            "hub signature must appear in output"
        );
        // No full body markers — stubs have no opening braces followed by bodies.
        // The stub format is `fn sig`, `  /// doc`, `  // file:line` — no `{` body.
        assert!(
            !result.contains("{\n"),
            "function bodies (opening brace + newline) must not appear in stub output"
        );
        // First doc line appears; second doc line does not.
        assert!(
            result.contains("The central hub function."),
            "first doc line must appear"
        );
        assert!(
            !result.contains("Extra doc line"),
            "second doc line must NOT appear (elided)"
        );
    }

    #[test]
    fn render_context_hub_before_leaf() {
        // hub is called by both alpha and beta; leaf is called only by alpha.
        // When seeded on alpha, hub should appear before leaf in the output (higher rank).
        let store = context_fixture();
        let result =
            render_context(&store, &[SymbolId("alpha".into())], DEFAULT_TOKEN_BUDGET).unwrap();

        let hub_pos = result.find("hub_fn");
        let leaf_pos = result.find("leaf_fn");

        assert!(hub_pos.is_some(), "hub_fn must appear in context");
        assert!(leaf_pos.is_some(), "leaf_fn must appear in context");
        assert!(
            hub_pos.unwrap() < leaf_pos.unwrap(),
            "hub_fn (more-depended-upon) must appear before leaf_fn in the output"
        );
    }

    #[test]
    fn render_context_empty_seeds_returns_empty_no_panic() {
        let store = context_fixture();
        let result = render_context(&store, &[], DEFAULT_TOKEN_BUDGET).unwrap();
        assert!(result.is_empty(), "empty seeds must return empty string");
    }

    #[test]
    fn context_pack_tool_basic_invoke() {
        let store = context_fixture();
        let tool = ContextPack;
        let res = tool
            .invoke(&store, &json!({"seeds": ["hub"], "token_budget": 1000}))
            .unwrap();

        let context = res.content["context"].as_str().unwrap();
        assert!(
            !context.is_empty(),
            "context must be non-empty for valid seeds"
        );
        assert!(
            res.content["included"].as_u64().unwrap() >= 1,
            "at least one symbol included"
        );
        // R5 staleness note must always appear.
        assert!(
            res.diagnostics.iter().any(|d| d.contains("STALENESS")),
            "staleness diagnostic must be present"
        );
    }

    #[test]
    fn context_pack_tool_name_resolution() {
        let store = context_fixture();
        let tool = ContextPack;
        // Resolve by name instead of by id.
        let res = tool
            .invoke(&store, &json!({"name": "hub_fn", "token_budget": 1000}))
            .unwrap();

        let context = res.content["context"].as_str().unwrap();
        assert!(
            context.contains("hub_fn"),
            "hub_fn must appear when resolved by name"
        );
    }

    #[test]
    fn context_pack_tool_empty_seeds_diagnostic_no_panic() {
        let store = context_fixture();
        let tool = ContextPack;
        let res = tool.invoke(&store, &json!({})).unwrap();

        // Must be R1 compliant — no error, just empty content + diagnostic.
        assert_eq!(res.content["included"].as_u64().unwrap_or(0), 0);
        assert!(
            res.diagnostics.iter().any(|d| d.contains("ContextPack")),
            "diagnostic must name the tool"
        );
    }

    #[test]
    fn context_pack_token_budget_capped_at_max() {
        let store = context_fixture();
        let tool = ContextPack;
        // Request a budget far above the cap.
        let res = tool
            .invoke(&store, &json!({"seeds": ["hub"], "token_budget": 999_999}))
            .unwrap();
        // The output chars must stay well within MAX_TOKEN_BUDGET * 4 chars.
        let context = res.content["context"].as_str().unwrap();
        assert!(
            context.len() <= MAX_TOKEN_BUDGET * 4 + 500,
            "output must not exceed cap * 4 chars (+ small overhead for summary line), got {}",
            context.len()
        );
    }

    // ── Agent-behavior rules (R1 / R4 / R7) ─────────────────────────────────

    #[test]
    fn r1_no_error_on_unknown_symbol_all_tools() {
        let store = fixture_store();
        let req = json!({"symbol": "ghost_xyz"});

        // All tools must return Ok, never Err, for missing symbols.
        assert!(RetrieveEntity.invoke(&store, &req).is_ok());
        assert!(TraverseGraph.invoke(&store, &req).is_ok());
        assert!(BlastRadius.invoke(&store, &req).is_ok());
    }

    #[test]
    fn r7_low_confidence_edge_flagged_in_diagnostics() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("alpha", "alpha_fn", NodeKind::Function, "src/x.rs", 1),
                make_node("beta", "beta_fn", NodeKind::Function, "src/y.rs", 5),
            ])
            .unwrap();

        // Manually create a low-confidence edge.
        let mut low_edge = make_call_edge("alpha", "beta");
        low_edge.confidence = Confidence::new(0.3); // below 0.5 threshold
        store.upsert_edges(&[low_edge]).unwrap();
        store.commit_batch().unwrap();

        let tool = TraverseGraph;
        let res = tool
            .invoke(
                &store,
                &json!({"symbol": "alpha", "direction": "dependencies", "depth": 3}),
            )
            .unwrap();

        assert!(
            res.diagnostics.iter().any(|d| d.contains("R7-CONFIDENCE")),
            "low-confidence edge must be flagged"
        );
    }

    // ── FetchContent ──────────────────────────────────────────────────────────

    /// Build a store with a node whose span covers a known text slice.
    fn content_fixture() -> MemStore {
        use wicked_estate_core::{GraphWrite, Span};

        let src = "fn greet() { \"hello\" }";
        // "greet" is at bytes 3..8 in the source above.
        let node_span = Span {
            start_byte: 3,
            end_byte: 8,
            start_line: 0,
            start_col: 3,
            end_line: 0,
            end_col: 8,
        };
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let mut n = make_node("greet_sym", "greet", NodeKind::Function, "src/greet.rs", 0);
        n.location.span = node_span;
        store.upsert_nodes(&[n]).unwrap();
        store.commit_batch().unwrap();
        store.set_file_content("src/greet.rs", src).unwrap();
        store
    }

    #[test]
    fn fetch_content_returns_source_slice() {
        let store = content_fixture();
        let tool = FetchContent;
        let res = tool
            .invoke(&store, &json!({"symbol": "greet_sym"}))
            .unwrap();

        assert!(
            res.content["found"].as_bool().unwrap(),
            "found must be true"
        );
        assert_eq!(
            res.content["source"].as_str().unwrap(),
            "greet",
            "source slice must match"
        );
        assert_eq!(res.content["file"].as_str().unwrap(), "src/greet.rs");
    }

    #[test]
    fn fetch_content_missing_symbol_returns_found_false_not_error() {
        let store = content_fixture();
        let tool = FetchContent;
        let res = tool
            .invoke(&store, &json!({"symbol": "nonexistent"}))
            .unwrap();

        assert!(
            !res.content["found"].as_bool().unwrap(),
            "found must be false"
        );
        assert!(
            res.diagnostics.iter().any(|d| d.contains("not found")),
            "diagnostic must note symbol not found"
        );
    }

    #[test]
    fn fetch_content_missing_field_returns_diagnostic() {
        let store = content_fixture();
        let tool = FetchContent;
        let res = tool.invoke(&store, &json!({})).unwrap();

        assert!(
            !res.content["found"].as_bool().unwrap(),
            "found must be false"
        );
        assert!(
            res.diagnostics.iter().any(|d| d.contains("FetchContent")),
            "diagnostic must name the tool"
        );
    }

    #[test]
    fn fetch_content_zero_span_returns_found_true_source_null_with_diagnostic() {
        // A node with Span::ZERO — symbol exists but content cannot be extracted.
        let store = fixture_store(); // nodes have Span::ZERO
        let tool = FetchContent;
        let res = tool.invoke(&store, &json!({"symbol": "leaf"})).unwrap();

        assert!(
            res.content["found"].as_bool().unwrap(),
            "found must be true (node exists)"
        );
        // source is null (Span::ZERO → None → JSON null)
        assert!(
            res.content["source"].is_null(),
            "source must be null for zero-span node"
        );
        assert!(
            res.diagnostics.iter().any(|d| d.contains("FetchContent")),
            "diagnostic must explain missing source"
        );
    }

    #[test]
    fn fetch_content_r1_compliance_no_error_on_missing() {
        let store = fixture_store();
        let res = FetchContent.invoke(&store, &json!({"symbol": "ghost_xyz"}));
        assert!(
            res.is_ok(),
            "FetchContent must return Ok, never Err, for missing symbols"
        );
    }

    #[test]
    fn fetch_content_staleness_note_always_present() {
        let store = content_fixture();
        let tool = FetchContent;
        let res = tool
            .invoke(&store, &json!({"symbol": "greet_sym"}))
            .unwrap();
        assert!(
            res.diagnostics.iter().any(|d| d.contains("STALENESS")),
            "R5 staleness note must always be present"
        );
    }

    // ── Enriched payloads: additive line fields ──────────────────────────────

    #[test]
    fn retrieve_entity_line_1based_is_zero_based_plus_one() {
        let store = fixture_store();
        let res = RetrieveEntity
            .invoke(&store, &json!({"symbol": "middle"}))
            .unwrap();
        let line = res.content["line"].as_u64().unwrap();
        let line_1b = res.content["line_1based"].as_u64().unwrap();
        assert_eq!(line_1b, line + 1, "line_1based must equal line + 1");
        // end_line fields are additive and present.
        assert!(res.content.get("end_line").is_some(), "end_line present");
        assert_eq!(
            res.content["end_line_1based"].as_u64().unwrap(),
            res.content["end_line"].as_u64().unwrap() + 1,
            "end_line_1based == end_line + 1"
        );
    }

    #[test]
    fn search_entity_line_1based_present_and_correct() {
        let store = fixture_store();
        let res = SearchEntity
            .invoke(&store, &json!({"name": "middle_fn"}))
            .unwrap();
        let m = &res.content["matches"][0];
        assert_eq!(
            m["line_1based"].as_u64().unwrap(),
            m["line"].as_u64().unwrap() + 1,
            "SearchEntity match line_1based == line + 1"
        );
        assert!(m.get("end_line").is_some(), "end_line present on match");
    }

    // ── Enriched payloads: opt-in bounded source ──────────────────────────────

    #[test]
    fn retrieve_entity_source_omitted_by_default() {
        let store = content_fixture();
        let res = RetrieveEntity
            .invoke(&store, &json!({"symbol": "greet_sym"}))
            .unwrap();
        assert!(res.content["found"].as_bool().unwrap());
        assert!(
            res.content.get("source").is_none(),
            "source must be ABSENT when include_source is not set (default off)"
        );
        // blob_sha is independent of include_source and present for a stored file.
        assert!(
            res.content.get("blob_sha").is_some(),
            "blob_sha present (file content was stored → git blob sha computed)"
        );
    }

    #[test]
    fn retrieve_entity_source_present_when_requested() {
        let store = content_fixture();
        let res = RetrieveEntity
            .invoke(
                &store,
                &json!({"symbol": "greet_sym", "include_source": true}),
            )
            .unwrap();
        assert_eq!(
            res.content["source"].as_str().unwrap(),
            "greet",
            "exact byte slice [3..8] of the stored source"
        );
        let range = res.content["byte_range"].as_array().unwrap();
        assert_eq!(range[0].as_u64().unwrap(), 3);
        assert_eq!(range[1].as_u64().unwrap(), 8);
        // Not truncated (slice is shorter than the default cap) → flag absent.
        assert!(
            res.content.get("source_truncated").is_none(),
            "source_truncated absent when not truncated"
        );
    }

    #[test]
    fn retrieve_entity_source_bounded_and_truncation_marked() {
        let store = content_fixture();
        // max_source_chars=2 forces truncation of the 5-char "greet" slice.
        let res = RetrieveEntity
            .invoke(
                &store,
                &json!({"symbol": "greet_sym", "include_source": true, "max_source_chars": 2}),
            )
            .unwrap();
        let src = res.content["source"].as_str().unwrap();
        assert_eq!(src.chars().count(), 2, "slice bounded to max_source_chars");
        assert_eq!(src, "gr", "first 2 chars of 'greet'");
        assert!(
            res.content["source_truncated"].as_bool().unwrap(),
            "source_truncated must be true when the slice was cut"
        );
        // byte_range always reflects the FULL span, even when the emitted slice is truncated.
        let range = res.content["byte_range"].as_array().unwrap();
        assert_eq!(range[0].as_u64().unwrap(), 3);
        assert_eq!(range[1].as_u64().unwrap(), 8);
    }

    #[test]
    fn retrieve_entity_source_requested_but_unavailable_emits_null_and_byte_range() {
        // fixture_store nodes have Span::ZERO and no stored content → no slice.
        let store = fixture_store();
        let res = RetrieveEntity
            .invoke(&store, &json!({"symbol": "leaf", "include_source": true}))
            .unwrap();
        assert!(res.content["found"].as_bool().unwrap());
        assert!(
            res.content["source"].is_null(),
            "source is null when unavailable"
        );
        assert!(
            res.content.get("byte_range").is_some(),
            "byte_range still provided so the caller can locate bytes"
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.contains("source unavailable")),
            "honest diagnostic when source requested but missing"
        );
    }

    // ── RetrieveEntity: typed annotations (Chunk 3) ───────────────────────────
    // `Annotation` + `GraphWrite` are already in scope via `use super::*` + the test-module imports.

    /// A store with one symbol carrying the supplied annotations,
    /// each stamped with the given `ts` so the cap-ordering test is deterministic.
    fn annotated_store(extra: Vec<Annotation>) -> MemStore {
        let mut store = fixture_store();
        let id = SymbolId("leaf".to_string());
        for a in extra {
            store.annotate(&id, a).unwrap();
        }
        store
    }

    #[test]
    fn retrieve_entity_omits_annotation_fields_when_none() {
        // A plain fixture symbol has no annotations → both fields absent (additive).
        let store = fixture_store();
        let res = RetrieveEntity
            .invoke(&store, &json!({"symbol": "leaf"}))
            .unwrap();
        assert!(res.content["found"].as_bool().unwrap());
        assert!(
            res.content.get("annotations").is_none(),
            "annotations must be ABSENT when the symbol has none"
        );
        assert!(
            res.content.get("annotation_summary").is_none(),
            "annotation_summary must be ABSENT when the symbol has none"
        );
    }

    #[test]
    fn retrieve_entity_emits_annotations_and_summary_shape() {
        let store = annotated_store(vec![
            Annotation::new("note", "owner", "team-graph"),
            Annotation::new("note", "perf", "hot path"),
            Annotation::new("assumption", "thread-safety", "assumed Send+Sync")
                .with_confidence(0.7)
                .with_provenance("manual")
                .with_author("alice"),
        ]);
        let res = RetrieveEntity
            .invoke(&store, &json!({"symbol": "leaf"}))
            .unwrap();

        let anns = res.content["annotations"].as_array().unwrap();
        assert_eq!(anns.len(), 3, "all 3 annotations inlined (under the cap)");

        // Every item carries the full fixed shape, including the computed `advisory` field.
        for item in anns {
            for f in [
                "type",
                "key",
                "value",
                "confidence",
                "provenance",
                "author",
                "ts",
                "advisory",
                "source_type",
                "extraction_method",
                "last_verified",
            ] {
                assert!(item.get(f).is_some(), "annotation item missing field '{f}'");
            }
        }

        // The assumption item must carry advisory:true and its fields round-trip.
        let assumption = anns
            .iter()
            .find(|a| a["type"] == "assumption")
            .expect("assumption present");
        assert!(
            assumption["advisory"].as_bool().unwrap(),
            "assumption → advisory:true (computed from type, not the type string)"
        );
        assert_eq!(assumption["key"].as_str().unwrap(), "thread-safety");
        assert_eq!(assumption["confidence"].as_f64().unwrap(), 0.7);
        assert_eq!(assumption["author"].as_str().unwrap(), "alice");

        // A note item is NOT advisory.
        let note = anns
            .iter()
            .find(|a| a["type"] == "note")
            .expect("note present");
        assert!(
            !note["advisory"].as_bool().unwrap(),
            "note → advisory:false"
        );

        // Summary: exact totals + by_type + has_advisory.
        let summary = &res.content["annotation_summary"];
        assert_eq!(summary["count"].as_u64().unwrap(), 3, "true total count");
        assert_eq!(summary["by_type"]["note"].as_u64().unwrap(), 2);
        assert_eq!(summary["by_type"]["assumption"].as_u64().unwrap(), 1);
        assert!(
            summary["has_advisory"].as_bool().unwrap(),
            "has_advisory true when an assumption is present"
        );
    }

    #[test]
    fn retrieve_entity_summary_has_advisory_false_without_advisory_types() {
        let store = annotated_store(vec![
            Annotation::new("note", "k1", "v1"),
            Annotation::new("observation", "k2", "v2"),
            Annotation::new("custom-thing", "k3", "v3"),
        ]);
        let res = RetrieveEntity
            .invoke(&store, &json!({"symbol": "leaf"}))
            .unwrap();
        let summary = &res.content["annotation_summary"];
        assert_eq!(summary["count"].as_u64().unwrap(), 3);
        // Custom type is stored/counted identically; never advisory.
        assert_eq!(summary["by_type"]["custom-thing"].as_u64().unwrap(), 1);
        assert!(
            !summary["has_advisory"].as_bool().unwrap(),
            "no advisory types → has_advisory:false"
        );
        // Each non-advisory item carries advisory:false.
        for item in res.content["annotations"].as_array().unwrap() {
            assert!(!item["advisory"].as_bool().unwrap());
        }
    }

    #[test]
    fn retrieve_entity_caps_at_20_advisory_first_then_ts_desc_with_true_total() {
        // 19 notes (ts 100..118) + 3 advisory (assumption ts 5, question ts 50, assumption ts 200)
        // = 22 total, over the 20 cap. Expect: 3 advisory kept first (regardless of their low ts),
        // then the 17 newest notes; summary.count shows the TRUE 22.
        let mut extra: Vec<Annotation> = Vec::new();
        for i in 0..19u32 {
            extra.push(Annotation {
                ts: 100 + i as i64,
                ..Annotation::new("note", format!("n{i}"), "v")
            });
        }
        extra.push(Annotation {
            ts: 5,
            ..Annotation::new("assumption", "old-assumption", "v")
        });
        extra.push(Annotation {
            ts: 50,
            ..Annotation::new("question", "mid-question", "v")
        });
        extra.push(Annotation {
            ts: 200,
            ..Annotation::new("assumption", "new-assumption", "v")
        });

        let store = annotated_store(extra);
        let res = RetrieveEntity
            .invoke(&store, &json!({"symbol": "leaf"}))
            .unwrap();

        let anns = res.content["annotations"].as_array().unwrap();
        assert_eq!(anns.len(), 20, "inline list capped at 20");

        // Summary reflects the TRUE total of 22, not the capped 20 (consumer sees it was capped).
        let summary = &res.content["annotation_summary"];
        assert_eq!(
            summary["count"].as_u64().unwrap(),
            22,
            "summary.count is the TRUE total, not the capped length"
        );
        assert_eq!(summary["by_type"]["note"].as_u64().unwrap(), 19);
        assert_eq!(summary["by_type"]["assumption"].as_u64().unwrap(), 2);
        assert_eq!(summary["by_type"]["question"].as_u64().unwrap(), 1);
        assert!(summary["has_advisory"].as_bool().unwrap());

        // The 3 advisory items must ALL survive the cap — kept first regardless of their ts being
        // among the lowest (5/50/200 vs notes at 100..118). Then exactly 17 notes fill the rest.
        let advisory_count = anns
            .iter()
            .filter(|a| a["advisory"].as_bool().unwrap())
            .count();
        assert_eq!(
            advisory_count, 3,
            "all 3 advisory-class items kept first under the cap"
        );
        let note_count = anns.iter().filter(|a| a["type"] == "note").count();
        assert_eq!(note_count, 17, "remaining 17 slots filled by notes");

        // The first 3 items are the advisory ones, ordered by ts desc within the advisory group:
        // new-assumption(200), question(50), old-assumption(5).
        assert_eq!(anns[0]["key"].as_str().unwrap(), "new-assumption");
        assert_eq!(anns[1]["key"].as_str().unwrap(), "mid-question");
        assert_eq!(anns[2]["key"].as_str().unwrap(), "old-assumption");

        // The kept notes are the NEWEST 17 (ts 102..118): the two oldest (ts 100 "n0", 101 "n1")
        // are dropped. Verify n0/n1 are absent and the newest n18 (ts 118) is present.
        let keys: HashSet<&str> = anns.iter().filter_map(|a| a["key"].as_str()).collect();
        assert!(!keys.contains("n0"), "oldest note (ts 100) dropped by cap");
        assert!(
            !keys.contains("n1"),
            "2nd-oldest note (ts 101) dropped by cap"
        );
        assert!(keys.contains("n18"), "newest note (ts 118) kept");
        assert!(keys.contains("n2"), "note ts 102 kept (boundary)");
    }

    #[test]
    fn retrieve_entity_annotations_r1_missing_symbol_unchanged() {
        // Missing-symbol path is untouched: found:false, no annotation fields, no error (R1).
        let store = annotated_store(vec![Annotation::new("assumption", "k", "v")]);
        let res = RetrieveEntity.invoke(&store, &json!({"symbol": "ghost_xyz"}));
        assert!(res.is_ok(), "missing symbol must never error (R1)");
        let res = res.unwrap();
        assert!(!res.content["found"].as_bool().unwrap(), "found:false");
        assert!(
            res.content.get("annotations").is_none(),
            "no annotations on the missing-symbol path"
        );
        assert!(res.content.get("annotation_summary").is_none());
    }

    #[test]
    fn search_entity_source_omitted_by_default_present_when_requested() {
        let store = content_fixture();
        // Default: no source.
        let res = SearchEntity
            .invoke(&store, &json!({"name": "greet"}))
            .unwrap();
        let m = &res.content["matches"][0];
        assert!(
            m.get("source").is_none(),
            "SearchEntity source absent by default"
        );
        // Requested: source present + bounded.
        let res2 = SearchEntity
            .invoke(&store, &json!({"name": "greet", "include_source": true}))
            .unwrap();
        let m2 = &res2.content["matches"][0];
        assert_eq!(m2["source"].as_str().unwrap(), "greet");
    }

    #[test]
    fn search_entity_total_source_budget_caps_inlined_source() {
        // The across-matches total budget (max_total_source_chars) is the R4 headroom control:
        // a tiny value truncates source even though the per-slice cap would allow more.
        let store = content_fixture();
        let res = SearchEntity
            .invoke(
                &store,
                &json!({"name": "greet", "include_source": true, "max_total_source_chars": 3}),
            )
            .unwrap();
        let m = &res.content["matches"][0];
        let src = m["source"].as_str().unwrap();
        assert!(
            src.chars().count() <= 3,
            "total budget must cap source, got {src:?}"
        );
        assert!(
            m["source_truncated"].as_bool().unwrap_or(false),
            "truncation must be flagged when the total budget bites"
        );
    }

    #[test]
    fn search_entity_source_unbounded_by_default() {
        // The deliberate contract: include_source with NO budget returns the full body, not
        // truncated. The caller owns its context window; the engine imposes no default cap.
        let store = content_fixture();
        let res = SearchEntity
            .invoke(&store, &json!({"name": "greet", "include_source": true}))
            .unwrap();
        let m = &res.content["matches"][0];
        assert_eq!(m["source"].as_str().unwrap(), "greet");
        assert!(
            !m["source_truncated"].as_bool().unwrap_or(false),
            "no budget set → source must not be truncated"
        );
    }

    // ── Enriched payloads: denormalized edge endpoints (TraverseGraph) ─────────

    #[test]
    fn traverse_graph_edges_carry_denormalized_endpoints_and_provenance() {
        let store = fixture_store();
        let res = TraverseGraph
            .invoke(
                &store,
                &json!({"symbol": "caller", "direction": "dependencies", "depth": 4}),
            )
            .unwrap();

        let edges = res.content["edges"].as_array().unwrap();
        assert!(!edges.is_empty(), "expected at least one edge");
        // Find the caller→middle edge.
        let e = edges
            .iter()
            .find(|e| e["source"]["symbol"].as_str() == Some("caller"))
            .expect("caller edge present");

        // Endpoints are denormalized objects, not bare strings.
        assert_eq!(e["source"]["name"].as_str().unwrap(), "caller_fn");
        assert_eq!(e["target"]["symbol"].as_str().unwrap(), "middle");
        assert_eq!(e["target"]["name"].as_str().unwrap(), "middle_fn");
        assert_eq!(e["target"]["kind"].as_str().unwrap(), "function");
        assert_eq!(e["target"]["file"].as_str().unwrap(), "src/b.rs");
        // Endpoints carry both 0-based `line` and `line_1based` (= line + 1).
        let line_0 = e["target"]["line"].as_u64().unwrap();
        let line_1b = e["target"]["line_1based"].as_u64().unwrap();
        assert_eq!(line_0, 10, "endpoint 0-based line == stored start_line");
        assert_eq!(line_1b, 11, "endpoint line_1based == start_line + 1");
        assert_eq!(line_1b, line_0 + 1, "line_1based == line + 1");

        // R7: edge carries confidence + provenance + resolved_by inline.
        assert!(e["confidence"].as_f64().is_some(), "confidence present");
        assert_eq!(
            e["provenance"].as_str().unwrap(),
            "parsed",
            "provenance is the snake_case tier tag"
        );
        assert_eq!(
            e["resolved_by"].as_str().unwrap(),
            "test-fixture",
            "resolved_by present"
        );

        // Nodes also gained line_1based.
        let nodes = res.content["nodes"].as_array().unwrap();
        let mid = nodes
            .iter()
            .find(|n| n["symbol"].as_str() == Some("middle"))
            .unwrap();
        assert_eq!(mid["line_1based"].as_u64().unwrap(), 11);
    }

    // ── Enriched payloads: BlastRadius summary ────────────────────────────────

    #[test]
    fn blast_radius_summary_present_with_correct_counts() {
        let store = fixture_store();
        let res = BlastRadius
            .invoke(&store, &json!({"symbol": "leaf", "depth": 8}))
            .unwrap();

        let summary = &res.content["summary"];
        assert!(summary.is_object(), "summary object present");
        // leaf's dependents = {middle, caller} → total 2, both functions.
        assert_eq!(summary["total"].as_u64().unwrap(), 2);
        assert_eq!(
            summary["by_kind"]["function"].as_u64().unwrap(),
            2,
            "both dependents are functions"
        );

        // top_files: middle in src/b.rs, caller in src/a.rs → two files, count 1 each.
        let top_files = summary["top_files"].as_array().unwrap();
        assert_eq!(top_files.len(), 2, "two distinct dependent files");
        let total_in_files: u64 = top_files.iter().map(|f| f["count"].as_u64().unwrap()).sum();
        assert_eq!(total_in_files, 2, "file counts sum to dependent total");

        // top_by_pagerank present (ranking succeeds on this fixture) and bounded.
        let pr = summary["top_by_pagerank"].as_array().unwrap();
        assert!(pr.len() <= 2, "pagerank list bounded to dependent count");
        // Each entry names a real dependent.
        for entry in pr {
            let n = entry["name"].as_str().unwrap();
            assert!(
                n == "middle_fn" || n == "caller_fn",
                "pagerank entry must be a dependent, got {n}"
            );
        }
    }

    #[test]
    fn blast_radius_dependents_carry_line_1based() {
        let store = fixture_store();
        let res = BlastRadius
            .invoke(&store, &json!({"symbol": "leaf"}))
            .unwrap();
        let deps = res.content["dependents"].as_array().unwrap();
        let middle = deps
            .iter()
            .find(|d| d["name"].as_str().unwrap() == "middle_fn")
            .unwrap();
        assert_eq!(
            middle["line_1based"].as_u64().unwrap(),
            middle["line"].as_u64().unwrap() + 1,
            "dependent line_1based == line + 1"
        );
    }

    #[test]
    fn blast_radius_summary_empty_when_no_dependents() {
        let store = fixture_store();
        let res = BlastRadius
            .invoke(&store, &json!({"symbol": "caller"}))
            .unwrap();
        let summary = &res.content["summary"];
        assert_eq!(summary["total"].as_u64().unwrap(), 0, "no dependents");
        assert!(
            summary["top_files"].as_array().unwrap().is_empty(),
            "no files when no dependents"
        );
    }

    // ── HashEmbedder ─────────────────────────────────────────────────────────

    #[test]
    fn hash_embedder_output_has_correct_dim() {
        let emb = HashEmbedder::new(64);
        let v = emb.embed("hello world");
        assert_eq!(v.len(), 64);
        assert_eq!(emb.dim(), 64);
    }

    #[test]
    fn hash_embedder_is_deterministic() {
        let emb = HashEmbedder::new(64);
        let v1 = emb.embed("fn nearest cosine similarity");
        let v2 = emb.embed("fn nearest cosine similarity");
        assert_eq!(v1, v2, "HashEmbedder must be deterministic");
    }

    #[test]
    fn hash_embedder_is_l2_normalised() {
        let emb = HashEmbedder::new(32);
        let v = emb.embed("some symbol name");
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        // Allow floating-point rounding; norm should be ~1.0.
        assert!(
            (norm - 1.0).abs() < 1e-5 || norm == 0.0,
            "HashEmbedder output must be L2-normalised (norm={norm})"
        );
    }

    #[test]
    fn hash_embedder_empty_text_returns_zero_vector() {
        let emb = HashEmbedder::new(16);
        let v = emb.embed("");
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert_eq!(norm, 0.0, "empty text → zero vector");
    }

    #[test]
    fn hash_embedder_different_text_gives_different_output() {
        let emb = HashEmbedder::new(64);
        let v1 = emb.embed("foo");
        let v2 = emb.embed("bar");
        // Not guaranteed, but astronomically unlikely to collide for short distinct tokens.
        assert_ne!(v1, v2, "distinct tokens should embed to distinct vectors");
    }

    #[test]
    fn hash_embedder_is_not_semantic_and_trait_defaults_to_semantic() {
        // The lexical fallback self-identifies so recall pipelines can gate their vector list.
        assert!(!HashEmbedder::new(64).is_semantic());

        // A model-backed embedder that doesn't override gets the `true` default.
        struct ModelLike;
        impl Embedder for ModelLike {
            fn id(&self) -> &str {
                "model:test"
            }
            fn embed(&self, _text: &str) -> Vec<f32> {
                vec![1.0]
            }
            fn dim(&self) -> usize {
                1
            }
        }
        assert!(ModelLike.is_semantic(), "trait default must be semantic");

        // The Box forwarding impl must preserve the override, not the default.
        let boxed: Box<dyn Embedder> = Box::new(HashEmbedder::new(8));
        assert!(
            !boxed.is_semantic(),
            "Box<dyn Embedder> must forward is_semantic"
        );
    }

    /// The defining property of a REAL semantic embedder vs the lexical HashEmbedder: text that is
    /// semantically related but shares NO tokens must embed closer than unrelated text. Runs only
    /// under `--features fastembed` (downloads the model on first use). HashEmbedder fails this by
    /// construction (zero shared tokens → near-orthogonal), which is exactly why it isn't semantic.
    #[cfg(feature = "fastembed")]
    #[test]
    fn fastembed_is_semantic_not_lexical() {
        let e = FastEmbedder::new().expect("fastembed model load");
        assert_eq!(e.dim(), 384, "bge-small-en-v1.5 is 384-dim");
        let cos = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
        // "cat/mat" vs "kitten/rug" share no content words but mean nearly the same thing.
        let anchor = e.embed("the cat sat on the mat");
        let related = e.embed("a kitten rested on the rug");
        let unrelated = e.embed("quarterly revenue exceeded the analyst forecast");
        let sim_related = cos(&anchor, &related);
        let sim_unrelated = cos(&anchor, &unrelated);
        assert!(
            sim_related > sim_unrelated,
            "semantically related text must be nearer than unrelated: related={sim_related}, unrelated={sim_unrelated}"
        );
    }

    /// model2vec must also be semantic, not lexical: zero-shared-token related text embeds closer
    /// than unrelated text. Runs only under `--features model2vec` (downloads the model on first
    /// use). The lexical HashEmbedder fails this; model2vec passing proves real (static) semantics.
    #[cfg(feature = "model2vec")]
    #[test]
    fn model2vec_is_semantic_not_lexical() {
        let e = Model2VecEmbedder::new().expect("model2vec model load");
        assert!(e.dim() > 0, "model must report a positive dimension");
        let cos = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
        let anchor = e.embed("the cat sat on the mat");
        let related = e.embed("a kitten rested on the rug");
        let unrelated = e.embed("quarterly revenue exceeded the analyst forecast");
        let sim_related = cos(&anchor, &related);
        let sim_unrelated = cos(&anchor, &unrelated);
        assert!(
            sim_related > sim_unrelated,
            "model2vec: related text must be nearer than unrelated: related={sim_related}, unrelated={sim_unrelated}"
        );
    }

    // ── semantic_search free function ────────────────────────────────────────

    fn embed_fixture() -> MemStore {
        // Three symbols; each embedded as a unit vector on a different axis.
        // With dim=4, axis 0 → "alpha", axis 1 → "beta", axis 2 → "gamma".
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("alpha", "alpha_fn", NodeKind::Function, "src/a.rs", 1),
                make_node("beta", "beta_fn", NodeKind::Function, "src/b.rs", 2),
                make_node("gamma", "gamma_fn", NodeKind::Function, "src/c.rs", 3),
            ])
            .unwrap();
        store.commit_batch().unwrap();
        // Axis-aligned unit vectors: each symbol lives in its own dimension.
        let mut axis = |sym: &str, idx: usize| {
            let mut v = vec![0.0f32; 4];
            v[idx] = 1.0;
            store.set_embedding(&SymbolId(sym.to_string()), &v).unwrap();
        };
        axis("alpha", 0);
        axis("beta", 1);
        axis("gamma", 2);
        store
    }

    #[test]
    fn semantic_search_returns_nearest_first() {
        let store = embed_fixture();
        // Query close to axis 0 → should return "alpha" first.
        // We bypass HashEmbedder's output and directly call semantic_search with a known vec.
        let query_vec = vec![0.99_f32, 0.01, 0.0, 0.0];
        let results = store.nearest(&query_vec, 3).unwrap();
        assert_eq!(results[0].0, SymbolId("alpha".to_string()));
        assert!(results[0].1 > results[1].1, "similarity must decrease");

        // Also test the free function.
        struct FixedEmbedder(Vec<f32>);
        impl Embedder for FixedEmbedder {
            fn id(&self) -> &str {
                "test:fixed"
            }
            fn embed(&self, _: &str) -> Vec<f32> {
                self.0.clone()
            }
            fn dim(&self) -> usize {
                self.0.len()
            }
        }
        let fe = FixedEmbedder(query_vec);
        let hits = semantic_search(&store, &store, &fe, "anything", 3).unwrap();
        assert_eq!(hits[0].0, SymbolId("alpha".to_string()));
    }

    #[test]
    fn semantic_search_filters_out_stale_embeddings() {
        // "orphan" has an embedding but no graph node.
        let mut store = MemStore::new();
        store
            .set_embedding(&SymbolId("orphan".to_string()), &[1.0_f32, 0.0])
            .unwrap();
        // No node upsert for "orphan".

        struct FixedEmbedder;
        impl Embedder for FixedEmbedder {
            fn id(&self) -> &str {
                "test:fixed"
            }
            fn embed(&self, _: &str) -> Vec<f32> {
                vec![1.0, 0.0]
            }
            fn dim(&self) -> usize {
                2
            }
        }
        let hits = semantic_search(&store, &store, &FixedEmbedder, "query", 10).unwrap();
        assert!(
            hits.iter().all(|(id, _)| id.0 != "orphan"),
            "stale embeddings (no matching node) must be filtered out"
        );
    }

    // ── hybrid_search ────────────────────────────────────────────────────────
    // (Note: `id` is already defined earlier in this test module; reuse it.)

    #[test]
    fn hybrid_search_promotes_symbol_in_all_three_lists() {
        // "shared" is rank-1 in all three lists — should win.
        let name_list = vec![id("shared"), id("name_only")];
        let graph_list = vec![id("graph_only"), id("shared")];
        let sem_list = vec![id("sem_only"), id("sem_only2"), id("shared")];

        let fused = hybrid_search(name_list, graph_list, sem_list, 60.0);
        assert_eq!(fused[0].0, id("shared"), "'shared' must be first after RRF");
    }

    #[test]
    fn hybrid_search_empty_lists_returns_empty() {
        let fused = hybrid_search(vec![], vec![], vec![], 60.0);
        assert!(fused.is_empty());
    }

    #[test]
    fn hybrid_search_deduplicates() {
        let name_list = vec![id("x"), id("y")];
        let graph_list = vec![id("x"), id("z")];
        let sem_list = vec![id("x")];
        let fused = hybrid_search(name_list, graph_list, sem_list, 60.0);
        let count_x = fused.iter().filter(|(s, _)| s.0 == "x").count();
        assert_eq!(count_x, 1, "'x' must appear exactly once");
    }

    // ── SemanticSearch RetrievalTool ─────────────────────────────────────────

    #[test]
    fn semantic_search_tool_returns_matches() {
        let store = embed_fixture();
        // Build a SemanticSearch with a MemStore clone for the VectorStore side.
        let vs_store = embed_fixture(); // separate instance (same data)
        let tool = SemanticSearch::with_hash_embedder(vs_store);

        // The HashEmbedder with dim=4 will hash "alpha_fn" tokens into the 4-bucket vector.
        // We don't care about *which* symbol ranks first here — just that the tool wires correctly.
        let res = tool
            .invoke(&store, &json!({"query": "alpha_fn", "k": 3}))
            .unwrap();

        assert!(res.content["total"].as_u64().unwrap() <= 3, "k=3 respected");
        // R1: always Ok, never error.
        // R5: staleness note present.
        assert!(
            res.diagnostics.iter().any(|d| d.contains("STALENESS")),
            "R5 staleness note"
        );
    }

    /// Copilot review of #231: the value-slot filter ran after `nearest` had already cut the
    /// candidates to `k`, so with `k=1` and a slot as the nearest embedding SemanticSearch
    /// returned nothing while a real symbol was next in line.
    #[test]
    fn semantic_search_skips_value_slots_before_applying_k() {
        let query = "route identifier";
        let qvec = HashEmbedder::default().embed(query);
        let build = || {
            let mut store = MemStore::new();
            store.begin_batch().unwrap();
            store
                .upsert_nodes(&[
                    make_node("real", "routeIdentifier", NodeKind::Function, "src/a.ts", 1),
                    make_node("slot", "routeIdentifier", NodeKind::Variable, "src/a.ts", 2)
                        .with_value_role("Local"),
                ])
                .unwrap();
            store.commit_batch().unwrap();
            // The slot sits exactly on the query; the real symbol is close behind.
            store
                .set_embedding(&SymbolId("slot".to_string()), &qvec)
                .unwrap();
            let mut near = qvec.clone();
            near[0] += 0.5;
            store
                .set_embedding(&SymbolId("real".to_string()), &near)
                .unwrap();
            store
        };
        let store = build();
        let tool = SemanticSearch::with_hash_embedder(build());
        let res = tool
            .invoke(&store, &json!({"query": query, "k": 1}))
            .unwrap();
        let symbols: Vec<&str> = res.content["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["symbol"].as_str().unwrap())
            .collect();
        assert_eq!(
            symbols,
            vec!["real"],
            "{} {:?}",
            res.content,
            res.diagnostics
        );
    }

    #[test]
    fn semantic_search_tool_missing_query_returns_diagnostic() {
        let store = embed_fixture();
        let vs_store = embed_fixture();
        let tool = SemanticSearch::with_hash_embedder(vs_store);
        let res = tool.invoke(&store, &json!({})).unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap_or(0), 0);
        assert!(
            res.diagnostics.iter().any(|d| d.contains("SemanticSearch")),
            "diagnostic must name the tool"
        );
    }

    #[test]
    fn semantic_search_tool_empty_store_returns_empty_not_error() {
        let store = MemStore::new();
        let vs_store = MemStore::new();
        let tool = SemanticSearch::with_hash_embedder(vs_store);
        let res = tool
            .invoke(&store, &json!({"query": "anything", "k": 5}))
            .unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap_or(0), 0);
        // R1: must be Ok, never Err.
    }

    // ── budget_context ───────────────────────────────────────────────────────

    #[test]
    fn test_budget_context_empty_budget() {
        let store = fixture_store();
        let result = budget_context(&store, "middle_fn", 0).unwrap();
        assert!(result.is_empty(), "max_chars=0 must return empty vec");
    }

    #[test]
    fn test_budget_context_no_symbol() {
        let store = fixture_store();
        let result = budget_context(&store, "does_not_exist_xyz_abc", 4096).unwrap();
        assert!(
            result.is_empty(),
            "unknown symbol name must return empty vec"
        );
    }

    #[test]
    fn test_budget_context_within_budget() {
        let store = fixture_store();
        // "middle_fn" has caller (caller_fn) and callee (leaf_fn) — both should appear.
        let result = budget_context(&store, "middle_fn", 4096).unwrap();
        let names: Vec<&str> = result.iter().map(|n| n.name.as_str()).collect();
        assert!(
            names.contains(&"caller_fn") || names.contains(&"leaf_fn"),
            "at least one neighbor of middle_fn must appear in context; got {names:?}"
        );
        assert!(
            !names.contains(&"middle_fn"),
            "seed node must not appear in its own context"
        );
    }

    // ── RulesInventory ───────────────────────────────────────────────────────

    fn make_invoked_by_edge(src: &str, tgt: &str) -> Edge {
        Edge::new(
            SymbolId(src.to_string()),
            SymbolId(tgt.to_string()),
            EdgeKind::InvokedBy,
            ResolutionTier::Parsed,
            "test-fixture",
        )
    }

    #[test]
    fn rules_inventory_finds_ruleset_and_invoking_code() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node(
                    "rs::engine",
                    "PricingRules",
                    NodeKind::RuleSet,
                    "rules/pricing.drl",
                    1,
                ),
                make_node(
                    "app::run_pricing",
                    "run_pricing",
                    NodeKind::Function,
                    "src/pricing_service.rs",
                    42,
                ),
            ])
            .unwrap();
        store
            .upsert_edges(&[make_invoked_by_edge("app::run_pricing", "rs::engine")])
            .unwrap();
        store.commit_batch().unwrap();

        let tool = RulesInventory;
        let res = tool.invoke(&store, &json!({})).unwrap();

        // One engine returned.
        let engines = res.content["engines"].as_array().unwrap();
        assert_eq!(engines.len(), 1, "exactly one RuleSet expected");
        let engine = &engines[0];
        assert_eq!(engine["name"].as_str().unwrap(), "PricingRules");
        assert_eq!(engine["kind"].as_str().unwrap(), "rule_set");
        assert_eq!(engine["file"].as_str().unwrap(), "rules/pricing.drl");

        // The invoking function appears in `invoked_by`.
        let invoked_by = engine["invoked_by"].as_array().unwrap();
        assert!(
            invoked_by
                .iter()
                .any(|v| v.as_str() == Some("app::run_pricing")),
            "invoking symbol must appear in invoked_by; got {invoked_by:?}"
        );
    }

    #[test]
    fn rules_inventory_empty_store_returns_empty_not_error() {
        let store = MemStore::new();
        let tool = RulesInventory;
        let res = tool.invoke(&store, &json!({})).unwrap();

        assert_eq!(res.content["total"].as_u64().unwrap(), 0);
        let engines = res.content["engines"].as_array().unwrap();
        assert!(engines.is_empty());
        // Diagnostic must mention RulesInventory (coverage note per R3).
        assert!(
            res.diagnostics.iter().any(|d| d.contains("RulesInventory")),
            "diagnostic must name the tool when no engines found"
        );
    }

    #[test]
    fn rules_inventory_ruleset_with_no_invokers() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[make_node(
                "rs::orphan",
                "OrphanRules",
                NodeKind::RuleSet,
                "rules/orphan.drl",
                1,
            )])
            .unwrap();
        store.commit_batch().unwrap();

        let tool = RulesInventory;
        let res = tool.invoke(&store, &json!({})).unwrap();

        let engines = res.content["engines"].as_array().unwrap();
        assert_eq!(engines.len(), 1);
        let invoked_by = engines[0]["invoked_by"].as_array().unwrap();
        assert!(
            invoked_by.is_empty(),
            "no InvokedBy edges → invoked_by must be empty"
        );
    }

    /// arch-R2 blindness fix: individual Rule nodes must be COUNTED (grouped vs ungrouped), and
    /// ungrouped ones must produce a diagnostic pointing at rules.recall — previously the tool
    /// ignored `NodeKind::Rule` entirely while its description claimed "(RuleSet, Rule)".
    #[test]
    fn rules_inventory_counts_rule_nodes_grouped_and_ungrouped() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node(
                    "rs::pricing",
                    "PricingRules",
                    NodeKind::RuleSet,
                    "rules/pricing.drl",
                    1,
                ),
                make_node(
                    "rule::grouped",
                    "grouped_rule",
                    NodeKind::Rule,
                    "rules/pricing.drl",
                    5,
                ),
                make_node(
                    "rule::ungrouped",
                    "PAT-001",
                    NodeKind::Rule,
                    "conformance_rule/PAT-001",
                    0,
                ),
            ])
            .unwrap();
        // RuleSet --Contains--> grouped rule.
        store
            .upsert_edges(&[Edge::new(
                SymbolId("rs::pricing".to_string()),
                SymbolId("rule::grouped".to_string()),
                EdgeKind::Contains,
                ResolutionTier::Parsed,
                "test-fixture",
            )])
            .unwrap();
        store.commit_batch().unwrap();

        let res = RulesInventory.invoke(&store, &json!({})).unwrap();

        let rule_nodes = &res.content["rule_nodes"];
        assert_eq!(rule_nodes["total"].as_u64().unwrap(), 2);
        assert_eq!(rule_nodes["in_rule_sets"].as_u64().unwrap(), 1);
        assert_eq!(rule_nodes["ungrouped"].as_u64().unwrap(), 1);
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.contains("ungrouped Rule node") && d.contains("rules.recall")),
            "ungrouped rules must be reported with a pointer to rules.recall; got {:?}",
            res.diagnostics
        );
    }

    // ── DoD-A8: R4 < 25K char ceiling on RankHotspots / Communities / Lineage ──
    //
    // Each test builds a WIDE graph whose untruncated payload would exceed 25K chars, invokes the
    // tool, and asserts BOTH: (1) the serialized `content` is < 25,000 chars, and (2) a truncation
    // diagnostic is present when the cap bites. The falsifier each defeats is a >25K payload on a
    // large repo. A paired "narrow graph" assertion proves the cap does NOT fire spuriously (no
    // truncation diag, full result) on a small graph — the cap is data-driven, not unconditional.

    /// Long ids + long file paths make each row fat, so a few hundred rows blow past 25K chars.
    fn wide_node(i: usize) -> Node {
        // ~120-char id + ~80-char path per node → ~hundreds of chars per serialized row.
        let id = format!(
            "crate::very::deeply::nested::module::path::segment::number::{i:05}::symbol_with_a_long_descriptive_name_{i:05}"
        );
        let name = format!("a_long_descriptive_function_name_number_{i:05}");
        let file = format!("src/very/deeply/nested/module/path/segment/file_{i:05}.rs");
        make_node(&id, &name, NodeKind::Function, &file, (i % 1000) as u32)
    }

    fn wide_id(i: usize) -> String {
        format!(
            "crate::very::deeply::nested::module::path::segment::number::{i:05}::symbol_with_a_long_descriptive_name_{i:05}"
        )
    }

    /// R4 ceiling — RankHotspots. Build a wide hub graph (N callers → 1 core) so PageRank ranks
    /// every node, then cap with a high `limit` so the char budget (not `limit`) is the binding cap.
    #[test]
    fn rank_hotspots_caps_output_under_25k_chars_with_diag() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let n = 400usize;
        let mut nodes: Vec<Node> = (0..n).map(wide_node).collect();
        nodes.push(make_node(
            "core",
            "core_fn",
            NodeKind::Function,
            "src/core.rs",
            1,
        ));
        store.upsert_nodes(&nodes).unwrap();
        let edges: Vec<Edge> = (0..n)
            .map(|i| make_call_edge(&wide_id(i), "core"))
            .collect();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();

        let tool = RankHotspots;
        // limit=200 (the max) → 201 nodes ranked, but only ≤200 returned; wide rows still exceed 25K.
        let res = tool.invoke(&store, &json!({ "limit": 200 })).unwrap();

        let payload = serde_json::to_string(&res.content).unwrap();
        assert!(
            payload.len() < R4_CHAR_BUDGET,
            "RankHotspots payload must be < {R4_CHAR_BUDGET} chars, got {}",
            payload.len()
        );
        assert_eq!(
            res.content["truncated"],
            json!(true),
            "must report truncation"
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.contains("truncated") && d.contains("R4")),
            "a truncation diagnostic must be present when capped; got {:?}",
            res.diagnostics
        );
    }

    /// Falsifier guard — a narrow graph must NOT trigger the R4 cap (no truncation diag, full list).
    #[test]
    fn rank_hotspots_no_truncation_on_narrow_graph() {
        let store = fixture_store(); // 3 short-named nodes
        let tool = RankHotspots;
        let res = tool.invoke(&store, &json!({ "limit": 200 })).unwrap();
        let payload = serde_json::to_string(&res.content).unwrap();
        assert!(payload.len() < R4_CHAR_BUDGET);
        assert_eq!(
            res.content["truncated"],
            json!(false),
            "narrow graph must not truncate"
        );
        assert!(
            !res.diagnostics.iter().any(|d| d.contains("R4 budget")),
            "no R4 truncation diag on a narrow graph; got {:?}",
            res.diagnostics
        );
        assert_eq!(
            res.content["total"].as_u64().unwrap(),
            3,
            "all 3 nodes ranked"
        );
    }

    /// R4 ceiling — Lineage. Build a star where `root` depends on N wide-named leaves (root → leaf).
    /// Lineage walks Dependencies from `root`, so all N leaves are dependencies; wide rows exceed 25K.
    #[test]
    fn lineage_caps_output_under_25k_chars_with_diag() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let n = 400usize;
        let mut nodes: Vec<Node> = (0..n).map(wide_node).collect();
        nodes.push(make_node(
            "root",
            "root_fn",
            NodeKind::Function,
            "src/root.rs",
            1,
        ));
        store.upsert_nodes(&nodes).unwrap();
        // root → leaf_i (root depends on each leaf): Dependencies direction reaches all leaves.
        let edges: Vec<Edge> = (0..n)
            .map(|i| make_call_edge("root", &wide_id(i)))
            .collect();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();

        let tool = Lineage;
        let res = tool
            .invoke(&store, &json!({ "symbol": "root", "depth": 24 }))
            .unwrap();

        let payload = serde_json::to_string(&res.content).unwrap();
        assert!(
            payload.len() < R4_CHAR_BUDGET,
            "Lineage payload must be < {R4_CHAR_BUDGET} chars, got {}",
            payload.len()
        );
        assert_eq!(
            res.content["truncated"],
            json!(true),
            "must report truncation"
        );
        assert!(
            res.diagnostics.iter().any(|d| d.contains("pass `cursor`")),
            "a partial page must name its cursor; got {:?}",
            res.diagnostics
        );
    }

    /// Falsifier guard — a narrow graph must NOT trigger Lineage's R4 cap.
    #[test]
    fn lineage_no_truncation_on_narrow_graph() {
        let store = fixture_store(); // caller → middle → leaf
        let tool = Lineage;
        // Lineage from `caller` reaches middle + leaf (2 deps), tiny payload.
        let res = tool
            .invoke(&store, &json!({ "symbol": "caller", "depth": 24 }))
            .unwrap();
        let payload = serde_json::to_string(&res.content).unwrap();
        assert!(payload.len() < R4_CHAR_BUDGET);
        assert_eq!(
            res.content["truncated"],
            json!(false),
            "narrow graph must not truncate"
        );
        assert!(
            !res.diagnostics.iter().any(|d| d.contains("pass `cursor`")),
            "no R4 truncation diag on a narrow graph; got {:?}",
            res.diagnostics
        );
        assert_eq!(res.content["total"].as_u64().unwrap(), 2, "middle + leaf");
    }

    /// R4 ceiling — Communities. Build many disjoint wide-named triangles (each a size-3 community)
    /// so the summary list (≤5 top_symbols + ≤3 files per row) exceeds 25K chars across communities.
    #[test]
    fn communities_caps_output_under_25k_chars_with_diag() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let groups = 300usize;
        let mut nodes: Vec<Node> = Vec::new();
        let mut edges: Vec<Edge> = Vec::new();
        for g in 0..groups {
            let a = wide_id(g * 3);
            let b = wide_id(g * 3 + 1);
            let c = wide_id(g * 3 + 2);
            nodes.push(wide_node(g * 3));
            nodes.push(wide_node(g * 3 + 1));
            nodes.push(wide_node(g * 3 + 2));
            // Triangle (fully connected) → a tight modularity community of size 3, disjoint from
            // every other group (no cross-group edges).
            edges.push(make_call_edge(&a, &b));
            edges.push(make_call_edge(&b, &c));
            edges.push(make_call_edge(&c, &a));
        }
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();

        let tool = Communities;
        // limit=200 (max) → up to 200 community rows; wide top_symbols/dominant_files exceed 25K.
        let res = tool
            .invoke(&store, &json!({ "limit": 200, "min_size": 2 }))
            .unwrap();

        let payload = serde_json::to_string(&res.content).unwrap();
        assert!(
            payload.len() < R4_CHAR_BUDGET,
            "Communities payload must be < {R4_CHAR_BUDGET} chars, got {}",
            payload.len()
        );
        assert_eq!(
            res.content["truncated"],
            json!(true),
            "must report truncation"
        );
        assert!(
            res.diagnostics.iter().any(|d| d.contains("R4 budget")),
            "a char-budget truncation diagnostic must be present when capped; got {:?}",
            res.diagnostics
        );
    }

    /// Falsifier guard — a narrow graph (one small community) must NOT trigger Communities' R4 cap.
    #[test]
    fn communities_no_truncation_on_narrow_graph() {
        // One triangle → exactly one size-3 community, tiny payload.
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("a", "a_fn", NodeKind::Function, "src/a.rs", 1),
                make_node("b", "b_fn", NodeKind::Function, "src/b.rs", 2),
                make_node("c", "c_fn", NodeKind::Function, "src/c.rs", 3),
            ])
            .unwrap();
        store
            .upsert_edges(&[
                make_call_edge("a", "b"),
                make_call_edge("b", "c"),
                make_call_edge("c", "a"),
            ])
            .unwrap();
        store.commit_batch().unwrap();

        let tool = Communities;
        let res = tool
            .invoke(&store, &json!({ "limit": 200, "min_size": 2 }))
            .unwrap();
        let payload = serde_json::to_string(&res.content).unwrap();
        assert!(payload.len() < R4_CHAR_BUDGET);
        assert_eq!(
            res.content["truncated"],
            json!(false),
            "narrow graph must not truncate"
        );
        assert!(
            !res.diagnostics.iter().any(|d| d.contains("R4 budget")),
            "no R4 truncation diag on a narrow graph; got {:?}",
            res.diagnostics
        );
    }

    // ── Lane relative-imports S4: contains-aware File transit rule + File-start R4 bound ──

    fn make_edge(src: &str, tgt: &str, kind: EdgeKind) -> Edge {
        Edge::new(
            SymbolId(src.to_string()),
            SymbolId(tgt.to_string()),
            kind,
            ResolutionTier::Parsed,
            "test-fixture",
        )
    }

    /// FileA{g} calls FileB{f}. The dependent SET of `f` must be identical with and without
    /// the A→B Imports edge (and the A→ImportNode edge): {g, FileB, FileA} — exact
    /// pre-File→File-edge parity including the caller-container File (FEAS-1). File-row depths
    /// are deliberately NOT asserted (an import edge may shorten a File's min-depth), and the
    /// confidence block is deliberately NOT asserted equal (transit edges enter the stats by
    /// design, BR-4).
    #[test]
    fn blast_radius_unchanged_when_only_import_edges_added() {
        let build = |with_import_edges: bool| -> MemStore {
            let mut store = MemStore::new();
            store.begin_batch().unwrap();
            store
                .upsert_nodes(&[
                    make_node("f", "f_fn", NodeKind::Function, "b.ts", 1),
                    make_node("g", "g_fn", NodeKind::Function, "a.ts", 1),
                    make_node("file:a.ts", "a.ts", NodeKind::File, "a.ts", 0),
                    make_node("file:b.ts", "b.ts", NodeKind::File, "b.ts", 0),
                    make_node("import:./b", "./b", NodeKind::Import, "a.ts", 1),
                ])
                .unwrap();
            let mut edges = vec![
                make_edge("g", "f", EdgeKind::Calls),
                make_edge("file:b.ts", "f", EdgeKind::Contains),
                make_edge("file:a.ts", "g", EdgeKind::Contains),
                make_edge("file:a.ts", "import:./b", EdgeKind::Imports),
            ];
            if with_import_edges {
                edges.push(make_edge("file:a.ts", "file:b.ts", EdgeKind::Imports));
            }
            store.upsert_edges(&edges).unwrap();
            store.commit_batch().unwrap();
            store
        };

        let dependents_of_f = |store: &MemStore| -> std::collections::BTreeSet<String> {
            let res = BlastRadius
                .invoke(store, &json!({ "symbol": "f" }))
                .unwrap();
            res.content["dependents"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["symbol"].as_str().unwrap().to_string())
                .collect()
        };

        let without = dependents_of_f(&build(false));
        let with = dependents_of_f(&build(true));
        let expected: std::collections::BTreeSet<String> = ["g", "file:a.ts", "file:b.ts"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            without, expected,
            "HEAD shape: caller + both containing files"
        );
        assert_eq!(
            with, without,
            "adding ONLY import edges must not change a symbol's dependent set"
        );
    }

    /// A transit importer file (reachable only through File→File Imports) is cut from a symbol
    /// start's dependents, with the loud diagnostic present.
    #[test]
    fn blast_radius_symbol_start_cuts_transit_files_with_diagnostic() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("f", "f_fn", NodeKind::Function, "b.ts", 1),
                make_node("file:b.ts", "b.ts", NodeKind::File, "b.ts", 0),
                make_node("file:t.ts", "t.ts", NodeKind::File, "t.ts", 0),
            ])
            .unwrap();
        store
            .upsert_edges(&[
                make_edge("file:b.ts", "f", EdgeKind::Contains),
                make_edge("file:t.ts", "file:b.ts", EdgeKind::Imports),
            ])
            .unwrap();
        store.commit_batch().unwrap();

        let res = BlastRadius
            .invoke(&store, &json!({ "symbol": "f" }))
            .unwrap();
        let ids: Vec<&str> = res.content["dependents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["symbol"].as_str().unwrap())
            .collect();
        assert!(
            ids.contains(&"file:b.ts"),
            "own containing file kept: {ids:?}"
        );
        assert!(
            !ids.contains(&"file:t.ts"),
            "import-transit file must be cut: {ids:?}"
        );
        assert!(
            res.diagnostics.iter().any(|d| d.contains("File transit")),
            "the cut must be loud (R7/R3): {:?}",
            res.diagnostics
        );
    }

    /// A File start returns its importing files — that is the feature (garden's file-path
    /// blast-radius; review engine defect #8 turns from inert to working).
    #[test]
    fn blast_radius_of_a_file_lists_importing_files() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                make_node("file:b.ts", "b.ts", NodeKind::File, "b.ts", 0),
                make_node("file:a.ts", "a.ts", NodeKind::File, "a.ts", 0),
                make_node("file:t.ts", "t.ts", NodeKind::File, "t.ts", 0),
            ])
            .unwrap();
        store
            .upsert_edges(&[
                make_edge("file:a.ts", "file:b.ts", EdgeKind::Imports),
                make_edge("file:t.ts", "file:a.ts", EdgeKind::Imports),
            ])
            .unwrap();
        store.commit_batch().unwrap();

        let res = BlastRadius
            .invoke(&store, &json!({ "symbol": "file:b.ts" }))
            .unwrap();
        let ids: Vec<&str> = res.content["dependents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["symbol"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"file:a.ts"), "direct importer: {ids:?}");
        assert!(ids.contains(&"file:t.ts"), "transitive importer: {ids:?}");
    }

    /// R4 ceiling on the lane's own feature: a File start with wide importer fan-in stays
    /// under 25K chars with the truncation diagnostic present (mirrors DoD-A8, BR-2).
    #[test]
    fn blast_radius_file_start_output_capped_under_r4() {
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let n = 400usize;
        let mut nodes: Vec<Node> = (0..n)
            .map(|i| {
                let file = format!("src/very/deeply/nested/module/path/importer_{i:05}.ts");
                make_node(&format!("file:{file}"), &file, NodeKind::File, &file, 0)
            })
            .collect();
        nodes.push(make_node(
            "file:hub.ts",
            "hub.ts",
            NodeKind::File,
            "hub.ts",
            0,
        ));
        store.upsert_nodes(&nodes).unwrap();
        let edges: Vec<Edge> = (0..n)
            .map(|i| {
                let file = format!("src/very/deeply/nested/module/path/importer_{i:05}.ts");
                make_edge(&format!("file:{file}"), "file:hub.ts", EdgeKind::Imports)
            })
            .collect();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();

        let res = BlastRadius
            .invoke(&store, &json!({ "symbol": "file:hub.ts" }))
            .unwrap();
        let payload = serde_json::to_string(&res.content).unwrap();
        assert!(
            payload.len() < R4_CHAR_BUDGET,
            "File-start BlastRadius payload must be < {R4_CHAR_BUDGET} chars, got {}",
            payload.len()
        );
        assert_eq!(res.content["truncated"], json!(true));
        assert!(
            res.diagnostics.iter().any(|d| d.contains("pass `cursor`")),
            "a partial page names its cursor: {:?}",
            res.diagnostics
        );

        // #279: the pages join into the whole answer, every one under the budget.
        let mut seen = std::collections::BTreeSet::new();
        let mut cursor = Value::Null;
        let mut pages = 0;
        loop {
            let res = BlastRadius
                .invoke(
                    &store,
                    &json!({ "symbol": "file:hub.ts", "cursor": cursor }),
                )
                .unwrap();
            pages += 1;
            assert!(serde_json::to_string(&res.content).unwrap().len() < R4_CHAR_BUDGET);
            assert_eq!(
                res.content["total"],
                json!(n),
                "total counts the whole answer"
            );
            for d in res.content["dependents"].as_array().unwrap() {
                assert!(
                    seen.insert(d["symbol"].as_str().unwrap().to_string()),
                    "row repeated"
                );
            }
            cursor = res.content["next_cursor"].clone();
            assert_eq!(res.content["truncated"], json!(cursor.is_string()));
            if cursor.is_null() {
                break;
            }
            assert!(pages < 100, "paging must terminate");
        }
        assert!(pages >= 2, "the fixture overflows one page");
        assert_eq!(seen.len(), n, "every importer is retrievable");
    }

    /// #279 review: a page's diagnostics are measured, not guessed. A start node with a very long
    /// name (repeated by the coverage note) still gets pages whose content plus diagnostics fit.
    #[test]
    fn blast_radius_pages_fit_with_a_long_start_name() {
        let long = "n".repeat(30_000);
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let mut nodes = vec![make_node("hub", &long, NodeKind::Function, "hub.rs", 0)];
        let mut edges = Vec::new();
        for i in 0..600 {
            let id = format!("caller_{i:04}");
            nodes.push(make_node(&id, &id, NodeKind::Function, "c.rs", i));
            edges.push(make_call_edge(&id, "hub"));
        }
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();
        let mut cursor = Value::Null;
        let mut seen = 0;
        for _ in 0..100 {
            let res = BlastRadius
                .invoke(&store, &json!({"symbol": "hub", "cursor": cursor}))
                .unwrap();
            let received = serde_json::to_string(&res.content).unwrap().len()
                + res.diagnostics.iter().map(|d| d.len() + 1).sum::<usize>();
            assert!(
                received <= R4_CHAR_BUDGET,
                "a page delivers {received} chars"
            );
            seen += res.content["dependents"].as_array().unwrap().len();
            cursor = res.content["next_cursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        assert!(
            cursor.is_null() && seen == 600,
            "every caller arrives: {seen}"
        );
    }

    /// #279 review: an empty answer for a very long id still fits, diagnostics included.
    #[test]
    fn empty_answers_for_a_long_id_fit_the_budget() {
        let store = MemStore::new();
        let id = "x".repeat(30_000);
        for res in [
            Lineage.invoke(&store, &json!({"symbol": id})).unwrap(),
            BlastRadius.invoke(&store, &json!({"symbol": id})).unwrap(),
        ] {
            let received = serde_json::to_string(&res.content).unwrap().len()
                + res.diagnostics.iter().map(|d| d.len() + 1).sum::<usize>();
            assert!(received <= R4_CHAR_BUDGET, "{received} chars");
            assert_eq!(res.content["next_cursor"], Value::Null);
        }
    }

    /// #279: paging returns every row the bounded walk produced; it never claims more. A chain
    /// deeper than the depth ceiling ends with `next_cursor: null` but still `truncated: true` and
    /// `depth_horizon_reached: true`, so a caller can tell "all pages read" from "whole graph".
    #[test]
    fn a_walk_cut_at_the_ceiling_stays_truncated_after_the_last_page() {
        let len = 30usize;
        let mut store = MemStore::new();
        store.begin_batch().unwrap();
        let nodes: Vec<Node> = (0..=len)
            .map(|i| {
                make_node(
                    &format!("n{i}"),
                    &format!("n{i}"),
                    NodeKind::Function,
                    "c.rs",
                    i as u32,
                )
            })
            .collect();
        let edges: Vec<Edge> = (0..len)
            .map(|i| make_call_edge(&format!("n{i}"), &format!("n{}", i + 1)))
            .collect();
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();
        let res = Lineage.invoke(&store, &json!({"symbol": "n0"})).unwrap();
        let c = &res.content;
        assert_eq!(c["searched_depth"], json!(24));
        assert_eq!(c["next_cursor"], Value::Null, "one page holds 24 rows");
        assert_eq!(c["total"], json!(24));
        assert_eq!(c["depth_horizon_reached"], json!(true));
        assert_eq!(
            c["truncated"],
            json!(true),
            "the ceiling cut is never read as complete"
        );
    }

    /// #279 ("I want the full graph"): a `flows_to` Lineage answer wider than one reply pages to
    /// completion. Every consumer and every flow hop arrives exactly once, and every page stays
    /// under the R4 budget. A cursor from before the graph changed is refused, never spliced.
    #[test]
    fn lineage_flows_to_pages_return_every_consumer_and_hop() {
        let n = 300usize;
        let build = |extra: bool| {
            let mut store = MemStore::new();
            store.begin_batch().unwrap();
            let mut nodes = vec![make_node("seed", "seed", NodeKind::Variable, "fan.ts", 0)];
            let mut edges = Vec::new();
            for i in 0..n + usize::from(extra) {
                let id = format!("consumer_with_a_deliberately_long_descriptive_name_{i:04}");
                nodes.push(make_node(
                    &id,
                    &id,
                    NodeKind::Variable,
                    "fan.ts",
                    i as u32 + 1,
                ));
                let mut edge = Edge::new(
                    SymbolId(id.clone()),
                    SymbolId("seed".to_string()),
                    edge_tags::other(edge_tags::FLOWS_TO),
                    ResolutionTier::Parsed,
                    "test-fixture",
                );
                // Low confidence, so every page also carries the R7 diagnostic line.
                edge.confidence = Confidence::new(0.25);
                edges.push(edge);
            }
            store.upsert_nodes(&nodes).unwrap();
            store.upsert_edges(&edges).unwrap();
            store.commit_batch().unwrap();
            store
        };
        let store = build(false);
        let ask = |store: &MemStore, cursor: &Value| {
            Lineage.invoke(
                store,
                &json!({"symbol": "seed", "relation": "flows_to", "depth": 1, "cursor": cursor}),
            )
        };
        let (mut deps, mut hops) = (
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        );
        let mut cursor = Value::Null;
        let mut first_cursor = Value::Null;
        let mut pages = 0;
        loop {
            let res = ask(&store, &cursor).unwrap();
            pages += 1;
            let c = &res.content;
            // R4 covers what the agent receives: the content block plus the diagnostics.
            let received = serde_json::to_string(c).unwrap().len()
                + res.diagnostics.iter().map(|d| d.len() + 1).sum::<usize>();
            assert!(
                received <= R4_CHAR_BUDGET,
                "page {pages} delivers {received} chars"
            );
            assert_eq!(c["total"], json!(n), "total counts the whole answer");
            for d in c["dependencies"].as_array().unwrap() {
                assert!(deps.insert(d["symbol"].as_str().unwrap().to_string()));
            }
            for h in c["flows"].as_array().unwrap() {
                let hop = (
                    h["producer"].as_str().unwrap().to_string(),
                    h["consumer"].as_str().unwrap().to_string(),
                );
                assert!(hops.insert(hop), "hop repeated");
            }
            cursor = c["next_cursor"].clone();
            assert_eq!(c["truncated"], json!(cursor.is_string()));
            if first_cursor.is_null() {
                first_cursor = cursor.clone();
            }
            if cursor.is_null() {
                break;
            }
            assert!(pages < 100, "paging must terminate");
        }
        assert!(pages >= 2, "the fixture overflows one page");
        assert_eq!(deps.len(), n, "every consumer is retrievable");
        assert_eq!(hops.len(), n, "every flow hop is retrievable");
        // The graph changed after page 1 was issued: its cursor is refused.
        assert!(ask(&build(true), &first_cursor).is_err());
        // A cursor from another query is refused too.
        assert!(
            Lineage
                .invoke(
                    &store,
                    &json!({"symbol": "seed", "relation": "flows_to", "depth": 2, "cursor": first_cursor}),
                )
                .is_err()
        );
    }

    // annotation_json shape: every spec field present; `advisory` computed from `type`; the
    //    evidence envelope rides along so `ts` (write time) is never the only clock (#204).
    #[test]
    fn annotation_json_carries_advisory_flag() {
        let assume = Annotation::new("assumption", "k", "v")
            .with_confidence(0.7)
            .with_provenance("manual")
            .with_author("alice")
            .with_source_type("static-analysis")
            .with_extraction_method("scip-rust@0.3")
            .with_last_verified(1_700_000_000);
        let j = annotation_json(&assume);
        assert_eq!(j["source_type"], json!("static-analysis"));
        assert_eq!(j["extraction_method"], json!("scip-rust@0.3"));
        assert_eq!(j["last_verified"], json!(1_700_000_000));
        // Never-verified is an explicit 0, not an absent key a reader backfills from `ts`.
        assert_eq!(
            annotation_json(&Annotation::note("k", "v"))["last_verified"],
            json!(0)
        );
        assert_eq!(j["type"], json!("assumption"));
        assert_eq!(j["key"], json!("k"));
        assert_eq!(j["value"], json!("v"));
        assert_eq!(j["confidence"], json!(0.7));
        assert_eq!(j["provenance"], json!("manual"));
        assert_eq!(j["author"], json!("alice"));
        assert_eq!(j["advisory"], json!(true), "assumption is advisory");

        // A note is NOT advisory; a custom type is NOT advisory.
        assert_eq!(
            annotation_json(&Annotation::note("k", "v"))["advisory"],
            json!(false)
        );
        assert_eq!(
            annotation_json(&Annotation::new("adr-ref", "k", "v"))["advisory"],
            json!(false),
            "custom type is not advisory"
        );
        // A question IS advisory.
        assert_eq!(
            annotation_json(&Annotation::new("question", "k", "v"))["advisory"],
            json!(true)
        );
    }

    // annotation_summary: exact count, per-type tally, has_advisory.
    #[test]
    fn annotation_summary_is_exact() {
        let anns = vec![
            Annotation::note("a", "1"),
            Annotation::note("b", "2"),
            Annotation::new("assumption", "c", "3"),
        ];
        let s = annotation_summary(&anns);
        assert_eq!(s["count"], json!(3), "count is the true total");
        assert_eq!(s["by_type"]["note"], json!(2));
        assert_eq!(s["by_type"]["assumption"], json!(1));
        assert_eq!(s["has_advisory"], json!(true), "an assumption is present");

        let none = annotation_summary(&[]);
        assert_eq!(none["count"], json!(0));
        assert_eq!(none["has_advisory"], json!(false));
    }

    // R4 cap: advisory-class first, then ts desc, truncated to 20; summary count stays TRUE.
    // (Moved from the CLI's source_bundle tests with the helpers it pinned.)
    #[test]
    fn payload_annotations_rank_advisory_first_then_ts_desc_and_truncate() {
        // 25 annotations, ts = index; the two OLDEST are questions, so advisory-first is
        // observable distinct from pure recency.
        let anns: Vec<Annotation> = (0..25i64)
            .map(|i| {
                let ty = if i < 2 { "question" } else { "note" };
                let mut a = Annotation::new(ty, format!("k{i}"), format!("v{i}"));
                a.ts = i;
                a
            })
            .collect();
        assert_eq!(
            annotation_summary(&anns)["count"],
            json!(25),
            "summary is the true total"
        );

        let items = payload_annotations_json(&anns);
        assert_eq!(items.len(), MAX_PAYLOAD_ANNOTATIONS, "capped to 20");
        let ts: Vec<i64> = items.iter().map(|i| i["ts"].as_i64().unwrap()).collect();
        assert_eq!(
            &ts[..3],
            &[1, 0, 24],
            "advisory (ts desc) first, then the newest note"
        );
        assert!(
            ts[2..].iter().all(|&t| t >= 7),
            "the oldest notes (ts 2..6) were dropped by the cap"
        );
    }

    // Under the cap the SAME rank applies: the order must not flip when an entity crosses 20,
    // and the MCP and CLI payloads must agree (they used to: insertion order vs ranked).
    #[test]
    fn payload_annotations_rank_under_the_cap_too() {
        let anns: Vec<Annotation> = [("note", 10), ("assumption", 5), ("note", 30)]
            .into_iter()
            .map(|(ty, ts)| {
                let mut a = Annotation::new(ty, format!("k{ts}"), "v");
                a.ts = ts;
                a
            })
            .collect();
        let ts: Vec<i64> = payload_annotations_json(&anns)
            .iter()
            .map(|i| i["ts"].as_i64().unwrap())
            .collect();
        assert_eq!(
            ts,
            vec![5, 30, 10],
            "advisory first, then ts desc — not insertion order"
        );
    }

    /// #358: a name miss on every name-addressed tool is `resolved: false` with ranked
    /// suggestions and the one `NAME-MISS:` line — never a bare empty answer, never `Err` (R1),
    /// and never an answer computed from a suggestion (R7).
    #[test]
    fn name_misses_are_labelled_with_suggestions_on_every_name_addressed_tool() {
        let store = fixture_store();
        let assert_miss = |tool: &str, res: &RetrievalResult, query: &str, want: &str| {
            assert_eq!(
                res.content["resolved"],
                json!(false),
                "{tool}: {}",
                res.content
            );
            assert_eq!(res.content["query"], json!(query), "{tool}");
            assert_eq!(
                res.content["suggestions"][0]["name"],
                json!(want),
                "{tool}: {}",
                res.content
            );
            assert!(
                res.diagnostics
                    .iter()
                    .any(|d| d.starts_with(&format!("NAME-MISS: '{query}'"))),
                "{tool}: {:?}",
                res.diagnostics
            );
        };

        let r = SearchEntity
            .invoke(&store, &json!({"name": "caler_fn"}))
            .unwrap();
        assert_miss("SearchEntity", &r, "caler_fn", "caller_fn");
        assert_eq!(
            r.content["matches"],
            json!([]),
            "a suggestion is not a match"
        );

        let r = BlastRadius
            .invoke(&store, &json!({"symbol": "caler_fn"}))
            .unwrap();
        assert_miss("BlastRadius", &r, "caler_fn", "caller_fn");
        assert_eq!(r.content["dependents"], json!([]), "usual keys kept");
        assert!(
            !r.diagnostics.iter().any(|d| d.starts_with("coverage:")),
            "no coverage statement for a symbol that does not exist: {:?}",
            r.diagnostics
        );

        let r = Path
            .invoke(&store, &json!({"from": "caller_fn", "to": "lef_fn"}))
            .unwrap();
        assert_miss("Path", &r, "lef_fn", "leaf_fn");
        assert_eq!(r.content["unresolved"], json!("to"));

        let r = ContextPack
            .invoke(&store, &json!({"name": "midle_fn"}))
            .unwrap();
        assert_miss("ContextPack", &r, "midle_fn", "middle_fn");
        assert!(
            !r.diagnostics.iter().any(|d| d.contains("provide 'seeds'")),
            "a miss is not a missing argument: {:?}",
            r.diagnostics
        );
    }

    /// #358: a name no symbol holds but something CALLS (an unresolved reference to it) is a
    /// miss that keeps its coverage note — the unresolved caller is a potential dependent, and a
    /// miss must not hide it.
    #[test]
    fn a_miss_with_unresolved_callers_keeps_the_coverage_note() {
        use wicked_estate_core::{Location, Span, UnresolvedRef};
        let mut store = fixture_store();
        store.begin_batch().unwrap();
        store
            .upsert_unresolved_refs(&[UnresolvedRef::new(
                SymbolId("caller".into()),
                "external_fn",
                EdgeKind::Calls,
                Location::new("src/a.rs", Span::ZERO),
            )])
            .unwrap();
        store.commit_batch().unwrap();
        let r = BlastRadius
            .invoke(&store, &json!({"symbol": "external_fn"}))
            .unwrap();
        assert_eq!(r.content["resolved"], json!(false), "{}", r.content);
        assert_eq!(r.content["unresolved_callers"], json!(1));
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.starts_with("coverage:") && d.contains("1 unresolved call(s)")),
            "{:?}",
            r.diagnostics
        );
    }

    /// #358: a RESOLVED symbol with no dependents says `resolved: true` and keeps its coverage
    /// note — the distinction a miss used to erase.
    #[test]
    fn a_resolved_leaf_is_not_a_miss() {
        let store = fixture_store();
        let r = BlastRadius
            .invoke(&store, &json!({"symbol": "caller"}))
            .unwrap();
        assert_eq!(r.content["resolved"], json!(true), "{}", r.content);
        assert_eq!(r.content["dependents"], json!([]));
        assert!(r.content.get("suggestions").is_none());
        assert!(
            r.diagnostics.iter().any(|d| d.starts_with("coverage:")),
            "{:?}",
            r.diagnostics
        );
        assert!(!r.diagnostics.iter().any(|d| d.starts_with("NAME-MISS")));
        let r = SearchEntity
            .invoke(&store, &json!({"name": "caller_fn"}))
            .unwrap();
        assert_eq!(r.content["resolved"], json!(true));
        let r = Path
            .invoke(&store, &json!({"from": "caller_fn", "to": "leaf_fn"}))
            .unwrap();
        assert_eq!(r.content["resolved"], json!(true));
        let r = ContextPack
            .invoke(&store, &json!({"name": "caller_fn"}))
            .unwrap();
        assert_eq!(r.content["resolved"], json!(true), "{}", r.content);
        let r = ContextBundle
            .invoke(&store, &json!({"query": "caller_fn"}))
            .unwrap();
        assert_eq!(r.content["resolved"], json!(true), "{}", r.content);
        // `limit: 0` asks for no rows; it does not make an indexed name a miss.
        let r = SearchEntity
            .invoke(&store, &json!({"name": "caller_fn", "limit": 0}))
            .unwrap();
        assert_eq!(r.content["resolved"], json!(true), "{}", r.content);
        assert!(!r.diagnostics.iter().any(|d| d.starts_with("NAME-MISS")));
    }

    /// wicked-estate#754: a name miss whose suggestion read FAILS is that store error, never a
    /// miss with no suggestions (an answer built past a failed read). A plain miss stays `Ok` (R1).
    #[test]
    fn a_failed_suggestion_read_is_the_store_error_not_an_empty_miss() {
        use wicked_estate_store::testing::{Fault, FaultyStore};
        let cases: Vec<(&str, Box<dyn RetrievalTool>, Value)> = vec![
            (
                "SearchEntity",
                Box::new(SearchEntity),
                json!({"name": "caler_fn"}),
            ),
            (
                "TraverseGraph",
                Box::new(TraverseGraph),
                json!({"symbol": "caler_fn"}),
            ),
            (
                "Path",
                Box::new(Path),
                json!({"from": "caller_fn", "to": "lef_fn"}),
            ),
            (
                "BlastRadius",
                Box::new(BlastRadius),
                json!({"symbol": "caler_fn"}),
            ),
            ("Lineage", Box::new(Lineage), json!({"symbol": "caler_fn"})),
            (
                "ContextPack",
                Box::new(ContextPack),
                json!({"name": "midle_fn"}),
            ),
            (
                "ContextBundle query",
                Box::new(ContextBundle),
                json!({"query": "caler_fn"}),
            ),
            (
                "ContextBundle symbol",
                Box::new(ContextBundle),
                json!({"symbol": "caler_fn"}),
            ),
        ];
        let want = Fault::error("find_symbols_by_name_prefix").to_string();
        // Every site's outcome, so one run shows each one that answers past the failure.
        let mut answered_ok = Vec::new();
        for (name, tool, req) in cases {
            let (store, fault) = FaultyStore::new(fixture_store());
            fault.fail("find_symbols_by_name_prefix", 0);
            let got = tool.invoke(&store, &req);
            assert!(fault.fired() > 0, "{name}: the suggestion read ran");
            match got {
                Err(e) => assert_eq!(e.to_string(), want, "{name}"),
                Ok(r) => answered_ok.push(format!("{name}: {}", r.content)),
            }
        }
        assert!(
            answered_ok.is_empty(),
            "a failed suggestion read answered Ok: {answered_ok:#?}"
        );
    }

    /// wicked-estate#754: PageRank is the one enrichment that keeps its answer when its read fails
    /// (R1), and it says so: `top_by_pagerank` stays absent and a diagnostic names the error.
    /// NEGATIVE CONTROL: the ranking was dropped with no word of why.
    #[test]
    fn a_failed_ranking_read_is_marked_not_silently_absent() {
        use wicked_estate_store::testing::FaultyStore;
        let (store, fault) = FaultyStore::new(fixture_store());
        fault.fail("all_edges", 0);
        let r = BlastRadius
            .invoke(&store, &json!({"symbol": "leaf_fn"}))
            .expect("ranking is an enrichment: the blast radius still answers");
        assert!(fault.fired() > 0, "the ranking read ran");
        let summary = &r.content["summary"];
        assert!(summary.get("top_by_pagerank").is_none(), "{summary}");
        let want = format!(
            "RANKING-UNAVAILABLE: {}",
            wicked_estate_store::testing::Fault::error("all_edges")
        );
        assert!(
            r.diagnostics.iter().any(|d| d == &want),
            "the diagnostic names the error: {:?}",
            r.diagnostics
        );
    }

    /// #358 (codex review of #367): ContextBundle is the context tool MCP exposes; a seed that
    /// resolves to nothing is a labelled miss there too.
    #[test]
    fn context_bundle_miss_is_labelled_with_suggestions() {
        let store = fixture_store();
        for req in [json!({"query": "caler_fn"}), json!({"symbol": "caler_fn"})] {
            let r = ContextBundle.invoke(&store, &req).unwrap();
            assert_eq!(r.content["resolved"], json!(false), "{req}: {}", r.content);
            assert_eq!(r.content["query"], json!("caler_fn"));
            assert_eq!(
                r.content["suggestions"][0]["name"],
                json!("caller_fn"),
                "{req}"
            );
            assert!(
                r.diagnostics
                    .iter()
                    .any(|d| d.starts_with("NAME-MISS: 'caler_fn'")),
                "{req}: {:?}",
                r.diagnostics
            );
        }
    }
}
