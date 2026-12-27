# Wicked Estate feature inventory

Use this reference to find the relevant command, tool or library.
[Get started](docs/getting-started.md) for a first question. Check
[what’s tested, and the limits](docs/whats-tested.md) for source lines,
test commands and the distinction between automated coverage and a release check.

The release archive contains a command line and a separate MCP server. Features
that need a model, an additional build or another program say so below.

## 1. Architecture

The [engine contract](docs/ENGINE-CONTRACT.md) describes the interfaces for
extraction, resolution, storage, ranking and retrieval.

| Crate | Role |
|---|---|
| `wicked-estate-core` | Types + the five traits + the GraphStore **conformance kit** (the spine) |
| `wicked-estate-extract` | `Extractor` impls — tree-sitter (104 wired readers for languages and formats) + grammar-less line/macro extractors |
| `wicked-estate-resolve` | `Resolver` impls — name / scoped / import-map / relative-import / infra / rules-bridge / SCIP / estate; LSP client library (consumer designed, ADR-009) |
| `wicked-estate-store` | `GraphStore` impls — `MemStore` (reference) + `SqliteStore` (default) |
| `wicked-estate-rank` | `Ranker` — personalized PageRank over CALLS/IMPORTS |
| `wicked-estate-retrieve` | `RetrievalTool` impls — the agent-facing query API + RRF hybrid + embedders |
| `wicked-estate-mcp` | MCP server exposing the retrieval tools over JSON-RPC |
| `wicked-estate` | the `wicked-estate` binary |
| `wicked-estate-bench` | repository benchmark harness and capability matrix |
| `wicked-estate-observe` | OTLP HTTP/JSON exporter (`OtlpSink`) + emission sites (§13) |
| `wicked-estate-overlay` | internal — absorbed from wicked-overlay (XedgeStore cross-engine search layer) |
| `wicked-estate-memory-core` | internal — absorbed from wicked-memory (`MemoryApi` trait + request/query types) |
| `wicked-estate-memory` | internal — absorbed from wicked-memory (memory engine impl) |
| `wicked-estate-knowledge` | internal — absorbed from wicked-knowledge (knowledge engine impl) |
| `wicked-estate-memory-api` | internal — absorbed from wicked-memory (shim crate for clean re-exports, ADR-008) |

**The five traits** (`wicked-estate-core/src/traits.rs`):
- `Extractor` — source file → `Extraction { nodes, local_edges, refs }`
- `Resolver` — `UnresolvedRef[]` + `SymbolIndex` → `Edge[]`
- `GraphRead` / `GraphWrite` (+ `GraphStore` supertrait) — storage
- `Ranker` — importance scoring
- `RetrievalTool` — agent-facing query, JSON in/out

A symbol ID uses a scheme and a qualified name. It can survive line shifts.
Moving or renaming a symbol can change its ID. See [symbol identity](docs/adr/ADR-002-stable-symbol-identity.md).
Use the current [node](crates/wicked-estate-core/src/node.rs) and
[edge](crates/wicked-estate-core/src/edge.rs) definitions when writing a client.
An edge runs from the dependent to the dependency. Impact analysis follows it in reverse.

The [conformance tests](crates/wicked-estate-core/src/conformance.rs) exercise
the graph store interface, including direction and traversal bounds.

---

## 2. Language extraction

The [manifest](crates/wicked-estate-extract/languages.toml) has 115 rows.
The [tree-sitter registry](crates/wicked-estate-extract/src/treesitter.rs#L641)
has 104 wired entries. These counts measure different things. Some rows describe
formats or proposed readers, and some languages have separate extractors.
Look at the kinds of symbols and links you need before relying on any reader.

### Adding a reader

- See [the language guide](docs/add-lang.md) for the manifest, query and grammar
  registration steps. A runtime plugin can add a grammar without rebuilding the core.
- The **capability matrix is generated** from the manifest (`docs/language-coverage-matrix.md` via
  `scripts/gen-coverage-matrix.py`) — not hand-maintained.
- A `≥73` parity test gates regression against the language set.
- `every_wired_query_compiles` test — guards that **every** wired `.scm` compiles against its
  grammar (a query referencing a missing node type would silently disable a language; this catches it).

### tree-sitter extractor (`TreeSitterExtractor`)
- Generic, driven by `.scm` capture conventions: `@code_<kind>.def` + `@code_<kind>.name` for
  definitions; `@call.function` / `@call.method` for calls; `@import` / `@import.source` for imports;
  `@code_extends`/`@code_implements` heritage anchors.
- Emits a `File` node per source file + `Contains` edges to its definitions.
- **Quote-stripping at the shared seam** — string-literal call targets (e.g. COBOL `CALL 'SUB'`) are
  de-quoted so they resolve cross-file/cross-language.
- Skips minified files, classified by line shape (a very long line or a high average line length), never by size alone; `index` names each skipped file.
- Wired grammar families: official `tree-sitter-*` crates + the **arborium** ABI-15 grammar family
  (uniform `language()` API), on the tree-sitter 0.25 runtime (ABI 13–15).
- Notable recently-wired: `swift` (ABI-15, un-deferred after the 0.25 bump), `solidity`, `d`,
  `verilog`, `vhdl`, `thrift`, `starlark`, `cuda`, `arduino`, `apex`, `racket` — each query authored
  against the grammar's real `node-types.json` and verified to extract.

### Grammar-less mainframe extractors (`wicked-estate-extract/src/*.rs`)
The `Extractor` trait is generic — tree-sitter is just one impl. Card/line formats with no grammar
get hand-written line/macro extractors:
- **JCL** (`jcl.rs`) — JOB→Module, in-stream/cataloged `PROC`→Module that contains its steps,
  `EXEC PGM=`/`EXEC proc`→step + cross-language Calls ref, `DD DSN=`→dataset node + `uses` edge
  (handles GDG `(+1)` / PDS `(MEMBER)` suffixes), and a `dd_binding` `<PGM>.<DD>` per DD of a
  program step, which the COBOL `SELECT … ASSIGN TO <DD>` of that program links to.
- **HLASM assembler** (`hlasm.rs`) — CSECT/START/RSECT→Module, DSECT, CALL/EXTRN/WXTRN→Calls refs
  (before the first CSECT: from the File node). BMS map source (`.bms`): DFHMSD→`bms_mapset`,
  DFHMDI→`bms_map`, the definition of the map a CICS `SEND/RECEIVE MAP` links to.
- **RACF security** (`racf.rs`) — RDEFINE→profile, ADDSD→dataset profile, ADDGROUP/ADDUSER,
  PERMIT→`permits`, CONNECT→`member_of`; a PERMIT/CONNECT id with no ADDUSER/ADDGROUP keeps its edge
  through a boundary node with a reason. (security estate)
- **IMS DB** (`ims.rs`) — DBD→database, SEGM→segment (+ `Contains` + `parent`), PSB→`ims_psb` node
  (named by `PSBGEN PSBNAME=`) with PCB→`accesses` and SENSEG→`sensitive_to`. Macro detection is **keyword-based** (robust to indentation). (data estate)
- **MQ MQSC** (`mq.rs`) — DEFINE/ALTER QLOCAL/QREMOTE/QALIAS/QMODEL→queue, CHANNEL, TOPIC;
  QREMOTE RNAME / QALIAS TARGET→`resolves_to`; continuation-line joining; names de-quoted. (messaging estate)
- **COBOL text supplement** (`cobol_links.rs`) — what the grammar can't see, every link from the real
  program Module: `EXEC CICS LINK/XCTL`→`Calls` the program (any language), `SEND`/`RECEIVE MAP`→
  `writes`/`reads` the map, `EXEC SQL`→`reads`/`writes` the `db2_table` (SELECT/cursor/subselect vs
  INSERT/UPDATE/DELETE/MERGE), `COPY`/`EXEC SQL INCLUDE`→`Imports` the copybook (a copybook file
  defines it and `Contains` its fields), `SELECT … ASSIGN TO`→`uses` the JCL DD binding, field uses
  →`References`, and a dynamic `CALL VAR` whose variable holds one literal→`Calls` at Heuristic 0.5.
  A shared target with no defining source indexed is a boundary node with a `boundary_reason`.

### Advanced COBOL / copybook (via `cobol.scm`)
- PROGRAM-ID → named Module (so JCL/HLASM cross-program refs resolve to it).
- Paragraphs / sections → Function; CALL / PERFORM → call refs.
- Data items produce Field nodes. Inspect the source for storage layout and COMP-3 details.
- `REDEFINES` → reference edge; `OCCURS … DEPENDING ON` → reference to the counter field.

### Additional grammars

Estate includes grammars for RPG IV, Progress OpenEdge ABL, PowerBuilder PowerScript,
Visual FoxPro, LotusScript, Informix 4GL and Crystal Reports formulas. Check a
representative file from the dialect you use and compare its definitions with the
results of `query`.

### Runtime language plugins (`src/plugin.rs`, see [PLUGIN.md](./PLUGIN.md))
- A language can be added **without compiling it into the core**: drop a directory —
  `lib<name>.{so,dylib,dll}` (compiled tree-sitter grammar) + `<name>.scm` (query) + `plugin.toml`
  (manifest) — into `$WICKED_ESTATE_PLUGINS` (default `~/.wicked-estate/plugins`).
- Loaded at startup via `libloading` (`dlopen`), ABI-checked (13–15), and registered. Precedence is
  three-tiered (ADR-010): built-in < query-only override (`override_query` in the manifest — user
  `.scm`, shipped grammar) < full grammar override (`override = true` AND the language named in
  `WICKED_ESTATE_PLUGIN_OVERRIDE`). An additive plugin (no override fields) still cannot shadow a
  built-in; an unloadable or ABI-incompatible plugin is skipped with a warning, never aborts; a
  broken override query falls back to the built-in, loudly. Any override change forces a full
  re-extraction at the next index (per-repo `plugin_overrides` audit key).
- Review the license and source of each plugin. Grammar plugins load native code
  in your process. Install only plugins you trust.
- `wicked-estate plugins list` enumerates loaded plugins. Worked example:
  [`examples/plugins/nginx`](./examples/plugins/nginx) (Apache-2.0, deliberately ≠ the MIT core).

### Rules engine extractors
Business-rules logic is extracted into the **same graph as code**, so cross-domain queries work
(e.g. "what code calls this ODM rule set?"). NodeKind `{Rule, RuleSet, Condition, Action, Fact}` +
EdgeKind `{Governs, Evaluates, Produces, InvokedBy}`; `RulesBridgeResolver` connects code call sites
to real `RuleSet` nodes, and the `RulesInventory` MCP tool lists engines + calling code.

| Extractor | Source | Captures |
|-----------|--------|----------|
| `OdmExtractor` | IBM ODM BAL (`.brl`) / IRL (`.irl`) text | Rule, Condition, Action; IRL packages also yield RuleSet |
| `DrlExtractor` | Drools DRL (`.drl`) | RuleSet, Rule, Condition, Action, Fact |
| `BlazeBrlExtractor` | FICO Blaze (`.brl`) | RuleSet, Rule, Condition, Action |
| Rego | OPA/Rego (`.rego`, tree-sitter path) | RuleSet, Rule, Condition, Action, Fact |
| `CamundaDmnExtractor` | Camunda DMN XML (`.dmn`) | RuleSet, Rule, Condition, Action |
| `CorticonExtractor` | Progress Corticon XML (`.ers` / `.erf` / `.ecore`) | RuleSet, Rule, Condition, Action, Fact |
| `DroolsGdstExtractor` | Drools GDST XML (`.gdst`) | RuleSet, Condition, Action |
| `ClipsExtractor` | CLIPS/Jess S-expressions (`.clp`) | RuleSet, Rule, Condition, Action, Fact |
| `ExcelRulesExtractor` | Excel decision tables (`.xlsx`) | RuleSet, Rule, Condition, Action, Fact |
| `SalesforceFlowExtractor` | Salesforce Flow XML (`.flow-meta.xml`) | RuleSet, Rule, Condition |
| `AwsConfigRuleExtractor` / `AzurePolicyExtractor` | AWS Config / Azure Policy JSON | Rule, Condition, Action |

The release binary's `index` reads all formats above except Excel: `xml-rules` is on by default;
Excel needs opt-in `excel-rules` and a sheet config through the library (`ExcelRulesExtractor`),
while `index` reads `.xlsx` as a document.

`.brl` uses Blaze when it recognizes a rule; otherwise it tries ODM BAL's bare `rule "Name"`
headers with `conditions` / `actions` sections. These are heuristic structural maps, not complete
language parsers: BAL keeps at most five condition lines and five action lines per block and has
no synthetic RuleSet, so its rules appear as ungrouped in `rules-inventory`. Mixed Blaze/BAL files
are not combined. If neither extractor finds a rule, `index` prints `RULES-PARSE` and retains the
existing empty Blaze RuleSet and File node. Comments and quoted text do not introduce rule headers or override the selected format.

### Known niche gaps
- VSAM **AIX** alternate-index modeling; ESDS/RRDS vs KSDS access-method distinction.
- **RECFM** (VB/FBA) record formats in JCL DCB — not parsed.
- COMP-3 *usage metadata* surfaced as queryable node attributes (fields exist; PIC/USAGE not yet a field).
- Deferred languages: `nim` (no crate), `pony` (grammar binding is tree-sitter 0.20 — needs a build-shim),
  `asm`/`odin` (3-strikes, parked).

---

## 3. Resolution (two-phase EXTRACT → RESOLVE)

Resolvers take references found during extraction and match them to indexed
symbols. Each resulting edge carries provenance, a resolver name and a confidence
score. [Tier defaults](crates/wicked-estate-core/src/edge.rs#L51) range from
0.3 for tags to 1.0 for parsed facts, SCIP, LSP and compiler evidence. An individual
edge can have a more specific score. These values describe how the link was found.
They are not calibrated probabilities.

**Resolver impls** (`wicked-estate-resolve`):
- `NameResolver` — binds a ref to a project symbol by **unique** name (ambiguous → deferred).
- `ScopedNameResolver` — prefers same-file then same-directory candidate (records the reason in edge metadata).
- `ImportMapResolver` — uses the per-file import map (`UnresolvedRef.hints["imports"]`) to cut same-name ambiguity.
- `RelativeImportResolver` — binds quoted relative specifiers (`./x`, `../y`) in JS/TS/TSX to their
  target File node as `Imports` edges (`resolved_by = relative-import`, ImportMap tier with a per-edge
  0.9 override; exact joined-path match, root-guarded, ambiguity parks).
- `InfraResolver` — resolves IaC/tfstate resource refs (resource-to-resource only).
- `RulesBridgeResolver` — connects code call sites to real `RuleSet` nodes (`rules-engine:*`
  InvokedBy edges; wired into the production `index` slice since 0.15.0).
- `scip_evidence()` — translates a SCIP index (`index.scip`) into the semantic-evidence envelope; `ingest_scip_report_as` correlates it against structural nodes and writes **precise `References`** into the support plane (`docs/ENGINE-CONTRACT.md` §3.5). SCIP has no call role, so it never emits `Calls`; trusted calls come only from a producer that declares `calls` and supplies call sites.
- `estate_edges()` — **cross-domain estate join** (see §7): RACF profiles → datasets / MQ assets by **RACF generic-pattern matching** (`%` / `*` / `**`, most-specific-wins), exact→Parsed, generic→Heuristic.
- The language server client is a library. The release search, lineage and impact
  tools do not query a running language server. See [ADR-009](docs/adr/ADR-009-intent-routed-lsp.md).

To import an existing index without starting external indexers, pass its
path with `wicked-estate scip ROOT --scip-file PATH`. Without `--scip-file`,
Estate can run matching tools, including a TypeScript indexer through `npx`,
even when `ROOT/index.scip` exists. See the [SCIP example](docs/getting-started.md).

---

## 4. Storage

### `SqliteStore` (default backend)
SQLite normally uses a write-ahead log. For a read-only directory, prepare a
single file with `wicked-estate stats --journal delete` using a writable session first.
- **Schema**: nodes / edges / unresolved_refs / files / symbols (intern table) / content / embeddings / edge_history / meta / change-log + FTS5.
- **Symbol interning** — `symbols(sid, sym UNIQUE)`; nodes/edges/refs reference symbols by integer
  `sid` FK (`intern(sym)->i64`). Cuts on-disk footprint when a symbol string recurs.
- **FTS5 full-text search** — bulk DELETE+INSERT rebuild (`bulk_rebuild_fts_for_files`), chunked at
  16 000 to stay under SQLite's 32 766 variable limit on huge repos.
- **Content-addressed source storage** — file bodies stored once, **zstd-compressed**, keyed by
  git sha; `symbol_source()` / `file_content()` reconstruct slices on demand.
- **Vector embeddings** — `embeddings(symbol, dim, vec)` (little-endian f32 blob); `set_embedding`,
  `embedding`, `nearest` (cosine top-k). Dimension is per-row (embedder-consistent).
- **Compaction** — `compact` prunes orphan embeddings/content, stale cache, edge-history beyond
  retention, then VACUUMs; reports `CompactStats`.
- **Dangling-edge prune** — `prune_dangling_edges` (loud `GRAPH-CLEANUP:` marker on cleanup).
- **Capabilities negotiation** — `StoreCapabilities { full_text_search, vector_search,
  server_side_traversal, transactional_batch, shared_writers }`; retrieval negotiates against it.
- **Bounded traversal** — `traverse` uses a bounded recursive CTE with `max_depth` + `max_nodes` +
  `min_confidence` + edge-kind filter. No unbounded whole-graph walks.

### `MemStore` (reference impl)
An in-memory implementation for tests and temporary work. The graph disappears when the process exits.

### `PostgresStore` (`--features postgres`)
Both release programs include this backend. A source build needs the `postgres`
feature. Supply a schema for each store. See [team setup](docs/team-runtime.md).

- Several processes can write to the shared database.
- Recursive queries run in Postgres. Text search uses `tsvector` and optionally `pg_trgm`.
- The [conformance test](crates/wicked-estate-store/tests/team_runtime.rs#L79)
  needs `TEST_POSTGRES_URL`. A skipped database setup cannot validate a team store.
- [Some commands](docs/team-runtime.md#which-commands-can-use-a-team-graph) need
  SQLite. Package linking and MCP vector search are among the local operations.
- Global process-wide `OnceLock<Runtime>` keeps the connection-pool keepalive tasks alive across
  blocking calls (important detail: per-call runtime teardown kills pool background tasks).
- `SurrealStore` is a separate build option with no `open_store` factory route.
  A release CLI cannot use it as a database target.

---

## 5. Retrieval — the agent-facing API

`RetrievalTool` impls (`wicked-estate-retrieve`), JSON in/out, exposed via MCP:
- `SearchEntity` — name/FTS symbol search.
- `RetrieveEntity` — fetch a symbol + its immediate neighborhood.
- `TraverseGraph` — bounded graph walk.
- `Path` follows an ordered route between two symbols.
- `ExportScope` returns a bounded, paginated graph for one name at the requested commit.
- `BlastRadius` follows resolved dependents, including `uses` and `protects` links.
  Check depth, unresolved references and any remaining pages.
- `Lineage` follows dependencies, or `flows_to` for value flow in JavaScript and TypeScript.
- `ContextBundle` — the MCP-exposed scoped, ranked context bundle (source + callers + dependencies).
- `ContextPack` — budget-bounded context variant (in-crate; not on the MCP surface).
- `FetchContent` — source slice retrieval.
- `RulesInventory` — lists rule engines + rule sets and the code that calls them (§2 rules layer).
- `rules.recall` — faceted, severity-ordered recall of conformance `Rule` nodes (`PAT-*`/`POL-*`);
  facets: language/layer/framework (wildcard), severity/rule_type (exact), scope subtree prefix,
  projects (a project rule only when its project is named; omitted = global rules only).
- `RankHotspots` — top symbols by PageRank over `Calls` + `Imports` edges (see §6 for the edge set).
- `Communities` — detected symbol communities (Louvain over `Calls` + `Imports` edges).
- `SemanticSearch` queries a local vector index when the stored model and dimensions match.

**Hybrid retrieval** — graph + FTS5 core, embeddings an **optional** sidecar, fused via **RRF**
(reciprocal-rank fusion; `hybrid_search`, `semantic_search`, `cosine_similarity`).

### Embedding choices

Release builds use lexical `HashEmbedder`. Source builds can opt into
`model2vec`, `fastembed` or both. [The model selection code](crates/wicked-estate/src/lib.rs#L6095)
tries enabled models in the order `fastembed`, `model2vec` and then hash.
Check the `EMBED-FALLBACK` diagnostic and rebuild a local vector index when switching
models. See [the build example](docs/getting-started.md#11-semantic-search).

### Interpreting an answer

A missing symbol, a bounded search and a complete walk with no dependents are
different outcomes. Read the diagnostics, confidence, source and index age.
Follow `next_cursor` for a paged reply. The
[coverage guide](docs/whats-tested.md#trace-a-change) points to the tests.

---

## 6. Ranking
`wicked-estate-rank` — (personalized) **PageRank** over CALLS/IMPORTS via power-iteration (empty seeds = uniform =
global PR). Used to rank "most important symbols" (`rank` command) and to budget ContextPack output.

**Which edges count.** PageRank (`rank`/`hotspots`, MCP `RankHotspots`, and the ordering in
`ContextBundle` and `graph-view`), Louvain community detection (`clusters`, MCP `Communities`)
and the community summaries count **`Calls` and `Imports` edges only**, each at weight 1.0. Every
other edge kind is ignored, including **`References`**. That covers all SCIP evidence: `scip` writes
`References` only (SCIP has no call role), so running `scip` does not change rank, hotspots or
communities. For you this means a symbol that is only referenced, never called or imported (a
constant that is only read, a function only passed as a value), ranks low; a symbol with no
`Calls` or `Imports` edge in either direction is a singleton and is left out of communities.
Source: `crates/wicked-estate-rank/src/lib.rs` (`build_graph`), `community.rs` (`collect_edges`)
and `cluster_summary.rs`. Whether `References` should count is an
open question (#294).

---

## 7. Estate mapping (ADR-004)

A release build reads Terraform, CloudFormation and Kubernetes definitions.
Use `tfstate` to import a Terraform state file. `drift` compares the resources
in that snapshot with declarations in the graph. Check when the file was written.

The [cloud collector library](docs/getting-started.md#20-cloud-collectors) has
optional AWS and Azure features. The release CLI offers no live inventory command.
The Google Cloud collector returns an error.

- **Mainframe estate** — RACF (security), IMS DBD/PSB (data), MQ MQSC (messaging) extractors (§2).
- **Cross-domain join** — `estate_edges` links the **same physical asset across domains**: a RACF
  dataset profile `protects` a JCL dataset; a RACF `RDEFINE MQQUEUE` `protects` an MQ queue — by RACF
  generic-pattern matching, most-specific-wins. So `blast-radius <dataset>` returns the JCL step that
  *uses* it **and** the RACF profile that *protects* it in one query.

---

## 8. Cross-language & semantic linking

- **Cross-language reference resolution** — a reference in language A resolves to a definition in
  language B by name. Permanent regression test (`cross_language_estate.rs`, 9 assertions):
  JCL `EXEC PGM=`→COBOL, HLASM `CALL`→COBOL, COBOL `CALL 'x'`→COBOL, JCL+RACF→dataset (uses+protects),
  RACF+MQSC→queue (protects + resolves_to), IMS DBD/SEGM hierarchy.
- Use [`semantics`](docs/getting-started.md#record-a-requirement) to record
  a requirement. `by-requirement` looks it up by exact text. Record who checked
  the implementation when marking it validated.

---

## 9. MCP server

`wicked-estate-mcp` is a JSON-RPC 2.0 server over standard input and output.
See [all the tool names](docs/mcp-integration.md#tool-inventory) and the
[registration examples](docs/mcp-integration.md#claude-code).

With all stores available, the standard writable server lists 37 tools.
The graph has 13, memory 9, knowledge 11 and proposals 4.
`SemanticSearch` is an optional additional tool. `--readonly` hides and refuses
14 write tools. It can still queue a pending proposal in an existing local
memory store. A read-only Postgres memory store refuses submissions.

---

## 9a. Memory and knowledge
The graph, memory, knowledge and the links between stores each have a separate
location. Each defaults to a local file and can use a distinct Postgres schema.
The [storage guide](docs/team-runtime.md) lists the settings. Scopes and
visibility filters guide retrieval. They provide no login or per-user access control.

### Memory (`wicked-estate-memory`, 9 tools)
- **Scoped capture and recall** — hierarchical scopes (`org:acme/agent:claude`); tiers
  `working|episodic|semantic|procedural|archival`. `memory.recall` is token-budgeted and inherits from ancestor
  scopes (`scope_prefix` flips it to the subtree); each item carries `memory_id`, `scope`, `content`, `tier`, `score`.
- **Operator memories** — an explicit operator scope applies across projects; project memories stay in their project.
- **Facts linked to code** — `memory.learn` stores a fact and links it to code symbols in one step.
- **Reflection** — `memory.reflect` deletes working memories older than 24 h first (a summary built over one is
  removed, then rebuilt from its surviving durable sources), distils episodes into facts, promotes reinforced facts
  to skills, and archives aged low-salience memories.
- **Browse and erase** — `memory.list` (the active in-scope set with facets, for a management surface),
  `memory.coverage` (active counts by tier and kind), `memory.retire` / `memory.unretire`
  (hide from recall / restore with the same id), and `memory.erase` (permanently remove one id,
  or everything under a scope prefix, including retired memories). `memory.list {retired: true}`
  lists only retired memories with `retired_at`. `memory.list {admit_for: {scope, intent}}`
  applies recall's ancestor/operator/locked-layer and facet admission without ranking or budgeting;
  it cannot be combined with `scope_prefix` or `retired:true`.
- **Propose, then approve** — `proposal.submit` queues an inert `memory`, `knowledge` or `policy:<type>`
  proposal. The server records its origin. A writable agent can approve its own suggestion.
  `proposal.list`; `proposal.approve` promotes it (a `policy:*` proposal is handed back for steering);
  `proposal.reject`.

### Knowledge tools (`wicked-estate-knowledge`, 11 tools)
- **Documents** — `knowledge.ingest` (a document as doc + chunk nodes), `knowledge.write` (one doc, section,
  chunk or concept), `knowledge.relate` (typed relation with confidence and provenance), `knowledge.relate_code`
  (a link to code symbols), `knowledge.coverage` (counts by class).
- `knowledge.forget` removes documents by ID, citation or scope. Check the target carefully.
- `knowledge.recall` uses lexical matching in a standard release.
  [When a semantic model is active](crates/wicked-estate-knowledge/src/engine.rs#L2172),
  vector matches can contribute. `knowledge.recall_about_code` follows stored links to symbols.
- **Live-source structure** — `knowledge.replace_source` writes one COMPLETE generation of a live source's
  structure (one doc per relation or tool, with sections: names, types, keys, declared enum literals; never rows)
  under scope `source:<id>`. The knowledge side of a generation is one transaction: absent docs are tombstoned,
  and a failed generation commits no knowledge change and no tombstone (a document's links, below, are staged
  before it as hidden rows, which the source's next generation cleans up). An older generation is refused, and
  the same number must carry the same content (fingerprint). A write tool (refused under `--readonly`).
- **The source catalog** — `knowledge.source_catalog`: one source's complete typed catalog, paged (byte-bounded,
  fixed per generation); a pinned generation that moved is an error, never a mixed page. Its text is marked
  untrusted (data, never instructions).
- **Visible-filtered reads** — every knowledge read but `coverage` takes `visible` (the `source:<id>`, `repo:<id>`
  and `project:<id>` deps a caller may see). An item is returned only when all its deps are visible, checked inside
  each candidate list before the `k` cut, RRF and the token budget, so hidden knowledge never crowds visible
  knowledge out. A hidden source answers like an unknown one. Knowledge with no deps (everything written before
  the knowledge plane) is returned as before.
- **Typed edges and `knowledge.neighbors`** — typed edges `describes`, `joins`, `governed_by`, `measures`,
  `tracked_in`, `addresses`, `closes`, `derived_from` between knowledge nodes, code symbols and control endpoints;
  `knowledge.neighbors` walks them (depth 1-3, at most 100 nodes and 200 edges, `truncated` when a bound bites),
  leaving out any node or edge whose deps are not all visible.
- **Data shapes through the proposal queue** — a `knowledge` proposal may carry `relate[]` (links to knowledge
  nodes) and `relate_code[]` (links to code symbols, each naming its repo; a proposal filed under a `repo` facet may
  link only that repo's code). Approval derives the node's deps from its endpoints and
  refuses a declared `deps` that differs; it is journalled, so a half-done approval is never visible. A
  write-mode server's start-up sweep completes an interrupted approval whose proposal is approved, and rolls back
  any other once its journal is older than 120 s (a younger one stays hidden until a later sweep or a retry).
- **Trackers and the `control` store** — a project-management tracker (crew registers GitHub
  Issues or Jira) is a catalog of its own: `replace_source` takes a tracker id (`trk_…`) and everything about it
  carries the dep `source:<tracker id>`. The `control` store names crew's endpoints as link ends: `project:<id>`,
  `repo:<id>`, `pr:<repo id>#<n>` and `run:<id>`. A document may own typed `links[]` (`tracked_in`, `addresses`,
  `closes`, …) to control or knowledge ends; each link is stamped with its document's generation, so a reader
  keeps it only while that generation is live: a write interrupted before the knowledge transaction commits
  leaves only hidden rows, and one interrupted after it leaves the new generation visible (stale rows stay hidden
  until the next generation cleans them up).
  `knowledge.neighbors` accepts `store: "control"` as a start; a control end is shown only when its own deps are
  visible. This uses the existing `knowledge.neighbors` tool.

---

## 10. CLI

Use `wicked-estate --help` for the command list. The [argument table](crates/wicked-estate/src/cli_flags.rs)
and [command guide](docs/getting-started.md) cover options and limits.

| Task | Commands |
|---|---|
| Read code or documents | `index`, `watch`, `convert`, `scip`, `evidence`, `plugins list` |
| Trace changes | `query`, `resolve`, `source`, `path`, `blast-radius`, `traverse`, `lineage`, `supports` |
| Explore a graph | `context`, `rank`, `clusters`, `graph-view`, `entrypoints`, `leaves`, `dead-code`, `nodes`, `semantic` |
| Record what code does | `semantics`, `by-requirement`, `annotate`, `annotations`, `stale-annotations`, `write-batch` |
| Check rules or infrastructure | `rules-inventory`, `rules-recall`, `tfstate`, `drift` |
| Compare maps or revisions | `link`, `correspond`, `fingerprint`, `changed-since` |
| Operate stores | `stats`, `export`, `subscribe`, `misses`, `import-telemetry`, `compact`, `redact-store`, `migrate`, `team provision` |

---

## 11. Git integration & incremental indexing
- **Repo provenance** — `collect_repo_info` shells git once per field (commit, branch, remote, dirty);
  never panics if git absent/not-a-repo. Surfaced by `stats`.
- **Per-file git sha** — `file_git_sha`; content rows keyed by sha.
- **Incremental index** can skip unchanged files by digest. Changes sometimes require additional files to be read again. `remove_file`
  clears nodes/edges/content/embeddings + archives edges to history — **target-aware** since 0.15.0:
  a shared `Import` node that other files' edges still reference is kept and re-homed, not deleted (#132).
- **Edge-history (read-only log)** — opt-in `--history`; old edges archived by `git_sha` on file change
  (`edge_history(file)` → `HistoricalEdge[]`), pruned beyond retention by `compact`.
- **Watch mode** — initial index then reactive re-index on file changes (notify/debouncer).
- **Change-log / subscribe** — `changes_since(cursor)` + `subscribe --since <seq>` emits JSONL
  `{seq, op, target}` + a resumable `next_seq` cursor.

---

## 12. Multiple repositories

[Label and link](docs/cross-repo-links.md) the repositories in one local SQLite graph
to inspect supporting evidence for package imports. Run `link` again after changing
a member. `cross-graph` is deprecated and compares names across separate maps.

---

## 13. Observability

An optional [OTLP HTTP exporter](docs/getting-started.md#19-opentelemetry-instrumentation)
uses `WICKED_OTEL_ENDPOINT`. Review the attributes sent to the collector and
verify receipt in your environment.

---

## 14. Footprint and performance

A local graph stores source text. Use `stats` to examine the indexed repository.
Keep a backup before using `compact` to remove unused data and old history.
Measure resource use on your own project with the benchmark package.

---

## 15. Benchmark harness (capability) · (agent A/B: arithmetic only, no runner)
`wicked-estate-bench` runs a **capability benchmark** per repo: index speed, footprint, edge and
resolver breakdowns, a language matrix, blast-radius latency, and a matched-population **direct
reference resolution** diagnostic (`null` when its denominator cannot be read). It also has a
**memory recall@5 gate** (`--recall`, exit 1 below the gate). Sanity-gated, not a frozen numeric
baseline. The agent A/B types (`EvalReport`, `TaskOutcome`) are aggregation arithmetic with tests;
there is **no** runner that executes baseline-vs-treatment agent tasks, and no golden-set scorer.
An unknown flag or a missing path is a usage error, and a repo that fails to benchmark fails the run.

---

## 16. Tests and builds

[The CI workflow](.github/workflows/ci.yml) defines the checks. Some need an
optional feature, a model download or a Postgres instance. Check the [test
inventory](docs/whats-tested.md) before applying a result to your environment.

## 17. Design decisions

See the [decision records](docs/adr/) and [design notes](docs/DESIGN-NOTES.md).
They describe implementation choices and some proposed work. A design record alone
cannot tell you whether a release includes a feature.

## 18. Limits

- Some mainframe layouts, including VSAM alternate indexes and record format
  details, need manual review. Consult the [reader matrix](docs/language-coverage-matrix.md).
- Search quality on the small model fixtures does not predict performance on
  another repository. The [benchmark method](docs/benchmark-methodology.md)
  explains what is measured.
- The server provides guidance. File, shell and database permissions still matter.
  [Storage and access](docs/team-runtime.md) explains how to choose a shared store.
- [Coverage and limits](docs/whats-tested.md) lists the specific tests and the
  remaining checks for installations, projects and external services.
