# Changelog

## [Unreleased]

## [0.40.1] — 2026-12-26

Patch release with six fixes. No public API changes. As with every new version, the first `wicked-estate index` of a repository after the upgrade re-extracts it in full.

### Fixed

| Issue | Correction | Fix |
|---|---|---|
| #756 (part) | A deeply nested JSON, YAML, TOML or HCL file no longer overflows a worker thread's stack in secret redaction, which aborted the whole index. The redaction walk stops 256 tree nodes down (about 128 levels of JSON objects, 85 of YAML mappings or 64 of HCL object values) and masks everything below that point, keys included; such a document also gets no trust from its detected type. The scans for parse errors, TOML dotted keys and CloudFormation `!Ref` no longer recurse. | `walk`, `key_segments`, `error_ranges` (`crates/wicked-estate-extract/src/redact.rs`), `collect_cfn_refs` (`treesitter.rs`); tests `a_deeply_nested_config_is_masked_past_the_limit`, `a_config_cut_at_the_limit_gets_no_detect_trust`, `ordinary_nesting_is_not_cut`, `cfn_refs_are_found_under_deep_nesting`. |
| #768 | `TraverseGraph` and `wicked-estate traverse` now say so when a requested edge kind that is not built in (a tag, or a typo such as `call`) matched no edge in the walk, and list the built-in kinds. Before, nothing said that the kind had matched no edge. The result itself is unchanged. | `TraverseGraph::invoke` (`crates/wicked-estate-retrieve/src/lib.rs`); test `traverse_graph_names_a_requested_tag_that_matched_no_edge_768`. |
| #759 | On SQLite, deleting a removed document's cross-store links now gives up on wall time. Before, SQLite's busy handler counted its planned sleeps, so on a loaded machine the wait could last about twice the 5 s bound while it held the knowledge writer lock. | `XedgeStore::delete_links` (`crates/wicked-estate-overlay/src/typed.rs`); tests `sqlite_delete_links_deletes_once_the_lock_is_free` and `a_blocked_unlink_gives_up_within_the_bound_and_frees_the_writer`, whose SQLite limit is back to the bound plus 4 s. |
| #763 | With `--codegraph`, an id that codegraph minted can leave the graph while codegraph still answers for its file: the definition got another id (a rename, or the id correction of #762 in 0.40.0) or is gone. When the run re-extracts that file, it now prints a `CODEGRAPH-STALE-LINKS` line naming each such id that a saved knowledge or memory link still points at. Before, the link went stale with no message. The links are not moved. | `print_stale_links` (`crates/wicked-estate/src/lib.rs`); test `a_saved_link_to_a_minted_id_that_changed_is_reported_763`. |
| #661 | With `--codegraph`, a file scheduled only because a barrel it imports through changed, and saved during the run, now gets its `CODEGRAPH-OFF` line when it falls back and loses linked minted nodes. The loss snapshot was read before such files were scheduled. (The case the issue names, a value-flow caller saved during the run, already keeps its nodes since #671.) | the loss snapshot in `index_path_inner` (`crates/wicked-estate/src/lib.rs`) is read once scheduling is complete; test `a_barrel_importer_saved_mid_run_reports_its_minted_nodes_661`. |
| #685 | An XML rules file with many children under one very long name no longer holds that name once or twice per child in memory. An element key over 2,048 bytes keeps its first 2,048 and ends in a digest of the whole key, so the elements stay apart and keep their full names. Ids of elements with such a key change once, when their file is next indexed; all others are unchanged. The node and edge passes borrow ids instead of copying them. | `bounded_key` and the edge pass (`crates/wicked-estate-extract/src/xml_rules.rs`); test `a_very_long_name_is_not_copied_whole_into_every_edge_685`. |

## [0.40.0] — 2026-12-15

Team mode release: one Postgres database holds one schema per store kind, the MCP server and the CLI serve a Postgres store, memory and knowledge run on a shared store with multi-writer safety, local stores migrate into the team store, and a failed store read ends the call instead of answering a default. It was cut as release candidates 0.40.0-rc.1 to rc.3 (rc.1 stopped part-way: the publish order bug, #758). The sections below are the whole of 0.40.0, in the order: the team-store work, then the store-resolution change (#725, #726) that was staged first.


### Added

| Item | Change |
|---|---|
| Structured storage error kind and SQLSTATE (#764) | New `wicked_estate_core::ErrorKind` (`ReadOnly`, `Connection`, `Timeout`, `ResourceLimit`, `Serialization`, `Deadlock`, `Constraint`, `NotFound`, `Other`; `#[non_exhaustive]`, serde snake_case, `as_str`/`parse`, `is_outage`, `is_retryable`) and `Error::kind()` / `Error::sqlstate()`. Every Postgres driver error raised by the store's statement paths now carries its kind and the 5-character SQLSTATE the server gave, so a caller no longer matches message text. `Error` has no new variant and no changed payload (no semver break): a classified `Error::Storage` message starts with the anchored tag `[estate:kind=<kind> sqlstate=<XXXXX or ->] `, so the kind also survives MCP, FFI and core-ts, where only the string crosses (`ErrorKind::from_message` reads it). The tag holds a kind and a SQLSTATE only, never a password or a spec. Mapping: `25006` read-only; `08*` (not `08P01`), `57P01`..`57P05`, `25P03`, `40003`, `53300` and a transport or pool-acquire failure connection (outages; a consumer bounds a repeating pool timeout); `57014` with the statement-timeout message timeout; `53100` disk full, `53200` out of memory, `53400` (over `temp_file_limit`) and other `53*` resource_limit (neither outage nor retryable: bound it like a timeout); `40000`, `40001` and `55P03` (lock not available, transient) serialization; `40P01` deadlock; `22*`, `23*` and `40002` constraint; `08P01`, all of class `58` (`58030` io_error included) and `55*` other than `55P03`, TLS, protocol, pool-closed and worker-crash faults and anything unnamed other (the safe side: never an outage, so one unknown refusal cannot hold a queue). The missing-grant DDL error (`42501`) carries its SQLSTATE. Connection is an explicit allowlist (the rule: only a dead or restarting connection or server); everything unlisted is other. Known limits: the advisory-lock WRITER-BUSY refusal is an untagged storage error, and the `pg_trgm` detection and index-build steps at open still stringify the driver error (kind `other`, no SQLSTATE). A rollback that also fails keeps the original error's kind (`Error::with_note`). | #764 |

### Changed

| Item | Change |
|---|---|
| Team Postgres, one schema per store (X2, D-2/D-3) | One team database now holds one schema per store kind (graph, memory, knowledge, xedge) and per repo. `PostgresStore::open(url, &PgSchema)` and every factory spec name the schema (`postgres://…/db?schema=<name>`); a spec without one is refused before any connection, and its error never repeats the URL. The naming rule is `PgSchema::for_store`: `estate_<kind>`, or `estate_<kind>__<slug>_<hash>` for a repo (a graph is always per repo). Names are validated and quoted. Statements see their schema only (`search_path` is the schema, then `pg_temp`, without `public`). The support and semantics advisory locks are per schema, so stores in one database never wait on each other. **Breaking for team users:** a `WICKED_STORE_URL` must now carry `?schema=` until the CLI and the MCP server derive it. The MCP server's store-collision guard compares Postgres stores by host, port, database and schema, with the URL overrides the driver reads and some of its defaults (`store_key`; see Known limits). |
| Read-only Postgres open (A5) | `PostgresStore::open_readonly` runs no DDL and no meta write, refuses a schema that is missing a store table, and makes every session and batch read-only. It also refuses a store that is not at this build's DDL (`schema_ddl_sha1` absent or different), and names the fix: one writable open by this build, for example `wicked-estate stats` on the store. |
| One pool per process (A6) | Every Postgres store a process opens on one URL shares one pool: at most 8 connections, idle ones closed after 60 s, a 30 s acquire timeout. Before, each open made its own pool at the driver defaults (10 connections each). |
| Redaction epochs on Postgres (B4) | A writable open of an empty Postgres store records `redaction_epoch` and `text_redaction_epoch`, as SQLite does, and `PostgresStore` answers `redaction_pending` (a code graph with no current epoch) instead of always false. |
| One DDL path for every Postgres schema (C5 prerequisite) | The writable-open gate is now the library function `wicked_estate_store::postgres::bring_up(url, &PgSchema, &SchemaDdl)`. It creates the schema only when it is missing and runs the DDL only when its SHA-1 differs from `schema_ddl_sha1` in `meta`, under the per-schema advisory lock with a re-check inside. A missing grant fails with an error that names the grants. `PostgresStore::open` goes through it, with the `pg_trgm` index step inside the same lock, and behaves as before. Another store kind, such as the cross-edge overlay, passes its own `SchemaDdl` and gets the same gate. |
| Memory on a team Postgres store (B1, B3, B5) | `wicked-estate-mcp` opens a `WICKED_MEMORY_DB=postgres://…?schema=<name>` spec as the Postgres-backed memory engine (writable, or with `PostgresStore::open_readonly` under `--readonly`: no DDL, no write, a missing or stale schema refused). A memory store on Postgres keeps no `.memext` sidecar: a per-host index only saw its own host's writes, so consolidation (reflect, promote, archive) on one host missed what another host captured. `MemoryEngine::with_backend` on a store with `shared_writers` now builds consolidation candidates from a kind-indexed scan of the store; SQLite keeps its sidecar. A memory store that does not open no longer disables knowledge with it: the memory and proposal tools are refused with the reason (`initialize` instructions, `tools/list` `_meta["wicked-estate/memory"]`, every refused call) and the knowledge tools stay served. A build without the `postgres` feature refuses a `postgres://` memory spec instead of opening it as a SQLite path. |
| Knowledge approvals on mixed stores refused (C9) | With memory on a shared Postgres store and knowledge on a store of one host, approving a `knowledge` proposal is refused before anything is written, naming both stores and the fix (point `WICKED_KNOWLEDGE_DB` at the team Postgres URL); the proposal stays pending. Before, the knowledge landed on the approving host only while every host saw the proposal approved. Library hosts declare the knowledge store with `MemoryEngine::with_knowledge_store(shared, shown)`; undeclared counts as not shared. |
| Postgres DDL once per change | A writable open of a store already at this build's DDL runs no DDL and takes no lock: it reads the DDL version (`schema_ddl_sha1` in `meta`, the SHA-1 of the DDL text). Before, every open ran `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`, which takes ACCESS EXCLUSIVE, so each process start briefly blocked the store. When the version differs, the DDL runs under a per-schema advisory lock and the version is re-checked inside it. |
| MCP server on a Postgres graph (team mode wave 2: A2, A3, A4, A8, A9) | `wicked-estate-mcp` serves a `postgres://…?schema=<name>` graph spec instead of refusing it at startup. Every graph handle opens through the store factory: `open_store_ext`, or the new `open_store_readonly` for `--readonly` (on Postgres `PostgresStore::open_readonly`: no DDL, no schema, no write; a store not at this build's DDL is refused, #730). The L2 response cache is the graph store's own `cache` table, read and written through the dispatch handle (`cache_get_key` / `cache_put_key`); a `--readonly` server writes no cache row, and a Postgres store pending redaction serves no cached answer, as SQLite already did. `ExportScope` reads one snapshot through the new `GraphStoreMutExt::with_read_snapshot` (on Postgres a `REPEATABLE READ, READ ONLY` transaction). A graph spec that does not open is refused on every graph tool with the reason; before, a writable server swapped in an empty in-memory graph and answered "not found" (wicked-estate#491 class), and this now applies to an unopenable SQLite path too. On a graph store without vector search (Postgres) the server opens no vector store and says why (`ServerStatus::semantic_unavailable`, the `tools/list` `_meta` `wicked-estate/semantic`, and a refused `SemanticSearch` call). A Postgres graph that holds text written before secret redaction (#405) is refused by the MCP server and by the CLI's graph read commands (not `context`, `clusters` or `drift`, which print names and locations only; `semantic` and `correspond` open SQLite only), since its reads do not withhold that text as SQLite's do. An error or refused tool call is no longer cached (on a team store the L2 row answered every session until the next index). `PostgresStore::read_snapshot` belongs to the thread that took it: another thread sharing the handle is refused a snapshot of its own and reads on pooled connections, and a finished snapshot's guard never ends a snapshot another thread began after it. `PostgresStore` reports a failed `meta_put` (it was swallowed). Freshness: a file under a recorded root this machine does not have (a team graph indexed from another checkout) is unknown, not "deleted". A store spec that can carry a credential is shown by its display form in the `link` diagnostic commands and the "no readable graph" freshness line. Removed: `wicked_estate::open_async_store(_readonly)`, the `wicked-estate` `serve` feature, `SqlitePool::cache_get/cache_put`, `open_sqlite_pool_readonly` and `FreshnessProbe::open_readonly`. Memory, knowledge and xedge stay local SQLite. | this PR |
| Embeddings on Postgres (C2) | A Postgres store keeps embeddings in an `embeddings` table (`symbol`, `dim`, `vec` as little-endian f32 bytes, the same rows SQLite keeps), created through the gated schema DDL. `PostgresStore` has `set_embedding`, `nearest` and `all_embeddings`, and the memory and knowledge engines' `DomainStore` uses them. Before, the Postgres `DomainStore` dropped every vector and `nearest` returned nothing, so a memory or knowledge vector recall on Postgres found nothing. `nearest` skips a vector of another dimension and a corrupt row, as SQLite does, and scores with SQLite's cosine, so both backends return the same order and the same scores. `remove_nodes` and `remove_file` delete the removed nodes' vectors; `remove_file` keeps those of the nodes it keeps. A read-only open refuses a store that has no `embeddings` table yet; one writable open adds it. |
| Multi-writer safety on Postgres (B2, C6) | Memory and knowledge writes on one shared Postgres store no longer lose updates. Capture, capture_about, reinforce, retire, unretire, erase, erase_id, approve and reject on memory, and forget, citation replacement, `replace_source`, the approval journal, its apply and its rollback on knowledge, each run as one serialized write. Each opens the batch and takes a Postgres advisory transaction lock per store and engine. A writer that waits more than 30 s is refused with WRITER-BUSY and its batch is rolled back; there is no retry. Before, concurrent reinforcements were lost, a proposal could be approved or handed off more than once, an erased memory could be written back, and an older source generation could replace a newer one. `replace_source` and citation replacement now embed before they take the lock. SQLite is unchanged: its batches already hold the write lock. |
| Local stores into the team store (D1, D2) | New `wicked-estate migrate <memory\|knowledge\|xedge> --from <local file> --to-env [--dry-run] [--on-conflict fail\|skip] [--json]`. It copies one local store into the team Postgres that `WICKED_STORE_URL` names (`postgres://` with `?schema=`; output shows only the scheme and schema). Memory and knowledge copy every node of every kind (including `ksource` manifests and `kapply` approval journals), every edge and embedding, each node's symbol epoch (SQLite `symbols.gen` to Postgres `symbol_gen`) and the epoch of each id the source deleted, read in one source snapshot and written in one transaction under the store's writer lock. xedge inserts every plain and typed row in one transaction, and writes nothing if one of them appeared in the target since the plan. The source is opened read-only. These sources are refused: code-graph rows (re-index instead), text written before redaction, the other engine's node kinds, and an embedding row that does not decode. A target schema named for another store kind is refused, and so is a memory or knowledge target holding a code graph (an xedge target is checked by name only, a documented known limit). An id already in the target with identical content is skipped. Different content (or a node id the target held before) fails the whole run with nothing written, and the run lists ids only (a conflicting node's edges and embedding with it). `--on-conflict skip` keeps the target's rows instead and copies none of a skipped node's rows. A re-run copies nothing; merging engineers' stores is one run each. The run reads the target back and compares each section's per-kind counts and a sha256 with the source's: memory and knowledge inside the transaction (a mismatch rolls back), xedge after its commit (exit 3 on a mismatch, 2 on conflicts). A parse error that would echo a URL is not printed. New library calls: `PostgresStore::symbol_gens` and `set_symbol_gens`, `postgres::schema_has_tables`, `SqliteStore::deleted_symbol_gens` and `embedding_rows`, `XedgeRead::all_edges` and `all_typed` in byte order on both backends (an out-of-tree `XedgeRead` must add them), `PgXedgeStore::put_all`, `PostgresStore::insert_new_nodes`, `insert_new_edges` and `insert_new_embeddings` (insert only, batches of `postgres::MIGRATE_CHUNK` rows; a row another writer added since the plan fails the run instead of being replaced; `put_all` follows the same rule), and `XedgeReader::read_snapshot` (the xedge source's plain and typed rows come from one read). The CLI's `postgres` feature now also turns on the overlay's. docs/team-runtime.md has the order (memory, then knowledge, then xedge) and the merge rule. | this PR |

### Fixed

| Issue | Correction | Fix |
|---|---|---|
| [wicked-crew#2131](https://github.com/mikeparcewski/wicked-crew/issues/2131), W12 | A statement of a read-only Postgres store (`PostgresStore::open_readonly`: a `--readonly` MCP server, wicked-core's team graph reads) can no longer run forever on a store that stalls. Each pooled checkout sets `statement_timeout`, in the same round trip as its `search_path` and read-only mode, and so does the read snapshot's transaction. A read-only store gets the lower of `postgres::READ_STATEMENT_TIMEOUT` (30 s) and the connection's own default (`pg_settings.reset_val`: the server's, role's or database's setting, or a pool URL's `options[statement_timeout]`, as wicked-core's 10 s lease read sets it); a default of 0 counts as none. A writer goes back to the connection's default (none unless the connection set one), as before; the pool is shared by readers and writers, so every checkout sets its own value, including a writable store's batch and an unbounded cross-edge overlay write (`SET LOCAL statement_timeout TO DEFAULT`), which begin without the per-checkout setup and would otherwise have kept a reader's bound. The store returns a statement cancelled there as the named error "statement timed out ... a read-only store's statements run at most 30 s, or less when the connection sets a lower statement_timeout", not as an empty result (some callers still turn any store error into an absent answer; see Known limits). The bound is per statement: a call that runs many statements, or works on the rows in the client, can take longer in total (see Known limits). Before, a native read on a stalled team store held its thread past any caller's deadline (wicked-crew races its probes against 10 s; the thread stayed busy). | `session_setup`, `begin_batch`, `begin_snapshot` and `st` (`crates/wicked-estate-store/src/postgres.rs`), `write_within` (`crates/wicked-estate-overlay/src/pg.rs`); tests `a_read_only_store_is_bounded_and_a_writer_on_the_same_session_is_not`, `a_connections_own_statement_timeout_is_kept` and `an_unbounded_write_never_keeps_a_sessions_statement_timeout` on the CI Postgres job. |
| [#725](https://github.com/mikeparcewski/wicked-estate/issues/725) (rework under D-6) | A local `--db` or `WICKED_ESTATE_DB` no longer serves silently while `WICKED_STORE_URL` names a team Postgres store. 0.40.0 (unpublished) keyed that warning on `WICKED_RUNTIME=team`, which estate no longer reads (D-6: it is wicked-crew's auth setting), so a server or command with `--db` beside a team store URL and no `WICKED_RUNTIME` served its local graph with no warning. The CLI warns on stderr; the MCP server warns on stderr, in the `initialize` instructions and in the `tools/list` `_meta` (`wicked-estate/store`: `warning` and `notice`; 0.40.0's `profile_overridden` key is gone). The warning names where the local store came from and never prints the URL. | this PR |
| [#703](https://github.com/mikeparcewski/wicked-estate/issues/703), W6 | The release binaries include the Postgres backend, so `wicked-estate --db postgres://…` works without a source build. `wicked-estate-mcp` gains a `postgres` feature that forwards to the store; the release builds enable it in both binaries. sqlx uses rustls with ring and webpki-roots, so the glibc 2.28 floor, the macOS 11.0 minimum and the static Windows CRT hold, and their release checks are unchanged. The smoke test checks that every archive has the backend, and on Linux it indexes and reads a live Postgres that accepts only TLS, from rockylinux:8, rockylinux:9 and debian:12. It fails if a store password reaches any output, on the failed connect and on the live run. CI adds a clippy step for the MCP with the feature and a `postgres-mcp` job that runs the MCP tests with the feature against a live Postgres. | this PR |
| [#744](https://github.com/mikeparcewski/wicked-estate/issues/744), W10 | A citation replacement (`knowledge.ingest` with `replace_source: true`) whose new document fails to write no longer loses the old document's cross-edge links: the knowledge batch rolls back and the document and every link of it are still there. The links of the nodes a knowledge write removes (that replacement, and `knowledge.forget`) are now deleted only after the knowledge batch commits, on SQLite and on Postgres; before, the overlay committed each delete on its own inside the batch. The deletes run under the knowledge writer lock and only for an id still absent then, so an id written again since (an approval completed from its journal) keeps its links; for that, an approval's `put_plan` now opens its batch before it writes the plan's links (one `put_typed_batch` transaction), so on SQLite too they are written under the writer lock. They are one overlay transaction, the new required method `XedgeWrite::delete_links`, whose bound (5 s) covers the whole call, and which leaves every row when it fails. On Postgres a client-side deadline covers getting a pool connection, every statement and the commit, with `SET LOCAL lock_timeout` and `statement_timeout` as the server's backstop. On SQLite the deadline covers the connection mutex, the `BEGIN IMMEDIATE` busy wait and the deletes (one id at a time inside the transaction; checked before each statement, and a watchdog interrupts a statement still running at the deadline). So the cleanup holds the knowledge writer lock for about 5 s at most. Its read-only knowledge batch is rolled back, not committed, so it bumps no knowledge version. A cleanup that fails (that bound, or any overlay error) is returned as an error that says the knowledge write committed and names the ids whose links remain (the first ten, then a count; see Known limits). `knowledge.neighbors` now reads up to 10 x 5000 adjacency rows per node and side (plus one, to tell a full side from a cut one), skips rows whose owner is not live and visible, and uses at most 5000 of the rest, checking owners as it goes. So up to that scan cap, leftover rows (or a replaced generation's) do not displace live links; past it the answer is marked `truncated`, which is set only when a cap cuts something. `replace_source` with links was not affected: it deletes live link rows only after its flip commits. | `KnowledgeEngine::forget` / `ingest_replacing` (`crates/wicked-estate-knowledge/src/engine.rs`), `neighbors` (`shape.rs`), `delete_links` (`crates/wicked-estate-overlay`); tests `a_failed_replacement_keeps_the_old_document_and_its_links`, `links_of_an_id_written_again_since_the_commit_are_kept`, `a_failed_unlink_after_the_commit_names_the_ids_and_the_write_stays`, `dead_owner_rows_never_displace_live_links` and `the_scan_cap_marks_truncated_only_when_it_cuts` (shape.rs) on the suite's backend (knowledge store and overlay both on Postgres under `WICKED_TEST_KNOWLEDGE_BACKEND=postgres`, through the new helper `testing::xedge()`); `a_blocked_unlink_gives_up_within_the_bound_and_frees_the_writer` on the suite's backend with a lockable overlay (a SQLite xedge file, or a Postgres schema; `testing::LockableXedge`); `an_approval_recovered_during_a_removals_link_cleanup_keeps_its_links` (shape.rs), whose knowledge store is on the suite's backend and whose overlay is a SQLite file shared by its two engines; in the overlay, `delete_links_rows` (conformance, both backends), `{sqlite,postgres}_delete_links_gives_up_within_its_bound_on_a_held_lock`/`_writer_row`, `{sqlite,postgres}_delete_links_rolls_back_when_a_later_delete_fails`, `sqlite_delete_links_stops_running_at_its_bound`, `postgres_delete_links_gives_up_when_the_pool_has_no_connection` and `delete_links_gives_up_waiting_for_the_connection_mutex`. |
| [#754](https://github.com/mikeparcewski/wicked-estate/issues/754), W10 | A failed store read (the read bound's named timeout error, or any other) is no longer turned into a default answer. The name-miss suggestions of `SearchEntity`, `TraverseGraph`, `Path`, `BlastRadius`, `Lineage`, `ContextPack` and `ContextBundle`, the cross-edge overlay's and `knowledge.neighbors`' epoch checks, memory recall's item hydration, and the code-epoch reads of `memory.capture`, `memory.learn`, `knowledge.relate_code` and `proposal.approve` now end the call with the store's error. Before, they answered "not found, no suggestions", dropped or kept a link unchecked, returned an item with a blank scope, or wrote with an endpoint epoch missing. The one exception is blast-radius ranking, an enrichment: `top_by_pagerank` stays absent and a `RANKING-UNAVAILABLE:` diagnostic names the error. | Each read returns its error to the caller; a store test wrapper (`wicked_estate_store::testing::FaultyStore`, feature `test-support`) fails one read on demand, and one test per site shows the old default. |
| v0.40.0-rc.1 publish, W24 | `scripts/publish.sh` published `wicked-estate-knowledge` before `wicked-estate-memory`, but knowledge has a dev-dependency on memory with a `version`, which `cargo publish` keeps and resolves on crates.io. The v0.40.0-rc.1 publish stopped part-way at knowledge, and the final 0.40.0 would have stopped the same way. Memory now publishes first. | `scripts/publish.sh` order; `scripts/test_publish_order.py` checks, from `cargo metadata`, that every internal dependency a published crate keeps (normal, build, or a dev-dependency with a version) is listed before it. |

### Changed

| Area | Change | Fix |
|---|---|---|
| Store seam for memory and knowledge (Postgres team mode, C1) | The memory crate's `MemStore` trait moved to the store crate as `wicked_estate_store::DomainStore`, and gained `rollback_batch`, `meta_get` and `data_version`. This breaks library callers that named `wicked_estate_memory::MemStore`. No checked production consumer names it (wicked-core 0.36.2 deps and imports, crew, garden). wicked-core calls `MemoryEngine::with_backend(Box::new(store), …)` without naming the trait. `KnowledgeEngine` now holds a `Box<dyn DomainStore>` and has `KnowledgeEngine::with_backend(store, spec)`; `open` goes through it, so SQLite behaves as before. The knowledge crate has a `postgres` feature. On Postgres, `data_version` returns an error (no exact equivalent yet), so the knowledge `neighbors` walk refuses there instead of returning a mixed read. Nothing in the MCP server or CLI opens memory or knowledge on Postgres yet. | this PR |
| Serialized writes in the store seam (B2, C6) | `DomainStore` gained `begin_serialized_write(writer)`. Out-of-tree implementations must add it; a store whose batches already exclude other writers returns `Ok(())`, as SQLite does. | this PR |
| Cross-edge store seam (Postgres team mode, C5) | The overlay crate has two traits, `XedgeWrite` and `XedgeRead`, over the plain and typed cross-edge rows. On SQLite, `XedgeStore` implements `XedgeWrite` and `XedgeReader` implements `XedgeRead`; `XedgeWrite::reader()` gives the read side. `OverlayReader::new` takes an `Arc<dyn XedgeRead>`, `OverlayMemStore::new` an `Arc<dyn XedgeWrite>`, `with_xedge_store` on the memory and knowledge engines takes an `Arc<dyn XedgeWrite>`, and the knowledge plane's `handle_request` takes a `&dyn XedgeWrite`. This breaks library callers that passed an `XedgeStore` or `XedgeReader` to those four. No checked production consumer does (wicked-core 0.36.2 deps and imports, crew, garden): wicked-core calls only `XedgeStore`'s own `open`, `put_edge`, `reader` and `len`, which are unchanged. The overlay's new `postgres` feature adds `PgXedgeStore` and `PgXedgeReader`, which keep the rows in one Postgres schema (`estate_xedge` per D-2) and pass the same conformance suite as SQLite: text compares in byte order (`COLLATE "C"`), `data_version` is a counter every write that changes rows bumps in its transaction, and writes run one at a time, as on SQLite. `PgXedgeStore::open` brings its schema up through the store's one DDL path (`postgres::bring_up`, as the graph store does): the schema is created only when it is missing, the DDL runs once per version under the per-schema advisory lock, and a missing grant fails with an error that names the grants. Creating a missing schema needs CREATE on the database; an admin may instead create the schema and make the app role its owner. `open_readonly` creates nothing, and refuses a schema without the overlay's tables or not at this build's overlay DDL (`schema_ddl_sha1`), naming the fix (one writable open), as the graph store's read-only open does. The overlay's `meta` has the graph store's exact column types: both kinds read it with one SQL text on the shared pool, and Postgres refuses a cached statement whose result type changes. For the overlay, `postgres::shared_pool`, `postgres::rt_block`, `postgres::SCHEMA_DDL_KEY` and `SchemaDdl::version` are now public; `shared_pool` refuses a URL that names a schema, as every open already did. Nothing in the MCP server or CLI opens the cross-edge store on Postgres yet. | this PR |
| Knowledge and cross-edges on a shared Postgres store (Postgres team mode, C7) | `wicked-estate-mcp` serves `WICKED_KNOWLEDGE_DB` and `WICKED_XEDGE_DB` specs of the form `postgres://…?schema=<name>`: knowledge opens a `PostgresStore` in that schema, and cross-edges a `PgXedgeStore` (`open_readonly` under `--readonly`; that handle now refuses every write). A store that does not open (no `?schema=`, a connect failure, a read-only open of a schema with no store) is reported in the `tools/list` `_meta`, the `initialize` instructions and every refused knowledge call, with the password scrubbed. It is never replaced by a local file. A build without the `postgres` feature refuses a `postgres://` spec and names the feature. Before, the spec reached the SQLite open as a file path. | this PR |
| Postgres `data_version` (C4) | `PostgresStore::data_version` is the `data_version` row of the store's `meta`. Every write transaction bumps it as its last statement, with the same statement the cross-edge counter uses. A write method called with no batch open now commits its own statements in one transaction, which bumps the counter once (`in_implicit_batch`). A method that is made of other write methods commits each of them separately: `set_repo_info` is four `meta_set` calls, so outside a batch it commits four times and bumps the counter four times. A read-only handle never bumps it. So the knowledge `neighbors` walk re-reads when another server commits mid-walk, as it does on SQLite, where before C1 refused the walk on Postgres. Unlike SQLite's `PRAGMA data_version`, it also moves on the handle's own commits, which only costs a re-read. | this PR |
| Long text on Postgres ([#741](https://github.com/mikeparcewski/wicked-estate/issues/741)) | A knowledge chunk or a memory is its node's name, and a Postgres B-tree entry cannot exceed 2704 bytes (8191 for any index entry). So an 800-word ingest chunk failed on Postgres. No index now holds a whole name: exact-name lookups use a hash index (`idx_nodes_name_hash`), and prefix lookups a B-tree over the folded name's first 256 characters (`idx_nodes_name_folded_head`), with the whole name rechecked past the head. Results and order match SQLite's. Scopes have no length cap either: their index (`idx_nodes_scope_head`) holds a scope's first 256 characters in byte order, and a scope-prefix lookup bounds that head and rechecks the whole scope. Before, the lookup used no index in a database whose collation is not C. `annotations.key`, `annotations.type` and `unresolved_refs.raw_name` have no cap and are only matched whole, so they move to hash indexes. Text search reads a name up to 200,000 characters ([#745](https://github.com/mikeparcewski/wicked-estate/issues/745); 10922 before), so a word near the end of a long chunk, note or memory is found on Postgres as on SQLite. The generated search column is now `search_tsv2`: Postgres 16 cannot change a generated column's expression, so the old `search_tsv` and its index are dropped. Its other two fields (signature and doc) are still read up to 10922 characters each, and a worst-case name at the cap stays within tsvector's 1 MB limit. | this PR |
| Knowledge suite on both backends (C8) | `WICKED_TEST_KNOWLEDGE_BACKEND=postgres` (with `TEST_POSTGRES_URL`) runs every knowledge test engine in a fresh schema of a live Postgres. It panics, never falls back to SQLite, when the build lacks the `postgres` feature or the URL is missing, not `postgres://`, or names a schema. CI runs the knowledge crate and 11 MCP knowledge test files a second time this way. | this PR |
| Team store selection (D-6, #725) | Estate selects the team store from `WICKED_STORE_URL` alone, when it names Postgres, and reads no `WICKED_RUNTIME` (wicked-crew's auth setting). Order: `--db` > `WICKED_ESTATE_DB` > the team store > `.wicked-estate/graph.db`. A team store URL that is selected must carry exactly one `?schema=<name>` and a lowercase scheme, or the CLI command or MCP start fails before any connection, naming `WICKED_STORE_URL` and never its value. A `WICKED_STORE_URL` that does not name Postgres (a `postgress://` typo, another scheme, a path) is not a team store, as wicked-crew and wicked-garden classify it; the local store is served with one warning naming the variable (CLI stderr; MCP stderr, `initialize` and `tools/list` `_meta`), never silently. A Postgres pin never warns: crew's and garden's hand-off (`WICKED_ESTATE_DB` identical to `WICKED_STORE_URL`) is the team store, and a Postgres pin that differs from it is served as the store it names. A `--db` or `WICKED_ESTATE_DB` with an uppercase Postgres scheme is refused instead of opening as a local path, and a store variable that is not UTF-8 is refused by name instead of read as unset. `WICKED_RUNTIME=team` without a store URL no longer fails every CLI command and MCP start that names no store. This replaces 0.40.0's `WICKED_RUNTIME` rows for #725 (that release is unpublished). Library callers: `resolve_store_spec_from(explicit, store_url, estate_db, default)` drops its `runtime` argument, and the MCP's `ServerStatus::store_profile_warning` / `with_store_profile_warning` are now `store_warning` / `with_store_warning`. | this PR |

### Known limits

| Area | W | Behavior |
|---|---|---|
| Postgres store identity in the MCP collision guard (X2) | W4 | `store_key` applies only the defaults `PGHOST` or `localhost`, `PGPORT` or 5432, `PGUSER`, and `PGDATABASE` or the user. It does not apply the driver's `PGHOSTADDR`, OS user name or Unix-socket host defaults. So a spec that spells one of those values out and a spec that leaves it to the driver get different keys, and the guard does not report them as one store. |
| `MemStore` removed (C1) | W4 | Out-of-tree code that imports `wicked_estate_memory::MemStore` no longer compiles. It must import `wicked_estate_store::DomainStore` instead, and implement `rollback_batch`, `meta_get` and `data_version` if it implements the trait. |
| Name misses on a Postgres graph (A7) | W4 | A team MCP server logs no symbol-name misses: Postgres has no `search_misses` table (the trait's best-effort no-op), and `wicked-estate misses` reads a SQLite graph only. A Postgres table alone would be write-only data until the CLI reads it, so both land together. |
| A Postgres graph written before secret redaction, read by `context`, `clusters` or `drift` | W5 | These CLI commands do not refuse such a graph, as the other graph read commands do: they print symbol or resource names and locations only, so a secret inside an identifier is the only exposure (unchanged from before this release, and the same as on SQLite, whose reads do not withhold names). |
| A `--readonly` MCP server on a Postgres store at an older DDL | W6 | The server refuses the store (#730). When the store URL's password occurs as a substring of the refusal's detail, the credential scrub withholds that detail, so the reason ("not at this build's DDL") is not shown; the refusal and its hint (a writer must re-index or migrate the store) still are. |
| `SemanticSearch` on a Postgres graph (A8) | W4 | Not served: the Postgres store keeps embeddings (C2) but reports `vector_search: false`, and the MCP has no Postgres vector path for `SemanticSearch` yet. The server reports it in `tools/list` `_meta` and in the refused call. |
| Postgres `nearest` is a full scan (C2) | W4 | `nearest` reads every stored vector of the query's dimension over the network and scores it in the client, as SQLite scans its table; it has no vector index. Shipped recall does not call it: the memory and knowledge engines use the vector lane only with a semantic embedder, which no release build enables (or on an explicit vector-only memory recall, which no tool exposes). A pgvector index is the optional later step. |
| Postgres graph capability (C2) | W4 | `StoreCapabilities.vector_search` stays `false` on Postgres: the MCP server's `SemanticSearch` has no Postgres vector store yet, and the CLI's `index --embeddings`, `semantic` and `clusters` open SQLite. The memory and knowledge engines do not read the flag. |
| Postgres cross-edge store (C5) | W4 | Where SQLite accepts it and Postgres cannot, a write errors instead of landing: a text value with a NUL byte (Postgres `TEXT` cannot hold one), and an id or key over Postgres's B-tree entry limit (about 2.7 KB after compression; the knowledge plane allows ids up to 4096 bytes). The Postgres graph store keys its nodes and edges on the same text, so it has the same limit. |
| Postgres DDL upgrade (long text) | W4 | The DDL text changed, so every Postgres store runs its DDL once, on its first writable open by this build: it drops the old name, scope, annotation and reference indexes and builds their replacements, and it replaces the search column, which rewrites the whole `nodes` table and rebuilds its text index. That open holds the table's lock until it is done, so other processes' reads and writes of the store wait. Measured on postgres:16: 30 s for a store of 102,000 nodes (100,000 code nodes and 2,000 knowledge chunks; 363 MB) upgraded from the previous release's shape, on a 4-core laptop CPU; the time grows with the table. Until that open, a `--readonly` server refuses the store as not at this build's DDL (#730's rule). Upgrade every seat on a store together and run one build per store ([#747](https://github.com/mikeparcewski/wicked-estate/issues/747)): an older build's writable open runs its own DDL again, adds its column back, and can fail on a name too long for its B-tree. |
| Identifiers in Postgres B-trees | W3 | Symbols, file paths, edge keys and cross-edge ids stay in B-tree keys. They are built from code paths and identifiers, not content, and stay far below 2704 bytes in practice. A live-source section symbol is the one that can reach about 3.2 KB: a 128-byte source id plus a 512-byte doc key and a 512-byte section key, each of non-ASCII text, which `%XX` encoding triples. That section's write fails on Postgres. |
| Text search past 200,000 characters on Postgres ([#745](https://github.com/mikeparcewski/wicked-estate/issues/745)) | W5 | The Postgres text index reads a name up to its 200,000th character. A word only after that point in a longer knowledge chunk, note or memory is missing from recall on Postgres, silently. SQLite finds it. |
| Phrases deep in a long name on Postgres | W2 | tsvector keeps word positions up to 16383, so in a name of more than about 16,000 words the later words share one position. A multi-word phrase there does not match as a phrase on Postgres. Recall still finds the chunk through its single words (knowledge and memory recall query each word too); only the phrase list, which ranks exact phrases first, misses it. Before this release such text was not searchable at all past character 10922. |
| Memory maintenance on a shared Postgres store (B2) | W10 | `memory.reflect` (consolidation) and pack application are not serialized ([#737](https://github.com/mikeparcewski/wicked-estate/issues/737)). A reflect racing an erase of the same scope can write erased memories back as archived copies, or keep facts derived from them. A reflect racing a reinforcement can lose it, and `archive_group` or pack application racing an erase can leave a vector without its node. Until #737 is fixed, run `memory.reflect` and pack application from one host at a time, and never while an erase or a reinforcement of the same scope runs on any host. |
| Knowledge store failure disables memory (C7) | W6 | When the knowledge or cross-edge store does not open, the server serves neither memory nor knowledge (`domains_unavailable`). A Postgres knowledge store can fail on its own, for example when the database is unreachable. A failed memory store leaves knowledge served (#738), but not the other way round. |
| Cross-edges left after a knowledge removal ([#744](https://github.com/mikeparcewski/wicked-estate/issues/744) fix) | W4 | The links of the nodes a knowledge write removes are deleted after that write commits, so a process that dies in between, or a cleanup that fails then (an overlay error, or the 5 s bound), leaves those links in the overlay; the error names the ids, and nothing retries them (a retried `knowledge.forget` no longer finds the ids). Mostly they cost storage and read time: `knowledge.recall_about_code` drops a knowledge end that is gone, and `neighbors` skips a typed row whose owner is gone before its adjacency limit. Three reads can still see them: `neighbors` on a node with more than 50,000 rows on one side marks its answer `truncated`; a `run:` endpoint whose filings fill its 5000-row bound or the walk's 20,000-row budget (counted before the owner check, which fails closed) is hidden and the answer `truncated` (a removal's leftovers are rows owned by knowledge nodes, which approval plans never link to `control` ends, so these are rows of replaced link generations, as before this fix); and memory's cross-store fold (`OverlayMemStore`, `max_cross_nodes`, 64 by default) counts a row whose knowledge end is gone before its budget, so more than 64 leftovers on one code symbol can push live cross-edges out of a `traverse`. |
| Unreachable Postgres at startup (C7) | W4 | A server whose knowledge or cross-edge database does not answer waits for the pool's 30 s acquire timeout before it reports the store and serves. |
| One counter row per store (C4) | W4 | Every write commit to a Postgres knowledge or graph store updates the same `meta` row, so concurrent writers on one store queue on that row for the end of each commit. 4 writers × 10 commits counted exactly 40 in the test. A writer from a build before C4 does not bump the counter, so in a team on mixed builds a `neighbors` walk can miss a commit by that writer. |
| Read statement bound: whole-table reads (wicked-crew#2131 fix) | W4 | `all_nodes` and `all_edges` are one statement each, and PageRank, communities, cluster summaries and wicked-core's ranked symbols read through them. On a large store over a slow link (about 363 MB of nodes at 102,000 nodes) one of them can pass the 30 s bound and fails with the named timeout error. Not measured over 30 s. If it is hit, the fallback is a one-line raise of `READ_STATEMENT_TIMEOUT`. |
| Read statement bound: a reader behind a DDL upgrade (wicked-crew#2131 fix) | W4 | A read-only store's statement queued behind a writable open's table rewrite (30.0 s at 102,000 nodes, docs/team-runtime.md) fails with the named timeout error at 30 s instead of waiting for it. Run that open before the team's processes start, as the upgrade note says; the fallback is a one-line raise of `READ_STATEMENT_TIMEOUT`. |
| `SymbolIndex` lookups on a Postgres store treat a store error as absent ([#754](https://github.com/mikeparcewski/wicked-estate/issues/754) fix) | W3 | `PostgresStore`'s `SymbolIndex` adapter answers a failed lookup as absent: `by_name` returns an empty list and `get` returns `None`, because the trait's lookups cannot return an error. This affects only code that calls the adapter directly, on a writable or a read-only store. Indexing does not use it: it resolves against an in-memory index built with `all_nodes`, which returns its error. Not filed. |
| Read statement bound: what it does not cover (wicked-crew#2131 fix) | W4 | Writes run under the connection's default statement_timeout. The cross-edge overlay's reads run on pooled connections without the per-checkout setup, so they carry the last checkout's value (none, or a read-only store's 30 s). `statement_timeout` is enforced by the server: a dead network (no answer at all) is still bounded only by TCP. A server whose `lc_messages` is not English names the cancel with its own text: the error is still an error, without the estate name. |
| Read statement bound: per statement, not per call (wicked-crew#2131 fix) | W4 | The bound ends each statement, not a whole read. A call that runs many statements (wicked-core's requirements read runs one per domain, per requirement and per link) can take longer in total; on a store that stalls the first cancelled statement ends it, since those reads stop at the first store error. Getting each connection can wait up to 30 s more (the pool's acquire timeout), and decoding and sorting rows run in the client, outside any server bound. |



Minor release containing #726 (Refs #725). It is a minor bump because `wicked_estate_store::resolve_store_spec` and `resolve_store_spec_from` now return `ResolvedStore { spec, warning }` instead of `String`, which breaks library callers. No consumer repo calls them (wicked-core pins the estate crates at 0.36.2 and does not use this function).

### Fixed (store resolution, #725 / #726)

| Issue | Correction | Fix |
|---|---|---|
| [#725](https://github.com/mikeparcewski/wicked-estate/issues/725), W4-6 known limit | Under `WICKED_RUNTIME=team`, an explicit `--db` no longer makes the MCP server serve a local store silently. It still serves the store `--db` names, and it warns on stderr, in the `initialize` instructions and in the `tools/list` `_meta` (`wicked-estate/store`). The warning never prints a credential: it names the store as `display_spec` shows it (see the leak row below). | #726 |
| #725 | The CLI and the MCP server now resolve the store by one rule. The CLI used to read the profile before `--db`, so `WICKED_RUNTIME=team` without `WICKED_STORE_URL` failed every CLI command, even one that named its store, while the MCP served the same store silently. Both now serve the explicit store and warn. An unrecognized `WICKED_RUNTIME` value with `--db` is served and reported in both. Without `--db` it is still an error. | #726 |
| #725, pre-existing leak, W3 | A store URL's user and password no longer reach any output. Before, `index` printed the spec whole (`indexed . (postgres://user:password@host/db) → …`), so a team run put the store password on stdout, and SQLite's open errors repeated a misplaced URL. Every place the CLI and the MCP server print, log or return a store spec (stdout, stderr, errors, bus events, `initialize`, `tools/list`, tool errors) now goes through one rule (`display_spec`). Kept as given: a plain path, even with `@`, `=` or `?` in it (`/home/me@corp/graph.db`), and a `sqlite://` spec with no credential (`sqlite://project/graph.db`). Cut to its scheme: any other `scheme://` URL, with or without credentials (`postgres://user:password@host/db` → `postgres://…`, and `sqlite://user:password@host/d.db` → `sqlite://…`). Replaced by `<store spec not shown: it may carry credentials>`: a spec whose text before `://` is not a scheme name (`u:p@h://d`), or a spec without `://` that starts with a `scheme:` (`file:graph.db`) or carries a `user:password@` or a `password=` / `passwd=` / `pwd=` / `key=` / `secret=` / `token=` value (`host=h password=p`). When a library error names a spec that is not kept as given, each exact copy of the spec in it is shown the same way. If the error still holds a credential, or the text after the scheme, its detail is replaced by `<error detail not shown: …>`. A failed SQLite open keeps its error code. `--codegraph` now refuses any store spec that this rule does not keep as given. | #726 |
| #725 | Docs and site: `docs/team-runtime.md`, `docs/mcp-integration.md`, `README.md` and the site's storage section now say what happens: with `--db` under team, the server warns and serves the local store. Team users reach the shared store by naming the local graph in `WICKED_ESTATE_DB` instead of `--db`. The project `.mcp.json` recipe uses `${CLAUDE_PROJECT_DIR:-.}` (Claude Code does not expand `${workspaceFolder}`). | #726 |

### Known limits (store resolution, #725 / #726)

| Area | W | Behavior |
|---|---|---|
| MCP on Postgres, #725 | W4-6 | The MCP server still cannot serve a Postgres store, and memory and knowledge are still local SQLite. Under team, the bundled plugin (which passes `--db`) serves the local project graph and warns. Without `--db` the server refuses to start. |
| Inline short-flag values, #726 | W5 | A usage error for an unknown single-dash flag with an inline value (`-x=<value>`) still echoes the whole argument, so a credential typed that way is printed. This happens in the RetrievalTool bridge (`tool_bridge.rs:511`) and in `supports` (`main.rs:5364`, `:5414`). The shared parser and `--flag=value` hide the value. |
| Release binaries, #703 | W6 | Release binaries still refuse `postgres://`. Team mode needs a `--features postgres` source build of the CLI. |

## [0.39.2] — 2026-12-08

Patch release containing #709, #715, #721 and #722. W is the recorded severity × reach × introduced score; **W UNVERIFIED** means no individual score was sourced.

### Fixed

| Issue | Correction | Fix |
|---|---|---|
| [#707](https://github.com/mikeparcewski/wicked-estate/issues/707), W10 | Give same-stem JavaScript-family definitions distinct collision identities while preserving protected legacy ownership. | [#709](https://github.com/mikeparcewski/wicked-estate/pull/709) |
| [#710](https://github.com/mikeparcewski/wicked-estate/issues/710), W12 | Keep typed claims discoverable through the tested representative/owned-slot handoff paths. | [#709](https://github.com/mikeparcewski/wicked-estate/pull/709) |
| [#713](https://github.com/mikeparcewski/wicked-estate/issues/713), counted W8 portion | Let a returning same-file collision definition reclaim its eligible orphan collision ID and attached claims. Ambiguous legacy/repeated-definition W6 cases remain below. | [#709](https://github.com/mikeparcewski/wicked-estate/pull/709) |
| [#711](https://github.com/mikeparcewski/wicked-estate/issues/711), W8 | Resolve supported explicit-extension JavaScript/TypeScript imports through recorded module/export routes. | [#715](https://github.com/mikeparcewski/wicked-estate/pull/715) |
| [#720](https://github.com/mikeparcewski/wicked-estate/issues/720), W10 | Follow the recorded re-export instead of an unexported same-name local or class member. Named/default-local and opaque-default W5 cases remain below. | [#721](https://github.com/mikeparcewski/wicked-estate/pull/721) |
| [#717](https://github.com/mikeparcewski/wicked-estate/issues/717), W10 | Preserve default-export identity through supported module bindings and forwarding routes, including incremental target appearance, disappearance and designation changes. Ordinary named-import and narrow opaque-default W5 limits remain below. | [#722](https://github.com/mikeparcewski/wicked-estate/pull/722) |

The format-selection and dropped-semantics fixes for #702/#705 already shipped in 0.39.1. They remain part of the upgrade baseline, not new corrections in this patch. Crew invokes an external Estate executable and does not bundle these changes; install or upgrade that binary separately. New package versions trigger re-extraction; a same-version binary replacement requires `index --force`.

### Known limits

| Area and source | W | Remaining behavior and mitigation |
|---|---|---|
| Released fallback, #715/#709 | W5 = 5×1×1 | For ordinary named-import resolution, when an explicitly named file exists but yields no unique exact definition, released name tiers can select an unrelated same-name definition: unexported names, cyclic barrels, renamed aliases and exportless extension twins are examples. Traversal is bounded at 32 hops/256 states; unsupported/incomplete routes can also fall back. Prefer direct, explicit, unambiguous exports and inspect the graph. This is not a complete ECMAScript export table. Missing-file/root/label escapes retain refusal behavior. |
| Old encoded aliases, #715 | W6 = 3×2×1 | Merely adding a target does not make a plain-name probe discover an older encoded alias. Edit the caller or force re-extraction. |
| Missing stored context, #715 | W5 = 5×1×1 | A custom/legacy backend with neither recorded context nor parseable source cannot reconstruct import scope from seven stored columns. Supply supported context/source or force re-extraction. Unverifiable recognized scope is refused; read errors propagate. |
| Repeated definitions [#713](https://github.com/mikeparcewski/wicked-estate/issues/713), [#709](https://github.com/mikeparcewski/wicked-estate/pull/709) | W6 | Identical occurrences that move/reorder/disappear can no longer be matched safely to an old annotated occurrence. Old IDs stay reserved; typed rows are retained and semantic text is printed for deliberate recovery. Inspect the intended occurrence and use `annotate` to reattach fields. In the bounded 65-definition fixture, two reserved legacy ordinals leave one definition unrepresented; the two reported endpoint facts are not two missing definitions. Reduce the ambiguous repeats or give them distinct names. |
| Conflicting legacy owners, #713/#709 | W6 | A protected function and another file's protected parameter can claim an incompatible shared prefix during upgrade. The function keeps its ID; the conflicting slot's typed claims remain on the retired ID and its semantic fields print. Reattach the intended fields to the new slot with `annotate`. Claims are not transferred across files automatically. |
| Returning representative, #713/#709 | W6 | A deleted representative's bare-ID claims remain orphaned when the definition returns with a collision ID. Reattach the intended fields with `annotate`. Same-file orphan collision-ID reattachment is the corrected case; it does not imply automatic recovery for orphan bare IDs. |
| Extensionless imports [#712](https://github.com/mikeparcewski/wicked-estate/issues/712), #709 | W6 | Same-stem extensionless imports can remain ambiguous. Use explicit relative extensions. The positive import tests do not establish equivalent `require()` import-map behavior; verify that separate path before relying on it. |
| Postgres and backends without recorded call references, #709 | W6 = 3×1×2, introduced | When an unchanged `.js`, `.jsx`, `.mjs` or `.cjs` caller's parked call becomes resolvable, its Calls edge is written but argument/return value flow is omitted to avoid inventing owner IDs; 0.39.1 produced that flow. Edit or force-re-extract the caller now; a subsequent caller or callee change restores the flow. SQLite is unaffected. |
| Resource/concurrency boundaries, #709 | W UNVERIFIED | One collision family can exceed normal chunk-size caps; no per-family hard memory ceiling or new concurrent-annotation lock is added. Schedule indexing and annotation separately where those concerns apply and monitor unusually large families. These are operational mitigations, not newly verified limits. |
| Consumer and backend coverage, #709 | W UNVERIFIED; execution UNVERIFIED | Contract-store checks do not establish an entire live Garden journey or complete Core/Crew product coverage. Non-C PostgreSQL collation parity is unproven. Run the actual consumer/backend journey before claiming that coverage; source inventory is not execution evidence. |

### Re-export limitations

[#721](https://github.com/mikeparcewski/wicked-estate/pull/721) corrects the counted #720 W10 private-local/class-member collision. The remaining cases are distinct from that correction:

- **W5, pre-existing:** absent records, renamed/imported own exports and unreadable routes can still fall back to same-name resolution. Use explicit direct exports and inspect the Calls target.
- **W5, pre-existing:** converting a module into a barrel while retaining a private local can leave an unchanged caller's old edge until the caller changes or a forced index runs. Edit the caller or force indexing.
- **W5 = 5×1×1, accepted remaining behavior:** an ordinary named import `f` through a module that both exports local `f` as default and forwards another named `f` can still prefer the local. The same applies with the opaque `{default, "*"}` record. Import directly from the defining module or give the forwarded export a distinct name and inspect the Calls target.
- **W UNVERIFIED:** without the new record, an older/incomplete file's non-method definition can still bind under the existing fallback. A dotted TypeScript namespace export leaves the record absent. Re-extract with supported captures or use a direct supported export.

### Default-import scope and remaining limits

[#722](https://github.com/mikeparcewski/wicked-estate/pull/722) preserves default-export identity for supported local and forwarded bindings. A sequence default designates its final element only when that element itself is a plain identifier. A default-origin route that later follows a named export uses that export's recorded route; it does not acquire the ordinary named-root fallback described above.

- **W5, retained opaque-default compatibility:** a syntax-proven plain `import f from` call at the initial hop can still select a same-named local beside an opaque default value and a re-export, but only with complete valid route/local-export evidence. The optional `plain_default_import` hint proves the original plain-import syntax. The selected local is not proof of the JavaScript value actually exported. Expose the intended callable through an explicit named export and inspect the Calls target. Named-default specifiers (`import { default as f }`) and explicit or imported-local forwarding do not gain this compatibility fallback.
- **W UNVERIFIED:** bare modules use the indexed-file heuristic, not package-manager resolution. Prefer explicit relative modules and inspect the selected file.
- **W UNVERIFIED:** unsupported default forms remain unresolved outside the narrow compatibility rule above. Conflicting or incomplete evidence is refused. Use a supported explicit callable/export form; do not infer a Calls edge from the syntax alone.
- **W UNVERIFIED; execution UNVERIFIED:** combined default-plus-named import clauses have extractor coverage only, without a dedicated CLI fixture. Validate that journey or split the imports into tested forms.
- **W UNVERIFIED; execution UNVERIFIED:** actual old-binary/new-binary upgrade and downgrade runs are unproven. Writer-shaped store tests are narrower evidence. Keep a backup and validate the intended binary transition.
- **W UNVERIFIED:** old custom queries need the current import/export captures. Update those queries and force re-extraction. A same-version binary replacement requires `index --force`; a new release version triggers re-extraction.
- **W UNVERIFIED:** an older database without readable import evidence retains the legacy gap. Restore readable source/context and re-extract; old parked rows do not establish a safe default target.
- **W UNVERIFIED:** seven-column parked references, including older stored rows, do not retain the new syntax hint. Import-context recovery restores imports only and does not infer `plain_default_import` from an encoded alias. Fresh caller extraction supplies the syntax proof; edit or force-re-extract the caller when that proof is absent. The source inventory does not establish an opaque-default delete/re-add lifecycle or a complete live consumer journey.

Ordinary named-import fallback remains, including #721's accepted named/default-local and opaque-default W5 cases.

### Retained limits from 0.39.1

These remain visible when upgrading from the preceding release, although #709/#715 do not introduce them. Source: [0.39.1 release PR #708](https://github.com/mikeparcewski/wicked-estate/pull/708).

| Limit | W | Workaround / qualification |
|---|---|---|
| BAL is a heuristic structural extraction with at most five condition/action lines per block; mixed Blaze/BAL input is not combined and recognized Blaze rules take precedence. | W UNVERIFIED | Separate mixed formats and inspect extracted rules rather than assuming full language semantics. |
| An old empty Blaze RuleSet's annotations are not automatically reassigned to new BAL rules. | W UNVERIFIED | Use the dropped identifier/requirement/description output to reattach the intended fields. Deleted-node validation metadata is not restored. |
| Recovery output is not persistent storage. A crash after commit but before stderr printing can lose the recovery text. | W5 = 5×1×1 | Keep a pre-index backup and capture recovery output. Capturing stderr alone cannot repair a crash before printing. |
| Printed annotation text can enter caller logs or transcripts; large-drop performance is unverified. | W UNVERIFIED | Handle captured output according to the sensitivity of the annotations and validate large workloads separately. The native regressions do not imply a historical annotated upgrade replay. |

## [0.39.1] — 2026-12-07

### Fixed

- IBM ODM BAL `.brl` files use the existing BAL extractor when no Blaze rule is recognized, retaining their rules instead of silently returning an empty rule set. Unsupported empty results emit a bounded `RULES-PARSE` diagnostic. README and FEATURES describe the same supported formats (#702).
- Rule-like comments and quoted text do not override BRL format selection. English possessives and escaped Unicode remain intact, and fallback RuleSet identifiers for uppercase `.BRL` filenames stay unchanged when those RuleSets remain (#702).
- Re-indexing prints each dropped annotated symbol's identifier, requirement and description beneath the unchanged `SEMANTICS-DROPPED` count. Quoted text preserves whitespace, quotes and backslashes, distinguishes absent (`(none)`) from empty values, and is not truncated. Surviving symbols keep their stored semantics and validation time (#705).

### Known limits

- BAL extraction is a heuristic structural map with up to five condition/action lines per block. Its rules are ungrouped; mixed Blaze/BAL files are not combined. Recognized Blaze rules take precedence.
- An unrecognized BRL file retains its existing empty Blaze RuleSet and File node with a `RULES-PARSE` diagnostic. Unchanged files re-extract after the release version changes; a same-version development build needs a fresh database or a forced index.
- A BAL file indexed by 0.39 or earlier can carry an empty Blaze RuleSet. The first re-extract replaces it with the real BAL rule nodes; annotations on the old empty node must be re-attached to the appropriate new rules (#705).
- Recovery is printed to stderr; it is not a persistent archive or automatic reassignment to replacement symbols. A process crash after the database commit but before the print can lose that recovery text. Validation metadata on a removed node is not restored. Emitted annotations can also appear in caller stderr logs or transcripts. Large-drop performance is unverified.
- Matching symbols in same-directory JS-family files that share a filename stem can still collapse to one node, leaving only one representative definition visible (#707). This correction is not included in 0.39.1.

## [0.39.0] — 2026-12-05

Minor release on the train-27 cut 28b52298, carrying 1 PR since 0.38.1: #699 (plus the docs-only #696 and #697). Minor, not
patch: #699 adds an MCP tool, `ExportScope` (36 tools to 37).

### Added

- `ExportScope`, a read tool that returns the complete graph scope of one symbol name, or a refusal, never a partial answer (wicked-garden#1652). The scope is every node named `name`, the `import` nodes matching `import_like` (SQLite `LIKE`) with everything their files contain, and the `edge_kinds` walk from the named nodes in `file` within `depth`. Nodes and edges come as full records: every edge of a seed in both directions, and each leg node's edges in its leg's direction short of the horizon. The reply carries the commit the graph was indexed at. `head` is required: a graph indexed at another commit, from a dirty tree or with no recorded commit is refused. A depth outside 1 to 16, a malformed optional argument or a scope over 2000 nodes or 20000 edges is refused, not cut. The reply is not response-cached, since a cached reply would skip the revision check. Replies page under the R4 budget with fingerprinted cursors; a single row wider than the budget comes whole on its own page with a diagnostic, and a request whose echoed fields are wider than the budget makes every page exceed it. The server reads the export (revision, nodes, edges) and the index markers in one SQLite read snapshot (`SqliteStore::read_snapshot`, used by `export_in_snapshot`), so an index or any other write another process commits meanwhile is wholly in or wholly out of it, and refuses an export of a graph whose index is running (or was interrupted) or that kept an unreadable file's older rows. Garden's patch flow builds its db from it on a container seat, where the graph is only reachable through crew's broker. The MCP server now lists 37 tools.

### Upgrade note

- No action needed. The first `index` of each repository under 0.39.0 re-extracts every file, because a change of the
  binary's version forces a full re-extraction (`indexed_version`). A caller of `ExportScope` must name the commit its
  tree is at (`head`); a graph indexed before that commit is refused as stale until it is re-indexed.

## [0.38.1] — 2026-11-29

Patch release on the train-20 cut 7baa2ec5, carrying 1 PR since 0.38.0: #693.

### Fixed

- XML rules siblings with identical content (for example, two Salesforce Flow conditions on one secret field, which
  redaction masks to the same bytes since 0.38.0) stay separate nodes with their own `Evaluates` edges, instead of
  merging into one. The first keeps its id `…~<digest>`; the second and later take `…~<digest>.<n>`, in document order
  among those identical siblings only (#692, #693).

### Upgrade note

- No action needed. The first `index` of each repository under 0.38.1 re-extracts every file, because a change of the
  binary's version forces a full re-extraction (`indexed_version`), so a node 0.38.0 merged splits then.

### Behavior change

- Two byte-identical conditions in the source are now two nodes instead of one: after redaction, a duplicate cannot be
  told from a masked pair.

### Known limits

- An element whose own name spells out another element's suffixed key (a label `Age~<digest>`) keeps that key, and the
  sibling moves to the next suffix. Only the file's own author can write such a name; before this release the two
  merged into one node.

## [0.38.0] — 2026-11-28

Release on the train-19 cut 8addcc73, carrying 9 PRs since 0.37.1: #677, #681, #683, #684, #688, #687, #691, #689, #690. Minor, not patch: the XML rules formats are in the default build (#681), and stores move to redaction epoch 2 (#690). The entries were written from each PR's changelog entry (from the PR description where it had none).

### Upgrade note (one time per store)

- A store written by an earlier build is migrated once, on its first write open by 0.38.0 (redaction epoch 2, #686, #690): its stored text is re-redacted, derived records are cleared and every file is marked for re-extraction, and the file is vacuumed. The next `index` then re-extracts every file, so it takes about as long as a full index; later runs are incremental again.

### Added

- `index` reads CLIPS/Jess (`.clp`), IBM ODM IRL (`.irl`), Drools GDST (`.gdst`), Camunda DMN, Progress Corticon, Salesforce Flow (`*.flow-meta.xml`), and AWS Config rule and Azure Policy definitions (`.json`, by their shape) into the rules graph. The XML formats are in the default build (#667, #681).

### Fixed

- Redaction: XML values under secret names are masked in stored text and nodes: element text, name/value pairs (Hadoop, Maven, Salesforce Flow) and key/value attribute pairs (.NET, Camunda) (#686, #690).
- DMN and Salesforce Flow elements that share a name are separate nodes, with ids from the format's own ids, so adding, moving or reordering elements does not move a requirement annotation (#673, #675, #677).
- A Drools GDST decision table links to its condition columns (`Evaluates`) and action columns (`Produces`) (#682, #683).
- Two XML rules conditions on one field whose literals differ only in spacing are two nodes, not one; re-indenting, attribute order and CRLF line ends keep their ids (#679, #684).
- NOT-INDEXED reasons for Db2 DDL, CICS CSD, HLASM macro members, mainframe control cards and scheduler definitions say what the graph lacks and that the extractor is deferred; getting-started no longer calls unread files "silently skipped" (#662, #687).
- A file saved mid-run that was re-extracted only because of another file keeps the nodes other files bind to, so a caller's edge is not left dangling and pruned (#671, #689).
- A read-only open that refuses a store names the writer's and the reader's versions; a writer open records `meta.writer_version` (#601, #691).

### Internal

- test(dmn): drop a useless `format!` that clippy 1.100.1 rejects (#688).

## [0.37.1] — 2026-11-27

Release on the train-18 cut 62960bea, carrying 5 PRs since 0.37.0: #663, #668, #669, #670, #680. The entries were written from each PR's changelog entry.

### Fixed

- NOT-INDEXED names the feature (`xml-rules`) or the open issue (#667) a rules format needs, and the README lists what the release binary indexes (#620, #663).
- NOT-INDEXED for the mainframe formats without an extractor points at the open #662 (#623, #663).
- An incremental `index --codegraph` run that mints a definition sharing a name with one an unchanged caller is bound to re-binds that caller, as a full index does (#660, #668).
- IBM ODM IRL rules inside comments are no longer indexed as live rules, and braces inside strings no longer cut a rule's conditions or actions (#665, #669).
- A parenthesis, `;` or `=>` inside a CLIPS string no longer hides later rules or turns conditions into actions (#664, #669).
- AWS Config rules (owner AWS, CUSTOM_LAMBDA or CUSTOM_POLICY) and Azure Policy definitions (a documented effect, or `[parameters('effect')]`) keep their names, descriptions and effects after redaction. Parameters, condition values and deployment details stay masked; other effect parameter names stay masked as before (#674) (#667, #670).
- A JSON Schema that declares a `policyRule` property is no longer read as an Azure Policy, and `.JSON` rule files are read (#667, #670).
- A config file with a duplicated key (for example a JSON AWS Config rule or Azure Policy definition with `ConfigRuleName` twice) is no longer trusted as a governance document. Its values get the default masking instead of that document type's trust (#676, #680).

## [0.37.0] — 2026-11-27

Minor release on the train-17 cut 1235c5ef, carrying 2 PRs since 0.36.2: #584 and #659. The minor bump is for #584, a new opt-in index mode. The entries were written from each PR's changelog entry (the PR title and summary where it had none).

### Added

- **Opt-in codegraph import** (#584; closes #590, #591, #593, #594, #595, #596, #597, #652, #657). `index --codegraph <bundle-dir>` (and `watch`) hands extraction and resolution for TS/JS, Java, Kotlin, C#, Scala, Swift, VB.NET, C/C++ and PHP to the pinned codegraph 1.6.4 bundle, and maps its facts onto estate's own ids. Without the flag nothing changes. The import refuses on any platform without a pinned bundle digest (only darwin-arm64 today), and estate's own pipeline then runs. A file codegraph cannot answer for keeps estate's pipeline (`CODEGRAPH-SKIPPED: <path> <reason>`); a failed codegraph run stops the index (`CODEGRAPH-FAILED:`) before any node or edge is written.

### Fixed

- `index --codegraph` binds calls to the definitions it mints on the same run, reports minted nodes lost by a file that falls back at mapping time, and compares codegraph's columns in bytes, so calls after non-ASCII text on one line bind their own targets (#654, #656, #653; #659).

## [0.36.2] — 2026-11-26

Patch release on the train-16 cut 890b42e6, carrying 6 PRs since 0.36.1: #638, #640, #642, #643, #645, #648. The #642, #643, #645 and #648 entries were written from each PR's changelog entry.

### Fixed

- Vendored grammars' hand-written C is reviewed, fuzzed and kept that way (#322). `vendor/SCANNER-REVIEW.md` records a line-by-line review of each of the 9 hand-written C files and headers against its git blob, and CI fails when a scanner changes without a new review. The review found that a `.cfs` file ending inside a `queryExecute("` string hung its parse: cfscript's query-text scan now stops at the end of the input, as a marked local patch (`WICKED PATCH 1`); `wicked-estate-tree-sitter-cfml` 0.26.23 carries it. The intake record holds the patch and checks that undoing it gives upstream's file. The review's other findings are #634 and #636 (fixed) and #631 (filed). CI fails a vendored `build.rs` that does more than compile C with `cc`. On PRs that touch `vendor/`, CI runs `scripts/fuzz-smoke-vendored-parsers.py`, a deterministic fuzz smoke of every parser built from its `grammar.json`, and the extractor's `cobol_scanner_fuzz_smoke` test fuzzes the COBOL scanner; a crash or a hang fails. Nightly coverage-guided fuzzing is #630.
- COBOL: extraction no longer rescans the whole file for each paragraph in five places (#627). Paragraph ends come from the classifier's per-file tree index, and each paragraph's end line from newline offsets found once. Each definition's enclosing chain, each paragraph's container, each reference's enclosing definition and each literal CALL's program come from one sorted sweep instead of a scan of every definition; the chain and reference sweeps serve every language, with the same answers as before. A 96k-line program of PERFORM THRU ranges extracts in 0.96 s instead of 18.9 s (release build).
- `memory.learn` now stores at its `scope` and `tier` arguments instead of always at the root scope and the semantic tier, so a fact learned for one project no longer appears in every project's recall. A malformed scope or a tier outside `semantic`/`procedural` is refused (-32602), and a store that cannot learn at a scope refuses it (-32603). `MemoryApi` gains a provided `learn_at` method; its default refuses anything but the root semantic learn (#619).
- CFML: an unterminated or unbalanced `<!--` comment no longer makes extraction quadratic. The vendored scanner ends a comment still open at the end of the input at its last `-->`, or at the end of the input when nothing closed (`WICKED PATCH 4`), instead of failing the scan and being retried at every later `<!` (#631).
- COBOL: an `ALTER P TO PROCEED TO Q` now gives P a conditional `Calls` edge to Q (`cobol_conditional`), so a paragraph reached only through an altered `GO TO.` no longer reads as dead, and its calls stay in the program's lineage. An `EXIT SECTION` now gives its unit a `Calls` edge into the next section (`cobol_fall_through`) (#622).
- COBOL: the CICS/SQL links supplement no longer scans every paragraph, section or program for each EXEC CICS, EXEC SQL, data use or label it reads. A file with a paragraph per CICS `LINK` is extracted in time linear in its size (#641).

## [0.36.1] — 2026-11-26

Patch release on the train-15 cut 2df58408, carrying 7 PRs since 0.36.0: #615, #628, #629, #632, #635, #637, #633.

### Changed

- **COBOL control flow is read from the grammar** (#585). A paragraph or section whose statements do not end its run (GOBACK, STOP RUN, an unconditional GO TO) now `Calls` the next one, tagged `cobol_fall_through`. A program `Calls` only the paragraph where it starts, not every paragraph no statement names, so a paragraph that control never reaches has no caller. `GO TO … DEPENDING ON` targets and DECLARATIVES handlers (called from the I/O statements on their files) are tagged `cobol_conditional`. Re-index COBOL sources to get the new edges.

### Fixed

- COBOL: indexing no longer hangs on a file whose last line ends inside the sequence area (columns 1-6), such as a short final line or a DOS end-of-file byte. The vendored scanner's loop over those columns had no end-of-input check; it is now its fifth marked patch (#634)
- Every vendored tree-sitter parser is now generated by one pinned CLI, tree-sitter-cli 0.25.10, at ABI 15 (#322). `scripts/regen-vendored-parsers.py` regenerates all 13 from their `grammar.json`; upstream `grammar.js` never runs, and in-house trees are first generated from our own `grammar.js`. CI runs it and fails on any diff (it used to check APEXlang only). The seven in-house parsers moved from ABI 14 to 15 with no change to their parse tables. cfml, vb6 and vba changed only in their generator comment. VBScript's upstream parser came from an older CLI: regenerated, its hidden `_equal` rule now holds an anonymous `=` token. Its query captures are identical on every one of 576 inputs that parse without errors (8 of 143 texts from the VB tests and smoke fixture, and 568 of 3,000 mutations of them). They differ on 13 mutations, all of which both parsers reject (error recovery). `FEATURES.md` and `PLUGIN.md` now name the pinned CLI, and `PLUGIN.md` no longer suggests `--abi 14`. Crates: abl, crystal-formula, foxpro, informix4gl, lotusscript and powerscript 0.1.2, rpg 0.1.4.
- COBOL: the behaviour classifier no longer makes indexing a large program, or a file of many programs, quadratic in its size. It does its per-file work once per file instead of once per definition: one tree walk, the free-format check, and the error scan (#582)
- Vendored grammars state exactly the license their upstream declares (#322). vb6, vba and vbscript upstreams ship no LICENSE file and state no copyright notice, so their LICENSE and NOTICE entries no longer carry the invented `Copyright (c) 2023 <handle>` lines. vbscript is now `MIT AND ISC`, because its upstream declares both; NOTICE carries the ISC text. Each upstream-derived tree records the upstream commit its sources match. The four published grammar crates (`wicked-estate-tree-sitter-vb6`, `-vba` and `-vbscript` 0.1.2, `-cfml` 0.26.22) now package their LICENSE. CI checks every third-party tree against an intake record of what upstream declares.
- Three memory faults in vendored scanners, each fixed as a marked local patch with a test (#636). cfml's `deserialize` could read past its buffer when the HTML tag stack filled the serialization buffer (`WICKED PATCH 2`); its `cfset`, `cfreturn`, `cfelseif` and `cfelse` start tags leaked their names (`WICKED PATCH 3`); the COBOL scanner's keyword matcher read a short keyword past its end while a longer one still matched (`WICKED PATCH 6`). The intake record holds the cfml patches and checks that undoing them gives upstream's file. `scripts/test_scanner_memory.py` drives each fault in a small C harness with guard pages, counting allocators and UBSan.
- `wicked-estate-extract`'s license is now `MIT AND UPL-1.0`: the crate ships the in-house APEXlang grammar, which is derived from Oracle's UPL-1.0 EBNF. A test checks that the crate's license names each vendored tree it ships (#322).

## [0.36.0] — 2026-11-25

Minor release on the train-14 cut d5d42e30, carrying 10 PRs since 0.35.11: #600, #602, #603, #604, #607, #606, #599, #609, #608, #605. It is a minor version because `ViaEdge` is now `#[non_exhaustive]` (#575), a semver break for a 0.x crate.

### Added

- `wicked-estate convert` returns one document as Markdown, or a typed refusal (#602)

### Changed

- **COBOL: a paragraph name that repeats in two sections of one program now gives each paragraph its own node (#580).** Such paragraphs get a section-qualified id, `…#PARA(SECTION).`. Before, they shared one node, so both bodies' calls and data uses landed on it, and `PERFORM PARA OF SECTION` between them was dropped as a self-jump. `PERFORM PARA OF SECTION` now binds to the named one. Ids of paragraphs whose names are unique in their program do not change. Re-index note: when a second paragraph of the same name is added in another section, the earlier paragraph's id changes too (unless it sits before any section), so annotations or pins on that earlier id need re-pointing after the next index.
- `wicked_estate_core::ViaEdge` is `#[non_exhaustive]` (#575, from #559), so a later field is not a semver break. Code outside the crate can no longer build one with a struct literal; it reads the fields as before.

### Fixed

- COBOL: recovery that takes over a parse ends linearly and is reported (#600; #583, #578)
- Every `path` hop carries its call site (#603; #357)
- `convert`: the child deadline, and typed refusals for output and secret files; #501's timed test made deterministic (#604, #556 round-2 follow-ups)
- `convert` and extract: every lexical frame is counted, and the mask is applied before `deadline=` (#607, #604 round-2 follow-ups)
- `changed-since` maps git's paths onto the graph's stored paths (#606; #352)
- `changed-since`: a graph used from another worktree, a clone or a moved checkout still maps (#609, #606 round-2 follow-up)
- Store: an O(log n) open-time FTS check on a verified store (#599; closes #589)
- Store: the read-only currency check does not require objects that only writes touch, so a graph an older writer left opens read-only (#605; #601)

## [0.35.11] — 2026-11-24

Patch release on the train-13 cut da841662, carrying 12 PRs since 0.35.10: #549, #566, #567, #569, #568, #561, #572, #586, #588, #571, #573, #579.

### Changed

- State the edge set rank, hotspots and communities count (Calls + Imports only) (#566)
- Semantics carry-over without node scans or a second lookup; SQLite restore uses a cached statement (#567)
- Provenance rows and NOTICE attribution for all 12 vendored grammars (#569)
- Pin the x86_64 macOS floor and check it on the shipped binaries (#568)

### Fixed

- **Documents are converted in a supervised child, and skipped documents stay visible (#442, #457, #443).** `wicked-estate` and `wicked-estate-mcp` now convert each PDF/Office/ODF/RTF/EPUB document in a child process of the same binary, with a 1 GiB memory budget and a 120 s deadline. A crafted PDF (for example an absurd predictor `/Columns` that made lopdf allocate ~8 GiB at load) is skipped with a reason instead of killing the indexer or the MCP server, and a converter crash ends only the child. Skipped documents are recorded per repo: `index` prints every recorded `DOC-SKIPPED` line on each run, `stats --json` gains `skipped_documents {count, files}`, and freshness diagnostics name them, including on unchanged runs. Behaviour change: `DOC-SKIPPED` lines repeat on every index run until the document converts or is removed. (#549)
- The release workflow's version bump rewrites only `[workspace.package]` and the internal wicked-estate-* path pins, leaving third-party pins such as `zip` untouched (estate#479) (#561)
- Scope-bound replace_source; bounded link diagnostics and live-member relink (#558, #559) (#572)
- Refs carry their role; free-format and continued literals parse (#545, #544) (#586)
- Name-prefix lookups search only the prefix's range (#588)
- No trigger on the FTS shadow table; defensive SQLite clients read the store (#571)
- An edge two files assert survives the removal of either (edge contributions, #543) (#573)
- Parse to EOF, PERFORM THRU and GO TO calls, paragraph-scoped edges (#579)

## [0.35.10] — 2026-11-22

Patch release on estate main d8c342e7 (0.35.9 plus #564), carrying 1 PR since 0.35.9: #564. There is no GitHub Release for 0.35.9: its publish run could not draft one (the crates.io wait failed on the vendored grammar crates, #563). The 0.35.9 crates are on crates.io; the prebuilt binaries ship in the 0.35.10 GitHub Release.

### Fixed

- **Fixed:** the Publish workflow's crates.io wait now checks each crate at its own manifest version, so the vendored grammar crates no longer keep it from drafting the GitHub Release (#563). `scripts/publish.sh --list-versions` prints the `crate=version` pairs, and `publish.sh` rejects unknown arguments. (#564)

## [0.35.9] — 2026-11-22

Patch release on the train-11 cut 3adf57aa, carrying 24 PRs since 0.35.8: #527, #528, #529, #530, #531, #534, #535, #536, #537, #538, #539, #540, #541, #542, #546, #547, #550, #551, #552, #553, #554, #555, #557, #560.

### Added

- Write-batch (one lock, one transaction, one event); annotate --symbol and semantics refuse an id that is not a node. (#547)
- extract: constrained Pydantic models (`Literal`, `Field(pattern=…)`, `extra="forbid"`, `frozen`) are classed `real`, not `data` (#434). (#550)
- extract: callables in Java/C#/Apex/PHP/Kotlin/Scala/TS/JS record `has_body`. Overloads in Java/C#/Apex/Kotlin/Scala get distinct ids (`name(+k).`), and name resolution binds the whole overload family. Merged TS declarations carry `merged_kinds`. TS namespaces emit Namespace nodes (their members' ids now nest under `N#`). Java interface constants and Scala `var`s are captured (#377). (#550)
- **Added** `memory.retire`, `memory.unretire` and `memory.list {retired: true}`: a memory can be hidden from recall, listed and restored with the same id; `memory.erase` still removes for good (#376). (#552)
- **Added** org/team memory locks: a pack-locked memory cannot be captured over, erased, retired or rewritten by consolidation; recall inherits locked org/team memories; `memory.list {admit_for}` shows the recall admission; `apply_pack_memories` / `pack_memories` for the verified pack sync (#364). (#555)
- **Changed** a plain capture into a one-segment `org:` or `team:` scope is refused (pack-only layer) (#364). (#555)
- **blast-radius rows say how they were reached** (#450): every dependent row (CLI `--json` and MCP `BlastRadius`) carries `via`, the edges (any kind, at most 3, `via_omitted` counts the rest) to the start or to rows one ring in, so a client can draw true ring-to-ring edges. (#557)
- **MCP answers carry the cross-repo link state** (#419): MCP `BlastRadius` and `Path` (and CLI `path --json`) carry `link` (generation, stale, moved members, coverage), measured after the response cache, with a `LINK-STALE` line naming the relink command. (#557)

### Changed

- **Publish CI only drafts the GitHub Release, after crates.io serves every crate; coord publishes it after certification (#482).** A new `registry` job polls crates.io's sparse index for every crate `scripts/publish.sh --list` names (new mode) and fails after 15 min; `github-release` now needs it and the binaries, creates the tag's Release as a draft and attaches the five archives and `SHA256SUMS` to it, never sets Latest and leaves an existing Release's state and notes alone. Coord publishes it after JOURNEY CERTIFIED with `gh release edit v<X.Y.Z> --repo mikeparcewski/wicked-estate --draft=false --latest`; until then `releases/latest` (what wicked-installer downloads) stays on the previous certified release. (#535)
- CI: pushes run CI on `main` only; a PR branch runs CI once, as its pull_request run. (#554)

### Fixed

- memory.recall: vector hits need cosine >= 0.55, so a query with no real match returns an empty list; Working-tier matches never outrank other tiers (#516). (#527)
- Index: an interrupted forced re-index can no longer let a rollback retry keep stale output (#477), and a file that stays unreadable after an upgrade is recorded and named instead of forcing a full re-extract on every run (#476). (#528)
- **Fixed:** MemStore and SurrealStore now drop a symbol's semantics when `remove_file` deletes its node, so a re-added symbol no longer brings back an old requirement or approval, and restoring an empty semantics record stores nothing (matching SQLite and Postgres) (#461). (#529)
- **`memory.reflect` description no longer says nothing is deleted (wicked-estate#395).** Reflect first deletes working memories older than 24 h (a summary built over one is removed, then rebuilt from its surviving durable sources), then distils, promotes and archives. The tool description now says so. Delivered by [wicked-crew](https://wc.wickedagile.com) run `c98640d8-63fa-529d-9a36-a121c6370def`. Merge stays human: the phase opens the PR, never merges it. Delivered-By: wicked-crew run c98640d8-63fa-529d-9a36-a121c6370def (#530)
- **Fixed:** a semantic write (description, requirement, validation claim) committed by another connection while a re-index ran could be overwritten by the re-index's restore of the older value. The snapshot is now read inside the batch that restores it, and on Postgres semantic writes wait for that batch (#463). (#531)
- **Fixed:** SQLite write batches that read before writing (re-index chunk batches, semantics restores, knowledge proposal rollbacks) and a support-fact replacement outside a batch no longer fail with `SQLITE_BUSY_SNAPSHOT` when another connection writes at the same time; they start as `BEGIN IMMEDIATE` and wait on the busy timeout instead. (#532) (#534)
- **Fixed (#447):** mainframe exports: `.prc`/`.proc` PROC members are indexed by the JCL extractor and `.dcl` DCLGEN members as COBOL copybooks (with their Db2 table definitions); a `.ctl` is read as VB6 only when it has a VB6 `VERSION` header, so IDCAMS / Db2 control cards are no longer parsed as Visual Basic; every walked file the index does not read is reported at the end of the run as `NOT-INDEXED: .<ext>: <n> file(s): <reason> (e.g. ...)` plus a total line, on every run. (#536)
- The COBOL `exit_only` stub rule keeps more uncertain paragraphs real and stubs fixed-format labels it used to miss (#475, #473, #465). A `>>SOURCE FORMAT FREE` or `$SET SOURCEFORMAT"FREE"` directive keeps every paragraph of the file real. The same directive detector and the same columns 73-80 card rule as the COBOL links pass decide the format, so a statement word past column 72 in a free-format file is no longer read as identification text. Identification labels with punctuation (`PROG.CBL`, `V1.2`) no longer keep an exit-only paragraph real, and neither does a floating `*>` comment that runs past column 72. A `D` or `-` in column 7, or a statement the grammar dropped after the last paragraph, keeps it real. Implemented by codex (gpt-6.1-sol); reviewed by the lane. (#537)
- Restore_node_semantics gets a safe default and a capability check; #459 leftovers (#460, #472). (#538)
- **Memory and knowledge stores redact secrets (#406).** Captured memories, knowledge writes and ingests, and proposal payloads mask known token shapes, URL credentials, private keys and secret-named assignments (`DB_PASSWORD=...`, `password: "..."`) before storage, embedding and FTS; reads mask too. Clean an existing store with `wicked-estate redact-store --db <memory.db|knowledge.db>` (WAL truncated, VACUUM, counts only). (#539)
- **Script blocks and code bindings are redacted structurally (#435, #410).** A secret-named binding in a Vue, Svelte or HTML `<script>` block (`lang="ts"` too) is masked like one in a `.js`/`.ts` file, and `credentials*.vue` / `.svelte` files are indexed as code. A code literal's binding is now read from the syntax tree, so a long type annotation or comment between the name and the value no longer hides it. (#540)
- Fixed: indexing a large TypeScript repo no longer needs gigabytes per large file. Each call reference now carries only its own import entry, not a copy of the file's whole import map, and source bytes are no longer held for the whole run (#422). (#541)
- Fixed: after a killed or failed index, the next plain index re-extracts everything, so edges the interrupted run never wrote are restored (#404). (#541)
- Fixed: an incremental index re-binds references when a same-name definition is added or removed, matching a full index. Deletion-only runs now resolve and prune too (#425). (#541)
- **COBOL paragraph spans end on their own last line** (#445). `source` and line evidence for a paragraph no longer overlap the paragraphs after it. (#542)
- **JCL is read as logical statements** (#454, #408). Fixed: (#542)
  - quoted operands and continuation cards (trailing comma, column-71 string, column-72 comment);
  - `DD DATA`/`DD *` with `DLM=` (continued, quoted, or ended by the next `//` card);
  - DSN on continuation cards, now linked: CardDemo has 110 of them;
  - `EXEC proc,PGM=x` is no longer read as a program call;
  - unnamed EXEC steps now appear. Step ids no longer contain the card's line number.
- **COBOL names are case-insensitive** (#408). Lowercase sources (`program-id. pricepgm.`, `call "pricepgm"`) now link: COBOL definition and reference names are stored in uppercase, as the compiler folds them. (#546)
- **COBOL EXEC SQL reads comments and delimited identifiers** (#408). A `-- END-EXEC` or `EXEC CICS` inside a SQL comment no longer cuts or adds links, and `FROM "APP"."ORDERS"` links the table. (#546)
- **COBOL dynamic calls see more assignments** (#408): `SET P1 P2 TO ENTRY 'X'` and `MOVE 'X' TO A(I + 1) B`. (#546)
- resolve: a JS/TS function or variable nested in a function or block is no longer bound by name from outside its scope (#495). (#551)
- extract: a local value alias (`var Card = Selected`) follows its initializer to the import or local definition instead of parking (#494). (#551)
- extract: JS write tracking handles loop back-edges, `finally` writes, more than 32 writes, nested pattern defaults, and nested `let` scopes in one walk (#504). (#551)
- **Added** `knowledge.forget {id | source | scope_prefix}` and `knowledge.ingest {replace_source: true}`: knowledge can be erased and replaced by its exact source, citation-form sources included (#403, #365). (#553)
- **Added** `knowledge.recall {require: [...]}`: recall only items derived from the required sources, filtered before ranking and the budget (#397). (#553)
- **Fixed** a `--readonly` server with no memory store refuses `proposal.submit` instead of answering an id for a proposal it never stores (#375). (#553)
- **Fixed:** `Path` (MCP and CLI) no longer claims "no route exists" when reached symbols have unresolved outgoing references. It reports `unresolved_on_frontier` (additive) and says "not a proven absence" unless that count is 0 (#348, in-freeze slice). (#560)

## [0.35.8] — 2026-11-20

Patch release on main 190e5b99, carrying 11 PRs since 0.35.7: #507, #509, #510, #512, #514, #517, #518, #521, #524, #525, #526.

### Added

- **`blast-radius --id <symbol-id>` (wicked-estate#451).** Returns the same JSON as the name form for exactly one
  symbol, instead of the union of every symbol sharing a name. The name form is unchanged.

### Fixed

- **Full indexing bounds extraction memory (wicked-estate#422).** Changed files are extracted and
  written in chunks of at most 16 MiB of source bytes or 512 files (an oversized file runs alone),
  releasing each chunk's extractions and redacted text before parsing the next. Removal, extraction,
  graph writes and semantic-field restoration stay in one transaction. Source bytes and references
  needed for resolution still remain resident.

- **A graph lacking only the FTS rowid migration marker is refused on the private copy too (wicked-estate#508).**
  The copy's check refused only on a missing table, index or column, so a graph whose sole difference was the unset
  FTS marker fell through to the ordinary open, which created a `-shm` before refusing. A failed check that ends on
  SQLite's own "attempt to write a readonly database" is now evidence too: the check only reads unless a writer's
  migration is pending, and the copy is a plain private file, so that error means a migration is pending. Any other
  failure (a lock, an I/O error, a corrupt copy) is still undecided.

  **Known limit, accepted.** When no private copy can be made or checked (no temp space, a temp directory that is the
  graph's own, a copy SQLite cannot open, or a graph over 1 GiB), the ordinary read-only open still runs and can
  create a `-shm` before refusing an older graph. The ways to read a framed `-wal` without creating a `-shm` on the
  original are not safe for a reader that must not disturb the graph: an `immutable` open ignores the `-wal` (on a
  graph whose tables were all created in the `-wal` it sees no table at all, so it would refuse a current graph); a
  plain read-only open creates the `-shm`, and `nolock=1` fails with "unable to open database file" (both observed
  on SQLite 3.54.1); and the no-lock VFS (`vfs=unix-none`, with `locking_mode=EXCLUSIVE` so the wal-index stays in
  memory) can read a framed `-wal` without creating a `-shm`, even on read-only files, but by design it takes no
  locks (SQLite's VFS documentation, https://www.sqlite.org/vfs.html), so it can read a torn state under a live
  writer: it bypasses that writer's lock (the #506 design review found that race, W16, and dropped the approach).
  Refusing instead would turn away current graphs whenever temp space is
  short or the graph is large, a worse outcome than a leftover `-shm`, which is disposable and which SQLite recreates.

- **Refusing an older graph whose `-wal` holds frames and that has no `-shm` leaves the directory unchanged when
  its private copy can be checked (wicked-estate#506).** The read-only currency check used to hand that layout to SQLite's ordinary read-only open,
  which created a `-shm` before refusing.
  - **The change:** a private copy of the database and its `-wal` is now checked in a fresh `0700` temp directory,
    owned by the reader, so SQLite's sidecars are created there. The originals are only read, as plain files. The
    directory gets a marker file first. It is removed on every return, and one left by a killed process is removed
    by a later check once it is ten minutes old. Only a directory holding the marker is removed, and only of the
    files the check writes; any other directory or file is left alone.
  - **What counts as a refusal:** only evidence that the schema predates the build, meaning a table, index or column
    it lacks, or a migration that wants to write (the check ends on SQLite's "attempt to write a readonly database",
    wicked-estate#508). A copy that cannot be made or opened is not a refusal, whether for lack of temp space, a temp
    directory that is the graph's own, or a size over 1 GiB as sampled. In those cases the ordinary open decides.
  - **Unchanged:** an absent or empty `-wal` still gets the immutable check.
  - **Stamps:** a refusal by either first check stands only when the database, its `-wal` and its `-shm` look the
    same after the check as before it. "The same" means the sizes, the modification times, and whether the `-shm`
    is there.

  **Known limits.**
  - When the private check cannot be made, the ordinary open can still create a `-shm` before refusing: temp
    storage that is unavailable, a temp directory that is the graph's own, a copy SQLite cannot open, or a graph
    over 1 GiB (accepted; see the #508 entry for why). A copy whose only difference is the FTS rowid migration
    marker is now refused on the copy (wicked-estate#508).
  - Unix only. Elsewhere, and on every ordinary-open path (a framed `-wal` beside an existing `-shm`, a copy that
    could not be made or checked, a first check the stamps do not confirm), SQLite may create the sidecars, or
    reset an existing `-shm` no one holds, before refusing an older graph.
  - A reader of a served graph updates its read-mark in the `-shm`. That is ordinary SQLite reader coordination.
  - A writer that changes the graph while leaving every stamp as it was is not seen by the first check. The worst
    case is a spurious refusal, never a wrong read: no first check serves answers, and a refused graph is migrated on
    its owner's next write.

- **A large hand-written source file is no longer skipped as minified, and skipped files are named
  (wicked-estate#478).** `is_minified_or_huge` flagged any file over 1 MiB, so a 1.7 MiB hand-written Rust file
  never reached the graph and blast radius silently missed its callers. Size alone no longer classifies a file;
  only the line-shape signals do (a line over 50,000 characters, or an average over 2,000 characters per line).
  `index` now prints `SKIPPED_MINIFIED: <path>` for each skipped file after the count line.

### Merged since the last release (from each pull request's changelog entry)

- **memory.recall no longer ranks rows on function-word overlap (estate#516).** Legacy "Session goal" working rows stop outranking topical memories, and queries with no content-word match return nothing from the keyword arm.

- Fixed: indexing no longer holds the SQLite write lock for the whole extraction (#515, regression from #514); other writers such as `annotate` proceed between chunks. An index run is now one short transaction per chunk plus a final one.

- fix(cli): `query`, `rank`, `blast-radius`, `traverse`, `path`, `lineage` and `stats` read a graph the process cannot write by falling back to a read-only open, instead of failing with "attempt to write a readonly database" (#519).

- **Repeated same-name JavaScript declarations no longer multiply call lookup work (wicked-estate#505).**
  The mutable scope of a local binding is computed once per scope and name, including when there is no mutable
  scope. A block with thousands of `var Card;` declarations and `Card()` calls no longer scans every declaration
  for every call. Reference targets and parked refs are unchanged.

- **Class-body calls follow initializer timing (wicked-estate#502; correction to the #498 note).**
  A static-field call after a local `var` or `let` callee is reassigned inside a function,
  as in `let Card = () => null; Card = null; class C { static value = Card(); }`, changes from binding the old
  arrow to a parked `local-binding:Card` ref. This applies to calls and JSX (`static value = <Card />`) alike.
  Instance-field initializers run at construction, so their calls still use the nested-function lookup.

- **Calls through named import aliases resolve inside their imported module (wicked-estate#486).**
  JS/TS calls and JSX using `import { Actual as Card } from './a'`, and Python calls using
  `from a import actual as card`, bind the imported original instead of an unrelated global with
  the alias's local name. Export-side aliases keep their in-module target, JS/TS local bindings still
  shadow imports, and unresolved aliases stay parked during back-fill when module hints are absent.

- freshness: a retrieval answer given while an index run is in progress (or after one was interrupted) now carries `freshness.indexing` and an `INDEXING:` note, so a partial graph is no longer silent (#522).

## [0.35.7] — 2026-11-19

Patch: BlastRadius follows JSX (a component rendered only as `<Widget/>` has dependents, #481); a local binding (parameter,
destructured prop, local const/let/var, catch or loop binding) never binds an unrelated global of the same name (#486, #492,
#497, #498, #501); the TypeScript language-server tier speaks to the TypeScript the workspace has, TS 7 included, and the
error names every place it looked (#484); a `--readonly` MCP server opens its graph read-only and refuses, with a reason, a
graph it cannot serve (wicked-crew#1497, #487), with read-only open limits and `wicked-estate stats --db <graph> --journal
delete` to prepare a graph for read-only seats (#491); and refusing an older graph with an empty `-wal` and no `-shm` creates
no `-shm` (#500).
**Upgrade note (0.35.6 -> 0.35.7).** Install 0.35.7 on every path the daemon resolves, then restart. The first `index` of each
repo re-reads every TSX, JS and JSX file because the binary version changed and JSX elements now add edges. As in 0.35.3 to
0.35.6, that forced re-extraction clears the node semantic fields set with `set_semantics` (annotations are kept); back up the
store first if you rely on them (wicked-estate#438). No store migration. Known limits: `<Ns.Widget/>`, components passed as
values and aliased imports (#486, alias half) are not covered; a WAL graph with frames and no `-shm` can still create a `-shm`
while being refused (#506).

### Fixed

- **A `--readonly` server refusing an older WAL graph with an empty `-wal` and no `-shm` creates no `-shm`
  (wicked-estate#500).** An empty `-wal` holds no frames, so the graph is checked through the immutable connection,
  as one with no `-wal` already was, and refusing it leaves nothing behind. A `-wal` that holds frames still goes to
  SQLite's own read-only open, because only SQLite can read it. A current graph in that layout is served; refusing an
  older one there can still create a `-shm`. The read-only open after the check now uses the same resolved path as the
  check. The doc on `leave_in_delete_journal` now says that a read-only reader can read a WAL graph while its `-wal`
  and `-shm` exist, and that SQLite normally removes both on the last clean close.

- A React component that is only rendered as JSX has dependents again (#481). `BlastRadius SourceSheet` on a
  TSX repository answered 0 dependents while `SourcesPage` rendered `<SourceSheet …/>`: the TSX and JavaScript
  queries captured `call_expression` and `new_expression` only. A JSX element whose name neither starts with an ASCII
  lowercase letter nor contains a hyphen (the JSX compilers' rule: `<div>` and `<my-el>` are intrinsic tags; `<Panel>`,
  `<_Row>`, `<$Cell>`, `<École>` are components) is now a `Calls` reference from the component that renders it, resolved through the import map like
  `SourceSheet()` would be, through the same binding and import resolution (a parity test pins `<Card/>` to
  `Card()`). A closing tag adds no second edge. Not covered: `<Ns.Widget/>` (its leaf name alone
  would bind to any imported `Widget`, so it waits for receiver-aware binding), a component passed as a value
  (`component={SourceSheet}`), and an import with no use. An element rendered through an aliased import binds
  exactly as the same call does, which can be an unrelated global `Card` (#486, alias half still open); a
  prop-supplied component no longer does (see the #486 entry below). The first `index` after the upgrade re-extracts each
  TSX/JS/JSX file, which adds the new edges.
- **The TypeScript LSP tier works on TypeScript 7, and on a workspace without its own `typescript`** (#484). TypeScript
  7 ships no `tsserver.js`, so `typescript-language-server` refused to start (`initialize` -32603, "Could not find a
  valid TypeScript installation") and definition, references and hover for `.ts/.tsx/.js/.jsx` were unavailable.
  The tier now resolves the TypeScript that serves the workspace (the nearest `node_modules/typescript` or Yarn SDK
  from the root up, then beside `typescript-language-server`, then the global npm root via a bounded `npm root -g`)
  and speaks to it the right way. TypeScript 7+ runs its own native executable directly as `tsc --lsp --stdio`, with
  no node and no `typescript-language-server`. TypeScript 5-6 runs through `typescript-language-server` with
  `initializationOptions.tsserver.path`. When nothing is usable, the error names each place it looked and why. New:
  `ServerRegistry::launch_for`, `resolve_typescript_launch`, `Launch`, `LspClient::spawn_with_options`.
- **CI runs the live LSP test instead of skip-passing it** (#484). The gate job installs TypeScript 7 and sets
  `WICKED_LSP_LIVE_REQUIRED=1`, which makes `lsp_live`'s skip a failure; a second step reruns `lsp_live` on TypeScript
  5.9 with `typescript-language-server` 6.0.2. `WICKED_LSP_LIVE_EXPECT` makes each step assert which path it took. Before this, CI had neither tool, so the test always skipped and passed.
- A `--readonly` MCP server opens its graph read-only (`SQLITE_OPEN_READONLY`) for every handle: the
  connection pool, the freshness probe, the embedder check, semantic search and the sync store. Before, it ran a
  writer's open: that switched a DELETE-journal graph to WAL, and in a directory it could not write, every open
  failed and the server answered "no readable graph" for a graph that was there. A launcher can now hand a worker a
  graph it can read but not change (wicked-crew#1497).
  - **What the launcher must deliver:** a graph last written by this build (so it needs no migration), in DELETE
    journal mode with no hot journal beside it. A WAL graph answers read-only too when its `-wal` and `-shm` can be
    read, or created beside it; SQLite creates them to serve it (never writing the database file). A WAL graph with
    no sidecars in a directory nobody can write is not readable.
  - **A graph it cannot serve read-only is refused, never written.** Three cases: its schema is older than this
    build's (the reason names the missing table, index or column), SQLite cannot open it read-only (a hot journal, a
    WAL graph whose `-shm` cannot be created, or a directory the server may not search), or it is a `file:` URI
    (SQLite would open it itself). Every graph tool, and `knowledge.neighbors` (it checks code links against the
    graph), answers with the reason, and the `initialize` instructions and `tools/list` `_meta`
    (`wicked-estate/graph`) carry it. The tools stay listed (`SemanticSearch` included), and no call answers from an
    empty graph. On Unix, refusing an older WAL graph that has no `-wal` beside it creates no file (wicked-estate#491). Whoever owns the graph
    migrates it on its next write (`index`, or any write-mode open).
  - **`wicked-estate stats --db <graph> --journal delete`** is how the owner delivers that: the writer open migrates
    the graph, then estate's own SQLite checkpoints it and leaves it in DELETE journal mode (any later writer open
    switches it back to WAL). It fails if another connection keeps the mode from changing. Nothing but estate's own
    binary needs to open the graph (wicked-estate#491).
  - **Unchanged:** a write-mode server, a missing graph (served empty, as before; only a graph confirmed absent is,
    wicked-estate#491) and other schemes.
- A call through a local binding no longer binds an unrelated global of the same name (#486, local-binding half).
  In JS/TS, `function Holder({ Card }) { return <Card/>; }` made Holder a dependent of any unique `Card` elsewhere.
  A callee bound by a parameter, a destructured prop (`{ Card }`, `{ c: Card }`, `{ Card = X }`), a local
  `const`/`let`/`var` (hoisted `var` and `for (var … of …)` included), a catch or loop binding, or a named
  function/class expression's own name is now parked as `local-binding:Card` and binds nothing. When the binding IS a
  definition of the same file (a nested `function Card() {}`, a local `const Card = () => …`, captured by a nested
  function too) the call binds exactly that definition. The identity travels in the ref's name, so an incremental
  back-fill (which sees no hints) cannot re-bind it to a new homonym. Calls and JSX elements alike. Not changed: an
  aliased import (`import { Actual as Card }`) resolves exactly as before (#486's alias half stays open), Python,
  and Svelte/Vue script blocks. The first `index` after the upgrade re-extracts each file.
- A local `var` or `let` callee is read through its writes (#498): `var Card = () => null; Card = null; Card()` (or a
  destructuring `[Card] = …`) no longer binds the replaced arrow. A write that may not run (`if (on) Card = null`, a
  loop body, a `for (… of …)` binding, a `try`/`finally` block) keeps the arrow possible, and so does every write once
  more than 32 precede the call. Calls from a nested function or a class body, `const`, and function declarations are
  unchanged. A destructuring write takes effect at its own element, so a later default in the same pattern reads the
  new value and its right-hand side the old one (#501); a nested pattern under an outer default is not ordered that
  finely yet. Long lists of identical declarations are shared, not copied per call (#501).
- Local-binding detection follows two more JS scoping rules (#492). A `var` in a nested block that redeclares a
  parameter is that parameter, so a call sees the last assignment before it: `function Parent(Card) { { var Card = () =>
  null } return Card() }` binds Parent to that arrow again (#488 had dropped the edge); a call before it, or after a
  plain reassignment, binds nothing, and so does a call whose last write before it is a destructuring pattern
  (`[Card] = …`, `({ Card } = …)`; #497; a `for ([Card] of …)` binding may not run, so since #498 it keeps the
  arrow possible). A call finds the write it sees by binary search, so
  looking up writes no longer grows with every call. A class static block is a `var` scope of its own, read the same way, so
  `static { if (on) { var Card = make() } Card() }` no longer binds a global `Card`. Calls and JSX alike.

## [0.35.6] — 2026-11-16

Patch: COBOL paragraphs and sections whose body is only `EXIT`, `CONTINUE` or `GOBACK` are stubs and leave the
requirements-coverage denominator (#464, fixes #456), and re-extraction keeps reviewed requirement fields across a
version change (#459, fixes #438, #470, #471).

**Upgrade note (0.35.5 -> 0.35.6).** Install 0.35.6 on every path the daemon resolves, then restart. The first
`index` of each repo re-reads every file because the binary version changed. Unlike 0.35.3 to 0.35.5, that
re-extraction now keeps the node semantic fields (`description`, `requirement`, validation, with their original
validator and time) of every symbol it emits again, so no backup is needed for them (#438). A symbol that is gone — a
function removed, or a whole annotated file deleted — loses its fields and is reported as
`SEMANTICS-DROPPED: <n> symbol(s) in <file>` on stderr. On a COBOL repository the same re-extraction tags
EXIT/CONTINUE/GOBACK-only paragraphs `behaviour=stub` / `exit_only`, so they leave the coverage denominator and the
coverage percentage rises (CardDemo: 823 -> 673 behaviour-bearing nodes, real requirements unchanged). No store
migration.

**Known limits (tracked).** In free-format COBOL a statement word starting in column 73 or later is read as
identification text, so its paragraph can still be stubbed (#475). A file that stays unreadable after an upgrade
forces a full re-extract on every run (#476). A kill between the graph commit and the marker write, followed by a
rules or binary rollback, can keep stale output (#477). On Postgres, a concurrent writer that changes a validation
claim during a re-index can be overwritten by the restore (#463).

### Fixed

- COBOL paragraphs and sections whose body is only `EXIT`, `CONTINUE` or `GOBACK` are tagged `behaviour=stub` / `exit_only`, so they leave the requirements-coverage denominator instead of holding a COBOL repository below the 80% minimum (#456).
- The COBOL `exit_only` stub rule keeps a paragraph real in four cases that could inflate coverage: a free-format source (`>>SOURCE FORMAT FREE`, `>>SOURCE FREE`, `$SET SOURCEFORMAT"FREE"`), a header that starts in Area B (a statement such as `COMMIT.` read as a header), an ERROR or MISSING node after the division's end, and an unnamed or zero-width MISSING node such as the period after `END DECLARATIVES` (#456).
- The COBOL `exit_only` stub rule now guards against four more ways coverage could drift (#456): before tagging a paragraph `exit_only` it reads the paragraph's own fixed-column source and keeps it real unless every non-comment line holds only the exit-only statements, their periods and the header — this catches free-format or column-1 code the grammar silently drops however the free format arrives (`>>SOURCE IS FREE`, a compiler option, or none at all), and a directive inside a comment or literal no longer turns classification off for the whole file (the file-level directive regex is gone); a paragraph or section header named by a COBOL verb or reserved word (`COMMIT`, `ROLLBACK`, …) is treated as a misread statement in any column, not just Area B; and `error_after_division` stops at a valid `END DECLARATIVES.`, so an ERROR or MISSING node in later procedure code no longer keeps a declaratives paragraph real.
- The COBOL `exit_only` source scan no longer mistakes two shapes of real code for an empty paragraph and so no longer inflates coverage (#456): the fixed-format column rules (column 7 as the comment indicator, columns 73+ as the identification area) apply only to a line whose columns 1-6 are blank or digits, so free-format code such as `MOVE '*' TO WS-X.` starting in column 1 — whose `*` lands in column 7 — is read as the real statement it is rather than skipped as a comment; and the scan now reaches the end of the paragraph's last physical line, so a real statement the grammar dropped past column 72 is no longer cut off at the node's end byte.  On any non-fixed-format line the whole line must hold only the exit-only words, periods and the paragraph's header, or the paragraph stays real.
- The COBOL `exit_only` source scan is now one rule instead of column heuristics (#456): a paragraph is tagged `exit_only` only when every physical line of its own span, header line included, has fixed-format shape (columns 1-6 blank or digits) and columns 8-72 hold only `EXIT` / `EXIT PARAGRAPH` / `EXIT SECTION` / `EXIT PROGRAM` / `CONTINUE` / `GOBACK` words and periods (column-7 `*` / `/` comment lines skipped). Free-format COBOL is kept real, except a statement word in columns 73 and beyond, which is read as identification text (estate#475). The span now ends at the next paragraph or section header whatever column it starts in, so an exit-only paragraph followed by a header in columns 9-11 is a stub instead of staying real.
- The COBOL `exit_only` span-ends-at-next-header case now also checks the boundary line's sequence area (#456): when the span ends at the next header, columns 1-6 of the line holding that header must be blank or digits, else the paragraph stays real. This catches a free-format statement the grammar misreads as a header — `CALL   SUBPROG.` starting in column 1, where the grammar drops `CALL` and reads `SUBPROG.` as a header — which previously left the preceding EXIT-only paragraph a false stub.
- Re-extraction restores reviewed semantic fields after call-derived nodes are recreated (#470), and records the version/rules markers only after success so a failed upgrade retries extraction without a metadata reset (#471).
- A version- or rules-triggered re-index no longer stamps the version/rules markers when a previously indexed file was skipped (its read failed or a binary-document converter dropped it): the skipped file stays in the work set but is never re-extracted, so stamping the new markers would leave the old extractor's output under a current marker and a plain retry would never re-extract it. On all three exits (no-change, deletion-only, normal end) the markers then hold a `pending-full:` sentinel that matches no real version or rule set, so the next run forces a full re-extraction, whether it is a plain retry or comes after a rollback to the old binary or rules (#471). Keeping the old markers instead would let that rollback match them and skip the re-extraction.
- Re-extracting a file no longer clears its nodes' semantic fields (`description`, `requirement`, `requirement_validated`, `requirement_validated_by`, `requirement_validated_at`), so upgrading estate no longer wipes every mapped requirement on the first index (#438). The indexer parses first, then removes (changed AND deleted files), re-upserts and writes the saved fields back in ONE store batch; on any error the batch is rolled back at the index boundary (SQLite already could; `PostgresStore::rollback_batch` added), so a failed or interrupted re-index — including a long-lived `watch` process that keeps the store and retries — never commits a removal without its restored fields. The claim's original validator and time are kept unchanged; `description` and `requirement` pass back through the store's redaction backstop, so a credential that reached a snapshot stays masked. A renamed file (same `SymbolId`, new path) keeps its fields; a symbol that is truly gone loses them, and each file that lost any prints `SEMANTICS-DROPPED: <n> symbol(s) in <file>` on stderr — including a deletion-only run. New `GraphRead::semantics_in_files` and `GraphWrite::restore_node_semantics`, implemented for SQLite, Postgres, SurrealDB and MemStore. `node_semantics` on SQLite and Postgres now also returns a row that holds only a validator or timestamp (a retracted claim), as MemStore always did.

## [0.35.5] — 2026-11-14

Patch: JCL job, PROC and step nodes span their whole statement instead of a zero-length anchor, so a consumer
(wicked-garden's domain extraction) can read a step's source (#449, fixes #448). Node and edge counts are unchanged.

**Upgrade note (0.35.4 -> 0.35.5).** Install 0.35.5 on every path the daemon resolves, then restart. The first
`index` of each repo re-reads every file because the binary version changed, so JCL nodes get their new extents.
As in 0.35.3 and 0.35.4, that forced re-extraction clears the node semantic fields set with `set_semantics`
(annotations are kept); back up the store first if you rely on them (wicked-estate#438). No store migration.

### Fixed

- JCL job, PROC and step nodes span their whole statement (continuations, DDs, in-stream data, comments) instead of a zero-length anchor, so consumers can read a step's source (#448).
- JCL extent scanning now reads the optional name field by column (a blank column 3 means no name), tracks comma continuation, and skips in-stream data (`DD *` / `DD DATA`, honoring `DLM=`), so an unnamed `EXEC`, a `PEND` with a trailing comment, a continuation card, and `//` records embedded in `DD DATA` no longer misplace a node's boundary (#449, fixes #448).

## [0.35.4] — 2026-11-12

Patch: binary documents (PDF, Word, PowerPoint, Excel, OpenDocument, RTF, EPUB) are indexed and
ingested as the Markdown the in-process anydoc converter makes of them (#441). Also carries #440 (committed host
paths replaced with placeholders; the `wicked-estate-mcp` crate no longer ships `tests/fixtures/`, refs #439).

**Upgrade note (0.35.3 -> 0.35.4).** Install 0.35.4 on every path the daemon resolves, then restart. The first
`index` of each repo re-reads every file, because the binary version changed, and now also admits the repo's
binary documents: expect new `DOC-SKIPPED: <path>: <reason>` lines for those that do not convert (scanned PDFs
need OCR, encrypted or malformed files, files over 32 MiB). As in 0.35.3, that forced re-extraction clears the
node semantic fields (`description`, `requirement`, validation) set with `set_semantics`; annotations are kept.
Back up the store first if you rely on them, then re-run the requirements map (wicked-estate#438). No store
migration is needed. Building from source needs Rust 1.88; release binaries grow by the converter (about
7.8 MiB). wicked-core-ts 0.15.43 counts these documents as docs in corroboration (wicked-core#1467).

### Added
- **Binary documents are indexed and ingested as Markdown (anydoc).** PDF, Word (`doc`, `docx`, `docm`),
  PowerPoint (`ppt`, `pptx`, `pps`/`ppsx`/`pptm`/`ppsm`, `pot`), Excel (`xls`, `xlsx`, `xlsm`, `xlsb`),
  OpenDocument (`odt`, `odp`, `ods`), RTF and EPUB files are converted to GitHub-flavored Markdown in-process
  by the [anydoc](https://github.com/firecrawl/anydoc) crate (`wicked_estate_extract::doc_convert`), the one
  converter estate uses for them. `index` now admits these files (it dropped them before): the Markdown gets
  the same secret redaction as any `.md`, is extracted by the markdown grammar (headings become nodes), and is
  stored as the file's content under the document's own path, like a `.md`: the body is what `FetchContent`
  returns and what wicked-core's corroboration reads; graph search finds the headings. `knowledge.ingest`
  takes `path` instead of `chunks` for such a file (read confined to the server's working directory, refused
  when it matches the secret-file rule or is not a regular file; `chunks` and `path` together, or either of
  the wrong type, is invalid params) and chunks it at its H1/H2 headings and at 800 words (cut at line boundaries, a single over-long line at word starts), `source`
  defaulting to the path, so the body is full-text recallable.
  - **Local only.** The anydoc Rust crate has no OCR and no network code; a scanned or image-only PDF is
    skipped as `needs OCR`, never uploaded. A test fails if anydoc's dependency closure gains an HTTP/TLS client.
  - **A document that does not convert is skipped, never fatal.** `index` prints one
    `DOC-SKIPPED: <path>: <reason>` line per document (needs OCR, encrypted, too large, malformed,
    unsupported); `knowledge.ingest` returns the reason as a tool error. Reasons are fixed strings, never
    document text. A document that was read but did not convert keeps its digest, so it is retried when it
    changes or estate is upgraded; one over the size cap or unreadable is not recorded and is reported on
    every run.
  - **Bounds.** Documents over 32 MiB are skipped before they are read; converted text over 1 MiB is
    skipped (both entry points); conversions run on the caller's threads, so `index` holds at most one
    document per worker, and its bytes are not kept across the run. A converted document is never dropped
    by the minified-file guard: long prose lines and table rows stay in its stored content (the guard then
    only costs it its heading nodes). There is no document-wide memory budget or timeout inside the PDF
    parser: a hostile PDF under the cap can cost memory or time, and a parser abort ends the process.
  - **Building needs Rust 1.88** (anydoc declares it, and cargo says so on an older toolchain), as the
    excel-rules feature already did. The workspace `rust-version` stays 1.85: raising it turns on clippy's
    MSRV-gated let-chain `collapsible_if` lint across every crate, a cleanup of its own. Release binaries grow
    by the converter and its CMap data (about 7.8 MiB standalone, an upper bound); `NOTICE` carries the
    Adobe CMap and Unicode notices the embedded data requires.

## [0.35.3] — 2026-11-12

Patch: source files named like secret files are indexed again (#433, PR #436).

**Upgrade note (0.35.2 -> 0.35.3).** Install 0.35.3 on every path the daemon resolves, then restart.
The first `index` of each repo re-reads every file, because the binary version changed; that pass
re-admits modules such as `credentials_store.py` and `id_utils.ts` that the secret-file name rules had
dropped. It does not restore the requirement annotations those modules' nodes lost when they left the
graph (they were columns on the deleted nodes): re-run the repository's requirements map to annotate them
again, and re-apply any reviewed requirement by hand or from a backup (wicked-core#1446 tracks keeping such
rows). No store migration is needed.

**The forced re-extraction clears node semantic fields repository-wide (not new in 0.35.3).** Every
re-extracted file's nodes are deleted and inserted again, and the insert carries no semantic fields, so the
`description`, `requirement` and validation fields (`requirement_validated`, `_by`, `_at`) set on any node
(`set_semantics`) are cleared on the first `index` after a version change, as on any edited file. Annotations
are a separate table and are kept. Before that first `index`, back up the store (or export the nodes that
carry semantic fields) if you rely on them; afterwards re-run the requirements map and restore reviewed
mappings from the backup (wicked-estate#438).

### Fixed
- **Source files named like secret files are indexed again (#433).** The secret-file name rules
  `credentials*`, `id_*` and `kubeconfig*` matched ordinary modules, so `credentials_store.py`,
  `id_utils.ts` and their tests left the code graph, along with their requirement annotations.
  These three rules now skip source code in the listed languages (`code_ext`: Python,
  JavaScript/TypeScript, Java, Kotlin, Go, Rust, Ruby, PHP, C#, Swift, Scala, Dart), whose string
  literals are still redacted like any code. A test checks that each listed language masks the
  usual ways a secret is written in it (a binding, a constant, a map key, PHP `define`). Key files,
  config-format credential files (`credentials.json`, `.yaml`, `.toml`, `.ini`, `.tfvars`), a
  config or key suffix under a code extension (`credentials.yaml.py`, `credentials.conf.py`),
  extensionless names (`id_rsa`, `credentials`) and languages not listed (C/C++ `credentials.h`
  headers, `credentials.sh`) stay excluded. The next `index` re-admits the modules; no store
  migration is needed. When `index` removes a previously indexed file that the secret rule
  excludes, it prints a `SECRET-EXCLUDED:` line naming it instead of removing it silently.

## [0.35.2] — 2026-11-11

Patch: every inspected definition records whether it is real behaviour (#431), for wicked-core's
requirements denominator (core#1375, core#1235).

**Upgrade note (0.35.1 -> 0.35.2).** Install 0.35.2 on every path the daemon resolves, then restart.
The first `index` of each repo re-reads every file, because the binary version changed; that pass
writes `metadata.behaviour` on every Python, TypeScript, TSX, JavaScript and Rust definition. No
store migration is needed.

### Added
- **Every inspected definition says whether it is real behaviour.** The tree-sitter extractor now
  writes `metadata.behaviour` (`real`, `stub`, `data` or `test_support`) and, when it is not
  `real`, `metadata.behaviour_reason` on each function, method, constructor, class and struct in
  Python, TypeScript, TSX, JavaScript and Rust. `stub`: an empty body, only `pass`/`...`, only
  `raise NotImplementedError("…")`, `throw new Error("not implemented")`, `todo!()`/
  `unimplemented!("…")`, or a class of fields and stub methods (a `Protocol`). `data`: a class of
  declared fields only (pydantic, `TypedDict`, `Enum`, dataclass), an empty class, a constructor
  that only stores its arguments, a Rust `struct`. `test_support`: a test directory or file (now
  also named kinds such as `integration_tests/` and helper dirs such as `test_utils/`), or a Rust
  item under `#[cfg(test)]` or carrying `#[test]`. Every rule is a positive shape match, and
  anything that can run code stays `real`: a computed default (`default_factory=time.monotonic`,
  `token = issue_token()`), a call in a parameter default or a base list, an f-string, a decorator
  or Rust attribute outside a small inert list, a literal returned as a struct. Other languages get
  no key. wicked-core's requirements denominator reads it (core#1375, core#1235). On an AutoGPT
  backend slice about 150 of the 1,158 units the share counted are classed non-`real`; a hand
  census found no executable product logic among them.
  `cargo run -p wicked-estate-extract --example behaviour_scan -- <dir>` prints the classes.

## [0.35.1] — 2026-11-11

Patch: an indexed APEXlang `application.apx` no longer always reads as stale (#429).

**Upgrade note (0.35.0 -> 0.35.1).** Install 0.35.1 on every path the daemon resolves, then restart.
The first `index` of each repo re-reads every file, because the binary version changed. No store
migration is needed.

### Fixed
- **An indexed APEXlang `application.apx` no longer always reads as `stale: modified`.** 0.35.0
  folds the application's `.apex/apexlang.json` into its stored digest (#316). The freshness check
  hashed the plain file, so every APEX application was flagged as modified on every read. Both
  now use one digest. The probe reads the metadata file confined to the repo root, as the indexer
  does, and reports the freshness as unknown, not as a guess, when a present file cannot be read.

## [0.35.0] — 2026-11-11

Minor: Oracle APEXlang (`.apx`) is a built-in language (#309, steps #310 to #316). An APEX
application's components, containment, `@references`, embedded SQL/HTML/CSS/JavaScript and page-item
bind variables are part of the graph.

**Upgrade note (0.34.1 -> 0.35.0).** Install 0.35.0 on every path the daemon resolves, then restart.
The first `index` of each repo re-reads every file, because the binary version changed. Repos that
hold `.apx` files gain their APEXlang graph on that pass: before 0.35.0 no release indexed `.apx`,
so no store needs `redact-store` for this release. The full-text and store schema are unchanged.

### Added
- **Oracle APEXlang (`.apx`) is a built-in language (#310 to #313).** An APEX application's
  components, their containment and their `@references` are now part of the graph.
  - **Grammar:** an in-house tree-sitter grammar for APEXlang's core syntax, derived from
    Oracle's `apexlang.ebnf` (UPL-1.0) and vendored under
    `crates/wicked-estate-extract/vendor/tree-sitter-apexlang`. It parses all 3,160 files of the
    pinned corpus (Oracle's 33 sample/starter applications plus 3 skill examples) with zero ERROR
    and zero MISSING nodes, and CI checks both that and that `parser.c` regenerates byte-identical.
  - **Corpus:** `oracle/apexlang/corpus.tsv` pins every corpus file by commit and sha256;
    `scripts/apexlang-corpus.py fetch <dir>` fetches it and fails on any mismatch. A 25-file slice
    is checked in as test fixtures, with Oracle's UPL-1.0 licence.
  - **Identity:** one node per component, keyed by the path of `(kind, key)` pairs from the
    application root (`apexlang . . . <app dir>/app#page:4#region:customer#`). Reformatting,
    reordering properties, generated numbers and page-file renames never change an id. `contains`
    edges link each component to its parent.
  - **References:** each `@slug` binds to the component it names, at the reference's site, through a
    data table of property to target kind and scope (`crates/wicked-estate-extract/apexlang.toml`).
    A slug never resolves across applications, to another kind, or outside its page, region or
    theme. An ambiguous slug stays unresolved. Over the pinned corpus, 20,932 of the 37,236
    references resolve. 10 are ambiguous and 1 has a property the table does not know. 16,293
    name built-in theme templates (`@/x`), which the exports do not contain, or point outside the
    export by design, so they never bind. Every resolved reference that Oracle's own SQL exports
    could check was correct: 15,980 of 19,967 edges, Wilson 95% lower bound 0.9998
    (`oracle/apexlang/`).
  - **Containment:** a top-level component links to the application, theme, plugin or supporting
    objects that hold it, through a `contains` edge (all 6,086 in the corpus resolve).
- **Embedded code, page-item bind variables and the export version in APEXlang (#314 to #316).**
  - **Embedded code (#314):** a generic utility (`wicked_estate_extract::embedded`) extracts code a
    host file embeds in another language with that language's built-in grammar, and shifts every
    location into the host file. The tag -> language mapping is data (`embedded.toml`). Every
    APEXlang fenced block becomes an `embedded_region` node held by its component. `sql`, `html`,
    `css` and `javascript-browser` blocks are extracted with the built-in SQL, HTML, CSS and
    JavaScript grammars. A `plsql` block (no grammar is built in), an untagged one or one too large
    to parse is an unparsed marker with its reason, never dropped and never guessed. A failure
    inside a block never fails the host file. The embedded extractor's own edges keep their tier and
    confidence and name the host file and region in their metadata. Block bodies are secret-redacted
    with their own language's rules (unparsed ones: quoted literals assigned to secret-named
    variables).
  - **Bind variables (#315):** `:P<n>_<NAME>` inside a `sql` or `plsql` block becomes a reference
    from the block's component to the page item or faceted-search facet `P<n>_<NAME>` of the
    application (item names are unique per application; the page number is only a convention).
    The pattern, target kinds and quote/comment delimiters are data. Strings (including Oracle
    `q'[...]'` / `nq'[...]'`), quoted identifiers and comments are skipped. References from a
    parsed `sql` block bind at full confidence, those from an unparsed PL/SQL block at heuristic
    confidence (`via=text-scan`). In the pinned corpus, 5,948 of 5,971 bind variables resolve.
  - **Export version (#316):** `.apex/apexlang.json`'s `mmdVersion` is stored on the application
    node (`apexlang_mmd_version`). The file is folded into `application.apx`'s digest, so editing
    it re-extracts. A major version not listed in the data prints `APEXLANG-UNSUPPORTED-VERSION:`
    and flags the node. A missing file records `unknown`.

## [0.34.1] — 2026-11-10

Patch: re-indexing a label on a large project database is no longer quadratic (#420).

**Upgrade note (0.34.0 -> 0.34.1).** Install 0.34.1 on every path the daemon resolves, then
restart. The first writer open of each store rebuilds its full-text index once, keyed by node id,
in one transaction (78,583 rows took about 10 s on a loaded laptop; budget about 2 min per million
nodes). `wicked-estate redact-store --db <path>` with no reader attached does it as part of its
run. The first `index` of each repo under 0.34.1 re-reads every file, because the binary version
changed. That forced re-extract is now about as fast as a full index. Do not write a store with
0.34.0 or older after 0.34.1 has opened it; if that happens, the next 0.34.1 writer open notices and
rebuilds the index again.

**Known, not changed here (#422).** A full index or forced re-extract of a very large TypeScript
repo can need many GB of memory during extraction (about 1.5 KB of RSS per source byte of a large
file, with one file per core in flight). The whole vscode repo (21k files) went past 8 GB with
both 0.34.0 and 0.34.1.

### Fixed
- **Re-indexing a label on a large project database is no longer quadratic (#420).** The
  full-text index (`nodes_fts`) could find a row only by scanning the whole table, because its
  `symbol` column is not indexed. Every per-node delete scanned every co-located repo's rows, and
  `remove_file` ran one per node of every changed file. So a forced full re-extract (`--force`, a
  new binary version, a symbol-id scheme change) of one label cost O(nodes x all FTS rows). Call
  flow nodes, erasure and the multi-file re-home paid the same per node.
  - Every FTS row is now keyed by `rowid = sid` (the node's interned id), so deletes are lookups.
  - A store written before this is rebuilt once, on the first writer open, in one transaction
    (meta `fts_rowid = sid`). Read-only opens never migrate and still answer correctly.
  - A trigger on the FTS content table clears that marker if an older binary later writes the
    store (it inserts rows that are not sid-keyed), so the next writer open rebuilds again.
  - Measured on vscode `src/vs/editor` (1,319 files) co-located with vite (2,935 files), 78,583
    nodes in one database: `--force` of the vscode label went from over 300 s (killed) to 27.8 s,
    `--force` of vite from 197.3 s to 12.7 s, and a full index of the vscode label from 103.3 s to
    25.4 s. Peak RSS is unchanged (about 2.6 GB).

## [0.34.0] — 2026-11-10

Minor: cross-repo package links (slice X1: `wicked-estate link`, crossings in `blast-radius` and
`path`, one writer per database) and a redaction fix for empty containers (a 0.33.0 defect).

**Upgrade note (0.32.x or 0.33.0 -> 0.34.0).**
1. Stop the daemon and any MCP server attached to the store.
2. Install 0.34.0 on every path the daemon resolves, and check `wicked-estate --version` from each.
3. Run `wicked-estate redact-store --db <path>` for each store, with no reader attached.
   - A 0.32.x store is cleaned here, with the fixed redactor: one transaction, then a WAL truncate
     and VACUUM. VACUUM needs free disk about the size of the store.
   - A store already cleaned by 0.33.0 reports that it is current.
4. Restart. The first `index` of each repo under 0.34.0 re-reads every file, because the binary
   version changed. That pass also repairs config text that 0.33.0 stored with empty containers
   masked. Expect one slow refresh per repo.

Linking is opt-in. Index each repo into one project database with `--repo <label>`, then run
`wicked-estate link --db <db> --project <id> --labels a,b,...`. A database that was never linked
answers exactly as before, with `crossings: []`. Guide: `docs/cross-repo-links.md`.

Acceptance, run on a debug build of the release branch before the release:
- **Package-link precision:** 421 predicted links, each labelled by the package manager's own
  resolution (`oracle/xrepo/label.py`): npm/cli 125, tokio 168, wicked crew/studio 128.
  - 421 of 421 correct; Wilson 95% lower bound 0.9910, against a floor of 0.97.
  - Frozen in `oracle/xrepo/x1-labels.json`.
- **crew `crew-api-types` -> studio:** the blast radius of `index.d.ts` reaches all 38 studio files
  that import it. Each is reached through a `registry-source` crossing with rank
  `package-manifest` and skew 0.197.0 vs 0.201.0, and every page stays under 25K characters.
  Without `node_modules` there are no links, only a `dep:provider-unverified` possible item.
- **Negative control:** an unrelated repo added to the project gets no links.

### Added
- **Cross-repo package links: `wicked-estate link` (slice X1 of the cross-repo design).** In a
  project database of `--repo`-labelled repos, `link --project <id> --labels a,b,...` writes
  file-level `imports` links from a file in one repo to the entry file of a package another member
  repo provides (npm, cargo, python). Links come from package IDENTITY (`path`, `git-source`, or
  `registry-source` through the installed `node_modules/<pkg>/package.json` bound to the lockfile),
  never from names. Everything else is a reported "possible" item with a one-line reason
  (`dep:provider-unverified`, `dep:undeclared`, `dep:override`, `dep:patched`,
  `link:entry-unmapped`, ...). The links and their validation record publish in one transaction;
  an unchanged input replays; a member mid-index makes the run publish nothing. One project per
  database. `link --status` reports the generation and staleness.
- **Crossings in answers.** `blast-radius` (CLI `--json` and MCP) carries `crossings` (capped at 20,
  with `crossings_total`), each with the link's evidence and rank `package-manifest`, plus
  `via_crossing` per dependent; `path` carries the crossings on its route. The CLI blast radius also
  carries the per-project `link` state with a member-wide coverage summary. Text mode prints
  `crossing:` and `LINK-STALE:` lines.
- **One writer per database.** Every write command (including each `watch` index pass) takes
  `<db>.writer.lock`, keyed by the canonical database path; a second writer waits, then refuses
  with `WRITER-BUSY` instead of interleaving. `index` publishes a per-label `graph_gen` and leaves
  an `indexing` marker on a failed run, so link answers say `incomplete`.
- Guide: `docs/cross-repo-links.md`.

### Fixed
- **Secret redaction no longer breaks empty containers (0.33.0, #405).** An empty object or array
  in an untrusted position (`"": {}` in a lockfile, `"scripts": {}`, `a: {}` in YAML) was masked
  like a value (`"": RE`), so the stored JSON no longer parsed: the linker could not read such a
  manifest or lockfile. Nothing leaked (it over-masked). The first index under this version
  re-extracts every file (the binary version changed), which repairs stored text.

### Deprecated
- `cross-graph` (name matching across separate databases). It prints a notice and keeps working
  until the governed read fences drop it.

## [0.33.0] — 2026-11-10

Minor: committed secret values are no longer stored (#405), and mainframe links that were dropped or
never made now start from the real program node (#409).

**Upgrade note.** A store written by an earlier version still holds the old text. It is cleaned on
the first write command that opens it (`index`, `watch`, ...), or now with `wicked-estate redact-store
--db <path>`. Until then, reads withhold its source text, signatures and docs and print
`REDACTION-PENDING:`. Run `redact-store` while no reader (MCP server, daemon) is attached so the WAL
is truncated too; if a reader was attached, run it again when idle. Backups made before the
migration are outside its reach. Guide: `docs/secret-redaction.md`.

Mainframe fixture (`crates/wicked-estate/tests/fixtures/mainframe/`), 0.32.1 -> 0.33.0:

| Query (CLI) | 0.32.1 | 0.33.0 |
|---|---|---|
| `blast-radius ORDERS` (who touches table ORDERS) | no resolved dependents | ORDPGM (+ STEP1, ORDJOB) |
| `blast-radius SHIPPGM` (who LINKs to SHIPPGM) | its File node only | ORDPGM (+ STEP1, ORDJOB) |
| `blast-radius ORDREC` (what uses copybook ORDREC) | "no symbol named 'ORDREC'" | ORDPGM |
| `path STEP1 SHIPPGM` | no path found | STEP1 -> ORDPGM -> SHIPPGM |
| grammar-less guard fixture | 7 dangling edges pruned | 0 pruned |

Removed node kind: `cics_program` (wicked-core#1372 tracks the coverage config). Follow-ups: #406
(memory/knowledge redaction), #407 (PL/I, REXX, Natural, Easytrieve), #408, #410.

### Security
- **Committed secret values are no longer stored (estate#405).** `index` stored the full text of
  every committed file in `content`, the first line of each definition as its signature, and
  those signatures in the full-text index, so a compose password, a Helm `values.yaml` password, a
  Kubernetes `Secret` value or a credential in a code literal could be returned by search, source
  and MCP answers. Each file's text is now redacted BEFORE it is parsed, with same-length masks
  (spans stay valid), so the stored text, signatures, the full-text index and unresolved names all
  come from redacted text. Config formats (JSON, YAML, TOML, HCL/tfvars, INI, Dockerfile) are
  default-deny: only booleans, references and trusted schema fields are kept, with C2 shape rules
  for env-style URL/host/port values. In code, literals with a token shape or bound to a
  secret-named variable are masked. Credential files (`.env`, `.npmrc`, private keys, kubeconfigs,
  `credentials*`) are never indexed. Every store write also scrubs known token shapes from every
  free-text column (annotations, telemetry imports, tfstate ids, support facts, meta). Reads of
  rule files and evidence documents are confined to the repository root. Rules:
  `crates/wicked-estate-extract/secret-rules.toml`; guide: `docs/secret-redaction.md`.
- **Existing stores are cleaned.** A store written before this release is migrated in place on
  its next `index`, or now with the new `wicked-estate redact-store --db <path>`. Until then,
  reads withhold its source text, signatures and docs and print `REDACTION-PENDING:`. The
  migration re-redacts stored texts, re-slices signatures, scrubs every other text column, drops
  the query cache, rebuilds the full-text index, then truncates the WAL and `VACUUM`s. Backups
  made before it are outside its reach.
- **Residuals, stated in every answer that returns stored source text:** a secret under an
  innocent name in code, and a secret inside a hostname or repository owner, are not detected. A
  masked value's length is visible. Memory and knowledge stores are not redacted yet (estate#406).

### Fixed
- **Mainframe links that were dropped or never made.** On a COBOL + JCL + HLASM estate four links
  were missing. Each is now stored, starting from the real program Module, and blast radius and
  path traverse them.
  - `EXEC CICS LINK/XCTL PROGRAM('P')` is a `Calls` edge to program P in any language. The
    `cics_program` boundary node is gone: it made every target name ambiguous with the real program.
  - `EXEC SQL` stores `other:reads` / `other:writes` edges to the `db2_table` (new `edge_tags::READS`
    / `WRITES`). The old edges came from a file anchor that was never a node, and the index pruned
    them as dangling.
  - `COPY C` / `EXEC SQL INCLUDE C` is an `Imports` edge to a `copybook` node, which the copybook
    file defines and which `Contains` its fields. Field uses are `References` refs (new
    `@reference.name` capture), so the blast radius of a copybook field reaches the programs.
  - A dynamic `CALL VAR` whose variable holds exactly one literal (`VALUE`, `MOVE`, `SET … TO
    ENTRY`) binds at `Heuristic` 0.5 through the new `cobol-dynamic-call` resolver. With several
    values, a non-literal assignment (including `MOVE SPACES`) or none, the call parks as
    `cobol-dynamic-var:<VAR>`, so it never binds by name to a same-named program, and the variable's
    node says why (`metadata.dynamic_call`). Literal inference is scoped to the calling program.
  - Every construct is matched on a lexical view with literal contents, comments and the
    fixed-format sequence areas blanked, so a `COPY` or `EXEC SQL` inside a `DISPLAY` literal is
    not a link. CTE names, `EXECUTE … USING` and derived tables are not taken as tables.
  - Name resolution never binds a `Calls` ref to a mainframe data node (copybook, Db2 table, CICS
    or BMS map, DD binding, dataset), so a copybook named like a program does not hide it.
  - CICS `SEND`/`RECEIVE MAP` writes/reads a shared map id. A `.bms` source (DFHMSD/DFHMDI) defines
    it; otherwise it is a boundary node with a reason. COBOL `SELECT … ASSIGN TO DD` uses the
    `ddname:<PGM>.<DD>` binding that a JCL DD in a step running that program defines.
- **The same dropped-edge class in the other mainframe extractors.** IMS PSB refs now come from an
  `ims_psb` node (before, every `accesses`/`sensitive_to` edge was lost). A RACF `PERMIT`/`CONNECT`
  for an id with no `ADDUSER`/`ADDGROUP` keeps its edge through a boundary node, and `ID(A B)` lists
  each id. An HLASM `CALL` before the first CSECT comes from the File node. A JCL `PROC` is a
  Module, so `EXEC proc` and `EXEC PROC=proc` resolve, and an unnamed concatenation `DD` adds its
  dataset to the DD binding. Every JCL edge now carries its card's location. A guard test indexes one source per grammar-less extractor and
  fails if anything is pruned or a documented edge kind is missing.
- **A linked worktree of a local repository with no remote is the same repository (estate#401).**
  The same-repo guard compared roots by path when neither side had an `origin`. So wicked-core's
  D8 base index of a run's worktree (`git worktree add` of the registered checkout) was refused as
  a REPO COLLISION, and every run on such a repository failed at start once its HEAD moved past
  the indexed commit. With no remote, the guard now also compares the two roots' shared git
  directory (`git rev-parse --git-common-dir`, canonical) and their position inside the work
  tree. One git directory at one position is one repository. A different repository with no
  remote is still refused.

## [0.32.1] — 2026-11-06

Patch: two defects the e2e pass found on the released 0.32.0 (#399). On a fresh home the MCP
server served 12 tools instead of 33, and MCP `BlastRadius`, `Lineage` and `TraverseGraph`
answered a symbol name or a file path with a confident empty result. The Rust API change is
additive (`ServerStatus`, `handle_request_unified_status`).

### Fixed
- **A fresh home serves all 33 MCP tools (estate#375).** `wicked-estate-mcp` opened its memory,
  knowledge and xedge stores under `~/.wicked` (or the `WICKED_*_DB` paths) without creating the
  directory, so on a machine where `~/.wicked` did not exist yet every domain store failed with
  "unable to open database file" and the server came up with only the 12 graph tools. A
  write-mode server now creates a missing store directory first (0700 on unix; an existing
  directory keeps its mode). `--readonly` still creates nothing (crew#931).
- **A store that fails to open is reported on the wire, not only on stderr.** The memory,
  knowledge and proposal tools stay disabled, and the cause (store, path, error) is in the
  `initialize` result's `instructions`, in `tools/list` `_meta["wicked-estate/domains"]`, and in
  the refusal text of every `memory.*` / `knowledge.*` / `proposal.*` call. Rust API, additive:
  `wicked_estate_mcp::ServerStatus` and `handle_request_unified_status` (the binary's dispatch;
  `handle_request_unified_ro` is unchanged and reports a healthy server).
- **`BlastRadius`, `Lineage` and `TraverseGraph` resolve a name or a file path, as the CLI does.**
  The MCP tools walked `symbol` as a raw `SymbolId`, so `BlastRadius {"symbol": "tax"}` or
  `{"symbol": "src/pricing.py"}` answered `resolved: false` with zero dependents while
  `wicked-estate blast-radius tax` found them. `symbol` now resolves through the same rule as
  `Path` and the CLI (`resolve_operand`: an exact `SymbolId` first, else the exact name; a file
  is named by its path). `BlastRadius` answers the union of every symbol with that name (the
  CLI's `blast-radius`); `Lineage` and `TraverseGraph` refuse a name several symbols share,
  listing their ids (the CLI's `lineage` / `traverse`). A target that resolves to nothing and
  reaches nothing answers `resolved: false` with ranked `suggestions` on all three (`Lineage`
  and `TraverseGraph` gain the `resolved` key; additive). The tool and input-schema descriptions
  say so.
- **MCP `BlastRadius` states the CLI's confidence.** Its `confidence` envelope summarized every
  edge the walk touched, structural `Contains` / `Defines` included, so a file's 1.0 containment
  edges raised the average of a name-guess impact set. It now counts only the dependency
  evidence that admitted each dependent, deduped across same-named starts, exactly as the CLI's
  `blast-radius` does.

## [0.32.0] — 2026-11-04

Minor: the knowledge plane (#389, DES-KNOWLEDGE-DATA-001 B3a): three new knowledge tools
(`knowledge.replace_source`, `knowledge.source_catalog`, `knowledge.neighbors`; 33 MCP tools in
all), `visible` on knowledge recall, typed edges, and data shapes through the proposal queue;
and trackers with crew's control endpoints and generation-stamped links (#394, DES-PM-001 PM-1;
no new tool). wicked-crew's knowledge package, Knowledge map and project trackers call them. The
Rust API change is additive (cargo-semver-checks against 0.31.0 passes). Security: dependency
fixes for the opt-in `excel-rules`, `cloud-aws` and `cloud-gcp` features (#391, #392); the
release binaries enable none of them.

### Added
- **Trackers, crew's control endpoints, and generation-stamped links (DES-PM-001 §3.4, PM-1).**
  No new tool (33 stays); every change is additive on the wire and in the Rust API.
  - A project-management tracker is a catalog of its own: `knowledge.replace_source` takes a
    tracker id (`trk_…`, derived by crew) as `sourceId`, and everything about it carries the one
    dep `source:<tracker id>`.
  - `project:<id>` is a third dep kind: `visible` accepts it on every read.
  - The `control` store names crew's projects, repos, PRs and runs as link endpoints:
    `project:<id>` and `repo:<id>` (each its own dep), `pr:<repo id>#<n>` (dep `repo:<repo id>`),
    and `run:<id>` (its filing, given with the link: `project:<id>`, or `repo:<id>` for an
    unfiled run). `knowledge.neighbors` accepts `store: "control"` as a start and walks control
    ends; a hidden start answers like an unknown one, and a control end is admitted only when its
    own deps are visible.
  - A document in `replace_source` may own typed `links[]` (`{rel, dir: out|in, end: {store:
    control|knowledge, id}, deps?}`). Each is written as a typed edge owned by the document AT its
    generation (`<doc id>@<generation>`); its `meta.deps` holds the document's deps plus the far
    end's. A reader keeps a link only while its document is live at that generation. The new rows
    are written before the flip and the old ones deleted after it (an interrupted attempt's rows
    first), so a crash at any step leaves only hidden rows, which the source's next generation
    deletes. The content fingerprint covers the links (a link-free generation hashes as before),
    so the same generation number with other links is refused, and a retry of the committed
    generation rewrites no row. A generation without links drops the source's links; an empty one
    tombstones the tracker and its links. `tracked_in` points out to a `project:`/`repo:`;
    `addresses` (from a `run:`) and `closes` (from a `pr:`) point in.
  - `knowledge.neighbors` is read again when another connection commits to either store during
    the walk (`PRAGMA data_version`), up to 3 times, and is never returned mixed. A run's deps are
    the union of all its live filings; it is hidden when that union is over 32 or its rows are
    over the read bounds (then the answer is `truncated`). Errors show at most 64 characters of
    any input.
- **The knowledge plane: live-source structure, deps-filtered recall, typed edges and data
  shapes (DES-KNOWLEDGE-DATA-001 §4, §10.1).** Three new knowledge tools (33 in all):
  - `knowledge.replace_source {sourceId, generation, label?, catalog?, docs[]}` writes one
    COMPLETE generation of a live source's structure (one doc per relation or tool, with
    sections; never rows) under scope `source:<sourceId>`. Ids are stable (source id, doc key,
    section key). The whole generation is one store transaction: every doc of the source absent
    from it is tombstoned, and a generation that fails validation or fails mid-write writes and
    tombstones nothing. An older generation is refused, and the same generation again must carry
    the same content (a content fingerprint), so a pinned reader never sees two structures under
    one number. Typed edges left on a tombstoned node are kept (a re-added key gets a new epoch,
    so they stay hidden) and reported. One doc's catalog record is at most 18,000 bytes. A write
    tool.
  - `knowledge.source_catalog {sourceId, page?, generation?, visible}`: the complete, paged
    (byte-bounded, fixed per generation, under 25K characters), versioned typed catalog. A pinned
    generation that moved, or a page read while a new generation committed, is an error, never a
    mixed page; a hidden source answers like an unknown one.
  - `knowledge.neighbors {id, store?, kinds?, depth?, visible}`: a bounded walk (depth 1-3, 100
    nodes, 200 edges, a bounded adjacency read and an output budget; `truncated` when one bites)
    over the new typed edges `describes`, `joins`, `governed_by`, `measures`, `tracked_in`,
    `addresses`, `closes`, `derived_from`, between knowledge nodes and code symbols. A code seed
    is echoed back as its id only. The typed table is created on its first write, so a
    `--readonly` server opening an older `xedge.db` writes nothing.
- **`visible` on `knowledge.recall` and `knowledge.recall_about_code`, and `scope`, `deps` and
  `untrusted` on every item.** A node's deps are the sources and repos (`source:<id>` /
  `repo:<id>`) it was derived from, plus the dep a `source:` scope implies. An item is returned
  only when every dep is in `visible`; the check runs inside each candidate list, before the `k`
  cut, RRF and the token budget, so hidden knowledge never crowds visible knowledge out.
  Omitted `visible` is the empty set. `source:` is the new scope kind of source catalogs, and
  knowledge outside it with no deps (everything written before this release) is returned exactly
  as before. Items now carry their real `class` in the tools' own spelling
  (`doc|section|chunk|concept`; it was always `chunk`, which chunks still report).
- **Data shapes through the proposal queue.** A `knowledge` proposal may carry `relate[]`
  (typed links to knowledge nodes) and `relate_code[]` (typed links to code symbols, each naming
  its `repo`). Approve DERIVES the node's deps from the endpoints and refuses a declared `deps`
  that differs. A proposal filed under a `repo` facet (crew's relay stamps the unit's own) may
  link only that repo's code. It is invisible until complete: a journal, then the edges, then the
  node, then the queue marks it approved, then the journal goes; every read path hides a node
  while its journal exists, so a `--readonly` server (which never sweeps) sees nothing half-done.
  A write-mode server's start-up sweep completes an interrupted approval whose proposal is
  approved, and rolls back any other once its journal is older than 120 s (a younger one may be
  another process's approval in flight); a failed approve rolls itself back while the proposal is
  pending.
- `SqliteStore::rollback_batch`, which discards an open `begin_batch` transaction.

### Changed
- **Rust API (additive, semver-compatible):** `KnowledgeApi` gains provided methods
  `recall_hits` / `recall_about_code_hits` (a `&Visible`, items as `KnowledgeHit` with `scope`,
  `deps`, `untrusted`), `write_proposal_with_epochs`, and the approval-journal and source-plane
  operations; `KnowledgeEngine` gains `recall_visible` (`KHit`), `write_with_deps`,
  `replace_source`, `source_catalog`, `neighbors`; `tools::proposals` gains
  `dispatch_with_knowledge_and_graph` and `sweep_knowledge_approvals`. Existing signatures are
  unchanged; `KnowledgeApi::recall` / `recall_about_code` declare no visibility, so they return
  dep-free knowledge only (all knowledge written before this release).

### Security
- **`aws-smithy-json` 0.61.7 -> 0.65.0 (GHSA-8ffr-xgwf-xj56, high) via the AWS SDK, and `serde_with`
  3.17.0 -> 3.22.0 (GHSA-7gcf-g7xr-8hxj, medium) (#392).** Both reach estate only through the opt-in
  cloud collectors (`cloud-aws`, `cloud-gcp`), which the release binaries do not enable. With
  `cloud-aws` on, the toolchain floor rises (the AWS SDK releases declare Rust 1.94.1); default
  builds keep 1.85.
- **`zip` 1.1.4 -> 9.3.0 (GHSA-m665-v7pm-7grj, critical; GHSA-8hxf-qr8p-62x4, medium), via
  `calamine` 0.25 -> 0.38.** Both reach estate only through the opt-in `excel-rules` feature
  (the Excel/XLSX decision-table extractor), which the release binaries do not enable. calamine
  reads a workbook with the random-access `ZipArchive` and extracts nothing to disk, so the
  critical (a parser differential against the streaming reader) has no path here; the medium
  needs AES-encrypted entries. The fix still changes the published crate's dependency, so
  `--features excel-rules` builds stop resolving the vulnerable `zip`. With the feature on,
  the toolchain floor is Rust 1.88 (calamine 0.38 and zip 9 declare it); default builds keep 1.85.

## [0.31.0] — 2026-10-25

Minor: freshness is measured per query on MCP and CLI alike (#351), a symbol-name miss suggests
what you may have meant (#358), `TraverseGraph` `edge_kinds` fails closed (#361), and every
GitHub Release carries prebuilt binaries for five platforms (#360). Removes the pre-#351
freshness API that #372 deprecated.

### Added
- **Did-you-mean suggestions on a symbol-name miss, and a miss log (#358).** Name-addressed
  queries resolve exactly and case-sensitively. A miss used to come back empty, and
  `blast-radius` printed `no resolved dependents … (symbol may not be indexed)`, which reads as
  "nothing depends on this". Every name-addressed CLI command and the MCP `SearchEntity`,
  `BlastRadius`, `Path`, `ContextBundle` and `ContextPack` tools now mark a miss `resolved: false`. They also
  return up to 5 ranked suggestions, in tier order: case-insensitive, qualified segment, prefix,
  then Damerau-Levenshtein edit. The tools emit one `NAME-MISS:` diagnostic and never substitute a
  suggestion. Each miss is logged to `search_misses`; `wicked-estate misses` reads it back,
  grouped by name. New `GraphRead::find_symbols_by_name_prefix` (ASCII case-folded name prefix, a provided
  method with a scanning default, indexed on SQLite (`lower(name)`) and Postgres; a conformance case on
  every store). New `GraphWrite::record_search_miss` (default no-op; it replaces the inherent `SqliteStore`
  method). Bench: on a 10 000-symbol probe set, top-3 hit rate and p95 latency are gated.
  Spec by @eugenelim.
- **Prebuilt binaries for five platforms on every GitHub Release, and a macOS/Windows CI gate
  (#360).** A `v*` tag now builds `wicked-estate` and `wicked-estate-mcp` for macOS
  (arm64, x64), Linux (x64, arm64; built in `manylinux_2_28`, glibc ≥ 2.28) and Windows x64
  (static CRT). Each archive is smoke-tested on its own OS before upload
  (`scripts/smoke-binary.py`: version, index, stats, blast-radius, and MCP `tools/list`). The
  Linux archives are smoke-tested again in clean Rocky 8/9 and Debian 12 containers. The release
  attaches the archives, `SHA256SUMS` and a provenance attestation per archive, and it is not
  created unless all five pass. Every PR now also runs `gate-os`: the build and test gate on
  `macos-14` and `windows-latest`, plus a release build and the smoke test. The README gains a
  "Prebuilt binaries" install path. Spec by @eugenelim.

### Changed
- **Freshness is measured per query, after the response cache, on MCP and CLI alike (#351).** The
  MCP server computed `commits_behind` once at startup, so a server up all day reported the
  startup count. Its response cache (L1 and the persistent L2) also replayed the `STALENESS:` line
  that was true when an entry was written. And MCP forwarded the retrieval layer's placeholder
  while the CLI replaced it. Now one transport-side probe
  (`wicked_estate::freshness::FreshnessProbe`) annotates every retrieval response, cache hit or
  not. It reports commits behind per indexed root, measured now (HEAD per call; the count cached
  on HEAD and graph version). Every `file` the answer touches is checked against the indexed bytes:
  drifted rows carry `"stale": "modified" | "deleted"` and appear in `freshness.stale_files`. New
  never-indexed source files are counted in `freshness.unindexed_files`. The cache stores
  un-annotated content. `blast-radius` (text and `--json`) and the bridged CLI commands carry the
  same block. `stats --json` gains `staleness.dirty_indexed_files` and
  `staleness.unindexed_files`. `StalenessReport` moved to `wicked_estate::freshness`. Spec by @eugenelim.

### Removed
- **The pre-#351 freshness API (#351).** `McpContext.commits_behind` (ignored since per-call
  freshness), `wicked_estate::graph_commits_behind` (use
  `freshness::staleness_report(store, db).worst`, or `FreshnessProbe` for per-call freshness) and
  `wicked_estate::staleness_diagnostic` (`freshness::StalenessReport::statements` states every
  case: N, 0 and unknown). They were deprecated on main by #372 and never shipped deprecated; this
  minor release removes them, so code that builds an `McpContext` literal must drop the field.

### Fixed
- **`TraverseGraph` `edge_kinds` no longer fails open to every kind (#361).** A tag kind
  (`flows_to`, `di-wired`) was dropped by the parser, an all-dropped list became `[]`, and every
  store reads `[]` as "no filter" — so `edge_kinds:["flows_to"]` returned the whole subgraph with
  no diagnostic. One core parser, `EdgeKind::parse_user`, now serves TraverseGraph, the CLI's
  `--edge-kinds` and `supports edge --kind`, and the drop-in extractor configs (`extra_edge`,
  `xml_rules`). Tags are accepted bare, as `other:<tag>` or as `{"other":"<tag>"}`; a case variant
  of a built-in (`Calls`), an empty string or any other JSON shape is an error naming the entry.
  The reply echoes the effective `edge_kinds`. Extractor configs that wrote `defines`,
  `instantiates`, `overrides`, `has_type`, `returns` or `satisfied_by` now get the built-in kind
  instead of a same-named tag. Spec by @eugenelim.
- **A filtered traversal returns only edges of the asked-for kinds (#361).** SqliteStore and
  PostgresStore walked with `TraversalSpec.edge_kinds` but returned every edge incident to a
  reached node, so a `flows_to` traversal also answered with `calls` edges. Both now apply the
  walk's admission rule (`TraversalSpec::admits`: kind and confidence floor) to the returned
  edges, as MemStore and SurrealStore already did. A new conformance case gates every store.

## [0.30.0] — 2026-10-17

Minor: operator memories land at an explicit cross-project scope (`operator:<id>`), and a derived
entity keeps its episode's facets (#338).

### Added
- **Operator memories: an explicit cross-project scope (`operator:<id>`).** A memory about how the
  operator works (style, preferences, the extra steps they always take) applies in every project.
  Before, it could only land at the root with misleading project facets. A memory proposal now
  says what it is about in `payload.reach`: `project` (the default), `pattern`, or `operator`.
  `proposal.approve` lands an `operator` memory at `operator:<user facet>` (else
  `operator:local`), and drops its `project`/`repo`/`user` facets so no project pins it. Other
  facets (`cli`, `tool`) still narrow it. Ancestor-visible recall admits operator memories under
  every query scope, as it does the root. A `project`/`pattern` memory lands exactly as before.
  `proposal.submit` validates `payload.reach`: `project|pattern|operator` for a memory,
  `project|operator` for a `policy:<type>`. Crew lands policy reach.
  An operator memory keeps its `user` facet: recall admits every one-segment `operator:<id>`
  scope, so facet admission is what keeps one user's memory from another's. A `user` value
  containing `/` is refused, because it cannot name one scope segment. A deeper path such as
  `operator:x/project:y` is not cross-project.

### Fixed
- **A derived entity keeps its episode's facets.** Reflection created entities with no facets and
  merged a mention into any visible same-name entity, so a facet-gated episode leaked its entities
  to recall the episode itself was gated from. A new entity now carries the episode's facets, and
  merges only into an entity with the same facets.

### Changed
- **Site, README and the crate description say what ships today.** The site's version stamp is read from `Cargo.toml` at build time (it said 0.16.6), the language count is the manifest's 114 everywhere (the site said 103), "New in this release: v0.15.0" now reads "Shipped in v0.15.0", and the copy separates memory (what happened, what you told it) from knowledge (what it learned from your code and docs). The README retires "the wicked loop" for the four-layer platform and drops the stale 0.15.0 test count. The `wicked-estate` crate description takes effect on the next publish.

## [0.29.3] — 2026-10-15

Patch: a diagnostic line no longer kills the host thread that writes it (#335).

### Fixed
- **A diagnostic line no longer kills the thread that writes it (#333, wicked-core#957).** std's
  `eprintln!` panics when the write to stderr fails. A Node host (wicked-crew loading wicked-core
  through its napi addon, which links these crates) hands the process a non-blocking stderr pipe;
  when its reader lags, the write fails with EAGAIN and the logging thread dies, with the panic
  message lost the same way. The library crates now shadow the macro at their roots (store, memory,
  retrieve, observe, extract, overlay, resolve, and the `wicked-estate` lib): the same line is
  written, and dropped when stderr refuses it. The model2vec/FastEmbedder fallback when the memory
  store opens offline is the path hosts hit most. Binaries and unit tests keep std's macro. A
  workspace test fails when a library crate calls `eprintln!` without the shadow.

## [0.29.2] — 2026-10-11

Patch: the last consolidation leaks from the codex re-review of #329.

### Added
- **Knowledge proposals (`kind_type: "knowledge"`, DES-memory-vs-knowledge K3, #328).** A governed
  seat can propose acquired knowledge through the inert proposal queue; approval writes it to the
  knowledge store. (Merged just before the 0.29.2 release commit, so it ships here.)

### Fixed
- **Summaries built over expired Working memories are removed.** 0.29.0's archive folded expired
  scratch into root-scoped, unfaceted summaries; 0.29.1 dropped the sources but left those summaries
  recallable. Maintenance now removes every summary over an expired Working memory (sidecar and
  cross-store rows included) and rebuilds a summary that also covered durable sources from those
  survivors, at their exact scope and facets.
- **Working memories expire by kind, in every tier.** A `kind: working` capture with no tier lands
  Episodic, escaped expiry, and was distilled into facts and summaries. Expiry now selects by kind
  across tiers and runs before reflection; Working-kind memories are never distilled or archived.
- **Maintenance repairs every archive summary whose sources are gone or are scratch.** 0.29.1 could
  already have deleted the Working sources of a 0.29.0 root summary; such orphans are now found by
  their missing `source_ids`, removed, and rebuilt from any surviving durable sources at their exact
  scope and facets (removed outright when none survive). Idempotent.
- **`archive_cluster` never archives scratch** (Working kind or tier, any scope or age).
- **A supplied archive summary is used only for an unfiltered, single-group cluster.** When the
  scope filter dropped members (or the cluster spans groups), the summary is regenerated per group,
  so another scope's content never lands in this one's archive.

## [0.29.1] — 2026-10-11

Patch: consolidation (which 0.29.0 wired into `memory.reflect`) could widen who sees a memory.
Found by a post-merge codex review of #325.

### Fixed
- **Archiving never widens visibility.** A root-scope `memory.reflect` used to fold every
  descendant project's aged memories into one root-scoped, unfaceted summary, so project B's content
  (or a `{user: …}`-restricted memory) became recallable from project A, and `erase` of a project
  left that copy behind. `archive_cluster` now folds per exact source scope and facet set: each T4
  summary lives at its sources' scope and carries their facets.
- **Derived memories keep their source's facets.** Facts reflected from a faceted episode and skills
  promoted from a faceted fact were written without facets; they now inherit them (dedup compares
  facets too).
- **Expired Working memories are dropped, not archived.** 0.29.0 moved an expired Working memory to
  the archival tier and wrote a fresh summary of it, which made the expired content recallable
  again. `archive` now removes expired Working memories (and their cross-store edges) and writes no
  summary; recall also treats a Working-kind memory as expired whatever its tier.

## [0.29.0] — 2026-10-11

Minor bump: Working memory now expires, consolidation actually runs, and recall items say what they
are. Breaking for crate consumers: the unused background loop is removed, and `Recalled` /
`RecalledItem` gain fields (#325).

### Changed
- **Working memory expires after 24 h (`WORKING_TTL_SECS`).** Recall skips a Working memory past
  its TTL, and `archive` folds expired Working memories into a T4 node in their own cluster.
- **`memory.reflect` runs the full consolidation pass** (reflect → promote → archive). It stays a
  write tool, so a `--readonly` seat cannot trigger it.
- **Archiving is idempotent and deletes nothing.** Archived sources move to the archival tier with
  their content; a later pass no longer folds the same memories into another T4 node.
- **Recall reserves no slot for Working memories.** `budget_pack` packs every tier on score alone.

### Added
- `memory.recall` items carry `kind` and `created_at` (DES-memory-vs-knowledge K4); `RecalledItem`
  gains both with serde defaults, so older responses still deserialize.

### Removed
- `spawn_consolidation` / `ConsolidationHandle`: the background consolidation loop had no caller.
  `memory.reflect` is the maintenance entry point.

### Fixed
- **A `--readonly` server never creates a store file (crew#931, #326).** `wicked-estate-mcp
  --readonly` used to create every missing store it resolved (graph `--db`, `memory.db`,
  `knowledge.db`, `xedge.db`), which left debris in a run's state home.

## [0.28.0] — 2026-10-11

Minor bump: a new paging API on `Lineage` and `BlastRadius`, and a changed `Lineage` default depth.
The operator ruled on #279, "I want the full graph": every data-flow slice stays, and no answer is
silently cut off.

### Added
- **Lineage and BlastRadius answers are paged (#279, #323).** A reply that does not carry every row
  of its answer sets `truncated` and carries `next_cursor`. Pass it back as `cursor` (MCP), or as
  `--cursor` (CLI `lineage`, `blast-radius`), for the next rows of the same answer, until
  `next_cursor` is `null`. A cursor from another query or a changed graph is refused, never spliced.
  `total` counts the whole answer, and `page` says which rows a reply holds. New public module
  `wicked_estate_retrieve::paging`. A page keeps content plus diagnostics under the 25K budget;
  the one exception is a single row wider than the budget, which is carried whole on its own page
  with a diagnostic. Paging returns every row the bounded walk produced: a depth-ceiling or
  node-cap cut stays `truncated: true` after the last page.
  On both measured corpora (Covalent, vitejs/vite), every measured `flows_to` Lineage query is now
  completely retrievable (vite: 10 fixed and 146 sweep queries were cut before).

### Changed
- **`Lineage` defaults to depth 24, its ceiling (was 8) (#323).** A cut at the ceiling or the node
  cap stays reported (`depth_horizon_reached`, `node_cap_reached`, `truncated`).
- `Lineage` / `BlastRadius` rows are ordered by depth, then symbol, and `flows` by row, so pages
  join exactly. The CLI `blast-radius --json` `truncated_dependents` counts the rows on later pages.
- Diagnostics that echo a caller's name or id cut the echo at 200 chars.

### Documentation
- ADR-014: the ruling, the restated gates (every Lineage query completely retrievable; DB cost per
  stored edge, with vite's +14.7 % DB accepted; speed gates unchanged), "The full graph", and the
  pruning addendum (no pruning rule ships; none met the proof bar) (#323).

## [0.27.0] — 2026-10-11

Minor bump: a graph-output removal (ADR-014 S6c deleted) and a faster incremental re-index. There
is no public API break beyond the additions below; the semver check runs in CI.

**Re-index note:** the version bump re-extracts every graph on its next `index`, so existing graphs
drop the removed S6c edges without `--force`.

### Removed
- **TS local-object property flows (ADR-014 S6c, #319).** `property_write`, `object_literal` and
  `return_property` `flows_to` support is deleted under ADR-014's kill rule: it produced no edges on
  either real corpus measured (Covalent and vitejs/vite). A consumer that matched those construct
  names sees them no longer (only the readiness fixture produced them).

### Changed
- **Faster incremental re-index (ADR-014, #318).** An index pass now compiles each tree-sitter query
  lazily, once per language, and only for the languages it extracts (an additive plugin's query is
  still compiled to check its extension). Before, every present extension's query compiled up front,
  and `.ts`/`.mts`/`.cts` each compiled the same TypeScript query. No edge changes. The cumulative
  one-file re-index cost of the data-flow work against 0.24.0 is now +6.91 % on Covalent and +1.90 %
  on vite, under ADR-014's +15 % gate (it was +23.25 % on Covalent at 0.26.0).

### Added
- `treesitter::ExtractorCache` (lazy per-pass extractor cache) and `treesitter::query_compile_count()`
  (#318).

### Documentation
- ADR-014: the profile and fix, a second corpus (vitejs/vite `3b72997`) with every gate re-measured,
  and the keep/delete outcome (#318, #319, #320). On vite, S5b–S6b miss the unchanged Lineage
  truncation gate, and S6b also measured +16.14 % on its per-slice incremental gate (before #318;
  not re-measured per slice since). They are kept pending an operator ruling on #279, recorded in
  the ADR as a deviation from the kill rule.

## [0.26.0] — 2026-10-10

Minor bump for new graph output (ADR-014 Extension S6). There is no public API break.

**Re-index note:** the version bump re-extracts every graph on its next `index`, so existing graphs
gain the new TypeScript value-flow edges without `--force`.

### Added
- **TS value flow: inline array callbacks (ADR-014 S6a, #279, #300).** An inline arrow or function
  expression passed to `map`/`flatMap`/`forEach`/`filter`/`find`/`some`/`every`/`reduce` binds the
  receiver's elements to its parameter (`reduce`: the second, seeded by its initial value); its
  return flows to the result of `map`/`flatMap`/`reduce`, and `filter`/`find` results come from the
  receiver. `may_influence`, `convention` evidence (a method name proves no array). Named callbacks
  stay out (interprocedural).
- **TS value flow: `await` and `.then` (ADR-014 S6b, #301).** `await p`, `await f(x)` (composition,
  plus a resolved callee's return as the engine's `await_result`), and `.then` callbacks (parameter
  binding, chained results, `then_result` at `convention` evidence capped at Heuristic confidence)
  flow as `may_influence`.
- **TS value flow: local object properties (ADR-014 S6c, #302).** A property written on, or
  initialised in, a local object literal reaches a later `o.k` read in the same function, as
  `may_influence`. Only for a local object that is never passed on: there is no alias model.
- **TS value flow: closure returns (ADR-014 S6d, #303).** A returned arrow or function expression
  carries the captured values its returned expression reads, as `may_influence`; its own
  parameters and locals never contribute. This generalizes S5b's `return () => captured`.

### Changed
- **ADR-014 Extension S6 (#300).** Callbacks, `await`/`.then`, local object properties and closure
  returns join Option 2, one gated slice each; all four passed every gate.
  Cumulative on the pinned public Angular corpus: `flows_to` +14.78 % against 0.24.0 (+6.52 %
  against 0.25.0), full index flat; the one-file incremental re-index is about 0.2 s slower than
  0.25.0 (+19.4 %), consistent with a fixed per-process cost; the cause is not yet profiled
  (ADR-014).
- A `.then` call no longer composes from its receiver in S5b's `return_call` (#301): its result is
  its callback's returned value, and the receiver reaching it directly bypassed the callback.
- A named function expression binds its own name inside itself (#300).

## [0.25.0] — 2026-10-10

Minor bump for new graph output, as ADR-014 lays out for Option 2. There is no public API break.

**Re-index note:** the version bump re-extracts every graph on its next `index`, so existing graphs
gain the new TypeScript value-flow edges without `--force`.

### Added
- **TS value flow: callee return composition (ADR-014 S5b, #279, #296).** A returned call now writes
  the owner's return slot as `may_influence`: `return raw.replace(..)` from its identifier receiver,
  and `return f(x)` from its identifier arguments. A returned no-parameter, single-identifier arrow
  (`return () => captured`) does the same. A callee's result therefore flows back to its call site
  through the existing `call_result` hop. This is value flow, not a sanitizer model (ADR-014
  prohibited claims).
- **TS value flow: destructuring (ADR-014 S5c, #297).** Flat object and array destructuring of an
  identifier (shorthand, renamed, defaulted, rest, elements) flows into each binding as
  `may_influence`. Nested patterns and member or call sources contribute nothing.
- **TS value flow: loops (ADR-014 S5d, #298).** `for…of` element binding (identifier, flat array or
  shorthand object pattern) and loop-carried `acc = acc + it` / `acc += it` flow as
  `may_influence`. `for…in` keys contribute nothing.
- `scripts/measure-dataflow.py` runs ADR-014's measurement procedure (`--self-test` pins its
  semantics gate). The measured numbers for each slice are recorded in ADR-014.

### Changed
- **ADR-014 accepted: Option 2 (#279, #295).** Bounded intraprocedural value-flow summaries. Primitives
  1–3 passed every gate (cumulative `flows_to` growth +7.7 % on the pinned public Angular corpus;
  index time within noise). Option 3 (taint) stays no-go.

### Fixed
- **A `return` inside a destructured arrow or a private arrow field (#296).** Such a callable mints
  no definition, but its body was an owned return barrier. So `const { a } = () => { return raw; }`
  gave the enclosing function a false return flow, and `#h = (raw) => { return raw; }` gave the
  enclosing class one. Owned barrier and scope captures now require the definition shapes.

## [0.24.0] — 2026-10-10

Minor bump, not a patch: public API breaks, as the 0.x scheme allows.
- `scip_edges` is removed.
- `ResolutionTier` and `Provenance` gain `Compiler`.
- The CLI's `lineage` and the bespoke arms change their argv contracts (W8.5, W8.6).

**Re-index note:** the version bump re-extracts every graph on its next `index`. That retires
the `Calls`/`References` base edges older `scip` runs wrote; re-run `scip` to write support-plane
`References`. Ingest Angular evidence with `adapters/angular-evidence` plus `wicked-estate evidence`.

### Changed (breaking)
- **Semantic evidence: one envelope for every precise producer, and SCIP references never become
  calls (TS-S2C, #275).** `wicked_estate_core::evidence` is the versioned `SemanticEvidence` v1
  envelope: a producer profile (name, version, `index`/`compiler` class, declared capabilities),
  a snapshot, an optional generation, documents with their position encoding, and facts.
  Correlation is deterministic and counts every fact it does not project by reason. Accepted
  facts go through the TS-S2A support plane (`replace_edge_supports`), so the snapshot replaces
  that owner's previous facts. A `Calls` edge needs a declared `calls` capability, a site and an
  exact target. The SCIP adapter (`wicked_estate_resolve::scip_evidence`, scip crate 0.10, typed
  ranges) replaces `scip_edges`. It declares definitions and references only, because SCIP has
  no call role, so `wicked-estate scip` now writes support-plane `References` and never `Calls`.
  `ResolutionTier::Compiler` / `Provenance::Compiler` are new. Contract: ENGINE-CONTRACT §3.5.
- **`wicked-estate lineage` runs on the RetrievalTool bridge (W8.5, #276).** The selector is a
  positional `<symbol>` (an exact name or `SymbolId`, value slots included), and `--symbol` is
  removed. An unknown, ambiguous or absent selector exits non-zero with nothing on stdout.
  `--json` prints the tool's `content` on stdout, with every diagnostic and the real per-root
  freshness on stderr. A `--depth` above 24 is clamped by the tool and reported as `CLAMPED:`
  instead of being refused. `resolve_operand` checks an exact `SymbolId` before names, for
  `path` and every bridged command. Bridged commands refuse `+N` integers and empty operands,
  and exit 0 on a closed stdout.
- **Bespoke CLI commands reject malformed values, surplus or missing operands, accidental
  repeats, and flags they would ignore in combination (W8.6).** 0.21.0 made each command reject
  flags it does not read (#197, #206). Four more accept-and-ignore paths remained in the shared
  argv parser. Each still exited 0 with an answer to a different question:
  - **A malformed value fell back to the default.** `correspond --top abc` used 20,
    `--min-score x` used 0.35, `annotate --confidence x` used 1.0, `subscribe --since x` used 0,
    `source --cluster abc` dropped the selector, `--max-*-chars x` meant unbounded,
    `graph-view --limit x` used 80, `context --budget x` used 4096, and the `clusters` knobs fell
    back silently. `--weight` other than `semantic` meant graph mode, `export --format` other
    than `json` meant ndjson, and `semantics --validated` other than `true|1|yes` meant false.
  - **Extra operands were dropped.** `stats foo` ignored `foo` and `query a b` searched for `a`
    (#205 fixed the same class in `stale-annotations` alone). A missing operand ran on an
    empty one: `by-requirement` searched for `""`, and `semantics` printed usage but exited 0.
    `version foo` (#200's new command) printed the version and ignored `foo`.
  - **A repeated flag took its last value.** `nodes --kind A --kind B` listed only `B`.
  - **A flag that meant nothing in combination was dropped.**
    - `semantics --validated-by` without `--validated` was recorded nowhere.
    - In `clusters`, each mode silently ignored the other mode's knobs. `--eps`/`--min-pts`
      were ignored under `--k`, and `--summary` without `--json`.
    - In `nodes`, `--kind` was ignored under `--annotated-with`, and `--semantics` without
      `--json`.
    - `export --nodes-only --edges-only` exported nothing.
    - `graph-view --focus` was never looked up under `--limit 0`.
    - `index`/`watch --history` and `index --embeddings` were skipped on an in-memory store,
      whether `--db :memory:` or `WICKED_ESTATE_DB=:memory:` selected it.

  `cli_flags::COMMANDS` is now the one pre-I/O contract for every bespoke command. Each row
  records the command's typed operands and, for each flag, its value type, whether it accepts
  `--flag=value`, and whether it may repeat. `cli_flags::parse` checks the argv and coerces each
  value once, and the command reads that result. There is no second, lenient parse.

  Each row also declares rules between its flags and operands, in place of checks scattered
  through the arms:
  - required flags;
  - "one of these";
  - "this flag needs that one";
  - "this flag is ignored with that one";
  - flags that can stand in for the operand (`source` selectors, `annotate --symbol`,
    `stale-annotations --older-than`).

  #205's cutoff spellings and the `annotate` evidence envelope are typed rows too: `Instant`
  (`<unix-seconds | YYYY-MM-DD>`), `Window` (`--older-than <N>{s,m,h,d,w}`) and `Verified`
  (`--last-verified now|<secs>|YYYY-MM-DD`), each coerced by the `cutoff` parsers. The table's
  exclusive-operand rule replaces `cutoff::resolve`.

  Each case above now exits 1 before any store is opened, with usage and the offending field on
  stderr and nothing on stdout. Counts reject signs, fractions and overflow. Numbers must be
  finite and non-negative. `--confidence` must be in `0.0`–`1.0` and `--eps` in `0.0`–`2.0`, the
  documented ranges. An empty value is refused, as is an empty item in a comma list
  (`--symbols a,,b`, `--dbs a,,b`). `annotate`/`annotations` take `<name>` or
  `--symbol`, not both. `plugins` takes only `list`. `clusters --k` with `--eps`/`--min-pts` was
  documented as ignoring them; it is now a usage error, like every other ignored combination.

  These are unchanged: `cross-graph --db` and `graph-view --ignore` still repeat and use every
  value in order; `--repo=`/`--as=` and `blast-radius --depth=` keep their inline forms; `-` and
  `-1` are still operands and `-x` a flag; `--help` is still help only in flag position. Help is
  still help after `--repo=x`. In `lineage`/`supports` it is now refused in a value slot too
  (`lineage --depth --help`), instead of printing the banner. `source` selector precedence and its
  JSON-only budgets are unchanged, as is every documented working invocation and every result
  schema. **Scripts that relied on an ignored value, operand, repeat or flag now fail.**

### Added
- **Angular compiler adapter and compiler-resolved inputs (TS-S3, #277).** A companion adapter,
  `adapters/angular-evidence`, pinned exactly to Angular 22.2.2, emits `input_binding` facts.
  It resolves every input through the compiler's directive metadata: aliases, inheritance,
  signal and model inputs, transforms, host directives, structural directives, control flow and
  `templateUrl`. The engine projects them as `compiler`-evidence `flows_to` between canonical
  field slots. Every property and accessor of a decorated class gets its field slot, and
  `abstract class` declarations are `Class` nodes. A new
  `wicked-estate evidence <envelope.json>` CLI ingests an envelope. Fixtures are
  compiler-derived and re-derived in CI. The decision is recorded in ADR-013.
- **Angular outputs and template events (TS-S4, #278).** `event_binding` facts give each handler
  an `event-listens` edge to the output's field slot (event delivery, never `Calls`) and carry
  `$event` as `flows_to` into host fields or handler parameters (`flow::param_slot_id`).
  Confirmed DOM events are counted and never projected.
- **ADR-014: the data-flow / taint decision record (TS-S5, #279).** Status Proposed, with a
  pinned readiness test (`tests/dataflow_readiness.rs`).

### Fixed
- **`rules.recall` steering parity with core (FND-EST-02).** It adds the `steering_type` facet
  (MCP and `rules-recall --steering-type`; a pre-steering rule is `architecture`; exact match,
  as core does). It no longer recalls effect-bearing decide-lane rules. The semantics are
  pinned by a golden fixture shared byte-identical with wicked-core.
- **Bench measures what it says (BENCH-01/02).** `blast_radius_coverage_pct` is replaced by
  `direct_ref_resolution_*`: a matched population, `null` when either side cannot be read.
  The bench CLI rejects unknown flags and missing paths, implements `--no-report`, and fails a
  run that drops a requested repo. Its docs no longer claim an agent A/B runner.

## [0.23.0] — 2026-10-09

Minor bump, not a patch: value-slot ids change (#216). `SYMBOL_ID_SCHEME` goes 3 → 4, so a graph
written by an older version is fully re-extracted on its next `wicked-estate index`. The existing
scheme gate does this automatically: no flag and no manual step. Until that re-index, a stored
graph keeps its old value ids. See **Changed (breaking)**.

### Changed (breaking)
- **Value slots are binding-scoped (#216).** A value slot was `{owner}:local:{name}` for every
  binding of a name in one callable, so a callback parameter that shadowed the method's
  parameter, or a block-scoped `const` that shadowed it, merged with it into ONE node and a false
  flow ran between them. A reference now resolves to the innermost declaration of its name in its
  owner:
  - the owner's parameter is `{owner}:param:{name}` (was `:local:`);
  - a binding of the owner's own body keeps `{owner}:local:{name}`;
  - a binding of a nested block, `for`, `catch`, `switch` or callback is `{owner}:local:{name}@{n}`,
    where `n` numbers, from 1 in source order, the owner's nested scopes that bind that name.

  Line shifts and unrelated blocks keep every id (ADR-002). Destructured bindings
  (`{a, b: c, ...d}`, `[e = f]`) are bound too, and `var` binds in its function. A read of a
  parameter is the parameter's own node; it is no longer re-emitted as a Variable. Consumers that
  matched a parameter slot by its `:local:` id must use `:param:`. The ENGINE-CONTRACT §3.2
  shadowing example now yields two slots, each carrying only its own fact.

### Added
- **Value lineage for `.tsx` and JavaScript (`.js` / `.jsx` / `.mjs` / `.cjs`) (#213).**
  `tsx.scm` carries the TypeScript value-flow block. `javascript.scm` has the JS spelling: bare and
  defaulted parameters, `field_definition`, and no Angular conventions. Rule ids are
  `tsx/<evidence>/<construct>` and `javascript/<evidence>/<construct>`. TSX/JS call sites anchor the
  whole call expression, as TypeScript's do, so their `Calls` edge location is now the call span
  instead of the callee identifier.
- **`this.<field>` reads join the class field slot (#215).** `const t = this.tenantId` reads the
  class-owned `:field:tenantId` slot, the one an `@Input()` or a `this.f = v` writes, so an
  `@Input()` value reaches the methods that read it. A `this` under an ordinary function, a
  generator or an object-literal method is not the class instance, and stays a def-owned
  `this.<name>` property read.
- **`GraphRead::file_call_refs` / `GraphWrite::set_file_call_refs` (#220).** These are provided
  trait methods with defaults, so no implementor breaks. Each indexed file records the value-flow
  call references its extraction produced. SQLite stores them in a new `file_call_refs` table
  (created on open), and `remove_file` deletes the file's row. MemStore also stores them, and the
  memory and overlay wrappers forward both methods. Postgres and Surreal use the default, which
  records nothing.

### Changed
- **A callee-only edit no longer re-extracts its callers (#220).** The callers' recorded refs are
  re-resolved against the new index, and the call-derived `flows_to` edges into the changed callee
  are re-derived from them, so only the edited file is parsed. The replay runs only when it equals
  a re-extraction: the changed files define the same symbols of the same kinds, and lose no return
  endpoint. A rename, a removed definition, a lost `return <ident>`, or a caller with no record (a
  graph indexed before 0.23.0) still re-extracts the callers. The back-fill pass also reads the
  record instead of re-parsing stored content.

### Fixed
- An optional parameter (`a?: string`) fills its own positional value slot, so its call-argument
  hop is no longer lost (#213).
- A generator body and an unnamed (computed or private) method body are return barriers. A
  `return` inside them is no longer attributed to the enclosing definition (#213 review).

## [0.22.0] — 2026-10-09

Minor bump, not a patch: MCP `tools/call` now rejects arguments outside the advertised
schema (#212), a reserved or misspelt `@flow.*` capture fails the query load (#235),
property-read value nodes change kind and identity (#214, #208), and several CLI read
commands fail closed or take stricter operands (#246, #234, #205). See **Changed (breaking)**.

### Changed (breaking)
- **MCP `tools/call` validates arguments against the advertised `inputSchema` (#212).** An unknown
  argument (every retrieval schema sets `additionalProperties: false`), a missing required
  argument, a wrong `type`, a value outside an `enum` or a wrong array item type now returns an
  `isError` tool result naming the property, e.g. `SearchEntity: invalid arguments: unknown
  argument 'totally_unknown' (accepted: …)`. Before, `{"symbol": …, "totally_unknown": 1}` was
  silently accepted. Out-of-range numbers still dispatch (the tools clamp them by contract), and
  an explicit `null` for an optional argument is accepted. A client that sent a misspelt or extra
  argument breaks. That is the fix.
- **A reserved or misspelt `@flow.*` capture fails the query load (#235).** A plugin or override
  query that names a `scip` / `compiler` / `call_derived` evidence class or a misspelt anchor
  (`@flow.valeu.syntax.assignment`) is now refused at load. An override falls back to the built-in
  query loudly, and a plugin language does not load. Before, the capture was dropped silently.
  Every shipped `.scm` is pinned by a test that walks its `@flow.*` captures.
- **Property-read value nodes are `NodeKind::Synthetic` and keyed by their `object.property` path
  (#214, #208).** A function-scoped `const a = customer.id` no longer mints a `field` node owned
  by a function. A prettier-wrapped `customer⏎ .id` or an optional `raw?.name` now mints the same
  node as the plain form. Ids that carried whitespace change, and consumers grouping `Field` nodes
  by owner type no longer see them.
- **Read commands fail closed on a missing `--db` (#246).** `query`, `blast-radius`, `path`,
  `stats`, `graph-view`, `source`, `by-requirement`, `annotations`, `stale-annotations`,
  `fingerprint`, `changed-since`, `entrypoints`, `leaves`, `dead-code`, `nodes`, `resolve` and
  `export` now share `lineage`'s check (after the arm's own usage checks, before the store is
  opened): a SQLite path that does not exist (or a zero-byte file)
  is `no graph at <db> (<cmd> never creates one)`, exit 1, and the file is NOT created. Before,
  each opened an empty graph and answered "absent" with exit 0. Writers (`index`, `annotate`,
  `semantics`, …) keep creating. A shell-out that relied on exit 0 against a missing db breaks;
  that is the fix.
- **`resolve <name>` returns structural symbols only (#234).** Synthetic value slots share real
  symbols' names (`resolve runs`: 63 slots beside 1 function on a 905-file repo); the default is
  now `is_structural_symbol`, like every other name-based arm, and `--include-values` is the
  explicit way back in. ENGINE-CONTRACT §3.3 row updated. Crew's cross-repo symbol search
  (which shells out to `resolve <name> --json`) sees fewer rows — the real ones.
- **`stale-annotations` takes exactly one cutoff (#205).** The arm took the first parseable
  integer anywhere in argv, so `stale-annotations soon 100` ran at cutoff 100 and
  `stale-annotations 2026 01 01` ran at 2026 with the rest dropped — a plausible wrong answer
  with exit 0. Stray operands, two operands, or an operand together with `--older-than` are now
  a usage error (exit 1). A caller that passed stray operands breaks; that is the fix, as with
  #197/#206. Unix seconds are ASCII digits only: `+100` and `-100` are refused (`i64` parsing
  had accepted the sign).
- **Payload annotations are ranked at every size.** `RetrieveEntity` (MCP) kept insertion order
  under the 20-annotation cap and ranked only over it; `nodes --json` / `source --json` always
  ranked. One entity therefore listed its annotations in two orders depending on the surface.
  Every payload now ranks advisory-class first, then `ts` descending, at any count, so the order
  no longer flips when an entity crosses 20. A consumer of `RetrieveEntity` that read
  `annotations[]` positionally sees a new order; the set, the cap and `annotation_summary` are
  unchanged. The spec (`docs/recon/annotation-consumer-spec.md`) fixed the order only over the cap.

### Added
- **`GraphRead::count_symbols` and `GraphRead::find_structural_symbols` (#177, #218).** Both are
  provided methods, so existing stores keep compiling. `count_symbols` returns the unlimited
  `find_symbols` length; `SqliteStore` counts over the `name` / `kind` / `language` columns
  without decoding any `Node`. `find_structural_symbols` excludes synthetic value-flow slots
  before `limit`. Name→symbol seeding (`SearchEntity`, `ContextPack`, `ContextBundle`,
  `budget_context`) now uses it, so the over-fetch-and-escalate heuristic is gone. The overlay and
  `OverlayMemStore` delegate both. A conformance suite pins them on MemStore and SqliteStore.
- **A plain reassignment is a value hop (#217).** `typescript.scm` records `out = tainted`
  (`typescript/syntax/reassignment`), so `let out = trusted; out = tainted; return out;` reports
  both producers instead of a lineage that looked complete with one.
- **`wicked-estate --version` / `-V` / `version` (#200)** prints `wicked-estate <version>` —
  one line, nothing else on stdout, exit 0. Before, all three fell into the ~100-line usage
  banner (exit 0), and the version had to be scraped off its first line.
- **`query --json` (#199)** emits `resolve --json`'s rows (`[{symbol_id,name,kind,file,line}]`)
  instead of being rejected as a foreign flag; the `query` banner line points at it.
- **`blast-radius --json` rows carry `depth` (#191)** — hops from the target, `1` = direct
  dependent — the field the MCP `BlastRadius` tool always returned. `BlastRadius::depths` carries
  it from `blast_radius_by_name` (additive on a `#[non_exhaustive]` struct).
- **The usage banner is a complete command inventory (#202):** `graph-view`, `by-requirement`
  and `semantics` were dispatched but undocumented; `graph-view`'s line says its JSON shape is
  not yet a committed contract. `tests/cli_surface.rs::banner_lists_every_dispatch_arm` reads the
  dispatch arms off `main.rs` and fails when one is missing from `help`.
- **`lineage` text mode hints when the operand is a NAME (#244):** an empty leaf whose operand
  matches no symbol id but one or more symbol names prints a note naming
  `wicked-estate resolve <name> --json`. JSON output unchanged.
- **`annotate` writes the evidence envelope.** `--source-type S`, `--extraction-method M` and
  `--last-verified now|<unix-seconds>|YYYY-MM-DD` (UTC) set the three fields `stale-annotations`
  and every `--json` read now surface. Before, a CLI-written row was always
  `unspecified` / `manual` / `last_verified = 0`, so a CLI user could never record a
  re-verification and `stale-annotations` reported every CLI fact as stale forever. Re-verify
  with `annotate … --last-verified now --replace`. Omitted flags keep those defaults. An empty
  `--source-type` / `--extraction-method`, an unparseable or pre-1970 `--last-verified` is a usage
  error that writes nothing. The flags are declared in `cli_flags` for `annotate` only.
- **`stale-annotations` accepts a date or a window (#205).** Besides Unix seconds, the cutoff
  may be `YYYY-MM-DD` (00:00:00 UTC, strict: `2026-02-30` is refused) or
  `--older-than <N>{s,m,h,d,w}` (`now − N`; `--older-than 90d` is "not verified in 90 days"; a
  bare `90` is refused rather than guessed). The human line echoes the resolved instant,
  `cutoff 1767225600 (2026-01-01T00:00:00Z)`; `--json` is unchanged. `--older-than` is declared in
  `cli_flags` for `stale-annotations` only. No new dependency.

### Fixed
- **An incremental re-index keeps the call-derived edges unchanged callers own (#229).**
  `remove_file` deletes every edge sourced at a re-extracted file's nodes, including
  `call_argument` flows (callee parameter ← caller argument) owned by the caller's call site.
  Forcing the one-hop callers of an edit therefore dropped *their* callers' hops: 446 `flows_to`
  were lost on a 564-file TypeScript repo, all owned by files that were not re-extracted. The
  indexer now restores those value-flow edges after the write, so incremental equals full.
- **SQLite traverse reports the node cap only when a node was dropped (#225).** Each reach leg
  fetches `max_nodes + 1` rows (fencepost) and keeps the nearest nodes by depth, then symbol.
  Exactly `max_nodes` reachable nodes is a complete walk; before, it said `node_cap_reached`.
  `Subgraph::depth_horizon_reached` documents that it is a lower bound when the node cap also bit.
- **Traverse bound reporting on the overlay and Postgres (#226).** The overlay cross ply reads its
  rows uncapped and marks the node cap for any new foreign node the `max_cross_nodes` budget
  leaves out. It no longer expands an anchor at `max_depth` (that marks the depth horizon
  instead), and it reports a `max_cross_hops` cut. `PostgresStore` truncates by depth then id,
  never by id alone.
- **Value-flow locations are deterministic (#209).** Call sites are grouped in key order, so the
  site that mints a shared value node, and its stored location, is the same on every index.
- **No `call_result` hop into a callee without a return value (#210).** Before, it was minted and
  then pruned as dangling, orphaning the consumer local. The prune message no longer says
  "incremental" on a first index.
- **`lineage --json` no longer panics on a closed stdout (#247):** `| head -1` ends the document
  quietly (exit 0) instead of a `failed printing to stdout` panic; text mode's broken pipe is
  handled the same way, and `resolve --json` / `query --json` write through the same seam. Every
  other write error is still returned.
- **`Lineage` refuses an unsupported `relation` (#211).** `relation: "flow_to"` (any value other
  than `flows_to`) used to fall back to dependency lineage with the same response keys — 11
  confident rows and 0 indistinguishable on the wire. It is now `Error::Invalid` (MCP `isError`,
  CLI exit 1) naming the bad value and the supported one. Every reply echoes the effective
  `"relation": "dependency" | "flows_to"`: its absence identifies an older server, a mismatch an
  ignored argument. The tool description says so and names the `flows` array. No wicked-core
  caller passes `relation`; wicked-garden's search skill should spell it `flows_to`.
- **`Path.depth_bounded` is the exact cause (#230).** It followed a "frontier touched" heuristic
  (a found 3-hop route at depth 3 read as bounded); it is now `Subgraph::depth_horizon_reached`
  (#222) — true only when something lay beyond the horizon, found route or not. CLI text prints
  the bound lines only on `no path found`; both operands resolving to one candidate is a zero-hop
  route decided before any walk (no bounds, worded "resolve to a candidate for both endpoints",
  not "the same symbol" — 79 nodes may share a name).
- **Missing-`symbol` replies carry the #190 cause keys (#227).** `TraverseGraph{}`,
  `BlastRadius{}` and `Lineage{}` now emit `depth_horizon_reached: false`,
  `node_cap_reached: false` and `searched_depth` = the effective default, like every other reply.
- **`Path`'s description tells agents what an absence means (#230):** proven only when both
  bound flags are false; raise `depth` / `max_nodes` (MCP defaults are smaller than the CLI's)
  before concluding from one.
- **Conformance goldens (#230 item 4):** `schemas/Path.json` names the release that introduced
  the tool (0.18.0, #221) instead of 0.16.7, ends with a newline, and carries the current
  description; `schemas/Lineage.json`'s description re-stamped for #211. The conformance test
  compares `inputSchema.required`/`properties`, which are unchanged.
- **`path_between` runs against live Postgres in `postgres-conformance` (#228 item 2):**
  `path_backends::path_between_on_postgres_matches_the_embedded_backends` (feature-gated, skips
  without `TEST_POSTGRES_URL`).

Not in this change: #230 item 6 (an R4 payload-size marker for `Path`) needs its own design —
dropping hops would make a route invalid, so it wants a structured, flagged elision.
- **Annotation `--json` carries the evidence envelope (#204).** `annotations`,
  `annotations --symbol`, `stale-annotations`, `nodes` and `source` `--json` now emit
  `last_verified`, `source_type` and `extraction_method` on every annotation. Before, `ts`
  (write time) was the only clock in the document, so a never-verified row
  (`last_verified: 0`) read as "verified just now" — in the JSON of the very command that
  selects on `last_verified`. The CLI's private renderer (`source_bundle::annotation_json`) is
  deleted, and so are its copies of the payload cap and summary
  (`MAX_ANNOTATIONS_PER_ENTITY`, `cap_annotations_for_payload`, `annotation_summary`): every CLI
  arm and the MCP payloads now share `wicked_estate_retrieve::{annotation_json,
  annotation_summary, payload_annotations_json, MAX_PAYLOAD_ANNOTATIONS}`, so the two surfaces
  cannot drift again. Additive: existing keys are unchanged. Cost: ~105 chars
  per annotation pretty-printed (~2.1K for a node at the 20-annotation cap); `--max-total-chars`
  budgets source text only and is unaffected.
- **The `stale-annotations` banner states the cutoff unit (#205):**
  `<cutoff-unix-seconds | YYYY-MM-DD>` and the `--older-than` form, matching the usage error.

### Documentation
- **`annotations --json` container shape (#203, kept by decision).** `--help` now documents
  that `annotations <name>` emits an array (a name is a search; it can match many symbols) and
  `annotations --symbol <id>` a single object (an id names one). Not harmonized: the split
  reflects the lookup's cardinality, and changing it would break every `--symbol` reader to
  save a consumer one `if`.

## [0.21.0] — 2026-10-06

Minor bump, not a patch: the bespoke CLI arms now reject flags they do not read (#197, #206),
and `GraphRead`/`GraphWrite` gain required methods (TS-S2A), so out-of-tree store
implementations must add them. See **Changed (breaking)**.

### Added
- **`wicked-estate rules-inventory` and `wicked-estate rules-recall` (#196).** The MCP
  `RulesInventory` and `rules.recall` tools from the CLI. Each is one row of
  `tool_bridge::COMMANDS`, with no new dispatch arm. `--json` writes the tool's `content`
  unchanged as one document on stdout, with diagnostics on stderr. Flags are strict:
  `rules-inventory --bogus x` exits non-zero. `rules-recall` takes `--severity`, `--rule-type`,
  `--language`, `--layer`, `--framework`, `--scope`, `--projects` and `--limit`. They carry the
  tool's facet rules: language, layer and framework are wildcards, severity and rule type are
  exact, and scope is a subtree prefix. The bridge gains `FlagType::Str`, a verbatim string. An
  empty string is rejected, because the tool reads `""` as an absent facet. A graph with no
  rules gives an empty document and exit 0 (R1). Memory, knowledge and proposal tools are not
  RetrievalTools and still have no CLI.
- **Authoritative, replaceable edge support (TS-S2A).** A producer can now replace the complete
  support set it owns for one snapshot — `replace_edge_supports(owner, generation, facts)` —
  instead of only adding facts that nothing can retract. Facts it stops asserting disappear;
  identical replays are no-ops; an older or conflicting generation is rejected and writes
  nothing; replacement is atomic on every store. Each fact carries the producer's own opaque
  `fact_id`, compared byte-for-byte and never parsed or normalized, so toolchains whose display
  names coincide never collide. Two producers supporting the same edge never delete each other's
  facts, and the edge written by ordinary indexing is kept and restored exactly when the last
  support goes. The public edge is re-projected from the authoritative rows, so `flow_support`
  stays a bounded explanatory sample and evicting a row from it changes nothing else. No
  producer writes support yet; that is TS-S2 (SCIP) and TS-S3 (Angular). Contract:
  `docs/ENGINE-CONTRACT.md` §3.4.
  - **CLI:** `wicked-estate supports owners | edge --source --target --kind | retract --producer
    --snapshot` lists owners and generations, shows the authoritative rows behind one edge, and
    clears an owner. `--json` equals the store's answer, the whole document stays under the 25K
    R4 budget, arguments are strict, and a missing or empty `--db` is refused, not created.
    `--kind` takes the stored spelling: a case variant of a built-in kind (`Calls`) is a usage
    error, not a tag that answers an empty result; a tag the built-in kinds do not define is
    matched as `{"other": …}` with a note on stderr. Text mode prints a fact's site with a
    1-based line, like the rest of the CLI (`--json` keeps the raw span).
  - **Storage:** additive `support_owners`, `edge_supports` and `edge_base` tables (SQLite,
    Postgres) and `support_owner`, `edge_support`, `edge_base` (SurrealDB). They are created on
    open, and no existing edge is rewritten. A graph without support behaves exactly as before.
    Before downgrading a graph that holds support, retract every owner
    (`wicked-estate supports retract`).
  - **Postgres:** support writes are serialized across concurrent writers by a
    transaction-scoped advisory lock — exclusive for a replacement, shared for `upsert_edges`,
    `remove_file` and `prune_dangling_edges`. Called outside a batch, those three now run in a
    transaction of their own (previously each statement autocommitted), so the lock covers the
    whole call and an unbatched `remove_file` is atomic.

### Changed (breaking)
- **Bespoke CLI commands reject flags they do not read (#197, #206).** Before, the shared argv
  parser swallowed any flag it knew, including flags owned by other commands, and pushed
  unknown ones into the operand list. Each command then ran on its defaults and exited 0.
  `nodes --bogus-flag zzz` and `nodes --symbol <id>` both printed every node in the graph
  (61,182 rows on one real index). `source <name> --symbols <id>` printed both bodies of a
  duplicated name, because the text path dropped the selector that pinned one. Now every
  bespoke command checks its argv against the flags it owns (`cli_flags::COMMANDS`) before
  parsing. The command fails with usage and exit 1 on any of these:
  - an unknown flag;
  - a flag owned by another command (the error names the commands that take it);
  - a missing value, or a value that is itself a `--flag`;
  - `--flag=value` where the command only parses `--flag value`;
  - a value given to a switch.
  A value may not begin with `--`, and there is no `--` end-of-options separator. `--help`/`-h`
  is a help request only in flag position; in a value slot it is a refused value, so
  `nodes --db --help` fails instead of running on a store named `--help`.
  `--repo=`/`--as=` and `blast-radius --depth=` keep their inline forms. `lineage` and the
  bridged commands already parsed strictly and are unchanged. **Scripts that pass a flag a
  command ignores now fail instead of getting output.** That failure is the fix: the output
  answered a different question than the one asked. No command loses a flag it reads.
- **`source` text mode honours `--symbols`, `--cluster`, `--file` and `--signatures-only`
  (#206).** It uses the same documented precedence as `--json`
  (`--symbols > --cluster > --file > <name>`). The header names the selector, e.g.
  `1 match(es) for --symbols <id>:`. A bare `<name>` prints exactly as before.
  `--max-total-chars`/`--max-node-chars` shape only the JSON bundle, so without `--json` they
  are now a usage error instead of being ignored. With no selector and no `<name>`, `source`
  fails with usage before opening `--db`, so a mistyped path no longer leaves an empty store
  behind.
- **`GraphRead` and `GraphWrite` gain required methods (TS-S2A).** `GraphRead::edge_supports`,
  `GraphRead::support_generation`, `GraphRead::support_owners` and
  `GraphWrite::replace_edge_supports` have no default: a store that could not honour atomic,
  producer-owned replacement must not pretend to. An out-of-tree `GraphRead`/`GraphWrite`
  implementation fails to compile until it implements them (a delegating wrapper forwards all
  four). The one known out-of-tree implementation is wicked-core's `AnyStore`
  (`crates/wicked-apps-core/src/store_any.rs`), pinned to estate 0.16.7: it needs the four
  forwarding arms when that pin moves. The new `SupportFact`, `SupportOwner`,
  `SupportOwnerState`, `EdgeSupport` and `SupportReplacement` are `#[non_exhaustive]`; build
  them with their `new` constructors.

### Fixed
- **`rules.recall` reports a `limit` above its ceiling of 500** as a `CLAMPED:` diagnostic, like
  every other clamping RetrievalTool (#190). Before, it silently used 500.
- **SurrealStore `remove_file` left edges sourced from the removed file (found in TS-S2A).** An
  edge with no location whose source node lived in the removed file survived, dangling: the
  delete's `file = … OR src INSIDE …` predicate matched only its first half under surrealdb 3.2.
  It now selects the edges and deletes them by key. `graph_store_suite` checks both halves on
  every store.

## [0.20.0] — 2026-10-04

Minor bump, not a patch: the CLI `rank`/`hotspots` output and the
`cross_graph_blast_radius` return type change. See **Changed (breaking)**.

### Added
- **`wicked-estate lineage --symbol <SYMBOL_ID> [--depth N] [--relation flows_to] [--json]` (TS-S1B).**
  The MCP `Lineage` tool from the CLI — a frontend, not new evidence: no new extraction, edge,
  confidence rule or storage behaviour. Default is dependency lineage; `--relation flows_to` is
  static semantic value lineage, producer → consumer, with per-hop evidence (not taint analysis).
  `--symbol` is an exact `SymbolId` (value slots allowed; no name resolution). `--depth` is
  `0..=24`, default 8, as in MCP; above 24, an unknown or foreign flag, a repeated flag, or a
  missing value fails non-zero with usage, before any store is opened. An absent id returns the
  tool's empty result, exit 0; a nonexistent `--db` path fails instead of creating an empty graph.
  `--json` prints the tool's `RetrievalResult` once as `{"content", "diagnostics"}` (plus the MCP
  server's `STALENESS: commits_behind=N` line when behind), equal to the parsed MCP response for
  the same db state and arguments. The MCP server's startup staleness computation moved into
  `wicked_estate::graph_commits_behind` / `staleness_diagnostic` so both frontends share it.
  Text mode prints the tool's diagnostics on stderr as `note: …`, except the retrieval layer's
  `STALENESS: commits_behind not available at this layer …` cue, which the CLI's own stdout
  staleness notice supersedes (`--json` keeps it, for parity).
  Additive: no existing command's output changes, and CLI `resolve` visibility is untouched.
- **`wicked-estate traverse <symbol>` — and the RetrievalTool→CLI bridge behind it.** The CLI
  now exposes MCP `TraverseGraph` (`--depth`, `--direction`, `--edge-kinds`, `--max-nodes`,
  `--json`). `<symbol>` is an exact name or a SymbolId, resolved by the same rule as `path`. It
  is the first row of `tool_bridge::COMMANDS`; a further RetrievalTool becomes a CLI command by
  adding a row, not a dispatch arm. Bridged commands are **strict**: an unknown, repeated or
  mistyped flag, or a value outside a closed set (`--direction sideways`, `--edge-kinds cals`),
  exits non-zero instead of being ignored (#197/#206 class). `--json` writes the MCP `content`
  document unchanged as exactly one JSON document on stdout. Diagnostics go to stderr, including
  the real commits-behind `STALENESS:` line (#198 for this surface). It replaces the tool's
  transport-addressed placeholder and is always present. It says `0 commits` only when every
  indexed root was checked. Otherwise it names each unchecked repo or root as `unknown`, and
  never guesses a cause. A `--db` that does not exist (a bare path or `sqlite://<path>`) or is a
  zero-length file is an error (`no graph at <spec>`), as for `lineage`: bridged commands never
  create a graph, so a typo cannot read as an empty ranking. Interim difference: `lineage --json`
  (hand-rolled, above) states freshness inside the JSON `diagnostics` in the MCP server's
  `STALENESS: commits_behind=N` wording and keeps the retrieval layer's placeholder, while a
  bridged command's `--json` states it once on stderr and drops the placeholder — one binary,
  two freshness channels under `--json`, until WAVE-PLAN W8.5 moves `lineage` onto the bridge.
- **Retrieval tools report a clamp.** `TraverseGraph`, `SearchEntity`, `Path`, `BlastRadius`,
  `RankHotspots`, `Communities`, `ContextPack` and `SemanticSearch` still clamp an
  over-ceiling `depth`/`max_nodes`/`limit`/`token_budget`/`k`. Each now also emits a `CLAMPED:`
  diagnostic, for MCP callers too. No response envelope changed. `Lineage` is not covered yet,
  because TS-S2 is rewriting it (WAVE-PLAN W8.5).
- `wicked_estate_core::resolve_operand`: the name-or-id resolver `path` already used, now public.

### Changed (breaking)
- **`rank` / `hotspots` now run on the RetrievalTool bridge (#193).** They expose MCP
  `RankHotspots`: `--limit N` and `--seeds s1,s2` (names or SymbolIds, resolved like
  `traverse`'s operand) are honoured, and `--json` emits the tool's document. Before, all three
  were silently ignored. Changes a script may notice:
  - The default count is the tool's 20, not 25.
  - Kinds print in serde spelling (`function`, not `Function`).
  - A freshness line follows the listing.
  - The `wicked_estate.rank` span keeps its name, but its `symbol.count` attribute is
    replaced by `tool.name` and `diagnostics.count`, as on every bridged command.
  - Unknown flags, a positional argument, and unknown or ambiguous seeds now exit non-zero.
  - The ranking is computed live, so it now reflects `scip` ingests and injected cross-repo
    edges that the index-time `pagerank.top` cache missed. That costs latency: about 1 s
    instead of 0.06 s on a 10K-node debug build, with the same top 25 (W11.3 amended).
- **`wicked_estate::cross_graph_blast_radius` returns `FedBlastRadius`, not a tuple (#194).**
  The struct has `dependents` and `errors` (the old tuple's two members) plus a per-repo
  `confidence`. Replace `let (rows, errors) = …` with `fed.dependents` / `fed.errors`. The
  struct is `#[non_exhaustive]`. `cross_graph_search` is unchanged.

### Changed
- **CLI read paths now carry edge evidence (#194).** Both changes are additive; no existing key
  changed.
  - **`graph-view` edges.** Rows were `{src, tgt}`. They now also carry `kind`, `confidence`,
    `provenance` and `resolved_by`, with the same spelling and values as `path --json`. Rows
    are keyed by `(src, tgt, kind)`, so `calls` and `imports` edges between one pair are no
    longer merged into a single row with an arbitrary kind. On this repo's own index (17,184
    edges) no such pair exists, and row counts at `--limit` 80, 500 and 2000 were unchanged.
    Other languages were not measured.
  - **`blast-radius`.** `--json` gains `confidence: {min, avg, edge_count}`, the MCP
    `BlastRadius` shape. It is computed over the edges that admitted the returned rows: the
    source is a row and the target is a node the walk reached. Structural `contains`/`defines`
    edges are excluded, so a File row admitted only by containment adds no evidence. MCP
    `BlastRadius` averages over every edge it walked, `contains` included, so on the same graph
    its numbers can be higher. Text output gains an `evidence:` line.
  - **The 25K-char `--json` bound is measured, not assumed.** The envelope is serialized
    first, and the rows get the space that is left. The old fixed 200-char allowance broke on
    a long target name. The bound holds while the envelope itself fits; a `<name>` near 25K
    chars still overflows.
  - **`cross-graph`** prints one `evidence [<db>]:` line per repo. Each repo has its own
    resolution tiers, so the figures are never pooled across repos.

## [0.19.0] — 2026-10-03

Minor bump, not a patch. The Rust API change is additive, but published edge behaviour changes on
purpose. See **Changed (breaking)**.

### Changed (breaking)
- **Angular convention `flows_to` edges are now `Heuristic`/0.5, not `Parsed`/1.0 (#231).**
  `@Input()` and `route.snapshot.paramMap.get(…)` edges carry
  `resolved_by = "tree-sitter-convention"`. A caller that filters on
  `TraversalSpec.min_confidence > 0.5` or on `Provenance::Parsed` no longer sees them; lower
  the threshold to 0.5, or read `flow_evidence` (`convention`) to keep them. Other direct syntax
  flow stays `Parsed`/1.0.
- **`entrypoints`, `leaves`, `dead-code`, community detection and the other §3.3 surfaces no
  longer return synthetic value slots (#231).** A caller that counted or diffed those lists sees
  them shrink by exactly the slots. `clusters --package-bias <b>` with `b > 0` can partition
  real symbols differently, because slots no longer ring a directory's nodes together; default
  `clusters` (no bias) is unchanged.
- **The new flow types are `#[non_exhaustive]` (#231).** `FlowSemantics`, `FlowEvidence` and
  `FlowFact` in `wicked_estate_core::flow` are new in this release; outside the crate, `match`
  them with a wildcard arm and build a fact with `FlowFact::new`.

### Changed
- **`flows_to` says what it claims, and stops overstating it (TS-S1).** The relation tag, the
  default `Lineage` behaviour and the stored direction are unchanged. What changed is its
  metadata and two of its confidences.
  - **Classification is now two orthogonal, set-valued keys.** `flow_semantics` says what the
    edge claims — `value_preserving` (the producer's value becomes the consumer's, whole) vs.
    `may_influence` (it only contributes: `const c = a + b`). `flow_evidence` says how we know —
    `syntax`, `call_derived`, or `convention`. `scip` and `compiler` are reserved and emitted by
    nothing. Also added: `constructs`, `flow_rules` (stable ids like
    `typescript/convention/angular_input`), and `flow_support` — one bounded row per contributing
    fact with its own site, construct and confidence.
  - **Angular convention edges drop from `Parsed`/1.0 to `Heuristic`/0.5**, with
    `resolved_by = "tree-sitter-convention"`. `@Input()` and `route.snapshot.paramMap.get(…)` are
    shape matches: the AST proves the syntax, not that `Input` is `@angular/core`'s or that the
    receiver is an `ActivatedRoute`. No template wiring is claimed. Non-Angular direct syntax flow
    stays `Parsed`/1.0.
  - **Colliding facts no longer overwrite each other.** An edge is keyed `(source, target, kind)`
    and every store's upsert replaces the row at `confidence >= stored`. Block-scoped shadowing
    puts a may-influence and a value-preserving fact on one pair; measured on 0.17.0, one of the
    two silently vanished. They now merge through a deterministic, insertion-order-independent
    lattice, so a scalar `construct` is no longer the whole story — `constructs` is. The scalar
    stays readable as the set's lexicographic minimum.
  - **`Lineage{relation:"flows_to"}` returns a `flows` array** carrying each hop's classification,
    confidence, provenance, rule id and site (R7). Default lineage is untouched and gains no field.
    `dependencies` and `flows` share the one 25K-char R4 budget, and a row dropped from either
    array sets `truncated`. `flows` lists only hops whose two ends are both in the answer, and in
    this mode the `confidence` summary describes those hops; it used to count every edge the
    traversal touched, including the value slots' `File` `Contains` edges and, on SQLite, the
    hops leaving the depth frontier.
  - **Existing graphs keep the old classification until re-extracted.** A release-version bump
    re-extracts automatically; a same-version development binary needs
    `wicked-estate index <path> --force` once.

### Fixed
- **Synthetic value slots are contained to the surfaces that asked for them (TS-S1).** #207
  isolated symbol search, resolver candidates and `ContextPack` seeds; several other surfaces were
  still polluted. Measured on one 18-node TypeScript fixture holding 12 value slots: ranked
  symbols/`RankHotspots`/`important_symbols` 16 rows → 4, `entrypoints` 15 → 3, `leaves` 16 → 4,
  `dead-code` 14 → 2, `budget_context` 4 → 1 — in every case the removed rows were exactly the
  synthetic slots. Also filtered: the `ContextPack` body, `budget_context`'s supplementary FTS
  pass, `SemanticSearch` (before `k` is applied, so slots cannot fill the window),
  `graph-view --focus` by name (before its 5-seed cap), and community detection. The eligible
  symbols' PageRank scores and order are byte-identical, because value slots stay in the PageRank
  *input* graph and are filtered from its output. `export`, `stats`, exact-`SymbolId` lookup,
  `SearchEntity{include_values:true}` and `Lineage{relation:"flows_to"}` deliberately still show
  them; `BlastRadius`/`TraverseGraph` still reach them through `File`→value `Contains`, which
  needs an explicit contract decision rather than a visibility patch. Every consumer's decision is
  published as a matrix in `docs/ENGINE-CONTRACT.md` §3.3, behind one predicate
  (`wicked_estate_core::flow::is_structural_symbol`).

## [0.18.0] — 2026-10-02

Minor bump, not a patch: this release is breaking for Rust callers. See **Changed (breaking)**.

### Changed (breaking)
- **`Subgraph` gains two public fields, `node_cap_reached` and `depth_horizon_reached` (#190).**
  The struct is not `#[non_exhaustive]`, so a downstream struct literal or exhaustive pattern
  that compiled against 0.17.0 now fails (E0063 / E0027). Build it with `..Default::default()`,
  set the causes with `.with_caps(node_cap_reached, depth_horizon_reached)`, and match with `..`.
  `truncated` is now exactly `node_cap_reached || depth_horizon_reached`: it is also true when
  the depth horizon cut the walk, where it used to mean the node cap only.
- **`wicked_estate::blast_radius_by_name` returns `BlastRadius`, not `Vec<Node>` (#190).** The
  rows are in `.dependents`; `.truncated()`, `.node_cap_reached` and `.depth_horizon_reached`
  say whether they are a floor. `BlastRadius` is `#[non_exhaustive]`: outside the crate, build it
  from `BlastRadius::default()` and assign the fields.
- **SurrealStore (`--features surrealdb`) behaviour changes (#222).** `capabilities()` now reports
  `server_side_traversal: false` (the traversal is a client-side BFS), edge-history archival is
  opt-in through `set_history_enabled` (default off, as on MemStore and SqliteStore), and
  `find_symbols` honours `scope_prefix`.

### Added
- **A depth cut is reported instead of read as completeness (#190).** Every `traverse` backend
  (MemStore, SqliteStore, PostgresStore, SurrealStore, the overlay) now detects when the
  `max_depth` horizon declined to expand a node that has an unreached neighbour. New wire keys
  on `TraverseGraph`, `BlastRadius` and `Lineage`: `depth_horizon_reached`, `node_cap_reached`
  and `searched_depth`; `truncated` stays and folds both causes. The diagnostics name the cap
  that cut the result, and say so when `depth` is already at the tool's ceiling.
- **`wicked-estate blast-radius --depth N` (#190).** Default 12 (the previous fixed horizon, so
  existing invocations return the same rows); maximum 24, the MCP `BlastRadius` ceiling, and a
  larger value is refused with an error that names it. A cut is printed on the coverage line as
  `CUT AT depth=N`, and `--json` carries `depth_horizon_reached`, `node_cap_reached` and
  `searched_depth`. `cross-graph` reports a per-repo cut the same way.
- **SurrealStore compiles and passes the `GraphStore` conformance kit again, in a new
  `surrealdb backend` CI lane (#222).** It had not built since the surrealdb 3.2 bump, and its
  upserts had been silently writing nothing.
- **A path query — the route from A to B, not just that B is reachable (#192).** New CLI
  command `wicked-estate path <from> <to> [--max-depth N] [--json]` and new MCP tool `Path`,
  returning the ordered hops rather than a reachability set, so an agent can name the
  intermediate functions and read only those files. Each hop carries its edge kind,
  confidence, provenance and resolving tier, and both endpoints are denormalized (name,
  file, line) — no follow-up lookup per hop. `<from>` and `<to>` accept a symbol name or a
  `SymbolId`, the form `SearchEntity` and `TraverseGraph` already return. `--max-depth`
  accepts `1..=16`, defaults to 12, and clamps above 16; the MCP tool defaults to depth 8
  with a `max_nodes` budget, matching `BlastRadius`.

  Absence is reported honestly: an unresolvable input, a search cut off by its depth or node
  bound, and a genuinely empty result are three distinct outcomes that never look alike
  (R3). The two bound flags are the disjunction across candidate traversals, so a
  multi-match name whose other candidate was cut off never reports a proven absence.

  Implemented over one bounded `traverse` per resolved start symbol — no new `GraphRead`
  method, no store change, no per-node query.

  A bare name never resolves to one of #207's synthetic value-flow nodes (the 0.17.0 contract
  that they are not name-addressable); pass the exact `SymbolId` to route from or to one. The
  node-budget bound is read from `Subgraph::node_cap_reached`, so a depth cut is never reported
  as an exhausted node budget. New public API in `wicked-estate-core`: `path_between`,
  `PathResult` and `Unresolved` (both `#[non_exhaustive]`), `Subgraph::shortest_path`, and an
  `Ord` derive on `EdgeKind`; parallel edges tie-break in variant declaration order. The MCP
  server now lists 30 tools (12 estate).
- **`rules.recall` takes a `projects` argument (DES-decision-capture DC-S2).** A rule whose
  `targets.project` is P is returned only when `projects` contains P. If `projects` is omitted
  or empty, no project rule is returned, only global ones. A rule with no project applies
  everywhere, as before. Before this change, recall ignored `targets.project`, so an agent that
  named no project got every project's rules. wicked-core's `recall_rules` uses the same rule.
  One golden fixture, `crates/wicked-estate-retrieve/tests/fixtures/rules-project-parity.json`,
  is copied byte-identical from wicked-core and tested in both repos. A `projects` value that
  is not an array of strings (including an explicit `null`) gives an empty result with a diagnostic, never
  `isError`. The empty-result diagnostic also counts the project rules it withheld. Results
  within a severity are now ordered by `weight` (heavier first; a rule without one counts as
  1.0, compared as f32 like core) and then id. The tool is still read-only, `--readonly` serves the
  argument, and no write tool is added.

### Fixed
- **The BlastRadius depth flag describes the rows it returns (#222 review).** The horizon is
  probed on the all-edge-kinds walk, but BlastRadius returns the `code_dependents` projection,
  which drops import-transit Files. For a code-symbol start, the check now extends the walk from
  the frontier with one more bounded traversal (up to 32 further hops, the same node budget) and
  keeps the cut if that extension adds a row the projection would return, or was itself cut.
  Measured with the MCP tool on a 905-file TypeScript repo at depth 8: 460
  flags became 20; of the flags whose depth-24 answer is comparable, false alarms went from 426
  of 434 (98.2%) to 0 of 8; all 8 real cuts are still flagged; returned rows are identical for
  all 5,627 symbols, and no unflagged symbol gains rows at depth 24. New
  `Subgraph::refine_code_dependents_horizon`.
- **The MCP response cache no longer serves another server version's answers.** Persisted (L2)
  responses were keyed by tool and arguments and invalidated only by the next index, so an
  upgraded binary replayed the old binary's output, for example the pre-#190
  `truncated:false`. The key now carries the server version (`response_cache_key`).

## [0.17.0] — 2026-09-30

Minor bump, not a patch: `resolve::Resolution` is now `#[non_exhaustive]`, so a downstream that
constructed it with a struct literal or matched it with an exhaustive pattern must switch to
`Resolution::default()` plus field access (fields stay public). That pattern compiles against
0.16.7 and against this release, and future fields are additive.

### Added
- **TypeScript value lineage — `Lineage{relation:"flows_to"}` (#207).** An opt-in semantic
  relation that traces a value from producer to consumer: callable parameters, return values,
  fields, property reads, Angular `@Input()`s and route parameters become stable, span-free
  synthetic nodes joined by `flows_to` edges, and call sites bind a caller's argument to the
  callee's parameter by explicit slot when — and only when — the existing `Calls` resolver binds
  that exact site (an ambiguous call emits no flow). Omit `relation` and lineage behaves exactly
  as before. The new nodes are **not** name-addressable: they carry a `value_role` marker,
  never resolve as `Calls` targets, and are excluded from symbol search unless the caller passes
  `SearchEntity{include_values:true}` — measured on a 905-file TypeScript repo, the `Calls`
  relation, PageRank ordering and blast radius are identical to the previous release. Each value
  node gets one File→node `Contains` edge so the relation is reachable from real code.
  Coverage is `.ts` only today (#213); the known gaps are tracked in #208-#217.
- **`memory.erase` by `id` erases exactly one memory (studio#206).** `memory.erase` now takes
  exactly one of `id` or `scope_prefix`. With `id` it hard-deletes only that memory (graph,
  FTS, vector, sidecar and its xedges) and returns `deleted_count` 1, or 0 when no memory has
  that id. Both id forms are accepted: the one `memory.list` reports and the `SymbolId` form
  `memory.capture` and `memory.recall` report. Before this the only erase was by scope prefix,
  so deleting one row erased every memory that shared its scope. Passing both keys, or neither,
  is invalid params. Existing `scope_prefix` callers are unchanged. New `MemoryApi::erase_id`.

### Fixed
- **Indexing skips governed-run worktrees (crew#620).** Both index walks now skip
  `wicked-worktrees/` (the in-checkout run worktrees, `<repo>/wicked-worktrees/<run>/`), and the
  hidden-inclusive extra-rule walk also skips `.wicked/worktrees/`. A worktree holds a full repo
  copy plus the run's unreviewed output, so indexing it duplicated every symbol and served a
  cancelled run's changes back as the codebase. The two walks now share one skip list.
- **Clean under clippy 1.99 (`double_must_use`).** The `async-trait` floor is now `0.1.92`, whose
  generated methods no longer repeat the `#[must_use]` the returned boxed future already carries.
  Clippy 1.99 rejected the old output at `AsyncGraphStore` under `-D warnings`. No behaviour change.

## [0.16.7] — 2026-09-07

### Added
- **`EdgeKind::SatisfiedBy` for requirement→code traceability (#172).** A first-class
  edge from a requirement to the code that satisfies it. Direction: `source` =
  requirement (dependent), `target` = code (dependency), so `BlastRadius(code)`
  surfaces the requirements a change may break — the traceability query. Mirrors the
  `Governs` rule→code precedent; serializes snake_case as `"satisfied_by"` and
  round-trips through the store with no manual mapping. Consumed by wicked-core's
  requirements-graph keystone (requirement nodes wired to code instead of an orphan
  island).

## [0.16.6] — 2026-09-07

### Fixed
- **`proposal.submit` fail-fast now covers the policy steering-type (#168).** A
  capture worker also drifts on the policy `kind_type`: a bare `"policy"` (no
  `:type`) or an invented suffix (`policy:data-integrity`, `policy:safety`,
  `policy:consistency`) passed the generic shape check but had no steering_type to
  land against, so it failed only at approval (loud, but after the worker was
  gone). Require `policy:<type>` where `<type>` is one of the 7 steering types at
  submit — the worker retries with a valid one — and close the severity-bypass on
  bare `"policy"`. Completes the enum fail-fast (tier + severity + steering-type).

## [0.16.5] — 2026-09-07

### Fixed
- **`proposal.submit` fail-fast on the built-in kinds' key enums (#166).** A memory
  proposal's `tier` and a policy proposal's `severity` are now validated AT SUBMIT
  (present-but-invalid, string or not, ⇒ `-32602` naming the valid set), not only
  at approval. A capture worker (LLM) reliably drifts on the exact tokens — `tier`
  `"durable"`/`"long_term"`, `severity` `"warning"`/`"high"`/`"medium"` — and because
  submit was inert the bad value only failed later at approval, after the worker was
  gone, silently losing the learning. Failing at submit lets the worker see the error
  and retry with a valid value at capture time. Absent/null uses the downstream default.

## [0.16.4] — 2026-09-07

### Added
- **`memory.list` — the management browse (DES-MEM-FACETED-001).** A true list primitive:
  `MemoryApi::list(scope_prefix)` + the `memory.list` MCP tool return the COMPLETE in-scope
  memory set, each item carrying its `facets`, NOT relevance-ranked, token-budgeted, or
  facet-intent-filtered. This closes the gap that made the operator memory surface un-inventoried:
  `memory.recall` retrieves nothing for an empty query and excludes faceted memories under empty
  intent, so it can never list the store. `list` is a pure read (kept under `--readonly`,
  uncached); tool count 28 → 29 (7 memory tools). `recall` is unchanged — it stays the agent's
  intent-scoped slice; `list` is the operator's complete inventory.

## [0.16.3] — 2026-09-06

### Added
- **Faceted memory — Phase 1 (#160).** Memories carry `Facets` (structured, queryable
  dimensions) and recall admits them through `facet_admits`, so a recall can be scoped by facet
  in addition to scope/salience; intent recall lets a caller retrieve by the memory's intent
  dimension rather than raw text match. The facet + intent logic lives in the memory-core layer
  behind the existing `MemoryApi` trait — no store schema surgery, backward-compatible with
  facet-less memories written before this release.
- **MCP facets/intent wire (#161).** The memory MCP tools expose the faceted-recall surface over
  the wire: recall accepts facet filters and the intent dimension, mirroring the in-process
  `MemoryApi` contract so a consuming agent can scope recall by facet/intent without a code path
  distinct from the Rust caller.
- **Proposal-queue primitive (#162).** New `proposal.submit` / `proposal.list` /
  `proposal.approve` / `proposal.reject` tools — a durable queue for proposed changes that a
  human (or a governing caller) reviews and dispositions, so a write can be staged and gated
  rather than applied directly.

## [0.16.2] — 2026-09-05

### Added
- `wicked-estate-mcp --readonly` mode (DES-GROUNDING-001 §3.0 safety keystone, #158): read-only
  mode advertises + dispatches only the read/query tools and hard-rejects the 8 write/destructive
  tools (memory.capture/erase/learn/reflect, knowledge.ingest/write/relate/relate_code). Enables
  governed workers to be allow-listed onto the whole estate MCP for index grounding without
  exposing a write vector against the operator's stores.


## [0.16.1] — 2026-09-03

### Added
- **`SqliteStore::checkpoint_truncate()` + `WalCheckpointStats` (store).** A TRUNCATE WAL
  checkpoint that is a strict subset of `compact()` — no pruning, no `VACUUM` — cheap enough for
  the single-writer actor's idle tick. Two-phase (`PASSIVE` → `TRUNCATE`) with the busy handler
  disabled during the attempt, so a concurrent `open_readonly` holder (gate-hook subprocesses)
  makes it return `busy: true` and defer — it never blocks the writer thread and never disturbs a
  reader's snapshot. One-line forwarders on `MemoryEngine` and `KnowledgeEngine` (and a
  default-no-op `MemStore::checkpoint_truncate` returning the `-1` no-WAL sentinel stats on
  non-WAL backends such as Postgres), so all three estate WALs (`core`/graph, `mem`, `knowledge`) can be checkpointed by
  their owning engines.

### Changed
- **`PRAGMA wal_autocheckpoint=512` on `SqliteStore::open()`.** Halves SQLite's default
  1000-page threshold as the backstop against WAL starvation when passive auto-checkpoints keep
  landing while readers ride the WAL — observed in the field as `-wal` files outgrowing their
  databases (core.db 3.35MB vs 4.19MB WAL).

## [0.16.0] — 2026-09-02

### Fixed
- **Multi-file symbol contributions in the store (#152 / #153).** A symbol legitimately contributed
  by more than one file (a header prototype + its definition) no longer flaps `nodes.file`
  last-write-wins, no longer loses the surviving definition when one contributing file is removed
  (`remove_file` now deletes CONTRIBUTIONS and re-homes the node to its definition-preferred
  primary, generalizing the Import keep/re-home precedent), and the digest skip is harmless by
  construction afterward. New `node_files` contribution table on all three backends (shared
  contract suite; migration seeds one contribution per existing node on open, conflict-safe under
  concurrent opens); SQLite's FTS shadow is rebuilt on re-home. Zero SymbolId churn.
  **Upgrade note:** the per-repo `indexed_version` gate forces a full re-extract on each repo's
  first index under 0.16.0, which repopulates full multi-file provenance.

### Added
- **D6d: C++ free-function prototype emission (#140), landed under the recorded M4 identity decision — Option A, one logical symbol (ADR-002 third amendment, which carries the decision record and the measured S11 evidence).** Free-function prototypes at translation-unit / namespace scope (`int freestanding();` in a header) now emit nodes — header-heavy C/C++ codebases regain their declared API surface (S11, measured on the bench tree-sitter corpus: +222 prototype nodes, 192 of them the `ts_*` public C API; on that C-layout corpus they mint standalone declaration-primary nodes — the id-JOIN class the store fix protects is same-module pairs, per ADR-002's third amendment). **Zero id churn — no scheme bump:** a prototype mints the SAME SymbolId its definition already mints (module strips one extension), JOINING the existing node; the store's multi-file contribution table (#152) records per-file provenance, keeps the DEFINITION contribution as the node's primary location/kind, and re-homes the node when either file is removed — the F7 flap/delete/digest-skip triad that deferred D6d is dead. A header-only prototype with no definition mints the id alone as a declaration-primary node. Mechanics: per-parent anchored pattern set in `cpp.scm` (translation_unit / preproc_ifdef / preproc_if / declaration_list / template_declaration — pure `.scm` data, per `docs/recon/extraction-gaps.md` §D6(d); `.h` routes to cpp, so C headers ride it), with the adversarial-review guards: body-local prototypes and body-local most-vexing-parse object declarations sit under compound_statement and match nothing. New generic capture role `@code_<kind>.decl` — identical identity to `.def`, marks the record as a DECLARATION contribution (`is_declaration` metadata; D6b member prototypes now ride it too, making member proto/def primaries definition-preferred instead of lexicographic). Accepted residuals recorded in ADR-002 + `cpp.scm` (TU-scope most-vexing-parse, preproc-inside-body leak, un-braced `extern "C"`, pointer-returning prototypes) — and two named NOT-fixed: the overload disambiguator still collapses `f()`/`f(int)` into one id (`identity_disambiguator_is_none`, a scheme change), and the `.h`(ts-cpp)/`.c`(ts-c) cross-grammar seam does not unify a C header prototype with its `.c` definition (pinned in `crates/wicked-estate/tests/free_proto_emission.rs`). The three M4-gated pins are flipped/retired per their embedded instructions.

## [0.15.2] — 2026-09-01

### Fixed
- **Parked references back-fill when their target arrives** (#141 / #150). A reference to a
  not-yet-indexed target parked forever — incremental indexing silently under-built the graph vs a
  full re-index. A later (re-)extraction of the missing definition now re-resolves parked refs into
  real edges (`BACKFILL: re-resolved N` in the ingest log), idempotently (edge counts stable under
  re-touch; differential-equivalent to a fresh full index), honestly on ambiguity (a same-basename or
  near-name arrival re-resolves nothing — the row stays parked), and scope-safely on labelled runs
  (repo B defining repo A's awaited name never consumes A's parked row). The back-fill support
  contract runs on all three backends (Mem/Sqlite always; Postgres gated on `TEST_POSTGRES_URL`).

## [0.15.1] — 2026-08-29

### Added
- **`rules.recall` MCP tool (arch-R2/AW-4)** — faceted, severity-ordered recall of conformance `Rule` nodes (`PAT-*`/`POL-*`), the wire twin of wicked-governance's Rust-only `recall_rules`. Facets: `language`/`layer`/`framework` (wildcard — a rule without the facet applies to all values), `severity`/`rule_type` (exact), `scope` (subtree prefix, e.g. `wiki:architecture`), `limit` (default 100, max 500 — truncation is a loud diagnostic). Retired rules are withdrawn; foreign `Rule` nodes (rules-engine extractor output) are counted, never errored on; an empty result is a diagnostic, never `isError` (R1). Raises the unconditional estate tool floor 10 → 11 (24 tools with all domains). Response-cacheable (pure graph read).
- **`knowledge.recall {scope_prefix}` + `knowledge.coverage {scope_prefix}` (arch-R5/AW-8)** — optional subtree filter mirroring `memory.recall`'s wire contract exactly (omitted/`null` = no filtering, the previous behavior; `""` = root subtree = everything; a present non-string is `-32602`). The predicate is pushed into the FTS candidate query pre-`limit` (top-k isolation) and re-checked on every hydrated candidate (covers the vector lane). New knowledge writes stamp the canonical scope on `Node.scope`; nodes written before this release carry scope only in metadata and surface under a canonical-prefix scoped recall only via the vector lane (a trailing-colon kind-wildcard prefix such as `"wiki:"` skips the store pushdown, so FTS still sees them) — re-ingest for full scoped-FTS visibility. Scoping convention: wiki guidance ingests under `wiki:<area>` scopes with stable source URIs (`wiki://<page>#<anchor>` or repo-relative doc paths) and embeds the enforceable twin's `PAT-`/`POL-` id in chunk text.
- **ADR-012 (arch-R8/AW-11)** — the rule-authorship contract: git-tracked docs are the source of truth, promotion to an enforceable rule happens only via a human-merged doc PR + `wicked-core rules ingest`, and there is deliberately NO `rules.write` (or any rule-mutation) MCP tool. Conformance-tested against the actual advertised tool registry (`crates/wicked-estate-mcp/tests/rules_surface.rs`).
- **Plugin-manifest version guard (DT-14, #144)** — the Claude-plugin manifest (`plugins/wicked-estate/.claude-plugin/plugin.json`) had shipped `0.13.1` across the 0.14.x/0.15.0 releases because nothing bumped it and nothing checked it. New release guard `crates/wicked-estate/tests/plugin_manifest_version.rs` fails whenever the manifest version ≠ the workspace version — red on every `cargo test --workspace` and in the release workflow's guard step — and `.github/workflows/release.yml` now bumps the manifest alongside `Cargo.toml` and stages it into the release commit. `RELEASING.md` step 1b names both mechanisms. The marketplace listing (`.claude-plugin/marketplace.json`) carries the same plugin's version field, was missed by that fix, and had been stuck at `0.13.1` — re-synced to `0.15.1` here (not yet guard-covered; the guard checks `plugin.json` only).

### Changed
- **Rust API (breaking for 0.15.0 library consumers):** `KnowledgeApi::recall`/`KnowledgeEngine::recall` gain a `scope_prefix: Option<&str>` parameter; `KnowledgeApi::coverage` and `KnowledgeEngine::count`/`all_nodes` gain the same. MCP wire stays backward-compatible (the new params are optional). Under strict cargo 0.x semver a signature change calls for 0.16.0; this ships in 0.15.1 because the supported surface is the MCP wire — Rust consumers of the `wicked-estate-*` library crates pinning `^0.15` must update call sites on upgrade.

### Fixed
- **`RulesInventory` Rule-node blindness (arch-R2)** — the tool ignored individual `NodeKind::Rule` nodes while its description claimed "(RuleSet, Rule)". It now reports `rule_nodes: {total, in_rule_sets, ungrouped}`, emits a diagnostic pointing ungrouped rules at `rules.recall`, and its description matches what it returns.
- **Docs told the truth about 0.15.0 (#142, #144):** `docs/MIGRATION-0.15.md` documented symbol-id scheme 2 while 0.15.0 shipped scheme 3 (all four refs fixed; scheme 2 remains only as historical context, and the benchmarks re-baseline note is retitled to scheme 3). MCP onboarding (`docs/mcp-integration.md`, `plugins/wicked-estate/README.md`) claimed a single `cargo install wicked-estate` puts `wicked-estate-mcp` on PATH — corrected to `cargo install wicked-estate wicked-estate-mcp` (separate crates, one `[[bin]]` each). The migration runbook now states that the forced full re-extract PRESERVES injected/synthetic non-extractor nodes (delete paths are strictly file-keyed). `AGENTS.md`/`CLAUDE.md` agent anchors point at the real docs tree instead of a dead `./wiki` path. The product site scopes the team-runtime claim honestly (`wicked-estate-mcp` is SQLite-only today, fails loud under `team`) and gains a verified "What v0.15.0 ships" section.

## [0.15.0] — 2026-08-29

### Removed
- **`MethodResolutionSynthesizer` and the synthesizer precision monitor** (`measure_synth_precision`, `SynthPrecision`, `SYNTH_PRECISION_FLOOR`) from `wicked-estate-resolve`. The synthesizer's emit set was a strict subset of `ScopedNameResolver`'s Calls path at lower confidence (0.5 < 0.60), so it could never add an edge (0 synthetic edges across the studio/crew measurement corpora); it was never in any production resolver slice on any branch, and the precision monitor had no bench consumer despite WAVE-PLAN/ADR-007 claiming otherwise (see ADR-007's superseding note, 2026-08-28). `Provenance::Synthesizer` stays (overlay consumer). **Public-API removal: under cargo 0.x semver the next release must be `0.15.0`, not `0.14.7`.**
- **The edges-only `resolve_all` wrapper** from `wicked-estate-resolve` (#130). `resolve_all_with_coverage` is the single entry point — per-ref coverage accounting is not optional, and a second entry point that silently discarded it invited exactly the over-count #125 fixed. Second public-API removal confirming the 0.15.0 minor bump.

### Changed
- **Site (#121/#122/#124/#128):** scroll-snap no longer freezes the page and the platform band no longer overflows (#121); both band thresholds account for the fixed topbar (#122); the four strata sections fit the screen they snap to (#124); the released long tail is covered and the never-shipped "7 resolution tiers" copy is gone (#128).
- **Extraction gaps (review doc 04):** `.h` headers now route to the C++ grammar only (single owner in both the routing table and `languages.toml` — previously dual-listed under C); Swift gains `extends` capability; member prototypes, `attr_*` accessor methods and initializers are extracted as callable definitions; a def-name suffix channel strips call-site punctuation without touching the other name channels. Known cross-kind SymbolId collisions (Go const-vs-struct-field, C++ free-function-vs-member-method before scheme 2) are pinned as executable known-defect tests. Re-indexing affected repos adds behavior-bearing nodes.
- **Type-nested definition identity (symbol-id scheme 3, ADR-002 amendment — supersedes the unreleased scheme 2 in place; a released 0.14.x DB migrates 1→3 in one pass).** Definition SymbolIds now nest under their enclosing/owning types: `Repo.save` renders `…/Repo#save().` instead of `…/save().`. Previously every same-named definition in one module minted the SAME id and the store's `ON CONFLICT(symbol)` upsert collapsed them into one node — `this.save()` then "resolved" into the merged node at 0.65 (adversarial-review findings D03-1/D03-2/PER-7). Scheme 2 nested only under enclosing EMITTED definitions; scheme 3 adds two generic query-capture roles (`.anchor` non-emitting containment anchor, `.owner` spliced owner type name — pure `.scm` data, zero per-language Rust) so the following id classes ALSO churn from module-flat to type-nested: **Rust impl-block methods** (`impl Foo` and `impl Trait for Foo` both under `Foo#`), **Go receiver methods** (`func (r *T) M()` → `T#M().`), **Ruby singleton members** (`class << self` bodies and `def self.m` converge on `C#self#m().`, distinct from instance `def m`), **C++ out-of-line members** (`void Foo::reset()` → `Foo#reset().`, template qualifiers included), **TS/JS object-valued class fields** (the field is a Term def, so its literal members split module-flat instead of merging with the class's real methods), and **Python ORM fields** (real owner chain, no equal-range anchor truncation). Function-local and plain object-literal definitions deliberately stay module-flat (the chain truncates at any Method/Function/Term container); remaining residuals are fixture-pinned in ADR-002's "Accepted residuals", including the **live C++ cross-file hazard**: a header member prototype and its `.cpp` out-of-line definition now mint ONE id across TWO files, so `nodes.file` flaps last-write-wins, `remove_file` deletes by file, and the digest skip never re-extracts the survivor (`cpp_member_proto_def_cross_file_single_id_hazard`, pending the header/impl identity decision M4), and the **C++ namespace-qualifier cross-kind collision**: the qualifier grammar cannot separate class from namespace qualifiers, so a namespace-qualified free-function definition (`void ns::helper(int) {}`) mints the same id as an in-namespace `void helper() {}` definition with CONFLICTING kinds (Method vs Function) — the node's kind flaps last-write-wins (`cpp_namespace_qualified_free_fn_cross_kind_collision_known_defect`, folded into the same M4 decision). The cross-kind collisions pinned by the extraction-gaps entry above (Go const-vs-field, C++ free-function-vs-member) are flipped to distinctness regression guards by schemes 2/3. **Migration:** a previously-indexed repo is fully re-extracted on its next `index` (per-repo-label `id_scheme` meta key; loud stderr line; `--force` equivalent). The gate fires PER REPO LABEL and the warning is CLI-only — a multi-repo DB holds mixed schemes until every label re-indexes, and the MCP server surfaces nothing, so verify via the CLI or the per-label `id_scheme` keys. The key is written only after the re-extraction completes, so an interrupted migration re-fires the gate. On collision-heavy files, Calls edges drop and unresolved counts rise — the removed edges are the 0.65 false-precision merges, now honestly parked. NOT carried over: annotations on churned ids (orphaned), overlay/memory xedges (epoch-dropped — **re-inject overlay xedges / re-run the bus and command injection pipelines**, which typically land on handler METHODS, exactly the Rust-impl/Go-receiver classes scheme 3 churns), embeddings (re-run `--embeddings`), agent-held `--symbol` ids from `resolve --json` (stale), and SCIP edges — re-run `wicked-estate scip <root>` after the migration. Do not run pre-scheme binaries of the same version against a migrated DB (re-index `--force` if one did). **First index of each repo under 0.15.0 forces full re-extraction via the per-repo `indexed_version` gate; the `id_scheme` gate is the crash-idempotent same-version backstop — see the migration runbook: [`docs/MIGRATION-0.15.md`](docs/MIGRATION-0.15.md) and ADR-002 §Migration.**
- **Resolver precision (engine defect #2):** `NameResolver` no longer binds a ref to ANY unique same-name node — `Import` nodes are rejected as targets for every ref kind, `Calls` refs reject a kind deny-list (Interface/Trait/TypeAlias/Enum/Field/Parameter/File/Namespace + rules-engine kinds), and a cross-language-family guard (family table = `languages.toml` `family` field: typescript/tsx/javascript/svelte/vue = one `javascript` family) blocks e.g. python→typescript Calls edges. `ScopedNameResolver`/`ImportMapResolver` adopt the Import exclusion + family guard. `dir_of` returns `""` for root-level files, so two root files rank same-dir (0.62) and root-level `./x` import-map refs bind. `RulesBridgeResolver` is now wired into the `index` slice (`rules-engine:*` InvokedBy edges are produced under `index`; previously never). **Existing DBs keep stale edges until a full re-extract:** `index` only re-resolves changed files; the fix takes effect on the next `CARGO_PKG_VERSION` bump (which forces full re-extract) or a manual `wicked-estate index --force`.

### Added
- **Relative JS/TS import binding (`RelativeImportResolver`).** Quoted relative specifiers (`./x`, `../y`) in JS/TS/TSX now bind to their target File node as `Imports` edges (`resolved_by = relative-import`, ImportMap tier with a per-edge 0.9 override; exact joined-path match, root-guarded, ambiguity parks). Direct importers of DELETED files are re-extracted in the same `index` run so their refs re-park instead of silently losing edges; blast-radius gains a contains-aware File transit rule and `ranked_symbols` filters `File`/`Import` nodes. See `docs/ENGINE-CONTRACT.md` §3.1.

### Fixed
- **Shared `Import` nodes no longer dangle when their owning file is deleted — target-aware `remove_file` (#132).** `remove_file` deleted every node owned by the file, including a `NodeKind::Import` node that OTHER files' edges still referenced — those edges dangled until the next full re-index. The store seam is now target-aware: an Import node with surviving inbound edges (one survivor predicate, computed once per call) is kept and re-homed instead of deleted. The `GraphStore` conformance kit gained the shared-import battery (incl. history + FTS-row and batch-delete variants) and every store impl passes it.
- **Code call sites no longer bind to JSON data keys — data-language family rows (#133).** `json` had no `languages.toml` row, so the cross-language-family guard could not see it and `NameResolver` bound e.g. every zod `.optional()` call to a JSON key named `optional` (402 such Calls edges on the closure corpus). `json` and the IaC logical languages now carry their own manifest rows with own-name families — the guard closes the class as data, zero resolver code. Same PR: `unresolved_refs` rows gain `start_byte`/`end_byte` columns (explicit ALTERs on sqlite + postgres) so a parked site is byte-exact, not line-only. The manifest count lands at 114 languages.
- **'Unresolved' was over-counted — repeat sites of a resolved relationship were persisted as unresolved.** Edges dedup to one row per `(source, target, kind)`, but persistence marked every ref whose exact location was not on a surviving edge as unresolved: the 2nd..Nth call from one function to one target, and repeat imports of one module, were all written to `unresolved_refs` (wicked-studio: 6,317 of 38,536 unresolved Calls rows were this artifact; `blast-radius apiFetch` reported "49 unresolved call(s)" for a fully resolved relationship — now 0). The definition now lives in one place (`docs/ENGINE-CONTRACT.md` §2.1: a reference is unresolved iff no resolver emitted an edge attributed to it — same `(location, kind)` — per site) and is computed once, in `resolve_all_with_coverage`, for persistence, the telemetry counter (which under-counted and now rises), blast-radius coverage, and `stats` (which now prints `unresolved=N`). Genuinely unbound references keep every per-site row. Existing graphs are fully rebuilt on the next `index` under the new version; a same-version binary (dev builds) must `wicked-estate index <path> --force` once — an ordinary incremental re-index only rewrites changed files and would silently mix the two definitions.

## [0.14.6] — 2026-08-25

### Added
- **Many repos in ONE graph — `wicked-estate index <path> --db <f> --repo <name>`** (alias `--as`). A labelled run namespaces every path it stores as `<name>/…`, which is what makes `files.path`, `nodes.file` and the path-embedded SymbolIds unique per repo; it scopes the delete-sweep and the resolver's candidate set to that repo, and records provenance under `repo:<name>:commit|branch|remote|dirty` instead of the singular `repo_*` keys (which no longer clobber). `stats` reports every repo with its own file count and git state. No schema migration. Omit `--repo` and behaviour is unchanged — proved by `tests/multi_repo.rs::unlabelled_indexing_is_unchanged`. **Co-location, not linkage: edges do not resolve across repos.** `wicked-estate scip` takes the same `--repo` (SCIP documents are repo-relative; against a multi-repo graph an un-scoped ingest correlated nothing and reported `0 precise edges` — it now refuses).

### Fixed
- **Silent destruction of the first repo when two were indexed into one `--db`.** `files.path` is a relative path and SymbolIds embed it, so a second repo sharing `src/index.ts` overwrote the first's rows and the delete-sweep removed the rest — no error, no warning, `query alpha` → 0 matches. Indexing now REFUSES, before writing anything, any run that would overwrite another repo's content: an un-labelled second repo, an un-labelled index into a labelled graph, a `--repo` label already bound to a different repo, or the same repo under a second label. Every refusal names the conflict and the fix. Repo identity is the git `origin` remote **plus the indexed root's position inside the work tree** (so a moved or re-cloned checkout is one repo, while two packages of one monorepo — one `origin`, both with `src/index.ts` — are two and each needs its own label), and the canonical root path outside git.

## [0.14.5] — 2026-08-12

### Added
- **`WICKED_RUNTIME` profile seam (foundation team profile):** one switch flips the foundation between `local` (zero-infra SQLite, the default) and `team` (self-hosted shared Postgres via `WICKED_STORE_URL`). New `resolve_store_spec`/`resolve_store_spec_from` in wicked-estate-store (priority: explicit `--db` > team profile > `WICKED_ESTATE_DB` > default; unknown profiles and team-without-postgres-URL fail loud). Wired into the `wicked-estate` CLI (new opt-in `postgres` feature builds the factory arm in) and `wicked-estate-mcp` (which fails loud under team — its async graph path and memory/knowledge stores are SQLite-only today; named follow-up). `deploy/docker-compose.team.yml` + `docs/team-runtime.md` document bring-up and the honest coverage matrix. Functional gate: `tests/team_runtime.rs` runs profile resolution → factory → full GraphStore conformance against a real Postgres in the CI postgres job.

### Fixed
- **PostgresStore torn read (locked decision #8):** `begin_batch`/`commit_batch` now map to ONE real transaction at `READ COMMITTED` — previously they were no-ops (`transactional_batch: false` under `shared_writers: true`), so a concurrent reader could observe a partially-written graph batch. All statements issued while a batch is open (reads included) ride the batch transaction, preserving read-your-own-writes for the resolver's mid-batch `SymbolIndex` lookups. `StoreCapabilities.transactional_batch` is now `true`. New deterministic two-connection concurrency test (`postgres_batch_commits_atomically_no_torn_reads`) proves a mid-batch reader sees old-or-new, never partial.
- Postgres conformance cleanup now also drops `symbol_gen`, so re-runs against the same database no longer inherit sticky `had_node` markers that skew epoch assertions.

## [0.14.2] — 2026-07-30

### Added
- `blast-radius --json` — machine-readable impact: target, dependents (id/name/kind/file/1-based line), and the honesty contract's unresolved-call count. JSON mode suppresses staleness/version notices so stdout is exactly one document.
- `graph-view --focus <symbol>` — seed the connected slice at a named symbol (exact-name match, up to the display limit); `--focus` without a value errors instead of silently no-oping.

## [0.14.1] — 2026-07-29

### Fixed
- `graph-view` returns a CONNECTED slice: seed with the top-ranked core, expand breadth-first along Calls/Imports edges (same filters, one 6-expansion budget per frontier node), backfill from the ranking — a plain top-N-by-PageRank slice rendered as scattered islands (observed: 51 nodes / 23 edges; now 50 / 63). `--limit 0` returns an empty slice instead of panicking.

## [0.14.0] — 2026-07-27

### Added
- `graph-view` CLI subcommand — symbol-level code graph rendered via the estate service
- SLC-001 store connection-lifecycle integration test (WAL mode + clean drop), hardened through three review rounds

### Changed
- DoD criteria checked off against existing evidence artifacts (docs); site astro 6 → 7

## [0.13.0] — 2026-07-06

### Added
- Unified MCP server: single binary exposes 23 tools across estate, memory, and knowledge domains
- Absorbs wicked-memory (6 tools: memory.capture/recall/reflect/erase/learn/coverage)
- Absorbs wicked-knowledge (7 tools: knowledge.ingest/write/relate/recall/coverage/relate_code/recall_about_code)
- Absorbs wicked-overlay (XedgeStore cross-engine search layer)
- wicked-estate-memory-core crate: MemoryApi trait, CaptureRequest, RecallQuery types
- wicked-estate-memory-api shim crate for clean re-exports
- SC-009 integration test: all 4 v0.12.x fixture DBs open in unified server
- Schema conformance tests (CONF-*) against frozen v0.12.x golden schemas
- ENV-001..006 subprocess environment variable tests
- 6 skill bundle resources accessible via MCP resources/list
- expedition prompt via MCP prompts/get

### Changed
- Workspace version: 0.12.0 → 0.13.0
- MCP server tool count: 10 estate tools + 6 memory + 7 knowledge = 23 total
- Default DB path: `.wicked-estate/graph.db` (relative to CWD)

### Deprecated
- wicked-memory: absorbed into wicked-estate; repository will be archived
- wicked-knowledge: absorbed into wicked-estate; repository will be archived
- wicked-overlay: absorbed into wicked-estate; repository will be archived

## [0.12.0] — 2025-12-01

Initial public release with 10 estate tools via MCP.
