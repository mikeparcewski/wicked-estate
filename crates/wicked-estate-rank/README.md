# wicked-estate-rank

Rank symbols with PageRank or group them into communities. Use a graph with
resolved dependencies. A high score reflects the graph’s structure. A missing
call or import can change that score.

## Choose a starting point

Use an empty seed list to rank the whole graph. For personalized results pass
symbol IDs from the same index. This helper accepts any readable graph.

```rust
use wicked_estate_core::{GraphRead, Result, SymbolId};
use wicked_estate_rank::ranked_symbols;

fn top_twenty(graph: &dyn GraphRead, seeds: &[SymbolId]) -> Result<Vec<(SymbolId, f32)>> {
    ranked_symbols(graph, seeds, 20)
}
```

`ranked_symbols` returns at most the requested count, ordered by descending
score. It filters out file nodes, imports and synthetic value slots. Ranking
uses `Calls` and `Imports` edges. For raw scores call `PageRank::new().rank`
with the `Ranker` trait in scope. `PageRank::with_params` sets the damping,
iteration limit and stopping tolerance. Defaults are 0.85, 30 and 0.000001.

Use `detect_communities` and `summarize_communities` to inspect structural
groups. `semantic_clusters` operates on embeddings. The scores describe
relationships in the input graph. They cannot establish how often a function
runs or how costly a change will be.

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
