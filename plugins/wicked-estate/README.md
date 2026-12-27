# Connect Claude Code to Estate

This plugin registers a local MCP process. Install `wicked-estate` and
`wicked-estate-mcp` separately. No Studio or Crew service is required.

## Choose the connection

The [plugin configuration](.mcp.json) starts `wicked-estate-mcp` with
`--db ${CLAUDE_PROJECT_DIR}/.wicked-estate/graph.db`. That explicit path takes
precedence over a team graph setting. The plugin does **not** pass `--readonly`.
The server can offer write operations and may open other configured stores.

For a manual connection with fewer tools, index the repository and register
the process directly from its root in a POSIX shell.

```sh
wicked-estate index . --db .wicked-estate/graph.db
claude mcp add wicked-estate -- wicked-estate-mcp --db "$PWD/.wicked-estate/graph.db" --readonly
```

A read-only server can still receive a pending proposal in an existing local memory
store. Check the agent’s access separately. Treat the graph as private source material.

## Use the plugin instead

Prepare the same local index first. In Claude Code use the marketplace commands
for the bundled server registration.

```text
/plugin marketplace add mikeparcewski/wicked-estate
/plugin install wicked-estate@wicked-estate
```

Restart the client. Inspect the running server’s tool list and ask for
`SearchEntity` with a symbol you can verify. Confirm the file and line refer to
this repository. Reindex after changes. Keep one registration for this server
so that you know which permissions and graph the client uses.

See [the client guide](../../docs/mcp-integration.md) for other hosts and
[the team guide](../../docs/team-runtime.md) for shared stores.
