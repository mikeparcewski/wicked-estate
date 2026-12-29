# Measure an Estate index

The workspace benchmark measures the repositories and machine used for a run.
It does not evaluate a model, estimate a customer’s bill or promise a response
time on another repository.

## How to run

From a complete checkout with a Rust toolchain, start with one repository you
can inspect. This example suppresses the two Markdown report writes.

```sh
cargo run -p wicked-estate-bench --bin wicked-estate-bench -- --no-report ./crates
```

Omit the path to use the workspace. Omitting `--no-report` rewrites
`capability-report.md` and `coverage-matrix.md` under `docs/benchmarks/`.
The command prints a summary table and then JSON to stdout. A caller cannot
parse the entire stream as a single JSON value. Inspect the exit code as well.
A partial report can print before exit 1 if a requested repository failed.

## What each receipt proves

| Field | Interpretation |
|---|---|
| `index_ms` | Elapsed indexing time for this input and machine. |
| `node_count`, `edge_count` and `languages` | What reached the graph. Compare with expected files and symbols. |
| `db_bytes` and `bytes_per_node` | On-disk footprint and its per-node ratio. Fixed costs matter for small inputs. |
| `search_latency_us` and `blast_radius_latency_us` | One lookup and depth-three traversal for the highest-ranked symbol. A missing probe may report zero. |
| `blast_radius_node_count` | Dependents returned by that bounded traversal. |
| `direct_refs_resolved`, `direct_refs_unresolved` and `direct_ref_resolution_pct` | Resolution of distinct direct references for the selected target. |
| `context_pack_est_tokens` | Approximation from UTF-8 bytes divided by four for up to 15 symbol summaries. |

## Regression gates

[The fixture check](../../crates/wicked-estate-bench/tests/integration_bench.rs#L256)
uses 64 generated files. It requires nonempty output, positive disk use,
less than 12,000 bytes per node and more than 20 nodes per second for that
fixture. Compare results on matching inputs and builds.

## Interpreting direct reference resolution

Check the denominator and inspect unresolved sites. A missing call can reflect
dynamic dispatch, an unsupported construct or an external target. Resolution
of observed references cannot count references the reader never extracted.
See the [measurement code](../../crates/wicked-estate-bench/src/capability.rs)
and [engine contract](../ENGINE-CONTRACT.md).

## 2026-08 — symbol-id scheme 3 re-baseline note

The node/edge/coverage numbers pinned in `capability-report.md` and `multi-repo-validation.md`
predate the ADR-002 amendment (type-nested definition identity — shipped as symbol-id scheme 3; scheme 2 was its
unreleased first cut, superseded in place). After the
scheme change, previously-merged same-named members become distinct nodes (`method`/`function`
counts rise where collisions existed), and `direct_ref_resolution_pct` (then `blast_radius_coverage_pct`, renamed by BENCH-01) is expected DOWN on
collision-heavy repos: the 0.65 scoped-name edges into merged nodes were false precision
(review finding D03-2), and the resolver now parks those refs as unresolved instead. That is a
precision correction, not a regression — the verdict rule is the per-`resolved_by` breakdown
(edges removed at the 0.65 scoped-name tier toward previously-merged nodes are corrections;
every other tier's counts must hold). Re-run the bench binary to re-baseline.
