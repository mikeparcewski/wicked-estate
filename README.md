```
         _      _            _                 _        _       
         (_)    | |          | |               | |      | |      
__      ___  ___| | _____  __| |______ ___  ___| |_ __ _| |_ ___ 
\ \ /\ / / |/ __| |/ / _ \/ _` |______/ _ \/ __| __/ _` | __/ _ \
 \ V  V /| | (__|   <  __/ (_| |     |  __/\__ \ || (_| | ||  __/
  \_/\_/ |_|\___|_|\_\___|\__,_|      \___||___/\__\__,_|\__\___|
```

**What your agents know about your system.** wicked-estate turns a repo, and the infrastructure,
policy, and mainframe estate around it, into a code graph, memory and knowledge an LLM agent can
actually use: **blast-radius of change**, **requirements↔implementation**, **infra + policy
relationships**, and **operational history**, across 115 languages. **Memory** is what happened and
what you told it; **knowledge** is what it learned from your code and docs; the two stay separate
and cited. Every edge carries `{confidence, provenance, resolved_by}`; a heuristic is never handed
to an agent as a fact. **Portable by design** — one static binary, local-first on SQLite, or a
shared concurrent team backend on Postgres.

<!-- historical -->
> [`wicked-brain`](https://github.com/mikeparcewski/wicked-brain) (retired 2026-08) migrated its
> memory + knowledge here zero-loss; the agent surface is wicked-garden's `mem`/`search` skill
> domains.
<!-- /historical -->

[![CI](https://github.com/mikeparcewski/wicked-estate/actions/workflows/ci.yml/badge.svg)](https://github.com/mikeparcewski/wicked-estate/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)

> **Status:** see the [crates.io page](https://crates.io/crates/wicked-estate) for the current release. 0 build warnings and clippy `-D warnings` clean, both CI-enforced on every push. Greenfield, pre-1.0. See
> [FEATURES.md](./FEATURES.md) for the exhaustive, honestly-tagged capability inventory
> (✅ built / 🟡 partial / 🟦 designed-not-built).

---

## Where it sits in the platform

*Your coding agents do the work. A different agent checks it against your rules. You get the
evidence.* The wicked platform is four layers — one surface, one control plane, one catalog, one
record — and estate is **the record** the others read before they act and write after. SQLite by
default; no servers, no accounts, nothing leaves your machine.

| Layer | Product | What it does | Stack |
|---|---|---|---|
| **Surface** | [`wicked-studio`](https://github.com/mikeparcewski/wicked-studio) | Where you direct your coding agents: start a job with a chat, watch sandboxed agents work, approve what matters with the evidence. | TS |
| **Control plane** | [`wicked-crew`](https://github.com/mikeparcewski/wicked-crew) (engine: [`wicked-core`](https://github.com/mikeparcewski/wicked-core)) | Runs the jobs: agents in sandboxes, a different agent reviews the work, app changes pass acceptance testing before delivery. | npm · Rust |
| **Catalog** | [`wicked-garden`](https://github.com/mikeparcewski/wicked-garden) | The skills your coding agent can't build alone — evidence-gated "done", graph-aware refactor, 40 QE specialists, review panels from other models. | JS/TS |
| **Record** | **`wicked-estate`** (this repo) | What your agents know about your system — code graph, memory and knowledge with provenance. | Rust · crates.io |
| Record | [`wicked-interactive`](https://github.com/mikeparcewski/wicked-interactive) | The document engine behind studio's docs, decks and captioned demo recordings. | TS |
| Infra | [`wicked-bus`](https://github.com/mikeparcewski/wicked-bus) | The durable local event bus beneath it all — at-least-once, replayable. | JS/ESM · npm |

> Absorbed into this repo as internal crates (not separate products): `wicked-memory` →
> `wicked-estate-memory`, `wicked-knowledge` → `wicked-estate-knowledge`, `wicked-overlay` →
> `wicked-estate-overlay`.

## Why

LLM coding agents waste turns grepping and re-reading files. wicked-estate gives them a precise,
ranked, **bounded** answer instead — "who calls this?", "what breaks if I change it?", "give me just
the context for this symbol" — across **115 languages** (104 wired tree-sitter grammars + 6
grammar-less mainframe extractors; including legacy enterprise stacks:
VB6/VBA/VBScript/VB.NET, RPG, Delphi, ColdFusion, Progress ABL, PowerBuilder, Visual FoxPro,
LotusScript, Informix 4GL, Crystal Reports) and a mainframe/IaC **estate** layer
(COBOL, JCL, RACF, IMS, MQ, Terraform, CloudFormation, …) that almost nothing else unifies into one
graph. Every edge carries `{confidence, provenance, resolved_by}`; heuristics are never presented as
facts.

## Install

Two binaries: the **`wicked-estate` CLI** (index / query / blast-radius / rank / drift / plugins /
…) and the **`wicked-estate-mcp` server** your agent connects to.

### Prebuilt binaries (no Rust toolchain)

Every release tagged after wicked-estate#360 attaches one archive per platform to its
[GitHub Release](https://github.com/mikeparcewski/wicked-estate/releases), with both binaries plus
`LICENSE`, `NOTICE` and this README, and a `SHA256SUMS` file:

| Platform | Archive |
|---|---|
| macOS, Apple silicon | `wicked-estate-<version>-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `wicked-estate-<version>-x86_64-apple-darwin.tar.gz` |
| Linux x86_64 (glibc ≥ 2.28) | `wicked-estate-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 (glibc ≥ 2.28) | `wicked-estate-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| Windows x64 | `wicked-estate-<version>-x86_64-pc-windows-msvc.zip` |

```sh
V=<version> T=x86_64-unknown-linux-gnu   # e.g. V=0.31.0; T from the table above
curl -LO https://github.com/mikeparcewski/wicked-estate/releases/download/v$V/wicked-estate-$V-$T.tar.gz
curl -LO https://github.com/mikeparcewski/wicked-estate/releases/download/v$V/SHA256SUMS
sha256sum -c SHA256SUMS --ignore-missing      # macOS: shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf wicked-estate-$V-$T.tar.gz && cp wicked-estate-$V-$T/wicked-estate* ~/.local/bin/
gh attestation verify wicked-estate-$V-$T.tar.gz --repo mikeparcewski/wicked-estate   # optional
```

- **Linux** binaries are built against glibc 2.28, so they start on RHEL/Alma/Rocky 8+, Debian 10+
  and Ubuntu 20.04+. They are glibc builds and not static musl ones, because a musl binary cannot
  `dlopen` the runtime grammar plugins (`PLUGIN.md`).
- **macOS** binaries need macOS 11 (Big Sur) or later, on Apple silicon and Intel alike: the
  release build pins that floor for the Rust and the C code (SQLite, the grammars) and checks it
  on the shipped binaries.
- **macOS** binaries are not notarized yet. After downloading, clear the quarantine flag once:
  `xattr -d com.apple.quarantine wicked-estate wicked-estate-mcp`.
- **Windows** binaries link the C runtime statically, so no VC++ redistributable is needed.
- The prebuilt binaries are the **default feature set**: offline, no ONNX. For semantic embedders,
  use `cargo install … --features model2vec|fastembed` (below).

### From crates.io or source

```sh
# from crates.io:
cargo install wicked-estate       # the CLI — index / query / blast-radius locally
cargo install wicked-estate-mcp   # the MCP server the agent connects to

# Or straight from this repo (install both from git):
cargo install --git https://github.com/mikeparcewski/wicked-estate wicked-estate
cargo install --git https://github.com/mikeparcewski/wicked-estate wicked-estate-mcp

# Or build from source (gives you both the wicked-estate CLI and the MCP server):
git clone https://github.com/mikeparcewski/wicked-estate
cd wicked-estate && cargo build --release   # binaries in target/release/
```

Real **semantic** search is opt-in (keeps the default build dependency-free + offline):

```sh
cargo install wicked-estate-mcp --features model2vec   # static embeddings, light, no ONNX
cargo install wicked-estate-mcp --features fastembed   # contextual ONNX/BGE, highest quality
```

## Quickstart

```sh
# Index a repo into a local graph
wicked-estate index ./my-project --db graph.db

# Several repos in ONE graph — label each one (co-location, not cross-repo linking)
wicked-estate index ../wicked-ledger --db graph.db --repo ledger
wicked-estate index ../wicked-vault  --db graph.db --repo vault

# Who/what depends on a symbol (blast radius = transitive dependents)
wicked-estate blast-radius MyClass --db graph.db

# How does A reach B? The ordered hops, each with its edge confidence
wicked-estate path http_handler db_write --db graph.db

# Find a symbol + print its source
wicked-estate query handleRequest --db graph.db
wicked-estate source handleRequest --db graph.db

# Most important symbols (PageRank over Calls + Imports edges only)
wicked-estate rank --db graph.db

# Semantic search (after: wicked-estate index … --embeddings, built with a semantic feature)
wicked-estate semantic "login security check" --db graph.db

# Stats (incl. git provenance), keep it watching, or stream changes
wicked-estate stats --db graph.db
wicked-estate watch ./my-project --db graph.db
```

## What it does (highlights — full list in [FEATURES.md](./FEATURES.md))

- **Live technical environment, queryable** — the lead: **requirements↔implementation**,
  **blast-radius of change**, **infra + policy relationships**, and **operational history**, all keyed
  to one stable symbol identity with `{confidence, provenance, resolved_by}` on every edge. This is what
  estate *is* — the environment around your code **and** the memory + knowledge layer (absorbed
  2026-08; agent surface: wicked-garden's `mem`/`search` domains); estate maps what a change
  touches, what protects it, and what it was.
- **Extraction engine — 115 languages (tree-sitter + grammar-less)** — symbols, calls, imports,
  heritage feed the environment above. Languages are **data** (a manifest row + a `.scm` query) —
  adding one is zero core change; 104 of the 115 manifest rows have wired tree-sitter grammars
  (see the generated [coverage matrix](./docs/language-coverage-matrix.md)).
- **Runtime language plugins** — drop a compiled tree-sitter grammar + `.scm` query + manifest into
  the plugins dir and it loads at startup, no recompile. The grammar is a separate artifact, never
  linked into the (MIT) core — so a grammar under a license incompatible with MIT (GPL, etc.) stays
  isolated. A plugin can also **override a built-in language** — patch a query gap locally
  (`override_query`) or swap the whole grammar under an explicit double opt-in (`override = true`
  + `WICKED_ESTATE_PLUGIN_OVERRIDE`), loudly announced and audit-tracked (ADR-010).
  `wicked-estate plugins list` shows what's loaded; see [PLUGIN.md](./PLUGIN.md) and the
  [nginx example](./examples/plugins/nginx).
- **Precise blast-radius** — bounded reverse-reachability over *all* dependency edge kinds (not just
  calls), so it never silently under-reports.
- **Layered resolution** — name / scoped / import-map / relative-import → SCIP (precise). Two-phase
  EXTRACT → RESOLVE; resolution is swappable without re-parsing. The on-demand **LSP client is
  built as a library**; its intent-routed edit-plane consumer is designed, not yet wired
  ([ADR-009](./docs/adr/ADR-009-intent-routed-lsp.md)).
- **Estate mapping** — IaC (Terraform/CloudFormation/K8s) + mainframe (RACF security, IMS data, MQ
  messaging) as just-more-languages, joined cross-domain (e.g. the RACF profile that *protects* the
  dataset a JCL step *uses* — in one query). Drift = graph diff `iac` vs `live`.
- **Rules engine layer** — rules extracted into the same graph as code. The release binary's `index` reads:
  - Drools DRL (`.drl`) and GDST (`.gdst`), FICO Blaze and IBM ODM BAL (`.brl`), Rego (`.rego`), CLIPS/Jess (`.clp`) and IBM ODM IRL (`.irl`);
  - Camunda DMN (`.dmn`), Progress Corticon (`.ers`/`.erf`/`.ecore`) and Salesforce Flow (`*.flow-meta.xml`), through the `xml-rules` feature, which is on by default;
  - AWS Config Rules and Azure Policy definitions (`.json`, recognised by their keys; any other JSON stays plain JSON).

  DMN nodes and Salesforce Flow decisions, outcomes and actions take their ids from the format's own ids (DMN `id`, Flow API `<name>`), and elements without one (such as Flow conditions) are keyed under the nearest element that has one ([#675](https://github.com/mikeparcewski/wicked-estate/issues/675)). A store built with `--features xml-rules` by 0.37 or earlier therefore drops its requirement annotations on those nodes once, on the first re-index, and prints `SEMANTICS-DROPPED`; re-annotate them after upgrading.

  `.brl` uses Blaze when it recognizes a rule; otherwise it tries ODM BAL's bare `rule "Name"` headers with `conditions` / `actions` sections. These are heuristic structural maps, not complete language parsers: BAL keeps at most five condition lines and five action lines per block and has no synthetic RuleSet, so its rules appear as ungrouped in `rules-inventory`. Mixed Blaze/BAL files are not combined. If neither extractor finds a rule, `index` prints `RULES-PARSE` and retains the existing empty Blaze RuleSet and File node. Comments and quoted text do not introduce rule headers or override the selected format.

  A file a rules extractor cannot parse keeps its file node, with no rules. Excel/XLSX decision tables need the opt-in `excel-rules` feature and a sheet config through the library (`ExcelRulesExtractor`); `index` reads an `.xlsx` as a document. NodeKind::{Rule,RuleSet,Condition,Action,Fact} + EdgeKind::{Governs,Evaluates,Produces,InvokedBy}. `RulesInventory` MCP tool lists engines + calling code. `RulesBridgeResolver` connects code call sites to real RuleSet nodes.
- **Hybrid + semantic retrieval** — graph + FTS5 core, embeddings an optional sidecar fused via RRF.
  Three embedder tiers: lexical (default) → model2vec (static, light) → fastembed (ONNX/BGE).
- **MCP server** — exposes **37 tools across 3 domains** (estate, memory, knowledge) to agents over
  JSON-RPC, following a strict runtime-behavior contract (cap output, report staleness, never
  error-early, label confidence): 13 estate tools (SearchEntity, RetrieveEntity, TraverseGraph, ExportScope, Path,
  BlastRadius, FetchContent, ContextBundle, RulesInventory, rules.recall, RankHotspots, Communities,
  Lineage), 9 memory tools (memory.capture/recall/reflect/erase/retire/unretire/learn/coverage/list) plus the
  memory-domain proposal queue's 4 tools (proposal.submit/list/approve/reject), and 11 knowledge
  tools (knowledge.ingest/forget/write/relate/recall/coverage/relate_code/recall_about_code, plus the
  knowledge plane's replace_source/source_catalog/neighbors).
- **Requirement ↔ code linking** — annotate nodes with `description` / `requirement` /
  `requirement_validated` and query by requirement.
- **Git-aware + incremental** — per-file git sha, incremental re-index, watch mode, a read-only
  edge-history log, and a resumable change-log (`subscribe`).
- **Multi-repo** — federated `cross-graph` search + blast-radius across many repo graphs.
- **Local or enterprise — same engine, swap one flag** — local-first **SQLite** by default (one
  file, zero setup, perfect for a laptop or a CI job); point the `wicked-estate` CLI's `--db` at
  **Postgres** (`--db postgres://…?schema=<name>`; the release binaries include the backend, a source build
  needs `--features postgres`) for a shared team graph with concurrent writers and
  server-side traversal. The MCP server serves a Postgres code graph too, and memory and knowledge
  on the same Postgres when `WICKED_MEMORY_DB` and `WICKED_KNOWLEDGE_DB` name it, each with its own `?schema=` ([docs/team-runtime.md](./docs/team-runtime.md)). No re-index, no query changes — storage is a backend, not a rewrite. The DB
  layer is swappable (the same seam SurrealDB will land behind).

## Architecture

The whole engine programs against **five traits** (`wicked-estate-core`); everything else is a
swappable impl behind a seam:

| Crate | Role |
|---|---|
| `wicked-estate-core` | types + the five traits (`Extractor`/`Resolver`/`GraphStore`/`Ranker`/`RetrievalTool`) + GraphStore conformance kit |
| `wicked-estate-extract` | tree-sitter + grammar-less extractors + W15 rules engine extractors |
| `wicked-estate-resolve` | reference resolvers (name/scoped/import-map/relative-import/SCIP/estate) + the LSP client library (ADR-009) |
| `wicked-estate-store` | storage (SQLite default + in-memory reference) |
| `wicked-estate-rank` | PageRank importance and Louvain communities, over `Calls` + `Imports` edges only (SCIP `References` are not counted; see FEATURES.md §6) |
| `wicked-estate-retrieve` | agent-facing retrieval tools + hybrid/semantic search |
| `wicked-estate-mcp` | MCP server (`wicked-estate-mcp` binary) |
| `wicked-estate` | the `wicked-estate` CLI binary |
| `wicked-estate-bench` | agent-eval benchmark harness |
| `wicked-estate-observe` | OTLP HTTP/JSON exporter (`OtlpSink`) + wired emission sites |
| `wicked-estate-overlay` | internal — absorbed from wicked-overlay (XedgeStore cross-engine search layer) |
| `wicked-estate-memory-core` | internal — absorbed from wicked-memory (`MemoryApi` trait, `CaptureRequest`, `RecallQuery` types) |
| `wicked-estate-memory` | internal — absorbed from wicked-memory (memory engine impl) |
| `wicked-estate-knowledge` | internal — absorbed from wicked-knowledge (knowledge engine impl) |
| `wicked-estate-memory-api` | internal — absorbed from wicked-memory (shim crate for clean re-exports) |

## MCP

`wicked-estate-mcp` is a stdio MCP server (JSON-RPC 2.0) exposing **37 tools across 3 domains**:

- **Estate** (13 tools): `SearchEntity`, `RetrieveEntity`, `TraverseGraph`, `ExportScope`, `Path`, `BlastRadius`, `FetchContent`, `ContextBundle`, `RulesInventory`, `rules.recall`, `RankHotspots`, `Communities`, `Lineage`
- **Memory** (9 tools): `memory.capture`, `memory.recall`, `memory.reflect`, `memory.erase`, `memory.retire`, `memory.unretire`, `memory.learn`, `memory.coverage`, `memory.list`
- **Knowledge** (11 tools): `knowledge.ingest`, `knowledge.forget`, `knowledge.write`, `knowledge.relate`, `knowledge.recall`, `knowledge.coverage`, `knowledge.relate_code`, `knowledge.recall_about_code`, `knowledge.replace_source`, `knowledge.source_catalog`, `knowledge.neighbors`
- **Proposal queue** (4 tools, memory-domain): `proposal.submit`, `proposal.list`, `proposal.approve`, `proposal.reject`

Register it in **Claude Code, Cursor, Antigravity, or Codex**. Per-client config: **[docs/mcp-integration.md](./docs/mcp-integration.md)**.

### The architecture wiki

Estate is also the serving layer of the wicked ecosystem's **graph-backed architecture wiki**
([ADR-011](./docs/adr/ADR-011-architecture-wiki.md)): doctrine authored as frontmattered markdown
docs, projected into the graph as conformance rules and knowledge chunks, and recalled with
citations —

- **`rules.recall`** — which rules apply to what you're doing (faceted by
  language/layer/framework, severity-ordered, every hit citing `<doc>@<blob sha>#<RULE-ID>`).
  Pass `projects` to get the rules scoped to the projects you're working in; without it you
  get global rules only;
- **`knowledge.recall`** with `{"scope_prefix": "wiki:"}` — the rationale and ADR text behind them.

Authoring, seeding, retiring, and monitoring live in wicked-core's operator guide:
**[wicked-core/crates/wicked-governance/WIKI.md](https://github.com/mikeparcewski/wicked-core/blob/main/crates/wicked-governance/WIKI.md)**.

```sh
wicked-estate index ./my-project --db .wicked-estate/graph.db
# Claude Code (or install the plugin: /plugin marketplace add mikeparcewski/wicked-estate):
claude mcp add wicked-estate -s project -- wicked-estate-mcp --db "$PWD/.wicked-estate/graph.db"
# With a team store (WICKED_STORE_URL=postgres://…?schema=…), --db outranks it: the server warns
# and serves this local graph (docs/team-runtime.md)
# Cursor / Antigravity: mcpServers in ~/.cursor/mcp.json or ~/.gemini/config/mcp_config.json
# Codex: a [mcp_servers.wicked-estate] table in ~/.codex/config.toml
```

## Adding a language

Languages are data, not code. Add a row to `crates/wicked-estate-extract/languages.toml`, drop a
`crates/wicked-estate-extract/src/queries/<lang>.scm` query (conventions: `@code_<kind>.def` +
`@code_<kind>.name`, `@call.function`, `@import`), and wire one `LangEntry`. The
`every_wired_query_compiles` test guards it. See [docs/add-lang.md](./docs/add-lang.md).

To add a language **without recompiling the core** — or to use a grammar under a license
incompatible with MIT — ship it as a **[runtime plugin](./PLUGIN.md)** instead: a compiled grammar +
query + manifest dropped into the plugins dir, loaded at startup. Plugins can also override a
built-in language's query or grammar (see PLUGIN.md, "Overriding a built-in language"). See the
[nginx example](./examples/plugins/nginx).

## Honest status (not yet true)

Per the project's "every done needs a still-not-done" rule:
- **External DB + OpenTelemetry**: the **Postgres** backend and the **OTLP** exporter are **built** ✅
  (Postgres conformance-passes — concurrent writers + server-side traversal are real) — but Postgres
  isn't yet benchmarked at scale vs. SQLite, OTel has no zero-to-dashboard guide yet, and the
  SurrealDB challenger (built behind `--features surrealdb`) has no `open_store` factory wiring
  and no bake-off verdict.
- **Cloud collectors** (AWS/Azure/GCP): read-only interfaces + `tfstate` work; live collectors are
  observe-only stubs. Estate maturity trails the code-intelligence core.
- **Semantic embedder tests** are feature-gated (need a model download) — they run in the CI
  `semantic-embedders` lane, not the default suite.
- Niche mainframe modeling gaps (VSAM AIX, RECFM, COMP-3 usage metadata) and a few deferred languages
  (nim, pony, asm, odin).
- **Secret redaction** ([docs/secret-redaction.md](./docs/secret-redaction.md)): committed config
  values are default-deny and code literals are masked where a secret is detected. Not detected: a
  secret under an innocent name in code, or one placed inside a hostname or repository owner. A
  masked value's length is visible. Memory and knowledge text masks token shapes and secret-named
  assignments on capture and read (#406); secrets under innocent names in prose are not detected.
  Clean existing memory/knowledge stores with `wicked-estate redact-store --db <path>`.
  Code stores written before 0.33.0 are cleaned on their next `index` or by `redact-store`.

## Docs

[FEATURES.md](./FEATURES.md) (full inventory) · [PLUGIN.md](./PLUGIN.md) (authoring runtime language
plugins) · **[docs/MIGRATION-0.15.md](./docs/MIGRATION-0.15.md) (upgrading a 0.14.x DB — the
mandatory re-index runbook)** · [docs/ENGINE-CONTRACT.md](./docs/ENGINE-CONTRACT.md)
(invariants) · [docs/agent-behavior-rules.md](./docs/agent-behavior-rules.md) (the runtime contract)
· [docs/adr/](./docs/adr/) (decisions; [ADR-009](./docs/adr/ADR-009-intent-routed-lsp.md) defines
the intent-routed LSP edit plane) · [docs/plan/WAVE-PLAN.md](./docs/plan/WAVE-PLAN.md) (tracker)
· [docs/secret-redaction.md](./docs/secret-redaction.md) (what is stored, migrating old stores, residuals) · [RELEASING.md](./RELEASING.md) (publishing to crates.io) · [docs/DESIGN-NOTES.md](./docs/DESIGN-NOTES.md)
(the design principles behind the engine).

## License

MIT © Michael Parcewski — see [LICENSE](./LICENSE).
