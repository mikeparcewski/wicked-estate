# wicked-estate-store

Choose where the graph lives. A new application can start with SQLite in
memory and move to a file when the index must survive the process.

| Need | Entry point |
|---|---|
| A reference implementation for graph behavior | `MemStore` |
| Disposable SQLite | `SqliteStore::in_memory()` |
| Durable local index | `SqliteStore::open(path)` |
| Select a backend at runtime for indexing | `open_store_ext(spec)` returns a boxed `GraphStoreMutExt`. |
| Request read-only access | `open_store_readonly(spec)` for a supported existing store. |

`open_store_ext(":memory:")` uses SQLite. The in-memory reference implementation
has different search behavior. Test full-text queries on the backend you intend to run.

For a Postgres graph enable the `postgres` feature. Keep the database location
out of logs. The CLI applies store selection before opening the graph. An explicit
`--db` or `WICKED_ESTATE_DB` can override a team choice. Memory, knowledge and
cross-store links have their own settings. See the
[team runtime guide](https://github.com/mikeparcewski/wicked-estate/blob/main/docs/team-runtime.md).

An index can contain source text. Restrict access to the database, journal files
and backups. Inspect stored data before sharing it.

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
