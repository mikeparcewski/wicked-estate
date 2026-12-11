# Team store — estate on a shared Postgres

Estate keeps its stores in local SQLite by default, with zero infrastructure. A
team shares one self-hosted Postgres (decision #3) instead, named by one
environment variable:

| Env | Meaning |
|---|---|
| `WICKED_STORE_URL` unset | Zero-infra local stores (SQLite) — **the default**. |
| `WICKED_STORE_URL` set to anything that is not a Postgres URL | The local stores, with a warning that the variable is ignored. |
| `WICKED_STORE_URL=postgres://…?schema=<name>` (or `postgresql://`) | The team store: the shared Postgres code graph. |

Estate reads no runtime profile. `WICKED_RUNTIME` is wicked-crew's
authentication setting (operator ruling D-6, 2026-12-10); estate ignores it,
whatever it holds, so a crew seat's `WICKED_RUNTIME=team` never changes which
store estate opens. A `WICKED_STORE_URL` that does not name Postgres (a
`postgress://` typo, another scheme, a path) is not a team store, the same way
wicked-crew and wicked-garden classify it. It is never ignored silently: the
local store is served with the warning `WICKED_STORE_URL is set but is not a
postgres:// URL; it is ignored and the local store is used`, on the same
surfaces as the warning below.

## Selection rules (estate)

One seam selects the store spec for both binaries, the `wicked-estate` CLI and
the `wicked-estate-mcp` server: `wicked_estate_store::resolve_store_spec` (pure
logic in `resolve_store_spec_from`, unit-tested). It returns the spec plus a
warning. Priority — narrow-explicit beats broad-shared beats the default:

1. **Explicit spec** (`--db <spec>`): the operator named the exact store. A
   crew-style repo-scoped code-graph store stays repo-scoped.
2. **`WICKED_ESTATE_DB`**: estate's own graph pin (trimmed of surrounding
   whitespace).
3. **The team store**, `WICKED_STORE_URL` naming Postgres (trimmed).
4. The caller's default (`.wicked-estate/graph.db`).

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

### Reaching the shared store: no local pin

`--db` and `WICKED_ESTATE_DB` outrank the team store, and the bundled plugin
and the recipes in `docs/mcp-integration.md` pass `--db`. Those launches serve
the local graph and warn. A run that should use the shared store names no
local graph:

```bash
export WICKED_STORE_URL='postgres://…?schema=<name>'
wicked-estate stats                                      # the shared store
WICKED_ESTATE_DB="$PWD/.wicked-estate/graph.db" wicked-estate stats   # local, with a warning
```

For the MCP server, a launch with no local pin serves the shared graph (see
the matrix below). With a local (non-Postgres) `--db` or `WICKED_ESTATE_DB`, it
warns and serves that local store. A Postgres pin, including crew/garden's
identical `WICKED_STORE_URL` + `WICKED_ESTATE_DB` pair, is served from
Postgres without a warning.

## Bring-up: the shared Postgres

```bash
WICKED_PG_PASSWORD=change-me docker compose -f deploy/docker-compose.team.yml up -d

export WICKED_STORE_URL="postgres://wicked:$WICKED_PG_PASSWORD@<host>:5432/wicked_estate?schema=estate_graph__<repo>_<hash>"
```

One team database holds one Postgres schema per store kind (graph, memory,
knowledge, xedge) and per repo. Every Postgres store spec names its schema as a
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

Memory and knowledge cannot be rebuilt from source: memories were witnessed or
told, and knowledge notes and approved proposals were written by hand. One
command copies each local store into its team schema, with nothing lost. Code
graphs are not migrated: index each repo into its team schema instead.

```bash
export WICKED_STORE_URL="postgres://…/wicked_estate?schema=estate_memory"
wicked-estate migrate memory    --from ~/.wicked/memory.db    --to-env --dry-run
wicked-estate migrate memory    --from ~/.wicked/memory.db    --to-env
export WICKED_STORE_URL="postgres://…/wicked_estate?schema=estate_knowledge"
wicked-estate migrate knowledge --from ~/.wicked/knowledge.db --to-env
export WICKED_STORE_URL="postgres://…/wicked_estate?schema=estate_xedge"
wicked-estate migrate xedge     --from ~/.wicked/xedge.db     --to-env
```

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

## What team mode covers today (honest matrix)

| Surface | Team mode | Notes |
|---|---|---|
| `wicked-estate` CLI (index / query / blast-radius / …) | ✅ release binaries; a source build needs `--features postgres` | The `open_store`/`open_store_ext` factory has the PostgresStore arm (ADR-003). The release binaries are built with it (estate#703), and their smoke test opens a live Postgres over TLS. A source build without the feature keeps sqlx out; a resolved `postgres://` spec then errors with "requires the 'postgres' feature". |
| Graph store layer (`GraphStore` contract) | ✅ | Full conformance suite passes against the team-resolved Postgres (`tests/team_runtime.rs`, run by the CI postgres job). Batches are one `READ COMMITTED` transaction — concurrent readers never see a torn batch (locked decision #8, PR #104). |
| `wicked-estate-mcp` server: code graph | ✅ release binaries; a source build needs `--features postgres` | A `postgres://…?schema=<name>` graph spec (from the team store `WICKED_STORE_URL`, `WICKED_ESTATE_DB` or `--db`) is served: every graph handle opens through the store factory, the response cache lives in the graph schema's `cache` table, and `ExportScope` reads one `REPEATABLE READ, READ ONLY` snapshot. `--readonly` opens with `PostgresStore::open_readonly`: no DDL, no schema, no write (the response cache included). A graph spec that does not open (no `?schema=`, a missing schema or a store not at this build's DDL under `--readonly`, a connect failure) is never served empty: every graph tool is refused with the reason, in the `initialize` instructions and the `tools/list` `_meta` too. A team store URL that cannot be used (no `?schema=`, an uppercase scheme) stops the server at startup, before any connection. A local `--db` (the bundled plugin always passes one) or `WICKED_ESTATE_DB` outranks the team store: the server serves that local store and warns on stderr, in the `initialize` instructions and in the `tools/list` `_meta`; so does a set `WICKED_STORE_URL` that does not name Postgres. Known limits on a Postgres graph: `SemanticSearch` is not served (the store keeps embeddings but reports no vector search, and the MCP has no Postgres vector path yet; `tools/list` `_meta` `wicked-estate/semantic` and the refused call say so), and symbol-name misses are not logged (no `search_misses` table on Postgres; `wicked-estate misses` reads a SQLite graph only). |
| `wicked-estate-mcp` server: memory | ✅ release binaries; a source build needs `--features postgres` | A `WICKED_MEMORY_DB=postgres://…?schema=estate_memory` spec opens the memory engine on that schema: no local file and no `.memext` sidecar (consolidation reads the shared store), and every host sees every host's memories. Memory writes that read then write (capture, erase, reinforce, approve, reflect, pack application) are serialized across hosts. `--readonly` opens with `PostgresStore::open_readonly`: no DDL, no schema, no write, so a read-only server cannot take `proposal.submit`. A memory store that does not open refuses the memory and proposal tools with the reason (`initialize` instructions and `tools/list` `_meta` `wicked-estate/memory`); the knowledge tools stay served. With memory on Postgres and knowledge local, a knowledge proposal approval is refused (it would exist on one host only): set `WICKED_KNOWLEDGE_DB` to the team Postgres URL too. |
| `wicked-estate-mcp` server: knowledge, xedge | ✅ release binaries; a source build needs `--features postgres` | `WICKED_KNOWLEDGE_DB` and `WICKED_XEDGE_DB` take `postgres://…?schema=<name>` specs (the team-wide schemas `estate_knowledge` and `estate_xedge`): knowledge opens a `PostgresStore` in its schema, and cross-edges a `PgXedgeStore`. `--readonly` opens both read-only (no DDL; every write refused). A store that does not open (no `?schema=`, a connect failure, a read-only open of a schema with no store) is reported in the `tools/list` `_meta`, the `initialize` instructions and every refused knowledge call, with the password scrubbed, and is never replaced by a local file. While either is down, memory is not served either (`domains_unavailable`). A build without the feature refuses a `postgres://` spec and names the feature. |
| wicked-vault | ❌ fails loud (CLI, pre-I/O) | Only store driver is `store_mode: 'in-repo'` (git-native — itself team-shareable through git). **Follow-up: a server-backed driver behind the `store_mode` seam.** |
| wicked-ledger | ❌ fails loud (`createDomainStore`) | JSON + better-sqlite3, no shared-store driver. **Follow-up: a Postgres driver behind `createDomainStore()`.** |
| wicked-bus | stays local | The product is single-host. A PostgresBus cross-host transport is a future idea, closed until a multi-host team runtime is planned (wicked-bus#68; the go/no-go spike was wicked-bus#58). |

## Verifying team mode

The functional gate: the same estate operations that define the local
contract pass against a real Postgres through the selection seam.

```bash
# spin up any Postgres (the compose file above, or CI's service container)
TEST_POSTGRES_URL=postgres://<user>:<password>@localhost:5432/estate_test \
  cargo test -p wicked-estate-store --features postgres
```

This runs the PG conformance suite, the torn-read concurrency regression, and
`team_runtime.rs` (store selection → factory → full conformance). The MCP
server's binary tests against a live Postgres (a database of their own):

```bash
TEST_POSTGRES_URL=postgres://<user>:<password>@localhost:5432/estate_mcp \
  cargo test -p wicked-estate-mcp --features postgres --test postgres_mcp
```

## Identity note

The team store shares state across engineers; the actor/identity contract
(OAuth/OIDC for humans + workload tokens for agents, decision #6) is the
other half of Phase 8 and is enforced at the crew API + foundation writes —
not by this seam.
