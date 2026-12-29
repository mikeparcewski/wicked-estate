# Share an Estate store on Postgres

Estate uses local SQLite by default. You can share a code graph, notes, knowledge
or the links between them on a Postgres server your team runs. Choose each store
separately. A shared store has no per-person private area. Grant database access
only to people who can read everything in the selected store. Review the data
before moving it. See [source masking](secret-redaction.md).

Sharing an Estate store does not join independent Crew job histories. For a team
working on the same jobs, connect the browsers to the same Crew service. See
[Crew’s access guide](https://github.com/mikeparcewski/wicked-crew/blob/main/docs/auth.md)
and [Estate’s test coverage](whats-tested.md).

## Set up one repository

1. Use the same Estate release on each machine. The [release archives](../README.md#install)
   include Postgres support. [Source builds](getting-started.md#18-postgresql-backend)
   need the `postgres` feature for both programs.
2. Ask the database administrator for a connection URL and an unused graph schema
   for this repository. Check the [grants](#database-setup) before the first write.
   Keep connection details in the team’s approved secret store. Keep them out of git,
   command arguments, logs and agent configuration files.
3. Set only the stores you want to share in the environment of the process that
   launches Estate. Restart existing clients after changing their environment.

| Variable | Shared data | Local default |
|---|---|---|
| `WICKED_STORE_URL` | Graph for one repository | `.wicked-estate/graph.db` |
| `WICKED_MEMORY_DB` | Notes and the suggestion queue | `~/.wicked/memory.db` |
| `WICKED_KNOWLEDGE_DB` | Indexed documents and curated material | `~/.wicked/knowledge.db` |
| `WICKED_XEDGE_DB` | Links between stores | `~/.wicked/xedge.db` |

The table assumes `HOME` is set. For the last three stores, the MCP server first
looks for the directory named by `WICKED_HOME`. If that variable is unset, it uses
`$HOME/.wicked`. If both are unset, it uses `.wicked` relative to the server’s
working directory. An explicit store setting takes precedence.

The following Mac or Linux shell example assumes you already have a trusted
`TEAM_DB` value with **no query string**. Replace `estate_graph_shop` with the
agreed schema for this repository. If your base URL already includes connection
options, have the administrator supply the complete URLs, each with a single
`schema` parameter that preserves those options.

```sh
unset WICKED_ESTATE_DB
export WICKED_STORE_URL="${TEAM_DB:?Set TEAM_DB first}?schema=estate_graph_shop"
export WICKED_MEMORY_DB="${TEAM_DB}?schema=estate_memory"
export WICKED_KNOWLEDGE_DB="${TEAM_DB}?schema=estate_knowledge"
export WICKED_XEDGE_DB="${TEAM_DB}?schema=estate_xedge"
```

### First writable session

In the repository, the person maintaining the graph runs the following commands.

```sh
wicked-estate index .
wicked-estate stats
wicked-estate query yourFunction
```

Use a real function name. Check the reported repository and revision before
continuing. If sharing the other stores, have a trusted client start
`wicked-estate-mcp` once **without** `--db` or `--readonly` so it can create
the tables. For Claude Code, register `claude mcp add wicked-estate -- wicked-estate-mcp`,
then open the project from that shell. If a local entry already exists, replace it
in the client before adding the team entry.

### Other team members

Launch the agent with the same schema settings. For read-only access use
`claude mcp add wicked-estate -- wicked-estate-mcp --readonly`, or the equivalent
[client configuration](mcp-integration.md). Remove any local `--db` and
`WICKED_ESTATE_DB` pin. The bundled plugin supplies a local path.

Check the client’s server notices and ask it for the same function. If the first
session saved a test note or indexed a sample document, ask for that item too.
A successful code lookup verifies only the graph. Keep existing local data until
[the migration](#moving-local-stores-into-the-team-store-wicked-estate-migrate)
has been verified independently. To return to local storage, remove the team
settings from the client’s environment and restore its local graph path.

## Selection rules (estate)

The CLI and agent server use the same [graph selection rules](../crates/wicked-estate-store/src/lib.rs#L1713).
The first applicable setting wins. `WICKED_RUNTIME` does not select a store.

1. **Explicit spec** (`--db <spec>`): the operator named the exact store. A
   crew-style repo-scoped code-graph store stays repo-scoped.
2. **`WICKED_ESTATE_DB`**: estate's own graph pin (trimmed of surrounding
   whitespace).
3. **The team store**, `WICKED_STORE_URL` naming Postgres (trimmed).
4. The caller’s default (`.wicked-estate/graph.db`).

If `WICKED_STORE_URL` contains a path, another scheme or a spelling such as
`postgress://`, Estate warns and uses the local graph when there is no other pin.
Check the warning before you write. A recognized Postgres URL with an invalid
schema is refused. The memory, knowledge and link settings remain independent.

A store chosen by rule 1 or 2 is never silent about the team store it
outranks: when `WICKED_STORE_URL` names a team store and the chosen store is
not Postgres, the process serves that LOCAL store with a **warning** that it is
not the shared one (wicked-estate#725). The CLI prints it on stderr. The MCP
server prints it on stderr and also puts it in the `initialize` instructions
and the `tools/list` `_meta` (`wicked-estate/store`: `warning` and
`notice`), so the agent sees it too. To keep the local store and silence the
warning, unset `WICKED_STORE_URL` for that process.

A pin that names Postgres is not a local store, so it never warns.
wicked-crew and wicked-garden hand a Postgres graph to estate as
`WICKED_STORE_URL` plus an identical `WICKED_ESTATE_DB`; that pin is the team
store itself. A Postgres `WICKED_ESTATE_DB` (or `--db`) that differs from
`WICKED_STORE_URL` wins by rule 2 (or 1): the process serves the store the pin
names, with no warning, and opens it with the same checks (it must name its
schema, or the open fails before connecting).

The team store fails loud, before any connection, when rule 3 selects it and
it cannot be used: a URL without exactly one `?schema=<name>`, with a `#`
fragment, or with an uppercase scheme (`POSTGRES://`) is an error that names
`WICKED_STORE_URL`, never its value. No schema is assumed, and nothing falls
back to a local store. A `--db` or `WICKED_ESTATE_DB` with an uppercase
Postgres scheme is refused the same way (it is never opened as a local path),
and a store variable whose value is not UTF-8 is an error that names it.

Wherever either binary prints a store spec (stdout, stderr, an error, a bus
event, an MCP response), it applies one rule (`display_spec`):

- **Kept as given:**
  - a plain path, even with `@`, `=` or `?` in it
    (`/home/me@corp/graph.db`, `graph.db?mode=ro`);
  - a `sqlite://` spec with no credential (`sqlite://project/graph.db`).
- **Cut to its scheme:** any other `scheme://` URL, whether or not it carries
  credentials. `postgres://user:password@host/db` and
  `postgres://host/db` both print as `postgres://…`, and
  `sqlite://user:password@host/d.db` prints as `sqlite://…`.
- **Replaced by `<store spec not shown: it may carry credentials>`:**
  - a spec whose text before `://` is not a scheme name (`u:p@h://d`);
  - a spec without `://` that starts with a `scheme:` (`file:graph.db`);
  - a spec without `://` that carries a `user:password@`, or a `password=`,
    `passwd=`, `pwd=`, `key=`, `secret=` or `token=` value
    (`host=h user=u password=p`).

When a library error names a spec that is not kept as given, each exact copy of
the spec in it is shown by the same rule. If the error still holds a credential,
or the text after the scheme, its whole detail is replaced by
`<error detail not shown: …>`.

## Database setup

A [Compose example](../deploy/docker-compose.team.yml) defines Postgres 16.
For a disposable test machine, provide `WICKED_PG_PASSWORD` through the
environment and review the published port before starting the service.

```sh
docker compose -f deploy/docker-compose.team.yml up -d
```

Give each repository its own graph schema. Use distinct schemas for memory,
knowledge and cross-store links, which can be shared across several repositories. Every Postgres store spec names its schema as a
`schema` query parameter, and a spec without one is refused (no schema is ever
assumed, and nothing falls back to `public`). The naming rule is `PgSchema::for_store` in the store crate:

| Store | Schema |
|---|---|
| memory, knowledge, xedge (team-wide) | `estate_memory`, `estate_knowledge`, `estate_xedge` |
| any kind for one repo (a graph always is) | `estate_<kind>__<slug>_<hash>`. The repo key is trimmed of whitespace first. `<hash>` is the first 8 hex digits of the SHA-1 of the trimmed key's UTF-8 bytes. `<slug>` keeps the key's ASCII letters and digits, lowercased; every run of other characters (non-ASCII included) becomes one `_`; it is cut to `63 - len("estate_<kind>__") - 9` bytes, then leading and trailing `_` are removed. When nothing is left, the name is `estate_<kind>__<hash>`. |

An explicit name is 1-63 bytes of `[a-z0-9_]`, starts with a letter or `_`,
and does not start with `pg_`. Until the CLI and the MCP server derive the
schema from the store kind and the repo themselves, a team `WICKED_STORE_URL`
names the graph schema as above.

A writable open creates its schema and tables on first use (`CREATE SCHEMA` /
`CREATE TABLE IF NOT EXISTS` in `PostgresStore::open`, serialized across
processes); there is no separate migration step. An open of a store already at
this build's DDL runs no DDL; after a DDL change, the next writable open runs it
once.

**Upgrade maintenance.** A DDL change can rebuild a table. The upgrade that
moves names to hash and head indexes and reads long names whole for text search
(estate#741, #745) rewrites `nodes`: the first writable open after it holds the
table's lock until the rewrite is done, and other processes' reads and writes of
the store wait. Measured on postgres:16: 30.0 s for 102,000 nodes (363 MB);
the time grows with the table. Plan that open, for example one
`wicked-estate stats` on the store, before the team's processes start.

**Known limit: upgrade every seat on a store together; run one build per store**
(Refs #747). A writable open by a build with different DDL runs its own DDL
again. So two builds writing one store take turns rebuilding it, and each turn
can rewrite `nodes` again. An older build's DDL can also fail on rows it could
not have written, such as a name too long for its B-tree on `nodes.name`.

Grants for the app role (a missing grant fails the open and names it; there is
no fallback):

| Step | Needs |
|---|---|
| First create of a schema | `CREATE` on the database. Or an admin creates the schema and makes the app role its owner (`CREATE SCHEMA <name> AUTHORIZATION <app role>`). |
| First create of the tables, and every later DDL upgrade | The app role owns the schema (and so the tables it creates). No database `CREATE`. |

A read-only open
(`PostgresStore::open_readonly`) runs no DDL and writes nothing: it refuses a
schema that is missing a store table, and every transaction it starts is read-only.
It also refuses a store that is not at this build's DDL (its `schema_ddl_sha1` is
absent or different), because this build's queries may need a column the store
lacks. One writable open by this build (for example `wicked-estate stats` on the
store) brings it up to date.
A process keeps one connection pool per team URL (at most 8 connections, idle
ones closed after 60 s), shared by every store it opens there. Statements see
their store's schema only: `search_path` is that schema, then `pg_temp`, without
`public`.
A read-only store's statements run under a `statement_timeout` of 30 s
(`READ_STATEMENT_TIMEOUT`), or the connection's own lower default (for example a
pool URL's `options[statement_timeout]`): a statement on a store that stalls ends
with the error "statement timed out ..." instead of waiting. The bound is per
statement, not per call. Writers go back to the connection's default (none unless
it sets one). Each checkout sets its own value, so a writer never keeps a
reader's.

## Moving local stores into the team store (`wicked-estate migrate`)

Back up the local stores and pause writers before migrating. Index each repository
into its team graph separately. `migrate` handles local memory, knowledge and
cross-store links only. Use the verified store URLs from [setup](#set-up-one-repository).
The commands below change `WICKED_STORE_URL` for one process at a time, keeping
the graph setting intact for the next CLI command.

Run the dry runs first. Replace any non-default local paths. A missing variable
stops that command before it can select the wrong target.

```sh
WICKED_STORE_URL="${WICKED_MEMORY_DB:?Set the memory URL}" wicked-estate migrate memory --from ~/.wicked/memory.db --to-env --dry-run
WICKED_STORE_URL="${WICKED_KNOWLEDGE_DB:?Set the knowledge URL}" wicked-estate migrate knowledge --from ~/.wicked/knowledge.db --to-env --dry-run
WICKED_STORE_URL="${WICKED_XEDGE_DB:?Set the links URL}" wicked-estate migrate xedge --from ~/.wicked/xedge.db --to-env --dry-run
```

Inspect the target schema, row counts and any conflicts in each result. When the
plan matches, repeat each command without `--dry-run`. Finish and verify memory
first, knowledge second and links last. Stop on an error. Only then restart team
writers and check results from another session.

- **Target.** Only `WICKED_STORE_URL`, which must be a `postgres://` URL with
  `?schema=`. Point it at the schema the team MCP server opens for that store
  (`WICKED_MEMORY_DB`, `WICKED_KNOWLEDGE_DB`, `WICKED_XEDGE_DB`). The target opens
  as any writable team store does, so the first run creates the schema (see the
  grants above). Output shows the target as `postgres://… schema <name>`, never
  the URL. A schema named for another store kind under the naming rule is refused.
- **Source.** One local file per run, opened read-only and never written. These
  sources are refused: a store with code-graph rows, a store whose text was
  written before secret redaction (run `wicked-estate redact-store` on it first),
  a store holding the other engine's node kinds, and a store with an embedding
  row that does not decode (copying would drop it). Every row is read in one
  snapshot, so a local server writing the file meanwhile cannot split the copy.
  A memory or knowledge target holding a code graph is refused whatever its
  schema is named. An xedge target is checked by its schema name only (see the
  known limits below).
- **What is copied.** For memory and knowledge: every node of every kind
  (including the `ksource` data-source manifests and the `kapply` approval
  journals), every edge and embedding, each node's symbol epoch, and the epoch
  of each id the source deleted (so a node written again under that id on the
  team store starts past it, and links stamped for the deleted node stay stale;
  a deleted id the target holds a live node under keeps the target's node). The
  copy is one transaction that holds the store's writer lock. Nodes, edges and
  embeddings are inserted only: if one to copy appeared in the target since the
  run read it (knowledge `relate` and `write` take no writer lock), the run
  fails and writes nothing, and the team's row stays as it was. For xedge: every
  plain and typed row with its epochs, read from the source in one snapshot and
  inserted in one transaction, with the same insert-only rule. Rows go in
  batches of 500 per statement, so the lock is held for the data, not one round
  trip per row. memory's `.memext` index is not copied, because a store many
  hosts share keeps none.
- **Order: memory, then knowledge, then xedge.** An approval that was in flight
  locally (a `kapply` journal) is copied as it is. The team MCP server's start-up
  sweep then completes it or rolls it back, by the proposal's state in the team
  memory store. If memory is not there yet, the sweep rolls back approvals that
  were already approved.
- **Conflict rule.** Suppose the target already holds an id. With identical
  content, the row is skipped and counted. With different content (for a node,
  this includes its symbol epoch), the run fails and writes nothing. This also
  applies to a node id the target held before and then deleted. The run lists
  the ids, never the content. A conflicting node's edges and embedding are
  listed as conflicts too. `--on-conflict skip` keeps the target's version of
  each conflicting row, copies none of a skipped node's edges or embedding, and
  copies the rest. Deterministic ids, such as a proposal's, follow the same rule.
- **Re-runs and merges.** A re-run copies nothing and reports each row as
  identical. To merge several engineers' stores, run once per engineer's store
  into the same target: rows they share with identical content are copied once,
  and a row they changed differently is a conflict that stops the second run.
- **Verification.** The run reads the target back. For each section (nodes,
  edges, embeddings, deleted ids; plain and typed xedges), it compares the
  per-kind row counts and a sha256 of the source's rows with the same rows in
  the target. Memory and knowledge are read back inside the transaction, before
  the commit, so a mismatch (another writer changed a row meanwhile) rolls the
  run back. xedge is read back after its commit. `--json` prints the summary as
  one JSON document. Exit codes: 0 copied and verified, 2 conflicts (nothing
  written), 3 the read-back differs (nothing written for memory and knowledge).
  `--dry-run` reports the counts and the conflicts and writes nothing. An absent
  target schema, or one with no tables yet, counts as empty, and the exit code
  is the code the real run would return.
- **Known limits.** Cross-edges to code symbols carry the local graph's symbol
  epoch. A re-indexed team graph starts every symbol at epoch 0, so a link
  whose code epoch was above 0 reads as stale until it is written again. The
  xedge run counts those rows. An xedge target is not checked for what its
  schema holds: a schema named for another store kind is refused, but one with
  another name (a code graph's, say) is opened as given and the xedge tables
  are created in it. Point `WICKED_STORE_URL` at the schema the team MCP server
  opens as `WICKED_XEDGE_DB`.

## Which commands can use a team graph

A `--db` option by itself does not imply Postgres support. Use a separate local
graph when you need a SQLite operation. Avoid passing a team URL to a command
that expects a file.

| Operation | Store to use |
|---|---|
| Regular `index`, `stats`, `query`, `path` and `blast-radius` | SQLite or Postgres. CLI reads may open Postgres for writing. Use a read-only agent server when the connection must stay read only. |
| `index --history`, `--embeddings` or `--force` | [Local SQLite](../crates/wicked-estate/src/main.rs#L1095). |
| `annotate`, `write-batch`, `compact`, `misses`, `fingerprint` and `changed-since` | Local SQLite. See [the command implementations](../crates/wicked-estate/src/main.rs#L3300). |
| `entrypoints`, `leaves`, `dead-code`, `nodes`, `correspond` and `import-telemetry` | Local SQLite. |
| Package links across repositories | Use [`link` on a local project database](cross-repo-links.md). |
| `semantic`, `clusters --weight semantic` and the optional MCP `SemanticSearch` | Local SQLite with compatible vectors. Postgres has no MCP vector search here. |
| `team provision --extensions pg_trgm` | Postgres. Ask the administrator to review permission to install `pg_trgm` first. `stats` reports the resulting search mode. |

## What read-only mode means

- A read-only Postgres connection runs no schema upgrades and writes no reply cache.
  Missing or out-of-date schemas need a writable session first. Plan that session
  with the database owner before rolling out a new version.
- A read-only Postgres memory store refuses `proposal.submit`. A read-only agent
  can submit a pending suggestion to an existing local memory store.
  Neither can approve or reject it through the read-only server.
- A failed memory connection leaves the knowledge tools available. A failed
  knowledge or cross-store connection can disable all three domains.
  Check `initialize` and the `_meta` returned by `tools/list` for the affected store.
- If memory uses Postgres and knowledge stays local, a knowledge proposal cannot
  be approved on that server. Point both stores at the team database to share
  approved knowledge. See [the approval test](../crates/wicked-estate-mcp/tests/postgres_memory_mcp.rs#L439).

## Verifying team mode

Use a disposable Postgres database and a test role. Supply `TEST_POSTGRES_URL`
through the environment. These commands exercise store selection, graph access,
shared memory, read-only behavior and migration. Some tests return early when
the URL is missing. The shell check prevents an accidental empty run.

```sh
: "${TEST_POSTGRES_URL:?Set a disposable test database URL}"
export TEST_POSTGRES_URL
cargo test -p wicked-estate-store --features postgres --test team_runtime
cargo test -p wicked-estate-mcp --features postgres --test postgres_mcp --test postgres_memory_mcp
cargo test -p wicked-estate --features postgres --test migrate_pg_cli
```

Check the [test inventory](whats-tested.md) for the covered behavior and gaps.
A passing local SQLite test alone tells you nothing about shared database permissions.
