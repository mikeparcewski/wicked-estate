# wicked-estate

Index a repository and follow a change through its callers. The command and Rust
library use the same graph. For a local build step you need only this crate.
Install `wicked-estate-mcp` separately if an agent needs the tool server.

## Find callers

With a Rust toolchain and C compiler, install the command from a published
version or use the workspace build instructions in the project README.
Run these commands in a repository with a function named `parse_request`,
or substitute a name from your own source.

```sh
cargo install wicked-estate
scratch="$(mktemp -d)" || exit 1
wicked-estate index . --db "$scratch/graph.db"
wicked-estate query parse_request --json --db "$scratch/graph.db"
wicked-estate blast-radius parse_request --db "$scratch/graph.db"
```

Use a fresh database outside any folder you commit or share. If you change its
location, use the same path in all three commands. Check the symbol locations
and the traversal limits. A missed reference may be absent from the graph.
Protect the database like the code it contains.

## Embed the graph

`index_path` accepts a mutable store and a directory. `search` finds exact
structural names. `blast_radius_by_name` combines the dependents of all matching
definitions. Check `truncated()` and use `blast_radius_by_id` for one definition.
See the [in-memory Rust example](https://github.com/mikeparcewski/wicked-estate/blob/main/docs/architecture.md#a-rust-example).

SQLite works locally. To use a team Postgres store, build with the `postgres`
feature. For optional embedding search, choose `model2vec` or `fastembed`
and index with `--embeddings`. A client reading those vectors needs a
compatible model and dimensions. Model assets may require a download.

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
