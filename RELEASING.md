# Releasing wicked-estate to crates.io

`cargo install wicked-estate` gets the CLI from crates.io. `wicked-installer`
uses the prebuilt download in the latest public GitHub release. The two
channels can show different versions while the GitHub release is a draft.

## Prerequisites

Work in a clean checkout. Record the commit, version, planned tag, packages
and expected downloads. Get release approval before pushing a tag, running a
release workflow or publishing manually. Treat a published crate version as
permanent. A yank can keep a version out of new resolutions.

CI uses crates.io trusted publishing (OIDC). For an approved manual release,
check permissions for each package and use `cargo login` at its prompt.
Manage credentials at <https://crates.io/settings/tokens>. Keep tokens out
of commands, logs and release records.

## 1. Bump the version

Set `[workspace.package].version` in the root `Cargo.toml`. Check internal
path dependencies in both the root and member manifests. Cargo uses version
requirements when resolving those dependencies from the registry. A stale
requirement can stop publication after earlier packages are already public.

The helper `scripts/bump_workspace_version.py` changes the workspace version
and internal path dependency requirements in the root manifest. Review the
member manifests separately. Vendored grammars have their own versions.

### 1b. Sync the Claude-plugin manifest

Match both entries to the workspace version.

- `plugins/wicked-estate/.claude-plugin/plugin.json` supplies the installed plugin.
- `.claude-plugin/marketplace.json` advertises the plugin in the catalog.

Check them and the crate requirements from the full repository.

```sh
cargo test -p wicked-estate --test version_pins
cargo test -p wicked-estate --test plugin_manifest_version
```

The manual `.github/workflows/release.yml` workflow runs these guards.
It updates the root manifest, lockfile and plugin manifest. Prepare any
marketplace and member updates before relying on it. Its last step can push
to `main` and push the version tag. Check that the separate publication
workflow ran on the intended tag before counting anything as published.

## 2. Validate the leaf crate (optional)

Check the first workspace library before publishing. It has external
dependencies. A dry run for a later library can fail until the new versions
of its internal dependencies are available.

```sh
cargo publish -p wicked-estate-core --dry-run
```

## 3. Publish (dependency order)

The [publish script](scripts/publish.sh) defines the order, checks Cargo metadata for
packages excluded from publication and reads the vendored grammar versions from
their own manifests. For an inventory without uploading, run the following from
the workspace root.

```sh
bash scripts/publish.sh --list
bash scripts/publish.sh --list-versions
```

Check the list at the intended tag. It includes grammar packages, shared types,
memory and knowledge components, graph libraries and the two programs. The bench
package stays out. The [publish workflow](.github/workflows/publish.yml) uses
the version list to check registry availability.

`bash scripts/publish.sh --dry-run` calls Cargo with `--dry-run --no-verify`.
It can need registry access and can continue after a package command fails.
Read each diagnostic. A successful script exit alone cannot establish that
dependent crates resolve or that the distributed code builds.

**Running the script without an option publishes packages.** It permits a dirty
working tree and handles already uploaded versions. Use the approved release
checkout and review the exact contents before any publication. Check the tag
and registry state before retrying a partial publish.

## 4. After publishing

The registry job gets a `name=version` pair for each publishable package
from `--list-versions`. Only the CLI's version is compared directly with
the tag after removing the leading `v`. The job checks the sparse index for
each listed version with `yanked == false`. It waits 30 seconds between
unsuccessful passes and has a 15-minute limit. Check the named packages if
this step fails. Some uploads may already be public.

Once the registry has the versions you need, try a clean install and check
the version each command reports. For a specific release, add
`--version "=X.Y.Z"` with its actual number to each install command.

```sh
cargo install wicked-estate                      # CLI
cargo install wicked-estate --features model2vec # + static semantic search
cargo install wicked-estate-mcp                  # MCP server (separate binary)
```

## 5. Prebuilt binaries (GitHub Release assets)

On a `v*` tag, `publish.yml` calls `.github/workflows/binaries.yml`
in parallel with publication to crates.io.

- **Five targets.** `aarch64-apple-darwin` (macos-latest) and
  `x86_64-apple-darwin` (macos-15-intel) target macOS 11.0. The other three are
  `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (built inside `manylinux_2_28`, so
  the glibc floor is 2.28), and `x86_64-pc-windows-msvc` (static CRT, checked with
  `dumpbin /dependents`).
- **Each leg** builds `wicked-estate` and `wicked-estate-mcp` with the default features plus
  the Postgres backend (`--release --locked --features wicked-estate/postgres,wicked-estate-mcp/postgres`).
  The workflow uses `scripts/package-binary.py` to put both programs in
  `wicked-estate-<version>-<target>.tar.gz` (`.zip` on Windows) with the
  license, notice and README. It extracts the archive into a fresh directory
  and runs `scripts/smoke-binary.py` there. Before upload the test checks the
  version, indexes the multilingual fixture and checks the graph and a
  known dependent. It compares the MCP tool count with `AGENTS.md`, checks
  both programs for a test-only fixture marker and verifies that a Postgres
  connection attempt reaches the driver. The closed-port test can show that
  the driver is present. The clean Linux runs below also use a live server.
- **The Linux archives** are smoke-tested again inside clean `rockylinux:8`, `rockylinux:9` and
  `debian:12` containers with no Rust toolchain (the `clean-linux` job). There the smoke also
  runs `index`, `stats`, the grammar reads and `blast-radius` against a throwaway `postgres:16`
  that accepts TCP only over TLS (`hostssl`), through a `sslmode=require` URL, and fails if the
  URL's password reaches any output.
- **`registry`** checks every manifest version after `publish` as described
  above. A successful binary build alone cannot open a GitHub release.
- **`github-release`** needs `registry` *and* every binaries leg. It fails unless all five
  archives are present, writes `SHA256SUMS`, records a build-provenance attestation per archive,
  and creates a **draft** GitHub release. It uses the changelog entry
  when available. An existing release keeps its state and notes.

**Review the draft.** Check the tag, release notes, five archives, checksums
and provenance against the approved build. The following read-only command
expects `TAG` to contain the reviewed version tag, including its leading `v`.

```sh
gh release view "${TAG:?set TAG to the reviewed tag}" --repo mikeparcewski/wicked-estate --json tagName,isDraft,assets
```

CI leaves a new GitHub release in draft. The installer keeps using the
previous public download. Only an authorized maintainer may publish the
draft and set it as Latest after the required tests, package verification
and approvals. Confirm the installer can see the intended files afterwards.

**Recovery.** First identify which outputs already exist. Check registry
versions, download names and hashes before deciding which step to repeat.

- If only registry visibility timed out, recheck the index and the failed
  job first. The publish script recognizes already-uploaded versions.
- A full manual dispatch of `publish.yml` rebuilds the archives. For release
  assets both the workflow ref and the `ref` input must identify the same
  existing tag. Running from `main` can still publish crates before the
  GitHub release step refuses a mismatched ref.
- The upload uses `--clobber` for **all five archives and `SHA256SUMS`**.
  This can replace existing files even on a public release. Stop for
  review before any replacement. Recheck the complete set and its
  provenance afterwards. Serialization per tag prevents overlapping runs,
  but a partial upload can still leave a mixed set.

**Review before release.** Pull requests that change `binaries.yml`,
`publish.yml`, the packaging or smoke script, or the smoke fixture exercise
this matrix without publishing. In `ci.yml`, check the actual target of
`gate-os` before counting platform coverage. The macOS job tests Intel on
pull requests and Apple silicon on pushes to `main`.

## Notes

- The `fastembed` and `model2vec` features are off by default. Allow for
  extra dependencies and model downloads when enabling them.
- The RPG grammar in `crates/wicked-estate-extract/vendor/tree-sitter-rpg` has
  its own registry version. Check its availability along with the other
  grammar packages before validating `wicked-estate-extract`.
