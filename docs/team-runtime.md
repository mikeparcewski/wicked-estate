# WICKED_RUNTIME — the foundation runtime profile

The wicked foundation packages (wicked-estate, wicked-vault, wicked-ledger,
wicked-bus) flip together on one environment switch:

| Env | Meaning |
|---|---|
| `WICKED_RUNTIME=local` (or unset) | Zero-infra local stores (SQLite / in-repo files) — **the default**. |
| `WICKED_RUNTIME=team` | Self-hosted shared Postgres (decision #3), named by `WICKED_STORE_URL=postgres://…` |

Any other `WICKED_RUNTIME` value is an **error** when the profile picks the
store — a typo must never silently fall back to a local store in a deployment
that believes state is shared. With an explicit `--db`, the value is reported
in a warning instead (see rule 1 below).

## Resolution rules (estate)

One seam resolves the store spec for both binaries, the `wicked-estate` CLI
and the `wicked-estate-mcp` server:
`wicked_estate_store::resolve_store_spec` (pure logic in
`resolve_store_spec_from`, unit-tested). It returns the spec plus a warning.
Priority — narrow-explicit beats broad-profile beats ambient:

1. **Explicit spec** (`--db <spec>`): the operator named the exact store.
   Profiles never override it — a crew-style repo-scoped code-graph store
   stays repo-scoped under any profile. It is never silent, though: under
   `WICKED_RUNTIME=team`, an explicit store that is not `postgres://` (or
   `postgresql://`) is served
   with a **warning** that this process uses a local store, not the shared one
   (wicked-estate#725). The CLI prints it on stderr. The MCP server prints it on
   stderr and also puts it in the `initialize` instructions and the
   `tools/list` `_meta` (`wicked-estate/store`), so the agent sees it too. The
   same applies
   when `--db` is given with an unrecognized `WICKED_RUNTIME` value: the store
   is served and the value is reported. Without `--db`, that value is an error.
2. **`WICKED_RUNTIME=team`** → `WICKED_STORE_URL` (must be `postgres://` /
   `postgresql://`; missing or non-postgres is a loud error). The profile
   overrides an ambient `WICKED_ESTATE_DB` — that is the point: one switch
   retargets the foundation coherently.
3. **`WICKED_ESTATE_DB`** — the ambient local override (unchanged behavior).
4. The caller's default (`.wicked-estate/graph.db`).

Under `local`, a set-but-unused `WICKED_STORE_URL` is inert (shared shell
profiles may export it permanently).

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

A `WICKED_RUNTIME` value that is not a plain name is not echoed.

When a library error names a spec that is not kept as given, each exact copy of
the spec in it is shown by the same rule. If the error still holds a credential,
or the text after the scheme, its whole detail is replaced by
`<error detail not shown: …>`.

### Reaching the shared store: name the local graph in the environment, not `--db`

`--db` outranks the team profile, and the bundled plugin and the recipes in
`docs/mcp-integration.md` pass it. A team user who wants the shared store
names the local graph through `WICKED_ESTATE_DB` instead, which sits below the
profile. `WICKED_RUNTIME=team` with `WICKED_STORE_URL` then wins, and a local
run keeps the same graph:

```bash
export WICKED_ESTATE_DB="$PWD/.wicked-estate/graph.db"   # local runs use this
export WICKED_RUNTIME=team                               # team runs use the URL
export WICKED_STORE_URL=postgres://…?schema=<name>
wicked-estate stats                                      # the shared store
```

For the MCP server, the env form serves the shared graph (see the matrix
below). With `--db`, it warns and serves the local store.

## Bring-up: the shared Postgres

```bash
WICKED_PG_PASSWORD=change-me docker compose -f deploy/docker-compose.team.yml up -d

export WICKED_RUNTIME=team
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
  A target holding a code graph is refused whatever its schema is named.
- **What is copied.** For memory and knowledge: every node of every kind
  (including the `ksource` data-source manifests and the `kapply` approval
  journals), every edge and embedding, each node's symbol epoch, and the epoch
  of each id the source deleted (so a node written again under that id on the
  team store starts past it, and links stamped for the deleted node stay stale;
  a deleted id the target holds a live node under keeps the target's node). The
  copy is one transaction that holds the store's writer lock. Edges and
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
- **Known limit.** Cross-edges to code symbols carry the local graph's symbol
  epoch. A re-indexed team graph starts every symbol at epoch 0, so a link
  whose code epoch was above 0 reads as stale until it is written again. The
  xedge run counts those rows.

## What team mode covers today (honest matrix)

| Surface | Team mode | Notes |
|---|---|---|
| `wicked-estate` CLI (index / query / blast-radius / …) | ✅ release binaries; a source build needs `--features postgres` | The `open_store`/`open_store_ext` factory has the PostgresStore arm (ADR-003). The release binaries are built with it (estate#703), and their smoke test opens a live Postgres over TLS. A source build without the feature keeps sqlx out; a resolved `postgres://` spec then errors with "requires the 'postgres' feature". |
| Graph store layer (`GraphStore` contract) | ✅ | Full conformance suite passes against the team-resolved Postgres (`tests/team_runtime.rs`, run by the CI postgres job). Batches are one `READ COMMITTED` transaction — concurrent readers never see a torn batch (locked decision #8, PR #104). |
| `wicked-estate-mcp` server: code graph | ✅ release binaries; a source build needs `--features postgres` | A `postgres://…?schema=<name>` graph spec (from the team profile, `WICKED_ESTATE_DB` or `--db`) is served: every graph handle opens through the store factory, the response cache lives in the graph schema's `cache` table, and `ExportScope` reads one `REPEATABLE READ, READ ONLY` snapshot. `--readonly` opens with `PostgresStore::open_readonly`: no DDL, no schema, no write (the response cache included). A graph spec that does not open (no `?schema=`, a missing schema or a store not at this build's DDL under `--readonly`, a connect failure) is never served empty: every graph tool is refused with the reason, in the `initialize` instructions and the `tools/list` `_meta` too. A team profile with a missing or non-Postgres `WICKED_STORE_URL` still stops the server at startup. An explicit `--db` (the bundled plugin always passes one) outranks the profile: the server serves that store and warns on stderr, in the `initialize` instructions and in the `tools/list` `_meta`. Known limits on a Postgres graph: `SemanticSearch` is not served (the store keeps embeddings but reports no vector search, and the MCP has no Postgres vector path yet; `tools/list` `_meta` `wicked-estate/semantic` and the refused call say so), and symbol-name misses are not logged (no `search_misses` table on Postgres; `wicked-estate misses` reads a SQLite graph only). |
| `wicked-estate-mcp` server: knowledge, xedge | ✅ release binaries; a source build needs `--features postgres` | `WICKED_KNOWLEDGE_DB` and `WICKED_XEDGE_DB` take `postgres://…?schema=<name>` specs (the team-wide schemas `estate_knowledge` and `estate_xedge`): knowledge opens a `PostgresStore` in its schema, and cross-edges a `PgXedgeStore`. `--readonly` opens both read-only (no DDL; every write refused). A store that does not open (no `?schema=`, a connect failure, a read-only open of a schema with no store) is reported in the `tools/list` `_meta`, the `initialize` instructions and every refused knowledge call, with the password scrubbed, and is never replaced by a local file. While either is down, memory is not served either (`domains_unavailable`). A build without the feature refuses a `postgres://` spec and names the feature. |
| `wicked-estate-mcp` server: memory | ❌ local SQLite | `WICKED_MEMORY_DB` still opens a SQLite file (default `~/.wicked/memory.db`) beside a team graph. **Follow-up: its Postgres home (team mode, memory).** |
| wicked-vault | ❌ fails loud (CLI, pre-I/O) | Only store driver is `store_mode: 'in-repo'` (git-native — itself team-shareable through git). **Follow-up: a server-backed driver behind the `store_mode` seam.** |
| wicked-ledger | ❌ fails loud (`createDomainStore`) | JSON + better-sqlite3, no shared-store driver. **Follow-up: a Postgres driver behind `createDomainStore()`.** |
| wicked-bus | stays local | The product is single-host. A PostgresBus cross-host transport is a future idea, closed until a multi-host team runtime is planned (wicked-bus#68; the go/no-go spike was wicked-bus#58). |

## Verifying team mode

The functional gate: the same estate operations that define the local
contract pass against a real Postgres through the profile seam.

```bash
# spin up any Postgres (the compose file above, or CI's service container)
TEST_POSTGRES_URL=postgres://<user>:<password>@localhost:5432/estate_test \
  cargo test -p wicked-estate-store --features postgres
```

This runs the PG conformance suite, the torn-read concurrency regression, and
`team_runtime.rs` (profile resolution → factory → full conformance). The MCP
server's binary tests against a live Postgres (a database of their own):

```bash
TEST_POSTGRES_URL=postgres://<user>:<password>@localhost:5432/estate_mcp \
  cargo test -p wicked-estate-mcp --features postgres --test postgres_mcp
```

## Identity note

The team profile shares state across engineers; the actor/identity contract
(OAuth/OIDC for humans + workload tokens for agents, decision #6) is the
other half of Phase 8 and is enforced at the crew API + foundation writes —
not by this seam.
