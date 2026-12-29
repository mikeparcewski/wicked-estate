# wicked-estate-retrieve

Query an Estate graph from Rust without starting an MCP server. A retrieval
tool accepts a `GraphRead` and JSON input. Inspect the returned diagnostics
alongside the content.

## Look up a symbol

Add `wicked-estate-core`, `wicked-estate-retrieve` and `serde_json` to your
project. Supply an indexed graph from the same Estate version.

```rust
use wicked_estate_core::{GraphRead, Result, RetrievalResult, RetrievalTool};
use wicked_estate_retrieve::SearchEntity;

fn find_parser(graph: &dyn GraphRead) -> Result<RetrievalResult> {
    SearchEntity.invoke(graph, &serde_json::json!({
        "name": "parse_request",
        "limit": 10
    }))
}
```

`SearchEntity` tries an exact name, then the graph store’s text search. Inspect
`result.content["matches"]` for the intended file and definition. Missing or
empty names can return an empty list with a diagnostic. An empty list alone
is insufficient to conclude that the symbol is absent.

## Choose the next question

- Use `RetrieveEntity` or `FetchContent` to inspect the definition and source.
- Use `TraverseGraph`, `Path`, `BlastRadius` or `Lineage` to follow relationships.
  Inspect depth and node limits before treating any traversal as complete.
- Use `ContextBundle` or `ExportScope` to limit returned context, and
  `RankHotspots` or `Communities` to explore the graph.
- `RulesInventory` inspects extracted structural rules. `RulesRecall` looks up
  separately supplied guidance.

`SemanticSearch` needs a compatible vector index and embedder. The optional
`model2vec` and `fastembed` features enable different backends. A lexical
hash fallback provides a different kind of match. Check the mode in the
[client guide](https://github.com/mikeparcewski/wicked-estate/blob/main/docs/mcp-integration.md).

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
