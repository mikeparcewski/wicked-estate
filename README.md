# wicked-estate

**Find what a change could affect and see why.**

Start with a function, a requirement or a configuration file. Estate indexes repositories
and documents so you can follow calls, trace dependencies and see the sources behind an
answer. Inspect confidence and provenance before treating an inferred connection as fact.

Keep the index on your computer with SQLite, or share selected stores through Postgres.
Memory records experience and decisions. Knowledge comes from indexed material. Each has
its own storage settings.

[Get started](docs/getting-started.md) · [Connect an agent](docs/mcp-integration.md) · [Team storage](docs/team-runtime.md) · [What’s tested, and the limits](docs/whats-tested.md)

[![CI](https://github.com/mikeparcewski/wicked-estate/actions/workflows/ci.yml/badge.svg)](https://github.com/mikeparcewski/wicked-estate/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)

## Quickstart

With [the `wicked-estate` CLI installed](#install), open a terminal in one repository.
You only need `wicked-estate-mcp` for the [agent example](#mcp).
For a local run, leave `WICKED_ESTATE_DB` and `WICKED_STORE_URL` unset.
Replace `yourFunction` with a name in your code.

```sh
wicked-estate index .
wicked-estate blast-radius yourFunction
```

Read the coverage line. Check for names Estate could not resolve, files it skipped
and a walk that stopped at its depth limit. A name found only in a settings file
may never appear as a call. An empty answer alone cannot tell you a change is safe.

| If you want to… | Try |
|---|---|
| Check a spelling or find a symbol ID | `wicked-estate query yourFunction --json` |
| Trace the links between two functions | `wicked-estate path yourCaller yourFunction` |
| Read the indexed source for a function | `wicked-estate source yourFunction` |
| Find functions with many paths through them | `wicked-estate rank` |
| Check the index and its recorded revision | `wicked-estate stats` |
| Follow edits until you stop the process | `wicked-estate watch .` |

Run `wicked-estate index .` again after changes if you are not watching the directory.
See the [worked example](docs/getting-started.md#try-a-small-example) for a repository you can create in a scratch folder.

## Install

Get the archive for your system and `SHA256SUMS` from the **same**
[GitHub release](https://github.com/mikeparcewski/wicked-estate/releases/latest).
Check the archive before extracting it. It includes the `wicked-estate` command line
and the `wicked-estate-mcp` server. You can use the command line on its own.

| System | Archive name after `wicked-estate-<version>-` |
|---|---|
| macOS 11 or later, Apple silicon | `aarch64-apple-darwin.tar.gz` |
| macOS 11 or later, Intel | `x86_64-apple-darwin.tar.gz` |
| Linux x64, glibc 2.28 or later | `x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64, glibc 2.28 or later | `aarch64-unknown-linux-gnu.tar.gz` |
| Windows x64 | `x86_64-pc-windows-msvc.zip` |

### macOS and Linux

In an empty folder, save just the two downloads. Run the command for your system.

```sh
# macOS
shasum -a 256 wicked-estate-*.tar.gz
# Linux
sha256sum wicked-estate-*.tar.gz
```

Compare the complete result to the line for that archive in `SHA256SUMS`.
Stop if the name or hash differs. After it matches, extract the two programs
and add `$HOME/.local/bin` to your `PATH` if needed.

```sh
tar -xzf wicked-estate-*.tar.gz
mkdir -p "$HOME/.local/bin"
cp wicked-estate-*/wicked-estate wicked-estate-*/wicked-estate-mcp "$HOME/.local/bin/"
```

The Mac build has no notarization step. If macOS blocks the verified download,
review its origin before removing the quarantine flag from just the two installed files.

```sh
xattr -d com.apple.quarantine "$HOME/.local/bin/wicked-estate" "$HOME/.local/bin/wicked-estate-mcp"
```

### Windows

Save the zip and `SHA256SUMS` in a new folder. In PowerShell, run
`Get-FileHash -Algorithm SHA256 -Path .\wicked-estate-*.zip` and compare the full hash
to the matching line in `SHA256SUMS`. Stop on a mismatch. Extract the verified archive
and add the folder containing both `.exe` files to your user `PATH`. Open a new terminal.

### Check the installation

Run `wicked-estate --version` and check that the version matches the archive.
The server starts over standard input and output when an agent connects. A release archive also includes
`LICENSE`, `NOTICE` and this README. The full [documentation is online](https://github.com/mikeparcewski/wicked-estate/tree/main/docs).

### From crates.io or source

Install the local tools from [crates.io](https://crates.io/crates/wicked-estate) with
`cargo install wicked-estate wicked-estate-mcp`. To build this repository at its
checked out revision, use the [build guide](docs/getting-started.md#1-build).

Release archives include Postgres support for both programs. A source install needs
`--features postgres` for each program that will use a team store. Release packages
include no embedding model. For model based search, build both programs with the same
optional model and index with `--embeddings`. See [semantic search](docs/getting-started.md#11-semantic-search).

## What Estate can tell you

- **Which code depends on this?** Follow calls, imports and other relationships in the graph.
  The [coverage matrix](docs/language-coverage-matrix.md) describes languages and file formats.
  The [reader table](crates/wicked-estate-extract/src/treesitter.rs#L641) lists the wired grammars.
  Some readers find only definitions. A config entry, indirect call or generated name can be missed.
- **What else uses this file?** In a mainframe project, look for the JCL step that names
  a dataset, the COBOL program it runs and a matching RACF profile. Check how each link
  was established. A name match can be ambiguous.
- **Does another repository import this package?** Label the repositories in one local
  SQLite graph, then run `wicked-estate link`. Inspect the evidence for each
  [package link](docs/cross-repo-links.md) and any possible matches it left unresolved.
- **Why does this function exist?** Record the requirement and the person who checked
  it, or let a writable agent attach a note. Use the [setup guide](docs/getting-started.md#record-a-requirement)
  to find it again. The name records your input. Estate does not authenticate the reviewer.
- **What policy applies here?** `rules-inventory` lists structural business rules extracted
  from files. `rules-recall` looks up advisory rules loaded separately. See
  [rules and their limits](docs/getting-started.md#business-rules-and-team-guidance).
- **Was the infrastructure deployed?** Import a Terraform state file and run `drift` to
  compare that snapshot with the definitions in the index. A release build does not query cloud accounts.

## MCP

An agent starts `wicked-estate-mcp` alongside it and communicates over standard input and output.
For a first look with Claude Code, run this from the indexed repository in a Mac or Linux shell.
Project scope writes the absolute path to `.mcp.json`. Check it before sharing the file.

```sh
claude mcp add wicked-estate -s project -- wicked-estate-mcp --db "$PWD/.wicked-estate/graph.db" --readonly
```

With all domains available, the writable server lists 37 standard tools. Check
`tools/list` for optional search and store notices. `--readonly` omits and refuses
14 standard tools. A pending suggestion can still be submitted to an existing local memory
store. A read-only Postgres memory store refuses submissions. The switch only controls
Estate tools. Review the agent’s other access separately.

[Client configuration and tool names](docs/mcp-integration.md) covers Claude Code,
Cursor, Antigravity and Codex. A hosted model may receive retrieved material.

## Team storage

The local graph defaults to `.wicked-estate/graph.db`. Memory, knowledge and links
use separate stores. The MCP server uses `WICKED_HOME` for their default directory,
then `$HOME/.wicked` if it has a home directory, or `.wicked` in its working directory
if neither variable is set. The graph contains source text.
[Masking](docs/secret-redaction.md) can miss sensitive data. Protect every store like
the material it contains.

For a shared graph, use a Postgres server your team runs. Everyone with access to
a store can read its contents. Scopes and tags filter retrieval. They provide no
per-person access control. Setting `WICKED_STORE_URL` alone selects only the code graph.
An explicit `--db` or `WICKED_ESTATE_DB` takes precedence. Follow the
[team guide](docs/team-runtime.md) before indexing or moving existing data.

## How the tools work together

You can query Estate directly. In a team workflow, a developer can ask
[Studio](https://github.com/mikeparcewski/wicked-studio) which callers could break.
[Crew](https://github.com/mikeparcewski/wicked-crew) runs the investigation.
A [Garden](https://github.com/mikeparcewski/wicked-garden) skill can query Estate
for the caller list. To explain a change, use
[Interactive](https://github.com/mikeparcewski/wicked-interactive) to draft a
document or deck from the evidence and edit it in Studio.

## Architecture

For a build of your own, [choose the CLI, MCP or Rust library](docs/architecture.md).
The [Rust example](docs/architecture.md#a-rust-example) indexes a small directory in memory and
checks which callers depend on a function. Read the [engine contract](docs/ENGINE-CONTRACT.md)
for the graph interfaces and their invariants.

| Crate | Role |
|---|---|
| `wicked-estate-core` | types + the five traits (`Extractor`/`Resolver`/`GraphStore`/`Ranker`/`RetrievalTool`) + GraphStore conformance kit |
| `wicked-estate-extract` | tree-sitter + grammar-less extractors + rules engine extractors |
| `wicked-estate-resolve` | reference resolvers (name/scoped/import-map/relative-import/SCIP/estate) + the LSP client library (ADR-009) |
| `wicked-estate-store` | storage (SQLite default, in-memory reference, optional Postgres) |
| `wicked-estate-rank` | PageRank and community detection using `Calls` and `Imports` edges. See [the inventory](FEATURES.md). |
| `wicked-estate-retrieve` | agent-facing retrieval tools + hybrid/semantic search |
| `wicked-estate-mcp` | MCP server (`wicked-estate-mcp` binary) |
| `wicked-estate` | the `wicked-estate` CLI binary |
| `wicked-estate-bench` | agent-eval benchmark harness |
| `wicked-estate-observe` | OTLP HTTP/JSON exporter (`OtlpSink`) + wired emission sites |
| `wicked-estate-overlay` | `XedgeStore` and search across engines |
| `wicked-estate-memory-core` | Memory interfaces and request types such as `MemoryApi`, `CaptureRequest` and `RecallQuery` |
| `wicked-estate-memory` | Memory capture and recall implementation |
| `wicked-estate-knowledge` | Knowledge storage and retrieval |
| `wicked-estate-memory-api` | Re-exports for memory clients |

## Extending Estate

See [adding a language](docs/add-lang.md), [custom extractors](docs/extractor-sdk.md),
[runtime plugins](PLUGIN.md) and the [nginx example](examples/plugins/nginx).
Install only trusted grammar plugins. They load native code into the process.

## Reference

[Feature inventory](FEATURES.md) · [Engine contract](docs/ENGINE-CONTRACT.md) · [Agent behavior](docs/agent-behavior-rules.md) · [Design notes](docs/DESIGN-NOTES.md) · [Decision records](docs/adr/) · [Upgrading from 0.14.x](docs/MIGRATION-0.15.md) · [Coverage and limits](docs/whats-tested.md)

## License

[MIT](LICENSE) © Michael Parcewski.
