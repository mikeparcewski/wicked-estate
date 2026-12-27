# How Estate measures a repository

Choose the question first. The executable measures an index on a source tree
or checks memory recall on a fixed dataset. It has no agent comparison runner.
[The library](../crates/wicked-estate-bench/src/lib.rs#L35-L96) can aggregate
outcomes supplied by a caller. An aggregate alone establishes no result for
a real agent, cost, time saved or file-read reduction.

## Measure an index

Run this example from the workspace root with Cargo and the Rust toolchain.
Use a local directory whose contents you can inspect. For a first example,
use the core crate itself.

```sh
cargo run --release -p wicked-estate-bench --bin wicked-estate-bench -- --no-report crates/wicked-estate-core
```

The [CLI](../crates/wicked-estate-bench/src/main.rs#L40-L123) prints a summary
and then JSON. Check the exit status and confirm every requested directory has a
row before using a result. A missing path or unknown option exits with status 2.
A measured set smaller than the requested set exits with status 1. The JSON can
include local paths and symbol names. Review it before sharing.

`--no-report` keeps the [Markdown reports](benchmarks/README.md) unchanged.
Omitting it can rewrite both `capability-report.md` and `coverage-matrix.md`,
even before the CLI checks that every input produced a measurement.
The [writer](../crates/wicked-estate-bench/src/capability.rs#L1147-L1181)
chooses the report directory from the manifest path or the working directory.
Cargo and the benchmark may still write build files and temporary databases.

1. [The first pass](../crates/wicked-estate-bench/src/capability.rs#L276-L316)
   indexes in memory. It selects up to 15 important symbols and uses the first
   for query probes. The token estimate divides the UTF-8 byte count by four.
2. [The footprint pass](../crates/wicked-estate-bench/src/capability.rs#L482-L508)
   builds a separate temporary SQLite database. A failed probe can return zero.
   Investigate zero bytes on a nonempty graph before comparing results.
3. [Direct reference resolution](../crates/wicked-estate-bench/src/capability.rs#L543-L584)
   compares distinct resolved and unresolved pairs of dependent and relation for
   a name. An unknown side or empty total leaves the percentage unavailable.
   A resolved edge can still be wrong. Evaluating accuracy requires independently
   labeled references.

Compare the same revisions, inputs, features, toolchain and hardware. Record
whether caches were warm. The [64-file test](../crates/wicked-estate-bench/tests/integration_bench.rs#L256-L295)
has explicit bounds for its generated workload. Those thresholds say nothing
about the speed of a different project.

## Check memory recall

```sh
cargo run --release -p wicked-estate-bench --bin wicked-estate-bench -- --recall
```

Pass this flag alone. The [memory probe](../crates/wicked-estate-bench/src/memory_recall.rs#L166-L233)
loads 25 facts into a fresh in-memory engine at a fixed time. For each question,
a hit means a returned item among the first five contains the answer keyword.
The pass threshold is 80% of questions. A lower score exits with status 1.
This narrow ranking check gives no evidence about a team database, user-specific
permissions or the quality of a generated answer.
