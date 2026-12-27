# Connect an agent to Wicked Estate

The agent starts `wicked-estate-mcp` on the machine where it runs. Estate speaks
JSON-RPC 2.0 over standard input and output. It reports MCP protocol `2024-11-05`
and the server name `wicked-estate`. The server has no network listener.
When a hosted model is involved, review where the agent sends the material it reads.

## Prepare a graph

[Install both programs](../README.md#install), open a terminal in the repository
and build a local map. For a shared graph, use the [team instructions](team-runtime.md)
instead of these local examples.

```sh
wicked-estate index . --db .wicked-estate/graph.db
wicked-estate query yourFunction --db .wicked-estate/graph.db
```

Replace `yourFunction` with a real name before running the query. Check that you
recognize the file. Give the client the absolute path of this same graph. A client
can start the server in another directory. If it cannot find the program on
`PATH`, use the full path to the installed executable too.

## Choose read or write access

Start with `--readonly`. The examples below use that setting. The server omits 14
tools from `tools/list` and refuses them in `tools/call`, including `memory.learn`,
`knowledge.ingest`, `proposal.approve` and `proposal.reject`.
See [the complete list](../crates/wicked-estate-mcp/src/lib.rs#L1499).

| Situation | What to expect |
|---|---|
| Existing local memory store | A read-only agent can submit a pending suggestion. It stays outside ordinary recall until approved. |
| Missing local memory store | Reads see an empty store. The server creates no missing store and refuses suggestions. A trusted writable session can initialize the store. |
| Read-only Postgres memory store | `proposal.submit` cannot write to this store. |
| Old or missing Postgres schema | The read-only server refuses it. Use the same program version everywhere and plan a writable maintenance session. |

Remove `--readonly` only for a client entrusted with changes. A writable client
can approve its own suggestion, save a note directly and erase data. Keep review
authority separate where needed. The flag covers Estate tools. Check access through
shells, files or database clients separately.

For a shared graph, omit `--db` and unset `WICKED_ESTATE_DB`. Either overrides
`WICKED_STORE_URL`. A local override produces a warning on stderr, in `initialize`
and in the `tools/list` metadata. Memory, knowledge and links use separate settings.

## Tool inventory

The [standard writable server](../crates/wicked-estate-mcp/tests/conformance_schemas.rs#L407)
lists 37 tools with all domains available. `SemanticSearch` is an optional additional
tool on a local graph when the stored model and dimensions match the runtime.
The default release uses a lexical hash. See [semantic search](getting-started.md#11-semantic-search).

**Estate (13 tools)** `SearchEntity`, `RetrieveEntity`, `TraverseGraph`, `ExportScope`, `Path`, `BlastRadius`, `FetchContent`, `ContextBundle`, `RulesInventory`, `rules.recall`, `RankHotspots`, `Communities`, `Lineage`

`RankHotspots` (PageRank) and `Communities` (Louvain) count `Calls` and `Imports` edges only.
`References` edges, including everything `scip` ingests, are not counted, so a symbol that is only
referenced, never called or imported, ranks low. See [the ranking guide](getting-started.md#5-rank--most-important-symbols-pagerank).

**Memory (9 tools)** `memory.capture`, `memory.recall`, `memory.reflect`, `memory.erase`, `memory.retire`, `memory.unretire`, `memory.learn`, `memory.coverage`, `memory.list`

**Proposal queue (4 tools, memory domain)** `proposal.submit`, `proposal.list`, `proposal.approve`, `proposal.reject`

**Knowledge (11 tools)** `knowledge.ingest`, `knowledge.forget`, `knowledge.write`, `knowledge.relate`, `knowledge.recall`, `knowledge.coverage`, `knowledge.relate_code`, `knowledge.recall_about_code`, `knowledge.replace_source`, `knowledge.source_catalog`, `knowledge.neighbors`

## Documents and sources

Use `knowledge.ingest` with a writable client. The file must be inside the
server’s working directory. Supplying an absolute `--db` does not change that
directory. For a PDF with selectable text in the project, pass this object as
the tool arguments, replacing the sample path.

```json
{"title":"Refund policy","path":"docs/refunds.pdf","scope":"project:shop"}
```

Use `knowledge.recall` with `{"query":"refund policy"}` and inspect the source
before using the passage. A scanned document needs text extraction first.
See [document import tests](../crates/wicked-estate-mcp/tests/knowledge_ingest_document.rs#L147).

`knowledge.forget` takes exactly one of `id` (uuid or full SymbolId), `source` (an exact citation
string, including file paths and URLs), or `scope_prefix` (a whole-segment subtree). An empty prefix
requires `confirm_erase_all: true`. It returns `{forgotten, skipped_live_source}`; deleting a document
also deletes its derived chunks and owned links. Only knowledge kinds are eligible. Live-source
structure is refused by id and otherwise skipped and counted: refresh that structure with
`knowledge.replace_source`, which accepts registry ids and covers live data sources only.

To refresh citation-sourced documents, call `knowledge.ingest` with `replace_source: true` and a
non-empty `source`; it replaces knowledge with that exact source inside the call's `scope` subtree
and returns `{doc_id, replaced}`. The same source ingested under another scope is left alone; an
empty `scope` is the root, so it replaces the source in every scope.
An omitted or false flag keeps the existing append behavior. `source_rev` and `observed_at` remain
accepted but are not stored. An emptied topic can use `knowledge.forget {"source": "..."}`.

`knowledge.recall` accepts `require: ["source:<id>"]` alongside `visible`. Every required dep must
be visible and present in the item's effective deps (stored deps plus scope deps). Both filters run
before ranking and token budgeting, so other sources cannot consume a source-pinned recall's budget.
Omitted or null `require` imposes no requirement; malformed entries or deps outside `visible` are
invalid params.

Source and repository filters select results. They do not authenticate the
person asking. Keep each store accessible only to trusted readers.

## Remember a decision

On a writable server, use `memory.learn` to keep a fact beside a function.
Find its symbol ID first with `SearchEntity` or the CLI’s `query --json`.
Replace `SYMBOL_ID` in this sample with the exact ID, including any repository label.

```json
{
  "content": "The bank refuses two refunds in the same second.",
  "symbols": ["SYMBOL_ID"],
  "scope": "project:shop",
  "tier": "semantic"
}
```

In a second session using the same store, ask `memory.recall` with
`{"query":"bank refunds","scope":"project:shop"}`. Without a scope
`memory.learn` uses the root. See [the scope tests](../crates/wicked-estate-mcp/tests/memory_learn_scope.rs#L78).
Use `memory.retire` to take a note out of normal recall and `memory.unretire`
to restore the same ID. `memory.erase` permanently removes it.

Governance packs can lock memories. A capture into a protected layer or an
attempt to retire or erase a locked memory can return `memory_locked`. Ask the
person who maintains the pack to review the proposed change.

`memory.list {"admit_for":{"scope":"project:x","intent":{"project":"p1"}}}` applies
exactly recall's ancestor/operator/locked-layer scope admission and facet gate, without query
retrieval, ranking or a token budget. Combining `admit_for` with `scope_prefix` or `retired:true`,
or supplying a malformed scope/intent, is -32602. An implementer without admission support returns
-32601. Omit `admit_for` for the complete management inventory.

## Advisory rules

The [rule tools](../crates/wicked-estate-mcp/tests/rules_surface.rs#L209) have no rule
mutation method. `rules.recall` looks up rules that have already been loaded.
A proposal by itself changes no rule. See [the distinction between an inventory
and guidance](getting-started.md#business-rules-and-team-guidance).

## Claude Code

In a Mac or Linux shell, from the repository root, register the server
and check the list.

```sh
claude mcp add wicked-estate -s project -- wicked-estate-mcp --db "$PWD/.wicked-estate/graph.db" --readonly
claude mcp list
```

Project scope writes `.mcp.json` with the local absolute path. Review it before
sharing. Alternatively, edit a project `.mcp.json` using the JSON example below.
Use the client’s own server screen to verify the entry and restart it after changes.

An optional [bundled plugin](../plugins/wicked-estate/.mcp.json) uses
`${CLAUDE_PROJECT_DIR}/.wicked-estate/graph.db` and defaults to a **writable**
server. Use manual registration when you need `--readonly` or a shared graph.
The plugin expects the server executable on `PATH`. Register it only once.

```text
/plugin marketplace add mikeparcewski/wicked-estate
/plugin install wicked-estate@wicked-estate
```

## Cursor

Global `~/.cursor/mcp.json`, or per-project `.cursor/mcp.json`:

```json
{
  "mcpServers": {
    "wicked-estate": {
      "command": "wicked-estate-mcp",
      "args": ["--db", "/abs/path/to/repo/.wicked-estate/graph.db", "--readonly"]
    }
  }
}
```

Then enable it in **Cursor → Settings → MCP**.

## Antigravity

In the client’s MCP settings, review the active JSON file. If your client uses
`~/.gemini/config/mcp_config.json`, add the entry there.

```json
{
  "mcpServers": {
    "wicked-estate": {
      "command": "wicked-estate-mcp",
      "args": ["--db", "/abs/path/to/repo/.wicked-estate/graph.db", "--readonly"]
    }
  }
}
```

## Codex CLI

Codex uses **TOML**, not JSON — `~/.codex/config.toml`:

```toml
[mcp_servers.wicked-estate]
command = "wicked-estate-mcp"
args = ["--db", "/abs/path/to/repo/.wicked-estate/graph.db", "--readonly"]
```

Or, on recent Codex, via the CLI:

```sh
codex mcp add wicked-estate -- wicked-estate-mcp --db /abs/path/to/repo/.wicked-estate/graph.db --readonly
```

---

## Check the connection

1. Inspect the client’s startup notices and tool list. If you expected a team map,
   check for a local override or a refused store before trusting an empty answer.
2. Ask `SearchEntity` for the same function you looked up on the command line.
   Check the name and path. For several hits, choose the returned ID for the file you mean.
3. Ask `BlastRadius` for that ID and compare the result with `wicked-estate blast-radius`.
   The agent starts at eight hops and the CLI at twelve. Use the same depth and follow
   any `next_cursor` values when comparing long routes.
4. Check freshness. Run `wicked-estate index .` against that graph again after edits,
   or use `wicked-estate watch .` in the repository. A staleness warning by itself
   does not rebuild the map.

See [tool arguments and examples](getting-started.md#10-mcp-server--connect-an-llm-agent)
and [coverage and limits](whats-tested.md).
