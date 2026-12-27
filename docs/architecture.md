# Use Estate in another build

Choose how your application should call Estate. Each route can run without Studio,
Crew, Garden, Interactive or a language model.

| Interface | Choose it when | Example |
|---|---|---|
| `wicked-estate` | A build step needs a file it can reopen later. | [Index a directory and trace a call](getting-started.md#try-a-small-example). |
| `wicked-estate-mcp` | Your agent can start a process and speak JSON-RPC over standard input and output. | [Open an indexed graph and choose tool permissions](mcp-integration.md). |
| Rust library | Your program needs the graph in its own process. | [Build a small in-memory index](#a-rust-example). |

## A Rust example

Use the Estate source checkout and a separate sibling Rust project. The example layout
has `wicked-estate/` beside `caller-check/`. Use a Rust 2024 toolchain with a C compiler
for the native dependencies. For the full build requirements see [the build guide](getting-started.md#1-build).

Create `caller-check/Cargo.toml` with both dependencies from the same revision.

```toml
[package]
name = "caller-check"
version = "0.1.0"
edition = "2024"

[dependencies]
wicked-estate = { path = "../wicked-estate/crates/wicked-estate" }
wicked-estate-store = { path = "../wicked-estate/crates/wicked-estate-store" }
```

Create `caller-check/src/main.rs`.

```rust
use std::path::Path;
use wicked_estate_store::SqliteStore;

fn main() {
    let mut store = SqliteStore::in_memory().expect("open scratch index");
    wicked_estate::index_path(&mut store, Path::new("example")).expect("index example");
    let hits = wicked_estate::search(&store, "util").expect("look up util");
    assert_eq!(hits.len(), 1, "expected one definition of util");

    let impact = wicked_estate::blast_radius_by_name(&store, "util", 8)
        .expect("walk callers");
    let mut names: Vec<_> = impact.dependents.iter().map(|n| n.name.as_str()).collect();
    names.sort_unstable();
    println!("callers = {names:?}, truncated = {}", impact.truncated());
}
```

In the same project create `example/src/a.rs` with this input. Estate reads it as text.

```rust
fn util() {}
fn service() { util() }
fn handler() { service() }
```

Run `cargo run` from `caller-check/`. Cargo can download dependencies on the first build.
Look for `service`, which calls `util` directly, and `handler`, which reaches it through
`service`. The graph lives in memory for this process. Remove the call from `handler`
and rerun. It should disappear from the dependents while `service` remains.

The [workspace example test](../crates/wicked-estate/tests/e2e.rs#L16) exercises the same
chain. If several definitions share a name, a name-based traversal combines their dependents.
Use `blast_radius_by_id` with the intended symbol ID for one target. Inspect `truncated()`
for a node or depth limit. A complete walk can still miss calls that extraction or resolution
did not discover.

## Where results come from

1. [Extraction](../crates/wicked-estate-extract/README.md) reads supported files into
   nodes, local edges and unresolved references. Support varies by language and format.
   [Redaction](secret-redaction.md) can miss values. Protect the graph like the source.
2. [Resolution](../crates/wicked-estate-resolve/README.md) attempts to connect references
   to known symbols. Keep the unresolved set and inspect confidence before relying on an edge.
3. [Storage](../crates/wicked-estate-store/README.md) supplies the graph to [ranking](../crates/wicked-estate-rank/README.md)
   and [retrieval](../crates/wicked-estate-retrieve/README.md). Code that only reads a graph can
   accept `&dyn GraphRead`. The [CLI library](../crates/wicked-estate/src/lib.rs#L2409) uses
   `GraphStoreMutExt` for indexing.
4. The [MCP server](../crates/wicked-estate-mcp/README.md) exposes selected operations to
   an agent. A client can send retrieved text to a model. An optional
   [telemetry exporter](../crates/wicked-estate-observe/README.md) can also send data off the machine.

## Where a team stores its work

A CLI graph and an MCP server share data only when they open the same store. Estate also
has separate stores for remembered experience, indexed documents and links. The
[team runtime guide](team-runtime.md) gives the selection order and Postgres setup.

| Store | Selection | Relevant code |
|---|---|---|
| Graph | `--db`, then `WICKED_ESTATE_DB`, then an applicable `WICKED_STORE_URL`, then the local default. | [Graph selection](../crates/wicked-estate-store/src/lib.rs#L1530) |
| Memory | `WICKED_MEMORY_DB` | [Engine](../crates/wicked-estate-memory/src/lib.rs), [types](../crates/wicked-estate-memory-core/src/lib.rs) and [API](../crates/wicked-estate-memory-api/src/lib.rs) |
| Knowledge | `WICKED_KNOWLEDGE_DB` | [Knowledge engine](../crates/wicked-estate-knowledge/src/lib.rs) |
| Cross-store links | `WICKED_XEDGE_DB` | [Link store](../crates/wicked-estate-overlay/src/lib.rs) |

A team graph alone leaves the other choices unchanged. A project prefix or a memory scope
helps select results. It cannot separate users who have access to the same database.
Commands with their own local-file requirements remain local. See [repository links](cross-repo-links.md).

In Studio, Crew can run a job that uses a Garden skill to query Estate. The job’s permissions
and selected stores determine what it can see. Interactive can edit a document based on the
findings. A direct Estate capture, a pending Estate proposal and a learning approved for a
Crew job are separate operations. Inspect the destination before saving a decision.
