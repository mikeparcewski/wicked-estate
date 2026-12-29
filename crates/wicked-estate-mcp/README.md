# wicked-estate-mcp

Run a local process for an agent that supports MCP over standard input and
output. A host launches the server, completes the JSON-RPC handshake and asks
for `tools/list`. No Studio or Crew instance is required.

## Start with one graph

Install both `wicked-estate` and `wicked-estate-mcp`. Index a small repository
with the CLI. Give the client an absolute path to the same database.

```sh
scratch="$(mktemp -d)" || exit 1
wicked-estate index . --db "$scratch/graph.db"
wicked-estate-mcp --db "$scratch/graph.db" --readonly
```

The final command waits for an MCP client. In a host configuration, use
`wicked-estate-mcp` as the command and pass each argument separately. Shell
variables such as `$PWD` may be literal in a JSON configuration. Use a real
absolute path. Keep the graph outside version control.

## Check the available operations

The standard writable server with all domains has **37 tools**. Its registry
contains 13 graph tools, 9 memory tools, 4 proposal operations and 11 knowledge
tools. `all_tools()` returns only the 13 graph tools. A client embedding the
graph-only dispatcher should not assume it also opened the domain stores.

- `--readonly` hides and refuses 14 operations. The normal read-only list has
  23 tools. `proposal.submit` can still add a pending proposal to an existing
  local memory database. Read-only Postgres memory refuses that submission.
- `SemanticSearch` can add one more tool when the runtime embedder and indexed
  vectors are compatible. Check the advertised tools and search mode. A hash
  fallback does not provide the behavior of a trained language model.
- Inspect diagnostics and refresh the graph after source changes. Tools can
  return source and document content to the calling agent.

The binary supports `postgres`, `model2vec` and `fastembed` feature flags.
Build both programs with the required options. A team graph does not configure
the other stores. The [client guide](https://github.com/mikeparcewski/wicked-estate/blob/main/docs/mcp-integration.md)
lists tool names, permission boundaries and host configurations.

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
