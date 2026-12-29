# Testing Estate

Start with the smallest check that exercises the boundary you changed.
The [coverage guide](whats-tested.md) describes what the named checks establish.
Run the examples from a full workspace checkout with a Rust toolchain and Cargo.

## Pick a focused check

| Change | Command | What to inspect |
|---|---|---|
| Symbol identity | `cargo test -p wicked-estate-core --lib id_is_stable_across_location_changes` | [Moving a declaration within a file](../crates/wicked-estate-core/src/symbol.rs#L207-L232) keeps its identity. Also check renames and module moves. |
| Local graph stores | `cargo test -p wicked-estate-store --test conformance` | [MemStore and SQLite](../crates/wicked-estate-store/tests/conformance.rs#L13-L129) exercise graph operations, contributions from several files, replacement of support and evidence. |
| Indexing and impact | `cargo test -p wicked-estate --test e2e end_to_end_index_resolve_blast_radius` | [A generated project](../crates/wicked-estate/tests/e2e.rs#L16-L65) connects extraction, resolution and the callers of a changed function. Check the direction of each hop. |
| Language extraction | `cargo test -p wicked-estate-extract --test language_integration per_language_extraction_produces_nodes` | [The snippet loop](../crates/wicked-estate-extract/tests/language_integration.rs#L440-L472) checks readers it finds. Add a [dispatch check](add-lang.md) for every new extension. |
| Data types | `cargo test -p wicked-estate-core --test property_tests` | [Generated values](../crates/wicked-estate-core/tests/property_tests.rs#L325-L415) exercise confidence, identity and serialization. |
| Ranking | `cargo test -p wicked-estate-rank --test property_tests` | [Generated graphs](../crates/wicked-estate-rank/tests/property_tests.rs#L111-L217) exercise nonnegative scores, repeatability and seed weighting. |
| Benchmark changes | `cargo test -p wicked-estate-bench --test integration_bench` | [Generated repositories](../crates/wicked-estate-bench/tests/integration_bench.rs#L106) cover reporting and the [scaled fixture](../crates/wicked-estate-bench/tests/integration_bench.rs#L256-L295) checks footprint and throughput. |
| Recall ranking | `cargo test -p wicked-estate-bench --lib recall_at_5_meets_gate` | [Fixed questions and keywords](../crates/wicked-estate-bench/src/memory_recall.rs#L173-L233) exercise an in-memory dataset. |

Check the number and names of tests Cargo runs. A filter with no matches can exit
successfully. For a new store, start from the [engine contract](ENGINE-CONTRACT.md)
and call the shared suites on fresh stores. For a benchmark change, record your
build, machine and inputs alongside the [measurement](benchmark-methodology.md).

## Check the workspace

The [main CI job](../.github/workflows/ci.yml#L21-L96) uses stable Rust with
Clippy, rustfmt and warnings denied. For the Rust portion, use a fresh shell.

```sh
export RUSTFLAGS="-D warnings"
cargo fmt --all -- --check
cargo build --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

These commands can compile dependencies and write build artifacts. They cover
the default workspace features. CI also runs Python checks, prepares language
fixtures and checks selected optional features and external tools. Read the
workflow for their versions and prerequisites. Investigate failures without
weakening assertions or ignoring failing tests.

## Check optional paths separately

- For PostgreSQL, use a disposable test server and the [database job](../.github/workflows/ci.yml#L312-L371).
  The [PostgreSQL tests](../crates/wicked-estate-store/tests/postgres_conformance.rs#L101)
  exercise a different backend from the local SQLite checks. Keep real team data out of test setups.
- For SurrealDB, follow the [separate feature job](../.github/workflows/ci.yml#L489-L505).
- For Angular compiler evidence, follow the [Angular adapter guide](../adapters/angular-evidence/README.md)
  for its compiler prerequisites. A Rust fixture check uses recorded evidence.
- The [platform jobs](../.github/workflows/ci.yml#L210-L265) build, package and smoke-check
  binaries on additional systems. A local unit test cannot establish that a packaged binary works there.
