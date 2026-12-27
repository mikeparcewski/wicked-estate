# Engine Contract

Use this contract when implementing a graph store, indexing a new language or
consuming graph results. Start with [the architecture](architecture.md) for an
integration example. For the executable store checks, see
[the conformance suite](../crates/wicked-estate-core/src/conformance.rs#L738)
and [the local store tests](../crates/wicked-estate-store/tests/conformance.rs#L13-L129).

## 1. Edge direction

```
            depends on
   source ───────────────▶ target
 (dependent)            (dependency)
```

- "A **calls** B"  → `Edge { source: A, target: B, kind: Calls }`
- "A **imports** B" → `Edge { source: A, target: B, kind: Imports }`

Therefore:
- **Dependencies of X** (what X needs) = edges where `source == X` → `Direction::Dependencies`.
- **Dependents of X** (who needs X) = edges where `target == X` → `Direction::Dependents`.
- **Blast radius of X** ("what breaks if I change X?") = transitive **dependents** =
  reverse-reachability following edges where `target == X`, then their sources, recursively.
- **Semantic value flow** stores `flows_to` as `EdgeKind::Other("flows_to")` with the same
  invariant: `source` is the consumer and `target` is the producer. A user-facing producer →
  consumer lineage query therefore walks `Direction::Dependents` over only `flows_to` edges. The
  default `Lineage` query remains dependency lineage over `Calls` + `Imports` unless callers opt in
  with `relation = "flows_to"`. What such an edge **claims**, and how we know it, is §3.2.

When following callers, start with the changed symbol as the target.
[The integration example](../crates/wicked-estate/tests/e2e.rs#L16-L65)
checks the caller chain for `util` in a generated project.

## 2. Two-phase pipeline

```
SourceFile → Extractor → Extraction
                         ├─ nodes ───────→ graph store
                         ├─ local_edges ─→ graph store
                         └─ refs ──────────────────────┐
                                                       ▼
Stored nodes in scope → SymbolIndex ───────────────→ Resolver → Edge[]
```

The [indexer](../crates/wicked-estate/src/lib.rs#L4364-L4366) saves nodes and
local edges. It [builds the symbol index](../crates/wicked-estate/src/lib.rs#L542-L550)
from stored nodes in scope. Each [resolver](../crates/wicked-estate-core/src/traits.rs#L71)
receives both the references and that index.

- Extractors are **stateless and per-file** — no cross-file knowledge, so they parallelize.
- `local_edges` are intra-file facts known at parse time (`Contains`, `Defines`) at confidence 1.0.
- Cross-file references are emitted as `UnresolvedRef` (by name + hints) and bound later.
- Resolvers are **swappable**: changing resolution never requires re-parsing.

### 2.1 Unresolved references — the one definition

> A reference is **unresolved** iff no resolver emitted an edge **attributed to it** — an edge
> carrying the reference's exact `(location, kind)` — after per-ref re-resolution of references
> that share `(location, kind)`. One `unresolved_refs` row per unresolved reference (per site).

This is the only place the definition is written out; every other surface cites it.

**How attribution works** (`wicked_estate_resolve::resolve_all_with_coverage`): references are
bucketed once by `(location.file, location.span, kind)`. An output edge with a location binds the
single reference at its exact `(location, kind)`. When several references share one
`(location, kind)` — multi-target heritage clauses (`class C implements A, B`), rules-engine refs
at `Span::ZERO` — a single edge at that key is ambiguous, so the **collision pass** re-runs the
resolver with a single-ref slice for each still-unbound reference of that key and binds the ones
that yield an edge at their `(location, kind)`.

**Resolver contract** (also on the `Resolver` trait doc): a binding edge carries the reference's
exact location **and** kind; an edge with a different kind, or `location: None`, binds nothing
(it is still returned and may survive dedup). `resolve()` must be deterministic per ref —
calling it with a single-ref slice must give that ref's portion of the batch answer — because
the accounting re-runs it per ref for shared-key references.

**Consequences:**

- Repeat sites of a **bound** relationship (the 2nd..Nth call from one function to one target,
  a repeated import of one module) are NOT unresolved. Site multiplicity of a bound relationship
  is **persisted nowhere** — no count, no locations list.
- Every site of an **unbound** relationship keeps its own row (honest, per-site coverage: a name
  with zero candidates — a test framework's `expect` — keeps every row). The persisted row is
  `(from_sym, raw_name, kind, file, line, start_byte, end_byte)` — site identity is byte-exact,
  so two same-line sites (`q(); q();`) are distinguishable in SQL with no on-disk adjudication.
  `start_byte = end_byte = 0` means unknown/synthetic (`Span::ZERO` refs — RulesBridge,
  extra-edge rules — and rows persisted before the byte columns existed carry it legitimately).
- Consumers of this definition: persistence (`index_path` → `upsert_unresolved_refs`), the
  `wicked_estate.resolve.unresolved` telemetry counter, `unresolved_refs_for_name`
  (blast-radius coverage — text CLI, `--json`, and the MCP `BlastRadius` tool), and
  `GraphStats.unresolved_ref_count` (`stats` prints it as `unresolved=N`).

**Computed per resolve pass.** Rows reflect the last pass over each file: changed and deleted
files hit `remove_file` (which drops their unresolved rows) before re-extraction. Exceptions,
all documented:

1. **Unchanged importers/callers** — mostly closed by the back-fill pass (lane
   importer-backfill, #141): when a run (re-)extracts a definition name, parked refs with that
   exact `raw_name` are re-resolved (indexed lookup per name); when a run indexes a NEW file
   path, parked relative-import refs are re-resolved against the File map. A re-resolved row is
   deleted in the same batch that writes its edge; a still-parked row stays put, never
   re-inserted. Extracted and lost structural names both trigger the name lane. For discovered
   plain or `codegraph:` Calls, explicit-relative import scope can be recovered from stored
   source. Recorded explicit scope is validated against the current binding capture because
   older records also attached imports to same-named member calls. Ambiguous or unverifiable
   recorded scopes stay parked with their original deletion key. Only the relevant imports
   entry is recovered; owner IDs, local binding identities and value-flow hints are not copied.
   Exact-name probes do not discover `import-alias:<local>:<original>` solely from a new plain
   export name; those callers still need an edit or full re-index. If both recorded context and
   parseable source are absent, the seven columns cannot recover scope and legacy hintless
   behavior remains. Store read errors propagate. A newly added alternative extension also
   forces direct importers of an existing configured alternative, even without a shared name,
   so incremental Calls and derived flow obey the same file priority as a full index.
2. **`scip` ingest does not prune** — SCIP edges land, but existing `unresolved_refs` rows are
   pruned only on the next re-index of their file. Deferred, not impossible: a Calls-only prune
   by `(from_sym, kind, target.name == raw_name)` is the named follow-up; a general prune fails
   on Imports (quoted specifier vs canonical node name).
3. **`tfstate` ingest** persists collector refs without a resolve pass — by design (no resolvers
   exist for them).

**Explicit call imports (#711).** Only binding calls inherit the extractor's import association;
member calls such as `this.pick()` do not inherit an unrelated file-level `pick` import. For
recognized explicit relative extensions, Name/ScopedName/Infra do not compete with import-map
selection. An import alias requires the original requested name in the selected file or a supported
unchanged-name/wildcard export-from route; its local name alone is not export-alias evidence. Class and function-valued Constant/Variable targets retain
shared Calls admissibility, visibility, family and ambiguity checks. Bare, extensionless and
unknown-extension specs retain their earlier behavior. This is symbol matching in an indexed
file, not complete ECMAScript export-table validation.

The exact-file decision requires `SymbolIndex::all_nodes` to enumerate nonempty paths on File
nodes or structural definitions. File nodes preserve priority for empty/exportless files.
An implementation using the default empty enumeration cannot provide this evidence. Missing
selected files or names without a supported route remain unresolved; no name-only fallback
substitutes another file.

**Re-index across versions.** A version bump forces full re-extraction on the next `index` (the
per-repo `indexed_version` meta key is compared to the binary version), so stored graphs
self-heal across releases. A **same-version** binary re-extracts only changed files — mixing
definitions silently — so after upgrading a dev build in place, run `wicked-estate index <path>
--force` once.

**Known consumer-side coarseness (pre-existing):** `unresolved_refs_for_name` matches by written
name only — it counts Imports rows in a "call(s)" line and sums across co-located repos in a
labelled graph.

## 3. Confidence tiers (cheap → precise)

| Tier | Default confidence | Who emits it |
|---|---|---|
| `Parsed` | 1.0 | direct AST facts (contains/defines) |
| `Scip` / `Lsp` | 1.0 | precise indexers / on-demand LSP |
| `Compiler` | 1.0 | a compiler or toolchain catalog's semantic evidence (§3.5) — precise for exactly what its producer profile declares |
| `Tsg` | 0.8 | stack-graphs name resolution |
| `ImportMap` | 0.6 | import-map heuristics |
| `Heuristic` | 0.5 | synthesizers / other heuristics |
| `Tags` | 0.3 | tree-sitter tags only |

On a `(source, target, kind)` collision the **higher-confidence** edge wins (`Edge::dedup_key`).

`RelativeImportResolver` (`resolved_by = relative-import`) emits File→File `Imports` edges under
the `ImportMap` tier with a **per-edge override of 0.9** (an exact joined-path match, adjudicated
on disk; 0.9 not 1.0 because `tsconfig.paths`, symlinks, and case-insensitive filesystems are
unseen). By design this wins `resolve_all_with_coverage`'s max-confidence dedup over a Tsg-default (0.8)
`Imports` edge — a future precise `Imports` emitter must exceed 0.9 or revisit that decision.

### 3.1 Tier activation (derived from the `index_path` resolver slice in `crates/wicked-estate/src/lib.rs`)

Which edge producers actually RUN, per entry point. "yes (slice)" rows are exactly the members of
the production resolver slice — guarded against drift by
`wicked-estate`'s `tests::slice_matches_engine_contract_table`, which parses the slice literal
(anchored by its `// Activation table:` comment) and this table.

| resolver id | tier | confidence | activation | notes |
|---|---|---|---|---|
| tree-sitter extractors (local edges) | `Parsed` | 1.0 | yes (extract phase) | intra-file `Contains`/`Defines`, plus `flows_to` edges whose capture declares `syntax` evidence (`assignment` and `property_read` → `value_preserving`, `expression` → `may_influence`), and the engine-emitted `return` flow (`value_preserving`; not a query-file capture), written before resolution; stored direction consumer→producer, `resolved_by = tree-sitter`, `Provenance::Parsed`, classified per §3.2 |
| tree-sitter **convention** flow (`tree-sitter-convention`) | `Heuristic` | 0.5 | yes (extract phase) | `flows_to` edges whose capture declares `convention` evidence — today Angular `@Input()` and `route.snapshot.paramMap.get(…)`. The AST proves the *shape*; it does **not** prove `@angular/core` identity or that the receiver is an `ActivatedRoute`, so these are heuristics, not parsed facts. Carries a stable `flow_rules` id (§3.2). |
| call-derived value flow (main pass) | inherited from resolved `Calls` edge | inherited from resolved `Calls` edge | yes (post-resolution, same index run) | derives `flows_to` call-argument and call-result edges only from exact-site `Calls` bindings with one unique accepted target; stored direction remains consumer→producer, while `Lineage` `relation = "flows_to"` walks dependents for semantic-forward producer→consumer output |
| call-derived value flow (back-fill) | inherited from resolved `Calls` edge | inherited from resolved `Calls` edge | yes (parked-ref back-fill, same index run) | when a previously parked call binds after another file appears, re-extracts call-site hints from stored source text and emits the same exact-site call-argument/call-result `flows_to` edges before deleting the parked ref |
| `name-resolver` | `ImportMap` | 0.60 | yes (slice) | unique-name binding; kind deny-list runs pre-uniqueness (for `Calls` and `References` it also denies the mainframe shared-id tags `jcl_proc`/`copybook`/`db2_table`/`cics_map`/`bms_map`/`bms_mapset`/`dd_binding`/`dataset`), cross-family guard post-uniqueness; skips `local-binding:` refs (#486) |
| `scoped-name-resolver` | `ImportMap` | 0.60 / 0.62 / 0.65 | yes (slice) | callable-only for Calls; same-file / same-dir / cross-file ranking; family guard pre-ranking. A `local-binding:<name>:<symbol>` ref (a JS/TS callee bound to a definition of the calling file) binds exactly `<symbol>` at 0.65, `scope=local-binding`; `local-binding:<name>` (a parameter, a prop, a local value) never binds (#486) |
| `import-map-resolver` | `ImportMap` | 0.63 | yes (slice) | `hints["imports"]` binding, `via=import-map`; recognized explicit relative extensions select the first existing indexed path in the importer's configured order, with repository root guarding, then match admissible Calls targets in that file or its parsed unchanged-name/wildcard export-from routes; an existing file with no single definition falls back to the released name tiers with their own provenance/confidence, while missing/root-escaping files stay unresolved (#711) |
| `relative-import` | `ImportMap` | 0.9 (per-edge override) | yes (slice) | quoted relative JS/TS specifiers → target File node; exact joined-path match, root-guarded; ambiguity parks (see the override note above §3.1) |
| `infra-resolver` | `Parsed` | 1.0 | yes (slice) | IaC resource refs only (resource-to-resource, or exclusively-resource names) |
| `rules-bridge-resolver` | `Heuristic` | 0.5 | yes (slice) | `rules-engine:*` refs → every `RuleSet` node (N×M by design; no engine-scheme match yet). Overwrites the extractor's own synthetic-RuleSet `InvokedBy` edge on equal confidence (sqlite upsert `>=`) — asserted by `tests/rules_bridge_index.rs` |
| `cobol-dynamic-call` | `Heuristic` | 0.5 | yes (slice) | `cobol-dynamic-call:<NAME>` refs only (a COBOL `CALL VAR` / CICS `PROGRAM(VAR)` whose variable holds exactly one literal in its own source, per `wicked-estate-extract`'s `cobol_links`) → the unique `Module` named `<NAME>` in a program language (cobol, hlasm, pli, c, cpp; never a JCL JOB or a Markdown heading), checked for ambiguity before the self filter; `metadata.heuristic = dynamic-call-literal`. The prefix keeps the name resolvers from binding it at `ImportMap`; the back-fill name lane probes the prefixed name for new Modules |
| `apexlang-ref` | `Parsed` / `Heuristic` | 1.0 / 0.5 | yes (slice) | `apexlang-ref:<kind>:<slug>:<scope>` refs only (Oracle APEXlang `@references`, written by `wicked-estate-extract`'s `apexlang`) → the ONE APEXlang node named `<slug>` strictly under `<scope>` (the application, page or region); typed by the extractor's property table → `Parsed`, `via=kind-table`; an untyped property binds only a slug unique in the application → `Heuristic`, `via=unique-slug`; `-` never binds; `@bindable` (an APEXlang bind variable) matches any node marked `apexlang_bindable` (page items and facets, per the extractor's data) at `Parsed`, `via=bind-variable`; a `~<kind>` (found by a text scan of an unparsed PL/SQL block) binds like `<kind>` but at `Heuristic`, `via=text-scan`. `apexlang-in:<holder>` refs bind a `Contains` edge from the holder once it exists (`via=layout`). Zero or several candidates park the ref. The back-fill name lane probes each new APEXlang node's kind, `*` and `~<kind>` under each enclosing scope (plus `@bindable` / `~@bindable` for a bindable node, and its holder links) |
| `estate-racf` (`estate_edges`) | `Parsed` / `Heuristic` | 1.0 / 0.5 | yes (estate pass, same index run) | RACF profile → protected assets, exact→Parsed / generic→Heuristic |
| embedded-code extractors (`wicked_estate_extract::embedded`) | the embedded language's own tiers | the embedded extractor's | yes (extract phase) | a host's embedded regions (APEXlang fenced blocks) run through the built-in extractor their tag maps to (`embedded.toml`); locations are shifted into the host file; the embedded extractor's own (local) edges carry `embedded_host` / `embedded_region` metadata, while refs carry an `embedded_region` hint only (not persisted, so edges a resolver later binds from them do not name the region); every region is an `embedded_region` node (`embedded_parsed`, `embedded_reason`; language = the embedded one when parsed), held by its owner with a `Parsed` `Contains` edge. Block bodies are secret-redacted with their own language's rules (`secret-rules.toml` `[[embedded_host]]`). Relative imports from embedded code are not resolved |
| extra-edge rules (`ExtraEdgeExtractor`) | `Heuristic` | 0.5 | yes (extract phase) | `Provenance::Extractor(rule)`; drop-in `.wicked-estate-extractors/*.toml` |
| `scip` (`scip_evidence` → §3.5) | `Scip` | 1.0 | no — separate `wicked-estate scip` command, requires external `index.scip` bytes | writes the **support plane** (§3.4), owner `(tool_info.name, <repo label or .>:<index path>)`; emits `References` only — SCIP has no call role, so it never emits `Calls`. Tree-sitter's own edges are the base plane and stay untouched |
| `Tsg` | `Tsg` | 0.8 | no production path | enum variant only, no `Resolver` impl (superseded — ADR-007) |
| `Lsp` (`lsp.rs`) | `Lsp` | 1.0 | outside bulk resolution | Client library for language-server requests. It contributes no edges to the normal indexing pipeline. |
| `ast-synth-method` | `Heuristic` | 0.5 | retired 2026-08-28 | emit set ⊂ `scoped-name-resolver`; never in any production slice (ADR-007 superseding note) |

Ordinary named-root JavaScript-family re-export calls use the actual File node's `js_reexports` evidence from
`export { f } from './impl.mjs'` and `export * from './impl.mjs'`. Each hop uses the exporting
file's language conventions and repository root guard. Named routes take precedence over
wildcards, wildcard routes never forward `default`, and all final targets must form one
logical definition family. Traversal is limited to 32 hops and 256 distinct states; exhaustion,
unavailable routes or incomplete syntax evidence yield no exact result from the partial search.
Namespace exports block a matching name in that traversal without treating the namespace as
callable; renamed forms are not modeled by exact traversal. A re-exporting file's own definition
of the name never stands in for its route
([#720](https://github.com/mikeparcewski/wicked-estate/issues/720)). Beside a named route for the
name, a local is not the module's binding (an exported one would be a duplicate export), unless
it is the module's default export, which a default import looks up by the local's name. A class
member never is. Otherwise the runtime local exports the extractor records on a re-exporting File
node decide (`js_local_exports`, `{exported, local}` pairs from `export function f`, `export
const f`, `export { g as f }`, `export default function f` (`{default, f}`), with no local for an
imported binding exported again; not type-only exports): an exported local, including one
exported as `default`, binds and shadows any wildcard, and an unexported one gives way to the
routes. A default export whose value is not a plain identifier (`export default (f)`, `(0, f)`,
`f as any`) is recorded as `{default, "*"}`: it may be the local, so a local of the name stays
bound, as before #720. An own export of the name that is not a local definition of that name (a rename, an
imported binding exported again) also shadows the wildcards, but exact traversal does not model
it, so the lookup falls back. Where that record is absent (a store written before it, a file with
a syntax error, an export clause naming a type, or a local export form the extractor does not
read, such as a destructuring pattern), a local beside wildcard routes counts only when the
routes yield no target, a local and a routed target together fall back to the name tiers, and in
a file whose routes cannot all be read a definition other than a class member still binds. When
the explicitly imported file exists but yields no single definition, resolution falls back to
0.39.1's name resolution (`NameResolver` and `ScopedNameResolver`, retaining their provenance and
confidence, without
`InfraResolver`). This preserves released behavior, including its known wrong targets for names
a barrel does not export, cyclic barrels and renamed re-exports whose aliases name unrelated
definitions (Known limit W5). Missing or root-escaping files never take this fallback.
Default imports preserve the requested export name as `import-alias:<local>:default` (#717).
The File node's `default_export` array records local default designations. Only a canonical
module binding carrying `module_binding: true` can satisfy one: class/object/namespace members
and nested bindings cannot substitute for a module binding, and multiple captures of one
arrow binding do not manufacture ambiguity. The resolver strictly validates the complete
local designation and explicit default-forwarding evidence before lookup. Missing, malformed,
unsupported or conflicting evidence stays unresolved without guessing from the importer's
local spelling. Type-only exports do not designate runtime values.
A sequence default designates its final element only when that element itself is a plain
identifier. Transparent outer wrappers are bounded to 64 steps; other values retain opaque
designation evidence. This is a value rule, not a change to assignment-target parsing.

One compatibility exception preserves #720's existing opaque-default behavior. A fresh Calls
reference carries `hints.plain_default_import: true` only when the query proves an unshadowed,
direct call through a valid plain `import f from` binding. At the initial default hop only,
that flag, exactly one null `default_export`, an explicit `{default, "*"}` local-export record,
and complete non-conflicting re-export metadata permit the same-named canonical local to bind.
This retains a known W5 heuristic; it does not prove that the opaque expression's value is that
local. The full designation validator still rejects malformed, multiple and incomplete evidence.
Named-default specifiers (`import { default as f }`) and default-forwarding hops do not receive
this exception. Missing syntax evidence never becomes true merely from an encoded alias.


An explicit default request can follow `js_reexports` routes, including renamed routes and an
imported binding forwarded as a default. A hop requesting `default` uses the explicit designation
without treating it as a named export. After a forward changes the requested name, the named-route
and local-export shadowing rules apply, but a default-only local or opaque `{default, "*"}` entry
is not evidence of that named export. Canonical module-binding checks remain in force throughout
the default-origin walk. The same rooted file selection, family checks and bounded traversal
apply at every hop. Ordinary named-root lookup retains the compatibility behavior above: a
default-local or opaque-default record can still make a same-named local shadow a named or wildcard
route (Known limit W5). That named-import behavior is preserved, not corrected by #717. Relative defaults use configured extensionless and directory-index probes; `.` and
`..` are directory requests. Bare modules retain heuristic file matching, restricted to the
current repository scope, with converging targets deduplicated. This is not a complete
ECMAScript or package export table.

The File node's `default_imports` array lists modules used by default bindings. Embedded regions
retain their own dependency list on their region marker; their export designations are never
merged into a host's File node. When a module appears, disappears or changes, the indexer
resolves persisted dependencies against both the old and current File inventories. It follows
forwarding dependencies backwards and refreshes their default consumers, including an unchanged
embedded host. This handles a parked call and a designation-only change without depending on a
changed declaration signature. The walk is bounded at 32 hops and 4096 visited paths; exceeding
that bound refreshes the finite readable inventory instead of keeping a partial stale graph.
Only File and embedded-region records are fetched, and repeated bare-module matching is grouped
by module for the pass.

These fields contain names, module paths and booleans, not symbol IDs; identity rewriting leaves
them unchanged. Older rows acquire them through the release-version re-extraction gate. After
replacing a same-version development binary, run `index --force` once. If backfill discovers an
older plain-name parked call that fresh source identifies as a default alias, it preserves that
exact parked row until re-extraction instead of binding a same-named decoy. An already-resolved
old edge likewise needs re-extraction; a same-version binary replacement alone is not a migration.

Changing a recorded barrel can redirect a call without changing the old callee's symbol.
Before removing old output, the indexer follows its reverse Imports links through recorded
barrels and refreshes their direct importers. Ordinary callee edits retain the existing
one-hop replay. This invalidation walk is bounded at 32 hops and 4096 barrels; exceeding the
bound schedules the finite source inventory for refresh instead of leaving partial stale
calls. Source extraction supplies the metadata; old indexed rows acquire it on the normal
version-triggered re-extraction or a manual `--force` run.

Re-index note: a resolver change is not retroactive on an existing DB — `index` re-resolves
changed files only. A `CARGO_PKG_VERSION` bump forces a full re-extract on the next `index`;
`wicked-estate index --force` is the manual path.

The [language-server client](../crates/wicked-estate-resolve/src/lsp.rs#L1038)
can launch an external server. The indexing resolver list and graph traversal
operate independently of that client. The presence of an LSP confidence tier
does not establish that a particular edge came from a language server.

### 3.2 Semantic value flow — what a `flows_to` edge claims

Implemented by `wicked_estate_core::flow`. The relation tag `flows_to` is unchanged and public;
The flow metadata describes the relationship and the evidence that supports it.

#### The two orthogonal dimensions

A flow edge answers two independent questions. Conflating them is how a tool starts presenting a
0.5-confidence guess as a fact (agent rule R7).

| Dimension | Metadata key | Values | Meaning |
|---|---|---|---|
| **Flow semantics** — what the edge CLAIMS | `flow_semantics` | `value_preserving` | the producer's value becomes the consumer's value, *whole* |
| | | `may_influence` | the producer *contributes* to it. `const c = a + b` gives `c may_influence a` — it is **not** a claim that `c`'s complete value is `a` |
| **Evidence origin** — HOW we know | `flow_evidence` | `syntax` | the AST proves this fact at this site |
| | | `call_derived` | derived from a *resolved* `Calls` edge |
| | | `convention` | a framework naming/shape match the parser cannot prove |
| | | `scip` | **RESERVED, not emitted** — a verified SCIP projection |
| | | `compiler` | a framework compiler fact: an Angular template input binding the compiler resolved, ingested as semantic evidence (§3.5). **Only a semantic-evidence producer emits it** — never a query file |

Both keys hold an array sorted in the enum's **declared** order (the order of the table above, so `["value_preserving","may_influence"]`, not lexicographic), never a scalar — see "endpoint dedup" below. `constructs` and `flow_rules` are sorted lexicographically. Evidence
*strength* stays where this contract already put it: `confidence`, `provenance`, `resolved_by`.
`scip` stays reserved. `compiler` is emitted only through §3.5's ingest, and a query file cannot
claim either: the extractor admits `syntax` and `convention` anchors only, so a convention match
can never be relabelled as a compiler proof. `FlowEvidence::is_emitted()` is the tripwire for
`scip`.

**What the evidence does not prove.** No flow edge carries CFG, SSA, path-sensitivity, alias or
heap reasoning. `a flows_to b` means "on some path, by the stated evidence, a value may reach b".
It does not mean it always does, nor that no other value does.

**Direction, again.** Stored `source = consumer`, `target = producer`. Semantic-forward lineage
("where does this value go?") walks `Direction::Dependents`. Do not reverse this for display
convenience; `Lineage` renames the ends in its response instead.

#### Call-derived flow inherits its cause

A call-argument or call-result edge takes the causal `Calls` edge's `confidence`, `provenance` and
`resolved_by` **wholesale**. The callee being *uniquely* selected is not evidence about how well
the call resolved: a 0.5 `name-resolver` binding yields 0.5 flow. Uniqueness never upgrades a
heuristic call to `Parsed`. Ambiguous or unresolved calls emit no flow at all.

#### Framework conventions are not compiler facts

Angular `@Input()` and `route.snapshot.paramMap.get('id')` are matched by *shape*. An identifier
named `Input` is not necessarily `@angular/core`'s `Input`; a receiver named `route` is not
necessarily an `ActivatedRoute`. Those edges are emitted at the `Heuristic` tier with
`resolved_by = tree-sitter-convention` and a stable rule id in `flow_rules`
(`typescript/convention/angular_input`, `typescript/convention/route_param`). Template wiring and
`@angular/core` identity are **not** claimed by these edges. The compiler-resolved template input
bindings are a separate producer (§3.5, `angular-compiler-adapter`, `compiler` evidence) whose
edges have different keys, so both coexist with their own provenance.

#### Rules stay data

The classification is declared in the query file, not in Rust:

```
@flow.<semantics>.<evidence>.<construct>     e.g. @flow.influence.syntax.expression
```

`treesitter.rs` parses those three segments structurally and knows nothing about what
`angular_input` means. The rule id is derived — `<language>/<evidence>/<construct>` — so a new
construct or a new language mints its own id with zero core change. A capture naming a reserved
(`scip`/`compiler`) or `call_derived` evidence class, or a misspelt `@flow.*` anchor, never
classifies, and it **fails the query load** for a plugin or an override (#235). A query-only or
grammar override falls back to the built-in, loudly. A plugin language does not load. A typo can
therefore never drop flow facts silently. Every shipped `.scm` is pinned by a test that walks its
`@flow.*` captures.

#### Endpoint dedup: why the vocabulary is set-valued

An edge is keyed `(source, target, kind)` (`Edge::dedup_key`); metadata, location and provenance
are not in the key, and every store's `upsert_edges` replaces the whole row at
`confidence >= stored` — i.e. **last-writer-wins on a tie**. Two flow facts sharing endpoints
therefore collapse. This is reachable in ordinary TypeScript via block-scoped shadowing:

```ts
function f(a: string, b: string) {
    const c = a + b;          // c -> a  may_influence,    byte 62
    if (b) { const c = a; }   // c -> a  value_preserving, byte 116
}
```

The two `c`s are **distinct variables**. Until #216 they shared one value slot, because slot
identity was owner-scoped, not block-scoped (`f:local:c`): the merge kept both facts, but a read of
`c` after the block (say a `return c`) saw the outer `c`, whose fact is `may_influence`, while the
merged `value_preserving` belonged only to the inner `c`.

Since #216 (id scheme 4) slot identity follows the binding. A reference resolves to the innermost
declaration of its name whose scope contains it (`@flow.scope*` / `@flow.declare.*` in the query
files). A binding of a nested block or callback is `{owner}:local:{name}@{n}`, where `n` is the
scope's ordinal inside the owner, so a line shift keeps the id. A binding of the owner's own body
keeps `{owner}:local:{name}`, and the owner's parameter is `{owner}:param:{name}`. The two `c`s
above are now `f:local:c` and `f:local:c@1`, and each carries only its own fact. The merge lattice
below still governs any remaining collision.

Measured on `c4fa938`, exactly one survived (`construct="assignment"`, byte 116) and the
may-influence contribution vanished with nothing recording that it had been asserted.

`wicked_estate_core::flow::merge_flow_edges` folds such a group through a deterministic lattice
**before** the batch reaches a store: set union for every classification key, `max` confidence
(matching the stores' own `>=`, so the merge is upsert-stable), the minimum over every
contributing fact recorded in `flow_confidence_min` when it is below the edge's confidence (read
from the support rows and any prior key, so a second fold equals one fold over everything), and
the representative fact chosen by a total order that contains no insertion index. Every contributing fact keeps a row in `flow_support`
(`{construct, semantics, evidence, rule, confidence, resolved_by, file, line, start_byte,
end_byte}`), capped at 8 with `flow_support_truncated` (R4); a fact's identity includes its
confidence, and the representative's own row always survives the cap. The result is a pure
function of the input *set*, and folding in stages equals one fold, exactly up to the cap. Past
it, the dropped facts' identities are not kept: which other rows survive can depend on batching,
and `flow_support_truncated` sums each fold's drops, so it is exact only for a single fold.

The legacy scalar `metadata.construct` stays readable: it is the lexicographic minimum of
`constructs`. It is a lossy summary **by construction** — `constructs` is the whole truth.

**Scope.** This is a one-batch fold, not an occurrence table: it has no retirement semantics and
cannot merge across two batches that reach the store separately. The only reachable cross-batch
pairing is tree-sitter parsed facts vs. post-resolution call-derived facts, and those are
endpoint-disjoint — parsed flow joins two values owned by one callable (or a class field), while
call-derived flow joins the *callee's* parameter/return slot to the *caller's* local, so a
collision needs `caller == callee` **and** an assignment in the reverse direction, which is a
different dedup key. The authoritative, replaceable multi-support model is §3.4; a
producer that needs retraction writes there instead of folding into this batch.

### 3.3 Visibility matrix for synthetic value slots

Value slots (`metadata.value_role`) reuse ordinary `NodeKind`s and carry the bare source
identifier, so nothing else distinguishes a local named `map` from the function `map`. The single
predicate is `wicked_estate_core::flow::is_structural_symbol`. Each consumer's decision is
explicit — a node hidden from human-facing search is **not** automatically hidden everywhere.

| Surface | Value slots visible? | Mechanism |
|---|---|---|
| Raw storage / `export` / `nodes` CLI / `GraphStats` | **yes** | deliberate: a faithful view of storage must stay faithful. A filtered `export` would make the file an unreliable basis for diffing a graph |
| Exact `SymbolId` lookup (`RetrieveEntity`, `FetchContent`, `get_node`, `graph-view --focus <id>`) | **yes** | deliberate: you addressed this node |
| `Lineage relation=flows_to` (MCP) / `lineage --relation flows_to` (CLI) | **yes** | the explicit semantic query; this is the whole point. `flows` and the `confidence` summary list only flow hops whose two ends are both in the answer; `dependencies` and `flows` share one R4 budget per page; the answer is paged (#279): a page that does not complete it sets `truncated` and carries `next_cursor`, which the caller passes back as `cursor` for the rest, and the last page has `next_cursor: null`. The default `depth` is the ceiling (24). The `lineage` CLI uses the same tool. Its `--json` stdout is the tool's `content`, diagnostics and real per-root freshness on stderr (`crates/wicked-estate/tests/lineage_cli.rs`) |
| `Lineage` start (MCP `symbol`) / `lineage <symbol>` (CLI) | **yes** (exact `SymbolId`; the CLI also resolves an exact structural name, id first) | name search still hides slots, so a slot is reached only by its id — same reasoning as the exact-lookup row |
| CLI `supports edge` | **yes** (exact `SymbolId`s only) | the authoritative rows behind one addressed edge; no name resolution, so a slot appears only when its id is passed — same reasoning as the exact-lookup row |
| `SearchEntity include_values=true` | **yes** | explicit opt-in. The default path is the one with a diagnostic naming the hidden count and this way back in; this path hides nothing, so it has none |
| Default name/FTS search (`SearchEntity`, `wicked_estate::search`, CLI `query`) | no | `find_seed_symbols` / `is_structural_symbol` |
| `ContextPack` / `ContextBundle` seeds | no | `find_seed_symbols` |
| `ContextPack` body (`render_context` tail-fill) | no | `is_structural_symbol` |
| `budget_context` neighbours + its supplementary FTS pass | no | `is_structural_symbol` |
| Resolver candidates (any ref kind, incl. `Calls`) | no | `admissible_target` |
| Ranked symbols / `RankHotspots` / `important_symbols` / `pagerank.top` cache (write **and** read) | no | the `excluded` set in `pagerank_inner` + read-time hygiene for caches written by an older binary |
| **PageRank input graph** | **yes** | deliberate: value slots carry no `Calls`/`Imports` edge, so they are isolated vertices. Removing them from the input would renumber the uniform teleport denominator and change *every* real symbol's score. Keeping them in the input and filtering the output leaves eligible symbols' scores and order byte-identical |
| Communities / cluster summaries | no | excluded from `detect_communities`' node set — necessary because `package_bias > 0` rings every node in a directory together, which would wire locals into real communities |
| `SemanticSearch` | no | filtered at read, before `k` is applied (bounded over-fetch, with a diagnostic if the candidate cap still leaves fewer than `k`). **Residual:** embeddings are still computed for value slots, so they occupy ANN index space; filtering at write would need an embeddings backfill |
| `graph-view` roots | no | roots come from `important_symbols`; the `--focus` *by name* path is filtered (before its 5-seed cap, so same-name slots cannot crowd out the real symbol), `--focus` *by id* is not (see exact-lookup row) |
| `Path` (MCP) / `path` (CLI) | by name: no; by `SymbolId`: **yes** | a bare name resolves with `!is_value_flow_node()` (`path.rs`); pass the exact `SymbolId` to route from or to a slot |
| CLI `resolve <name>` / `query --json` | no (default); **yes** with `resolve --include-values` | `is_structural_symbol` on the exact-name `find_symbols` result (#234) — `resolve runs` on a 905-file repo returned 63 slots beside 1 function. `--include-values` is the explicit way back in, mirroring `SearchEntity include_values=true`. Crew's cross-repo symbol search shells out to `resolve <name> --json` and now gets the structural rows |
| `entrypoints` / `leaves` / `dead-code` | no | These match **100%** of value slots by construction (no `Calls`/`Imports` edge in either direction), so `dead-code` had become mostly synthetic noise |
| `BlastRadius` / `TraverseGraph` | **yes** | **unresolved, deliberately out of scope.** Blast radius follows every edge kind by locked contract (the design notes: a blast radius that only follows calls silently under-reports). Value slots hang off `File` by `Contains`, so a File-rooted blast radius surfaces them. Narrowing this needs an explicit contract decision, not a visibility patch. Seeds are already filtered, so `blast-radius <name>` does not start from one |
| CLI `blast-radius --json` `confidence` envelope (#194) | follows the rows | `{min, avg, edge_count}` over the edges that admitted the returned rows: the source is a row and the target is a node the walk reached; `Contains`/`Defines` are excluded. When slots are rows (File-rooted), their `flows_to` admission edges count, as the locked "every edge kind" contract implies. MCP `BlastRadius`'s envelope still averages every walked edge, including `Contains`, so the two can differ on the same graph |
| `graph-view` edges (#194) | no | edges are `Calls`/`Imports` between selected nodes only, keyed `(src, tgt, kind)`. Slots carry neither kind, and selection is the `graph-view` roots row above |

### 3.4 Authoritative, replaceable edge support

Implemented by `wicked_estate_core::support`, `GraphWrite::replace_edge_supports` and
`GraphRead::{edge_supports, support_generation, support_owners}`, on every store (MemStore,
SqliteStore, PostgresStore, SurrealStore), and exposed on the CLI as `wicked-estate supports`. §3.2's fold is a one-batch, bounded display: it cannot retract a
fact a producer stopped asserting, and a fact the `flow_support` cap evicted is gone from it. The
**support plane** is the authoritative set a producer such as the SCIP translator or Angular adapter owns
and replaces — and any other producer (compiler, language server, database, repository,
framework): nothing in the plane is language-specific.

| Question | Contract |
|---|---|
| **Who owns a fact** | exactly one `SupportOwner { producer, snapshot }` — two non-empty opaque strings. `producer` names the asserting system, `snapshot` the unit it re-emits whole (one SCIP index / project root, one compilation unit). |
| **Fact identity (the opaque boundary)** | a fact is a `SupportFact { fact_id, edge }`; within its owner it is identified by `(dedup_key, fact_id)`. `fact_id` is **producer-owned and opaque**: storage compares it byte-for-byte and never parses, trims, case-folds or Unicode-normalizes it — nor any `SymbolId` — so two languages or toolchains whose display names coincide never collide when their ids differ, and a new producer's id scheme needs no core change. The only rule is non-empty and NUL-free (Postgres `TEXT` cannot hold NUL). `SupportFact::from_edge` uses the fact's canonical content (key-sorted JSON) as its id, for a producer without ids of its own. The same id re-asserted with different content is a change (retracted + asserted); one id with two contents in one submission is rejected. The input is a set — order and duplicates never change what is stored or shown. |
| **Replacement** | `replace_edge_supports(owner, generation, facts)` makes `facts` the owner's **complete** set. Facts it held and does not re-assert are retracted; `facts = []` retracts all of them. No occurrence-by-occurrence delete exists. |
| **Generations** | per owner, `u64` in `0..=i64::MAX`, never backwards. Higher → applies. Equal + same set → **idempotent replay** (`replayed: true`, nothing written). Equal + different set → `Error::Invalid` "generation conflict". Lower → `Error::Invalid` "stale generation". An empty replacement keeps the generation, so a stale replay cannot resurrect retracted support. |
| **Atomicity** | all-or-nothing on every backend, inside or outside an open batch: SQLite a `SAVEPOINT`, Postgres a transaction (a `SAVEPOINT` inside a batch), MemStore validate-then-apply, SurrealStore one `BEGIN … COMMIT` query. A rejected or failed replacement does not roll back the caller's batch — unless the engine itself aborts the whole transaction (SQLite `SQLITE_FULL`/`IOERR`/`NOMEM`), which is reported with the original error. |
| **Independence** | no operation on one owner modifies another owner's facts or generation (re-projection reads every owner's facts, by design). Two producers supporting one public edge each retract only their own. |
| **Concurrency** | MemStore, SQLite and SurrealStore are single-writer. PostgresStore (`shared_writers: true`) serializes the support plane with a transaction-scoped advisory lock: `replace_edge_supports` takes it exclusive; `upsert_edges`, `remove_file` and `prune_dangling_edges` take it shared, so a replacement never interleaves with them (generation check-then-write, cross-owner re-projection, first-support base capture). Outside a batch those three calls run in a transaction of their own, so the lock covers the whole call, not one statement. Pinned by `postgres_concurrent_support_replacements_serialize` and `postgres_replacement_rolls_back_a_failure_inside_the_transaction`. |
| **Projection** | the public edge of a supported key is a pure function of the SET `(base contribution, every owner's facts)` (`support::project_edge`, which orders its input by canonical content, `support::fact_key`, before folding, so a tie in §3.2's representative order is never decided by row order), recomputed from those rows on every change — never from the previously projected edge. `flows_to` folds through §3.2's `merge_flow_edges`, preserving the public envelope from §3.2. Any other kind takes the max-confidence fact (then max `evidence_count`, then min `fact_key`). |
| **Sample vs identity** | `flow_support` on the projected edge is explanatory and bounded. Identity is `edge_supports(...)`, ordered `(producer, snapshot, fact_id)` by byte order on every backend (Postgres/Surreal sort in Rust, not by the database collation). Evicting a row from the sample cannot change identity, a later projection, or a later representative. |
| **Base plane** | `upsert_edges` is unchanged for unsupported keys. When a key gains its first support, the stored edge is kept aside as its *base contribution*; `upsert_edges` on a supported key updates that contribution by the usual `>=` / evidence rule and re-projects; `remove_file` and `prune_dangling_edges` retire it by exactly the predicate they apply to edges. When the last support is retracted the base contribution is restored byte-for-byte (its stored JSON text, not a re-serialization). |
| **Files and dangling endpoints** | support is producer-owned: `remove_file` and `prune_dangling_edges` never delete a support fact, and a supported edge they remove is re-projected (`prune` does not count it). A projected edge's *owning file* (SQLite/Postgres/Surreal `edges.file`; MemStore's equivalent) is its base contribution's file, or `''` without one — never a support fact's site — so removing a fact's site file does not delete the edge, and a fact's site never counts as a surviving importer in the shared-Import keep (§4). A supported edge whose endpoint is absent stays visible until its owner retracts it. Support naming a `SymbolId` the graph never saw interns it in the store's symbol table (SQLite `symbols`); that row is not a node, and it outlives the retraction, as the store never deletes interned symbols. |
| **Erasure** | `remove_nodes` (SQLite, Postgres) deletes every support fact and base contribution naming an erased symbol. The owner's generation is kept, so replaying the same generation then reports a conflict — bump it. |

**Exactness.** For a key whose base contribution is absent or a single fact, and whose facts are
single (un-merged) edges, `flow_support.len() + flow_support_truncated` equals the number of
distinct support *rows*: the projection is one fold over the authoritative set. A row is keyed by
§3.2's support order, so facts that differ only outside it (line/column, provenance,
`evidence_count`, extra metadata) are distinct facts but one row — count facts with
`edge_supports`. A *pre-merged* fact (an
edge that already carries `flow_support`) contributes its recorded rows and its recorded
truncation, which §3.2 sums; past the cap that count is "at least", and overlapping pre-merged
inputs over-count by the overlap (pinned by `support_replacement_suite`). Staged replacement
(any history of generations) equals a one-shot replacement of the final set exactly; a pre-merged
submission projects like its raw facts only up to the cap, and its support identity is the one
submitted fact, not the facts it folded.

**Migration.** Additive on every backend: SQLite and Postgres create `support_owners`,
`edge_supports` and `edge_base` with `CREATE TABLE IF NOT EXISTS` on open (Postgres keys a fact by
`fact_hash` = SHA-1 of the opaque `fact_id`, because a btree entry is capped at ~2.7 KB); SurrealStore
defines `support_owner`, `edge_support`, `edge_base`. No stored edge is rewritten, and while the
tables are empty the existing paths keep their behavior (plus one `EXISTS` probe per
`upsert_edges`/`remove_file`/`prune_dangling_edges` call; Postgres also takes the shared lock).
With support present, `remove_file`/`prune` touch only the supported rows their own predicate
deletes — no whole-table scan. Opening a SQLite file from before these tables existed in
read-only mode reports no support. An older binary ignores the tables but will treat a
projected edge as a plain edge — retract support (`replace_edge_supports(owner, next, [])`) first.

**Edge history.** With history on, `remove_file` archives the public rows its predicate matches —
for a supported key, the projected edge (it is re-projected right after, so history records a
version that is still live). A base contribution retired from a key whose projected row is NOT
deleted is not archived separately.

**CLI.** `wicked-estate supports owners | edge --source --target --kind | retract --producer
--snapshot` is the operator surface: `owners` lists every owner and generation (including emptied
ones), `edge` the authoritative rows behind one public edge (exact `SymbolId`s, no name
resolution), and `retract` is `replace_edge_supports(owner, generation + 1, [])` — the documented
way to clear an owner, e.g. before a downgrade. `--json` documents equal what the store returns
through the trait (`crates/wicked-estate/tests/supports_cli.rs`); the whole document stays under
the one 25K-char R4 budget (rows dropped in order, exact `total`, `truncated`). Strict argv
(nothing opens a store on a bad flag), and a missing or zero-length graph is refused, never
created.

**Reading support.** The SCIP and Angular adapters feed semantic evidence to the ingestion path in §3.5.
`Lineage` and other retrieval tools read the projected edge under their usual budgets. Inspect
individual support records through the `supports` CLI. MCP does not expose those records.

### 3.5 Semantic evidence — one envelope for every precise producer

Implemented by `wicked_estate_core::evidence` (envelope, validation, correlation, projection),
`wicked_estate_resolve::scip_evidence` (the SCIP adapter) and `wicked_estate::{ingest_semantic_evidence,
ingest_scip_report_as}`. Every producer — a SCIP indexer, a compiler, a database catalog — hands the
engine the same versioned `SemanticEvidence` document, and the engine alone decides what it proves.

| Question | Contract |
|---|---|
| **Envelope** | `{schema_version: 1, producer: {name, version, class: index \| compiler, capabilities}, snapshot, generation?, documents: [{path, position_encoding}], facts}`. Any other `schema_version` is rejected and every object denies unknown fields, so a v1 reader never drops a later meaning silently. An invalid envelope writes nothing. |
| **Facts** | `definition {fact_id, symbol, name, site}`, `reference {fact_id, symbol, site, roles?}`, `call {fact_id, site, target: exact{symbol} \| ambiguous{candidates} \| dynamic}`. A `site` is `{document, range}` — 0-based, half-open, columns in the document's `position_encoding` (`utf8`, `utf16`, `utf32`, `unspecified`); a fact must cite a declared document and a range that does not end before it starts. Document paths are repository-relative with `/` separators (no `..`, `.`, empty segment, drive letter or `\`). |
| **Opaque identities** | `producer`, `snapshot`, `fact_id` and every `symbol` are compared byte for byte — never trimmed, case-folded or Unicode-normalized (`Raise` ≠ `RAISE`, NFC ≠ NFD). Only empty or NUL values are rejected, and an owner part (`producer`, `snapshot`) may not be whitespace-only (§3.4's `SupportOwner` rule) — whitespace inside any id is kept and significant. One `fact_id` with two different facts is rejected; exact duplicates are one fact. |
| **Capabilities** | `definitions`, `references`, `calls`, `input_bindings`, `output_bindings`. A fact of an undeclared kind is never projected (counted `undeclared_capability`). |
| **Correlation** | candidates are the document's **structural** nodes (value slots, `File` and `Import` nodes excluded). A definition maps to the unique innermost candidate whose span contains the whole site **and** whose `name` equals the fact's `name`. A reference/call site's source is the unique innermost candidate containing the site, or the document's `File` node for a module-level use. "Innermost" means no other candidate nests inside it; two equal or crossing spans are ambiguous. A symbol whose definitions map to two nodes is ambiguous everywhere. Columns in `utf16`/`utf32` are converted to the graph's UTF-8 byte columns against the document's source text when it is readable; otherwise they are used as given and counted (`positions_unconverted`). The input is a set: order never decides. |
| **What projects** | `reference` → `References`, whatever shape the target has. `call` → `Calls` only when the profile declares `calls`, the site is valid, and the target is `exact` and correlates — a declared capability without that site evidence emits nothing. Tier: `Scip` for an `index` producer, `Compiler` for a `compiler` one; `resolved_by` = the producer name; metadata `evidence_producer_version`, `evidence_fact` (`reference`/`call`), and `evidence_roles` when the producer gave any. Definitions are correlation evidence only (the base plane owns `Contains`/`Defines`). Self-references are dropped; a self-call (recursion) is kept. |
| **Input bindings** | `input_binding {fact_id, site, construct, semantics, consumer: {class, member}, producers: [{class, member}], unresolved?}` projects one `flows_to` per resolvable producer, stored `consumer → producer` (§3.2), between the canonical field slots `synthetic("value", "{class}:field:{member}")` (`flow::field_slot_id`, the same function the TypeScript extractor mints them with). `class` correlates through a definition fact like any symbol. Evidence `compiler`, construct and semantics from the fact, tier `Compiler`. A member whose slot is not in the graph is counted `unknown_slot` (no node is fabricated), each `unresolved` read is counted `unresolved_read`, and a consumer that is its own producer is `self_flow`. The site may be a template file the graph does not index (an Angular `templateUrl`); it is location only. The TypeScript base plane gives every property and get/set accessor of a **decorated** class (`@Component`, `@ng.Component`, a renamed import — including `abstract` classes) its field slot — a slot, no flow — so bindings have endpoints; undecorated classes gain none. |
| **Template events** | `event_binding {fact_id, site, construct, output: {class, member} \| null, event, handlers?, payload?, unresolved?}`. **Event delivery is not a call:** each `handlers` method (a producer symbol, correlated by a definition fact) gets an `event-listens` edge (`edge_tags::EVENT_LISTENS`) to the output's field slot, which is defined as the event's **payload producer** (the emitted value, not the `EventEmitter`). Each `payload` target — `{slot: "field", class, member, semantics}` (a host member, `n = $event`) or `{slot: "param", method, param, semantics}` (a handler parameter, `onPick($event)`, slot `flow::param_slot_id`) — receives `flows_to` from that slot, stored consumer → producer, `compiler` evidence; bare `$event` is `value_preserving`, a derived value `may_influence`. The two-way output half `[(x)]` writes the host member from the child's model: the reverse key of the input half, which is never duplicated or reversed. `output: null` is a **confirmed DOM event** (no directive on the node declares the output): counted `dom_event`, nothing projected — no DOM-event node exists and none is fabricated. No `Calls` edge is ever emitted from a template. |
| **What never projects** | everything else is counted in the `EvidenceReport` by reason — `document_not_in_graph`, `unmapped_definition`, `ambiguous_definition`, `ambiguous_source`, `unknown_target` (external, local, unmapped), `ambiguous_target`, `dynamic_target`, `self_reference`, `malformed_range` (also a site that cannot exist in the document's known text), and the adapter's `generated`, `forward_definition`, `module_symbol`. The report also counts `edges_projected`, the distinct public edges the projected facts support (several sites can support one edge). No node or target is fabricated. |
| **Ownership and replacement** | accepted facts are §3.4 support facts owned by `(producer.name, snapshot)` and written with one `replace_edge_supports`: complete replacement, producer isolation, last-support restoration, endpoint erasure — unchanged. `snapshot` must be unique within one graph (include the repository for a multi-repo graph). The generation is the envelope's own when it has one (stale/equal rules unchanged), else the owner's stored generation + 1 (1 for a new owner) — which orders ingestion, not source freshness. An empty envelope retracts everything the owner held. |
| **SCIP adapter** | profile `{name: tool_info.name or "scip", version: tool_info.version or "unknown", class: index, capabilities: [definitions, references]}` — **never `calls`**: SCIP's `SymbolRole` has no call role, so `f()` and `const g = f` are the same role-less occurrence. Typed ranges (SCIP 0.9+) win over the deprecated `repeated int32 range`. `Generated` occurrences, bare `ForwardDefinition`s and module symbols (trailing `/`) are dropped and counted; a malformed range is counted, never clamped to a zero span. A definition is named after the symbol's last descriptor; `local N` symbols are qualified by their document (they are document-scoped in SCIP) and named by the document's `display_name` when there is one. Snapshot: `<repo label or .>:<index path relative to the root, or its file name>`. |

**Support matrix (what is real today).**

| Producer | Status | Definitions | References | Calls |
|---|---|---|---|---|
| scip-typescript 0.4.0 | **real**: pinned sample index (`wicked-estate-resolve/tests/fixtures/scip-typescript-0.4.0`), ingested end to end | yes | yes | **no** (no call role) |
| any other SCIP indexer (scip-java 0.13.1 Java/Kotlin, scip-dotnet 0.2.14 C#/VB, scip-clang 0.4.0 C/C++, rust-analyzer, scip-go, scip-python, …) | same adapter, **no pinned sample** in this repo | yes | yes | **no** |
| Angular compiler 22.2.2 (`adapters/angular-evidence`, companion Node adapter) | **real**: compiler-derived fixtures re-derived in CI; input bindings, outputs and template events | yes (classes, handler methods) | — | — (event delivery is `event-listens`, never `Calls`) |
| COBOL, PL/SQL, ABAP, RPG | **contract fixtures only** (`wicked-estate/tests/fixtures/evidence/`) — no producer integration exists | fixture | fixture | PL/SQL fixture only (modelled on PL/Scope `USAGE = 'CALL'`) |

A contract fixture proves that the envelope can carry a toolchain's identity shapes, not that the
language is supported, precise or taint-ready. None of this is data-flow or taint analysis: a
`References` or `Calls` edge says *what is used or invoked where*, nothing about values.

**Migration.** Before 0.24.0 the `scip` command wrote `Calls`/`References` into the base plane
(start-line correlation over all nodes, so it could land on value slots). Those
base edges are file-owned: the version bump's forced full re-extract on the next `index` retires
them, and `scip` then writes support. No schema change.

**CLI.** `wicked-estate evidence <envelope.json> [--root <dir>] [--repo <label>] [--json] [--db ...]`
ingests one envelope (strict argv; a missing graph, an unreadable or invalid envelope is refused
before any store opens; a labelled graph needs `--repo`; `--root` defaults to the checkout the graph
recorded for that repo and is read only to convert UTF-16/32 columns — the text output counts any
position left unconverted). **Not yet:** no MCP tool; the library entry
point is `ingest_semantic_evidence`. No document digests and no stored record of unprojected
facts (the report is returned, not persisted).

## 4. GraphStore contract

Read methods (`get_node`, `find_symbols`, `neighbors`, `traverse`, `stats`) are `&self`; mutation
(`begin_batch`/`commit_batch`/`upsert_*`) is `&mut self`. `traverse` is **bounded only**
(`max_depth` + `max_nodes` required; unbounded whole-graph walks are out — see research/09).
Any new store MUST pass `wicked_estate_core::conformance::graph_store_suite`, and — run on a fresh
store — `multi_file_contribution_suite` and `support_replacement_suite` (§3.4).

**`remove_file` and shared Import nodes (incr-integrity lane).** `remove_file(f)` removes `f`'s
nodes, edges, and unresolved rows — with ONE exception: a `NodeKind::Import` node located in `f`
is **kept** when at least one *survivor* edge still targets it (an edge whose file is neither `''`
nor `f` and whose source node does not live in `f`). Import nodes are keyed by module specifier
and shared by every importer of the same spec; the unconditional delete used to strand every other
importer's `File→Import` edge (dangling after a deletion-only run, then silently pruned — a §2.1
violation). A kept node is re-homed — both its `file` column and its `location` — to the
deterministic MIN(file) over its survivor edges, so removing the LAST importer deletes it through
the normal path (no islands, no GC pass). Evaluated per `remove_file` call, never against a
batch-start snapshot. Pinned by the conformance kit's shared-Import section.

**Healing an already-damaged DB.** A graph written by a binary from before this fix may carry the
residual dangling edges; they keep the old fate (pruned with a `GRAPH-CLEANUP` log line on the
next run WITH changes). The documented heal is a one-off `wicked-estate index <path> --force` full
re-index.

## 5. Rules engine node and edge kinds

Rules engine entities use first-class `NodeKind` and `EdgeKind` variants:

| NodeKind | Meaning |
|---|---|
| `Rule` | An individual rule (if/then, when/then, allow/deny, decision row) |
| `RuleSet` | A rule container: package, ruleset, policy, decision model |
| `Condition` | The LHS / when / if clause of a rule |
| `Action` | The RHS / then / effect clause of a rule |
| `Fact` | An entity or fact type the rule operates on (data model) |

| EdgeKind | Direction | Meaning |
|---|---|---|
| `Governs` | `Rule → code symbol` | Rule constrains or applies to a code symbol |
| `Evaluates` | `Rule → Fact` | Rule reads/matches on a Fact type (LHS binding) |
| `Produces` | `Rule → Fact` | Rule asserts or modifies a Fact type (RHS output) |
| `InvokedBy` | `code call site → RuleSet` | Code triggers the rules engine at this call site |

Edge direction follows the standard invariant: `source` = dependent, `target` = dependency.
- `InvokedBy`: the call site (source) depends on the RuleSet (target).
- `Governs`: the Rule (source) governs the code symbol (target) — blast-radius of the symbol surfaces the Rule as a dependent.

## 6. Integration boundaries

- **MCP.** [The graph tool list](../crates/wicked-estate-mcp/src/lib.rs#L73-L90)
  includes `SearchEntity`, `TraverseGraph`, `RetrieveEntity` and `BlastRadius`.
  The server can also expose memory, knowledge, proposals and semantic search.
  Use `tools/list` on the connected server to discover the available set.
  [The integration guide](mcp-integration.md) covers read-only mode and setup.
- **SCIP.** [The translator](../crates/wicked-estate-resolve/src/scip.rs#L100-L119)
  reads a protobuf index. [Ingestion](../crates/wicked-estate/src/lib.rs#L5497-L5520)
  correlates it with the selected repository and reports skipped facts. Inspect
  the report before attributing a relationship to compiler evidence.
- **Extra relationships.** [The rule loader](../crates/wicked-estate/src/lib.rs#L2227-L2268)
  reads TOML files directly inside `.wicked-estate-extractors/` at the indexed root.
  Use [the extractor SDK](extractor-sdk.md) for those configuration rules.
- **Runtime grammars.** [The plugin loader](../crates/wicked-estate-extract/src/plugin.rs#L161)
  uses `WICKED_ESTATE_PLUGINS` or `~/.wicked-estate/plugins`. A grammar can load
  native code into the process. Review the [plugin instructions](../PLUGIN.md)
  and the library before enabling it.
