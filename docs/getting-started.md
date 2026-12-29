# Get started with Wicked Estate

Build an index, query it and connect an agent. Start with one repository on SQLite.
For shared projects, read the [team store guide](team-runtime.md) before moving data.
Historical transcripts in this guide come from versions 0.13 through 0.15. Names, counts and
output formatting can differ on current releases. See [what’s tested](whats-tested.md).

> **Upgrading from 0.14.x or earlier?** 0.15.0 re-mints definition SymbolIds (symbol-id scheme 3)
> and forces a full re-extraction of each previously indexed repo — read
> [`docs/MIGRATION-0.15.md`](./MIGRATION-0.15.md) first (embeddings, SCIP edges, and annotations
> on churned ids need re-running).

---

### Try a small example

[Install the binaries](../README.md#install) or [build from source](#1-build).
You need only the command line for this example. Create an empty folder and save
the following three functions in a file named `example.rs`. No compiler is needed.
The example uses the call chain from the [index test](../crates/wicked-estate/tests/e2e.rs#L16).

```rust
fn util() {}
fn service() { util(); }
fn handler() { service(); }
```

Run these commands in that folder. The explicit `--db` keeps the sample in its own
local file even on a machine configured for a team graph.

```sh
wicked-estate index . --db example.db
wicked-estate query util --json --db example.db
wicked-estate blast-radius util --db example.db
wicked-estate path handler util --db example.db
```

Look for `service` and `handler` in the dependents. The path goes from `handler`
through `service` to `util`. Follow the path in the file and compare the confidence
of each link. Try `wicked-estate blast-radius utli --db example.db`. The
misspelling is deliberate. Check the name before treating a miss as evidence
that nothing depends on a function.

On a real repository, review the indexing diagnostics and the age of the map. Re-run
`index` after a change. Keep the database out of version control because it can
contain source text. See [masking and storage](secret-redaction.md).

## 1. Build

Skip this section if you installed a release archive. From the root of a source checkout,
build the CLI and the agent server. Put `target/release` on your `PATH` or invoke the
programs by their full paths. For a team database, use the [Postgres build](#18-postgresql-backend).

```sh
cargo build --release --locked -p wicked-estate -p wicked-estate-mcp
```

Produces two binaries:

| Binary | Purpose |
|--------|---------|
| `target/release/wicked-estate` | CLI — index, query, blast-radius, path, lineage, traverse, rank, rules-inventory, rules-recall, source, stats, scip, semantic, watch, subscribe, compact, tfstate, drift, cross-graph, clusters, context, annotate, nodes, resolve, export, plugins list, … |
| `target/release/wicked-estate-mcp` | MCP stdio server for agents. Check `tools/list` for this session’s tools and store notices. |

The release archives include Postgres support. Building these two packages without
extra features gives you local storage. Runtime grammar plugins load native libraries.
The Linux archives require glibc 2.28 or later.

### How every command reads its arguments

Every command checks its whole argument list before it opens a store. Any of the following exits
non-zero with the command's usage line and the offending flag or operand on stderr, writes nothing
to stdout, and creates no database:

- an unknown flag, or one that belongs to another command;
- a value of the wrong type. Counts such as `--limit`, `--top`, `--budget` and `--since` are
  non-negative integers. Scores such as `--min-score` and `--resolution` are finite, non-negative
  numbers. `--confidence` is `0.0`–`1.0` and `--eps` is `0.0`–`2.0`. Closed sets such as
  `--weight graph|semantic`, `--format ndjson|json` and `--validated true|false` (or `1|0`,
  `yes|no`) accept nothing else;
- an empty value, a missing value, or a value that is itself a `--flag`;
- `--flag=value` on a flag that takes only `--flag value`. Use separate arguments by default.
  The [parser](../crates/wicked-estate/src/cli_flags.rs) also accepts inline values
  for `--repo` and `--as`, `blast-radius --depth` and `--cursor`, and `migrate --on-conflict`.
- a flag given twice. Two flags repeat by design and use every value in order: `cross-graph --db`
  and `graph-view --ignore`;
- a missing operand, or one too many (`stats foo`, `query a b`);
- a required flag left out (`annotate --key/--value`, `correspond --db-a/--db-b`, at least one
  `cross-graph --db`/`--dbs`), or a comma list with an empty item (`--symbols a,,b`);
- a flag the command would ignore in that combination:
  - `semantics --validated` and `--validated-by` must be given together;
  - `clusters --k/--eps/--min-pts` need `--weight semantic`, and
    `--resolution/--package-bias/--hierarchical/--summary` are graph-mode only;
  - `--eps`/`--min-pts` don't combine with `--k`;
  - `--summary` needs `--json`;
  - `nodes --kind` doesn't combine with `--annotated-with`, and `nodes --semantics` needs
    `--json`;
  - `source --max-*-chars` needs `--json`;
  - `export --nodes-only` doesn't combine with `--edges-only`;
  - `graph-view --focus` doesn't combine with `--limit 0`;
  - `index/watch --history` and `index --embeddings` don't combine with an in-memory store,
    whether `--db :memory:` names it or `WICKED_ESTATE_DB=:memory:` makes it the default.

A malformed value never falls back to a default; a default applies only when the flag is absent.
`-` and `-1` are operands and `-x` is a flag. There is no `--` end-of-options separator.
`--help`/`-h` is a help request only in flag position: after `--db` it is a refused value.

---

## 2. Index a repo

```bash
wicked-estate index <path> [--db <file|:memory:>]
```

Without a flag or [environment override](team-runtime.md#selection-rules-estate),
the graph defaults to `.wicked-estate/graph.db` in the current directory. Specify
`--db` consistently when running a command from a different directory. A graph
created with `:memory:` disappears as soon as the command exits.

### Optional flags

| Flag | Behaviour |
|------|-----------|
| `--db <file\|:memory:>` | Override the default DB path (`.wicked-estate/graph.db`). Use `:memory:` for a throwaway graph. |
| `--history` | Opt-in to edge-history archival. Preserves provenance across re-indexes. Default: off (reduces bloat). |
| `--embeddings` | After indexing, compute and store embedding vectors for every symbol. Required before `semantic` search. Default: off. |

**Example — index this repo:**

```
$ wicked-estate index .
indexed . (.wicked-estate/graph.db) → 191 nodes, 244 edges, 22 files
  "calls" = 87
  "contains" = 104
  "imports" = 53
```

**Example — index a small demo:**

```
$ wicked-estate index ./demo --db /tmp/demo.db
indexed ./demo (/tmp/demo.db) → 8 nodes, 11 edges, 2 files
  "calls" = 4
  "contains" = 5
  "extends" = 1
  "imports" = 1
```

### What gets indexed

`wicked-estate index` extracts symbols and references, resolves links and writes
the result into the selected store. The code walk skips hidden and ignored files,
as well as [selected paths](../crates/wicked-estate/src/lib.rs#L1910) such as
`target`, `node_modules`, `dist` and `build`. A walked file that no wired extractor
reads is not indexed, and `index` reports it on stderr, one line per extension and reason
(`NOT-INDEXED: .ddl: 6 file(s): <reason> (e.g. <path>)`), then a total. Check
`wicked-estate stats` after indexing to confirm coverage.

The [tree-sitter table](../crates/wicked-estate-extract/src/treesitter.rs#L641)
has 104 wired readers, including programming languages, markup and configuration formats.
Coverage varies. Some readers identify definitions only. Estate also reads JCL, HLASM,
BMS, RACF, IMS and MQ, and finds `EXEC CICS` and `EXEC SQL` links in COBOL programs. These mainframe exports are not read yet and
are reported as NOT-INDEXED ([#662](https://github.com/mikeparcewski/wicked-estate/issues/662)):
Db2 DDL (`.ddl`, `.db2`), CICS CSD resource definitions (`.csd`), HLASM macro library members
(`.mac`), mainframe control cards (`.ctl` that is not VB6) and scheduler definitions (`.ca7`,
`.controlm`). DDL saved as `.sql` is read by the SQL extractor, which takes `CREATE TABLE` and
`CREATE VIEW`. See
the generated [coverage matrix](language-coverage-matrix.md) for details, and
`wicked-estate plugins list` for runtime-loaded grammar plugins.

---

## 3. Query — find symbols by name

```bash
wicked-estate query <name> [--db ...]
```

Matches an exact symbol name and returns its kind, name and location. A miss may include spelling suggestions.

```
$ wicked-estate query bark --db /tmp/demo.db
1 match(es) for 'bark':
  Function bark (example.py:9)
```

---

## 4. Blast-radius — what depends on a symbol

```bash
wicked-estate blast-radius <name> [--depth N] [--json] [--db ...]
```

Follows resolved dependencies in reverse, including calls, imports and inheritance.
For a name shared by several symbols, use `wicked-estate query NAME --json` to
choose the right `symbol_id`. Pass it as `blast-radius --id "SYMBOL_ID"` in place
of the name. For a large JSON answer, repeat the command with `--cursor` set to
the previous page’s `next_cursor` until no next page remains.

The walk goes up to `--depth` hops (default 12, maximum 24, the same ceiling as the MCP
`BlastRadius` tool). If the walk stopped at the depth horizon while more dependents exist, the
coverage line ends with `CUT AT depth=N`; re-run with a larger `--depth` to follow them. For a
name that resolved, it always prints a coverage line; do not read an empty result as "safe to
change" without reading it. A name that resolved to nothing is reported as a miss (below).

```
$ wicked-estate blast-radius bark --db /tmp/demo.db
3 symbol(s) depend on 'bark':
  File main.py (main.py:1)
  Function speak (example.py:6)
  Function main (main.py:3)
coverage: 3 resolved dependent(s) within depth 12; 0 unresolved call(s) reference 'bark' —
best-effort static resolution, MAY be incomplete (precise tier pending)
```

### A name that resolves to nothing is a miss, not a leaf

Names resolve exactly and case-sensitively. When `<name>` matches no symbol, `blast-radius` does
not print an empty dependent list. It says the name did not resolve and ranks the closest
indexed names: case-insensitive matches first, then qualified forms (`OrderService.create`),
then prefixes, then near-spellings. It prints no coverage line, because there is no resolved
symbol to cover. Re-run with the symbol you meant:

```
$ wicked-estate blast-radius Bark --db /tmp/demo.db
no symbol named 'Bark' — did you mean:
  Function  … example.py/bark().  (example.py:9)   [case-insensitive]
```

`--json` keeps every usual key and adds `resolved: false`, `query`, `suggestions` (`symbol`,
`name`, `kind`, `file`, `line_1based`, `match_reason`, `distance`) and `suggestions_truncated`.
A resolved symbol says `resolved: true`. The same miss handling applies to `query`, `source`,
`annotations`, `annotate`, `fingerprint`, `path`, `graph-view --focus`, `cross-graph` and the
bridged commands (`traverse`, `lineage`, …), and to the MCP `SearchEntity`, `BlastRadius`,
`Path` and `ContextBundle` tools. A `NAME-MISS:` diagnostic gives candidates. Check the name and run the query again.

Writable local SQLite graphs keep a `search_misses` log. Read-only connections
and Postgres graphs have no such log. Use `misses` on the local graph to inspect
recurring misses and current suggestions.

```bash
wicked-estate misses [--since <epoch-ms>] [--limit N] [--json] [--db ...]
```

### Coverage semantics — read this

The coverage line is mandatory (agent-behavior rule R3). It tells you:

- **resolved dependent(s)** — edges the resolver could assign a target. These are the dependents
  the graph *knows about*.
- **unresolved call(s)** — references to the symbol's name for which no resolver emitted an
  attributed edge (see `docs/ENGINE-CONTRACT.md` §2.1 — one count per unresolved reference;
  repeat call sites of an already-resolved relationship are never counted).

Review unresolved references before acting on the answer. Even a zero count can
miss calls assembled from text at runtime. In TypeScript and JavaScript, `scip` can
add reference evidence. It does not turn a reference into a call.

### Path — the route from A to B, not just that B is reachable

```bash
wicked-estate path <from> <to> [--max-depth N] [--json] [--db ...]
```

Blast-radius answers *which* symbols are connected. `path` answers *how* — the ordered hops, so
you can name the intermediate functions and open only those files instead of the whole impacted
set.

```
$ wicked-estate path http_handler db_write --db graph.db
3 hop(s) from 'http_handler' to 'db_write':
  http_handler (src/app.rs:4) -> service_create (src/app.rs:3)  [Calls] confidence 0.65 (scoped-name-resolver)
  service_create (src/app.rs:3) -> repository_save (src/app.rs:2)  [Calls] confidence 0.65 (scoped-name-resolver)
  repository_save (src/app.rs:2) -> db_write (src/app.rs:1)  [Calls] confidence 0.65 (scoped-name-resolver)
```

`<from>` and `<to>` are each an exact symbol name or a `SymbolId` — the form `SearchEntity` and
`TraverseGraph` hand back, so an agent can pass an id straight through. `--max-depth` accepts
`1..=16` and defaults to 12; a value above 16 clamps.

Every hop carries the confidence and resolver of the edge it came from, so a heuristic route
never reads as a proven one (R7). The `0.65` above is `scoped-name-resolver`, not a precise SCIP
edge.

**How to interpret a missing path**

| Outcome | What it means |
|---|---|
| `no path found` + `coverage: the whole reachable set was searched` | No route exists in the searched graph. |
| `coverage: no route in the RESOLVED graph` | Unresolved references could still connect these symbols, or the tool could not count them. A route may exist. |
| `no path found` + `bound: the walk reached its depth frontier` | The search was cut off. A route may exist beyond it — raise `--max-depth`. |
| `no path found` + `bound: the walk exhausted its node budget (5000 nodes)` | The search was cut off by the number of nodes it may visit, not by depth. A route may still exist. |
| `no path: '<x>' did not match any symbol name or SymbolId` | You named something that is not in the graph. |

`--json` prints exactly one document with `hops`, `found`, `depth_bounded`, `node_bounded` and
`unresolved`. Each hop's `source` and `target` are denormalized (`symbol`, `name`, `kind`,
`file`, `line`, `line_1based`), so a script never needs a second command per hop.

The same query is available to agents as the MCP `Path` tool (§10).

### Lineage — what a symbol depends on, or where its value goes

```bash
wicked-estate lineage <symbol> [--depth N] [--relation flows_to] [--cursor S] [--json] [--db ...]
```

The CLI twin of the MCP `Lineage` tool (§10), run on the RetrievalTool→CLI bridge
(`crates/wicked-estate/src/tool_bridge.rs`), so it shares `traverse`'s contract below.
Without `--relation` it is dependency lineage over `Calls` + `Imports`. With `--relation flows_to`
it is **static semantic value lineage**, producer → consumer, over the evidence-bearing `flows_to`
graph — not taint analysis, not compiler-exact data flow, and not a claim about runtime behaviour.

- `<symbol>` is an exact name or a `SymbolId`, resolved by the same rule as `path` and `traverse`
  (an exact id is checked first, so a value-slot id such as a `RouteParam:id` source, a local or a
  parameter works although name search hides those slots). A name several symbols share fails and
  lists the ids; one that matches nothing fails with `no symbol named …`; a missing `<symbol>` is
  a usage error. **Changed in 0.24.0:** `--symbol` is gone, and an unknown id is an error (exit 1)
  rather than an empty answer with exit 0.
- `--depth` defaults to 24, the tool's ceiling (**changed in 0.28.0**, was 8). A chain deeper than 24 hops is still cut there, and says so (`depth_horizon_reached`). A value above the tool's ceiling (24) is clamped **by the tool** and
  reported as `CLAMPED: depth=… is above this tool's ceiling; used depth=24`; `0` is the floor.
- `--relation` accepts only `flows_to`. Flags are strict, as for every bridged command.
- The answer is **paged** (**new in 0.28.0**, #279). A reply that does not complete the answer has
  `truncated: true` and a `next_cursor`. Pass it back with `--cursor <next_cursor>` for the next
  rows of the same answer, and repeat until `next_cursor` is `null`. The pages then join into exactly
  the answer the bounded walk produced. That answer is the whole graph only if the last page also
  has `truncated: false`; `depth_horizon_reached` or `node_cap_reached` name a cut the walk made. A cursor from another query, or from before a re-index changed the answer, is
  refused (exit 1); restart without `--cursor`. `total` counts the whole answer, and `page` says
  which rows this reply holds.
- A `--db` that does not exist (a bare path or `sqlite://<path>`) or is zero-length is an error;
  `lineage` never creates a graph.

`--json` writes the tool's `content` unchanged — the MCP `Lineage` response's first text block —
as exactly one JSON document on stdout, and every diagnostic on stderr, one per line, ending with
the real freshness statement (`STALENESS: N commit(s) since last index …`, `STALENESS: 0 commits
since last index`, or `STALENESS: unknown …`; per repo on a multi-repo graph). **Changed in
0.24.0:** before, `--json` printed `{"content", "diagnostics"}` on stdout. Text mode prints each
node row and, for `flows_to`, each hop with its `flow_semantics`, `flow_evidence`, confidence,
resolver, rule ids and site, names any depth, node-cap or budget cut, then the diagnostics — all on
stdout. Row `line` values in `--json` are the tool's **0-based** lines; text mode prints 1-based
`file:line`. The one 25K-char R4 budget is the tool's; `crates/wicked-estate/tests/lineage_cli.rs`
pins CLI `content` against a direct invocation and the MCP response.

### Traverse — walk the graph from a symbol, as the MCP `TraverseGraph` tool does

```bash
wicked-estate traverse <symbol> [--depth N] [--direction dependencies|dependents|both] [--edge-kinds a,b] [--max-nodes N] [--json] [--db ...]
```

The MCP `TraverseGraph` tool from the CLI (see §10's tool table for its defaults and ceilings).
`traverse` runs on the RetrievalTool→CLI bridge (`crates/wicked-estate/src/tool_bridge.rs`),
the same mechanism as `rank`: the walk, its ceilings and its document are the tool's; the CLI
adds only argv parsing, operand resolution and freshness.

- `<symbol>` is an exact name or a `SymbolId`, resolved by the same rule as `path`. A name
  that matches several symbols fails and lists the candidate ids; a name that matches nothing
  fails non-zero with `no symbol named …` (the MCP tool, handed an unknown id, returns an empty
  document instead).
- `--direction` defaults to `dependencies` (what `<symbol>` uses); `--edge-kinds` takes
  built-in kinds by their snake_case name (`calls,imports,references`, …) and tag kinds bare or
  prefixed (`flows_to`, `other:di-wired`), exactly as MCP `edge_kinds` does. A case variant of a
  built-in (`Calls`) is rejected, and the reply echoes the effective `edge_kinds`. A `--depth` or
  `--max-nodes` above the tool's ceiling is clamped by the tool **and reported** as a
  `CLAMPED: …` diagnostic — the same line MCP callers now get.
- Flags are strict: an unknown, repeated, foreign or mistyped flag exits non-zero before any
  store is opened. A `--db` that does not exist (a bare path or `sqlite://<path>`), or is a
  zero-length file, is an error — bridged commands never create a graph, so a typo cannot read
  as an empty result.
- `--json` writes the tool's `content` document unchanged, as exactly one JSON document on
  stdout, with the diagnostics on stderr one per line. The last of them is the real freshness
  statement, computed by the CLI (`STALENESS: N commit(s) since last index …`, `STALENESS: 0
  commits since last index`, or `STALENESS: unknown for <root> …`); the tool's own
  `commits_behind not available at this layer` placeholder is replaced, not printed alongside.
  Unlike `blast-radius --json`, there is no CLI-side 25K-char bound: the document is as large as
  the tool's envelope (a wide symbol on a 15K-node index gave ~239K chars).
- Text mode prints the document rendered as indented `key: value` lines, then the diagnostics,
  all on stdout.

`lineage` follows the same contract and reports freshness in one place under `--json`.

---

## 5. Rank — most important symbols (PageRank)

```bash
wicked-estate rank [--limit N] [--seeds s1,s2] [--json] [--db ...]     # alias: hotspots
```

Returns the top symbols (default 20, at most 200) by PageRank over the call/import graph,
computed live, so it reflects every `Calls`/`Imports` edge in the store when you ask. Use it to
find which symbols are most load-bearing in a repo.

Only `Calls` and `Imports` edges count. `References` edges are not counted, and that includes
everything `scip` writes (§8), so a `scip` ingest does not change the ranking. A symbol that is
only referenced, never called or imported, ranks low. `--seeds` personalizes the ranking toward
the given symbols (names or SymbolIds): rank a blast radius, not the whole repo. `--json` emits
the MCP `RankHotspots` document on stdout, with diagnostics on stderr. Unknown flags and
unknown seeds are errors.

```
$ wicked-estate rank --db /tmp/demo.db
top 6 symbols by PageRank:
  0.1856  function bark (example.py:9)
  0.1196  class Dog (example.py:5)
  0.1196  function speak (example.py:6)
  0.0840  class Animal (example.py:1)
  0.0840  function sound (example.py:2)
  0.0840  function main (main.py:3)

STALENESS: 0 commits since last index
```

### Business rules and team guidance

These commands answer different questions. `rules-inventory` finds business rules
in files. `rules-recall` retrieves advisory guidance loaded into the graph by a separate
tool. Asking Estate for guidance does not check a change against it.

- Drools DRL (`.drl`) and GDST (`.gdst`), FICO Blaze and IBM ODM BAL (`.brl`), Rego (`.rego`), CLIPS/Jess (`.clp`) and IBM ODM IRL (`.irl`);
- Camunda DMN (`.dmn`), Progress Corticon (`.ers`/`.erf`/`.ecore`) and Salesforce Flow (`*.flow-meta.xml`), through the `xml-rules` feature, which is on by default;
- AWS Config Rules and Azure Policy definitions (`.json`, recognised by their keys; any other JSON stays plain JSON).

DMN nodes and Salesforce Flow decisions, outcomes and actions take their ids from the format's own ids (DMN `id`, Flow API `<name>`), and elements without one (such as Flow conditions) are keyed under the nearest element that has one ([#675](https://github.com/mikeparcewski/wicked-estate/issues/675)). A store built with `--features xml-rules` by 0.37 or earlier therefore drops its requirement annotations on those nodes once, on the first re-index, and prints `SEMANTICS-DROPPED`; re-annotate them after upgrading.

`.brl` uses Blaze when it recognizes a rule; otherwise it tries ODM BAL's bare `rule "Name"` headers with `conditions` / `actions` sections. These are heuristic structural maps, not complete language parsers: BAL keeps at most five condition lines and five action lines per block and has no synthetic RuleSet, so its rules appear as ungrouped in `rules-inventory`. Mixed Blaze/BAL files are not combined. If neither extractor finds a rule, `index` prints `RULES-PARSE` and retains the existing empty Blaze RuleSet and File node. Comments and quoted text do not introduce rule headers or override the selected format.

A file a rules extractor cannot parse keeps its file node, with no rules. Excel/XLSX decision tables need the opt-in `excel-rules` feature and a sheet config through the library (`ExcelRulesExtractor`); `index` reads an `.xlsx` as a document. NodeKind::{Rule,RuleSet,Condition,Action,Fact} + EdgeKind::{Governs,Evaluates,Produces,InvokedBy}. `RulesInventory` MCP tool lists engines + calling code. `RulesBridgeResolver` connects code call sites to real RuleSet nodes.

A team can store steering rules as versioned documents and use `wicked-core rules ingest`
to load them into the graph. Repeat `wicked-core rules relink` after indexing if you use
symbol references. Keep approval in the team’s document review process.
[The rule tools](../crates/wicked-estate-mcp/tests/rules_surface.rs) provide no method
to change a rule. Review shell and database permissions separately.

#### Inventory and recall

```bash
wicked-estate rules-inventory [--json] [--db ...]
wicked-estate rules-recall [--severity S] [--rule-type S] [--language S] [--layer S] [--framework S] [--scope S] [--projects a,b] [--limit N] [--json] [--db ...]
```

Both run on the same bridge as `traverse` and `rank`, with the same strict flags, `--json`
contract and freshness line. `rules-inventory` lists the rules-engine `RuleSet` nodes (a
Drools package, for example), the code that invokes each one, and how many `Rule` nodes sit inside or outside
a `RuleSet`. It takes no flags beyond `--json`/`--db`. `rules-recall` returns the active
conformance rules (from `wicked-core rules ingest`), ordered by severity, then weight, then id:

- `--severity` (`info|warn|error|critical`) and `--rule-type` (`pattern|policy`) are exact
  matches. The tool answers an unknown value with an empty result and a diagnostic, exit 0.
- `--language`, `--layer` and `--framework` are wildcard facets. A rule that names no language
  applies to every language, so `--language python` also returns it.
- `--scope` restricts to one scope subtree by path prefix (e.g. `wiki:architecture`).
- `--projects` adds rules scoped to those projects. Without it you get only global rules.
- `--limit` defaults to 100. Above the tool's ceiling of 500 it is clamped, with a `CLAMPED:`
  diagnostic.

An empty value (`--language ""`) is a usage error, because the tool reads `""` as "no filter".
A graph without rules returns an empty document and exit 0.

### Record a requirement

In the repository, replace `yourFunction` with a real function name.
Find its `symbol_id` in the first response. Check the file and line if there are
several matches. Use that ID in both of the next two commands. Replace the sample
text with your own requirement.

```sh
wicked-estate query yourFunction --json
wicked-estate semantics "SYMBOL_ID" --requirement "Keep the pause between two refunds"
wicked-estate semantics "SYMBOL_ID"
wicked-estate by-requirement "Keep the pause between two refunds"
```

Requirement lookup uses the exact text. Record validation only after someone checks the implementation.
Supply `--validated true --validated-by "Reviewer name"` together on the `semantics`
write. The supplied name is a record of the claim. Estate does not verify that identity.
See [the command implementation](../crates/wicked-estate/src/main.rs#L2994).

---

## 6. Source — print the source slice for a symbol

```bash
wicked-estate source [<name>] [--symbols id1,id2] [--cluster <id>] [--file <path>] [--signatures-only] [--db ...]
wicked-estate source ... --json [--max-total-chars N] [--max-node-chars N]
```

Fetches the source text stored at index time for each matching symbol. Useful for reading a
function without opening the file. A selector narrows the set, in both text and `--json` mode,
with precedence `--symbols > --cluster > --file > <name>`. `--symbols <SymbolId>` pins one of
several same-named symbols. `--signatures-only` prints signatures without bodies. The two
`--max-*-chars` budgets shape the JSON bundle and are a usage error without `--json`.

```
$ wicked-estate source bark --db /tmp/demo.db
1 match(es) for 'bark':
  [Function] bark @ example.py:9
def bark():
    return "woof"
```

If the source column is empty (DB indexed before source storage was wired), re-run `index`.

---

## 7. Stats — graph summary

```bash
wicked-estate stats [--db ...]
```

```
$ wicked-estate stats --db /tmp/demo.db
nodes=8 edges=11 files=2
  edge "calls" = 4
  edge "contains" = 5
  edge "extends" = 1
  edge "imports" = 1
```

---

## 8. SCIP — precise resolution for TypeScript/JavaScript

```bash
wicked-estate scip <root> [--db ...] [--scip-file <path>]
```

Ingests a SCIP index (`index.scip`) produced by `scip-typescript` (or another SCIP indexer) as
**semantic evidence** (`docs/ENGINE-CONTRACT.md` §3.5): occurrences are correlated with the indexed
structural symbols and written as confidence-1.0 `References` support facts owned by the indexer.
SCIP has no call role, so `scip` never writes `Calls` — `f()` and `const g = f` are the same
role-less occurrence. Re-running it replaces the indexer's previous facts. Run `index` first.
`BlastRadius` follows these `References` (it walks every edge kind), but `rank`/`RankHotspots` and
`clusters`/`Communities` count `Calls` and `Imports` only, so they do not change after `scip`.

Use a fresh local database for this example. Replace `./my-ts-project` with
the project directory. If you already have an index for this revision, pass
its path explicitly to skip automatic indexers.

```bash
wicked-estate index ./my-ts-project --db graph.db
wicked-estate scip ./my-ts-project --db graph.db --scip-file ./my-ts-project/index.scip
```

If you want Estate to run indexers, omit `--scip-file`. It looks for project
markers and tries the matching tools **before** it checks for a prebuilt
`index.scip` in the project root. Either `tsconfig.json` or `package.json`
can trigger `npx @sourcegraph/scip-typescript@0.4.0`, which may download the
indexer. Other markers can start other tools in the same directory. Use the
automatic path only with projects and tools you trust. If `npx` is unavailable,
generate a matching index on a prepared machine and use the explicit command above.

Check the ingestion count and file path. A message that no indexers ran
does not mean an index was imported. After a successful import, blast-radius
results can include the indexer’s `References`. Import leaves `unresolved_refs`
in place until the next re-index of their file.

### Supports — who asserts an edge, and clearing a producer

SCIP and the Angular compiler adapter record facts by producer and snapshot.
Reimporting the same snapshot replaces that producer’s previous facts. See
[how support is stored](ENGINE-CONTRACT.md). To inspect the example graph,
start with the owners and their generations.

```bash
wicked-estate supports owners --db graph.db
```

For a SCIP reference, find the two exact `symbol_id` values in this graph
with `wicked-estate query NAME --json --db graph.db`. Set `SOURCE_ID` to the
referring symbol and `TARGET_ID` to the symbol it references.

```bash
wicked-estate supports edge --db graph.db --source "${SOURCE_ID:?Set SOURCE_ID}" \
  --target "${TARGET_ID:?Set TARGET_ID}" --kind references --json
```

Use the stored spelling of the kind, such as `calls`, `imports` or `references`.
The command also accepts tags such as `flows_to`. It returns matching facts and
their `fact_id` values. Check `total` and `truncated` before relying on the list.

**Removing a snapshot changes the graph.** Only if you intend to clear one
owner, set `PRODUCER` and `SNAPSHOT` to the exact pair from `supports owners`
and run the following against that same database.

```bash
wicked-estate supports retract --db graph.db --producer "${PRODUCER:?Set PRODUCER}" \
  --snapshot "${SNAPSHOT:?Set SNAPSHOT}"
```

This advances the owner’s generation and removes its facts. An underlying
edge from the original index can remain. Run `supports owners` again to check
the result. All three commands need an existing, nonempty graph. Omitting
`--db` uses the configured graph, which can be shared.

---

## 9. Incremental re-indexing

Run the same command after changes. Unchanged files can be skipped by digest.
An edit can also require work on callers or related files. A version, plugin
or extraction rule change can force a full read.

```sh
wicked-estate index . --db .wicked-estate/graph.db
```

If indexing stops partway through, an earlier batch can already be stored.
Treat the map as incomplete. Run the same index command again and allow time
for a full pass. Check the diagnostics, any dropped symbols and the requirement
fields you depend on. The [recovery tests](whats-tested.md#trace-a-change)
cover interrupted batches and a subsequent index.

### Many repos in one graph — `--repo <name>`

A graph holds one repo by default, and it holds it by RELATIVE path: `src/index.ts`, with that same
relative path embedded in every SymbolId it mints. Two repos that share a path therefore mint the
same ids, so indexing a second repo into the same `--db` used to overwrite the first silently.

Give each repository a distinct label in a new SQLite file. Replace `../api` and `../shop` with your local checkouts.

```sh
wicked-estate index ../api  --db estate.db --repo api
wicked-estate index ../shop --db estate.db --repo shop
wicked-estate stats --db estate.db
wicked-estate link --db estate.db --project web --labels api,shop
wicked-estate link --db estate.db --project web --status
```

Every path the labelled run stores is namespaced `<name>/…`, which is what keeps `files.path`,
`nodes.file` and the path-embedded SymbolIds unique per repo. Each repo keeps its own git
provenance (`repo:<name>:commit|branch|remote|dirty`), and re-indexing one repo never touches
another's rows. `--as` is accepted as an alias for `--repo`.

Labels keep files distinct. The separate `link` command inspects package evidence
for npm, Cargo and Python and publishes the supported file links. Run `link` again
after indexing a changed member. Read [the package link guide](cross-repo-links.md)
before interpreting a possible match or version difference.

**The graph refuses to mix silently.** A second un-labelled index of a different repo, an
un-labelled index into a labelled graph, a label already bound to another repo, or the same repo
under a second label are all refused before anything is written:

Choose a new database if you need to change from a single repository to a labelled project.

Repo identity is the git `origin` remote **plus the indexed root's position inside the work tree**
when both sides have one — so a moved or re-cloned checkout is still the same repo, while two
packages of one monorepo (`mono/pkgA` and `mono/pkgB`, one `origin` between them, both with
`src/index.ts`) are two different trees and each needs its own `--repo` label. Outside git, the
canonical root path is the identity.

**One known sharp edge (pre-existing, now visible across repos).** Import targets that never got
resolved to a definition are identified by the module *specifier*, not by a path — `node:fs` and an
npm package, but also a plain relative `./index` — so the id carries nothing to namespace. Repos
whose files import the same specifier share ONE node row, and that row records ONE owning file.
Deleting that file removes the shared node, and the other repos' import edges to it dangle until
those repos are re-indexed. This is the same wart a single repo already has between two files that
import the same specifier; co-location widens its reach from files to repos. It costs import edges,
never symbols: per-repo node counts in a co-located graph are a few lower than the same repo
indexed alone (the shared specifier nodes are counted once, under whichever repo wrote them last).

`wicked-estate scip` takes the same `--repo <name>` (its documents are repo-relative too, so
against a multi-repo graph it refuses rather than correlate nothing). Read commands need no flag —
`query`, `blast-radius`, `source`, `rank`, `stats` all work across the whole graph, and every
result names its repo in the path.

Omit `--repo` and nothing changes: single-repo graphs, and every command that reads them, behave
exactly as before.

---

## 10. MCP server — connect an LLM agent

The `wicked-estate-mcp` binary is an MCP stdio server (JSON-RPC 2.0 over stdin/stdout).

For the first connection, have the client launch the server in read-only mode
against the graph you indexed. A server started manually waits for MCP input.

```sh
wicked-estate-mcp --db /absolute/path/to/graph.db --readonly
```

With all domains available the standard writable server lists 37 tools.
Read-only mode omits and refuses 14. It can still queue a suggestion in an existing
local memory store. Submissions to a read-only Postgres memory store are refused.
The optional `SemanticSearch` tool requires matching local vectors and runtime model.
See [server setup](mcp-integration.md) and [storage precedence](team-runtime.md#selection-rules-estate).

### Standard tool inventory

#### Estate tools

| Tool | Description |
|------|-------------|
| `SearchEntity` | Search names. Supply `name` and optionally `limit` (default 20, max 100) or `include_values` for synthetic value slots. |
| `RetrieveEntity` | Fetch full node details by stable symbol ID. Required: `symbol`. |
| `Path` | The ordered hops from one symbol to another, each with edge kind and confidence. Required: `from`, `to` (symbol name or SymbolId). Optional: `depth` (default 8, min 1, max 16), `max_nodes` (default 1000, max 5000). `found:false` with `depth_bounded` or `node_bounded` set is a bounded search, not a proven absence: raise the bound before concluding; a proven absence also requires `unresolved_on_frontier:0`. |
| `TraverseGraph` | Multi-hop graph traversal from a symbol. Required: `symbol`. Optional: `depth` (default 4, max 16), `direction` (`dependencies`/`dependents`/`both`), `edge_kinds`, `max_nodes` (default 200, max 1000). |
| `ExportScope` | The complete scope of one name, or a refusal, never a partial answer: every node named `name`, the import nodes matching `import_like` (SQL LIKE) with the nodes their files contain, the `edge_kinds` walk from the named nodes (those in `file` when given) within `depth`, callers up and callees down, and the nodes sharing a file and a name with any of those, as full records. Edges, of any kind and as full records: every edge of a seed in both directions, the incoming edges of a caller-leg node and the outgoing edges of a callee-leg node short of `depth`; a horizon node is not expanded and the import files' members carry no edges. Required: `name`, `head` (the commit your tree is at; a graph indexed at another commit or from a dirty tree is refused). Optional: `file`, `import_like`, `edge_kinds`, `depth` (default 5, 1 to 16, refused otherwise), `cursor`. Refused over 2000 nodes or 20000 edges. Paged: keep calling with `cursor` while `next_cursor` is non-null. A reply carrying an `INDEXING:` or `UNREADABLE:` diagnostic is not a complete graph; a caller that needs one refuses it. |
| `BlastRadius` | List resolved dependents within the depth bound. Required: `symbol`. Optional: `depth` (default 8, max 24), `cursor` (a previous page's `next_cursor`). The answer is paged: keep calling with `cursor` while `next_cursor` is non-null. |
| `FetchContent` | Retrieve the source text stored for a symbol. Required: `symbol`. |
| `ContextBundle` | Return a scoped, ranked context bundle for a symbol — source + callers + dependencies. |
| `RulesInventory` | List rule engines and rule sets in the graph; link rule sets to calling code. |
| `rules.recall` | Faceted, severity-ordered recall of conformance `Rule` nodes (`PAT-*`/`POL-*`) — facets: language/layer/framework (wildcard), severity/rule_type (exact), scope subtree prefix. |
| `RankHotspots` | Return the top N symbols by PageRank over `Calls` + `Imports` edges (`References`, including all SCIP evidence, are not counted). Optional: `limit` (default 20, max 200), `seeds` (personalized PageRank). |
| `Communities` | List detected symbol communities (Louvain clusters over `Calls` + `Imports` edges; `References` are not counted). Optional: `limit` (default 20, max 200), `min_size` (default 2), `resolution` (default 1.0). |
| `Lineage` | Trace dependency lineage by default (`Calls` + `Imports`). Optional: `relation: "flows_to"` traces semantic value flow from producer to consumer, for example Angular route/input value chains; `depth` (default 24, the max); `cursor` (a previous page's `next_cursor`). The answer is paged: keep calling with `cursor` while `next_cursor` is non-null. |

Semantic value lineage is opt-in so existing dependency lineage calls do not change. First resolve
the displayed source node, such as `RouteParam:id`, to its stable `symbol` with `SearchEntity` or
`RetrieveEntity`; then follow that symbol forward through assignments and resolved calls:

```json
{
  "symbol": "<stable SymbolId for the RouteParam:id node>",
  "depth": 8,
  "relation": "flows_to"
}
```

The stored `flows_to` edge still follows the engine edge-direction invariant (`source` is the
consumer, `target` is the producer); `Lineage` reverses the walk for this relation so the response
reads as producer → consumer. The same query runs from a shell as
`wicked-estate lineage <SymbolId> --relation flows_to [--json]` (§4).

In `flows_to` mode the response carries a `flows` array alongside `dependencies` — one row per
traversed hop, because the hop list alone does not tell you what the hop *claims*:

```json
{
  "producer": "<SymbolId>", "consumer": "<SymbolId>",
  "flow_semantics": ["value_preserving"],
  "flow_evidence": ["call_derived"],
  "constructs": ["call_argument"],
  "flow_rules": ["engine/call_derived/call_argument"],
  "confidence": 0.65, "provenance": "import_map", "resolved_by": "scoped-name-resolver",
  "file": "src/customer.component.ts", "line": 14,
  "flow_support": [ { "construct": "call_argument", "semantics": "value_preserving", "…": "…" } ]
}
```

Read it as two independent facts:

- **`flow_semantics`** — what the hop claims. `value_preserving` means the producer's value becomes
  the consumer's value whole; `may_influence` means it only *contributes* (`const c = a + b` gives
  `c may_influence a`). An edge supported by both kinds of fact lists both.
- **`flow_evidence`** — how we know. `syntax` is proven by the AST. `call_derived` inherits the
  resolved call's confidence, so a 0.5 call yields a 0.5 flow. `convention` is a framework *name
  match* — Angular `@Input()` and `route.snapshot.paramMap.get(…)` are matched by shape, and
  wicked-estate does **not** claim it resolved `@angular/core` or any template wiring. Those edges
  are emitted at confidence 0.5.

`flow_support` lists every distinct fact behind the hop (two sites can share one edge), so an
explanation never has to guess which site it came from. None of this is CFG, SSA, alias or taint
analysis: a hop says a value *may* reach the consumer by the stated evidence, not that it always
does.

Existing stores keep whatever classification the binary that wrote them used. Re-index to adopt
the current contract: a release-version bump re-extracts automatically, and a same-version
development binary needs `wicked-estate index <path> --force` once.

#### Memory tools

| Tool | Description |
|------|-------------|
| `memory.capture` | Store `content` with optional `kind`, `tier`, `scope`, `about` and `facets`. |
| `memory.recall` | Retrieve matches for a `query` with optional `scope`, `scope_prefix`, `seeds`, `intent` and `token_budget`. |
| `memory.reflect` | Delete working memories older than 24 hours, then consolidate surviving memories in the selected scope. |
| `memory.erase` | Permanently delete an active or retired memory by ID, or a scope subtree. |
| `memory.retire` | Hide an active memory from recall while keeping it for undo. |
| `memory.unretire` | Restore a retired memory with its original ID. |
| `memory.learn` | Store a fact with about-edges to the given `symbols`, at an optional `scope` (default root) and `tier` (`semantic` or `procedural`). |
| `memory.coverage` | Report the active count and totals by tier and kind, optionally within a `scope_prefix`. |
| `memory.list` | Management browse: list active memories in scope with facets; `retired: true` lists only retired memories with `retired_at` (not relevance-ranked or intent-filtered — the complete set). |

#### Knowledge tools

| Tool | Description |
|------|-------------|
| `knowledge.ingest` | Ingest a document or chunk. With `replace_source: true` and a non-empty `source`, replace that source's document knowledge; returns `doc_id` and `replaced`. |
| `knowledge.forget` | Hard-delete by exactly one `id`, exact citation `source`, or `scope_prefix` subtree. A doc takes its chunks with it. Empty prefix needs `confirm_erase_all: true`. Other kinds survive; live-source nodes are refused by id, otherwise skipped and counted. Write tool. |
| `knowledge.write` | Write a curated knowledge node with typed relations. |
| `knowledge.relate` | Add a typed relation between two knowledge nodes. |
| `knowledge.recall` | Retrieve knowledge nodes matching a query. Items carry `scope`, `deps` and `untrusted`; pass `visible` (`source:<id>` / `repo:<id>`) to see knowledge derived from sources and repos — an item is returned only when every dep is visible, filtered before ranking. Optional `require` keeps only items containing every required dep; each must also be visible, and filtering precedes ranking and budgeting. |
| `knowledge.coverage` | Report knowledge store statistics (node count, relation types). |
| `knowledge.relate_code` | Link a knowledge node to a code symbol in the estate graph. |
| `knowledge.recall_about_code` | Recall knowledge nodes related to a given code symbol (same `visible` rule). |
| `knowledge.replace_source` | Replace a live source's structure (never its rows) with one complete generation: stable ids, absent docs tombstoned, all-or-nothing. Write tool. |
| `knowledge.source_catalog` | The complete, paged, versioned typed catalog of one source; needs `source:<id>` in `visible`. |
| `knowledge.neighbors` | The typed neighbourhood (`describes`, `joins`, `governed_by`, `measures`, `tracked_in`, `addresses`, `closes`, `derived_from`) of a knowledge node or code symbol, filtered by `visible`. |

#### Proposal tools

| Tool | Description |
|------|-------------|
| `proposal.submit` | Submit a governed proposal (`memory`, `knowledge`, or `policy:<type>`). Knowledge requires non-empty `content` and `source`; optional `class` defaults to `chunk`, with `scope`, ISO-8601 `observed_at`, and `source_rev` carried in the payload. A data shape adds `relate[]` / `relate_code[]` (typed links; approve derives its `deps` and refuses a declared `deps` that differs). Submissions remain pending until approved. Under `--readonly`, submission requires an existing local memory store. |
| `proposal.list` | List queued proposals, optionally by exact kind_type (`memory`, `knowledge`, or `policy:<type>`) / state. |
| `proposal.approve` | Approve a proposal → promote it to the active memory or knowledge store, or hand it off (policy). |
| `proposal.reject` | Reject a proposal. |

Check diagnostics on every code answer, including a miss, an interrupted index or
a low confidence link. A path can end at a search bound. Read all pages of a paged response.
See [coverage and limits](whats-tested.md) for the commands and tool calls under test.

### Connecting from Claude / an MCP client

Full per-client setup (Claude Code, Cursor, Antigravity, Codex): **[mcp-integration.md](./mcp-integration.md)**.
Quick example — in your client's `mcpServers` config:

```json
{
  "mcpServers": {
    "wicked-estate": {
      "command": "/path/to/wicked-estate-mcp",
      "args": ["--db", "/path/to/repo/.wicked-estate/graph.db", "--readonly"]
    }
  }
}
```

Or with the env-var form:

```json
{
  "mcpServers": {
    "wicked-estate": {
      "command": "/path/to/wicked-estate-mcp",
      "args": ["--readonly"],
      "env": { "WICKED_ESTATE_DB": "/path/to/repo/.wicked-estate/graph.db" }
    }
  }
}
```

The server advertises itself as `wicked-estate` with `protocolVersion: "2024-11-05"`.

### Typical agent workflow

Use `SearchEntity` with `{"name":"util"}`, then read the returned symbol and path.
Call `RetrieveEntity`, `BlastRadius` or `FetchContent` with `{"symbol":"SYMBOL_ID"}`,
substituting the identifier from that reply. Inspect freshness and confidence
before deciding what to change.

---

## 11. Semantic search

```bash
wicked-estate semantic <query> [--db ...]
```

Use a local SQLite graph. An index created with `--embeddings` holds vectors.
A standard release uses a lexical hash. For a model, build both programs with
the same feature, `model2vec` or `fastembed`. Model setup can require a download.

```sh
cargo build --release --locked -p wicked-estate -p wicked-estate-mcp --features wicked-estate/model2vec,wicked-estate-mcp/model2vec
target/release/wicked-estate index . --db model.db --embeddings
target/release/wicked-estate semantic "database connection handler" --db model.db
```

Check for `EMBED-FALLBACK` if a model cannot load. On a local graph the MCP
server compares the model and vector dimensions before advertising the tool.
The following older example used the lexical fallback.

```
$ wicked-estate semantic "database connection handler" --db .wicked-estate/graph.db
3 semantic match(es) for 'database connection handler':
  [0.921] Function open_store (wicked-estate-store/src/sqlite.rs:42)
  [0.887] Function connect (wicked-estate-store/src/lib.rs:18)
  [0.831] Struct SqliteStore (wicked-estate-store/src/sqlite.rs:55)
note: embeddings are hash-based (HashEmbedder); results rank structural name similarity
```

If no embeddings are stored, the command returns zero results with a diagnostic note.

---

## 12. Watch — reactive re-index on file changes

```bash
wicked-estate watch <path> [--db ...] [--history]
```

Performs an initial full index of `<path>`, then watches the tree recursively with a 500ms
debounced watcher. Any create/modify/remove event triggers an incremental re-index. Runs until
Ctrl-C.

```
$ wicked-estate watch ./src
watch: initial index of ./src → 340 nodes, 512 edges, 28 files
watch: watching ./src — press Ctrl-C to stop
# (edit a file)
watch: re-indexed → 341 nodes, 515 edges, 28 files
```

`--history` opts in to edge-history archival for the session (same semantics as `index --history`).

---

## 13. Subscribe — one-shot change-log poll

```bash
wicked-estate subscribe [--db ...] [--since <seq>]
```

Prints all change-log entries since `<seq>` as JSON lines, then exits. The final line reports the
new high-watermark sequence number so the caller can resume without re-reading old entries.

```
$ wicked-estate subscribe --db .wicked-estate/graph.db --since 0
{"seq":1,"op":"upsert","target":"src/lib.rs"}
{"seq":2,"op":"upsert","target":"src/main.rs"}
{"next_seq":2}

# On the next poll, pass --since 2 to get only new changes.
$ wicked-estate subscribe --db .wicked-estate/graph.db --since 2
{"next_seq":2}
```

`op` is `"upsert"` or `"remove"`. Use this for lightweight event-driven tooling (CI hooks,
editor plugins) rather than polling `stats`.

---

## 14. Compact a local graph

```bash
wicked-estate compact [--db <file>]
```

Back up the local SQLite graph first. The command removes unused content,
orphaned embeddings and stale cache rows. It can also expire history. It checkpoints
the write-ahead log and runs `VACUUM`. Use it on a local file only.

```
$ wicked-estate compact
compact(.wicked-estate/graph.db):
  dangling edges pruned:    12
  stale cache rows pruned:  4
  orphan embeddings pruned: 0
  orphan content rows pruned: 3
WAL checkpointed and VACUUM complete.
```

Run `compact` periodically on long-lived databases or after mass deletions to reclaim disk space.

---

## 15. IaC — index Terraform state

```bash
wicked-estate tfstate <file.tfstate> [--db ...]
```

Ingests a Terraform state file and creates `NodeKind::Other("resource")` nodes tagged
`origin=live` into the graph. Used to populate the "live" side of the estate for `drift` analysis.

```
$ wicked-estate tfstate terraform.tfstate
tfstate: upserted 34 live resource node(s) from 'terraform.tfstate' into .wicked-estate/graph.db
```

Run `wicked-estate index` on the IaC source files first (to populate the `origin=iac` side), then
`tfstate` to add the live side, then `drift` to compare them.

---

## 16. Drift — IaC vs live estate comparison

```bash
wicked-estate drift [--db ...]
```

Diffs the indexed IaC declarations (`origin=iac`) against live resource nodes (`origin=live`).
Reports managed (both sides present), undeployed (IaC only), and unmanaged (live only) resources.

```
$ wicked-estate drift
--- estate drift report ---
managed (iac + live):   28
undeployed (iac-only):  3
unmanaged (live-only):  1

UNMANAGED resources (live, no IaC declaration):
  aws_s3_bucket.manual-backup (terraform.tfstate)

UNDEPLOYED resources (IaC-declared, not in live state):
  aws_lambda_function.new-processor (infra/lambda.tf)
  ...
```

---

## 17. Cross-graph — federated search across multiple repos

```bash
wicked-estate cross-graph <name> --db <a.db> --db <b.db> [--db <c.db> ...]
# or: --dbs a.db,b.db,c.db
```

Searches for `<name>` across all specified per-repo databases and reports matching symbols and
their transitive dependents (blast-radius) per repo.

```
$ wicked-estate cross-graph open_store --db api/.wicked-estate/graph.db --db lib/.wicked-estate/graph.db
=== cross-graph search: 'open_store' across 2 repo(s) ===
2 match(es) total:

  [repo: api/.wicked-estate/graph.db]
    Function open_store (wicked-estate-store/src/lib.rs:18)

  [repo: lib/.wicked-estate/graph.db]
    Function open_store (wicked-estate-store/src/sqlite.rs:42)

=== cross-graph blast-radius: 'open_store' dependents ===
...
NOTE: cross-repo matching is by symbol name only. Cross-repo EDGES are not
resolved — each repo's graph contains only intra-repo edges.
```

This command is deprecated. It matches names across separate database files.
Use [`link`](cross-repo-links.md) on a single local project database when you need
evidence that one package imports another.

---

## 18. PostgreSQL backend

Estate uses SQLite by default. The [release builds](../.github/workflows/binaries.yml)
include Postgres support for both the CLI and the MCP server. When building from source,
enable it explicitly for each binary you use.

```bash
cargo build --release -p wicked-estate -p wicked-estate-mcp \
  --features wicked-estate/postgres,wicked-estate-mcp/postgres

# Set WICKED_STORE_URL through your environment before this step.
# Use a dedicated graph schema and omit local --db overrides.
wicked-estate index .
wicked-estate query handleRequest
wicked-estate blast-radius handleRequest
```

Every Postgres URL names its schema with `?schema=`; a URL without one is refused (the naming rule
is in [team-runtime.md](team-runtime.md)). The schema and its tables are created on the first
writable open. The graph setting does not change the storage for notes, knowledge
or cross-store links. Some operations still open local SQLite files directly.
See [team storage limits](team-runtime.md#which-commands-can-use-a-team-graph).

### Capabilities

| Capability | SQLite | PostgreSQL |
|---|---|---|
| `shared_writers` | no (WAL gives concurrent readers, single writer) | **yes** — multiple processes can write concurrently |
| `server_side_traversal` | no | **yes** — `WITH RECURSIVE` CTE in-DB |
| Text search | FTS5 | `tsvector`, optionally with `pg_trgm` |

### Running the conformance suite

```bash
# Set TEST_POSTGRES_URL in the environment for a disposable test database.
cargo test -p wicked-estate-store --features postgres
```

If `TEST_POSTGRES_URL` is not set the Postgres conformance test skips gracefully; it does not
fail the default `cargo test --workspace`.

---

## 19. OpenTelemetry instrumentation

To send telemetry to an OTLP HTTP/JSON collector, set `WICKED_OTEL_ENDPOINT`
before starting the process. For a collector on your machine, try a query in
an indexed repository and inspect the collector for a `wicked_estate.query` span.

```sh
WICKED_OTEL_ENDPOINT=http://localhost:4318 wicked-estate query yourFunction
```

The optional `WICKED_OTEL_HEADERS` setting accepts comma-separated `key=value` pairs.
Keep credentials out of project files. Review what your collector can see, including
the name of the symbol you looked up. Without an endpoint the default sink sends
no telemetry. Delivery to an external collector needs a check in your environment.

For Rust callers, `init_sink_from_env()` reads settings once per process.
Use [`open_otlp_sink(&config)`](../crates/wicked-estate-observe/src/lib.rs#L319)
with a `wicked_estate_core::observability::ExporterConfig` for explicit setup.

---

## 20. Cloud collectors

For release builds, use [`tfstate`](#15-iac--index-terraform-state) and `drift`.
The `origin=live` field means the resource came from the imported snapshot.
Check its date before relying on it. The release CLI has no cloud inventory command.

The Rust extraction library has optional `cloud-aws` and `cloud-azure` features.
[`open_cloud_collector`](../crates/wicked-estate-extract/src/cloud/mod.rs#L425)
takes a `&CloudConfig`. Its collector returns `Vec<CloudResource>` on success.
Use `cloud_resources_to_nodes` to convert resources to graph nodes.
The Google Cloud collector returns an error. Provider access requires separate
validation in the intended environment.

---

## 21. Clusters — community detection and semantic grouping

```bash
wicked-estate clusters [<min-size>] [--json] [--db ...]
    [--resolution <γ>] [--hierarchical] [--package-bias <f>]
    [--weight semantic [--k <n> | --eps <d> --min-pts <n>]]
```

Partitions the indexed graph into communities of related symbols. Two modes are available:

### Graph mode (default)

Multi-level Louvain over `CALLS` and `IMPORTS` edges. Unlike connected components (which collapse
any connected graph into one giant community), Louvain maximises partition modularity `Q`, so a
codebase that is connected but has cluster structure — two cliques joined by one bridge — is split
into the clusters. A good partition scores modularity `> 0.3`.

No other edge kind counts: `References` (including all SCIP evidence) do not pull symbols into a
community. A symbol with no `Calls` or `Imports` edge in either direction is a singleton and is
dropped, however many `References` it has.

| Flag | Default | Effect |
|------|---------|--------|
| `--resolution <γ>` | `1.0` | `> 1.0` → finer, smaller communities; `< 1.0` → coarser. Raise γ to break up a too-large community. |
| `--hierarchical` | off | After the flat partition, re-runs Louvain at `resolution × 2.0` inside each community that still has genuine internal substructure. Cohesive communities (cliques) are left whole. |
| `--package-bias <f>` | `0.0` | Adds synthetic same-directory edges weighted at `f × median-real-edge-weight`, so directory structure biases — but does not force — the partition. Useful when imports alone understate package cohesion. |

**Worked example — this repo:**

```
$ wicked-estate clusters 3 --db .wicked-estate/graph.db
127 communities (graph, min_size=3, modularity=0.805):
  cluster 1: 48 symbols
    crates/wicked-estate-store/src/sqlite.rs::SqliteStore
    crates/wicked-estate-store/src/sqlite.rs::open_store
    crates/wicked-estate-store/src/sqlite.rs::compact
    crates/wicked-estate-store/src/sqlite.rs::upsert_nodes
    crates/wicked-estate-store/src/sqlite.rs::upsert_edges
    ... and 43 more
  cluster 2: 31 symbols
  ...
```

Modularity `0.805` is well above the `> 0.3` healthy threshold.

**Break up a large community:**

```bash
# Default run produces a 200-symbol mega-cluster in the store module → raise γ
wicked-estate clusters --resolution 1.8 --hierarchical --db .wicked-estate/graph.db
```

### Semantic mode

```bash
wicked-estate clusters --weight semantic [--db ...] \
    [--eps <d>] [--min-pts <n>]     # DBSCAN (default)
    [--k <n>]                        # k-means instead
```

Groups symbols by embedding proximity. A nearby result can suggest a place to inspect.
It establishes no dependency between those symbols.

| Flag | Default | Effect |
|------|---------|--------|
| `--eps <d>` | `0.25` | DBSCAN neighbourhood radius in cosine-distance space (`0.0`–`2.0`). |
| `--min-pts <n>` | `3` | DBSCAN: minimum points to form a dense region. Points below the threshold are noise and excluded from output. |
| `--k <n>` | — | Switch to k-means with exactly `k` clusters. `--eps` and `--min-pts` are DBSCAN-only, so combining them with `--k` is a usage error. |

**Requires:** an `--embeddings` index (pass `--embeddings` during `index`).

Check [the active model](#11-semantic-search) before interpreting the groups.
With a standard release, results reflect lexical similarity. The CLI reports missing embeddings.

```
note: no embeddings found — re-index with `--embeddings` (build with the `fastembed` feature
for semantic quality) before `clusters --weight semantic`.
```

**Example:**

```bash
# Index with embeddings, then cluster semantically
wicked-estate index . --embeddings
wicked-estate clusters --weight semantic --eps 0.2 --min-pts 2 --db .wicked-estate/graph.db
# 43 clusters (semantic, min_size=2):
#   cluster 1: 18 symbols
#   cluster 2: 14 symbols
#   ...
```

### Common flags

| Flag | Effect |
|------|--------|
| `<min-size>` | Drop communities smaller than this. Default: `2`. |
| `--json` | Emit a JSON array-of-arrays of `SymbolId` strings for machine consumption instead of the human-readable summary. |

**Machine output:**

```bash
wicked-estate clusters 5 --json --db .wicked-estate/graph.db | jq 'length'
# 127
```

### Heavy-repo validation

`scripts/community-validation/` contains `validate-clusters.sh` for benchmarking partition quality
on large repos. Pass a repo path and optional resolution to compare modularity across parameter
settings before committing a γ value to your workflow.

---

## 22. Next steps

- [Connect an agent and choose its access](mcp-integration.md)
- [Set up a team store](team-runtime.md)
- [Link packages across repositories](cross-repo-links.md)
- [Add a language](add-lang.md) or [teach Estate a framework rule](extractor-sdk.md)
- [Check the engine contract](ENGINE-CONTRACT.md) and [coverage and limits](whats-tested.md)
