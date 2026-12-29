# Inspect graph communities

Use these scripts to compare graph clusters with the modules you know. Work on
a repository you can index locally. The report prints sampled symbol names.

## Inspect one graph

From the workspace root, use a built Estate CLI, Bash and Python 3. Pass the
repository to index and a new database path for this run.

```sh
scratch="$(mktemp -d)" || exit 1
bash scripts/community-validation/validate-clusters.sh ./crates 1.0 "$scratch/graph.db"
```

[The wrapper](validate-clusters.sh) checks `WICKED_ESTATE_BIN` or the release
build and falls back to the debug build. It indexes the input, runs
`clusters --json` at the supplied resolution and pipes those results to
[the report](report.py). Omitting the database uses a fixed path in `/tmp`,
so give concurrent runs separate files.

The report prints the community count, total symbols, largest group’s fraction
and examples. For a nonempty result the threshold is strictly below 0.30.
At or above the threshold the report exits 1. An **empty graph exits 0**
with a message. Check that the expected groups are actually present before
using the result in CI.

## Interpret the output

Inspect a few group members against source boundaries. Repeat with another
resolution or repository, keeping the source revision and command settings in
your notes. The threshold is a diagnostic for oversized groups. Passing it
does not establish that the groups match your architecture.

See [community detection](../../crates/wicked-estate-rank/src/community.rs)
and [embedding-based clustering](../../crates/wicked-estate-rank/src/semantic_cluster.rs)
for separate algorithms. This wrapper exercises the graph command.
