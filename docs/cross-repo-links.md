# Cross-repo links

Use a new local SQLite project database. It can hold several repositories, each indexed with its own label
(`wicked-estate index <repo> --db project.db --repo <label>`). Each repo's edges resolve inside that
repo only. `wicked-estate link` adds the links between repos, and `blast-radius` reports them as
**crossings**, each with its evidence.

```sh
wicked-estate index ../api --db project.db --repo api
wicked-estate index ../studio --db project.db --repo studio
wicked-estate index ../core --db project.db --repo core
wicked-estate link --db project.db --project web --labels api,studio,core   # link the members
wicked-estate link --db project.db --project web --status                   # generation + staleness
wicked-estate blast-radius api/packages/api-types/index.d.ts --db project.db --json
```

Replace the sample checkout paths and provider file with your own. Keep each label
consistent when you index again. Run `link` after indexing a changed member and
read the `--status` output before trusting the result. The [integration test](../crates/wicked-estate/tests/xrepo_link.rs#L193)
shows how a package link changes when the evidence changes.

## What links today

File-level **package imports**: a file in one repo imports a package that another member repo
provides. The link goes from the importing file to the provider's entry file. Supported:

| Ecosystem | Consumer declares | Provider is |
|---|---|---|
| npm | `dependencies` / `devDependencies` / `peerDependencies` / `optionalDependencies` (incl. `npm:` aliases), npm and pnpm workspaces | a `package.json` `name`; entry from `exports` (subpaths too; when `exports` exists it is the only way in), else `types`, `typings`, `module`, `main` |
| cargo | `[dependencies]` tables (incl. `package =` renames, `{ workspace = true }` with its path read from the workspace root, target tables) | a `[package]`; imported by its `[lib] name`; entry `[lib] path` or `src/lib.rs` |
| python (PEP 621) | `[project] dependencies`, `optional-dependencies`, poetry dependencies; `[tool.uv.sources]` paths for dependencies declared there (a source alone declares nothing) | `[project] name`; import names = its top-level packages |

Go waits for a later slice.

This is a file-level import relationship. It cannot tell you that an HTTP client,
message consumer or shared table depends on a particular function. Check those
relationships separately. A version difference is a text comparison after removing
a leading `^`, `~` or `=`. Inspect the declared range and installed version yourself.
See [the comparison](../crates/wicked-estate-resolve/src/link.rs#L2234).

## Evidence for a provider

A link needs evidence for the provider. Every link names the matching rule
(`link.identity`):

1. **path**: `file:` or `link:` specs (the lockfile, when it links the dependency, must agree), a
   `workspace:` spec naming a member of the consumer's workspace (`workspaces` in the root
   `package.json`, or `pnpm-workspace.yaml`), a cargo `path =`, a uv/poetry `path`, or an npm
   lockfile entry that links a local package of that name.
2. **git-source**: the spec's and the lockfile's git URLs (both, when both are present, and they
   must agree) equal the provider repo's recorded git remote. npm installs a git dependency from the
   repository's top-level package, so only that package can be the provider.
3. **registry-source** (npm): the lockfile resolves the dependency to a registry tarball; the
   *installed* `node_modules/<pkg>/package.json` has that package's name and version and names the
   provider's repository (and `repository.directory`, compared against the provider's position in
   its work tree); and the installed-tree record (`node_modules/.package-lock.json`) has the same
   `version`, `resolved` and `integrity`. Without that record the link is
   `registry-source(version-only)`, at lower confidence; a record without an entry for the package
   is a stale install, never a link. The installed manifest and the lockfile entries are read when
   the consumer is indexed (a lockfile is often too large for the index to keep), confined to the
   checkout and redacted like any manifest.

Repository URLs compare as `host/path`: `github.com` and `bitbucket.org` repositories are exactly
`owner/repo`; every other host keeps the whole path (GitLab subgroups differ).

Anything else is a **possible** item, never an edge. Each one is reported with its candidates:

| Reason | Meaning |
|---|---|
| `dep:provider-unverified` | declared, a provider with that name exists, nothing proves it is that one |
| `dep:provider-ambiguous` | the evidence matches more than one provider |
| `dep:provider-contradicted` | the evidence names a different repository |
| `dep:undeclared` | imported but not declared by the importing package: never linked |
| `link:entry-unmapped` | provider proven, but its entry is not an indexed file. A `dist/*.d.ts` entry is mapped back to source only when the `build` script is one plain `tsc` (optionally after output cleanup), read through the config it names (`-p`/`-b`, else `tsconfig.json`; `extends` paths resolved where they are written; no `rootDir` means the sources' common directory); a bundler, a second compile, another npm script or an output-moving flag is not mapped |
| `dep:override` | npm `overrides` / yarn `resolutions` replace the package with an alias, path or git source |
| `dep:patched` | cargo `[patch]` / `[replace]` swaps the dependency's source |

Every possible item also says **why** in one line a person can act on (`registry: no installed
manifest recorded at index time`, `workspace: no workspace member of that name`, ...): `link --json`
lists them under `possible`, and text mode prints them.

## In answers

Run `wicked-estate blast-radius <symbol> --db project.db --json` or call the MCP tool `BlastRadius`. Look for these fields in the answer.

- `crossings`: the traversed links between two repos, shallowest first, at most 20
  (`crossings_total` counts all, `crossings_truncated` says when some are not listed), each with
  `from`/`to` repos and the evidence (`ranks: ["package-manifest"]`, `identity`, `package`,
  `ecosystem`, `confidence`, `skew`, versions). Only edges the walk admitted count; an import
  placeholder shared by two repos is never a crossing.
- `via` on every dependent: an array of `{id, kind}` edges from that row to starts or returned
  rows exactly one hop closer to the target, using the smallest depths across all matching starts.
  Every walked dependency kind participates, including `contains`; `kind` has the wire form of
  `path --json` hops (`"calls"`, `{"other": "<tag>"}`). Edges to import-transit files excluded from
  the rows are omitted because a client cannot place those files. Edges are deduped, sorted by kind
  then target id, and capped at 3 per row; `via_omitted` counts additional edges.
  Both keys are always present (`[]` and `0` when there are no such edges). Paging retains the same
  edges as the full answer; an inner row can appear on another page.
- `via_crossing` on each dependent reached through one (from the walk that reached it at its
  smallest depth), and `via_crossing_omitted` when that crossing is past the listed cap.

The CLI command `wicked-estate path <from> <to> --db project.db --json` and the MCP tool `Path` return `crossings` for hops between repositories.

CLI `blast-radius --json` and `path --json`, and MCP `BlastRadius` and `Path`, also carry `link`:
per project, its `generation`, whether it is
`stale` (a member was re-indexed, removed, is mid-index or failed, the last link errored or was
refused, or the linker or its rules changed) and which labels moved, plus `coverage`: per member,
links in and out, package imports considered, manifests read, and counts of what could not be linked
by reason (`link --status --json` lists the packages), plus `last_error`. An available store with
no linked projects carries `link: []`; a transport without a store handle omits the key. MCP
measures this state after the response cache on every answer, so cache hits still report moved
member indexes and emit a `LINK-STALE` warning with the relink command. MCP reserves 1,500 bytes
for the compact link state and its `LINK-STALE` / `LINK` diagnostics together. When they do not fit,
member coverage entries are dropped from the end of the longest list first, then stale labels, and
then a `last_error` longer than 200 bytes as a JSON string (escapes counted) is cut to fit. `coverage_omitted` and
`stale_labels_omitted` count the dropped entries, `last_error_truncated` marks the cut error, and a
diagnostic points to `wicked-estate link --project <p> --status --json` for the full lists. The
relink command names the project's members that are still in the graph, shell-quoted. A value too
long to echo (a deep `--db` path, a long project id) is replaced by a quoted placeholder such as
`'<graph.db>'`, which `link` refuses rather than runs. CLI
`blast-radius --json` and `path --json` carry the same bounded form with a larger bound, half of the
25,000-character CLI page (about 50 members), because crew reads every member's coverage from it.
Project state is retained even when those fixed fields alone exceed the bound.

A link edge's own confidence is its identity rule's (`path`, `git-source`, `registry-source` 0.75;
`registry-source(version-only)` 0.6).

## Writers

On a local graph, each of these write commands (`index`, `watch` for each index pass, `scip`, `evidence`, `tfstate`,
`import-telemetry`, `annotate`, `supports retract`, `compact`, `link`, `redact-store`) takes
`<db>.writer.lock`, named after the database's canonical path, so two spellings of one file share
it. A second writer waits, by default up to 120 s (`WICKED_ESTATE_WRITER_WAIT_SECS`), and then
refuses with `WRITER-BUSY`. `link` publishes its links and their validation record in one
transaction: a failure leaves the previous generation and its record intact. An unchanged input
relinks as `replayed`, which writes only the validation record. A member whose last index did not
complete is reported `incomplete`; the run then publishes nothing and the project reads stale until
that member's index completes and `link` runs again.

One project per database: `link` refuses a second project id in a database already linked as
another one. A store backend that cannot list parked imports (Postgres today) refuses `link`
instead of publishing an empty generation.

`cross-graph` is deprecated. It compares names across separate databases and cannot establish package identity.
