# What’s tested, and the limits

Start with a question about a change, inspect the links back to source and check
the age of the map. A successful index alone cannot establish that every dependency
was resolved. This guide covers the code and tests for [0.40.1](../Cargo.toml#L21).

**Checked on this release** requires a passing check on the exact build you install.
**Tested** means an automated test exercises the named behavior.
**Not tried yet** means the code exists and the complete setup still needs a run.
**Beta** marks a known rough edge, such as an output format that may change.

Each link points to a test or the relevant source line. A test of a library function
covers that function only. No row claims a release pass. When a task uses several
tools, separate tests of the pieces do not establish that the whole task works.

## Trace a change

| What you can check | Status | Evidence |
|---|---|---|
| Index source files, resolve a function and trace its dependents. | Tested | [Change impact](../crates/wicked-estate/tests/e2e.rs#L16) |
| Skip unchanged files when indexing again. | Tested | [Incremental indexing](../crates/wicked-estate/tests/e2e.rs#L82) |
| Remove the symbols of a deleted file. | Tested | [Deleted files](../crates/wicked-estate/tests/e2e.rs#L171) |
| Keep an import link when the target changes. | Tested | [Updated target](../crates/wicked-estate/tests/e2e.rs#L443) |
| Repair a graph after an interrupted index and restore saved fields when the symbol returns. | Tested | [Interrupted index](../crates/wicked-estate/src/lib.rs#L9906) and [restored fields](../crates/wicked-estate/src/lib.rs#L10357) |
| Distinguish a misspelled name from a symbol with no dependents. | Tested | [Name miss](../crates/wicked-estate/tests/name_miss_cli.rs#L129) |
| Display each hop, its kind and confidence between two names. | Tested | [Path output](../crates/wicked-estate/tests/path_cli.rs#L134) |
| Explain when the search stopped at the depth bound. | Tested | [Bounded path](../crates/wicked-estate/tests/path_cli.rs#L238) |
| Page through a long list of dependents with a cursor. | Tested | [Paging](../crates/wicked-estate/tests/blast_radius_depth_cli.rs#L229) |
| Mark files that changed since indexing, even when an agent receives a cached graph answer. | Tested | [CLI freshness](../crates/wicked-estate/tests/freshness_cli.rs#L171) and [MCP cache](../crates/wicked-estate-mcp/tests/freshness.rs#L285) |
| Connect supported packages across labelled repositories and remove obsolete links. | Tested | [Package identity](../crates/wicked-estate/tests/xrepo_link.rs#L193) |
| Import SCIP references without turning them into calls. | Tested | [Reference evidence](../crates/wicked-estate/tests/semantic_evidence.rs#L74) |
| Trace a value through the TypeScript sample from the CLI and through MCP. | Tested | [Value flow](../crates/wicked-estate/tests/lineage_cli.rs#L273) |
| Display graph edges with `graph-view`. The JSON shape may change. | Beta | [Edge evidence](../crates/wicked-estate/tests/graph_view_cli.rs#L157) and [CLI help](../crates/wicked-estate/src/main.rs#L4801) |
| Pair likely counterparts in two local maps with `correspond`. | Not tried yet | [Command](../crates/wicked-estate/src/main.rs#L4171) |

**How far to trust the result.** The CLI starts at 12 hops for `blast-radius` and
the agent at 8. The [ceiling is 24](../crates/wicked-estate-retrieve/src/lib.rs#L843).
Use the exact symbol ID to distinguish namesakes. Read the coverage and freshness
diagnostics. Configuration strings, generated calls and unresolved references
can leave gaps. A low score or a name match deserves a look at the code.

[Package links](cross-repo-links.md) cover supported npm, Cargo and Python imports
in a shared local SQLite graph. Labels alone create no links. HTTP requests,
queues and shared tables need separate investigation. A version warning compares
text and does not evaluate dependency ranges. Value flow covers TypeScript and
JavaScript. It is insufficient for a security assessment.

## Code readers, documents and infrastructure

| What you can check | Status | Evidence |
|---|---|---|
| Compile the tree-sitter query for each of the 104 wired readers. | Tested | [Grammar check](../crates/wicked-estate-extract/src/treesitter.rs#L9187) |
| Index the mixed-language fixture through the full pipeline. | Tested | [Language fixture](../crates/wicked-estate/tests/all_languages.rs#L72) |
| Follow relationships among a job, a program, a dataset and its security profile. | Tested | [Mainframe fixture](../crates/wicked-estate/tests/cross_language_estate.rs#L98) |
| Distinguish an exact RACF dataset match from a generic pattern. | Tested | [Exact match](../crates/wicked-estate-resolve/src/estate.rs#L295) and [heuristic match](../crates/wicked-estate-resolve/src/estate.rs#L312) |
| Convert a Word file, spreadsheet, slides and a PDF with text. | Tested | [Word](../crates/wicked-estate/tests/convert_cli.rs#L131) and [other formats](../crates/wicked-estate/tests/convert_cli.rs#L298) |
| Ingest a document by path, recall a passage and refuse a scanned PDF. | Tested | [Document import](../crates/wicked-estate-mcp/tests/knowledge_ingest_document.rs#L147) |
| Stop a conversion after the deadline and bound its memory use. | Tested | [Deadline](../crates/wicked-estate/tests/convert_cli.rs#L332) and [memory](../crates/wicked-estate/tests/convert_cli.rs#L383) |
| Read Terraform state and compare managed, missing and additional resources. The tests cover the functions separately. | Tested | [Snapshot reader](../crates/wicked-estate-extract/src/tfstate.rs#L492) and [drift comparison](../crates/wicked-estate/src/lib.rs#L7914) |

**Coverage varies.** The [104 readers](../crates/wicked-estate-extract/src/treesitter.rs#L641)
include markup and configuration formats. A compiled query does not establish
complete call resolution. Some readers identify only definitions. The code walk
[skips selected paths](../crates/wicked-estate/src/lib.rs#L1910), including
`dist`, `target`, `build` and `node_modules`.

The [document limits](../crates/wicked-estate-extract/src/doc_convert.rs#L33)
are 32 MiB per input, 1 GiB for a conversion and 120 seconds. Scans need OCR
before import. For `knowledge.ingest` by path, use a file inside the server’s
working directory. The graph and document stores can contain source material.
[Masking](secret-redaction.md) covers recognized patterns and can miss sensitive
text. Grant access accordingly.

Terraform state records a snapshot. Check its age. The release CLI does not
connect to a cloud account. The [optional library collectors](getting-started.md#20-cloud-collectors)
are a separate integration.

## Decisions, requirements and rules

| What you can check | Status | Evidence |
|---|---|---|
| Keep a validated requirement and read back the supplied reviewer name. | Tested | [Attribution](../crates/wicked-estate/tests/validation_authorship_cli.rs#L85) |
| Find symbols that name a requirement. The test covers the SQLite function. | Tested | [Exact lookup](../crates/wicked-estate-store/src/sqlite.rs#L8042) |
| Report symbols that disappeared on reindex and preserve the others. | Tested | [Recovery diagnostics](../crates/wicked-estate/tests/semantics_dropped_cli.rs#L289) |
| Record a note’s source and last verification date. | Tested | [Note metadata](../crates/wicked-estate/tests/annotations_cli.rs#L683) |
| Save a scoped memory and retrieve it within the chosen project. | Tested | [Memory scope](../crates/wicked-estate-mcp/tests/memory_learn_scope.rs#L78) |
| Retire a memory and restore its original ID. | Tested | [Memory history](../crates/wicked-estate-mcp/tests/memory_retire.rs#L70) |
| Replace a document while keeping a separate copy in another scope. | Tested | [Source replacement](../crates/wicked-estate-mcp/tests/knowledge_plane.rs#L707) |
| Link a call site to an extracted set of business rules. | Tested | [Call site](../crates/wicked-estate/tests/rules_bridge_index.rs#L46) |
| Look up loaded guidance by severity and project. | Tested | [Rule order](../crates/wicked-estate-mcp/tests/rules_surface.rs#L116) and [project filtering](../crates/wicked-estate-mcp/tests/rules_surface.rs#L316) |
| Check that the MCP registry exposes no rule mutation method. | Tested | [Tool registry](../crates/wicked-estate-mcp/tests/rules_surface.rs#L209) |

A reviewer name records the supplied claim. Estate does not authenticate that person.
A writable client can approve its own proposals. Scope and tags filter recall.
They grant no separate access rights. Treat everyone with database access as a reader
of the whole store.

`rules-inventory` describes business rules extracted from files. It cannot reproduce
every decision an engine makes at runtime. `rules-recall` returns guidance loaded
separately. Loading guidance alone never blocks a change. An agent with other access
can still edit files independently of the MCP server.

## Install and connect

| What you can check | Status | Evidence |
|---|---|---|
| Check the CLI version, index a fixture and call the agent server from a packaged archive. | Tested | [Archive smoke test](../scripts/smoke-binary.py#L202) and [workflow](../.github/workflows/binaries.yml#L152) |
| Reject an invalid write without changing the graph. | Tested | [CLI validation](../crates/wicked-estate/tests/strict_values_cli.rs#L823) |
| List the standard 13 graph, 9 memory, 11 knowledge and 4 proposal tools. | Tested | [Tool inventory](../crates/wicked-estate-mcp/tests/conformance_schemas.rs#L407) |
| Hide and refuse 14 write tools with `--readonly`. | Tested | [Read-only routing](../crates/wicked-estate-mcp/src/lib.rs#L4032) |
| Accept a pending proposal in an existing local store while refusing approval and rejection. | Tested | [Local queue](../crates/wicked-estate-mcp/tests/proposals.rs#L489) |
| Refuse a proposal when the local memory store is missing. | Tested | [Missing store](../crates/wicked-estate-mcp/tests/readonly_creates_nothing.rs#L261) |
| Withhold `SemanticSearch` when the stored model and runtime differ. | Tested | [Model check](../crates/wicked-estate-mcp/src/lib.rs#L3263) |
| Mark the lexical fallback when no embedding model is active. | Tested | [Fallback diagnostic](../crates/wicked-estate-mcp/src/lib.rs#L3433) |
| Install and invoke the bundled Claude Code plugin in a real project. | Not tried yet | [Plugin registration](../plugins/wicked-estate/.mcp.json) and [version check only](../crates/wicked-estate/tests/plugin_manifest_version.rs#L51) |
| Verify the complete release download and provenance in your environment. | Not tried yet | [Checksums](../.github/workflows/publish.yml#L230) and [attestation](../.github/workflows/publish.yml#L244) |
| Deliver telemetry to an external OTLP collector. | Not tried yet | [Exporter](../crates/wicked-estate-observe/src/lib.rs#L319) |

A release includes two programs and Postgres support. It includes no embedding
model. An additional [model build](getting-started.md#11-semantic-search) can require
a download. Review what any connected agent, indexer or collector sends outside
your machine. A flag on the MCP server does not restrict a separate shell.

## Share a store deliberately

Database integration tests need a disposable Postgres instance. Several return early
without `TEST_POSTGRES_URL`. See [the test commands](team-runtime.md#verifying-team-mode)
before interpreting a green result.

| What you can check | Status | Evidence |
|---|---|---|
| Stop before connecting when a recognized Postgres URL lacks a usable schema. | Tested | [Startup validation](../crates/wicked-estate-mcp/tests/team_runtime_startup.rs#L143) |
| Warn when an explicit local graph overrides the configured team graph. | Tested | [Local pin](../crates/wicked-estate-mcp/tests/team_runtime_startup.rs#L413) |
| Run graph store conformance through the team store selector. | Tested | [Postgres conformance](../crates/wicked-estate-store/tests/team_runtime.rs#L79) |
| Serve memory across two Postgres sessions. | Tested | [Shared memory](../crates/wicked-estate-mcp/tests/postgres_memory_mcp.rs#L186) |
| Share a knowledge store across two servers. | Tested | [Shared knowledge](../crates/wicked-estate-mcp/tests/knowledge_postgres.rs#L260) |
| Keep knowledge available after the memory store fails to open. | Tested | [Store separation](../crates/wicked-estate-mcp/tests/postgres_memory_mcp.rs#L229) |
| Read the team graph without writing to it. | Tested | [Read-only graph](../crates/wicked-estate-mcp/tests/postgres_mcp.rs#L387) |
| Refuse pending proposals against read-only Postgres memory. | Tested | [Read-only memory](../crates/wicked-estate-mcp/tests/postgres_memory_mcp.rs#L310) |
| Refuse knowledge approval when memory is shared but knowledge stays local. | Tested | [Mixed stores](../crates/wicked-estate-mcp/tests/postgres_memory_mcp.rs#L439) |
| Preview a knowledge migration without creating the target, copy it and repeat it. | Tested | [Migration](../crates/wicked-estate/tests/migrate_pg_cli.rs#L235) |
| Stop a migration on conflicting IDs unless explicitly told to keep target rows. | Tested | [Conflict handling](../crates/wicked-estate/tests/migrate_pg_cli.rs#L357) |
| Bring up a team using the Compose example and your client environment. | Not tried yet | [Postgres service](../deploy/docker-compose.team.yml#L15) |

The graph, memory, knowledge and cross-store links have separate settings.
`WICKED_STORE_URL` alone selects only the graph. A different scheme or typo can
leave a local graph active with a warning. A valid team URL with an unreachable
server does not fall back to your local graph. A read-only team connection needs
current tables. Some [commands still require SQLite](team-runtime.md#which-commands-can-use-a-team-graph).

A storage migration does not copy code graphs. Index each repository again in
its own schema. Verify representative answers in another session before relying
on the shared result. A database test alone cannot establish that every user’s
client has the intended settings.

## Reproduce a check

Run a focused test from the source tree. Confirm the named test actually ran in
the output. A filtered command that reports zero tests has established nothing.

```sh
cargo test -p wicked-estate --test e2e end_to_end_index_resolve_blast_radius -- --exact
cargo test -p wicked-estate --test name_miss_cli blast_radius_miss_is_labelled_not_a_leaf -- --exact
cargo test -p wicked-estate --test xrepo_link package_links_cross_repos_with_evidence_and_retract -- --exact
cargo test -p wicked-estate-mcp --test rules_surface tool_registry_exposes_no_rule_mutation_tool -- --exact
cargo test -p wicked-estate-mcp --test proposals readonly_allows_proposal_submit_but_refuses_approve_and_reject -- --exact
```

[Get started](getting-started.md) · [Agent setup](mcp-integration.md) · [Team storage](team-runtime.md) · [Back to Estate](../README.md)
