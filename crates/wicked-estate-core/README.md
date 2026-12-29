# wicked-estate-core

Use these shared types to build a reader, resolver, graph store or retrieval
tool. Choose the narrowest interface your component needs.

| Interface | Contract |
|---|---|
| `Extractor` | Accept a `SourceFile` with a path, language and text. Return an `Extraction` with nodes, local edges and unresolved references. |
| `Resolver` | Match references against a `SymbolIndex` and return edges. Preserve source locations so a caller can inspect the connection. |
| `GraphRead` and `GraphWrite` | Separate graph queries from changes. `GraphStore` combines both. `AsyncGraphStore` defines the asynchronous interface. |
| `Ranker` | Score symbols using a readable graph and a slice of seed IDs. |
| `RetrievalTool` | Accept a readable graph and a JSON request. Return content and diagnostics together. |

For an integration that only queries stored data, accept `&dyn GraphRead`.
Use a `SymbolId` obtained from the index. A display name can refer to multiple
definitions. The [engine contract](https://github.com/mikeparcewski/wicked-estate/blob/main/docs/ENGINE-CONTRACT.md)
describes identity, resolution and completeness requirements.

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
