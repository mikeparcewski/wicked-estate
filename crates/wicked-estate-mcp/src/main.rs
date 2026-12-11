//! `wicked-estate-mcp` — MCP stdio server binary (Wave 2.5).
//!
//! Reads newline-delimited JSON-RPC 2.0 from stdin, writes responses to stdout.
//! One response per request; notifications (no `id` field) produce no output.
//!
//! # Usage
//!
//! ```sh
//! wicked-estate-mcp --db /path/to/graph.db
//! wicked-estate-mcp                       # defaults to .wicked-estate/graph.db
//! wicked-estate-mcp --db graph.db --readonly  # read/query tools only; writes omitted + refused
//! WICKED_ESTATE_DB=:memory: wicked-estate-mcp
//! ```

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::io::Write;
use tokio::io::AsyncBufReadExt;
use wicked_estate_extract::doc_convert::{self, BudgetAlloc};
use wicked_estate_knowledge::{KnowledgeApi, KnowledgeEngine};
use wicked_estate_mcp::{DomainHandles, McpContext, ServerStatus, handle_request_unified_status};
use wicked_estate_memory::MemoryEngine;
use wicked_estate_memory_core::MemoryApi;
use wicked_estate_overlay::{XedgeStore, XedgeWrite};
use wicked_estate_retrieve::Embedder as _;
use wicked_estate_store::{GraphStoreMutExt, SqliteStore, StoreBackend};

#[global_allocator]
static ALLOC: BudgetAlloc = BudgetAlloc::new();

// ─────────────────────────────────────────────────────────────────────────────
// CLI / env resolution
// ─────────────────────────────────────────────────────────────────────────────

const DEFAULT_DB: &str = ".wicked-estate/graph.db";

/// The graph spec, plus the warning to report when a local `--db` or `WICKED_ESTATE_DB` outranks
/// the team store `WICKED_STORE_URL` (wicked-estate#725).
fn resolve_db_path() -> Result<(String, Option<String>)> {
    // Priority: --db <path> > WICKED_ESTATE_DB > the team store (WICKED_STORE_URL naming
    // Postgres) > default — the shared selection seam the CLI uses too
    // (wicked_estate_store::resolve_store_spec, see docs/team-runtime.md).
    let mut explicit: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--db" {
            if let Some(path) = args.next() {
                explicit = Some(path);
            }
        }
    }
    let wicked_estate_store::ResolvedStore { spec, warning } =
        wicked_estate_store::resolve_store_spec(explicit.as_deref(), DEFAULT_DB)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    // A Postgres graph spec (`postgres://…?schema=<name>`, from --db, WICKED_ESTATE_DB or the
    // team store WICKED_STORE_URL) is served like a local graph: every graph handle opens through
    // the store factory (`open_graph`), and a spec that cannot open refuses the graph tools with
    // its reason. The memory, knowledge and xedge stores stay local SQLite files until their
    // Postgres homes land (docs/team-runtime.md).
    if let Some(w) = &warning {
        eprintln!("[wicked-estate] WARNING: {w}");
    }
    Ok((spec, warning))
}

/// Detect the `--readonly` CLI flag (DES-GROUNDING-001 §3.0 safety keystone).
///
/// When set, the MCP server advertises and dispatches ONLY read/query tools; the write/destructive
/// domain tools are omitted from `tools/list` and hard-rejected in `tools/call`. This is what makes
/// allow-listing the whole estate MCP for a governed worker safe — the server itself refuses to
/// mutate the operator's memory/knowledge stores. Mirrors the plain `std::env::args()` scan
/// `resolve_db_path` uses for `--db`.
fn resolve_read_only() -> bool {
    std::env::args().skip(1).any(|arg| arg == "--readonly")
}

/// crew#931: a `--readonly` server never creates a file.
///
/// Opening a SQLite store creates it when it is missing, so a read-only server pointed at a
/// directory that holds no stores (a governed worker's shim call with `WICKED_HOME` aimed at a
/// daemon state home, or the relative default graph in a worktree) used to leave empty
/// `memory.db` / `memory.db.memext` / `knowledge.db` / `xedge.db` (and the graph) behind it. In a
/// crew state home those files are unregistered entries, and the state-home fence then refused
/// every later worker launch. A read-only caller cannot write, so a store that does not exist yet
/// has nothing to serve: it is opened as an empty in-memory store, and the disk is left untouched.
/// Write mode is unchanged (it still creates its stores), and only a plain filesystem path is
/// judged: a `scheme:` spec is left to the opener exactly as before.
///
/// Only a store CONFIRMED absent is served empty: one whose existence cannot be checked (a parent
/// directory the server may not search) is opened as named, and its opener's failure is reported,
/// never an empty store that answers "nothing found" (wicked-estate#491).
fn read_only_store(spec: String, read_only: bool, store: &str) -> String {
    if !read_only
        || spec == ":memory:"
        || is_scheme_spec(&spec)
        || !matches!(std::path::Path::new(&spec).try_exists(), Ok(false))
    {
        return spec;
    }
    eprintln!(
        "[wicked-estate] read-only: no {store} store at '{}'; serving it empty in memory \
         (a read-only server creates no file)",
        wicked_estate_store::display_spec(&spec)
    );
    ":memory:".to_string()
}

/// A write-mode server creates the directory a store lives in before it opens the store.
///
/// SQLite creates a missing database FILE but not its directory, so on a fresh home (no
/// `~/.wicked` yet) every domain store failed with "unable to open database file", and the
/// server came up serving the 12 graph tools with no memory or knowledge tools at all (e2e
/// MAJOR-1, estate#375). A directory this creates is private to the user (0700 on unix): it holds
/// the user's memories. An existing directory is left exactly as it is. Read-only mode never
/// reaches here (crew#931: it creates nothing), and `:memory:` or a `scheme:` spec names no
/// directory. An error is returned for the caller to report; the open that follows then fails
/// with the real cause.
fn ensure_store_dir(spec: &str) -> std::io::Result<()> {
    if spec == ":memory:" || is_scheme_spec(spec) {
        return Ok(());
    }
    let Some(parent) = std::path::Path::new(spec).parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || parent.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)
}

/// Open the graph `spec` through the store factory: [`wicked_estate_store::open_store_readonly`] for
/// a `--readonly` server, [`wicked_estate_store::open_store_ext`] otherwise. `Err` is the reason
/// every graph tool is refused with; the caller never answers from an empty stand-in in its place
/// (wicked-estate#491: an empty answer reads as "no such code").
///
/// wicked-crew#1497: a `--readonly` server opens every graph read-only and never writes one. A
/// SQLite graph it cannot serve that way (its schema is older than this build's, or it cannot be
/// opened read-only: a hot journal, a WAL graph whose `-shm` cannot be created) is refused with the
/// reason; whoever owns the graph migrates it on its next write. A Postgres graph is opened with
/// no DDL and no write, and a schema that holds no store is refused, never created.
///
/// A Postgres graph that holds text written before secret redaction (#405) is refused too:
/// unlike SQLite, its reads do not withhold that text, so serving it could disclose a secret.
fn open_graph(
    spec: &str,
    read_only: bool,
) -> std::result::Result<Box<dyn GraphStoreMutExt>, String> {
    // SQLite opens a `file:` URI itself, so the writer opens would reach the graph (codex r2 #5).
    if read_only && spec.starts_with("file:") {
        return Err(format!(
            "a read-only server does not open a `file:` URI graph ('{}'); pass its path. \
             Nothing was opened",
            wicked_estate_store::display_spec(spec)
        ));
    }
    let opened = if read_only {
        wicked_estate_store::open_store_readonly(spec)
    } else {
        wicked_estate_store::open_store_ext(spec)
    };
    let store = opened.map_err(|e| {
        let shown = wicked_estate_store::display_spec(spec);
        let err = wicked_estate_store::scrub_spec(&e.to_string(), spec);
        if read_only {
            format!(
                "the graph at '{shown}' is not served read-only ({err}). If its schema is older, \
                 a writer must re-index or migrate it (its owner does on its next write). Nothing \
                 was written"
            )
        } else {
            format!(
                "the graph at '{shown}' could not be opened ({err}). Nothing is answered from \
                 it until it opens"
            )
        }
    })?;
    if matches!(StoreBackend::parse(spec), StoreBackend::Postgres { .. })
        && store.redaction_pending()
    {
        return Err(format!(
            "the Postgres graph at '{}' holds text written before secret redaction (#405), and a \
             Postgres graph cannot withhold it on read. Re-index the repo into a new schema; \
             nothing is answered from this one",
            wicked_estate_store::display_spec(spec)
        ));
    }
    Ok(store)
}

/// Open the memory engine on `spec` (B3). A `postgres://…?schema=` spec opens the Postgres-backed
/// engine: no local file and no `.memext` sidecar (B1), and for a `--readonly` server a read-only
/// open that runs no DDL, writes nothing and refuses a schema that is missing or not at this
/// build's DDL (B5). Any other spec opens the local SQLite engine as before.
fn open_memory(spec: &str, read_only: bool) -> anyhow::Result<MemoryEngine> {
    match domain_store(spec, read_only) {
        Some(store) => Ok(MemoryEngine::with_backend(store?, ":memory:")?),
        None => Ok(MemoryEngine::open(spec)?),
    }
}

/// The Postgres store a domain spec names: `None` when `spec` is not a `postgres://` spec (the
/// caller opens its local store), else the store in the spec's `?schema=`, opened read-only
/// (no DDL, no write, A5) for a `--readonly` server. The one spec-to-Postgres path for the
/// domain stores; a build without the `postgres` feature refuses the spec, never opening it as a
/// SQLite path.
fn domain_store(
    spec: &str,
    read_only: bool,
) -> Option<anyhow::Result<Box<dyn wicked_estate_store::DomainStore>>> {
    let wicked_estate_store::StoreBackend::Postgres { url } =
        wicked_estate_store::StoreBackend::parse(spec)
    else {
        return None;
    };
    Some(postgres_domain_store(&url, read_only))
}

#[cfg(feature = "postgres")]
fn postgres_domain_store(
    url: &str,
    read_only: bool,
) -> anyhow::Result<Box<dyn wicked_estate_store::DomainStore>> {
    use wicked_estate_store::PostgresStore;
    let (url, schema) = wicked_estate_store::split_pg_spec(url)?;
    let store = if read_only {
        PostgresStore::open_readonly(&url, &schema)?
    } else {
        PostgresStore::open(&url, &schema)?
    };
    Ok(Box::new(store))
}

#[cfg(not(feature = "postgres"))]
fn postgres_domain_store(
    _url: &str,
    _read_only: bool,
) -> anyhow::Result<Box<dyn wicked_estate_store::DomainStore>> {
    anyhow::bail!(
        "a postgres:// store needs a wicked-estate-mcp built with the `postgres` feature (the \
         release binaries are)"
    )
}

/// The cross-edge store `spec` names (C7): a `postgres://…?schema=` spec opens the Postgres
/// overlay, read-only (no DDL; every write refused) for a `--readonly` server; any other spec the
/// local SQLite file, as before. A build without the `postgres` feature refuses a Postgres spec,
/// never opening it as a SQLite path (the domain stores' rule, `domain_store`).
fn open_xedge(spec: &str, read_only: bool) -> anyhow::Result<std::sync::Arc<dyn XedgeWrite>> {
    let wicked_estate_store::StoreBackend::Postgres { url } =
        wicked_estate_store::StoreBackend::parse(spec)
    else {
        return Ok(std::sync::Arc::new(XedgeStore::open(spec)?));
    };
    postgres_xedge(&url, read_only)
}

#[cfg(feature = "postgres")]
fn postgres_xedge(url: &str, read_only: bool) -> anyhow::Result<std::sync::Arc<dyn XedgeWrite>> {
    use wicked_estate_overlay::PgXedgeStore;
    let (url, schema) = wicked_estate_store::split_pg_spec(url)?;
    Ok(std::sync::Arc::new(if read_only {
        PgXedgeStore::open_readonly(&url, &schema)?
    } else {
        PgXedgeStore::open(&url, &schema)?
    }))
}

#[cfg(not(feature = "postgres"))]
fn postgres_xedge(_url: &str, _read_only: bool) -> anyhow::Result<std::sync::Arc<dyn XedgeWrite>> {
    anyhow::bail!(
        "a postgres:// store needs a wicked-estate-mcp built with the `postgres` feature (the \
         release binaries are)"
    )
}

/// `scheme:` = two or more scheme chars before the colon (`sqlite:`, `postgres://`), so a
/// Windows drive letter (`C:\…`) is still a path.
fn is_scheme_spec(spec: &str) -> bool {
    spec.split_once(':').is_some_and(|(head, _)| {
        head.len() > 1
            && head
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    })
}

fn wicked_home() -> String {
    std::env::var("WICKED_HOME").unwrap_or_else(|_| {
        std::env::var("HOME")
            .map(|h| format!("{h}/.wicked"))
            .unwrap_or_else(|_| ".wicked".to_string())
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Async stdio loop
// ─────────────────────────────────────────────────────────────────────────────

// ─────────────────────────────────────────────────────────────────────────────
// Telemetry helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Emit a cache-hit/miss counter metric as a fire-and-forget background task so that
/// the blocking `reqwest` HTTP call in `OtlpSink::export_metrics` never stalls a Tokio
/// worker thread in the MCP request loop.
fn emit_cache_counter(
    sink: std::sync::Arc<dyn wicked_estate_core::TelemetrySink>,
    resource: wicked_estate_core::observability::Resource,
    scope: wicked_estate_core::observability::InstrumentationScope,
    level: &str,
    hit: bool,
) {
    use wicked_estate_core::observability::*;
    let name = if hit {
        "wicked_estate.mcp.cache.hits"
    } else {
        "wicked_estate.mcp.cache.misses"
    };
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let metric = Metric {
        name: name.to_string(),
        description: String::new(),
        unit: "1".to_string(),
        data: MetricData::Sum {
            data_points: vec![NumberDataPoint {
                attributes: vec![KeyValue::str("cache.level", level)],
                start_time_unix_nano: t,
                time_unix_nano: t,
                value: MetricValue::I64(1),
            }],
            temporality: AggregationTemporality::Delta,
            is_monotonic: true,
        },
    };
    tokio::spawn(async move {
        tokio::task::spawn_blocking(move || {
            if let Err(e) = sink.export_metrics(&resource, &scope, &[metric]) {
                eprintln!("telemetry: {e}");
            }
        })
        .await
        .ok();
    });
}

/// Emit a per-tool latency histogram metric as a fire-and-forget background task so that
/// the blocking `reqwest` HTTP call in `OtlpSink::export_metrics` never stalls a Tokio
/// worker thread in the MCP request loop.
fn emit_tool_duration(
    sink: std::sync::Arc<dyn wicked_estate_core::TelemetrySink>,
    resource: wicked_estate_core::observability::Resource,
    scope: wicked_estate_core::observability::InstrumentationScope,
    tool_name: &str,
    duration_ms: f64,
) {
    use wicked_estate_core::observability::*;
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let metric = Metric {
        name: "wicked_estate.mcp.tool.duration_ms".to_string(),
        description: "Per-tool invocation latency".to_string(),
        unit: "ms".to_string(),
        data: MetricData::Histogram {
            data_points: vec![HistogramDataPoint {
                attributes: vec![KeyValue::str("tool.name", tool_name)],
                start_time_unix_nano: t,
                time_unix_nano: t,
                count: 1,
                sum: duration_ms,
                bucket_counts: vec![1],
                explicit_bounds: vec![],
            }],
            temporality: AggregationTemporality::Delta,
        },
    };
    tokio::spawn(async move {
        tokio::task::spawn_blocking(move || {
            if let Err(e) = sink.export_metrics(&resource, &scope, &[metric]) {
                eprintln!("telemetry: {e}");
            }
        })
        .await
        .ok();
    });
}

fn main() -> Result<()> {
    if let Some(code) = doc_convert::run_child_if_requested(&ALLOC) {
        std::process::exit(code);
    }
    doc_convert::isolate_conversions();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> Result<()> {
    // DES-GROUNDING-001 §3.0: read-only mode — advertise + dispatch only read/query tools.
    let read_only = resolve_read_only();
    let (db_path, store_warning) = resolve_db_path()?;
    let db_path = read_only_store(db_path, read_only, "graph");
    // The collision guard checks the configured graph, refused or not (codex r2 #6).
    let graph_spec = db_path.clone();

    // 2. The graph: ONE handle, opened through the store factory, serves the dispatch, the L2
    // response cache and the embedder metadata. A graph that does not open is never replaced by
    // an empty store that answers "nothing found" (wicked-estate#491): the server serves an empty
    // stand-in that every graph tool refuses to answer from (`ServerStatus::graph_unavailable`).
    let (mut sync_store, graph_refused) = match open_graph(&db_path, read_only) {
        Ok(store) => (store, None),
        Err(reason) => {
            eprintln!("[wicked-estate] graph unavailable: {reason}");
            (
                Box::new(wicked_estate_store::MemStore::new()) as Box<dyn GraphStoreMutExt>,
                Some(reason),
            )
        }
    };
    // The graph's file when it is a SQLite graph on disk: the mtime watch and the vector store
    // read it. `None` for `:memory:`, a refused graph and a server-side store.
    let graph_in_memory = matches!(
        StoreBackend::parse(&db_path),
        StoreBackend::Sqlite { ref path } if path == ":memory:"
    );
    let graph_file: Option<String> = match StoreBackend::parse(&db_path) {
        StoreBackend::Sqlite { path } if graph_refused.is_none() && path != ":memory:" => {
            Some(path)
        }
        _ => None,
    };

    let otel_sink = wicked_estate_observe::init_sink_from_env();
    let otel_resource = wicked_estate_core::observability::Resource::service(
        "wicked_estate_mcp",
        env!("CARGO_PKG_VERSION"),
    );
    let otel_scope = wicked_estate_core::observability::InstrumentationScope::versioned(
        "wicked_estate_mcp",
        env!("CARGO_PKG_VERSION"),
    );

    // (#351) Freshness is measured per call, after the response cache, by one probe that owns
    // its own store handle (the dispatch path holds only `&dyn GraphRead`), opened the way the
    // graph was. Best-effort: a probe with no readable graph states "unknown".
    let freshness_store = if graph_refused.is_some() || graph_in_memory {
        None
    } else {
        match open_graph(&db_path, read_only) {
            Ok(store) => Some(store),
            Err(reason) => {
                eprintln!("[wicked-estate] WARN: freshness is unknown: {reason}");
                None
            }
        }
    };
    let mut freshness = wicked_estate::freshness::FreshnessProbe::with_store(
        graph_file.as_deref().unwrap_or(&db_path),
        freshness_store,
    );

    // Dim-guard (DoD-A6a): read the store's recorded embedder identity + dim, and compute the
    // runtime embedder's. SemanticSearch is advertised/dispatched only when they match.
    let (embedder_meta_id, embedder_meta_dim) = if graph_refused.is_none() {
        (
            sync_store.meta_get_key("embedder_id"),
            sync_store
                .meta_get_key("embedder_dim")
                .and_then(|d| d.parse().ok()),
        )
    } else {
        (None, None)
    };

    // Build the LIVE SemanticSearch once (it owns a DB connection behind a Mutex — not cloneable,
    // not cheap to rebuild). Shared across requests via Arc. A second SqliteStore handle backs the
    // `nearest` vector lookups; the same DB is passed to invoke as &dyn GraphRead for node lookup.
    // `default_embedder()` is the tiered FastEmbed→model2vec→hash selector — its id/dim are the
    // runtime side of the guard.
    let runtime_embedder = wicked_estate::default_embedder();
    let embedder_runtime_id = Some(runtime_embedder.id().to_string());
    let embedder_runtime_dim = Some(runtime_embedder.dim());
    drop(runtime_embedder);

    // A8: a graph store without vector search (Postgres today) has no vector store to open, and
    // the server says so rather than leaving SemanticSearch silently absent. A vector store that
    // fails to open is reported the same way, never swallowed.
    let mut semantic_unavailable: Option<String> = None;
    let semantic: Option<std::sync::Arc<wicked_estate_retrieve::SemanticSearch>> =
        if graph_refused.is_some() || graph_in_memory {
            None
        } else if !wicked_estate_core::GraphRead::capabilities(sync_store.as_ref()).vector_search {
            semantic_unavailable = Some(
                "this graph store reports no vector search (a Postgres team graph has no \
                 SemanticSearch path yet), so SemanticSearch is not served; the lexical and graph \
                 tools are"
                    .to_string(),
            );
            None
        } else if let Some(path) = graph_file.as_deref() {
            let vec_store = if read_only {
                SqliteStore::open_readonly(path)
            } else {
                SqliteStore::open(path)
            };
            match vec_store {
                Ok(vec_store) => Some(std::sync::Arc::new(
                    wicked_estate_mcp::live_semantic_search(vec_store),
                )),
                Err(e) => {
                    let reason = format!(
                        "the vector store at '{}' could not be opened ({}), so SemanticSearch is \
                         not served",
                        wicked_estate_store::display_spec(path),
                        wicked_estate_store::scrub_spec(&e.to_string(), path)
                    );
                    eprintln!("[wicked-estate] WARN: {reason}");
                    semantic_unavailable = Some(reason);
                    None
                }
            }
        } else {
            None
        };

    // 3. Build McpContext with the dim-guard fields.
    let ctx = McpContext {
        embedder_runtime_id,
        embedder_runtime_dim,
        embedder_meta_id,
        embedder_meta_dim,
    };
    // What the dispatch reports about this server's own health (estate#375).
    let mut status = ServerStatus::default();
    if let Some(warning) = store_warning {
        status = status.with_store_warning(warning);
    }
    if let Some(reason) = &graph_refused {
        status = status.with_graph_unavailable(reason.clone());
    }
    // D-5: report the search the served graph runs (`fts5` SQLite, `tsvector` or
    // `tsvector+pg_trgm` Postgres). A refused graph serves nothing to search.
    if graph_refused.is_none() {
        if let Some(mode) = sync_store.text_search_mode() {
            status = status.with_search_mode(mode);
        }
    }
    if let Some(reason) = semantic_unavailable {
        status = status.with_semantic_unavailable(reason);
    }

    // 3b. Open domain stores (fail-soft: if any fails, all domains = None).
    let home = wicked_home();
    let memory_spec =
        std::env::var("WICKED_MEMORY_DB").unwrap_or_else(|_| format!("{home}/memory.db"));
    let memory_path = read_only_store(memory_spec.clone(), read_only, "memory");
    if memory_path != memory_spec {
        status = status.with_memory_store_absent(memory_spec);
    }
    let knowledge_path = read_only_store(
        std::env::var("WICKED_KNOWLEDGE_DB").unwrap_or_else(|_| format!("{home}/knowledge.db")),
        read_only,
        "knowledge",
    );
    let xedge_path = read_only_store(
        std::env::var("WICKED_XEDGE_DB").unwrap_or_else(|_| format!("{home}/xedge.db")),
        read_only,
        "xedge",
    );

    // DES-001 §8.4: guard against two engines sharing the same store (data corruption). A file
    // is keyed by its canonical path; a Postgres store by (url, schema), so two stores in one
    // team database collide only when they name the same schema (`store_key`).
    {
        let paths: [(&str, &str); 4] = [
            ("estate", &graph_spec),
            ("memory", &memory_path),
            ("knowledge", &knowledge_path),
            ("xedge", &xedge_path),
        ];
        let real: Vec<(&str, String)> = paths
            .iter()
            .filter(|(_, p)| *p != ":memory:")
            .map(|(name, p)| (*name, wicked_estate_store::store_key(p)))
            .collect();
        for i in 0..real.len() {
            for j in (i + 1)..real.len() {
                if real[i].1 == real[j].1 {
                    panic!(
                        "Store path collision: '{}' and '{}' both resolve to '{}'",
                        real[i].0,
                        real[j].0,
                        wicked_estate_store::display_spec(&real[i].1)
                    );
                }
            }
        }
    }

    let mut memory_refused: Option<String> = None;
    let domains_result: anyhow::Result<(MemoryEngine, KnowledgeEngine)> = (|| {
        // e2e MAJOR-1: a fresh home has no store directory yet. Write mode creates it first.
        if !read_only {
            for (store, path) in [("xedge", &xedge_path), ("knowledge", &knowledge_path)] {
                ensure_store_dir(path).map_err(|e| {
                    anyhow::anyhow!(
                        "{store} store directory could not be created ({}): {}",
                        wicked_estate_store::display_spec(path),
                        wicked_estate_store::scrub_spec(&e.to_string(), path)
                    )
                })?;
            }
        }
        let xedge = open_xedge(&xedge_path, read_only).map_err(|e| {
            anyhow::anyhow!(
                "xedge store unavailable ({}): {}",
                wicked_estate_store::display_spec(&xedge_path),
                wicked_estate_store::scrub_spec(&e.to_string(), &xedge_path)
            )
        })?;
        // B3: memory opens on its own. A memory store that does not open (a team Postgres store
        // that is down, refused or stale) refuses the memory and proposal tools with its reason
        // (`ServerStatus::memory_unavailable`) and leaves knowledge served; its handle is an
        // in-memory stand-in that the dispatch never lets a tool reach.
        let opened = (|| {
            if !read_only {
                ensure_store_dir(&memory_path).map_err(|e| {
                    anyhow::anyhow!("memory store directory could not be created: {e}")
                })?;
            }
            open_memory(&memory_path, read_only)
        })();
        let mem_engine = match opened {
            Ok(engine) => engine,
            Err(e) => {
                let reason = format!(
                    "memory store unavailable ({}): {}",
                    wicked_estate_store::display_spec(&memory_path),
                    wicked_estate_store::scrub_spec(&e.to_string(), &memory_path)
                );
                eprintln!("[wicked-estate] WARN: {reason}");
                eprintln!("[wicked-estate] WARN: memory and proposal tools refused");
                memory_refused = Some(reason);
                MemoryEngine::in_memory()?
            }
        }
        .with_xedge_store(std::sync::Arc::clone(&xedge))
        // C9: with memory on a shared store, a knowledge approval goes only to a shared knowledge
        // store, never to this host's alone.
        .with_knowledge_store(
            matches!(
                wicked_estate_store::StoreBackend::parse(&knowledge_path),
                wicked_estate_store::StoreBackend::Postgres { .. }
            ),
            wicked_estate_store::display_spec(&knowledge_path),
        );
        // C7: a `postgres://…?schema=` knowledge spec opens on the team database. One that
        // cannot open is reported (domains_unavailable), never replaced by a local store.
        let know_engine = match domain_store(&knowledge_path, read_only) {
            // No `?` inside the arms: every error, the engine's own too, goes through the scrub.
            Some(store) => store.and_then(|store| {
                KnowledgeEngine::with_backend(store, &knowledge_path).map_err(anyhow::Error::from)
            }),
            None => KnowledgeEngine::open(&knowledge_path).map_err(anyhow::Error::from),
        }
        .map_err(|e: anyhow::Error| {
            anyhow::anyhow!(
                "knowledge store unavailable ({}): {}",
                wicked_estate_store::display_spec(&knowledge_path),
                wicked_estate_store::scrub_spec(&e.to_string(), &knowledge_path)
            )
        })?
        .with_xedge_store(xedge);
        Ok((mem_engine, know_engine))
    })();

    let mut domain_engines = match domains_result {
        Ok(pair) => Some(pair),
        Err(e) => {
            eprintln!("[wicked-estate] WARN: {e}");
            eprintln!("[wicked-estate] WARN: memory and knowledge tools disabled (domains=None)");
            // Loud on the wire as well as stderr: an agent never reads the server's stderr.
            // A memory store that also failed is named beside the store that disabled them all.
            status.domains_unavailable = Some(match &memory_refused {
                Some(memory) => format!("{e}; {memory}"),
                None => e.to_string(),
            });
            None
        }
    };
    if let (Some(reason), Some(_)) = (memory_refused, &domain_engines) {
        status = status.with_memory_unavailable(reason);
    }

    // 3b'. DES-KNOWLEDGE-DATA-001 §10.1: finish or roll back any knowledge approval a crash left
    // half-done, before serving a single read. Write mode only: a `--readonly` server writes
    // nothing, and its reads already hide a half-done approval (its edges' owner is not live).
    // The sweep reads the approval state from the memory store, so it waits for a memory store
    // that opens: it never runs against the stand-in.
    if !read_only && status.memory_unavailable.is_none() {
        if let Some((mem, know)) = domain_engines.as_mut() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            match wicked_estate_mcp::tools::proposals::sweep_knowledge_approvals(mem, know, now) {
                Ok(lines) => {
                    for line in lines {
                        eprintln!("[wicked-estate] knowledge sweep: {line}");
                    }
                }
                Err(e) => eprintln!("[wicked-estate] WARN: knowledge approval sweep failed: {e}"),
            }
        }
    }

    // (#358) Name misses are logged to `search_misses` under this server's session id (one stdio
    // process = one MCP session). Best-effort: a failed write never touches the response, and a
    // read-only server logs nothing. A Postgres graph keeps no miss log (the trait's no-op; A7,
    // docs/team-runtime.md), so a team server logs none.
    let mcp_session = format!(
        "mcp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let log_miss = |store: &mut dyn GraphStoreMutExt, resp: &serde_json::Value| {
        if read_only {
            return;
        }
        if let Some(query) = wicked_estate_mcp::name_miss_query(resp) {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let _ = store.record_search_miss(&query, now_ms, Some(&mcp_session));
        }
    };

    // 4. Async stdin loop.
    // Request cache: key = "tool_name/args_json", value = full MCP response.
    // LLM agents routinely call the same tool with the same args multiple times per session;
    // this turns those repeated calls into memory lookups instead of SQL round-trips.
    //
    // Cache validity: we watch graph.db's mtime. Any external write (e.g. a concurrent
    // `wicked-estate index` run) changes the mtime and causes a full cache clear on the
    // next request, ensuring the agent always sees the current graph state.
    //
    // SCOPE (#102): only GRAPH-domain read tools participate (`response_cacheable`). Both cache
    // levels are versioned/invalidated exclusively by graph-store changes, so memory.* and
    // knowledge.* responses must never enter them: a memory.capture / knowledge.ingest bumps
    // nothing the cache watches, and a cached recall would be served stale indefinitely.
    let mut request_cache: HashMap<String, serde_json::Value> = HashMap::new();
    // The graph version the L1 entries were answered at.
    let mut cache_graph_version: Option<String> = None;
    let mut cache_db_mtime: Option<std::time::SystemTime> = graph_file
        .as_deref()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|m| m.modified().ok());

    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let stdout = std::io::stdout();

    while let Some(line) = lines
        .next_line()
        .await
        .context("failed to read from stdin")?
    {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        let req: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                // Malformed JSON — return parse error (-32700).
                let error_resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                let bytes = serde_json::to_vec(&error_resp).unwrap_or_default();
                let mut out = stdout.lock();
                out.write_all(&bytes)?;
                out.write_all(b"\n")?;
                out.flush()?;
                continue;
            }
        };

        // Invalidate cache if the DB file was modified since last check (external re-index).
        if let Some(ref mut baseline) = cache_db_mtime {
            if let Some(Ok(current)) = graph_file
                .as_deref()
                .map(|path| std::fs::metadata(path).and_then(|m| m.modified()))
            {
                if current != *baseline {
                    request_cache.clear();
                    *baseline = current;
                }
            }
        }
        // ...and whenever the graph version moved (#351 review): a re-index committed through the
        // WAL can leave the main file's mtime unchanged, and an L1 hit would then be annotated
        // against the NEW graph's digests and certified fresh. L2 already keys on the version.
        let version_now = sync_store.meta_get_key("graph_version");
        if version_now != cache_graph_version {
            request_cache.clear();
            cache_graph_version = version_now;
        }

        // Build a cache key for tools/call requests — graph-domain read tools only (#102).
        // Memory/knowledge tools bypass both cache levels: their stores' writes never bump the
        // graph version this cache is keyed on, so a hit could be stale forever.
        let cache_key = if req.get("method").and_then(|m| m.as_str()) == Some("tools/call") {
            let tool = req["params"]["name"].as_str().unwrap_or("");
            if wicked_estate_mcp::response_cacheable(tool) {
                Some(wicked_estate_mcp::response_cache_key(
                    tool,
                    &req["params"]["arguments"],
                ))
            } else {
                None
            }
        } else {
            None
        };

        // (#351) The tool a `tools/call` names — its emitted response (cache hit or not) is
        // annotated with freshness measured now; the cached copy never is.
        let call_tool: Option<String> = (req.get("method").and_then(|m| m.as_str())
            == Some("tools/call"))
        .then(|| req["params"]["name"].as_str().unwrap_or("").to_string());

        // Cache hit: L1 (HashMap) then L2 (the graph store's own `cache` table).
        if let Some(ref key) = cache_key {
            // L1 — fast in-memory hit.
            if let Some(cached) = request_cache.get(key) {
                // Patch the id to match the current request before returning.
                let mut hit = cached.clone();
                if let Some(tool) = &call_tool {
                    wicked_estate_mcp::annotate_tool_response(&mut hit, tool, &mut freshness);
                }
                emit_cache_counter(
                    std::sync::Arc::clone(&otel_sink),
                    otel_resource.clone(),
                    otel_scope.clone(),
                    "l1",
                    true,
                );
                hit["id"] = req["id"].clone();
                log_miss(sync_store.as_mut(), &hit);
                let bytes =
                    serde_json::to_vec(&hit).context("failed to serialise cached response")?;
                let mut out = stdout.lock();
                out.write_all(&bytes)?;
                out.write_all(b"\n")?;
                out.flush()?;
                continue;
            }
            // L2 — the graph store's persistent cache, through the dispatch's own handle (it
            // answers None for a store pending redaction, #405).
            if let Some(raw) = sync_store.cache_get_key(key) {
                if let Ok(cached) = serde_json::from_str::<serde_json::Value>(&raw) {
                    // Warm L1 so subsequent hits stay in-memory.
                    request_cache.insert(key.clone(), cached.clone());
                    emit_cache_counter(
                        std::sync::Arc::clone(&otel_sink),
                        otel_resource.clone(),
                        otel_scope.clone(),
                        "l2",
                        true,
                    );
                    let mut hit = cached;
                    hit["id"] = req["id"].clone();
                    log_miss(sync_store.as_mut(), &hit);
                    if let Some(tool) = &call_tool {
                        wicked_estate_mcp::annotate_tool_response(&mut hit, tool, &mut freshness);
                    }
                    let bytes =
                        serde_json::to_vec(&hit).context("failed to serialise cached response")?;
                    let mut out = stdout.lock();
                    out.write_all(&bytes)?;
                    out.write_all(b"\n")?;
                    out.flush()?;
                    continue;
                }
            }
        }

        emit_cache_counter(
            std::sync::Arc::clone(&otel_sink),
            otel_resource.clone(),
            otel_scope.clone(),
            "l1",
            false,
        );
        let tool_name = req["params"]["name"]
            .as_str()
            .unwrap_or("unknown")
            .to_string();
        let t_tool = std::time::Instant::now();
        let ctx_clone = ctx.clone();
        let export_scope = call_tool.as_deref() == Some("ExportScope");

        // Use block_in_place so we can call synchronous domain engines on the current thread.
        let mut resp = tokio::task::block_in_place(|| {
            let semantic_ref = semantic
                .as_ref()
                .map(|s| s.as_ref() as &dyn wicked_estate_core::RetrievalTool);
            let mut domains = domain_engines.as_mut().map(|(m, k)| DomainHandles {
                memory: m as &mut dyn MemoryApi<Error = anyhow::Error>,
                knowledge: k as &mut dyn KnowledgeApi,
            });
            let mut call = |s: &dyn GraphStoreMutExt| {
                handle_request_unified_status(
                    s,
                    &req,
                    &ctx_clone,
                    domains.as_mut(),
                    semantic_ref,
                    read_only,
                    &status,
                )
            };
            if !export_scope {
                return call(sync_store.as_ref());
            }
            // wicked-garden#1652: the export and the markers it is checked against, in ONE snapshot.
            wicked_estate_mcp::export_in_snapshot(sync_store.as_ref(), &req["id"], call)
        });
        emit_tool_duration(
            std::sync::Arc::clone(&otel_sink),
            otel_resource.clone(),
            otel_scope.clone(),
            &tool_name,
            t_tool.elapsed().as_millis() as f64,
        );

        // Emit a log record when the tool returns isError=true — fire-and-forget so the
        // blocking reqwest call in OtlpSink::export_logs does not stall the event loop.
        if resp
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            use wicked_estate_core::observability::*;
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let err_msg = resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("unknown error");
            let log = LogRecord {
                time_unix_nano: t,
                observed_time_unix_nano: t,
                severity_number: SeverityNumber::Error,
                severity_text: "ERROR".to_string(),
                body: AttributeValue::Str(format!("tool={tool_name} error={err_msg}")),
                attributes: vec![KeyValue::str("tool.name", &tool_name)],
                trace_id: None,
                span_id: None,
            };
            let sink_clone = std::sync::Arc::clone(&otel_sink);
            let resource_clone = otel_resource.clone();
            let scope_clone = otel_scope.clone();
            tokio::spawn(async move {
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = sink_clone.export_logs(&resource_clone, &scope_clone, &[log]) {
                        eprintln!("telemetry: {e}");
                    }
                })
                .await
                .ok();
            });
        }

        // Store in cache (tools/call only; skip notifications which return null). An error or a
        // refusal is never cached: it may be transient (a pool timeout), and on a team store the
        // L2 row would serve it to every session until the next index.
        let failed = resp.get("error").is_some()
            || resp
                .pointer("/result/isError")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        if let Some(key) = cache_key.filter(|_| !failed) {
            request_cache.insert(key.clone(), resp.clone());
            // L2 — persist to the graph store for cross-restart reuse; best-effort. A read-only
            // server writes nothing, its cache included.
            if !read_only && !resp.is_null() {
                if let Ok(raw) = serde_json::to_string(&resp) {
                    sync_store.cache_put_key(&key, &raw);
                }
            }
        }

        // Notifications return null — emit nothing.
        if resp.is_null() {
            continue;
        }
        log_miss(sync_store.as_mut(), &resp);
        if let Some(tool) = &call_tool {
            wicked_estate_mcp::annotate_tool_response(&mut resp, tool, &mut freshness);
        }

        let bytes = serde_json::to_vec(&resp).context("failed to serialise response")?;
        let mut out = stdout.lock();
        out.write_all(&bytes)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_store_dir_creates_only_a_real_missing_parent() {
        let tmp = tempfile::tempdir().unwrap();
        // A nested missing parent is created, private on unix.
        let nested = tmp.path().join("a/b/memory.db");
        ensure_store_dir(nested.to_str().unwrap()).unwrap();
        assert!(tmp.path().join("a/b").is_dir());
        assert!(
            !nested.exists(),
            "the store file itself is the opener's job"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for d in ["a", "a/b"] {
                let mode = std::fs::metadata(tmp.path().join(d))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o700, "{d}");
            }
        }
        // `:memory:`, a `scheme:` spec and a bare file name name no directory to create.
        for spec in [
            ":memory:",
            "sqlite:nope-dir/x.db",
            "postgres://h/db",
            "memory.db",
        ] {
            ensure_store_dir(spec).unwrap();
        }
        assert!(!std::path::Path::new("sqlite:nope-dir").exists());
        // A parent that is a regular file is an error the caller reports, never a panic.
        let file = tmp.path().join("f");
        std::fs::write(&file, b"x").unwrap();
        assert!(ensure_store_dir(file.join("memory.db").to_str().unwrap()).is_err());
    }

    #[test]
    fn a_windows_drive_letter_is_a_path_not_a_scheme() {
        assert!(!is_scheme_spec("C:\\Users\\x\\memory.db"));
        assert!(is_scheme_spec("sqlite:x.db"));
        assert!(is_scheme_spec("postgres://h/db"));
    }

    /// B3: a build without the `postgres` feature refuses a `postgres://` memory spec, naming the
    /// feature, before any open (a SQLite open of the URL would report a missing file instead).
    #[cfg(not(feature = "postgres"))]
    #[test]
    fn a_postgres_memory_spec_needs_the_postgres_feature() {
        let spec = "postgres://u:pw@127.0.0.1:1/db?schema=estate_memory";
        let err = open_memory(spec, false).err().expect("refused").to_string();
        assert!(err.contains("`postgres` feature"), "{err}");
    }
}
