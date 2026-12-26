# Releasing wicked-estate to crates.io

`cargo install wicked-estate` works only after the workspace is published to crates.io. This is a
multi-crate workspace, so the crates must be published **in dependency order** (a crate can't be
published until the crates it depends on already exist on crates.io at the pinned version).

> ⚠️ **crates.io publishes are irreversible.** A published version can be *yanked* (hidden from new
> resolution) but **never deleted**. Double-check before you run this. Bump the version first.

## Prerequisites

> CI releases (tag push → `.github/workflows/publish.yml`) authenticate via crates.io
> **Trusted Publishing (OIDC)** — a short-lived token is minted per run and revoked after; no
> long-lived API token secret is involved. The token prerequisites below apply to manual local
> publishes only.

1. A crates.io account + an API token with publish scope: <https://crates.io/settings/tokens>
2. `cargo login <token>` (once per machine).
3. All crate names are claimed/available under the `wicked-estate` / `wicked-estate-*` namespace
   (verified: `wicked-estate` and every `wicked-estate-*` lib are free; the short `we-core` name was
   already taken on crates.io, which is why the libs are namespaced under the brand).

## 1. Bump the version

All crates share one version via `[workspace.package]` in the root `Cargo.toml`:

```toml
[workspace.package]
version = "0.0.1"   # bump this (semver) before every release
```

Internal deps are pinned to this version (`{ path = "...", version = "0.0.1" }`), so cargo rewrites
them to plain `version` deps on publish. Keep them in sync with the workspace version.

> ⚠️ `.github/workflows/release.yml` does **not** sync the per-crate pins in
> `crates/*/Cargo.toml` — its bump step (`scripts/bump_workspace_version.py`) rewrites only the root `Cargo.toml`, and there only `[workspace.package]` and the `wicked-estate-*` pins. Do not dispatch it for a
> minor bump unless its `version_pins` guard step is present and green; bump the pins manually on a
> branch first. Drifted pins fail publish **mid-sequence** (caret semantics: `^0.14.2` excludes
> `0.15.0`), after leaf crates are already irreversibly published. The guard test is
> `crates/wicked-estate/tests/version_pins.rs`.

### 1b. Sync the Claude-plugin manifest

`plugins/wicked-estate/.claude-plugin/plugin.json` carries its **own** `"version"` field, outside
Cargo's reach — no cargo command bumps it, and it shipped `0.13.1` across the 0.14.x/0.15.0
releases because this step didn't exist. Set it to the same version as `[workspace.package]` in
the same change:

```jsonc
// plugins/wicked-estate/.claude-plugin/plugin.json
"version": "0.0.1"   // must equal the workspace version
```

Set the plugin's `"version"` in `.claude-plugin/marketplace.json` to the same value; `release.yml` does not bump it.

Two mechanisms keep this from regressing:

- `.github/workflows/release.yml` bumps the manifest alongside `Cargo.toml` and stages it into the
  release commit.
- The guard test `crates/wicked-estate/tests/plugin_manifest_version.rs` (same pattern as
  `version_pins.rs`) fails `cargo test --workspace` — the CI gate on every PR — and the release
  workflow's guard step whenever the manifest and the workspace version disagree.

A manual/local release must bump the manifest by hand (this step); the guard makes forgetting it a
red build, not a silent drift.

## 2. Validate the leaf crate (optional)

`cargo publish --dry-run` only fully works for the dependency-free leaf, because dependent crates
can't verify against not-yet-published deps:

```sh
cargo publish -p wicked-estate-core --dry-run
```

## 3. Publish (dependency order)

Use the script — it publishes in topological order and waits for index propagation between crates:

```sh
./scripts/publish.sh             # real publish
./scripts/publish.sh --dry-run   # validates the leaf; dependents only validate at real publish (their deps must be on crates.io first)
```

The order (deps before dependents):

```
wicked-estate-tree-sitter-rpg   # vendored RPG grammar (dep of -extract)
wicked-estate-core
wicked-estate-store
wicked-estate-extract
wicked-estate-rank
wicked-estate-resolve
wicked-estate-retrieve
wicked-estate          # the CLI binary crate (this is what `cargo install wicked-estate` fetches)
wicked-estate-mcp
```
(`wicked-estate-bench` is internal tooling — marked `publish = false`, not published.)

### Alternative: cargo-workspaces

[`cargo-workspaces`](https://crates.io/crates/cargo-workspaces) automates ordered workspace publishing:

```sh
cargo install cargo-workspaces
cargo workspaces publish --from-git    # resolves order + version bumps for you
```

## 4. After publishing

```sh
cargo install wicked-estate                      # CLI
cargo install wicked-estate --features model2vec # + static semantic search
cargo install wicked-estate-mcp                  # MCP server (separate binary)
```

## 5. Prebuilt binaries (GitHub Release assets)

A `v*` tag also produces prebuilt binaries (wicked-estate#360). `publish.yml` calls
`.github/workflows/binaries.yml` in parallel with the crates.io publish:

- **Five targets.** `aarch64-apple-darwin` (macos-latest, arm64; `MACOSX_DEPLOYMENT_TARGET=11.0`, so the C code and
  the binary both target macOS 11 whatever SDK the image ships), `x86_64-apple-darwin` (macos-15-intel),
  `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (built inside `manylinux_2_28`, so
  the glibc floor is 2.28), and `x86_64-pc-windows-msvc` (static CRT, checked with
  `dumpbin /dependents`).
- **Each leg** builds `wicked-estate` and `wicked-estate-mcp` with the default features plus
  the Postgres backend (`--release --locked --features wicked-estate/postgres,wicked-estate-mcp/postgres`,
  estate#703; `gate-os` builds the same). It packages them with `scripts/package-binary.py` into
  `wicked-estate-<version>-<target>.tar.gz` (`.zip` on Windows, with `LICENSE`, `NOTICE` and
  `README.md`), extracts that archive into a fresh directory, and runs
  `scripts/smoke-binary.py` against the extracted copy before uploading. The smoke test checks four things: `--version` is exact; `index` +
  `stats --json` on `scripts/smoke-fixture` (Rust, TypeScript, Python, and VBScript from a
  vendored C grammar) gives nodes and `calls` edges; `blast-radius` finds the known dependent;
  and `wicked-estate-mcp` answers `initialize` + `tools/list` with the tool count `AGENTS.md`
  states. It also checks that `stats --db postgres://…` on a closed port fails to connect rather
  than refusing the scheme (the Postgres backend is built in). A leg that fails uploads nothing.
- **The Linux archives** are smoke-tested again inside clean `rockylinux:8`, `rockylinux:9` and
  `debian:12` containers with no Rust toolchain (the `clean-linux` job). There the smoke also
  runs `index`, `stats`, the grammar reads and `blast-radius` against a throwaway `postgres:16`
  that accepts TCP only over TLS (`hostssl`), through a `sslmode=require` URL, and fails if the
  URL's password reaches any output.
- **`registry`** runs after `publish`. It uses `scripts/publish.sh --list` to get every
  publishable crate in dependency order, then polls crates.io's sparse index every 30 seconds
  for the tag's version with `yanked == false`. It fails after 15 minutes if any crate is
  still unavailable. Re-run failed jobs or dispatch the tag; `publish.sh` skips published crates.
- **`github-release`** needs `registry` *and* every binaries leg. It fails unless all five
  archives are present, writes `SHA256SUMS`, records a build-provenance attestation per archive,
  and creates a **draft** Release with notes from CHANGELOG. An existing Release, draft or
  published, keeps its state and notes. Assets are always uploaded with `--clobber`.

**After JOURNEY CERTIFIED**, the operator/coord publishes the draft and sets Latest through
the local, hook-guarded `gh` path:

```sh
gh release edit <tag> --repo mikeparcewski/wicked-estate --draft=false --latest
```

CI never publishes the draft or sets Latest. Between the tag push and this command,
`releases/latest` keeps serving the previous certified release to `wicked-installer`.
The new draft carries all five archives and `SHA256SUMS`; its assets are not public until
the draft is published.

**Recovery.** A `workflow_dispatch` of `publish.yml` with an existing tag rebuilds the binaries
and re-uploads any missing asset idempotently. `publish.sh` skips crates already on crates.io,
so a dispatch never republishes. Run the dispatch **from the tag itself** ("Use workflow from:
<tag>"). The provenance attestation names the ref the run started from, so `github-release`
refuses a dispatch started on `main`. A crates-only recovery from `main` still works. Runs for
one tag are serialized (`concurrency`, never cancelled), so overlapping dispatches cannot mix
archives and `SHA256SUMS`. Each leg smoke-tests the archive extracted into a fresh directory,
which is exactly what ships.
Recovery after publication still replaces assets with `--clobber` (the existing #360 behavior).

**Dry run.** A pull request that changes `binaries.yml`, `publish.yml` or the packaging scripts
runs the whole `binaries.yml` matrix, including the clean-container smoke, without releasing
anything. Every PR also runs `gate-os` (`ci.yml`), which builds release binaries on macOS and
Windows and smoke-tests them. Its macOS leg (check name `gate-os (macos-latest)`) builds
`x86_64-apple-darwin` on `macos-15-intel` for a pull request, and `aarch64-apple-darwin` on
`macos-latest` for the push to `main`, so an arm64-only regression shows up on main after the merge.

## Notes

- The `fastembed` / `model2vec` features pull heavy optional deps (ONNX runtime, model downloads) and
  are **off by default**, so the published default build stays slim.
- The vendored RPG grammar (`crates/wicked-estate-extract/vendor/tree-sitter-rpg`) is a path dependency
  excluded from the workspace; confirm it packages correctly (`cargo publish -p wicked-estate-extract
  --dry-run` after core is live) — vendored grammar source is committed, its `target/` is gitignored.
