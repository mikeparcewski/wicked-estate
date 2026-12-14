//! `PostgresStore` — Postgres-backed [`GraphStore`] implementation.
//!
//! Uses `sqlx` with the postgres feature for connection pooling.  The `GraphStore` trait is
//! synchronous, so every async sqlx call is wrapped via [`rt_block`] which delegates to the
//! current Tokio runtime (via `block_in_place`) or creates a one-shot runtime when called from
//! a non-async context.
//!
//! **Batch atomicity (locked decision #8):** `begin_batch`/`commit_batch` open and commit ONE
//! real transaction at `READ COMMITTED`; every statement issued while the batch is open —
//! writes AND reads — rides that transaction (see [`PostgresStore::conn`]). Concurrent readers
//! on other connections see the pre-batch state or the full committed batch, never a torn
//! partial batch. `transactional_batch: true` in [`StoreCapabilities`].
//!
//! Schema mirrors `SqliteStore` but uses Postgres-native types:
//! - `BIGSERIAL` primary keys where SQLite uses `INTEGER PRIMARY KEY AUTOINCREMENT`
//! - `TEXT` for all symbol strings (no integer interning — Postgres handles string dedup well)
//! - `REAL` for confidence. NOTE: this is **not** the same as SQLite. SQLite `REAL` is an
//!   8-byte IEEE-754 double (f64); Postgres `REAL` is a 4-byte single (f32). Edge `Confidence`
//!   is already f32 in core, so edges round-trip losslessly on both. The `Annotation.confidence`
//!   field is f64, so on this backend it narrows f64 → f32 on write and widens back on read —
//!   a fraction like `0.6` reads back as `0.6000000238…`. The conformance kit asserts this with
//!   an f32-epsilon tolerance (see `graph_store_suite`'s annotation block).
//! - `TEXT` for JSON columns (same round-trip fidelity as SQLite)
//! - No zstd compression for content — Postgres applies page-level compression internally
//! - Ranked text search (wicked-estate X1, operator ruling D-5): a generated `search_tsv2` column
//!   over name / signature / doc with a GIN index, ranked by `ts_rank_cd`. That is NOT BM25 (the
//!   SQLite store's FTS5 ranker): the two agree on the orders `conformance::text_search_suite`
//!   pins, not on every score. No extension is needed. When an admin has installed `pg_trgm`
//!   (`wicked-estate team provision --extensions pg_trgm`), the open detects it and adds a fuzzy
//!   name leg whose rows follow the phrase matches; `text_search_suite` pins the baseline
//!   (`tsvector`) contract. [`PostgresStore::search_mode`] reports which mode this process runs
//!   in.

use sha1::{Digest as Sha1Digest, Sha1};
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};
use wicked_estate_core::support::{
    EdgeKey, EdgeSupport, StoredFacts, SupportFact, SupportOwner, SupportOwnerState,
    SupportReplacement, base_upsert_wins, fact_key, normalize_facts, plan_replacement,
    project_edge,
};
use wicked_estate_core::{
    Annotation, Change, ChangeOp, Direction, Edge, Error, GraphRead, GraphStats, GraphWrite,
    HistoricalEdge, Node, NodeKind, NodeSemantics, RepoInfo, Result, StoreCapabilities, Subgraph,
    SymbolId, SymbolIndex, SymbolQuery, TraversalSpec, UnresolvedRef,
};

// ── Error helper ─────────────────────────────────────────────────────────────

/// Classify a driver error into a kind and, when the database gave one, its SQLSTATE (#764).
/// A transport (`Io`) failure and a pool-acquire timeout have no SQLSTATE and are outages (a
/// consumer bounds a pool timeout that repeats); TLS, protocol, pool-closed and worker-crash
/// faults are `Other`, since a persistent one must not hold a queue.
fn classify_sqlx(e: &sqlx::Error) -> (wicked_estate_core::ErrorKind, Option<String>) {
    use wicked_estate_core::ErrorKind;
    if let Some(d) = e.as_database_error() {
        let code = d.code().map(|c| c.to_string());
        let timed_out = d.message().contains("statement timeout");
        let kind = code
            .as_deref()
            .map_or(ErrorKind::Other, |c| ErrorKind::from_sqlstate(c, timed_out));
        return (kind, code);
    }
    let kind = match e {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => ErrorKind::Connection,
        sqlx::Error::RowNotFound => ErrorKind::NotFound,
        _ => ErrorKind::Other,
    };
    (kind, None)
}

/// A storage error. Every driver error carries a structured kind and SQLSTATE
/// ([`wicked_estate_core::Error::kind`] / [`sqlstate`](wicked_estate_core::Error::sqlstate)).
/// A statement the server cancelled at its `statement_timeout` (SQLSTATE 57014:
/// a read-only store's bound, [`statement_timeout_for`], or the connection's own default) gets a
/// named error, so a read that ran out of time is never mistaken for an empty answer or a lost
/// connection.
fn st<E: std::fmt::Display + 'static>(e: E) -> Error {
    let Some(sqlx_err) = (&e as &dyn std::any::Any).downcast_ref::<sqlx::Error>() else {
        return Error::Storage(e.to_string());
    };
    let (kind, state) = classify_sqlx(sqlx_err);
    if kind == wicked_estate_core::ErrorKind::Timeout {
        return Error::storage_classified(
            kind,
            state.as_deref(),
            format!(
                "statement timed out (statement_timeout, SQLSTATE 57014): the server cancelled it \
                 and nothing was returned; a read-only store's statements run at most {}, or less \
                 when the connection sets a lower statement_timeout",
                shown_duration(read_statement_timeout())
            ),
        );
    }
    Error::storage_classified(kind, state.as_deref(), e)
}

/// `30 s`, or `1500 ms` for a duration that is not whole seconds.
fn shown_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms % 1000 == 0 {
        format!("{} s", ms / 1000)
    } else {
        format!("{ms} ms")
    }
}

// ── Sync runtime bridge ───────────────────────────────────────────────────────

/// Lazily-initialised, process-wide Tokio runtime used when `PostgresStore` is called from
/// outside any existing async context (e.g. unit tests, CLI entry points).
///
/// Storing the runtime *in* `PostgresStore` is tricky because dropping `Runtime` before the
/// pool would cancel all pending async tasks.  Using a process-wide runtime means the pool's
/// background keepalive tasks survive across multiple `PostgresStore` instances and `rt_block`
/// calls without each call spinning up/tearing down a fresh runtime.
fn global_rt() -> &'static tokio::runtime::Runtime {
    use std::sync::OnceLock;
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime for PostgresStore")
    })
}

/// Run an async future synchronously, always on the process-wide runtime.
///
/// The pool is shared by every store in the process ([`shared_pool`]), and its connections
/// belong to the runtime that drives them. A caller's own runtime can end before the process
/// does (each `#[tokio::test]` has one), which would strand every connection it drove, so all
/// pool I/O runs on [`global_rt`].
/// - Inside a multi-thread Tokio runtime: `block_in_place` leaves the caller's runtime context
///   for the duration, so the executor thread is not blocked and the nested `block_on` is
///   allowed.
/// - Anywhere else: blocks on the process-wide runtime directly.
///
/// Public so another store kind on the [`shared_pool`] (the cross-edge overlay) drives it the
/// same way.
pub fn rt_block<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    use tokio::runtime::RuntimeFlavor;
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| global_rt().block_on(f))
        }
        _ => global_rt().block_on(f),
    }
}

// ── One pool per process (A6) ─────────────────────────────────────────────────

/// The most server connections one process holds on one team database. An MCP server runs per
/// agent session against a server whose default `max_connections` is 100, and a store uses one
/// connection at a time (two while a batch is open and another store reads), so 8 covers the four
/// store kinds a process opens, and twelve busy sessions still fit under that default.
const POOL_MAX_CONNECTIONS: u32 = 8;
/// An idle connection is closed after this, so an idle agent session gives its connections back.
const POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// A store that cannot get a connection in this time fails loud rather than waiting forever.
const POOL_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// The longest one statement of a read-only store runs: each checkout sets `statement_timeout` to
/// this, or to the connection's own lower default (a pool URL's `options[statement_timeout]`), so
/// a read on a store that stalls (a lock it queues behind, a slow plan) ends with a named error
/// ([`st`]) instead of holding its thread forever. The bound is per statement, not per call.
/// Writers go back to the connection's default (`0`, none, unless the connection set one): every
/// checkout sets its own value, so a writer never inherits a reader's.
pub const READ_STATEMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// A test-sized [`READ_STATEMENT_TIMEOUT`] in milliseconds (0: the constant). Unit tests only; no
/// build has a way to change the bound at run time.
#[cfg(test)]
static TEST_READ_STATEMENT_TIMEOUT_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The read-only statement bound in force: [`READ_STATEMENT_TIMEOUT`], or a unit test's.
fn read_statement_timeout() -> std::time::Duration {
    #[cfg(test)]
    {
        let ms = TEST_READ_STATEMENT_TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed);
        if ms > 0 {
            return std::time::Duration::from_millis(ms);
        }
    }
    READ_STATEMENT_TIMEOUT
}

/// The statement bound (milliseconds) a store's checkouts apply over the connection's own default
/// (`statement_timeout_value!`): the read bound for a read-only store, `0` (none) for a writable one.
fn statement_timeout_for(read_only: bool) -> i64 {
    if read_only {
        i64::try_from(read_statement_timeout().as_millis()).unwrap_or(i64::MAX)
    } else {
        0
    }
}

/// The `statement_timeout` a checkout sets, with `{b}` the bound parameter
/// ([`statement_timeout_for`]) and `s` the `pg_settings` row of `statement_timeout`, whose
/// `reset_val` is the connection's own default (what `RESET` restores: the server's, the role's or
/// the database's setting, or the pool URL's `options[statement_timeout]`, as wicked-core's bounded
/// lease read opens its pool). A bound of 0 (a writer) gives that default back. Otherwise the lower
/// of the default and the bound, a default of 0 (none) counting as no default.
macro_rules! statement_timeout_value {
    ($b:literal) => {
        concat!(
            "CASE WHEN ",
            $b,
            "::int8 = 0 OR (s.reset_val::int8 > 0 AND s.reset_val::int8 < ",
            $b,
            "::int8) THEN s.reset_val ELSE ",
            $b,
            "::int8::text END"
        )
    };
}

/// The process's pool for `url`: every store opened on one URL shares it, whatever its schema.
/// The schema and the read-only mode are set on each checkout ([`session_setup`]), never baked
/// into a connection. The first open on a URL connects; a failed connect is not cached. A URL
/// that names a schema is refused ([`checked_url`]). Public for another store kind's read-only
/// open (the cross-edge overlay), which takes the pool without [`bring_up`].
pub fn shared_pool(url: &str) -> Result<sqlx::PgPool> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    let url = checked_url(url)?;
    let url = url.as_str();
    static POOLS: OnceLock<Mutex<HashMap<String, sqlx::PgPool>>> = OnceLock::new();
    let pools = || {
        POOLS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if let Some(pool) = pools().get(url) {
        return Ok(pool.clone());
    }
    // Connected without the registry lock, so a slow server never stalls opens on other URLs.
    let options: sqlx::postgres::PgConnectOptions = url.parse().map_err(st)?;
    let pool = rt_block(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(POOL_MAX_CONNECTIONS)
            .idle_timeout(POOL_IDLE_TIMEOUT)
            .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
            .connect_with(options),
    )
    .map_err(st)?;
    let mut registry = pools();
    if let Some(first) = registry.get(url) {
        // Another open on this URL connected first: keep its pool, close this one.
        let first = first.clone();
        drop(registry);
        rt_block(pool.close());
        return Ok(first);
    }
    registry.insert(url.to_string(), pool.clone());
    Ok(pool)
}

/// The `search_path` of every statement of the store in `schema`: that schema, then `pg_temp`
/// LAST. No `public`, so a table missing from the schema is an error, never another store's
/// table. `pg_temp` is named because Postgres searches it FIRST when the path leaves it out, and
/// a temporary table must never shadow a store table.
fn store_search_path(schema: &crate::PgSchema) -> String {
    format!("{}, pg_temp", schema.quoted())
}

/// Point a pooled connection at this store: its [`store_search_path`], its session mode and its
/// statement bound ([`statement_timeout_for`] over the connection's own default). One round trip.
/// Postgres re-plans a cached statement when `search_path` changes, so the shared statement cache
/// never runs a plan made for another schema. The pool is shared by readers and writers, so all
/// three are set on every checkout: a writer never keeps a reader's timeout, and goes back to the
/// connection's own default.
async fn session_setup(
    conn: &mut sqlx::PgConnection,
    search_path: &str,
    read_only: bool,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "SELECT set_config('search_path', $1, false), \
                set_config('default_transaction_read_only', $2, false), \
                set_config('statement_timeout', ",
        statement_timeout_value!("$3"),
        ", false) FROM pg_catalog.pg_settings s WHERE s.name = 'statement_timeout'"
    ))
    .bind(search_path)
    .bind(if read_only { "on" } else { "off" })
    .bind(statement_timeout_for(read_only))
    .execute(conn)
    .await?;
    Ok(())
}

/// Every table a store has. A read-only open refuses a schema that lacks one: it never creates
/// them, and a missing table must not be found elsewhere.
const STORE_TABLES: &[&str] = &[
    "files",
    "nodes",
    "node_files",
    "symbol_gen",
    "edges",
    "edge_files",
    "support_owners",
    "edge_supports",
    "edge_base",
    "unresolved_refs",
    "content",
    "cache",
    "meta",
    "changes",
    "edge_history",
    "annotations",
    "embeddings",
];

/// How often [`PostgresStore::redaction_pending`] re-reads the epoch (as `SqliteStore` does), so a
/// long-lived reader sees a migration another process ran.
const REDACTION_RECHECK: std::time::Duration = std::time::Duration::from_secs(2);

// ── Git blob SHA (same as SqliteStore) ───────────────────────────────────────

/// Compute the git blob SHA for `text`: `hex(SHA1("blob " + byte_len + "\0" + text))`.
fn git_blob_sha(text: &str) -> String {
    let bytes = text.as_bytes();
    let header = format!("blob {}\0", bytes.len());
    let mut h = Sha1::new();
    h.update(header.as_bytes());
    h.update(bytes);
    format!("{:x}", h.finalize())
}

// ── Annotation row decode ─────────────────────────────────────────────────────

/// Decode a `PgRow` carrying the standard annotation columns (no `node_sym`) into an
/// [`Annotation`]. `confidence` is stored as Postgres `REAL` (f32) and widened to the struct's
/// `f64` — a **lossy** narrowing relative to SQLite (whose `REAL` is f64): a fractional confidence
/// such as `0.6` reads back as `0.6000000238…`. `ts` / `last_verified` are `BIGINT` (i64). Mirrors
/// the column order the read queries
/// select. Used by all three annotation read methods so the mapping lives in one place.
fn row_to_annotation(r: &sqlx::postgres::PgRow) -> std::result::Result<Annotation, sqlx::Error> {
    let confidence: f32 = r.try_get("confidence")?;
    Ok(Annotation {
        key: r.try_get("key")?,
        value: r.try_get("value")?,
        confidence: confidence as f64,
        provenance: r.try_get("provenance")?,
        author: r.try_get("author")?,
        ts: r.try_get("ts")?,
        r#type: r.try_get("type")?,
        source_type: r.try_get("source_type")?,
        extraction_method: r.try_get("extraction_method")?,
        last_verified: r.try_get("last_verified")?,
    })
}

// ── Schema DDL ────────────────────────────────────────────────────────────────

/// Split schema DDL into executable statements. Strips `--` comment lines FIRST (so a `;` inside a
/// comment can't split a statement mid-comment → "unterminated quoted string"), then splits on `;`
/// and drops empties. Pure string logic — unit-tested without a database.
fn split_ddl(sql: &str) -> Vec<String> {
    let cleaned: String = sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    cleaned
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// `url` as the driver gets it. A URL that also names a schema is refused: the open takes the
/// schema as its own argument, and two sources for it would be ambiguous.
fn checked_url(url: &str) -> Result<String> {
    if crate::pg_spec::url_names_schema(url) {
        return Err(Error::Invalid(
            "pass the Postgres schema as the open's schema argument, not in the URL (split a \
             store spec with split_pg_spec)"
                .into(),
        ));
    }
    Ok(url.to_string())
}

/// The meta key recording the DDL a schema was last brought up to: [`ddl_version`]. A read-only
/// open of another store kind (the cross-edge overlay) compares it with [`SchemaDdl::version`].
pub const SCHEMA_DDL_KEY: &str = "schema_ddl_sha1";

/// What a writable open brings up in its Postgres schema. Every store kind that lives in a schema
/// (the graph store here, the cross-edge overlay in its crate) is brought up by [`bring_up`], so
/// schema creation, the DDL version gate, the advisory lock and the grants error are one path.
pub struct SchemaDdl {
    /// `;`-separated statements, run with the session pointed at the schema (unqualified names).
    /// They must create `meta(k TEXT PRIMARY KEY, v TEXT NOT NULL)`, with exactly these types
    /// (no collation): the version lives there, and every kind reads it with one SQL text on the
    /// shared pool, where a cached statement whose result type changes is refused.
    /// Its SHA-1 is the version, so a change runs once, with no number to bump. The whole DDL
    /// runs again on every version change, and again after a failure part-way (it is not one
    /// transaction), so every statement must be idempotent (`IF NOT EXISTS`).
    pub ddl: &'static str,
    /// Statements run after the DDL and before the version is recorded (initial `meta` rows).
    /// Each element is one statement (not split on `;`). They run again with the DDL, so each
    /// must be idempotent (`ON CONFLICT ... DO NOTHING`). They are not part of the version:
    /// changing only the seed runs nothing on a schema already at the DDL's version.
    pub seed: Vec<String>,
}

impl SchemaDdl {
    /// The version [`bring_up`] records for this DDL under [`SCHEMA_DDL_KEY`].
    pub fn version(&self) -> String {
        ddl_version(self.ddl)
    }
}

/// The DDL version of `ddl`: its SHA-1.
fn ddl_version(ddl: &str) -> String {
    format!("{:x}", Sha1::digest(ddl.as_bytes()))
}

/// True when `schema` is already at `version`: its `meta` table exists (a catalog read) and
/// records it. Reads only, so it takes no table lock beyond ACCESS SHARE on `meta`. `conn`'s
/// session points at the schema already.
async fn schema_current(
    conn: &mut sqlx::PgConnection,
    schema: &crate::PgSchema,
    version: &str,
) -> std::result::Result<bool, sqlx::Error> {
    let has_meta: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
           WHERE n.nspname = $1 AND c.relname = 'meta' AND c.relkind IN ('r', 'p'))",
    )
    .bind(schema.name())
    .fetch_one(&mut *conn)
    .await?;
    if !has_meta {
        return Ok(false);
    }
    let recorded: Option<String> = sqlx::query_scalar("SELECT v FROM meta WHERE k = $1")
        .bind(SCHEMA_DDL_KEY)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(recorded.as_deref() == Some(version))
}

/// Bring `schema` up to `spec`, unless it already is at `version`. Runs under the schema's DDL
/// advisory lock, and re-checks the version inside it: another process may have finished the DDL
/// while this one waited.
async fn ddl_if_needed(
    conn: &mut sqlx::PgConnection,
    schema: &crate::PgSchema,
    spec: &SchemaDdl,
    version: &str,
) -> std::result::Result<(), sqlx::Error> {
    if schema_current(&mut *conn, schema, version).await? {
        return Ok(());
    }
    // `CREATE SCHEMA IF NOT EXISTS` checks CREATE on the database before it checks existence, so
    // it is issued only for a missing schema: an app role that owns an existing schema needs no
    // database CREATE to bring it up or upgrade it.
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
            .bind(schema.name())
            .fetch_one(&mut *conn)
            .await?;
    if !exists {
        sqlx::query(&format!("CREATE SCHEMA IF NOT EXISTS {}", schema.quoted()))
            .execute(&mut *conn)
            .await?;
    }
    // Run the DDL statement by statement (see `split_ddl`), then the seed rows.
    for stmt in split_ddl(spec.ddl).iter().chain(&spec.seed) {
        sqlx::query(stmt).execute(&mut *conn).await?;
    }
    // Recorded last: a DDL run that fails part way leaves the old version, so it runs again.
    sqlx::query(
        "INSERT INTO meta(k, v) VALUES($1, $2) ON CONFLICT (k) DO UPDATE SET v = EXCLUDED.v",
    )
    .bind(SCHEMA_DDL_KEY)
    .bind(version)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The open's DDL failed. A missing grant (SQLSTATE 42501, insufficient privilege) names the
/// grants a writable open needs; there is no fallback.
fn ddl_error(schema: &crate::PgSchema, e: sqlx::Error) -> Error {
    let denied = e
        .as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == "42501");
    if !denied {
        return st(e);
    }
    Error::storage_classified(
        wicked_estate_core::ErrorKind::Other,
        Some("42501"),
        format!(
            "{e}: bringing up Postgres schema {schema} needs these grants: creating a missing schema \
         needs CREATE on the database (or an admin creates the schema and makes the app role its \
         owner); a DDL upgrade of an existing store needs the app role to own the schema and its \
         tables"
        ),
    )
}

/// The graph store's [`SchemaDdl`]: [`SCHEMA`], the initial `graph_version`, and on an empty
/// store both redaction epochs (B4, as `SqliteStore` does: a store with no file, content or node
/// row holds nothing written before the current policy; a store an older build wrote is left for
/// the migration).
fn store_ddl() -> SchemaDdl {
    use wicked_estate_core::redact as r;
    let mut seed =
        vec!["INSERT INTO meta(k, v) VALUES('graph_version', '0') ON CONFLICT DO NOTHING".into()];
    for (key, epoch) in [
        (r::REDACTION_EPOCH_KEY, r::REDACTION_EPOCH),
        (r::TEXT_REDACTION_EPOCH_KEY, r::TEXT_REDACTION_EPOCH),
    ] {
        // Both are crate constants (a plain key, an integer), so they are safe as literals.
        seed.push(format!(
            "INSERT INTO meta(k, v) SELECT '{key}', '{epoch}' \
             WHERE NOT EXISTS (SELECT 1 FROM files) AND NOT EXISTS (SELECT 1 FROM content) \
               AND NOT EXISTS (SELECT 1 FROM nodes) \
             ON CONFLICT (k) DO NOTHING"
        ));
    }
    SchemaDdl { ddl: SCHEMA, seed }
}

/// Bring `schema` on the team database at `url` up to `spec`, and return the process pool for
/// `url`. A schema already at `spec`'s DDL version (recorded in its `meta`) costs two reads and
/// no DDL, so a process start takes no lock that blocks the schema's readers or writers
/// (`ALTER TABLE ... ADD COLUMN IF NOT EXISTS` takes ACCESS EXCLUSIVE even when the column
/// exists). Otherwise it creates the schema if it is absent, runs the DDL and the seed rows, and
/// records the version, under a session advisory lock per schema, re-checked inside it:
/// concurrent `CREATE ... IF NOT EXISTS` race on Postgres. The DDL is not one transaction:
/// holding every table lock until the last statement would deadlock against a writer whose
/// batch is open.
pub fn bring_up(url: &str, schema: &crate::PgSchema, spec: &SchemaDdl) -> Result<sqlx::PgPool> {
    let (pool, ()) = bring_up_with(
        url,
        schema,
        spec,
        async |_| Ok(()),
        |_| Some(()),
        async |_, ()| Ok(()),
    )?;
    Ok(pool)
}

/// [`bring_up`] with a store kind's own step under the same lock. `pre` reads what the step
/// needs before the fast path; `fast` answers from it when the DDL is current (`None` takes the
/// lock anyway); `in_lock` runs inside the lock after the DDL.
fn bring_up_with<P, T>(
    url: &str,
    schema: &crate::PgSchema,
    spec: &SchemaDdl,
    pre: impl AsyncFnOnce(&mut sqlx::PgConnection) -> Result<P>,
    fast: impl FnOnce(&P) -> Option<T>,
    in_lock: impl AsyncFnOnce(&mut sqlx::PgConnection, P) -> Result<T>,
) -> Result<(sqlx::PgPool, T)> {
    let pool = shared_pool(url)?;
    let search_path = store_search_path(schema);
    let out = rt_block(async {
        let mut conn = pool.acquire().await.map_err(st)?;
        session_setup(&mut conn, &search_path, false)
            .await
            .map_err(st)?;
        let version = ddl_version(spec.ddl);
        let p = pre(&mut conn).await?;
        // A role that may not read `meta` fails here, before the lock: the same grants error.
        if schema_current(&mut conn, schema, &version)
            .await
            .map_err(|e| ddl_error(schema, e))?
        {
            if let Some(t) = fast(&p) {
                return Ok(t);
            }
        }
        let key = format!("wicked-estate:ddl:{}", schema.name());
        sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
            .bind(&key)
            .execute(&mut *conn)
            .await
            .map_err(st)?;
        let done = async {
            ddl_if_needed(&mut conn, schema, spec, &version)
                .await
                .map_err(|e| ddl_error(schema, e))?;
            in_lock(&mut conn, p).await
        }
        .await;
        let unlocked = sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
            .bind(&key)
            .execute(&mut *conn)
            .await;
        if unlocked.is_err() {
            // A connection that may still hold the lock never goes back to the pool.
            conn.close_on_drop();
        }
        let t = done?;
        unlocked.map_err(st)?;
        Ok::<_, Error>(t)
    })?;
    Ok((pool, out))
}

/// The ASCII-only fold of `name`, in byte order (#577).
macro_rules! folded_name {
    () => {
        "translate(name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE \"C\""
    };
}

/// The first [`NAME_HEAD_CHARS`] characters of the folded name: what `idx_nodes_name_folded_head`
/// indexes (a whole name may be too long for a B-tree entry).
macro_rules! folded_head {
    () => {
        "left(translate(name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz'), 256) COLLATE \"C\""
    };
}

/// The length of the indexed name head, in characters (the `256` in [`folded_head`]).
const NAME_HEAD_CHARS: usize = 256;

/// The name-prefix lookup statement (#358, #577). `bounded`: `$1`/`$2` bound the head (the
/// prefix's head and its successor), `$3`/`$4` the whole folded name (the prefix and its
/// successor), `$5` the limit. Open above: `$1` the head, `$2` the prefix, `$3` the limit. The
/// head bounds are range conditions on the indexed expression, so the planner searches
/// `idx_nodes_name_folded_head`. For a prefix of at most [`NAME_HEAD_CHARS`] characters the head
/// bounds are exact, and the whole-name bounds a filter that drops nothing. A longer prefix ranges
/// over one head, and the filter keeps the names that go on with the rest of it. The order is the
/// whole folded name's: the head first, then the rest.
fn name_prefix_sql(bounded: bool) -> &'static str {
    if bounded {
        concat!(
            "SELECT data FROM nodes WHERE ",
            folded_head!(),
            " >= $1 AND ",
            folded_head!(),
            " < $2 AND ",
            folded_name!(),
            " >= $3 AND ",
            folded_name!(),
            " < $4 ORDER BY ",
            folded_head!(),
            ", ",
            folded_name!(),
            ", name COLLATE \"C\", symbol COLLATE \"C\" LIMIT $5"
        )
    } else {
        concat!(
            "SELECT data FROM nodes WHERE ",
            folded_head!(),
            " >= $1 AND ",
            folded_name!(),
            " >= $2 ORDER BY ",
            folded_head!(),
            ", ",
            folded_name!(),
            ", name COLLATE \"C\", symbol COLLATE \"C\" LIMIT $3"
        )
    }
}

/// The first [`SCOPE_HEAD_CHARS`] characters of a node's scope, in byte order: what
/// `idx_nodes_scope_head` indexes (a whole scope may be too long for a B-tree entry).
const SCOPE_HEAD: &str = "left(n.scope, 256) COLLATE \"C\"";

/// The length of the indexed scope head, in characters (the `256` in [`SCOPE_HEAD`]).
const SCOPE_HEAD_CHARS: usize = 256;

/// The token separators of the text search: every ASCII character that is not a letter or digit
/// (FTS5's unicode61 separators, ASCII part). Non-ASCII text goes to Postgres' parser as is. The
/// generated `search_tsv2` column in [`SCHEMA`] spells the same class; a unit test pins that.
const TOKEN_SPLIT: &str = r"[\x01-\x2f\x3a-\x40\x5b-\x60\x7b-\x7f]+";

/// A text query matches a node when the phrase occurs inside ONE field: the whole vector is
/// searched first (that uses the GIN index), then each field's weight on its own.
const TEXT_HIT: &str = "(n.search_tsv2 @@ q.q AND (ts_filter(n.search_tsv2, '{a}') @@ q.q \
     OR ts_filter(n.search_tsv2, '{b}') @@ q.q OR ts_filter(n.search_tsv2, '{c}') @@ q.q))";

/// How a [`PostgresStore`] answers a text query (operator ruling D-5). Fixed when the store opens
/// and reported by [`PostgresStore::search_mode`]: installing or dropping `pg_trgm` changes it
/// for processes started afterwards, never under a running one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchMode {
    /// The baseline, on any Postgres with no extension: the `search_tsv2` phrase match, ranked by
    /// `ts_rank_cd` (cover density with log-length normalization; not BM25).
    Tsvector,
    /// The baseline plus a fuzzy name leg from `pg_trgm` (installed in `schema`): names that
    /// contain the query as a literal substring, or are trigram-similar to it (`<%`), follow the
    /// baseline matches, ordered by `word_similarity`.
    TsvectorTrgm { schema: String },
}

impl SearchMode {
    /// The name the CLI and the MCP report.
    pub fn as_str(&self) -> &'static str {
        match self {
            SearchMode::Tsvector => "tsvector",
            SearchMode::TsvectorTrgm { .. } => "tsvector+pg_trgm",
        }
    }
}

/// `ident` as a quoted SQL identifier.
fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// `text` as a `LIKE` pattern that matches it anywhere, with `\`, `%` and `_` taken literally
/// (used with `ESCAPE '\'`).
fn like_contains(text: &str) -> String {
    let mut p = String::with_capacity(text.len() + 2);
    p.push('%');
    for c in text.chars() {
        if matches!(c, '\\' | '%' | '_') {
            p.push('\\');
        }
        p.push(c);
    }
    p.push('%');
    p
}

/// The schema `pg_trgm` is installed in, or `None` when it is not installed in this database.
async fn pg_trgm_schema<'e, E: sqlx::PgExecutor<'e>>(ex: E) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT n.nspname::text FROM pg_extension e \
         JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = 'pg_trgm'",
    )
    .fetch_optional(ex)
    .await
}

/// The statement [`PostgresStore::find_symbols`] runs (X1), appended to `qb` (empty, or a
/// test's `EXPLAIN `). One statement
/// for every query shape: `kinds`, `language`, `scope_prefix` and `limit` are all SQL predicates,
/// so the limit cuts the filtered, ordered list. A `text` query is the [`TEXT_HIT`] phrase match
/// over `search_tsv2` (name / signature / doc only, never the stored JSON), ordered by
/// `ts_rank_cd` and then symbol; `exact_name` does not apply to it, as on SQLite. In
/// [`SearchMode::TsvectorTrgm`] the fuzzy name leg's rows follow every phrase match, ordered by
/// `word_similarity`; an empty text gets no fuzzy leg (its `%%` pattern would match every name).
/// Without `text`: `exact_name` or every node, by symbol.
fn symbol_query(
    query: &SymbolQuery,
    mode: &SearchMode,
    mut qb: sqlx::QueryBuilder<'static, sqlx::Postgres>,
) -> Result<sqlx::QueryBuilder<'static, sqlx::Postgres>> {
    let mut kind_strs: Vec<String> = Vec::with_capacity(query.kinds.len());
    for k in &query.kinds {
        // `nodes.kind` holds serde_json::to_string(&NodeKind); bind the same form.
        kind_strs.push(serde_json::to_string(k)?);
    }
    let trgm = match (mode, query.text.as_deref()) {
        (SearchMode::TsvectorTrgm { schema }, Some(text)) if !text.is_empty() => {
            Some(quote_ident(schema))
        }
        _ => None,
    };
    if let Some(text) = &query.text {
        qb.push("WITH q AS (SELECT phraseto_tsquery('simple', regexp_replace(")
            .push_bind(text.clone())
            .push(format!(", '{TOKEN_SPLIT}', ' ', 'g')) AS q) "))
            .push("SELECT n.data FROM nodes n, q WHERE (")
            .push(TEXT_HIT);
        if let Some(ext) = &trgm {
            qb.push(" OR n.name ILIKE ")
                .push_bind(like_contains(text))
                .push(" ESCAPE '\\' OR ")
                .push_bind(text.clone())
                .push(format!(" OPERATOR({ext}.<%) n.name"));
        }
        qb.push(")");
    } else {
        qb.push("SELECT n.data FROM nodes n WHERE TRUE");
        if let Some(name) = &query.exact_name {
            qb.push(" AND n.name = ").push_bind(name.clone());
        }
    }
    if !kind_strs.is_empty() {
        qb.push(" AND n.kind = ANY(").push_bind(kind_strs).push(")");
    }
    if let Some(lang) = &query.language {
        qb.push(" AND n.language = ").push_bind(lang.0.clone());
    }
    // `Scope::path_in_prefix` on the stored `scope.as_path()`, as its string form
    // (`scope::path_in_prefix`, which the struct walk is pinned to): the prefix itself or a
    // descendant at a segment boundary; the empty prefix is every scope.
    // Each arm first bounds the indexed scope head (`idx_nodes_scope_head`, in byte order whatever
    // the database's collation), then checks the whole scope: exact for a scope of up to
    // [`SCOPE_HEAD_CHARS`] characters, a recheck past it.
    if let Some(prefix) = query.scope_prefix.as_deref().filter(|p| !p.is_empty()) {
        let head = |s: &str| -> String { s.chars().take(SCOPE_HEAD_CHARS).collect() };
        let below = format!("{prefix}/");
        let below_head = head(&below);
        qb.push(" AND ((")
            .push(SCOPE_HEAD)
            .push(" = ")
            .push_bind(head(prefix))
            .push(" AND n.scope = ")
            .push_bind(prefix.to_string())
            .push(") OR (")
            .push(SCOPE_HEAD)
            .push(" >= ")
            .push_bind(below_head.clone());
        // A head of all-maximal code points has no successor: the range is open above.
        if let Some(hi) = crate::sqlite::prefix_successor(&below_head) {
            qb.push(" AND ").push(SCOPE_HEAD).push(" < ").push_bind(hi);
        }
        qb.push(" AND starts_with(n.scope, ")
            .push_bind(below)
            .push(")))");
    }
    if let Some(text) = &query.text {
        // Equal field weights, as FTS5's bm25() without weights; normalization 1 divides by
        // 1 + log(length), so at one match a short node ranks above a long one.
        let rank = "ts_rank_cd('{1,1,1,1}', n.search_tsv2, q.q, 1)";
        qb.push(" ORDER BY ");
        match &trgm {
            None => {
                qb.push(rank).push(" DESC, ");
            }
            Some(ext) => {
                // Phrase matches first, by rank; then the fuzzy-only rows, by similarity alone
                // (a phrase that spans two fields scores in `rank` but is not a match).
                qb.push(format!(
                    "CASE WHEN {TEXT_HIT} THEN {rank} END DESC NULLS LAST, "
                ))
                .push(format!("{ext}.word_similarity("))
                .push_bind(text.clone())
                .push(", n.name) DESC, ");
            }
        }
        qb.push("n.symbol COLLATE \"C\"");
    } else {
        qb.push(" ORDER BY n.symbol");
    }
    if let Some(limit) = query.limit {
        qb.push(" LIMIT ")
            .push_bind(i64::try_from(limit).unwrap_or(i64::MAX));
    }
    Ok(qb)
}

/// `pg_trgm` as an open of this store finds it (D-5).
enum Trgm {
    /// Not installed in this database.
    Absent,
    /// Installed in the named schema, and the store has `idx_nodes_name_trgm`.
    Indexed(String),
    /// Installed in the named schema; the store has no `idx_nodes_name_trgm` yet.
    Unindexed(String),
}

/// Where `pg_trgm` stands for the store `conn`'s session points at. One catalog read, no lock.
/// `Err` (the message the open fails with) when it is installed in a schema this role may not
/// use: the fuzzy leg could not run, and running the baseline instead would be a silent switch.
async fn trgm_state(conn: &mut sqlx::PgConnection) -> std::result::Result<Trgm, String> {
    let row: Option<(String, bool, bool)> = sqlx::query_as(
        "SELECT n.nspname::text, has_schema_privilege(n.oid, 'USAGE'), \
                to_regclass('idx_nodes_name_trgm') IS NOT NULL \
         FROM pg_catalog.pg_extension e \
         JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = 'pg_trgm'",
    )
    .fetch_optional(conn)
    .await
    .map_err(|e| e.to_string())?;
    match row {
        None => Ok(Trgm::Absent),
        Some((schema, false, _)) => Err(format!(
            "pg_trgm is installed in schema {schema}, which this role may not use; grant it USAGE \
             on that schema, or have an admin drop the extension to run the tsvector baseline"
        )),
        Some((schema, true, true)) => Ok(Trgm::Indexed(schema)),
        Some((schema, true, false)) => Ok(Trgm::Unindexed(schema)),
    }
}

/// Build `idx_nodes_name_trgm` (on `pg_trgm` installed in `schema`) unless it exists. Runs under
/// the store's DDL advisory lock, as [`ddl_if_needed`] does, and re-checks inside it:
/// two opens that both found it missing build it once. It is not in [`SCHEMA`] because it
/// exists only where the extension does. `Err` is the message the open fails with.
async fn create_trgm_index_if_needed(
    conn: &mut sqlx::PgConnection,
    schema: &str,
) -> std::result::Result<(), String> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('idx_nodes_name_trgm') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    if exists {
        return Ok(());
    }
    let ddl = format!(
        "CREATE INDEX idx_nodes_name_trgm ON nodes USING gin (name {}.gin_trgm_ops)",
        quote_ident(schema)
    );
    let Err(e) = sqlx::query(&ddl).execute(&mut *conn).await else {
        return Ok(());
    };
    let code = e
        .as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.to_string());
    Err(if code.as_deref() == Some("42501") {
        format!(
            "pg_trgm is installed, but the fuzzy name index is missing and this role may not \
             build it ({e}); open the store once as the owner of the nodes table, or have an \
             admin drop the extension to run the tsvector baseline"
        )
    } else {
        format!(
            "pg_trgm is installed (schema {schema}) but the fuzzy name index could not be built \
             ({e})"
        )
    })
}

/// Extensions `wicked-estate team provision --extensions` may install. The statement for each is
/// fixed here; nothing from the command line reaches the SQL text.
pub const PROVISIONABLE_EXTENSIONS: &[&str] = &["pg_trgm"];

/// What [`provision_extensions`] did for one extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionOutcome {
    pub extension: &'static str,
    /// The schema it is installed in.
    pub schema: String,
    /// It was already installed; nothing changed.
    pub already_installed: bool,
}

/// Install `extensions` (each one of [`PROVISIONABLE_EXTENSIONS`]) in the database at `url`, as
/// the role in `url` (D-5). Meant for an admin role, run outside the app: the app itself never
/// creates an extension, it only detects one when it opens ([`SearchMode`]). Opens one
/// connection and runs no store DDL.
pub fn provision_extensions(url: &str, extensions: &[&str]) -> Result<Vec<ProvisionOutcome>> {
    let mut wanted: Vec<&'static str> = Vec::new();
    for ext in extensions {
        let Some(known) = PROVISIONABLE_EXTENSIONS.iter().find(|k| **k == *ext) else {
            return Err(Error::Invalid(format!(
                "cannot provision extension {ext:?}: supported: {}",
                PROVISIONABLE_EXTENSIONS.join(", ")
            )));
        };
        if !wanted.contains(known) {
            wanted.push(known);
        }
    }
    if wanted.is_empty() {
        return Err(Error::Invalid(format!(
            "name an extension to provision: {}",
            PROVISIONABLE_EXTENSIONS.join(", ")
        )));
    }
    let scrub = |e: sqlx::Error| {
        let (kind, state) = classify_sqlx(&e);
        Error::storage_classified(
            kind,
            state.as_deref(),
            crate::scrub_spec(&e.to_string(), url),
        )
    };
    rt_block(async {
        use sqlx::Connection;
        let mut conn = sqlx::PgConnection::connect(url).await.map_err(scrub)?;
        let mut out = Vec::new();
        for ext in wanted {
            // Only pg_trgm is provisionable today; its statement is a constant.
            debug_assert_eq!(ext, "pg_trgm");
            if let Some(schema) = pg_trgm_schema(&mut conn).await.map_err(scrub)? {
                out.push(ProvisionOutcome {
                    extension: ext,
                    schema,
                    already_installed: true,
                });
                continue;
            }
            if let Err(e) = sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_trgm")
                .execute(&mut conn)
                .await
            {
                let denied = e
                    .as_database_error()
                    .and_then(|d| d.code())
                    .is_some_and(|c| c == "42501");
                return Err(if denied {
                    Error::Invalid(format!(
                        "this role may not install {ext}: run `team provision` as a superuser, or \
                         as a role with CREATE on this database (pg_trgm is a trusted extension \
                         on Postgres 13+) ({})",
                        crate::scrub_spec(&e.to_string(), url)
                    ))
                } else {
                    scrub(e)
                });
            }
            let schema = pg_trgm_schema(&mut conn)
                .await
                .map_err(scrub)?
                .ok_or_else(|| {
                    Error::Storage(format!("{ext} is not installed after CREATE EXTENSION"))
                })?;
            out.push(ProvisionOutcome {
                extension: ext,
                schema,
                already_installed: false,
            });
        }
        conn.close().await.map_err(scrub)?;
        Ok(out)
    })
}

/// Every DDL statement of a store, run in order by [`bring_up`] (split by [`split_ddl`]).
/// To add DDL, append an idempotent statement here (`IF NOT EXISTS` forms) and nowhere else:
/// its SHA-1 is its [`ddl_version`], so the change makes each store's next writable open run
/// this list once, under the per-schema advisory lock with the version re-checked inside it.
/// DDL anywhere else is not versioned: in `open` it would run on every open, and elsewhere in
/// a seed statement only when this list happens to change.
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS files (
  path    TEXT PRIMARY KEY,
  digest  TEXT NOT NULL DEFAULT '',
  git_sha TEXT
);

CREATE TABLE IF NOT EXISTS nodes (
  symbol                TEXT PRIMARY KEY,
  name                  TEXT NOT NULL,
  kind                  TEXT NOT NULL,
  language              TEXT NOT NULL,
  file                  TEXT NOT NULL DEFAULT '',
  data                  TEXT NOT NULL,
  description           TEXT,
  requirement           TEXT,
  requirement_validated BIGINT NOT NULL DEFAULT 0,
  requirement_validated_by TEXT,
  requirement_validated_at BIGINT,
  scope                 TEXT NOT NULL DEFAULT ''
);
-- Idempotent migration for DBs created before `scope` existed. MUST run BEFORE any index on
-- `scope` (DDL is split on semicolons, comment lines stripped first, executed in order): on a legacy nodes table the CREATE TABLE
-- is a no-op, so the column must be ADDed before `idx_nodes_scope_head` references it.
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS scope TEXT NOT NULL DEFAULT '';
-- A validated requirement must name WHO validated it, so the flag never travels alone. Added
-- independently of each other and of `scope`: on a legacy nodes table the CREATE TABLE above is a
-- no-op, so every column added after the original schema needs its own ADD.
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS requirement_validated_by TEXT;
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS requirement_validated_at BIGINT;
-- A name can be long (a knowledge chunk or a memory is its node's name), and a B-tree entry over
-- 2704 bytes fails the write. So no B-tree holds a whole name: exact-name lookups use a hash
-- index, and prefix lookups a B-tree over the name's first 256 characters. The full-name B-trees
-- of earlier builds are dropped (a store that holds no long name yet still has them).
DROP INDEX IF EXISTS idx_nodes_name;
DROP INDEX IF EXISTS idx_nodes_name_folded;
CREATE INDEX IF NOT EXISTS idx_nodes_name_hash ON nodes USING hash (name);
-- (#358, #577) Name-prefix lookups (`find_symbols_by_name_prefix`): a range over the ASCII-folded
-- name's head in byte order. The expression and collation must match the query's exactly for the
-- planner to use it, and a database created before this gets it on its next open.
CREATE INDEX IF NOT EXISTS idx_nodes_name_folded_head ON nodes ((left(translate(name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz'), 256)) COLLATE "C");
CREATE INDEX IF NOT EXISTS idx_nodes_kind ON nodes(kind);
CREATE INDEX IF NOT EXISTS idx_nodes_file ON nodes(file);
-- Scopes come from callers with no length cap, and a scope-prefix lookup is a range, so the
-- B-tree holds a scope's first 256 characters, in byte order whatever the database collation.
DROP INDEX IF EXISTS idx_nodes_scope;
CREATE INDEX IF NOT EXISTS idx_nodes_scope_head ON nodes ((left(scope, 256)) COLLATE "C");
-- X1 ranked text search: one tsvector per node over the fields SQLite's FTS5 table indexes (name,
-- signature, doc; never the rest of the JSON). Each field gets its own weight (A, B, C) so a phrase
-- can be held to one field, as FTS5 holds it to one column. ASCII punctuation (the class is
-- TOKEN_SPLIT below) becomes a space first, so `prompt_submit.py` is the tokens prompt, submit,
-- py, as FTS5's unicode61 splits it; Postgres' own parser would keep it as one file-name token.
-- Each field is capped so no node write can fail on tsvector's 1 MB limit (on its lexemes and
-- positions: at most 4 bytes per character of input, reached by distinct one-character words).
-- The name holds a knowledge chunk, note or memory whole, so it is read up to 200000 characters
-- (#745; 800 KB at worst). Signature and doc are read up to 10922 characters each (88 KB at worst
-- together), so a code node's three fields stay within tsvector's 16383 positions and a phrase
-- near the end of its doc keeps distinct positions. The JSON escape \u0000 (a NUL, which the TEXT
-- column holds but jsonb refuses anywhere in a document) is read as \uFFFD; the replacement keeps
-- the JSON valid whatever precedes it.
-- Postgres 16 cannot change a generated column's expression, so the column's name carries its
-- version: search_tsv (name read to 10922 characters) is dropped, with its GIN index, and
-- search_tsv2 added. Adding it rewrites an existing nodes table once, on the first writable open
-- after an upgrade, holding the table's lock until done.
ALTER TABLE nodes DROP COLUMN IF EXISTS search_tsv;
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS search_tsv2 tsvector GENERATED ALWAYS AS (
  setweight(to_tsvector('simple'::regconfig, regexp_replace(left(name, 200000), '[\x01-\x2f\x3a-\x40\x5b-\x60\x7b-\x7f]+', ' ', 'g')), 'A')
  || setweight(to_tsvector('simple'::regconfig, regexp_replace(left(COALESCE(replace(data, '\u0000', '\uFFFD')::jsonb->>'signature', ''), 10922), '[\x01-\x2f\x3a-\x40\x5b-\x60\x7b-\x7f]+', ' ', 'g')), 'B')
  || setweight(to_tsvector('simple'::regconfig, regexp_replace(left(COALESCE(replace(data, '\u0000', '\uFFFD')::jsonb->>'doc', ''), 10922), '[\x01-\x2f\x3a-\x40\x5b-\x60\x7b-\x7f]+', ' ', 'g')), 'C')
) STORED;
CREATE INDEX IF NOT EXISTS idx_nodes_search_tsv2 ON nodes USING GIN (search_tsv2);

-- Multi-file symbol contributions (M4 / Option A — wicked-estate#152), mirroring the SQLite
-- node_files table (see schema.sql there for the full rationale). One (symbol, file) row per
-- contributing file; `data` is the full Node JSON as THAT file's extraction produced it; `is_def`
-- is 0 for a declaration contribution (metadata.is_declaration truthy), 1 otherwise. The nodes row
-- is the DERIVED preferred contribution (is_def DESC, file ASC — definition wins, deterministic
-- tiebreak), never last-write-wins; remove_file deletes contributions and re-homes survivors.
CREATE TABLE IF NOT EXISTS node_files (
  symbol TEXT   NOT NULL,
  file   TEXT   NOT NULL,
  is_def BIGINT NOT NULL DEFAULT 1,
  data   TEXT   NOT NULL,
  PRIMARY KEY (symbol, file)
);
CREATE INDEX IF NOT EXISTS idx_node_files_file ON node_files(file);
-- Idempotent backfill for DBs created before node_files existed: seed one definition-preference
-- contribution per current node from the nodes projection. The NOT EXISTS guard makes this a
-- single-shot migration — any row in node_files (a fresh DB has none but also has no nodes)
-- disarms it, so it never duplicates or resurrects contributions on later opens.
INSERT INTO node_files(symbol, file, is_def, data)
  SELECT symbol, file,
         CASE WHEN COALESCE((data::jsonb->'metadata'->>'is_declaration')::boolean, false)
              THEN 0 ELSE 1 END,
         data
  FROM nodes
  WHERE NOT EXISTS (SELECT 1 FROM node_files)
ON CONFLICT (symbol, file) DO NOTHING;

-- M8/DoD-XA4: per-symbol live-node epoch. Postgres keys nodes on the symbol string and DELETEs the
-- node row on remove_file, so the epoch needs a dedicated table that SURVIVES remove_file (the
-- analogue of SQLite's symbols.gen/had_node columns on the append-only intern table). `had_node` is
-- the sticky "ever had a node" marker that separates a reuse-after-delete (bump) from a first-ever /
-- edge-only symbol getting its first node (no bump).
CREATE TABLE IF NOT EXISTS symbol_gen (
  symbol   TEXT PRIMARY KEY,
  gen      BIGINT NOT NULL DEFAULT 0,
  had_node BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS edges (
  source     TEXT NOT NULL,
  target     TEXT NOT NULL,
  kind       TEXT NOT NULL,
  confidence REAL NOT NULL,
  file       TEXT NOT NULL DEFAULT '',
  data       TEXT NOT NULL,
  PRIMARY KEY (source, target, kind)
);
CREATE INDEX IF NOT EXISTS idx_edges_target ON edges(target);
CREATE INDEX IF NOT EXISTS idx_edges_source ON edges(source);
CREATE INDEX IF NOT EXISTS idx_edges_file   ON edges(file);
-- Edge contributions (wicked-estate#543): one row per asserting file for a key asserted by more
-- than one file (sparse; see the SQLite schema.sql comment).
CREATE TABLE IF NOT EXISTS edge_files (
  source TEXT NOT NULL,
  target TEXT NOT NULL,
  kind   TEXT NOT NULL,
  file   TEXT NOT NULL,
  data   TEXT NOT NULL,
  PRIMARY KEY (source, target, kind, file)
);
CREATE INDEX IF NOT EXISTS idx_edge_files_file ON edge_files(file);

-- TS-S2A support plane (wicked_estate_core::support; docs/ENGINE-CONTRACT.md §3.4) — additive,
-- created on any older database by this same CREATE ... IF NOT EXISTS DDL on open. Mirrors the
-- SQLite tables, except that a fact is keyed by `fact_hash` (SHA-1 of the producer's opaque `fact_id`):
-- a btree index entry is capped at ~2.7 KB and a canonical flow fact can exceed it.
CREATE TABLE IF NOT EXISTS support_owners (
  producer   TEXT NOT NULL,
  snapshot   TEXT NOT NULL,
  generation BIGINT NOT NULL,
  PRIMARY KEY (producer, snapshot)
);
CREATE TABLE IF NOT EXISTS edge_supports (
  producer  TEXT NOT NULL,
  snapshot  TEXT NOT NULL,
  source    TEXT NOT NULL,
  target    TEXT NOT NULL,
  kind      TEXT NOT NULL,
  fact_hash TEXT NOT NULL,
  fact_id   TEXT NOT NULL,
  data      TEXT NOT NULL,
  PRIMARY KEY (producer, snapshot, source, target, kind, fact_hash)
);
CREATE INDEX IF NOT EXISTS idx_edge_supports_key ON edge_supports(source, target, kind);
CREATE TABLE IF NOT EXISTS edge_base (
  source TEXT NOT NULL,
  target TEXT NOT NULL,
  kind   TEXT NOT NULL,
  file   TEXT NOT NULL DEFAULT '',
  data   TEXT NOT NULL,
  PRIMARY KEY (source, target, kind)
);
CREATE INDEX IF NOT EXISTS idx_edge_base_file ON edge_base(file);

CREATE TABLE IF NOT EXISTS unresolved_refs (
  id       BIGSERIAL PRIMARY KEY,
  from_sym TEXT NOT NULL,
  raw_name TEXT NOT NULL,
  kind     TEXT NOT NULL,
  file     TEXT NOT NULL DEFAULT '',
  line     BIGINT NOT NULL DEFAULT 0,
  start_byte BIGINT NOT NULL DEFAULT 0,
  end_byte   BIGINT NOT NULL DEFAULT 0
);
-- Admissibility F-B: byte-exact site identity, additive on legacy tables (the CREATE above is
-- a no-op there, so each column needs its own ADD). DEFAULT 0 = unknown/synthetic (Span::ZERO);
-- pre-existing rows read back span-zero until their file is re-persisted — no data rewrite.
ALTER TABLE unresolved_refs ADD COLUMN IF NOT EXISTS start_byte BIGINT NOT NULL DEFAULT 0;
ALTER TABLE unresolved_refs ADD COLUMN IF NOT EXISTS end_byte BIGINT NOT NULL DEFAULT 0;
-- The name as written at a reference site: no length cap, matched whole only (hash, as nodes.name).
DROP INDEX IF EXISTS idx_unresolved_refs_name;
CREATE INDEX IF NOT EXISTS idx_unresolved_refs_name_hash ON unresolved_refs USING hash (raw_name);
CREATE INDEX IF NOT EXISTS idx_unresolved_refs_file ON unresolved_refs(file);
-- Path's reached-set unresolved count (estate#348) looks rows up by source symbol.
CREATE INDEX IF NOT EXISTS idx_unresolved_refs_from ON unresolved_refs(from_sym);

CREATE TABLE IF NOT EXISTS content (
  git_sha TEXT PRIMARY KEY,
  body    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS cache (
  key     TEXT   NOT NULL,
  version BIGINT NOT NULL,
  value   TEXT   NOT NULL,
  PRIMARY KEY (key, version)
);

CREATE TABLE IF NOT EXISTS meta (
  k TEXT PRIMARY KEY,
  v TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS changes (
  seq    BIGSERIAL PRIMARY KEY,
  op     TEXT   NOT NULL,
  target TEXT   NOT NULL,
  ts     BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW())::BIGINT
);

CREATE TABLE IF NOT EXISTS edge_history (
  archived_seq BIGSERIAL PRIMARY KEY,
  git_sha      TEXT NOT NULL DEFAULT '',
  file         TEXT NOT NULL,
  edge_json    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_edge_history_file ON edge_history(file);

-- Annotation store: external agents/tools/humans tag any indexed symbol with typed metadata.
-- Mirrors SqliteStore's `annotations` table, but `node_sym` is the TEXT symbol id (FK → nodes.symbol)
-- since Postgres does not intern symbols to integer sids. `type` is a plain string discriminator
-- (NO enum): a known convention OR an arbitrary custom type — stored/queried identically
-- (rules-as-DATA). Evidence envelope (additive): `source_type` (what KIND of source), `extraction_method`
-- (by what method), `last_verified` (freshness clock, Unix-seconds; distinct from `ts` write-time;
-- 0 = never verified). Defaults match the struct ('unspecified' / 'manual' / 0).
CREATE TABLE IF NOT EXISTS annotations (
  id                BIGSERIAL PRIMARY KEY,
  node_sym          TEXT    NOT NULL,
  key               TEXT    NOT NULL,
  value             TEXT    NOT NULL,
  confidence        REAL    NOT NULL DEFAULT 1.0,
  provenance        TEXT    NOT NULL DEFAULT '',
  author            TEXT    NOT NULL DEFAULT '',
  ts                BIGINT  NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW())::BIGINT,
  "type"            TEXT    NOT NULL DEFAULT 'note',
  source_type       TEXT    NOT NULL DEFAULT 'unspecified',
  extraction_method TEXT    NOT NULL DEFAULT 'manual',
  last_verified     BIGINT  NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_annotations_node ON annotations(node_sym);
-- Annotation keys and types are free text (`wicked-estate annotate --key`), matched whole only.
DROP INDEX IF EXISTS idx_annotations_key;
DROP INDEX IF EXISTS idx_annotations_type;
CREATE INDEX IF NOT EXISTS idx_annotations_key_hash  ON annotations USING hash (key);
CREATE INDEX IF NOT EXISTS idx_annotations_type_hash ON annotations USING hash ("type");
CREATE INDEX IF NOT EXISTS idx_annotations_last_verified ON annotations(last_verified);

-- Embeddings (C2 phase 1, no extension): one vector per symbol, packed exactly as SQLite's
-- `embeddings` table packs it (`vec` = `dim` little-endian f32s), so a local store's rows copy
-- across unchanged. `nearest` scores them in Rust, as SQLite does; there is no vector index.
CREATE TABLE IF NOT EXISTS embeddings (
  symbol TEXT   PRIMARY KEY,
  dim    BIGINT NOT NULL,
  vec    BYTEA  NOT NULL
);
"#;

// ── PostgresStore ─────────────────────────────────────────────────────────────

/// Postgres-backed graph store. Satisfies [`GraphRead`] + [`GraphWrite`] (and therefore
/// [`GraphStore`]).  Connects via `sqlx::PgPool`; every method blocks on the async layer
/// using [`rt_block`].
///
/// **Batch atomicity (locked decision #8):** `begin_batch`/`commit_batch` map to ONE real
/// Postgres transaction at `READ COMMITTED`. While a batch is open, every statement issued
/// through this store rides that transaction (reads included — the resolver's `SymbolIndex`
/// lookups must see the nodes written earlier in the same batch, exactly as they do on the
/// single-connection SQLite store). Concurrent readers on other connections therefore see
/// either the pre-batch state or the full committed batch — never a partial batch (the
/// torn-read bug this replaced: `shared_writers: true` with per-statement auto-commit).
pub struct PostgresStore {
    /// The process's pool for this store's URL ([`shared_pool`]), shared with every other store
    /// on that URL.
    pool: sqlx::PgPool,
    /// The whole `search_path` of every statement ([`store_search_path`]).
    search_path: String,
    /// Opened with [`PostgresStore::open_readonly`]: every session and batch is read-only.
    read_only: bool,
    /// The last [`PostgresStore::redaction_pending`] answer and when it was read.
    redaction_guard: std::sync::Mutex<Option<(std::time::Instant, bool)>>,
    /// The open batch transaction (`begin_batch` → `commit_batch`), if any. Behind a `Mutex`
    /// only because `GraphRead` methods take `&self` and must also ride the transaction;
    /// the store follows the single-writer contract, so the lock is uncontended. Dropping
    /// the store mid-batch rolls the transaction back (sqlx `Transaction` drop semantics).
    batch: std::sync::Mutex<Option<sqlx::Transaction<'static, sqlx::Postgres>>>,
    /// The thread whose [`PostgresStore::read_snapshot`] transaction is in the batch slot (`None`
    /// when the slot holds a batch, which `&mut self` owns). Only that thread's statements ride
    /// it; another thread sharing the handle reads on pooled connections. Locked after `batch`.
    snapshot_owner: std::sync::Mutex<Option<std::thread::ThreadId>>,
    history_enabled: bool,
    /// Detected once, at open (D-5); see [`SearchMode`].
    search_mode: SearchMode,
}

/// One thread's read snapshot in a store's batch slot ([`PostgresStore::read_snapshot`]). It
/// takes the transaction out on every exit; an unwinding exit drops it, which rolls it back and
/// returns the connection inside the process runtime. It takes only a transaction its own thread
/// still owns: once this snapshot has left the slot, another thread may begin one there, and that
/// one is not this guard's to end.
struct SnapshotSlot<'a>(&'a PostgresStore);

impl SnapshotSlot<'_> {
    fn take(&mut self) -> Option<sqlx::Transaction<'static, sqlx::Postgres>> {
        let mut slot = self
            .0
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut owner = self
            .0
            .snapshot_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *owner != Some(std::thread::current().id()) {
            return None;
        }
        *owner = None;
        slot.take()
    }
}

impl Drop for SnapshotSlot<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.take() {
            let _rt = global_rt().enter();
            drop(tx);
        }
    }
}

/// Connection handle resolved per method call: the open batch transaction when one exists,
/// else a plain pooled connection (per-statement auto-commit — the pre-batch behavior).
enum ConnHandle<'s> {
    /// A batch is open — statements join the single batch transaction (locked decision #8).
    Tx(std::sync::MutexGuard<'s, Option<sqlx::Transaction<'static, sqlx::Postgres>>>),
    /// No batch — a pooled connection, each statement auto-commits. `Option` only so the
    /// manual `Drop` below can move it out; it is `Some` for the handle's entire life.
    Pooled(Option<sqlx::pool::PoolConnection<sqlx::Postgres>>),
}

impl ConnHandle<'_> {
    /// The `PgConnection` to execute on. For `Tx` this is the transaction's connection.
    fn as_conn(&mut self) -> &mut sqlx::PgConnection {
        match self {
            // `Tx` is only constructed when the Option is Some (see `PostgresStore::conn`),
            // and `commit_batch` can't run while a handle is live (single-writer contract).
            ConnHandle::Tx(guard) => guard
                .as_mut()
                .map(|tx| &mut **tx)
                .expect("ConnHandle::Tx constructed from Some"),
            ConnHandle::Pooled(conn) => conn.as_mut().expect("Pooled is Some until drop"),
        }
    }
}

impl Drop for ConnHandle<'_> {
    fn drop(&mut self) {
        // Returning a `PoolConnection` to the pool spawns a task and PANICS outside a Tokio
        // context ("this functionality requires a Tokio context"). `GraphStore` is a sync
        // trait, so handles routinely die on plain threads — enter the process-wide runtime
        // for the release. (No-op cost when already inside one: enter() is a thread-local set.)
        if let ConnHandle::Pooled(opt) = self {
            if let Some(conn) = opt.take() {
                let _rt = global_rt().enter();
                drop(conn);
            }
        }
    }
}

impl PostgresStore {
    /// True while a batch (explicit or implicit) is open on this handle.
    fn batch_open(&mut self) -> bool {
        self.batch
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Run `f` inside a transaction of its own when no batch is open (TS-S2A). The support lock is
    /// transaction-scoped, so an unbatched base-plane write would otherwise hold it only for the
    /// one statement that takes it — and a replacement could interleave between that writer's
    /// support check and its write. With a batch open, `f` simply joins it. On error the implicit
    /// transaction is dropped, which rolls it back. Every write method runs through here when no
    /// batch is open, so every write commits through `commit_batch` with its `data_version`
    /// bump (C4); the response cache (`cache_put`) is the one write that does not: it is derived
    /// data, keyed by `graph_version`.
    fn in_implicit_batch<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let open = self
            .batch
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if open {
            return f(self);
        }
        self.begin_batch()?;
        match f(self) {
            Ok(v) => {
                self.commit_batch()?;
                Ok(v)
            }
            Err(e) => {
                let tx = self
                    .batch
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(tx) = tx {
                    // Report the ORIGINAL error even if the rollback itself fails.
                    if let Err(rollback) = rt_block(tx.rollback()) {
                        return Err(e.with_note(format!(
                            "rolling the implicit transaction back also failed ({rollback})"
                        )));
                    }
                }
                Err(e)
            }
        }
    }

    /// Open (or create) the store in `schema` of the team database at `url` (writable).
    ///
    /// The schema is brought up to [`SCHEMA`] by [`bring_up`]'s path (no DDL when current; else
    /// the schema if absent, the DDL, the initial `graph_version=0` row, both redaction epochs on
    /// an empty store (B4, as `SqliteStore` does) and the DDL version, under the per-schema
    /// advisory lock). With `pg_trgm` installed and the store's fuzzy name index missing, the same
    /// lock builds it ([`create_trgm_index_if_needed`]).
    pub fn open(url: &str, schema: &crate::PgSchema) -> Result<Self> {
        let trgm_err = |e: String| Error::Storage(crate::scrub_spec(&e, url));
        // D-5: the text search mode is fixed here, for the life of this store.
        let (pool, search_mode) = bring_up_with(
            url,
            schema,
            &store_ddl(),
            async |conn| trgm_state(conn).await.map_err(trgm_err),
            |trgm| match trgm {
                Trgm::Absent => Some(SearchMode::Tsvector),
                Trgm::Indexed(ext) => Some(SearchMode::TsvectorTrgm {
                    schema: ext.clone(),
                }),
                Trgm::Unindexed(_) => None,
            },
            async |conn, trgm| match trgm {
                Trgm::Absent => Ok(SearchMode::Tsvector),
                Trgm::Indexed(ext) | Trgm::Unindexed(ext) => {
                    create_trgm_index_if_needed(conn, &ext)
                        .await
                        .map_err(trgm_err)?;
                    Ok(SearchMode::TsvectorTrgm { schema: ext })
                }
            },
        )?;
        let search_path = store_search_path(schema);
        let mut store = Self::with_pool(pool, search_path, false);
        store.history_enabled = store.meta_get("history_enabled")?.is_some_and(|v| v == "1");
        store.search_mode = search_mode;
        Ok(store)
    }

    /// Open the existing store in `schema` read-only (A5): no DDL, no schema creation, no meta
    /// write, and every session and batch is a read-only transaction, so a write fails at the
    /// server. A schema that lacks any store table is refused; it is never created here. So is a
    /// store not at this build's DDL ([`ddl_version`] of [`SCHEMA`] in `meta`, absent or different):
    /// this build's statements may read a column it lacks (X1's `search_tsv2`), and a read-only
    /// open cannot add it. One writable open by this build brings the store up to date. The
    /// session flag is the app's own guard; a read-only database role is the deployment's.
    pub fn open_readonly(url: &str, schema: &crate::PgSchema) -> Result<Self> {
        let pool = shared_pool(url)?;
        let mut store = Self::with_pool(pool, store_search_path(schema), true);
        // The tables themselves (ordinary or partitioned), looked up in the schema by name: a
        // view, an index or a temporary table of the same name is not the store's table.
        let missing: Vec<String> = {
            let mut h = store.conn()?;
            rt_block(async {
                let rows = sqlx::query(
                    "SELECT t FROM unnest($1::text[]) AS t WHERE NOT EXISTS ( \
                       SELECT 1 FROM pg_catalog.pg_class c \
                       JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                       WHERE n.nspname = $2 AND c.relname = t AND c.relkind IN ('r', 'p'))",
                )
                .bind(STORE_TABLES)
                .bind(schema.name())
                .fetch_all(h.as_conn())
                .await?;
                rows.iter()
                    .map(|r| r.try_get::<String, _>("t"))
                    .collect::<std::result::Result<Vec<_>, _>>()
            })
            .map_err(st)?
        };
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "Postgres schema {} holds no complete estate store (missing: {}); a read-only \
                 open never creates one, a writable open does",
                schema.name(),
                missing.join(", ")
            )));
        }
        let version = ddl_version(SCHEMA);
        let recorded = store.meta_get(SCHEMA_DDL_KEY)?;
        if recorded.as_deref() != Some(version.as_str()) {
            let short = |v: &str| v.chars().take(12).collect::<String>();
            return Err(Error::Invalid(format!(
                "Postgres schema {} is not at this build's DDL (recorded: {}; this build: {}), and \
                 a read-only open runs no DDL; one writable open by this build (for example \
                 `wicked-estate stats` on this store) brings the store up to date",
                schema.name(),
                recorded
                    .as_deref()
                    .map_or_else(|| "none".to_string(), short),
                short(&version)
            )));
        }
        store.history_enabled = store.meta_get("history_enabled")?.is_some_and(|v| v == "1");
        // D-5, detection only: with no fuzzy name index yet (a writable open builds it), this
        // store runs, and reports, the tsvector baseline.
        let trgm = {
            let mut h = store.conn()?;
            rt_block(trgm_state(h.as_conn()))
                .map_err(|e| Error::Storage(crate::scrub_spec(&e, url)))?
        };
        store.search_mode = match trgm {
            Trgm::Indexed(ext) => SearchMode::TsvectorTrgm { schema: ext },
            Trgm::Absent | Trgm::Unindexed(_) => SearchMode::Tsvector,
        };
        Ok(store)
    }

    fn with_pool(pool: sqlx::PgPool, search_path: String, read_only: bool) -> Self {
        Self {
            pool,
            search_path,
            read_only,
            redaction_guard: std::sync::Mutex::new(None),
            batch: std::sync::Mutex::new(None),
            snapshot_owner: std::sync::Mutex::new(None),
            history_enabled: false,
            search_mode: SearchMode::Tsvector,
        }
    }

    /// True while this store holds a code graph written before the current redaction policy
    /// (#405): an indexed root or file is recorded and `redaction_epoch` is absent or older than
    /// this build's. Same rule as `SqliteStore::redaction_pending`, re-read at most every
    /// [`REDACTION_RECHECK`]. A store that cannot be read is reported pending: its text is not
    /// known to be clean.
    pub fn redaction_pending(&self) -> bool {
        let mut guard = self
            .redaction_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, pending)) = *guard {
            if at.elapsed() < REDACTION_RECHECK {
                return pending;
            }
        }
        use wicked_estate_core::redact::{REDACTION_EPOCH, REDACTION_EPOCH_KEY};
        let read = || -> Result<bool> {
            let code_graph = self.meta_get("indexed_root")?.is_some() || {
                let mut h = self.conn()?;
                rt_block(sqlx::query("SELECT EXISTS(SELECT 1 FROM files)").fetch_one(h.as_conn()))
                    .map_err(st)?
                    .try_get::<bool, _>(0)
                    .map_err(st)?
            };
            let current = self
                .meta_get(REDACTION_EPOCH_KEY)?
                .and_then(|v| v.parse::<u32>().ok())
                .is_some_and(|e| e >= REDACTION_EPOCH);
            Ok(code_graph && !current)
        };
        let pending = read().unwrap_or(true);
        *guard = Some((std::time::Instant::now(), pending));
        pending
    }

    /// Run `f` on ONE read snapshot (A4, wicked-garden#1652): a `REPEATABLE READ, READ ONLY`
    /// transaction placed in the batch slot, so every statement `f`'s reads make on this thread
    /// rides it and sees the store as of its first statement, whatever another connection commits
    /// meanwhile. The slot's lock is never held while `f` runs (each method takes it per statement:
    /// acquire late, drop early), and the transaction leaves the slot when `f` returns or unwinds,
    /// so the store never keeps reading an old snapshot.
    ///
    /// Inside an open batch, or inside this thread's own snapshot, `f` simply runs in it; a batch
    /// is `READ COMMITTED`, so there `f` sees what other connections commit. While another thread
    /// sharing this handle holds a snapshot, the call is refused (give each thread its own handle)
    /// and that thread's plain reads use pooled connections, never the snapshot.
    pub fn read_snapshot<R>(&self, f: impl FnOnce(&Self) -> R) -> Result<R> {
        let Some(mut slot) = self.begin_snapshot()? else {
            return Ok(f(self));
        };
        let r = f(self);
        if let Some(tx) = slot.take() {
            rt_block(tx.commit()).map_err(st)?;
        }
        Ok(r)
    }

    /// Begin this thread's snapshot in the batch slot, or `None` when `f` runs in the slot's
    /// open batch or this thread's own snapshot; refused while another thread holds one.
    fn begin_snapshot(&self) -> Result<Option<SnapshotSlot<'_>>> {
        let me = std::thread::current().id();
        let mut slot = self
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            let owner = *self
                .snapshot_owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if owner.is_some_and(|t| t != me) {
                return Err(Error::Invalid(
                    "this store handle's read snapshot is held by another thread; give each \
                     thread its own handle"
                        .into(),
                ));
            }
            return Ok(None);
        }
        // Begun under the slot lock, so two threads never both find it empty.
        let tx = rt_block(async {
            let mut tx = self.pool.begin().await?;
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                .execute(&mut *tx)
                .await?;
            // This begin runs no session_setup, so the statement bound is set here too: the
            // pooled session's own may be another store's.
            sqlx::query(concat!(
                "SELECT set_config('search_path', $1, true), set_config('statement_timeout', ",
                statement_timeout_value!("$2"),
                ", true) FROM pg_catalog.pg_settings s WHERE s.name = 'statement_timeout'"
            ))
            .bind(&self.search_path)
            .bind(statement_timeout_for(self.read_only))
            .execute(&mut *tx)
            .await?;
            Ok::<_, sqlx::Error>(tx)
        })
        .map_err(st)?;
        *slot = Some(tx);
        *self
            .snapshot_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(me);
        Ok(Some(SnapshotSlot(self)))
    }

    /// The text search mode this store detected when it opened (D-5).
    pub fn search_mode(&self) -> &SearchMode {
        &self.search_mode
    }

    /// Resolve the connection every statement in the calling method executes on: the open
    /// batch transaction when one exists, else a pooled connection.
    ///
    /// The handle holds the batch lock (or a pooled connection) until dropped, so a method
    /// MUST NOT call another `self` method while its handle is alive — acquire late, drop
    /// early. All in-tree callers follow this (each method acquires exactly one handle).
    fn conn(&self) -> Result<ConnHandle<'_>> {
        let guard = self
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A batch (no snapshot owner) or this thread's own snapshot; another thread's snapshot is
        // not this statement's.
        let mine = || {
            self.snapshot_owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none_or(|t| t == std::thread::current().id())
        };
        if guard.is_some() && mine() {
            return Ok(ConnHandle::Tx(guard));
        }
        drop(guard);
        // Acquired and pointed at this store in one future, so a failed setup drops the
        // connection inside the runtime.
        let conn = rt_block(async {
            let mut conn = self.pool.acquire().await?;
            session_setup(&mut conn, &self.search_path, self.read_only).await?;
            Ok::<_, sqlx::Error>(conn)
        })
        .map_err(st)?;
        Ok(ConnHandle::Pooled(Some(conn)))
    }

    // ── meta helpers ────────────────────────────────────────────────────────

    /// Read an arbitrary string value from the `meta` table. Returns `None` when absent.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let mut h = self.conn()?;
        rt_block(async {
            let row: Option<sqlx::postgres::PgRow> = sqlx::query("SELECT v FROM meta WHERE k = $1")
                .bind(key)
                .fetch_optional(h.as_conn())
                .await?;
            Ok::<Option<String>, sqlx::Error>(row.and_then(|r| r.try_get("v").ok()))
        })
        .map_err(st)
    }

    /// Write an arbitrary string value to the `meta` table (insert or replace).
    pub fn meta_set(&mut self, key: &str, value: &str) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.meta_set(key, value));
        }
        let value = &*wicked_estate_core::redact::scrub(value);
        let mut h = self.conn()?;
        rt_block(
            sqlx::query(
                "INSERT INTO meta(k, v) VALUES($1, $2) \
                 ON CONFLICT(k) DO UPDATE SET v = EXCLUDED.v",
            )
            .bind(key)
            .bind(value)
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    /// Current graph version (integer stored in `meta`).
    fn graph_version(&self) -> Result<i64> {
        let v = self
            .meta_get("graph_version")?
            .unwrap_or_else(|| "0".to_string());
        v.parse::<i64>().map_err(st)
    }

    /// Increment the graph version. All cache entries at prior versions become stale.
    pub fn bump_version(&mut self) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.bump_version());
        }
        let mut h = self.conn()?;
        rt_block(
            sqlx::query("UPDATE meta SET v = (v::BIGINT + 1)::TEXT WHERE k = 'graph_version'")
                .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    /// C4: a value that moves whenever a write to this store commits, from any connection: the
    /// `data_version` row of `meta`, bumped by `commit_batch` as the last statement of every
    /// write transaction (every write method runs in one, [`Self::in_implicit_batch`]). A reader
    /// compares it before and after a multi-step read, as with SQLite's `PRAGMA data_version`.
    /// Unlike SQLite's, it also moves on this connection's own commits: that only makes such a
    /// reader read again. `0` on a store no write has committed to since this build.
    pub fn data_version(&self) -> Result<u64> {
        match self.meta_get("data_version")? {
            None => Ok(0),
            Some(v) => v
                .parse::<u64>()
                .map_err(|e| Error::Storage(format!("data_version {v:?}: {e}"))),
        }
    }

    // ── cache helpers ────────────────────────────────────────────────────────

    /// Return the cached value for `key` only if stored at the current graph version.
    pub fn cache_get(&self, key: &str) -> Result<Option<String>> {
        // #405: a cached answer of a store pending redaction may carry secret text (as
        // `SqliteStore::cache_get`). Takes and releases its own handles, like graph_version.
        if self.redaction_pending() {
            return Ok(None);
        }
        // graph_version acquires (and releases) its own handle — must complete before ours.
        let ver = self.graph_version()?;
        let mut h = self.conn()?;
        rt_block(async {
            let row: Option<sqlx::postgres::PgRow> =
                sqlx::query("SELECT value FROM cache WHERE key = $1 AND version = $2")
                    .bind(key)
                    .bind(ver)
                    .fetch_optional(h.as_conn())
                    .await?;
            Ok::<Option<String>, sqlx::Error>(row.and_then(|r| r.try_get("value").ok()))
        })
        .map_err(st)
    }

    /// Store `value` for `key` at the current graph version.
    pub fn cache_put(&mut self, key: &str, value: &str) -> Result<()> {
        let value = &*wicked_estate_core::redact::scrub(value);
        // graph_version acquires (and releases) its own handle — must complete before ours.
        let ver = self.graph_version()?;
        let mut h = self.conn()?;
        rt_block(
            sqlx::query(
                "INSERT INTO cache(key, version, value) VALUES($1, $2, $3) \
                 ON CONFLICT(key, version) DO UPDATE SET value = EXCLUDED.value",
            )
            .bind(key)
            .bind(ver)
            .bind(value)
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    /// Enable or disable edge-history archival (default: `false`).
    pub fn set_history_enabled(&mut self, on: bool) -> Result<()> {
        self.history_enabled = on;
        self.meta_set("history_enabled", if on { "1" } else { "0" })?;
        Ok(())
    }

    /// Every parked `Imports` row whose written specifier is relative (`./` / `../`, possibly
    /// quoted) — one kind-scoped SQL pass, relative-spec check in Rust. Backs the trait method
    /// of the same name on `GraphStoreMutExt` (the back-fill candidate fetch, wicked-estate#141).
    pub fn parked_relative_import_refs(&self) -> Result<Vec<UnresolvedRef>> {
        use wicked_estate_core::{EdgeKind, Location, Span};
        let kind_json = serde_json::to_string(&EdgeKind::Imports)?;
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query(
                "SELECT from_sym, raw_name, kind, file, line, start_byte, end_byte \
                 FROM unresolved_refs WHERE kind = $1",
            )
            .bind(&kind_json)
            .fetch_all(h.as_conn())
            .await?;
            let mut out = Vec::new();
            for row in rows {
                let raw_name: String = row.try_get("raw_name")?;
                if !crate::is_relative_import_spec(&raw_name) {
                    continue;
                }
                let from_sym: String = row.try_get("from_sym")?;
                let kind_json: String = row.try_get("kind")?;
                let file: String = row.try_get("file")?;
                let line: i64 = row.try_get("line")?;
                let start_byte: i64 = row.try_get("start_byte")?;
                let end_byte: i64 = row.try_get("end_byte")?;
                let kind = serde_json::from_str(&kind_json)
                    .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
                // Same reconstruction as unresolved_refs_for_name: persisted site columns only.
                let location = Location::new(
                    file,
                    Span {
                        start_line: line as u32,
                        start_byte: start_byte as u32,
                        end_byte: end_byte as u32,
                        start_col: 0,
                        end_line: 0,
                        end_col: 0,
                    },
                );
                out.push(UnresolvedRef {
                    from: SymbolId(from_sym),
                    raw_name,
                    kind,
                    location,
                    hints: Default::default(),
                });
            }
            Ok::<Vec<UnresolvedRef>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    /// Delete unresolved rows by persisted site identity (all 7 columns
    /// `upsert_unresolved_refs` writes; `from_sym` is stored as TEXT on this backend). Returns
    /// rows deleted. Backs the trait method of the same name on `GraphStoreMutExt`.
    pub fn delete_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> Result<usize> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.delete_unresolved_refs(refs));
        }
        let mut h = self.conn()?;
        let mut deleted = 0usize;
        for r in refs {
            let kind = serde_json::to_string(&r.kind)?;
            let res = rt_block(
                sqlx::query(
                    "DELETE FROM unresolved_refs \
                     WHERE from_sym = $1 AND raw_name = $2 AND kind = $3 AND file = $4 \
                       AND line = $5 AND start_byte = $6 AND end_byte = $7",
                )
                .bind(&r.from.0)
                .bind(&r.raw_name)
                .bind(&kind)
                .bind(&r.location.file)
                .bind(r.location.span.start_line as i64)
                .bind(r.location.span.start_byte as i64)
                .bind(r.location.span.end_byte as i64)
                .execute(h.as_conn()),
            )
            .map_err(st)?;
            deleted += res.rows_affected() as usize;
        }
        Ok(deleted)
    }

    // ── recursive CTE traversal ──────────────────────────────────────────────

    fn cte_reach(
        &self,
        start: &SymbolId,
        dir: Direction,
        spec: &TraversalSpec,
    ) -> Result<(BTreeMap<String, u32>, bool)> {
        let (match_col, advance_col) = match dir {
            Direction::Dependents => ("target", "source"),
            Direction::Dependencies => ("source", "target"),
            Direction::Both => unreachable!("Both handled in traverse()"),
        };

        let kind_filter = if spec.edge_kinds.is_empty() {
            String::new()
        } else {
            let list = spec
                .edge_kinds
                .iter()
                .map(|k| {
                    let s = serde_json::to_string(k).unwrap_or_default();
                    format!("'{}'", s.replace('\'', "''"))
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("AND e.kind IN ({list})")
        };

        // Postgres WITH RECURSIVE on TEXT columns directly (no integer interning needed).
        //
        // Second leg of the compound SELECT = the DEPTH-HORIZON existence probe
        // (wicked-estate#190). `frontier` is the set of nodes whose MIN depth is exactly
        // `max_depth` — the nodes the bounded recursion declined to expand. If any qualifying edge
        // leaves one of them toward a node the walk never visited, the horizon cut the result.
        // `LIMIT 1` keeps it an existence test and `frontier` carries the same node budget, so the
        // probe is bounded by `max_nodes`. The recursion is NOT widened to max_depth+1 and no
        // beyond-horizon row is returned (bounded-traversal invariant); `walk` is MATERIALIZED so
        // the recursion runs ONCE for both legs. The probe row is tagged `horizon = 1` and carries
        // a sentinel id the row loop discards.
        let sql = format!(
            "WITH RECURSIVE walk(id, depth) AS (
                 SELECT $1::TEXT, 0
                 UNION
                 SELECT e.{advance_col}, walk.depth + 1
                   FROM edges e JOIN walk ON e.{match_col} = walk.id
                  WHERE walk.depth < $2 AND e.confidence >= $3 {kind_filter}
             ),
             mins AS MATERIALIZED (
                 SELECT id, MIN(depth) AS d FROM walk GROUP BY id
             ),
             frontier AS (SELECT id FROM mins WHERE d = $2 LIMIT $4)
             SELECT id, d AS min_depth, 0 AS horizon FROM (
                 SELECT id, d FROM mins WHERE id <> $1 ORDER BY d, id LIMIT $4) ranked
             UNION ALL
             SELECT ''::TEXT, 0, 1 FROM (
                 SELECT 1 FROM edges e JOIN frontier f ON e.{match_col} = f.id
                  WHERE e.confidence >= $3 {kind_filter}
                    AND e.{advance_col} NOT IN (SELECT id FROM mins)
                  LIMIT 1) probe"
        );

        // Fetch max_nodes + 1 rows so we can distinguish "exactly max_nodes reachable" from
        // "truncated" — if we get more than max_nodes back, the result was cut.
        let mut h = self.conn()?;
        let rows = rt_block(async {
            sqlx::query(&sql)
                .bind(&start.0)
                .bind(spec.max_depth as i64)
                .bind(spec.min_confidence as f64)
                .bind((spec.max_nodes as i64) + 1)
                .fetch_all(h.as_conn())
                .await
        })
        .map_err(st)?;

        let mut out = BTreeMap::new();
        let mut depth_horizon_reached = false;
        for row in rows {
            let horizon: i32 = row.try_get("horizon").map_err(st)?;
            if horizon != 0 {
                depth_horizon_reached = true;
                continue;
            }
            let id: String = row.try_get("id").map_err(st)?;
            let depth: i32 = row.try_get("min_depth").map_err(st)?;
            out.insert(id, depth as u32);
        }
        Ok((out, depth_horizon_reached))
    }

    /// Hard-delete nodes by symbol id, plus their embeddings and every edge incident on them.
    /// Atomic (transaction): all deletes commit together or none. (On PG `edges.source/target` are
    /// the symbol strings directly, so no sid indirection is needed.) Returns the number of node
    /// rows removed.
    pub fn remove_nodes(&mut self, ids: &[SymbolId]) -> Result<usize> {
        // Before the guard: removing nothing is no write and moves no data_version.
        if ids.is_empty() {
            return Ok(0);
        }
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.remove_nodes(ids));
        }
        let syms: Vec<String> = ids.iter().map(|i| i.0.clone()).collect();
        let mut h = self.conn()?;
        let n = rt_block(async {
            // `Connection::begin` on the handle's connection: a real transaction when no batch
            // is open, an automatic SAVEPOINT when called inside an open batch transaction —
            // so the two deletes stay atomic in both modes without double-BEGIN errors.
            use sqlx::Connection;
            let mut tx = h.as_conn().begin().await?;
            sqlx::query("DELETE FROM edges WHERE source = ANY($1) OR target = ANY($1)")
                .bind(&syms)
                .execute(&mut *tx)
                .await?;
            // TS-S2A: erasure is total — support facts and base contributions naming the symbols
            // go too (support is otherwise never deleted outside `replace_edge_supports`).
            sqlx::query("DELETE FROM edge_supports WHERE source = ANY($1) OR target = ANY($1)")
                .bind(&syms)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM edge_base WHERE source = ANY($1) OR target = ANY($1)")
                .bind(&syms)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM edge_files WHERE source = ANY($1) OR target = ANY($1)")
                .bind(&syms)
                .execute(&mut *tx)
                .await?;
            // Erasure removes the symbols' contribution records too (wicked-estate#152).
            sqlx::query("DELETE FROM node_files WHERE symbol = ANY($1)")
                .bind(&syms)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM embeddings WHERE symbol = ANY($1)")
                .bind(&syms)
                .execute(&mut *tx)
                .await?;
            let res = sqlx::query("DELETE FROM nodes WHERE symbol = ANY($1)")
                .bind(&syms)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok::<u64, sqlx::Error>(res.rows_affected())
        })
        .map_err(st)?;
        Ok(n as usize)
    }

    // ── Embeddings (C2 phase 1: no extension, same rows and scoring as SqliteStore) ──────────
    //
    // `nearest` is a brute-force scan: it pulls every stored vector of the query's dimension
    // over the network and scores it in Rust with SqliteStore's cosine, so both backends rank
    // identically. Shipped recall does not reach it: knowledge and memory call `nearest` only
    // with a semantic embedder (or an explicit VectorOnly memory recall), and no release build
    // enables one. A pgvector index is the optional phase 2 (scope item C3).

    /// Store (or replace) the embedding vector for `symbol`, as [`SqliteStore::set_embedding`]
    /// does: `vec` must be non-empty, and it is stored as `dim` little-endian f32s. Rides the open
    /// batch, so a rolled-back batch discards it.
    ///
    /// [`SqliteStore::set_embedding`]: crate::SqliteStore::set_embedding
    pub fn set_embedding(&mut self, symbol: &SymbolId, vec: &[f32]) -> Result<()> {
        if vec.is_empty() {
            return Err(Error::Invalid("embedding vector must be non-empty".into()));
        }
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.set_embedding(symbol, vec));
        }
        let blob: Vec<u8> = vec.iter().flat_map(|f| f.to_le_bytes()).collect();
        let mut h = self.conn()?;
        rt_block(
            sqlx::query(
                "INSERT INTO embeddings(symbol, dim, vec) VALUES($1, $2, $3) \
                 ON CONFLICT (symbol) DO UPDATE SET dim = EXCLUDED.dim, vec = EXCLUDED.vec",
            )
            .bind(&symbol.0)
            .bind(vec.len() as i64)
            .bind(blob)
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    /// The `k` nearest symbols to `query` by cosine similarity, highest first, ties by symbol:
    /// the same answer as [`SqliteStore::nearest`] on the same rows. A vector of another
    /// dimension is skipped, as SQLite skips it (the `WHERE dim` filter keeps it off the wire),
    /// and so is a row whose byte length disagrees with its `dim`.
    ///
    /// [`SqliteStore::nearest`]: crate::SqliteStore::nearest
    pub fn nearest(&self, query: &[f32], k: usize) -> Result<Vec<(SymbolId, f32)>> {
        use crate::sqlite::{cosine_similarity, l2_norm};
        if query.is_empty() || k == 0 {
            return Ok(vec![]);
        }
        let q_norm = l2_norm(query);
        if q_norm == 0.0 {
            return Ok(vec![]);
        }
        let dim = query.len();
        let rows = {
            let mut h = self.conn()?;
            rt_block(
                sqlx::query("SELECT symbol, vec FROM embeddings WHERE dim = $1")
                    .bind(dim as i64)
                    .fetch_all(h.as_conn()),
            )
            .map_err(st)?
        };
        let mut scored: Vec<(SymbolId, f32)> = Vec::with_capacity(rows.len());
        for row in &rows {
            let blob: Vec<u8> = row.try_get("vec").map_err(st)?;
            let Some(stored) = decode_embedding(dim, &blob) else {
                continue; // corrupt blob: skipped, as SQLite skips it
            };
            let sym: String = row.try_get("symbol").map_err(st)?;
            let sim = cosine_similarity(query, &stored, q_norm);
            scored.push((SymbolId(sym), sim));
        }
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.0.cmp(&b.0.0))
        });
        scored.truncate(k);
        Ok(scored)
    }

    /// Every stored `(symbol, embedding)` pair, order unspecified, as
    /// [`SqliteStore::all_embeddings`] returns them: a row whose byte length disagrees with its
    /// `dim` is skipped. Pulls every vector over the network.
    ///
    /// [`SqliteStore::all_embeddings`]: crate::SqliteStore::all_embeddings
    pub fn all_embeddings(&self) -> Result<Vec<(SymbolId, Vec<f32>)>> {
        let rows = {
            let mut h = self.conn()?;
            rt_block(sqlx::query("SELECT symbol, dim, vec FROM embeddings").fetch_all(h.as_conn()))
                .map_err(st)?
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let dim: i64 = row.try_get("dim").map_err(st)?;
            let blob: Vec<u8> = row.try_get("vec").map_err(st)?;
            let Some(stored) = usize::try_from(dim)
                .ok()
                .and_then(|d| decode_embedding(d, &blob))
            else {
                continue; // corrupt blob: skipped, as SQLite skips it
            };
            let sym: String = row.try_get("symbol").map_err(st)?;
            out.push((SymbolId(sym), stored));
        }
        Ok(out)
    }

    // ── Symbol epochs for `wicked-estate migrate` (D1) ────────────────────────────────────────

    /// The `symbol_gen` row of each of `ids` that has one, live node or not: `(gen, had_node)`.
    /// A row with `had_node` and no live node is an id this store held before; a copy that wrote
    /// a node under it would revive cross-edges stamped for the old node.
    pub fn symbol_gens(
        &self,
        ids: &[SymbolId],
    ) -> Result<std::collections::HashMap<SymbolId, (u64, bool)>> {
        let syms: Vec<String> = ids.iter().map(|i| i.0.clone()).collect();
        let mut h = self.conn()?;
        let rows = rt_block(
            sqlx::query("SELECT symbol, gen, had_node FROM symbol_gen WHERE symbol = ANY($1)")
                .bind(&syms)
                .fetch_all(h.as_conn()),
        )
        .map_err(st)?;
        let mut out = std::collections::HashMap::with_capacity(rows.len());
        for r in &rows {
            let symbol: String = r.try_get("symbol").map_err(st)?;
            let gen_: i64 = r.try_get("gen").map_err(st)?;
            let had: i64 = r.try_get("had_node").map_err(st)?;
            out.insert(SymbolId(symbol), (gen_ as u64, had == 1));
        }
        Ok(out)
    }

    /// Raise each symbol's epoch to at least the given value and mark it as having had a node: a
    /// node another store wrote under it, copied with the epoch its cross-edges are stamped with,
    /// or an id that store deleted (so a node re-created under it here starts past every epoch
    /// either store gave out). Never lowers an epoch. Rides the open batch.
    pub fn set_symbol_gens(&mut self, gens: &[(SymbolId, u64)]) -> Result<()> {
        if gens.is_empty() {
            return Ok(());
        }
        let syms: Vec<String> = gens.iter().map(|(s, _)| s.0.clone()).collect();
        let values: Vec<i64> = gens.iter().map(|(_, g)| *g as i64).collect();
        let mut h = self.conn()?;
        rt_block(
            sqlx::query(
                "INSERT INTO symbol_gen(symbol, gen, had_node) \
                 SELECT s, g, 1 FROM unnest($1::text[], $2::bigint[]) AS u(s, g) \
                 ON CONFLICT(symbol) DO UPDATE \
                 SET gen = GREATEST(symbol_gen.gen, EXCLUDED.gen), had_node = 1",
            )
            .bind(&syms)
            .bind(&values)
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    /// Insert `edges` the store does not hold yet (`wicked-estate migrate`), [`MIGRATE_CHUNK`]
    /// rows per statement. Insert only: a key the store already holds (another writer added it
    /// since the copy was planned) fails the call, and the caller's batch, which this rides, rolls
    /// back. Never replaces a row, unlike [`GraphWrite::upsert_edges`]'s confidence rule. For a
    /// memory or knowledge store, which keeps no edge contributions or supports.
    pub fn insert_new_edges(&mut self, edges: &[Edge]) -> Result<()> {
        let edges =
            &*wicked_estate_core::redact::scrub_all(edges, wicked_estate_core::redact::scrub_edge);
        let mut h = self.conn()?;
        for chunk in edges.chunks(MIGRATE_CHUNK) {
            let mut cols: [Vec<String>; 5] = Default::default();
            let mut confidence = Vec::with_capacity(chunk.len());
            for e in chunk {
                cols[0].push(e.source.0.clone());
                cols[1].push(e.target.0.clone());
                cols[2].push(serde_json::to_string(&e.kind)?);
                cols[3].push(
                    e.location
                        .as_ref()
                        .map_or_else(String::new, |l| l.file.clone()),
                );
                cols[4].push(serde_json::to_string(e)?);
                confidence.push(e.confidence.get());
            }
            let done = rt_block(
                sqlx::query(
                    "INSERT INTO edges(source, target, kind, confidence, file, data) \
                     SELECT * FROM unnest($1::text[], $2::text[], $3::text[], $4::real[], \
                                          $5::text[], $6::text[]) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(&cols[0])
                .bind(&cols[1])
                .bind(&cols[2])
                .bind(&confidence)
                .bind(&cols[3])
                .bind(&cols[4])
                .execute(h.as_conn()),
            )
            .map_err(st)?;
            held_since_plan("edge", chunk.len(), done.rows_affected())?;
        }
        Ok(())
    }

    /// Insert embeddings for symbols that have none yet (`wicked-estate migrate`), stored as
    /// [`set_embedding`](Self::set_embedding) stores them, [`MIGRATE_CHUNK`] rows per statement.
    /// Insert only, as [`insert_new_edges`](Self::insert_new_edges): a symbol that already has
    /// one fails the call. Rides the open batch.
    pub fn insert_new_embeddings(&mut self, vectors: &[&(SymbolId, Vec<f32>)]) -> Result<()> {
        if vectors.iter().any(|(_, v)| v.is_empty()) {
            return Err(Error::Invalid("embedding vector must be non-empty".into()));
        }
        let mut h = self.conn()?;
        for chunk in vectors.chunks(MIGRATE_CHUNK) {
            let symbols: Vec<&str> = chunk.iter().map(|(s, _)| s.0.as_str()).collect();
            let dims: Vec<i64> = chunk.iter().map(|(_, v)| v.len() as i64).collect();
            let blobs: Vec<Vec<u8>> = chunk
                .iter()
                .map(|(_, v)| v.iter().flat_map(|f| f.to_le_bytes()).collect())
                .collect();
            let done = rt_block(
                sqlx::query(
                    "INSERT INTO embeddings(symbol, dim, vec) \
                     SELECT * FROM unnest($1::text[], $2::bigint[], $3::bytea[]) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(&symbols)
                .bind(&dims)
                .bind(&blobs)
                .execute(h.as_conn()),
            )
            .map_err(st)?;
            held_since_plan("embedding", chunk.len(), done.rows_affected())?;
        }
        Ok(())
    }

    /// Insert `nodes` the store has never held (`wicked-estate migrate`), [`MIGRATE_CHUNK`] nodes
    /// per statement, leaving the store as [`GraphWrite::upsert_nodes`] would for a symbol it never
    /// held: a `symbol_gen` marker (gen 0, `had_node`), the node's one contribution in
    /// `node_files` (so it is the preferred one), and the `nodes` row projected from it. Insert
    /// only: a symbol the store holds or held (a live node, a contribution, or a `had_node`
    /// marker, written since the copy was planned) fails the call, and the caller's batch, which
    /// this rides, rolls back. Never replaces a node or bumps an epoch. Four statements per chunk,
    /// where `upsert_nodes` makes five round trips per node.
    pub fn insert_new_nodes(&mut self, nodes: &[Node]) -> Result<()> {
        let nodes =
            &*wicked_estate_core::redact::scrub_all(nodes, wicked_estate_core::redact::scrub_node);
        let mut seen = std::collections::HashSet::with_capacity(nodes.len());
        if let Some(n) = nodes.iter().find(|n| !seen.insert(&n.symbol.0)) {
            return Err(Error::Invalid(format!(
                "insert_new_nodes: symbol {} is listed twice",
                n.symbol.0
            )));
        }
        let mut h = self.conn()?;
        for chunk in nodes.chunks(MIGRATE_CHUNK) {
            let mut cols: [Vec<String>; 7] = Default::default();
            let mut is_def = Vec::with_capacity(chunk.len());
            for n in chunk {
                cols[0].push(n.symbol.0.clone());
                cols[1].push(n.name.clone());
                cols[2].push(serde_json::to_string(&n.kind)?);
                cols[3].push(n.language.0.clone());
                cols[4].push(n.location.file.clone());
                cols[5].push(serde_json::to_string(n)?);
                cols[6].push(n.scope.as_path());
                // As upsert_nodes: 0 for a declaration contribution, 1 otherwise.
                is_def.push(if n.is_declaration() { 0i64 } else { 1 });
            }
            let held = rt_block(async {
                // A first sight, or a marker with no node ever (upsert_nodes sets had_node
                // and keeps gen); a had_node marker is not affected, so the count catches it.
                let marked = sqlx::query(
                    "INSERT INTO symbol_gen(symbol, gen, had_node) \
                     SELECT s, 0, 1 FROM unnest($1::text[]) AS u(s) \
                     ON CONFLICT(symbol) DO UPDATE SET had_node = 1 \
                     WHERE symbol_gen.had_node = 0",
                )
                .bind(&cols[0])
                .execute(h.as_conn())
                .await?
                .rows_affected();
                let contributed: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM node_files WHERE symbol = ANY($1::text[])",
                )
                .bind(&cols[0])
                .fetch_one(h.as_conn())
                .await?;
                let filed = sqlx::query(
                    "INSERT INTO node_files(symbol, file, is_def, data) \
                     SELECT * FROM unnest($1::text[], $2::text[], $3::bigint[], $4::text[]) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(&cols[0])
                .bind(&cols[4])
                .bind(&is_def)
                .bind(&cols[5])
                .execute(h.as_conn())
                .await?
                .rows_affected();
                let inserted = sqlx::query(
                    "INSERT INTO nodes(symbol, name, kind, language, file, data, scope) \
                     SELECT * FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], \
                                          $5::text[], $6::text[], $7::text[]) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(&cols[0])
                .bind(&cols[1])
                .bind(&cols[2])
                .bind(&cols[3])
                .bind(&cols[4])
                .bind(&cols[5])
                .bind(&cols[6])
                .execute(h.as_conn())
                .await?
                .rows_affected();
                // The fewest inserted at any step: a symbol held at any one of them is held.
                let fresh = (chunk.len() as u64).saturating_sub(contributed as u64);
                Ok::<u64, sqlx::Error>(marked.min(fresh).min(filed).min(inserted))
            })
            .map_err(st)?;
            held_since_plan("node", chunk.len(), held)?;
        }
        Ok(())
    }
}

/// Rows per statement of a whole-store copy's batch inserts (`wicked-estate migrate`): one round
/// trip per chunk, so the writer lock is held for the copy's data, not its row count.
pub const MIGRATE_CHUNK: usize = 500;

/// An insert-only chunk that did not insert every row: another writer added some since the copy
/// was planned.
fn held_since_plan(what: &str, rows: usize, inserted: u64) -> Result<()> {
    if inserted == rows as u64 {
        return Ok(());
    }
    Err(Error::Invalid(format!(
        "{} {what} row(s) to copy are already in the store (written since the copy was \
         planned); nothing was written, re-run to plan again",
        rows as u64 - inserted
    )))
}

/// Whether `schema` on the team database at `url` holds any table. A dry run (`wicked-estate
/// migrate --dry-run`) asks before its read-only open, so an absent target, or a schema created
/// ahead and still empty, reads as empty instead of being created or refused.
pub fn schema_has_tables(url: &str, schema: &crate::PgSchema) -> Result<bool> {
    let pool = shared_pool(url)?;
    rt_block(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_tables WHERE schemaname = $1)",
        )
        .bind(schema.name())
        .fetch_one(&pool),
    )
    .map_err(st)
}

/// `blob` as `dim` little-endian f32s, or `None` when its length is not `dim * 4` (a corrupt
/// row, which SqliteStore's readers skip too).
fn decode_embedding(dim: usize, blob: &[u8]) -> Option<Vec<f32>> {
    if dim.checked_mul(4) != Some(blob.len()) {
        return None;
    }
    Some(
        blob.chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect(),
    )
}

impl Drop for PostgresStore {
    fn drop(&mut self) {
        // A batch left open at drop rolls back (sqlx `Transaction` drop semantics). The inner
        // `PoolConnection` release needs a Tokio context (see `ConnHandle::drop`), so take the
        // transaction down inside the process-wide runtime.
        let tx = self
            .batch
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(tx) = tx {
            let _rt = global_rt().enter();
            drop(tx);
        }
    }
}

// ── TS-S2A support plane (contract: `wicked_estate_core::support`) ─────────────
//
// Free async helpers over one `PgConnection`, so they run inside whatever transaction or savepoint
// the caller opened (`replace_edge_supports` opens its own; `remove_file`/`prune_dangling_edges`/
// `upsert_edges` run on the batch transaction when one is open).

fn fact_hash(fact_id: &str) -> String {
    let mut h = Sha1::new();
    h.update(fact_id.as_bytes());
    format!("{:x}", h.finalize())
}

async fn pg_any_support(c: &mut sqlx::PgConnection) -> Result<bool> {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM edge_supports)")
        .fetch_one(c)
        .await
        .map_err(st)
}

async fn pg_key_supported(c: &mut sqlx::PgConnection, key: &EdgeKey) -> Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM edge_supports WHERE source = $1 AND target = $2 AND kind = $3)",
    )
    .bind(&key.0)
    .bind(&key.1)
    .bind(&key.2)
    .fetch_one(c)
    .await
    .map_err(st)
}

/// The advisory-lock key serializing the support plane across concurrent Postgres writers
/// (`shared_writers: true`). `replace_edge_supports` takes it EXCLUSIVE for its transaction; every
/// base-plane write that can touch a supported row (`upsert_edges`, `remove_file`,
/// `prune_dangling_edges`) takes it SHARED first, so a replacement never interleaves with them and
/// two replacements never interleave with each other (generation check-then-write, cross-owner
/// re-projection, first-support base capture). Transaction-scoped: it holds until the batch (or
/// the replacement's own transaction) ends; outside a batch, base-plane statements autocommit and
/// the shared lock protects only the statement it precedes.
///
/// The key is per store ([`pg_schema_lock`]), so writers of two stores in one team database never
/// wait on each other.
const SUPPORT_LOCK: &str = "wicked-estate:support:";

/// Take a per-store advisory lock for the current transaction: its key is the 64-bit hash of
/// `label` and the schema the connection points at (`current_schema()`, the store's schema:
/// `search_path` holds nothing else). Advisory locks are database-wide, so a constant key would
/// make every store in a team database wait on every other.
async fn pg_schema_lock(c: &mut sqlx::PgConnection, label: &str, exclusive: bool) -> Result<()> {
    let sql = if exclusive {
        "SELECT pg_advisory_xact_lock(hashtextextended($1 || current_schema(), 0))"
    } else {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1 || current_schema(), 0))"
    };
    sqlx::query(sql).bind(label).execute(c).await.map_err(st)?;
    Ok(())
}

async fn pg_support_lock(c: &mut sqlx::PgConnection, exclusive: bool) -> Result<()> {
    pg_schema_lock(c, SUPPORT_LOCK, exclusive).await
}

/// Re-index snapshots take this SHARED until their batch ends; semantic writers take it
/// EXCLUSIVE through their update. Indexers acquire semantics before the shared support lock
/// in `remove_file`; semantic writers never take the support lock, so there is no lock cycle.
/// Per store, like [`SUPPORT_LOCK`].
const SEMANTICS_LOCK: &str = "wicked-estate:semantics:";

async fn pg_semantics_lock(c: &mut sqlx::PgConnection, exclusive: bool) -> Result<()> {
    pg_schema_lock(c, SEMANTICS_LOCK, exclusive).await
}

/// The kept-aside base contribution: parsed, and its stored JSON text so a restore writes back
/// the exact bytes.
async fn pg_edge_base_of(
    c: &mut sqlx::PgConnection,
    key: &EdgeKey,
) -> Result<Option<(Edge, String)>> {
    let data: Option<String> = sqlx::query_scalar(
        "SELECT data FROM edge_base WHERE source = $1 AND target = $2 AND kind = $3",
    )
    .bind(&key.0)
    .bind(&key.1)
    .bind(&key.2)
    .fetch_optional(c)
    .await
    .map_err(st)?;
    data.map(|d| Ok((serde_json::from_str(&d)?, d))).transpose()
}

async fn pg_set_edge_base(c: &mut sqlx::PgConnection, key: &EdgeKey, edge: &Edge) -> Result<()> {
    let file = edge
        .location
        .as_ref()
        .map(|l| l.file.as_str())
        .unwrap_or("");
    sqlx::query(
        "INSERT INTO edge_base(source, target, kind, file, data) VALUES($1, $2, $3, $4, $5) \
         ON CONFLICT(source, target, kind) DO UPDATE SET file = EXCLUDED.file, data = EXCLUDED.data",
    )
    .bind(&key.0)
    .bind(&key.1)
    .bind(&key.2)
    .bind(file)
    .bind(serde_json::to_string(edge)?)
    .execute(c)
    .await
    .map_err(st)?;
    Ok(())
}

/// Write (or delete) the public `edges` row unconditionally — a projection is authoritative, so
/// the base plane's `>=` rule does not apply to it. `row` = (edge, exact JSON, owning file).
async fn pg_set_public_edge(
    c: &mut sqlx::PgConnection,
    key: &EdgeKey,
    row: Option<(&Edge, &str, &str)>,
) -> Result<()> {
    match row {
        Some((e, data, file)) => {
            sqlx::query(
                "INSERT INTO edges(source, target, kind, confidence, file, data) \
                 VALUES($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT(source, target, kind) DO UPDATE SET \
                   confidence = EXCLUDED.confidence, file = EXCLUDED.file, data = EXCLUDED.data",
            )
            .bind(&key.0)
            .bind(&key.1)
            .bind(&key.2)
            .bind(e.confidence.get() as f64)
            .bind(file)
            .bind(data)
            .execute(c)
            .await
            .map_err(st)?;
        }
        None => {
            sqlx::query("DELETE FROM edges WHERE source = $1 AND target = $2 AND kind = $3")
                .bind(&key.0)
                .bind(&key.1)
                .bind(&key.2)
                .execute(c)
                .await
                .map_err(st)?;
        }
    }
    Ok(())
}

/// Recompute `key`'s public edge from its base contribution and every owner's facts. With no
/// support left, the base contribution becomes the plain public edge again (its exact bytes). A
/// projected row's `edges.file` is the base contribution's file or `''` — never a fact's site
/// (see `SqliteStore::reproject`).
async fn pg_reproject(c: &mut sqlx::PgConnection, key: &EdgeKey) -> Result<()> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT data FROM edge_supports WHERE source = $1 AND target = $2 AND kind = $3",
    )
    .bind(&key.0)
    .bind(&key.1)
    .bind(&key.2)
    .fetch_all(&mut *c)
    .await
    .map_err(st)?;
    let facts: Vec<Edge> = rows
        .iter()
        .map(|d| serde_json::from_str(d))
        .collect::<std::result::Result<_, _>>()?;
    let base = pg_edge_base_of(&mut *c, key).await?;
    let base_file = |b: &Edge| {
        b.location
            .as_ref()
            .map(|l| l.file.clone())
            .unwrap_or_default()
    };
    if facts.is_empty() {
        sqlx::query("DELETE FROM edge_base WHERE source = $1 AND target = $2 AND kind = $3")
            .bind(&key.0)
            .bind(&key.1)
            .bind(&key.2)
            .execute(&mut *c)
            .await
            .map_err(st)?;
        return match &base {
            Some((b, raw)) => pg_set_public_edge(c, key, Some((b, raw, &base_file(b)))).await,
            None => pg_set_public_edge(c, key, None).await,
        };
    }
    let refs: Vec<&Edge> = facts.iter().collect();
    let file = base.as_ref().map(|(b, _)| base_file(b)).unwrap_or_default();
    match project_edge(base.as_ref().map(|(b, _)| b), &refs) {
        Some(p) => {
            let data = serde_json::to_string(&p)?;
            pg_set_public_edge(c, key, Some((&p, &data, &file))).await
        }
        None => pg_set_public_edge(c, key, None).await,
    }
}

fn pg_keys(rows: &[sqlx::postgres::PgRow]) -> Result<BTreeSet<EdgeKey>> {
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get("source").map_err(st)?,
                r.try_get("target").map_err(st)?,
                r.try_get("kind").map_err(st)?,
            ))
        })
        .collect()
}

/// The support-plane half of an edge-deleting step, run BEFORE its edge DELETE with the same
/// predicate (unaliased columns, `$1` bound to `arg`): take the shared support lock, capture the
/// supported rows about to be deleted, and retire matching base contributions. `None` when no
/// support exists — the step then runs exactly its pre-TS-S2A statements.
async fn pg_support_pre_delete(
    c: &mut sqlx::PgConnection,
    predicate: &str,
    arg: Option<&str>,
) -> Result<Option<(BTreeSet<EdgeKey>, BTreeSet<EdgeKey>)>> {
    pg_support_lock(&mut *c, false).await?;
    if !pg_any_support(&mut *c).await? {
        return Ok(None);
    }
    let select = format!(
        "SELECT source, target, kind FROM edges WHERE ({predicate}) AND EXISTS ( \
           SELECT 1 FROM edge_supports s WHERE s.source = edges.source \
             AND s.target = edges.target AND s.kind = edges.kind)"
    );
    let mut q = sqlx::query(&select);
    if let Some(a) = arg {
        q = q.bind(a);
    }
    let deleted = pg_keys(&q.fetch_all(&mut *c).await.map_err(st)?)?;
    let retire = format!("DELETE FROM edge_base WHERE {predicate} RETURNING source, target, kind");
    let mut q = sqlx::query(&retire);
    if let Some(a) = arg {
        q = q.bind(a);
    }
    let retired = pg_keys(&q.fetch_all(&mut *c).await.map_err(st)?)?;
    Ok(Some((deleted, retired)))
}

/// The other half, AFTER the DELETE: re-project the captured keys. Returns how many deleted
/// supported rows came back (all of them — support is producer-owned).
async fn pg_support_post_delete(
    c: &mut sqlx::PgConnection,
    captured: Option<(BTreeSet<EdgeKey>, BTreeSet<EdgeKey>)>,
) -> Result<usize> {
    let Some((deleted, retired)) = captured else {
        return Ok(0);
    };
    for key in deleted.union(&retired) {
        pg_reproject(&mut *c, key).await?;
    }
    Ok(deleted.len())
}

async fn pg_replace_edge_supports(
    c: &mut sqlx::PgConnection,
    owner: &SupportOwner,
    generation: u64,
    incoming: Vec<SupportFact>,
) -> Result<SupportReplacement> {
    pg_support_lock(&mut *c, true).await?;
    let stored_generation: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM support_owners WHERE producer = $1 AND snapshot = $2",
    )
    .bind(&owner.producer)
    .bind(&owner.snapshot)
    .fetch_optional(&mut *c)
    .await
    .map_err(st)?;
    let rows = sqlx::query(
        "SELECT source, target, kind, fact_id, data FROM edge_supports \
         WHERE producer = $1 AND snapshot = $2",
    )
    .bind(&owner.producer)
    .bind(&owner.snapshot)
    .fetch_all(&mut *c)
    .await
    .map_err(st)?;
    let mut stored = StoredFacts::new();
    for r in &rows {
        let data: String = r.try_get("data").map_err(st)?;
        let fact: Edge = serde_json::from_str(&data)?;
        stored.insert(
            (
                (
                    r.try_get("source").map_err(st)?,
                    r.try_get("target").map_err(st)?,
                    r.try_get("kind").map_err(st)?,
                ),
                r.try_get("fact_id").map_err(st)?,
            ),
            fact_key(&fact),
        );
    }
    let plan = plan_replacement(
        owner,
        generation,
        stored_generation.map(|g| g as u64),
        &stored,
        incoming,
    )?;
    if plan.report.replayed {
        return Ok(plan.report);
    }
    for key in &plan.touched {
        // First support on this key: the base plane's edge becomes its base contribution.
        if !pg_key_supported(&mut *c, key).await? {
            sqlx::query("DELETE FROM edge_base WHERE source = $1 AND target = $2 AND kind = $3")
                .bind(&key.0)
                .bind(&key.1)
                .bind(&key.2)
                .execute(&mut *c)
                .await
                .map_err(st)?;
            sqlx::query(
                "INSERT INTO edge_base(source, target, kind, file, data) \
                 SELECT source, target, kind, file, data FROM edges \
                 WHERE source = $1 AND target = $2 AND kind = $3",
            )
            .bind(&key.0)
            .bind(&key.1)
            .bind(&key.2)
            .execute(&mut *c)
            .await
            .map_err(st)?;
        }
    }
    for (key, fact_id) in &plan.delete {
        sqlx::query(
            "DELETE FROM edge_supports WHERE producer = $1 AND snapshot = $2 \
             AND source = $3 AND target = $4 AND kind = $5 AND fact_hash = $6",
        )
        .bind(&owner.producer)
        .bind(&owner.snapshot)
        .bind(&key.0)
        .bind(&key.1)
        .bind(&key.2)
        .bind(fact_hash(fact_id))
        .execute(&mut *c)
        .await
        .map_err(st)?;
    }
    for fact in &plan.insert {
        sqlx::query(
            "INSERT INTO edge_supports(producer, snapshot, source, target, kind, fact_hash, fact_id, data) \
             VALUES($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&owner.producer)
        .bind(&owner.snapshot)
        .bind(&fact.key.0)
        .bind(&fact.key.1)
        .bind(&fact.key.2)
        .bind(fact_hash(&fact.fact_id))
        .bind(&fact.fact_id)
        .bind(serde_json::to_string(&fact.edge)?)
        .execute(&mut *c)
        .await
        .map_err(st)?;
    }
    sqlx::query(
        "INSERT INTO support_owners(producer, snapshot, generation) VALUES($1, $2, $3) \
         ON CONFLICT(producer, snapshot) DO UPDATE SET generation = EXCLUDED.generation",
    )
    .bind(&owner.producer)
    .bind(&owner.snapshot)
    .bind(generation as i64)
    .execute(&mut *c)
    .await
    .map_err(st)?;
    for key in &plan.touched {
        pg_reproject(&mut *c, key).await?;
    }
    Ok(plan.report)
}

// ── GraphWrite ────────────────────────────────────────────────────────────────

impl PostgresStore {
    /// Discard the open batch transaction (the inverse of `commit_batch`): take the `begin_batch`
    /// transaction and roll it back, so a caller that hit an error leaves no half-written batch
    /// open on the connection (wicked-estate#438). No-op when no batch is open.
    pub fn rollback_batch(&mut self) -> Result<()> {
        let tx = self
            .batch
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(tx) = tx {
            rt_block(tx.rollback()).map_err(st)?;
        }
        Ok(())
    }

    /// [`crate::DomainStore::begin_serialized_write`] on Postgres: open the batch transaction
    /// (refused when one is already open), then take the `writer` lock of this store for it
    /// (B2/C6). The lock is
    /// transaction-scoped, so `commit_batch`/`rollback_batch` (or a dropped connection) releases
    /// it. Its wait is bounded like SQLite's `busy_timeout` (30 s): `lock_timeout` is set for the
    /// rest of this transaction, and a writer still waiting then is refused as `WRITER-BUSY`.
    pub fn begin_serialized_write(&mut self, writer: &str) -> Result<()> {
        // It starts the write: inside an open batch the caller's later commit would end an outer
        // write early, releasing its lock mid-way, so a nested call is refused.
        if self.batch_open() {
            return Err(Error::Invalid(format!(
                "begin_serialized_write({writer}) inside an open batch: a serialized write \
                 must start its own transaction"
            )));
        }
        self.begin_batch()?;
        // The key names this store's own schema (its search_path), not `current_schema()`,
        // which a session could leave NULL and so lock nothing.
        let key = format!("wicked-estate:writer:{writer}:{}", self.search_path);
        let locked = self.conn().and_then(|mut h| {
            rt_block(async {
                let c = h.as_conn();
                sqlx::query("SELECT set_config('lock_timeout', $1, true)")
                    .bind(WRITER_LOCK_TIMEOUT)
                    .execute(&mut *c)
                    .await?;
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                    .bind(&key)
                    .execute(&mut *c)
                    .await
            })
            .map_err(|e| {
                // WRITER-BUSY is a refusal, like the SQLite writer lock's (writer_lock.rs).
                if e.as_database_error()
                    .and_then(|d| d.code())
                    .is_some_and(|c| c == "55P03")
                {
                    Error::Invalid(format!(
                        "WRITER-BUSY: another {writer} writer held this store for \
                         {WRITER_LOCK_TIMEOUT}; refused instead of interleaving writes"
                    ))
                } else {
                    st(e)
                }
            })
        });
        // A failed lock leaves the batch aborted: end it here, so the store stays usable.
        if let Err(e) = locked {
            if let Err(rollback) = self.rollback_batch() {
                return Err(e.with_note(format!("rolling the batch back also failed ({rollback})")));
            }
            return Err(e);
        }
        Ok(())
    }
}

/// The one `data_version` counter of every Postgres store kind (C4 for the graph, memory and
/// knowledge stores, C5 for the cross-edge overlay): the statement that bumps the `data_version`
/// row of the `meta` table `meta` (as written in SQL, schema-qualified or not). A write
/// transaction runs it as its LAST statement, so the bump commits with the write and only with
/// it, and its row lock is held only from here to COMMIT. An upsert, so a store with no row yet
/// (one created before C4) starts counting at its first write.
pub fn bump_data_version_sql(meta: &str) -> String {
    format!(
        "INSERT INTO {meta} AS m (k, v) VALUES ('data_version', '1') \
         ON CONFLICT (k) DO UPDATE SET v = (m.v::BIGINT + 1)::TEXT"
    )
}

/// How long [`PostgresStore::begin_serialized_write`] waits for the writer lock: SQLite's
/// `busy_timeout` (30 000 ms).
const WRITER_LOCK_TIMEOUT: &str = "30s";

impl GraphWrite for PostgresStore {
    fn begin_batch(&mut self) -> Result<()> {
        // Locked decision #8: the graph batch is ONE real transaction at READ COMMITTED, so
        // concurrent readers (shared_writers: true) see old-or-new, never a partial batch.
        // Idempotent like SqliteStore: a second begin_batch inside an open batch is a no-op.
        // SERIALIZABLE is reserved for merge-critical paths if they ever need it — the graph
        // batch is a single-writer bulk load, so READ COMMITTED is sufficient and cheaper.
        if self
            .batch
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return Ok(());
        }
        let tx = rt_block(async {
            let mut tx = self.pool.begin().await?;
            // Explicit rather than relying on the server default: a cluster configured with
            // default_transaction_isolation=serializable must not change batch semantics. The
            // access mode is explicit too: the pooled session may come from a read-only store.
            sqlx::query(if self.read_only {
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED, READ ONLY"
            } else {
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED, READ WRITE"
            })
            .execute(&mut *tx)
            .await?;
            // This store's schema and statement bound for the batch, whatever the session last
            // pointed at: a writer's batch on a session a read-only store set up runs unbounded.
            sqlx::query(concat!(
                "SELECT set_config('search_path', $1, true), set_config('statement_timeout', ",
                statement_timeout_value!("$2"),
                ", true) FROM pg_catalog.pg_settings s WHERE s.name = 'statement_timeout'"
            ))
            .bind(&self.search_path)
            .bind(statement_timeout_for(self.read_only))
            .execute(&mut *tx)
            .await?;
            Ok::<_, sqlx::Error>(tx)
        })
        .map_err(st)?;
        *self
            .batch
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);
        Ok(())
    }

    fn commit_batch(&mut self) -> Result<()> {
        // No open batch → no-op (mirrors SqliteStore).
        let read_only = self.read_only;
        let tx = self
            .batch
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut tx) = tx {
            rt_block(async {
                // C4: the write's last statement bumps `data_version`, so the bump commits with
                // the write and only with it (`PostgresStore::data_version`).
                if !read_only {
                    sqlx::query(&bump_data_version_sql("meta"))
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await
            })
            .map_err(st)?;
        }
        Ok(())
    }

    fn upsert_nodes(&mut self, nodes: &[Node]) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.upsert_nodes(nodes));
        }
        let nodes =
            &*wicked_estate_core::redact::scrub_all(nodes, wicked_estate_core::redact::scrub_node);
        let mut h = self.conn()?;
        for n in nodes {
            let data = serde_json::to_string(n)?;

            // Epoch pre-pass (M8/DoD-XA4), BEFORE the node insert — same rule as the SQLite seam:
            // bump iff this symbol HAD a node (symbol_gen.had_node==1) and has none now (a reuse).
            // The live-node check reads the pre-insert state (through the batch transaction when
            // one is open, so it sees nodes written earlier in the same batch).
            rt_block(async {
                let row: Option<sqlx::postgres::PgRow> = sqlx::query(
                    "SELECT COALESCE(sg.had_node, 0) AS had_node, \
                            EXISTS(SELECT 1 FROM nodes nn WHERE nn.symbol = $1) AS has_live \
                     FROM (SELECT $1::text AS s) q \
                     LEFT JOIN symbol_gen sg ON sg.symbol = q.s",
                )
                .bind(&n.symbol.0)
                .fetch_optional(h.as_conn())
                .await?;
                let (had_node, has_live): (i64, bool) = match row {
                    Some(r) => (r.try_get("had_node")?, r.try_get("has_live")?),
                    None => (0, false),
                };
                let bump: i64 = if had_node == 1 && !has_live { 1 } else { 0 };
                // Upsert the marker: first sight INSERT (gen 0, had_node 1); thereafter add `bump`
                // and keep had_node sticky at 1.
                sqlx::query(
                    "INSERT INTO symbol_gen(symbol, gen, had_node) VALUES($1, 0, 1) \
                     ON CONFLICT(symbol) DO UPDATE SET \
                       gen = symbol_gen.gen + $2, had_node = 1",
                )
                .bind(&n.symbol.0)
                .bind(bump)
                .execute(h.as_conn())
                .await?;
                Ok::<(), sqlx::Error>(())
            })
            .map_err(st)?;

            // Multi-file contributions (M4 / Option A — wicked-estate#152), mirroring the SQLite
            // seam: record this write as the file's CONTRIBUTION, then derive the nodes row from
            // the PREFERRED contribution (is_def DESC, file ASC — definition-first, deterministic
            // tiebreak), never last-write-wins.
            let is_def: i64 = if n.is_declaration() { 0 } else { 1 };
            let (pref_file, pref_data): (String, String) = rt_block(async {
                sqlx::query(
                    "INSERT INTO node_files(symbol, file, is_def, data) VALUES($1, $2, $3, $4)
                     ON CONFLICT(symbol, file) DO UPDATE SET
                       is_def = EXCLUDED.is_def, data = EXCLUDED.data",
                )
                .bind(&n.symbol.0)
                .bind(&n.location.file)
                .bind(is_def)
                .bind(&data)
                .execute(h.as_conn())
                .await?;
                let row = sqlx::query(
                    "SELECT file, data FROM node_files WHERE symbol = $1 \
                     ORDER BY is_def DESC, file ASC LIMIT 1",
                )
                .bind(&n.symbol.0)
                .fetch_one(h.as_conn())
                .await?;
                Ok::<(String, String), sqlx::Error>((row.try_get("file")?, row.try_get("data")?))
            })
            .map_err(st)?;
            // Project the preferred record wholesale; skip the JSON re-parse when the record just
            // written IS the preferred one (the single-contribution common case).
            let parsed: Option<Node> = if pref_file == n.location.file {
                None
            } else {
                Some(serde_json::from_str(&pref_data)?)
            };
            let p: &Node = parsed.as_ref().unwrap_or(n);
            let p_data: &str = if parsed.is_some() { &pref_data } else { &data };
            let kind = serde_json::to_string(&p.kind)?;

            rt_block(
                sqlx::query(
                    "INSERT INTO nodes(symbol, name, kind, language, file, data, scope)
                     VALUES($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT(symbol) DO UPDATE SET
                       name     = EXCLUDED.name,
                       kind     = EXCLUDED.kind,
                       language = EXCLUDED.language,
                       file     = EXCLUDED.file,
                       data     = EXCLUDED.data,
                       scope    = EXCLUDED.scope",
                )
                .bind(&n.symbol.0)
                .bind(&p.name)
                .bind(&kind)
                .bind(&p.language.0)
                .bind(&p.location.file)
                .bind(p_data)
                .bind(p.scope.as_path())
                .execute(h.as_conn()),
            )
            .map_err(st)?;
        }
        Ok(())
    }

    fn upsert_edges(&mut self, edges: &[Edge]) -> Result<()> {
        let edges =
            &*wicked_estate_core::redact::scrub_all(edges, wicked_estate_core::redact::scrub_edge);
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.upsert_edges(edges));
        }
        let mut h = self.conn()?;
        // TS-S2A: while no support exists anywhere this is the original single-statement path.
        // The shared support lock first, so no replacement can interleave with this write.
        let supported = rt_block(async {
            pg_support_lock(h.as_conn(), false).await?;
            pg_any_support(h.as_conn()).await
        })?;
        for e in edges {
            let kind = serde_json::to_string(&e.kind)?;
            let data = serde_json::to_string(e)?;
            let file = e.location.as_ref().map(|l| l.file.as_str()).unwrap_or("");
            if !file.is_empty() {
                // #543 edge contributions (see SqliteStore::upsert_edges): a second asserting
                // file records the row's contribution and this one; a recorded key records this
                // file's latest.
                rt_block(async {
                    let c = h.as_conn();
                    sqlx::query(
                        // The current contribution: the kept-aside base one for a supported key
                        // (TS-S2A), else the public row (a supported key's is a projection).
                        "INSERT INTO edge_files(source, target, kind, file, data) \
                         SELECT source, target, kind, file, data FROM edge_base \
                         WHERE source = $1 AND target = $2 AND kind = $3 \
                           AND file NOT IN ('', $4) \
                         UNION ALL \
                         SELECT source, target, kind, file, data FROM edges \
                         WHERE source = $1 AND target = $2 AND kind = $3 \
                           AND file NOT IN ('', $4) \
                           AND NOT EXISTS(SELECT 1 FROM edge_supports \
                               WHERE source = $1 AND target = $2 AND kind = $3) \
                         ON CONFLICT DO NOTHING",
                    )
                    .bind(&e.source.0)
                    .bind(&e.target.0)
                    .bind(&kind)
                    .bind(file)
                    .execute(&mut *c)
                    .await?;
                    sqlx::query(
                        "INSERT INTO edge_files(source, target, kind, file, data) \
                         SELECT $1, $2, $3, $4, $5 WHERE EXISTS( \
                           SELECT 1 FROM edge_files \
                           WHERE source = $1 AND target = $2 AND kind = $3) \
                         ON CONFLICT(source, target, kind, file) \
                         DO UPDATE SET data = EXCLUDED.data",
                    )
                    .bind(&e.source.0)
                    .bind(&e.target.0)
                    .bind(&kind)
                    .bind(file)
                    .bind(&data)
                    .execute(&mut *c)
                    .await?;
                    Ok::<(), sqlx::Error>(())
                })
                .map_err(st)?;
            }
            if supported {
                let key: EdgeKey = (e.source.0.clone(), e.target.0.clone(), kind.clone());
                let handled = rt_block(async {
                    let c = h.as_conn();
                    if !pg_key_supported(&mut *c, &key).await? {
                        return Ok::<bool, Error>(false);
                    }
                    // The base rule applies to the kept-aside base contribution; the public row
                    // is re-projected — a base write never erases support.
                    let wins = pg_edge_base_of(&mut *c, &key)
                        .await?
                        .is_none_or(|(existing, _)| base_upsert_wins(&existing, e));
                    if wins {
                        pg_set_edge_base(&mut *c, &key, e).await?;
                        pg_reproject(&mut *c, &key).await?;
                    }
                    Ok(true)
                })?;
                if handled {
                    continue;
                }
            }
            let confidence = e.confidence.get() as f64;
            rt_block(
                sqlx::query(
                    // Higher-confidence-wins (W3.4), UNLESS the incoming edge carries more
                    // evidence — evidence_count is a monotonic audit counter, so growth means
                    // strictly newer information (see SqliteStore::upsert_edges). Here it rides
                    // in the `data` JSON (no promoted column); absent on pre-field rows → 0.
                    "INSERT INTO edges(source, target, kind, confidence, file, data)
                     VALUES($1, $2, $3, $4, $5, $6)
                     ON CONFLICT(source, target, kind) DO UPDATE SET
                       confidence = EXCLUDED.confidence,
                       file       = EXCLUDED.file,
                       data       = EXCLUDED.data
                     WHERE EXCLUDED.confidence >= edges.confidence
                        OR COALESCE((EXCLUDED.data::jsonb->>'evidence_count')::bigint, 0)
                           > COALESCE((edges.data::jsonb->>'evidence_count')::bigint, 0)",
                )
                .bind(&e.source.0)
                .bind(&e.target.0)
                .bind(&kind)
                .bind(confidence)
                .bind(file)
                .bind(&data)
                .execute(h.as_conn()),
            )
            .map_err(st)?;
        }
        Ok(())
    }

    fn upsert_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.upsert_unresolved_refs(refs));
        }
        let refs =
            &*wicked_estate_core::redact::scrub_all(refs, wicked_estate_core::redact::scrub_ref);
        let mut h = self.conn()?;
        for r in refs {
            let kind = serde_json::to_string(&r.kind)?;
            let file = &r.location.file;
            let line = r.location.span.start_line as i64;
            let start_byte = r.location.span.start_byte as i64;
            let end_byte = r.location.span.end_byte as i64;
            rt_block(
                sqlx::query(
                    "INSERT INTO unresolved_refs(from_sym, raw_name, kind, file, line, start_byte, end_byte)
                     VALUES($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(&r.from.0)
                .bind(&r.raw_name)
                .bind(&kind)
                .bind(file)
                .bind(line)
                .bind(start_byte)
                .bind(end_byte)
                .execute(h.as_conn()),
            )
            .map_err(st)?;
        }
        Ok(())
    }

    fn remove_file(&mut self, file: &str) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.remove_file(file));
        }
        let mut h = self.conn()?;
        // Step 1: read the file's current git_sha.
        let current_git_sha: String = rt_block(async {
            let row: Option<sqlx::postgres::PgRow> =
                sqlx::query("SELECT git_sha FROM files WHERE path = $1")
                    .bind(file)
                    .fetch_optional(h.as_conn())
                    .await?;
            Ok::<String, sqlx::Error>(
                row.and_then(|r| r.try_get::<Option<String>, _>("git_sha").ok().flatten())
                    .unwrap_or_default(),
            )
        })
        .map_err(st)?;

        // Step 1a: multi-file contribution retirement + survivor re-home (M4 / Option A —
        // wicked-estate#152, mirroring SqliteStore — see the comment there). Delete this file's
        // CONTRIBUTIONS; a node homed here with contributions surviving in other files is re-homed
        // wholesale (every projected column + the data JSON) to the preferred survivor
        // (is_def DESC, file ASC) instead of being deleted. Runs BEFORE the archive/edge/node
        // steps, so their `nodes.file = $1` sub-selects exclude kept nodes.
        {
            struct KeptContribution {
                symbol: String,
                node: Node,
                data: String,
            }
            let candidates: Vec<(String, Option<String>)> = rt_block(async {
                let rows = sqlx::query(
                    "SELECT n.symbol, \
                            (SELECT nf.data FROM node_files nf \
                              WHERE nf.symbol = n.symbol AND nf.file <> $1 \
                              ORDER BY nf.is_def DESC, nf.file ASC LIMIT 1) AS surv \
                     FROM nodes n \
                     WHERE n.file = $1",
                )
                .bind(file)
                .fetch_all(h.as_conn())
                .await?;
                let mut v = Vec::new();
                for row in rows {
                    v.push((
                        row.try_get::<String, _>("symbol")?,
                        row.try_get::<Option<String>, _>("surv")?,
                    ));
                }
                Ok::<_, sqlx::Error>(v)
            })
            .map_err(st)?;
            let mut kept: Vec<KeptContribution> = Vec::new();
            for (symbol, surv) in candidates {
                let Some(data) = surv else { continue };
                let node: Node = serde_json::from_str(&data)?;
                kept.push(KeptContribution { symbol, node, data });
            }
            rt_block(
                sqlx::query("DELETE FROM node_files WHERE file = $1")
                    .bind(file)
                    .execute(h.as_conn()),
            )
            .map_err(st)?;
            for k in &kept {
                let kind = serde_json::to_string(&k.node.kind)?;
                rt_block(
                    sqlx::query(
                        "UPDATE nodes SET name = $2, kind = $3, language = $4, file = $5, \
                                          data = $6, scope = $7 \
                         WHERE symbol = $1",
                    )
                    .bind(&k.symbol)
                    .bind(&k.node.name)
                    .bind(&kind)
                    .bind(&k.node.language.0)
                    .bind(&k.node.location.file)
                    .bind(&k.data)
                    .bind(k.node.scope.as_path())
                    .execute(h.as_conn()),
                )
                .map_err(st)?;
            }
        }

        // Step 2: archive edges to edge_history if history is enabled.
        if self.history_enabled {
            let edge_jsons: Vec<String> = rt_block(async {
                let rows = sqlx::query(
                    "SELECT data FROM edges \
                     WHERE file = $1 \
                        OR source IN (SELECT symbol FROM nodes WHERE file = $1)",
                )
                .bind(file)
                .fetch_all(h.as_conn())
                .await?;
                let mut v = Vec::new();
                for row in rows {
                    v.push(row.try_get::<String, _>("data")?);
                }
                Ok::<Vec<String>, sqlx::Error>(v)
            })
            .map_err(st)?;

            for edge_json in &edge_jsons {
                rt_block(
                    sqlx::query(
                        "INSERT INTO edge_history(git_sha, file, edge_json) VALUES($1, $2, $3)",
                    )
                    .bind(&current_git_sha)
                    .bind(file)
                    .bind(edge_json)
                    .execute(h.as_conn()),
                )
                .map_err(st)?;
            }
        }

        // Step 2b: shared-Import keep + re-home (incr-integrity lane, D1/D2/D4 — mirrors
        // SqliteStore; see the comment there). ONE survivor predicate, computed once per call:
        // an edge targeting the candidate whose file is neither '' nor $1 and whose source does
        // not live in $1 (both exclusions are exactly what the Step-3 DELETE removes, so the
        // pre-delete evaluation equals post-delete state). Kept nodes are re-homed to MIN(file)
        // over the survivors — BOTH the `nodes.file` column and the `location` in the data JSON.
        let import_kind = serde_json::to_string(&NodeKind::Import)?;
        struct KeptImport {
            symbol: String,
            new_file: String,
            new_data: String,
        }
        let kept: Vec<KeptImport> = {
            let candidates: Vec<(String, String, Option<String>)> = rt_block(async {
                let rows = sqlx::query(
                    // #543: a live key's contribution from another file (re-asserted below) is
                    // a survivor too. LEAST ignores NULLs.
                    "SELECT n.symbol, n.data, LEAST( \
                            (SELECT MIN(e.file) FROM edges e \
                              WHERE e.target = n.symbol \
                                AND e.file NOT IN ('', $1) \
                                AND e.source NOT IN \
                                    (SELECT symbol FROM nodes WHERE file = $1)), \
                            (SELECT MIN(ef.file) FROM edge_files ef \
                              WHERE ef.target = n.symbol \
                                AND ef.file NOT IN ('', $1) \
                                AND ef.source NOT IN \
                                    (SELECT symbol FROM nodes WHERE file = $1) \
                                AND EXISTS(SELECT 1 FROM edges e2 \
                                    WHERE e2.source = ef.source AND e2.target = ef.target \
                                      AND e2.kind = ef.kind))) AS new_home \
                     FROM nodes n \
                     WHERE n.file = $1 AND n.kind = $2",
                )
                .bind(file)
                .bind(&import_kind)
                .fetch_all(h.as_conn())
                .await?;
                let mut v = Vec::new();
                for row in rows {
                    v.push((
                        row.try_get::<String, _>("symbol")?,
                        row.try_get::<String, _>("data")?,
                        row.try_get::<Option<String>, _>("new_home")?,
                    ));
                }
                Ok::<_, sqlx::Error>(v)
            })
            .map_err(st)?;
            let mut kept = Vec::new();
            for (symbol, data, new_home) in candidates {
                let Some(new_file) = new_home else { continue };
                // The survivor edge at MIN(file) supplies the new location (file + span).
                let edge_json: Option<String> = rt_block(async {
                    let row = sqlx::query(
                        "SELECT data FROM ( \
                           SELECT e.data, 0 AS pri, e.kind, e.source FROM edges e \
                           WHERE e.target = $1 AND e.file = $2 \
                             AND e.source NOT IN (SELECT symbol FROM nodes WHERE file = $3) \
                           UNION ALL \
                           SELECT ef.data, 1 AS pri, ef.kind, ef.source FROM edge_files ef \
                           WHERE ef.target = $1 AND ef.file = $2 \
                             AND ef.source NOT IN (SELECT symbol FROM nodes WHERE file = $3) \
                         ) x ORDER BY pri, kind, source LIMIT 1",
                    )
                    .bind(&symbol)
                    .bind(&new_file)
                    .bind(file)
                    .fetch_optional(h.as_conn())
                    .await?;
                    Ok::<_, sqlx::Error>(match row {
                        Some(r) => Some(r.try_get::<String, _>("data")?),
                        None => None,
                    })
                })
                .map_err(st)?;
                let new_loc = edge_json
                    .and_then(|j| serde_json::from_str::<Edge>(&j).ok())
                    .and_then(|e| e.location)
                    .unwrap_or_else(|| {
                        wicked_estate_core::Location::new(
                            new_file.clone(),
                            wicked_estate_core::Span::ZERO,
                        )
                    });
                let mut node: Node = serde_json::from_str(&data)?;
                node.location = new_loc;
                kept.push(KeptImport {
                    symbol,
                    new_file,
                    new_data: serde_json::to_string(&node)?,
                });
            }
            kept
        };

        // #543: the other files' contributions to every key this file asserted with them,
        // re-asserted after the deletes (see SqliteStore::remove_file), then the file's key groups
        // and every group whose source lives in this file are dropped.
        let survivors: Vec<Edge> = rt_block(async {
            let c = h.as_conn();
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT ef.data FROM edge_files ef \
                 WHERE ef.file <> $1 \
                   AND (ef.source, ef.target, ef.kind) IN \
                       (SELECT source, target, kind FROM edge_files WHERE file = $1) \
                   AND ef.source NOT IN (SELECT symbol FROM nodes WHERE file = $1) \
                   AND EXISTS(SELECT 1 FROM edges e WHERE e.source = ef.source \
                              AND e.target = ef.target AND e.kind = ef.kind) \
                 ORDER BY ef.source, ef.target, ef.kind, ef.file",
            )
            .bind(file)
            .fetch_all(&mut *c)
            .await?;
            sqlx::query(
                "DELETE FROM edge_files \
                 WHERE (source, target, kind) IN \
                       (SELECT source, target, kind FROM edge_files WHERE file = $1) \
                    OR source IN (SELECT symbol FROM nodes WHERE file = $1)",
            )
            .bind(file)
            .execute(&mut *c)
            .await?;
            Ok::<Vec<String>, sqlx::Error>(rows)
        })
        .map_err(st)?
        .iter()
        .map(|d| serde_json::from_str::<Edge>(d))
        .collect::<std::result::Result<_, _>>()?;

        // TS-S2A: retire supported keys' base contributions by exactly the edge predicate, and
        // capture the supported rows this DELETE removes (healed below).
        let support = rt_block(pg_support_pre_delete(
            h.as_conn(),
            "file = $1 OR source IN (SELECT symbol FROM nodes WHERE file = $1)",
            Some(file),
        ))?;

        // Step 3: delete edges BEFORE nodes (subquery on nodes must still be valid).
        rt_block(
            sqlx::query(
                "DELETE FROM edges \
                 WHERE file = $1 \
                    OR source IN (SELECT symbol FROM nodes WHERE file = $1)",
            )
            .bind(file)
            .execute(h.as_conn()),
        )
        .map_err(st)?;

        // Step 4: re-home kept Import nodes (so the by-file DELETE below no longer matches
        // them), then delete nodes, unresolved_refs, files row.
        for k in &kept {
            rt_block(
                sqlx::query("UPDATE nodes SET file = $2, data = $3 WHERE symbol = $1")
                    .bind(&k.symbol)
                    .bind(&k.new_file)
                    .bind(&k.new_data)
                    .execute(h.as_conn()),
            )
            .map_err(st)?;
        }
        // The nodes and their embeddings, as SQLite's Step 3 drops them. Kept nodes (the Import
        // nodes re-homed just above, and the multi-file survivors re-homed in Step 1a) no longer
        // match `file = $1`, so their vectors stay. One statement: the vectors deleted are exactly
        // those of the node rows deleted, even if another writer re-homes a node meanwhile.
        rt_block(
            sqlx::query(
                "WITH removed AS (DELETE FROM nodes WHERE file = $1 RETURNING symbol) \
                 DELETE FROM embeddings WHERE symbol IN (SELECT symbol FROM removed)",
            )
            .bind(file)
            .execute(h.as_conn()),
        )
        .map_err(st)?;

        rt_block(
            sqlx::query("DELETE FROM unresolved_refs WHERE file = $1")
                .bind(file)
                .execute(h.as_conn()),
        )
        .map_err(st)?;

        rt_block(
            sqlx::query("DELETE FROM files WHERE path = $1")
                .bind(file)
                .execute(h.as_conn()),
        )
        .map_err(st)?;
        // Support is producer-owned: re-project every supported edge the deletes removed.
        rt_block(pg_support_post_delete(h.as_conn(), support))?;
        drop(h);
        // #543: the other asserting files still assert their edges.
        self.upsert_edges(&survivors)?;

        Ok(())
    }

    fn set_file_digest(&mut self, file: &str, digest: &str) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.set_file_digest(file, digest));
        }
        let mut h = self.conn()?;
        rt_block(
            sqlx::query(
                "INSERT INTO files(path, digest) VALUES($1, $2) \
                 ON CONFLICT(path) DO UPDATE SET digest = EXCLUDED.digest",
            )
            .bind(file)
            .bind(digest)
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    fn set_file_content(&mut self, file: &str, text: &str) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.set_file_content(file, text));
        }
        let text = &*wicked_estate_core::redact::scrub(text);
        let sha = git_blob_sha(text);
        let mut h = self.conn()?;
        // Dedup: INSERT … ON CONFLICT DO NOTHING — identical content shares one content row.
        rt_block(
            sqlx::query("INSERT INTO content(git_sha, body) VALUES($1, $2) ON CONFLICT DO NOTHING")
                .bind(&sha)
                .bind(text)
                .execute(h.as_conn()),
        )
        .map_err(st)?;
        // Upsert the files row with the git_sha pointer.
        rt_block(
            sqlx::query(
                "INSERT INTO files(path, digest, git_sha) VALUES($1, '', $2) \
                 ON CONFLICT(path) DO UPDATE SET git_sha = EXCLUDED.git_sha",
            )
            .bind(file)
            .bind(&sha)
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    fn prune_dangling_edges(&mut self) -> Result<usize> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.prune_dangling_edges());
        }
        let mut h = self.conn()?;
        // TS-S2A: a dangling supported key loses its base contribution (same predicate) but not
        // its support; it is re-projected below and not counted as pruned.
        let support = rt_block(pg_support_pre_delete(
            h.as_conn(),
            "source NOT IN (SELECT symbol FROM nodes) OR target NOT IN (SELECT symbol FROM nodes)",
            None,
        ))?;
        let result = rt_block(
            sqlx::query(
                "DELETE FROM edges \
                 WHERE source NOT IN (SELECT symbol FROM nodes) \
                    OR target NOT IN (SELECT symbol FROM nodes)",
            )
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        // #543: a pruned edge's contributions go with it (before the support heal re-projects a
        // supported key's public row, which would otherwise keep them).
        rt_block(
            sqlx::query(
                "DELETE FROM edge_files WHERE NOT EXISTS(SELECT 1 FROM edges e \
                   WHERE e.source = edge_files.source AND e.target = edge_files.target \
                     AND e.kind = edge_files.kind)",
            )
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        let restored = rt_block(pg_support_post_delete(h.as_conn(), support))?;
        Ok((result.rows_affected() as usize).saturating_sub(restored))
    }

    fn set_repo_info(&mut self, info: &RepoInfo) -> Result<()> {
        self.meta_set("repo_commit", info.commit.as_deref().unwrap_or(""))?;
        self.meta_set("repo_branch", info.branch.as_deref().unwrap_or(""))?;
        self.meta_set("repo_remote", info.remote.as_deref().unwrap_or(""))?;
        self.meta_set("repo_dirty", if info.dirty { "1" } else { "0" })?;
        Ok(())
    }

    fn log_change(&mut self, op: ChangeOp, target: &str) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.log_change(op, target));
        }
        let op_str = match op {
            ChangeOp::Upsert => "upsert",
            ChangeOp::Remove => "remove",
        };
        let mut h = self.conn()?;
        rt_block(
            sqlx::query("INSERT INTO changes(op, target) VALUES($1, $2)")
                .bind(op_str)
                .bind(target)
                .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    fn set_node_semantics(
        &mut self,
        symbol: &SymbolId,
        description: Option<&str>,
        requirement: Option<&str>,
        validation: Option<&wicked_estate_core::ValidationClaim>,
    ) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| {
                s.set_node_semantics(symbol, description, requirement, validation)
            });
        }
        let description = wicked_estate_core::redact::scrub_opt(description);
        let requirement = wicked_estate_core::redact::scrub_opt(requirement);
        let (description, requirement) = (description.as_deref(), requirement.as_deref());
        if description.is_none() && requirement.is_none() && validation.is_none() {
            return Ok(());
        }
        let mut h = self.conn()?;
        let in_batch = matches!(&h, ConnHandle::Tx(_));
        rt_block(async {
            // A real transaction outside a batch, a SAVEPOINT inside one, like support
            // replacement. The lock covers the exists-check and every partial update (#463).
            use sqlx::Connection;
            let mut tx = h.as_conn().begin().await.map_err(st)?;
            let result = async {
                if !in_batch {
                    // Each statement must see a fresh snapshot after the lock wait, even on a
                    // server whose default isolation is REPEATABLE READ or SERIALIZABLE.
                    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                        .execute(&mut *tx)
                        .await
                        .map_err(st)?;
                }
                pg_semantics_lock(&mut tx, true).await?;
                let exists = sqlx::query("SELECT 1 AS exists_flag FROM nodes WHERE symbol = $1")
                    .bind(&symbol.0)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(st)?
                    .is_some();
                if !exists {
                    return Ok(());
                }

                if let Some(d) = description {
                    sqlx::query("UPDATE nodes SET description = $2 WHERE symbol = $1")
                        .bind(&symbol.0)
                        .bind(d)
                        .execute(&mut *tx)
                        .await
                        .map_err(st)?;
                }
                if let Some(r) = requirement {
                    sqlx::query("UPDATE nodes SET requirement = $2 WHERE symbol = $1")
                        .bind(&symbol.0)
                        .bind(r)
                        .execute(&mut *tx)
                        .await
                        .map_err(st)?;
                }
                if let Some(claim) = validation {
                    // Flag, author and timestamp move in ONE statement. Splitting them would allow
                    // a validated row with no author — the unattributable state `ValidationClaim`
                    // exists to make unrepresentable (mirrors SqliteStore).
                    let flag: i64 = claim.validated as i64;
                    let now: i64 = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    sqlx::query(
                        "UPDATE nodes SET requirement_validated = $2, \
                         requirement_validated_by = $3, requirement_validated_at = $4 \
                         WHERE symbol = $1",
                    )
                    .bind(&symbol.0)
                    .bind(flag)
                    .bind(&claim.by)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(st)?;
                }
                Ok::<(), Error>(())
            }
            .await;
            match result {
                Ok(()) => tx.commit().await.map_err(st),
                Err(e) => match tx.rollback().await {
                    Ok(()) => Err(e),
                    Err(rollback) => Err(e.with_note(format!(
                        "rolling the semantic update back also failed ({rollback})"
                    ))),
                },
            }
        })
    }

    fn can_restore_node_semantics(&self) -> bool {
        true
    }

    fn restore_node_semantics(
        &mut self,
        symbol: &SymbolId,
        semantics: &NodeSemantics,
    ) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.restore_node_semantics(symbol, semantics));
        }
        // All five columns in one statement: the original validator and time kept (not
        // re-stamped), while description/requirement pass through the same redaction backstop
        // `set_node_semantics` uses (#438). No-op when the symbol is not a node.
        let description = wicked_estate_core::redact::scrub_opt(semantics.description.as_deref())
            .map(|c| c.into_owned());
        let requirement = wicked_estate_core::redact::scrub_opt(semantics.requirement.as_deref())
            .map(|c| c.into_owned());
        let mut h = self.conn()?;
        rt_block(
            sqlx::query(
                "UPDATE nodes SET description = $2, requirement = $3, requirement_validated = $4, \
                 requirement_validated_by = $5, requirement_validated_at = $6 WHERE symbol = $1",
            )
            .bind(&symbol.0)
            .bind(&description)
            .bind(&requirement)
            .bind(semantics.requirement_validated as i64)
            .bind(&semantics.requirement_validated_by)
            .bind(semantics.requirement_validated_at)
            .execute(h.as_conn()),
        )
        .map_err(st)?;
        Ok(())
    }

    fn annotate(&mut self, symbol: &SymbolId, mut annotation: Annotation) -> Result<()> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.annotate(symbol, annotation));
        }
        wicked_estate_core::redact::scrub_annotation(&mut annotation);
        let mut h = self.conn()?;
        rt_block(async {
            // An un-interned symbol is not a node → no-op (mirrors SqliteStore).
            let exists: bool = sqlx::query("SELECT 1 AS e FROM nodes WHERE symbol = $1")
                .bind(&symbol.0)
                .fetch_optional(h.as_conn())
                .await?
                .is_some();
            if !exists {
                return Ok::<(), sqlx::Error>(());
            }
            // Bare INSERT (NOT upsert): a symbol may carry MANY annotations, including a duplicate
            // (type, key). When ts is unset (0) let the column DEFAULT (NOW epoch) stamp it.
            if annotation.ts == 0 {
                sqlx::query(
                    "INSERT INTO annotations(node_sym, key, value, confidence, provenance, author, \"type\", source_type, extraction_method, last_verified) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                )
                .bind(&symbol.0)
                .bind(&annotation.key)
                .bind(&annotation.value)
                .bind(annotation.confidence as f32)
                .bind(&annotation.provenance)
                .bind(&annotation.author)
                .bind(&annotation.r#type)
                .bind(&annotation.source_type)
                .bind(&annotation.extraction_method)
                .bind(annotation.last_verified)
                .execute(h.as_conn())
                .await?;
            } else {
                sqlx::query(
                    "INSERT INTO annotations(node_sym, key, value, confidence, provenance, author, ts, \"type\", source_type, extraction_method, last_verified) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                )
                .bind(&symbol.0)
                .bind(&annotation.key)
                .bind(&annotation.value)
                .bind(annotation.confidence as f32)
                .bind(&annotation.provenance)
                .bind(&annotation.author)
                .bind(annotation.ts)
                .bind(&annotation.r#type)
                .bind(&annotation.source_type)
                .bind(&annotation.extraction_method)
                .bind(annotation.last_verified)
                .execute(h.as_conn())
                .await?;
            }
            Ok(())
        })
        .map_err(st)?;
        Ok(())
    }

    fn delete_annotations(
        &mut self,
        symbol: &SymbolId,
        ty: Option<&str>,
        key: &str,
    ) -> Result<usize> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.delete_annotations(symbol, ty, key));
        }
        let mut h = self.conn()?;
        let n = rt_block(async {
            // $2 IS NULL → key-only (all types); otherwise scope to (type = $2, key = $3).
            // `type` is matched as an opaque string — no per-type branching (rules-as-DATA).
            let result = sqlx::query(
                "DELETE FROM annotations \
                 WHERE node_sym = $1 AND key = $3 AND ($2::TEXT IS NULL OR \"type\" = $2)",
            )
            .bind(&symbol.0)
            .bind(ty)
            .bind(key)
            .execute(h.as_conn())
            .await?;
            Ok::<u64, sqlx::Error>(result.rows_affected())
        })
        .map_err(st)?;
        Ok(n as usize)
    }

    fn replace_edge_supports(
        &mut self,
        owner: &SupportOwner,
        generation: u64,
        facts: &[SupportFact],
    ) -> Result<SupportReplacement> {
        if !self.batch_open() {
            return self.in_implicit_batch(|s| s.replace_edge_supports(owner, generation, facts));
        }
        let facts = wicked_estate_core::support::scrub_facts(facts)?;
        let incoming = normalize_facts(&facts)?;
        let mut h = self.conn()?;
        rt_block(async {
            // `Connection::begin` on the handle's connection: a real transaction when no batch is
            // open, a SAVEPOINT inside an open batch — all-or-nothing in both modes. Inside a
            // batch the exclusive support lock is held until the batch ends.
            use sqlx::Connection;
            let mut tx = h.as_conn().begin().await.map_err(st)?;
            match pg_replace_edge_supports(&mut tx, owner, generation, incoming).await {
                Ok(report) => {
                    tx.commit().await.map_err(st)?;
                    Ok(report)
                }
                Err(e) => {
                    // Report the ORIGINAL error even if the rollback itself fails.
                    match tx.rollback().await {
                        Ok(()) => Err(e),
                        Err(rollback) => Err(e.with_note(format!(
                            "rolling the replacement back also failed ({rollback})"
                        ))),
                    }
                }
            }
        })
    }
}

// ── GraphRead ─────────────────────────────────────────────────────────────────

impl GraphRead for PostgresStore {
    fn capabilities(&self) -> StoreCapabilities {
        StoreCapabilities {
            full_text_search: true,
            // The graph/MCP vector path (`SemanticSearch`) has no Postgres vector store yet. The
            // engines' `DomainStore` embeddings (C2) work regardless and never read this flag.
            vector_search: false,
            server_side_traversal: true,
            // begin/commit map to ONE real READ COMMITTED transaction (locked decision #8) —
            // concurrent readers never observe a partial batch.
            transactional_batch: true,
            shared_writers: true, // Postgres supports concurrent writers
        }
    }

    fn get_node(&self, id: &SymbolId) -> Result<Option<Node>> {
        let mut h = self.conn()?;
        rt_block(async {
            let row: Option<sqlx::postgres::PgRow> =
                sqlx::query("SELECT data FROM nodes WHERE symbol = $1")
                    .bind(&id.0)
                    .fetch_optional(h.as_conn())
                    .await?;
            match row {
                None => Ok::<Option<Node>, sqlx::Error>(None),
                Some(r) => {
                    let json: String = r.try_get("data")?;
                    Ok(Some(
                        serde_json::from_str::<Node>(&json)
                            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
                    ))
                }
            }
        })
        .map_err(st)
    }

    fn symbol_epoch(&self, id: &SymbolId) -> Result<Option<u64>> {
        // Live only: the JOIN against nodes returns a row ONLY when a live node exists for the
        // symbol; the gen comes from symbol_gen (which survives remove_file). No live node → None.
        let mut h = self.conn()?;
        rt_block(async {
            let row: Option<sqlx::postgres::PgRow> = sqlx::query(
                "SELECT COALESCE(sg.gen, 0) AS gen \
                 FROM nodes n \
                 LEFT JOIN symbol_gen sg ON sg.symbol = n.symbol \
                 WHERE n.symbol = $1",
            )
            .bind(&id.0)
            .fetch_optional(h.as_conn())
            .await?;
            match row {
                None => Ok::<Option<u64>, sqlx::Error>(None),
                Some(r) => {
                    let epoch: i64 = r.try_get("gen")?;
                    Ok(Some(epoch as u64))
                }
            }
        })
        .map_err(st)
    }

    fn edge_supports(
        &self,
        source: &SymbolId,
        target: &SymbolId,
        kind: &wicked_estate_core::EdgeKind,
    ) -> Result<Vec<EdgeSupport>> {
        let kind = serde_json::to_string(kind)?;
        let mut h = self.conn()?;
        let rows = rt_block(
            sqlx::query(
                "SELECT s.producer, s.snapshot, o.generation, s.fact_id, s.data \
                 FROM edge_supports s JOIN support_owners o \
                   ON o.producer = s.producer AND o.snapshot = s.snapshot \
                 WHERE s.source = $1 AND s.target = $2 AND s.kind = $3",
            )
            .bind(&source.0)
            .bind(&target.0)
            .bind(&kind)
            .fetch_all(h.as_conn()),
        )
        .map_err(st)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let generation: i64 = r.try_get("generation").map_err(st)?;
            let data: String = r.try_get("data").map_err(st)?;
            out.push(EdgeSupport::new(
                SupportOwner::new(
                    r.try_get::<String, _>("producer").map_err(st)?,
                    r.try_get::<String, _>("snapshot").map_err(st)?,
                )?,
                generation as u64,
                r.try_get::<String, _>("fact_id").map_err(st)?,
                serde_json::from_str(&data)?,
            ));
        }
        // Sorted here, not by ORDER BY: Postgres text order follows the database collation, and
        // the contract is byte order — the order MemStore and SQLite (BINARY) return.
        out.sort_by(|a, b| (&a.owner, &a.fact_id).cmp(&(&b.owner, &b.fact_id)));
        Ok(out)
    }

    fn support_generation(&self, owner: &SupportOwner) -> Result<Option<u64>> {
        let mut h = self.conn()?;
        let generation: Option<i64> = rt_block(
            sqlx::query_scalar(
                "SELECT generation FROM support_owners WHERE producer = $1 AND snapshot = $2",
            )
            .bind(&owner.producer)
            .bind(&owner.snapshot)
            .fetch_optional(h.as_conn()),
        )
        .map_err(st)?;
        Ok(generation.map(|g| g as u64))
    }

    fn support_owners(&self) -> Result<Vec<SupportOwnerState>> {
        let mut h = self.conn()?;
        let rows = rt_block(
            sqlx::query("SELECT producer, snapshot, generation FROM support_owners")
                .fetch_all(h.as_conn()),
        )
        .map_err(st)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let generation: i64 = r.try_get("generation").map_err(st)?;
            out.push(SupportOwnerState::new(
                SupportOwner::new(
                    r.try_get::<String, _>("producer").map_err(st)?,
                    r.try_get::<String, _>("snapshot").map_err(st)?,
                )?,
                generation as u64,
            ));
        }
        // Byte order, not the database collation (see `edge_supports`).
        out.sort_by(|a, b| a.owner.cmp(&b.owner));
        Ok(out)
    }

    /// (#358) `translate` folds A-Z only — the exact ASCII fold `query::name_has_prefix` defines
    /// (Postgres `lower()`/`ILIKE` fold Unicode too, which would admit rows the other stores do
    /// not). (#577) A byte-order range on `idx_nodes_name_folded_head`, bounded above by the
    /// successor when there is one ([`name_prefix_sql`]); a `LIKE` on the folded name had no
    /// index to use, so every lookup scanned `nodes`.
    fn find_symbols_by_name_prefix(&self, prefix: &str, limit: Option<usize>) -> Result<Vec<Node>> {
        let mut h = self.conn()?;
        let lo = prefix.to_ascii_lowercase();
        let head: String = lo.chars().take(NAME_HEAD_CHARS).collect();
        // Every successor of the head is one of the prefix too. Only a head of all-maximal code
        // points has none; then the statement is open above and the retain below cuts the rest.
        let bounds =
            crate::sqlite::prefix_successor(&head).zip(crate::sqlite::prefix_successor(&lo));
        let sql_limit: Option<i64> = limit.map(|l| l as i64);
        let mut nodes = rt_block(async {
            let q = sqlx::query(name_prefix_sql(bounds.is_some())).bind(&head);
            let q = match &bounds {
                Some((head_hi, hi)) => q.bind(head_hi).bind(&lo).bind(hi),
                None => q.bind(&lo),
            };
            let rows = q.bind(sql_limit).fetch_all(h.as_conn()).await?;
            let mut v = Vec::new();
            for row in rows {
                let json: String = row.try_get("data")?;
                if let Ok(n) = serde_json::from_str::<Node>(&json) {
                    v.push(n);
                }
            }
            Ok::<Vec<Node>, sqlx::Error>(v)
        })
        .map_err(st)?;
        nodes.retain(|n| wicked_estate_core::query::name_has_prefix(&n.name, prefix));
        nodes.sort_by(wicked_estate_core::query::name_prefix_order);
        Ok(nodes)
    }

    /// One statement for every query shape (X1); see [`symbol_query`].
    fn find_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>> {
        let mut qb = symbol_query(query, &self.search_mode, sqlx::QueryBuilder::new(""))?;
        let mut h = self.conn()?;
        rt_block(async {
            let rows = qb.build().fetch_all(h.as_conn()).await?;
            let mut v = Vec::with_capacity(rows.len());
            for row in rows {
                let json: String = row.try_get("data")?;
                if let Ok(n) = serde_json::from_str::<Node>(&json) {
                    v.push(n);
                }
            }
            Ok::<Vec<Node>, sqlx::Error>(v)
        })
        .map_err(st)
    }

    fn neighbors(&self, id: &SymbolId, dir: Direction) -> Result<Vec<Edge>> {
        let sql = match dir {
            Direction::Dependents => "SELECT data FROM edges WHERE target = $1",
            Direction::Dependencies => "SELECT data FROM edges WHERE source = $1",
            Direction::Both => "SELECT data FROM edges WHERE source = $1 OR target = $1",
        };
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query(sql).bind(&id.0).fetch_all(h.as_conn()).await?;
            let mut out = Vec::new();
            for row in rows {
                let json: String = row.try_get("data")?;
                if let Ok(e) = serde_json::from_str::<Edge>(&json) {
                    out.push(e);
                }
            }
            Ok::<Vec<Edge>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn traverse(&self, start: &SymbolId, spec: &TraversalSpec) -> Result<Subgraph> {
        // cte_reach fetches up to max_nodes+1 rows (fencepost probe).  More than max_nodes
        // means the result was cut by the database LIMIT.  For Both direction we merge two
        // such results (each capped at max_nodes+1); the combined unique set can exceed
        // max_nodes, so we sort by depth, keep min-depth per node via the merge, then
        // truncate to max_nodes and flag truncated if anything was dropped.
        // `Both` ORs the two directions' horizon flags: a cut in EITHER direction makes the
        // merged subgraph incomplete.
        let (depths, node_cap, depth_horizon): (BTreeMap<String, u32>, bool, bool) =
            match spec.direction {
                Direction::Both => {
                    let (mut merged, h1) = self.cte_reach(start, Direction::Dependents, spec)?;
                    let (other, h2) = self.cte_reach(start, Direction::Dependencies, spec)?;
                    for (k, v) in other {
                        // Keep the minimum depth when a node is reachable from both directions.
                        merged
                            .entry(k)
                            .and_modify(|e| *e = (*e).min(v))
                            .or_insert(v);
                    }
                    let was_truncated = merged.len() > spec.max_nodes;
                    // Sort by depth and keep only the closest max_nodes nodes.
                    let mut pairs: Vec<(String, u32)> = merged.into_iter().collect();
                    pairs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                    pairs.truncate(spec.max_nodes);
                    (pairs.into_iter().collect(), was_truncated, h1 || h2)
                }
                d => {
                    let (raw, horizon) = self.cte_reach(start, d, spec)?;
                    // cte_reach fetches max_nodes+1; more than max_nodes means something was cut.
                    let was_truncated = raw.len() > spec.max_nodes;
                    // #226: truncate by depth (then id), never by id alone — the map is ordered by
                    // symbol id, so a bare truncate could drop a near node and keep a far one.
                    let mut pairs: Vec<(String, u32)> = raw.into_iter().collect();
                    pairs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                    pairs.truncate(spec.max_nodes);
                    (pairs.into_iter().collect(), was_truncated, horizon)
                }
            };

        let mut nodes = Vec::new();
        if let Some(n) = self.get_node(start)? {
            nodes.push(n);
        }
        for id in depths.keys() {
            if let Some(n) = self.get_node(&SymbolId(id.clone()))? {
                nodes.push(n);
            }
        }

        // Induced edges: neighbors of start + all reached nodes in the traversal direction.
        let mut edges = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut anchors: Vec<SymbolId> = vec![start.clone()];
        anchors.extend(depths.keys().map(|k| SymbolId(k.clone())));
        for a in &anchors {
            for e in self.neighbors(a, spec.direction)? {
                // The walk's own admission rule (#361): an edge of a kind the spec did not ask
                // for, or below its confidence floor, is not part of the answer even when both
                // ends were reached over admitted edges.
                if !spec.admits(&e) {
                    continue;
                }
                if seen.insert(e.dedup_key()) {
                    edges.push(e);
                }
            }
        }

        Ok(Subgraph {
            nodes,
            edges,
            depths,
            ..Default::default()
        }
        .with_caps(node_cap, depth_horizon))
    }

    fn all_nodes(&self) -> Result<Vec<Node>> {
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query("SELECT data FROM nodes")
                .fetch_all(h.as_conn())
                .await?;
            let mut out = Vec::new();
            for row in rows {
                let json: String = row.try_get("data")?;
                if let Ok(n) = serde_json::from_str::<Node>(&json) {
                    out.push(n);
                }
            }
            Ok::<Vec<Node>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn all_edges(&self) -> Result<Vec<Edge>> {
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query("SELECT data FROM edges")
                .fetch_all(h.as_conn())
                .await?;
            let mut out = Vec::new();
            for row in rows {
                let json: String = row.try_get("data")?;
                if let Ok(e) = serde_json::from_str::<Edge>(&json) {
                    out.push(e);
                }
            }
            Ok::<Vec<Edge>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn unresolved_refs_for_name(&self, name: &str) -> Result<Vec<UnresolvedRef>> {
        use wicked_estate_core::{Location, Span};
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query(
                "SELECT from_sym, raw_name, kind, file, line, start_byte, end_byte \
                 FROM unresolved_refs WHERE raw_name = $1",
            )
            .bind(name)
            .fetch_all(h.as_conn())
            .await?;
            let mut out = Vec::new();
            for row in rows {
                let from_sym: String = row.try_get("from_sym")?;
                let raw_name: String = row.try_get("raw_name")?;
                let kind_json: String = row.try_get("kind")?;
                let file: String = row.try_get("file")?;
                let line: i64 = row.try_get("line")?;
                let start_byte: i64 = row.try_get("start_byte")?;
                let end_byte: i64 = row.try_get("end_byte")?;
                let kind = serde_json::from_str(&kind_json)
                    .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
                // start_byte/end_byte read from their columns (admissibility F-B); the
                // remaining span fields are not persisted and reconstruct as 0.
                let location = Location::new(
                    file,
                    Span {
                        start_line: line as u32,
                        start_byte: start_byte as u32,
                        end_byte: end_byte as u32,
                        start_col: 0,
                        end_line: 0,
                        end_col: 0,
                    },
                );
                out.push(UnresolvedRef {
                    from: SymbolId(from_sym),
                    raw_name,
                    kind,
                    location,
                    hints: Default::default(),
                });
            }
            Ok::<Vec<UnresolvedRef>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn count_unresolved_refs_from(&self, from: &[SymbolId]) -> Result<Option<u64>> {
        let from: BTreeSet<&str> = from.iter().map(|id| id.as_str()).collect();
        if from.is_empty() {
            return Ok(Some(0));
        }
        let from: Vec<String> = from.into_iter().map(str::to_string).collect();
        let mut h = self.conn()?;
        rt_block(async {
            let row =
                sqlx::query("SELECT COUNT(*) AS c FROM unresolved_refs WHERE from_sym = ANY($1)")
                    .bind(from)
                    .fetch_one(h.as_conn())
                    .await?;
            let count: i64 = row.try_get("c")?;
            Ok::<Option<u64>, sqlx::Error>(Some(count as u64))
        })
        .map_err(st)
    }

    fn indexed_files(&self) -> Result<Vec<String>> {
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query("SELECT path FROM files")
                .fetch_all(h.as_conn())
                .await?;
            // `?`, not `.ok()`. A dropped row here does not fail loudly — it silently shrinks the
            // "previously indexed" set, and the caller reads that as "this path was never indexed",
            // so a file deleted from disk is never swept. A decode failure must surface as an error,
            // not as a quietly incomplete answer.
            rows.iter()
                .map(|r| r.try_get::<String, _>("path"))
                .collect::<std::result::Result<Vec<String>, sqlx::Error>>()
        })
        .map_err(st)
    }

    fn file_digest(&self, file: &str) -> Result<Option<String>> {
        let mut h = self.conn()?;
        rt_block(async {
            let row: Option<sqlx::postgres::PgRow> =
                sqlx::query("SELECT digest FROM files WHERE path = $1")
                    .bind(file)
                    .fetch_optional(h.as_conn())
                    .await?;
            Ok::<Option<String>, sqlx::Error>(row.and_then(|r| r.try_get("digest").ok()))
        })
        .map_err(st)
    }

    fn file_git_sha(&self, file: &str) -> Result<Option<String>> {
        let mut h = self.conn()?;
        rt_block(async {
            let row: Option<sqlx::postgres::PgRow> =
                sqlx::query("SELECT git_sha FROM files WHERE path = $1")
                    .bind(file)
                    .fetch_optional(h.as_conn())
                    .await?;
            Ok::<Option<String>, sqlx::Error>(
                row.and_then(|r| r.try_get::<Option<String>, _>("git_sha").ok().flatten()),
            )
        })
        .map_err(st)
    }

    fn repo_info(&self) -> Result<Option<RepoInfo>> {
        let commit = self.meta_get("repo_commit")?;
        match commit {
            None => Ok(None),
            Some(c) => {
                let branch = self.meta_get("repo_branch")?;
                let remote = self.meta_get("repo_remote")?;
                let dirty = self.meta_get("repo_dirty")?.is_some_and(|v| v == "1");
                Ok(Some(RepoInfo {
                    commit: if c.is_empty() { None } else { Some(c) },
                    branch: branch.filter(|s| !s.is_empty()),
                    remote: remote.filter(|s| !s.is_empty()),
                    dirty,
                }))
            }
        }
    }

    fn changes_since(&self, cursor: u64) -> Result<Vec<Change>> {
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query(
                "SELECT seq, op, target FROM changes \
                 WHERE seq > $1 ORDER BY seq ASC LIMIT 10000",
            )
            .bind(cursor as i64)
            .fetch_all(h.as_conn())
            .await?;
            let mut out = Vec::new();
            for row in rows {
                let seq: i64 = row.try_get("seq")?;
                let op_str: String = row.try_get("op")?;
                let target: String = row.try_get("target")?;
                let op = match op_str.as_str() {
                    "remove" => ChangeOp::Remove,
                    _ => ChangeOp::Upsert,
                };
                out.push(Change {
                    seq: seq as u64,
                    op,
                    target,
                });
            }
            Ok::<Vec<Change>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn edge_history(&self, file: &str) -> Result<Vec<HistoricalEdge>> {
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query(
                "SELECT archived_seq, git_sha, edge_json FROM edge_history \
                 WHERE file = $1 ORDER BY archived_seq DESC",
            )
            .bind(file)
            .fetch_all(h.as_conn())
            .await?;
            let mut out = Vec::new();
            for row in rows {
                let archived_seq: i64 = row.try_get("archived_seq")?;
                let git_sha: String = row.try_get("git_sha")?;
                let edge_json: String = row.try_get("edge_json")?;
                let edge: Edge = serde_json::from_str(&edge_json)
                    .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
                out.push(HistoricalEdge {
                    git_sha,
                    archived_seq: archived_seq as u64,
                    edge,
                });
            }
            Ok::<Vec<HistoricalEdge>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn file_content(&self, file: &str) -> Result<Option<String>> {
        let mut h = self.conn()?;
        rt_block(async {
            let row: Option<sqlx::postgres::PgRow> = sqlx::query(
                "SELECT c.body FROM files f \
                 JOIN content c ON c.git_sha = f.git_sha \
                 WHERE f.path = $1",
            )
            .bind(file)
            .fetch_optional(h.as_conn())
            .await?;
            Ok::<Option<String>, sqlx::Error>(row.and_then(|r| r.try_get("body").ok()))
        })
        .map_err(st)
    }

    fn symbol_source(&self, node: &Node) -> Result<Option<String>> {
        let span = node.location.span;
        if span.start_byte == 0 && span.end_byte == 0 {
            return Ok(None);
        }
        let text = match self.file_content(&node.location.file)? {
            Some(t) => t,
            None => return Ok(None),
        };
        let start = span.start_byte as usize;
        let end = span.end_byte as usize;
        if start > end || end > text.len() {
            return Ok(None);
        }
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return Ok(None);
        }
        Ok(Some(text[start..end].to_string()))
    }

    fn node_semantics(&self, symbol: &SymbolId) -> Result<Option<NodeSemantics>> {
        let mut h = self.conn()?;
        rt_block(async {
            let row: Option<sqlx::postgres::PgRow> = sqlx::query(
                "SELECT description, requirement, requirement_validated, \
                        requirement_validated_by, requirement_validated_at \
                 FROM nodes \
                 WHERE symbol = $1 \
                   AND (description IS NOT NULL \
                        OR requirement IS NOT NULL \
                        OR requirement_validated != 0 \
                        OR requirement_validated_by IS NOT NULL \
                        OR requirement_validated_at IS NOT NULL)",
            )
            .bind(&symbol.0)
            .fetch_optional(h.as_conn())
            .await?;
            match row {
                None => Ok::<Option<NodeSemantics>, sqlx::Error>(None),
                Some(r) => {
                    let description: Option<String> = r.try_get("description")?;
                    let requirement: Option<String> = r.try_get("requirement")?;
                    let validated_int: i64 = r.try_get("requirement_validated")?;
                    let by: Option<String> = r.try_get("requirement_validated_by")?;
                    let at: Option<i64> = r.try_get("requirement_validated_at")?;
                    Ok(Some(NodeSemantics {
                        description,
                        requirement,
                        requirement_validated: validated_int != 0,
                        // NULL on a row written before authorship existed: a claim nobody signed.
                        // Surfaced rather than defaulted to a plausible-looking actor (mirrors
                        // SqliteStore).
                        requirement_validated_by: by,
                        requirement_validated_at: at,
                    }))
                }
            }
        })
        .map_err(st)
    }

    fn semantics_in_files(&self, files: &[&str]) -> Result<Vec<(String, SymbolId, NodeSemantics)>> {
        let mut h = self.conn()?;
        if matches!(&h, ConnHandle::Tx(_)) {
            rt_block(pg_semantics_lock(h.as_conn(), false))?;
        }
        let files: Vec<String> = files.iter().map(|f| (*f).to_string()).collect();
        rt_block(async {
            let rows = sqlx::query(
                "SELECT file, symbol, description, requirement, requirement_validated, \
                        requirement_validated_by, requirement_validated_at \
                 FROM nodes \
                 WHERE file = ANY($1) \
                   AND (description IS NOT NULL OR requirement IS NOT NULL \
                        OR requirement_validated != 0 \
                        OR requirement_validated_by IS NOT NULL \
                        OR requirement_validated_at IS NOT NULL)",
            )
            .bind(&files)
            .fetch_all(h.as_conn())
            .await?;
            let mut out = Vec::new();
            for r in rows {
                let validated: i64 = r.try_get("requirement_validated")?;
                out.push((
                    r.try_get::<String, _>("file")?,
                    SymbolId(r.try_get::<String, _>("symbol")?),
                    NodeSemantics {
                        description: r.try_get("description")?,
                        requirement: r.try_get("requirement")?,
                        requirement_validated: validated != 0,
                        requirement_validated_by: r.try_get("requirement_validated_by")?,
                        requirement_validated_at: r.try_get("requirement_validated_at")?,
                    },
                ));
            }
            Ok::<_, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn find_by_requirement(&self, requirement: &str) -> Result<Vec<Node>> {
        let mut h = self.conn()?;
        rt_block(async {
            let rows = sqlx::query("SELECT data FROM nodes WHERE requirement = $1 ORDER BY symbol")
                .bind(requirement)
                .fetch_all(h.as_conn())
                .await?;
            let mut out = Vec::new();
            for row in rows {
                let json: String = row.try_get("data")?;
                if let Ok(n) = serde_json::from_str::<Node>(&json) {
                    out.push(n);
                }
            }
            Ok::<Vec<Node>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn annotations(&self, symbol: &SymbolId) -> Result<Vec<Annotation>> {
        let mut h = self.conn()?;
        rt_block(async {
            // Order by ts then id so identical-ts rows have a stable, insertion order.
            let rows = sqlx::query(
                "SELECT key, value, confidence, provenance, author, ts, \"type\", source_type, extraction_method, last_verified \
                 FROM annotations WHERE node_sym = $1 ORDER BY ts ASC, id ASC",
            )
            .bind(&symbol.0)
            .fetch_all(h.as_conn())
            .await?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                out.push(row_to_annotation(&r)?);
            }
            Ok::<Vec<Annotation>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn annotations_by_type(&self, ty: &str) -> Result<Vec<(SymbolId, Annotation)>> {
        let mut h = self.conn()?;
        rt_block(async {
            // idx_annotations_type_hash backs the WHERE; ordered by symbol then ts for determinism.
            let rows = sqlx::query(
                "SELECT node_sym, key, value, confidence, provenance, author, ts, \"type\", source_type, extraction_method, last_verified \
                 FROM annotations \
                 WHERE \"type\" = $1 \
                 ORDER BY node_sym ASC, ts ASC, id ASC",
            )
            .bind(ty)
            .fetch_all(h.as_conn())
            .await?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let sid: String = r.try_get("node_sym")?;
                out.push((SymbolId(sid), row_to_annotation(&r)?));
            }
            Ok::<Vec<(SymbolId, Annotation)>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn annotations_stale_since(&self, cutoff: i64) -> Result<Vec<(SymbolId, Annotation)>> {
        let mut h = self.conn()?;
        rt_block(async {
            // Freshness read: every annotation last verified STRICTLY BEFORE `cutoff`. Never-verified
            // rows (last_verified = 0) fall out for any positive cutoff. idx_annotations_last_verified
            // backs the range scan; ordered by symbol then ts, parallel to annotations_by_type.
            let rows = sqlx::query(
                "SELECT node_sym, key, value, confidence, provenance, author, ts, \"type\", source_type, extraction_method, last_verified \
                 FROM annotations \
                 WHERE last_verified < $1 \
                 ORDER BY node_sym ASC, ts ASC, id ASC",
            )
            .bind(cutoff)
            .fetch_all(h.as_conn())
            .await?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let sid: String = r.try_get("node_sym")?;
                out.push((SymbolId(sid), row_to_annotation(&r)?));
            }
            Ok::<Vec<(SymbolId, Annotation)>, sqlx::Error>(out)
        })
        .map_err(st)
    }

    fn stats(&self) -> Result<GraphStats> {
        let mut h = self.conn()?;
        rt_block(async {
            let node_count: i64 = sqlx::query("SELECT COUNT(*) AS c FROM nodes")
                .fetch_one(h.as_conn())
                .await?
                .try_get("c")?;
            let edge_count: i64 = sqlx::query("SELECT COUNT(*) AS c FROM edges")
                .fetch_one(h.as_conn())
                .await?
                .try_get("c")?;

            let file_kind = serde_json::to_string(&NodeKind::File)
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
            let file_count: i64 = sqlx::query("SELECT COUNT(*) AS c FROM nodes WHERE kind = $1")
                .bind(&file_kind)
                .fetch_one(h.as_conn())
                .await?
                .try_get("c")?;

            let unresolved_ref_count: i64 =
                sqlx::query("SELECT COUNT(*) AS c FROM unresolved_refs")
                    .fetch_one(h.as_conn())
                    .await?
                    .try_get("c")?;

            let mut nodes_by_kind = BTreeMap::new();
            {
                let rows = sqlx::query("SELECT kind, COUNT(*) AS c FROM nodes GROUP BY kind")
                    .fetch_all(h.as_conn())
                    .await?;
                for row in rows {
                    let k: String = row.try_get("kind")?;
                    let c: i64 = row.try_get("c")?;
                    nodes_by_kind.insert(k, c as u64);
                }
            }
            let mut edges_by_kind = BTreeMap::new();
            {
                let rows = sqlx::query("SELECT kind, COUNT(*) AS c FROM edges GROUP BY kind")
                    .fetch_all(h.as_conn())
                    .await?;
                for row in rows {
                    let k: String = row.try_get("kind")?;
                    let c: i64 = row.try_get("c")?;
                    edges_by_kind.insert(k, c as u64);
                }
            }

            Ok::<GraphStats, sqlx::Error>(GraphStats {
                node_count: node_count as u64,
                edge_count: edge_count as u64,
                file_count: file_count as u64,
                unresolved_ref_count: unresolved_ref_count as u64,
                nodes_by_kind,
                edges_by_kind,
                db_size_bytes: 0,
            })
        })
        .map_err(st)
    }
}

// ── SymbolIndex ───────────────────────────────────────────────────────────────

impl SymbolIndex for PostgresStore {
    fn by_name(&self, name: &str) -> Vec<Node> {
        let query = SymbolQuery {
            exact_name: Some(name.to_string()),
            ..Default::default()
        };
        self.find_symbols(&query).unwrap_or_default()
    }

    fn get(&self, id: &SymbolId) -> Option<Node> {
        self.get_node(id).ok().flatten()
    }

    fn all_nodes(&self) -> wicked_estate_core::Result<Vec<Node>> {
        GraphRead::all_nodes(self)
    }
}

#[cfg(test)]
mod ddl_tests {
    use super::{
        NAME_HEAD_CHARS, SCHEMA, SCOPE_HEAD, SCOPE_HEAD_CHARS, TOKEN_SPLIT, like_contains,
        split_ddl,
    };

    /// The generated `search_tsv2` column splits each of its three fields on the class the query
    /// splits on, so a query token and a stored token are cut the same way.
    #[test]
    fn search_tsv_splits_on_the_query_token_class() {
        assert_eq!(SCHEMA.matches(&format!("'{TOKEN_SPLIT}'")).count(), 3);
    }

    /// The prefix statement ranges on the expression the head index holds, spelled the same, and
    /// its length is the one the lookup cuts the prefix to.
    #[test]
    fn the_head_index_is_the_expression_the_prefix_statement_ranges_on() {
        let expr = folded_head!().trim_end_matches(" COLLATE \"C\"");
        assert!(
            SCHEMA.contains(&format!("(({expr}) COLLATE \"C\")")),
            "{expr}"
        );
        assert!(expr.ends_with(&format!(", {NAME_HEAD_CHARS})")), "{expr}");
    }

    /// The scope lookup ranges on the expression the scope head index holds.
    #[test]
    fn the_scope_head_index_is_the_expression_the_scope_lookup_ranges_on() {
        let expr = SCOPE_HEAD
            .trim_end_matches(" COLLATE \"C\"")
            .replace("n.scope", "scope");
        assert!(
            SCHEMA.contains(&format!("(({expr}) COLLATE \"C\")")),
            "{expr}"
        );
        assert!(expr.ends_with(&format!(", {SCOPE_HEAD_CHARS})")), "{expr}");
    }

    #[test]
    fn like_contains_takes_metacharacters_literally() {
        assert_eq!(like_contains("a_b%c\\d"), "%a\\_b\\%c\\\\d%");
        assert_eq!(like_contains(""), "%%");
    }

    #[test]
    fn split_ddl_ignores_semicolons_in_comments() {
        let sql = "-- a comment with ; and 'quotes' inside\nCREATE TABLE t (x int);\nALTER TABLE t ADD y text DEFAULT '';";
        let s = split_ddl(sql);
        assert_eq!(s.len(), 2, "exactly two real statements");
        assert!(s[0].starts_with("CREATE TABLE"));
        assert!(
            s.iter().all(|x| !x.contains("--")),
            "no comment fragments leak into statements"
        );
        assert!(
            s.iter().all(|x| x.matches('\'').count() % 2 == 0),
            "each statement has balanced quotes"
        );
    }

    #[test]
    fn real_schema_splits_into_balanced_statements() {
        // Regression: the scope-ordering comment contains ';' — must not split a statement mid-comment.
        let stmts = split_ddl(SCHEMA);
        assert!(!stmts.is_empty());
        for stmt in &stmts {
            assert!(
                !stmt.trim_start().starts_with("--"),
                "comment leaked: {stmt}"
            );
            assert_eq!(
                stmt.matches('\'').count() % 2,
                0,
                "unbalanced quotes (would error in PG): {stmt}"
            );
        }
    }
}

/// X1 on a live Postgres (skips without `TEST_POSTGRES_URL`; holds the conformance suite's
/// advisory lock): the statement `find_symbols` runs for a text query is answered from
/// `idx_nodes_search_tsv2`, not a scan of `nodes`.
#[cfg(test)]
mod text_query_plan_tests {
    use super::{PostgresStore, SearchMode, symbol_query};
    use sqlx::Row;
    use wicked_estate_core::{NodeKind, SymbolQuery};

    /// The plans of `queries` on a fresh store in `schema`, with sequential scans off (so a
    /// `Seq Scan` means no index can answer); `None` without `TEST_POSTGRES_URL`.
    fn plans(schema: &str, queries: &[SymbolQuery]) -> Option<Vec<String>> {
        let url = match std::env::var("TEST_POSTGRES_URL") {
            Ok(u) => u,
            Err(_) => {
                eprintln!("text_query_plan_tests: TEST_POSTGRES_URL not set — skipping");
                return None;
            }
        };
        const LEASE_KEY: i64 = 0x5749_434B; // "WICK", the key tests/postgres_conformance.rs holds
        let rt = tokio::runtime::Runtime::new().expect("tokio");
        let pool = rt
            .block_on(
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect(&url),
            )
            .expect("connect");
        rt.block_on(
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(LEASE_KEY)
                .execute(&pool),
        )
        .expect("lease");
        let schema = crate::PgSchema::parse(schema).expect("schema");
        drop(PostgresStore::open(&url, &schema).expect("open postgres store"));
        let plans = rt.block_on(async {
            let mut conn = pool.acquire().await.expect("conn");
            // Two statements: the simple query protocol (`raw_sql`), not a prepared one.
            let set = format!(
                "SET search_path TO {}; SET enable_seqscan = off",
                schema.quoted()
            );
            sqlx::raw_sql(&set).execute(&mut *conn).await.expect("set");
            let mut plans = Vec::new();
            for query in queries {
                let rows = symbol_query(
                    query,
                    &SearchMode::Tsvector,
                    sqlx::QueryBuilder::new("EXPLAIN "),
                )
                .expect("statement")
                .build()
                .fetch_all(&mut *conn)
                .await
                .expect("explain");
                plans.push(
                    rows.iter()
                        .map(|r| r.try_get::<String, _>(0).expect("plan line"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            sqlx::raw_sql("RESET enable_seqscan; RESET search_path")
                .execute(&mut *conn)
                .await
                .expect("reset");
            plans
        });
        rt.block_on(
            sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(LEASE_KEY)
                .execute(&pool),
        )
        .expect("unlock");
        Some(plans)
    }

    #[test]
    fn the_text_query_searches_the_gin_index() {
        // No other indexed predicate (a `kinds` filter on a small table may rightly plan
        // `idx_nodes_kind` instead): with sequential scans off, only the GIN index can answer.
        let query = SymbolQuery {
            text: Some("prompt_submit".into()),
            limit: Some(10),
            ..Default::default()
        };
        let Some(plans) = plans("pgt_text_query_plan", &[query]) else {
            return;
        };
        assert!(plans[0].contains("idx_nodes_search_tsv2"), "{}", plans[0]);
    }

    /// An exact-name lookup searches `idx_nodes_name_hash`, for a short name and for one longer
    /// than any B-tree entry could hold.
    #[test]
    fn the_exact_name_lookup_searches_the_name_hash_index() {
        let exact = |name: String| SymbolQuery {
            exact_name: Some(name),
            limit: Some(10),
            ..Default::default()
        };
        let Some(plans) = plans(
            "pgt_exact_name_plan",
            &[exact("alpha".into()), exact("a".repeat(10_000))],
        ) else {
            return;
        };
        for (shape, plan) in [("short", &plans[0]), ("long", &plans[1])] {
            assert!(!plan.contains("Seq Scan"), "{shape}: {plan}");
            assert!(
                plan.contains("idx_nodes_name_hash"),
                "{shape}: the lookup searches the name hash index: {plan}"
            );
        }
    }

    /// A scope-prefix lookup searches `idx_nodes_scope_head` in both of its arms (the scope
    /// itself, and its descendants as a byte-order range), for a prefix inside the 256-character
    /// head and for one past it. Knowledge recall's statement (its text, kinds and scope prefix)
    /// scans no table either.
    #[test]
    fn the_scope_prefix_lookup_searches_the_scope_head_index() {
        let scoped = |prefix: String, text: Option<&str>| SymbolQuery {
            text: text.map(str::to_string),
            scope_prefix: Some(prefix),
            limit: Some(10),
            ..Default::default()
        };
        let long = format!("wiki:{}", "a".repeat(300));
        // Knowledge recall's statement (`fts_list`, crates/wicked-estate-knowledge/src/engine.rs):
        // the query text, recall's three kinds (`recall_kinds`: chunk, section, concept, in that
        // order) and a canonical scope prefix. Memory recall sends no scope prefix to the store
        // (it filters scope in Rust).
        let recall = SymbolQuery {
            kinds: ["kchunk", "ksection", "kconcept"]
                .into_iter()
                .map(|k| NodeKind::Other(k.into()))
                .collect(),
            limit: None,
            ..scoped("wiki:architecture".into(), Some("billing"))
        };
        let Some(plans) = plans(
            "pgt_scope_query_plan",
            &[
                scoped("org:acme".into(), None),
                scoped(long.clone(), None),
                recall,
            ],
        ) else {
            return;
        };
        for (shape, plan) in [("short", &plans[0]), ("long", &plans[1])] {
            assert!(!plan.contains("Seq Scan"), "{shape}: {plan}");
            assert_eq!(
                plan.matches("Index Scan on idx_nodes_scope_head").count(),
                2,
                "{shape}: both arms search the scope head: {plan}"
            );
        }
        assert!(
            plans[0].contains("'org:acme/'") && plans[0].contains("'org:acme0'"),
            "{}",
            plans[0]
        );
        let head = &long[..256];
        assert!(plans[1].contains(&format!("= '{head}'")), "{}", plans[1]);
        assert!(!plans[2].contains("Seq Scan"), "recall: {}", plans[2]);
    }
}

/// #577 on a live Postgres (skips without `TEST_POSTGRES_URL`, like tests/postgres_conformance.rs,
/// and takes the same advisory lock so it never overlaps that suite's table drops).
#[cfg(test)]
mod name_prefix_plan_tests {
    use super::{PostgresStore, name_prefix_sql};
    use sqlx::Row;

    /// Both name-prefix statements search `idx_nodes_name_folded_head`, which a writer open
    /// creates on an existing database. Before #577 the lookup was a `LIKE` on the folded name with no
    /// index to match it, so every lookup scanned `nodes`. `enable_seqscan = off` makes the
    /// planner take the index whenever it can, so a `Seq Scan` here means it cannot.
    #[test]
    fn the_name_prefix_statements_search_the_folded_name_index_577() {
        let url = match std::env::var("TEST_POSTGRES_URL") {
            Ok(u) => u,
            Err(_) => {
                eprintln!("name_prefix_plan_tests: TEST_POSTGRES_URL not set — skipping");
                return;
            }
        };
        const LEASE_KEY: i64 = 0x5749_434B; // "WICK", the key tests/postgres_conformance.rs holds
        let rt = tokio::runtime::Runtime::new().expect("tokio");
        let pool = rt
            .block_on(
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect(&url),
            )
            .expect("connect");
        rt.block_on(
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(LEASE_KEY)
                .execute(&pool),
        )
        .expect("lease");
        let schema = crate::PgSchema::parse("pgf1_name_prefix_577").expect("schema");
        drop(PostgresStore::open(&url, &schema).expect("open postgres store"));
        // (head, head successor, prefix, prefix successor): the binds the lookup makes.
        let plan = |bounded: bool, binds: [&str; 4]| -> String {
            let sql = format!("EXPLAIN {}", name_prefix_sql(bounded));
            rt.block_on(async {
                let mut conn = pool.acquire().await.expect("conn");
                // Two statements: the simple query protocol (`raw_sql`), not a prepared one.
                let set = format!(
                    "SET search_path TO {}; SET enable_seqscan = off",
                    schema.quoted()
                );
                sqlx::raw_sql(&set).execute(&mut *conn).await.expect("set");
                let [head, head_hi, lo, hi] = binds;
                let q = sqlx::query(&sql).bind(head);
                let q = if bounded {
                    q.bind(head_hi).bind(lo).bind(hi)
                } else {
                    q.bind(lo)
                };
                let rows = q
                    .bind(Some(10_i64))
                    .fetch_all(&mut *conn)
                    .await
                    .expect("explain");
                sqlx::raw_sql("RESET enable_seqscan; RESET search_path")
                    .execute(&mut *conn)
                    .await
                    .expect("reset");
                rows.iter()
                    .map(|r| r.get::<String, _>(0))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        };
        let bounded = plan(true, ["alp", "alq", "alp", "alq"]);
        let open_above = plan(false, ["alp", "", "alp", ""]);
        // A prefix longer than the 256-character head: the head bounds the index scan.
        let (long, long_hi) = ("a".repeat(300), format!("{}b", "a".repeat(299)));
        let (head, head_hi) = ("a".repeat(256), format!("{}b", "a".repeat(255)));
        let long_plan = plan(true, [&head, &head_hi, &long, &long_hi]);
        let _ = rt.block_on(
            sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(LEASE_KEY)
                .execute(&pool),
        );
        // The `Index Cond` of the scan on idx_nodes_name_folded_head: a bound the planner only
        // applies as a `Filter` would still walk every name past the prefix.
        let index_cond = |p: &str| -> String {
            let mut lines = p
                .lines()
                .skip_while(|l| !l.contains("idx_nodes_name_folded_head"));
            assert!(
                lines.next().is_some(),
                "no scan on idx_nodes_name_folded_head: {p}"
            );
            lines
                .find(|l| l.trim_start().starts_with("Index Cond:"))
                .unwrap_or_else(|| panic!("the folded-name scan has no Index Cond: {p}"))
                .to_string()
        };
        for (shape, p) in [("bounded", &bounded), ("open above", &open_above)] {
            assert!(!p.contains("Seq Scan"), "{shape}: {p}");
        }
        let cond = index_cond(&bounded);
        assert!(
            cond.contains(">= 'alp'") && cond.contains("< 'alq'"),
            "both bounds are index conditions: {bounded}"
        );
        // The whole-name bounds are a filter (the recheck past the head); the head's are not.
        assert!(
            !bounded
                .lines()
                .any(|l| l.contains("Filter:") && l.contains("left(")),
            "no head bound left to a filter: {bounded}"
        );
        assert!(
            index_cond(&open_above).contains(">= 'alp'"),
            "the lower bound is an index condition: {open_above}"
        );
        assert!(!long_plan.contains("Seq Scan"), "long prefix: {long_plan}");
        let cond = index_cond(&long_plan);
        assert!(
            cond.contains(&format!(">= '{head}'")) && cond.contains(&format!("< '{head_hi}'")),
            "a long prefix's head bounds are index conditions: {long_plan}"
        );
    }
}

/// The read-snapshot guard on a live Postgres (skips without `TEST_POSTGRES_URL`; its own
/// per-process schema, dropped at the end).
#[cfg(test)]
mod snapshot_guard_tests {
    use super::{PostgresStore, rt_block};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    /// A ends its snapshot (the transaction leaves the slot and commits), B begins one on the
    /// same handle, and only then does A's guard drop. The guard must leave B's transaction
    /// alone: before the owner check it took it, so B's next read ran outside its snapshot and
    /// saw a write committed after the snapshot began.
    #[test]
    fn a_finished_snapshot_guard_never_ends_another_threads_snapshot() {
        let url = match std::env::var("TEST_POSTGRES_URL") {
            Ok(u) => u,
            Err(_) => {
                eprintln!("snapshot_guard_tests: TEST_POSTGRES_URL not set — skipping");
                return;
            }
        };
        let schema =
            crate::PgSchema::parse(&format!("pgg_{}_guard", std::process::id())).expect("schema");
        let mut writer = PostgresStore::open(&url, &schema).expect("open writer");
        writer.meta_set("guard", "before").expect("seed");
        let store = Arc::new(PostgresStore::open(&url, &schema).expect("open shared handle"));

        let mut a = store
            .begin_snapshot()
            .expect("begin A")
            .expect("A is a new snapshot");
        let tx = a.take().expect("A's transaction");
        rt_block(tx.commit()).expect("commit A");

        let (ready_tx, ready_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let b_store = Arc::clone(&store);
        let b = std::thread::spawn(move || {
            b_store.read_snapshot(|s| {
                let first = s.meta_get("guard").expect("B first read");
                ready_tx.send(()).expect("ready");
                go_rx
                    .recv_timeout(Duration::from_secs(60))
                    .expect("go signal");
                let second = s.meta_get("guard").expect("B second read");
                (first, second)
            })
        });
        ready_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("B began its snapshot");
        drop(a);
        writer
            .meta_set("guard", "after")
            .expect("write after B's snapshot began");
        go_tx.send(()).expect("go");
        let (first, second) = b.join().expect("B").expect("B's snapshot");
        assert_eq!(first.as_deref(), Some("before"));
        assert_eq!(
            second.as_deref(),
            Some("before"),
            "A's guard ended B's snapshot: B read a write committed after it began"
        );

        drop(store);
        let rt = tokio::runtime::Runtime::new().expect("tokio");
        rt.block_on(async {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await
                .expect("connect");
            sqlx::raw_sql(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                schema.quoted()
            ))
            .execute(&pool)
            .await
            .expect("drop schema");
        });
        drop(writer);
    }
}

/// The read-only statement bound on a live Postgres (wicked-crew#2131; skips without
/// `TEST_POSTGRES_URL`). The stores under test share a pool of ONE connection, so every checkout
/// is the same server session ("a writer after a reader" is the reader's own session), and each
/// step still asserts the backend pid. The test-sized bound is a unit-test-only override that a
/// guard resets even on a panic; no other unit test opens a read-only Postgres store.
#[cfg(test)]
mod read_statement_timeout_tests {
    use super::{PostgresStore, TEST_READ_STATEMENT_TIMEOUT_MS, rt_block, st, store_search_path};
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use wicked_estate_core::{GraphRead, GraphWrite};

    /// The `statement_timeout` and the backend pid a statement of `store` runs with.
    fn session(store: &PostgresStore) -> (String, i32) {
        let mut h = store.conn().expect("checkout");
        rt_block(async {
            let c = h.as_conn();
            let t: String = sqlx::query_scalar("SELECT current_setting('statement_timeout')")
                .fetch_one(&mut *c)
                .await?;
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *c)
                .await?;
            Ok::<_, sqlx::Error>((t, pid))
        })
        .expect("read the session")
    }

    /// `pg_sleep(secs)` on a checkout of `store`, its error mapped as every store read's is.
    fn sleep(store: &PostgresStore, secs: f64) -> wicked_estate_core::Result<()> {
        let mut h = store.conn()?;
        rt_block(
            sqlx::query("SELECT pg_sleep($1)")
                .bind(secs)
                .execute(h.as_conn()),
        )
        .map(|_| ())
        .map_err(st)
    }

    const NAMED: &str = "statement timed out";
    const BOUND: &str = "at most 1 s";

    /// The bound-changing test and the one that relies on the constant never run at once.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `url` with a connection default `statement_timeout`, spelled as wicked-core's bounded read
    /// writes it (wicked-apps-core `open_graph_bounded`: `options[statement_timeout]=<ms>`).
    fn with_default(url: &str, ms: u64) -> String {
        let sep = if url.contains('?') { '&' } else { '?' };
        format!("{url}{sep}options[statement_timeout]={ms}")
    }

    /// A pool of ONE connection on `url`, so every checkout is the same server session.
    fn one_connection(url: &str) -> sqlx::PgPool {
        rt_block(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(30))
                .connect(url),
        )
        .expect("a one-connection pool")
    }

    /// Sets the test-sized bound; dropping it (a panic included) restores the constant.
    struct TestBound;
    impl TestBound {
        fn set(ms: u64) -> Self {
            TEST_READ_STATEMENT_TIMEOUT_MS.store(ms, Ordering::Relaxed);
            TestBound
        }
    }
    impl Drop for TestBound {
        fn drop(&mut self) {
            TEST_READ_STATEMENT_TIMEOUT_MS.store(0, Ordering::Relaxed);
        }
    }

    #[test]
    fn a_read_only_store_is_bounded_and_a_writer_on_the_same_session_is_not() {
        let url = match std::env::var("TEST_POSTGRES_URL") {
            Ok(u) => u,
            Err(_) => {
                eprintln!("read_statement_timeout_tests: TEST_POSTGRES_URL not set — skipping");
                return;
            }
        };
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let schema =
            crate::PgSchema::parse(&format!("pgt_{}_stmt", std::process::id())).expect("schema");
        // The writable open creates the store; the stores under test then share one connection.
        drop(PostgresStore::open(&url, &schema).expect("create the store"));
        let one = one_connection(&url);
        let _bound = TestBound::set(1000);
        let mut writer = PostgresStore::with_pool(one.clone(), store_search_path(&schema), false);
        let reader = PostgresStore::with_pool(one.clone(), store_search_path(&schema), true);

        // A read-only checkout runs with the bound, and a statement past it is a named error.
        let (t, pid) = session(&reader);
        assert_eq!(t, "1s", "a read-only checkout sets the bound");
        let err = sleep(&reader, 3.0).expect_err("a read past the bound must fail, not answer");
        let shown = err.to_string();
        assert!(
            shown.contains(NAMED) && shown.contains(BOUND),
            "named error, got: {shown}"
        );

        // A writer checked out after it, on the same session, has no bound.
        assert_eq!(
            session(&writer),
            ("0".to_string(), pid),
            "a writer never keeps a reader's statement bound"
        );
        sleep(&writer, 1.5).expect("a writer's statement runs past the read bound");

        // A read-only checkout after the writer gets the bound back.
        assert_eq!(
            session(&reader),
            ("1s".to_string(), pid),
            "a read-only checkout after a writer is bounded again"
        );

        // A writer's batch begins on the session the reader just set up (no session_setup on
        // that path), and still runs unbounded.
        writer.begin_batch().expect("begin batch");
        assert_eq!(
            session(&writer),
            ("0".to_string(), pid),
            "a writer's batch never keeps a reader's statement bound"
        );
        writer.commit_batch().expect("commit batch");

        // A read-only snapshot begins on a session a writer set up (no session_setup on that
        // path either), and is bounded.
        assert_eq!(session(&writer), ("0".to_string(), pid));
        assert_eq!(
            reader.read_snapshot(session).expect("read snapshot"),
            ("1s".to_string(), pid),
            "a read-only snapshot is bounded"
        );

        // A real read on a store that stalls (its table locked by another session) ends with
        // the named error instead of waiting forever. Without the bound it would never return,
        // so it runs on a thread the test stops waiting for.
        let holder = rt_block(async {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await?;
            let mut tx = pool.begin().await?;
            sqlx::query(&format!(
                "LOCK TABLE {}.nodes IN ACCESS EXCLUSIVE MODE",
                schema.quoted()
            ))
            .execute(&mut *tx)
            .await?;
            Ok::<_, sqlx::Error>((pool, tx))
        })
        .expect("lock the store's nodes table");
        let reader = std::sync::Arc::new(reader);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let stalled = std::sync::Arc::clone(&reader);
        std::thread::spawn(move || {
            let _ = done_tx.send(stalled.all_nodes().map(|n| n.len()));
        });
        let answer = done_rx.recv_timeout(Duration::from_secs(20));
        let (pool, tx) = holder;
        rt_block(tx.rollback()).expect("release the lock");
        let err = answer
            .expect("a read behind a held lock must end within the bound")
            .expect_err("a stalled read must fail, never answer empty");
        let shown = err.to_string();
        assert!(
            shown.contains(NAMED) && shown.contains(BOUND),
            "named error, got: {shown}"
        );

        drop(reader);
        drop(writer);
        rt_block(async {
            sqlx::raw_sql(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                schema.quoted()
            ))
            .execute(&pool)
            .await
        })
        .expect("drop schema");
        rt_block(pool.close());
        rt_block(one.close());
    }

    /// A connection opened with its own `statement_timeout` (wicked-core's lease read opens its
    /// pool with 10 s, below its 12 s caller deadline) keeps it: a reader runs under the lower of
    /// that and the read bound, and a writer goes back to it, never to 0 (estate#753 R-B).
    #[test]
    fn a_connections_own_statement_timeout_is_kept() {
        let url = match std::env::var("TEST_POSTGRES_URL") {
            Ok(u) => u,
            Err(_) => {
                eprintln!("read_statement_timeout_tests: TEST_POSTGRES_URL not set — skipping");
                return;
            }
        };
        // The constant (30 s) is the bound here.
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let schema =
            crate::PgSchema::parse(&format!("pgt_{}_dflt", std::process::id())).expect("schema");
        drop(PostgresStore::open(&url, &schema).expect("create the store"));
        let path = store_search_path(&schema);
        let read = |pool: &sqlx::PgPool| PostgresStore::with_pool(pool.clone(), path.clone(), true);
        let write =
            |pool: &sqlx::PgPool| PostgresStore::with_pool(pool.clone(), path.clone(), false);

        // A 10 s default, below the read bound: everyone keeps 10 s.
        let one = one_connection(&with_default(&url, 10_000));
        let (reader, mut writer) = (read(&one), write(&one));
        let (t, pid) = session(&reader);
        assert_eq!(
            t, "10s",
            "a read-only checkout keeps a lower connection default"
        );
        assert_eq!(
            session(&writer),
            ("10s".to_string(), pid),
            "a writer goes back to the connection default, not 0"
        );
        assert_eq!(session(&reader), ("10s".to_string(), pid));
        writer.begin_batch().expect("begin batch");
        assert_eq!(
            session(&writer),
            ("10s".to_string(), pid),
            "a writer's batch keeps the connection default"
        );
        writer.commit_batch().expect("commit batch");
        assert_eq!(
            reader.read_snapshot(session).expect("read snapshot"),
            ("10s".to_string(), pid),
            "a read-only snapshot keeps a lower connection default"
        );
        drop((reader, writer));
        rt_block(one.close());

        // A 60 s default, above the read bound: a reader is cut to 30 s, a writer keeps 60 s.
        let one = one_connection(&with_default(&url, 60_000));
        let (reader, mut writer) = (read(&one), write(&one));
        let (t, pid) = session(&reader);
        assert_eq!(
            t, "30s",
            "a read-only checkout is never above the read bound"
        );
        assert_eq!(session(&writer), ("1min".to_string(), pid));
        writer.begin_batch().expect("begin batch");
        assert_eq!(session(&writer), ("1min".to_string(), pid));
        writer.commit_batch().expect("commit batch");
        assert_eq!(
            reader.read_snapshot(session).expect("read snapshot"),
            ("30s".to_string(), pid)
        );
        drop((reader, writer));
        rt_block(async {
            sqlx::raw_sql(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                schema.quoted()
            ))
            .execute(&one)
            .await
        })
        .expect("drop schema");
        rt_block(one.close());
    }
}

/// #764: a driver error reaches the caller as a structured kind plus SQLSTATE, from a real server.
/// Needs `TEST_POSTGRES_URL`; skips without one.
#[cfg(test)]
mod error_kind_tests {
    use super::{Error, ddl_error, st};
    use sqlx::Connection;
    use wicked_estate_core::ErrorKind;

    ///
    /// Without a server the tests skip, visibly; with `WICKED_REQUIRE_PG` set (the conformance
    /// job) a missing `TEST_POSTGRES_URL` fails them instead of passing vacuously.
    fn url() -> Option<String> {
        url_from(
            std::env::var("TEST_POSTGRES_URL").ok(),
            std::env::var("WICKED_REQUIRE_PG").is_ok(),
        )
    }

    fn url_from(url: Option<String>, require: bool) -> Option<String> {
        let url = url.filter(|u| !u.is_empty());
        if url.is_none() {
            assert!(
                !require,
                "WICKED_REQUIRE_PG is set but TEST_POSTGRES_URL is not"
            );
            eprintln!("error_kind_tests: TEST_POSTGRES_URL not set: SKIPPED (not verified)");
        }
        url
    }

    #[test]
    #[should_panic(expected = "WICKED_REQUIRE_PG is set")]
    fn required_pg_missing_url_fails() {
        url_from(None, true);
    }

    #[test]
    fn unrequired_pg_missing_url_skips() {
        assert_eq!(url_from(Some(String::new()), false), None);
        assert_eq!(url_from(Some("x".into()), true).as_deref(), Some("x"));
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Runtime::new().expect("tokio").block_on(f)
    }

    fn expect(e: sqlx::Error, kind: ErrorKind, state: Option<&str>) -> Error {
        let err = st(e);
        assert_eq!((err.kind(), err.sqlstate()), (kind, state), "{err}");
        err
    }

    #[test]
    fn read_only_transaction_is_read_only() {
        let Some(url) = url() else { return };
        run(async {
            let mut c = sqlx::PgConnection::connect(&url).await.expect("connect");
            let mut tx = c.begin().await.expect("begin");
            sqlx::query("SET TRANSACTION READ ONLY")
                .execute(&mut *tx)
                .await
                .expect("ro");
            let e = sqlx::query("CREATE TABLE errkind_ro (a int)")
                .execute(&mut *tx)
                .await
                .expect_err("read-only refuses a write");
            let err = expect(e, ErrorKind::ReadOnly, Some("25006"));
            assert!(ErrorKind::ReadOnly.is_outage() && err.to_string().contains("read-only"));
        });
    }

    #[test]
    fn statement_timeout_is_timeout() {
        let Some(url) = url() else { return };
        run(async {
            let mut c = sqlx::PgConnection::connect(&url).await.expect("connect");
            sqlx::query("SET statement_timeout = 50")
                .execute(&mut c)
                .await
                .expect("set");
            let e = sqlx::query("SELECT pg_sleep(5)")
                .execute(&mut c)
                .await
                .expect_err("times out");
            let err = expect(e, ErrorKind::Timeout, Some("57014"));
            assert!(!err.kind().is_retryable() && !err.kind().is_outage());
        });
    }

    #[test]
    fn serialization_failure_and_constraint() {
        let Some(url) = url() else { return };
        run(async {
            let (mut a, mut b) = (
                sqlx::PgConnection::connect(&url).await.expect("a"),
                sqlx::PgConnection::connect(&url).await.expect("b"),
            );
            sqlx::raw_sql(
                "DROP TABLE IF EXISTS errkind_ser; \
                 CREATE TABLE errkind_ser (id int PRIMARY KEY, v int); \
                 INSERT INTO errkind_ser VALUES (1, 0)",
            )
            .execute(&mut a)
            .await
            .expect("setup");
            let dup = sqlx::query("INSERT INTO errkind_ser VALUES (1, 9)")
                .execute(&mut a)
                .await
                .expect_err("duplicate key");
            expect(dup, ErrorKind::Constraint, Some("23505"));
            let mut t1 = a.begin().await.expect("t1");
            sqlx::raw_sql(
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; SELECT v FROM errkind_ser",
            )
            .execute(&mut *t1)
            .await
            .expect("snapshot");
            sqlx::query("UPDATE errkind_ser SET v = 1")
                .execute(&mut b)
                .await
                .expect("other writer");
            let e = sqlx::query("UPDATE errkind_ser SET v = 2")
                .execute(&mut *t1)
                .await
                .expect_err("concurrent update");
            let err = expect(e, ErrorKind::Serialization, Some("40001"));
            assert!(err.kind().is_retryable());
            drop(t1);
            sqlx::query("DROP TABLE errkind_ser")
                .execute(&mut b)
                .await
                .expect("drop");
        });
    }

    #[test]
    fn deadlock_is_deadlock() {
        let Some(url) = url() else { return };
        run(async {
            let mut s = sqlx::PgConnection::connect(&url).await.expect("s");
            sqlx::raw_sql(
                "DROP TABLE IF EXISTS errkind_dl; CREATE TABLE errkind_dl (id int PRIMARY KEY); \
                 INSERT INTO errkind_dl VALUES (1), (2)",
            )
            .execute(&mut s)
            .await
            .expect("setup");
            let (u1, u2) = (url.clone(), url.clone());
            let w = |u: String, first: i32, second: i32| async move {
                let mut c = sqlx::PgConnection::connect(&u).await.expect("c");
                let mut tx = c.begin().await.expect("begin");
                sqlx::query("SELECT id FROM errkind_dl WHERE id = $1 FOR UPDATE")
                    .bind(first)
                    .execute(&mut *tx)
                    .await
                    .expect("first");
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                sqlx::query("SELECT id FROM errkind_dl WHERE id = $1 FOR UPDATE")
                    .bind(second)
                    .execute(&mut *tx)
                    .await
                    .err()
            };
            let (r1, r2) = tokio::join!(w(u1, 1, 2), w(u2, 2, 1));
            let victim = r1.or(r2).expect("one side is the deadlock victim");
            expect(victim, ErrorKind::Deadlock, Some("40P01"));
            sqlx::query("DROP TABLE errkind_dl")
                .execute(&mut s)
                .await
                .expect("drop");
        });
    }

    #[test]
    fn lost_connection_is_connection() {
        let Some(url) = url() else { return };
        run(async {
            let mut c = sqlx::PgConnection::connect(&url).await.expect("connect");
            // The server kills this backend: the client sees an admin shutdown (57P01) or a closed socket.
            let e = sqlx::query("SELECT pg_terminate_backend(pg_backend_pid())")
                .execute(&mut c)
                .await
                .expect_err("backend terminated");
            let err = st(e);
            assert_eq!(err.kind(), ErrorKind::Connection, "{err}");
            assert!(ErrorKind::Connection.is_outage());
            // The next statement on the dead connection is a transport failure with no SQLSTATE.
            let e = sqlx::query("SELECT 1")
                .execute(&mut c)
                .await
                .expect_err("dead socket");
            expect(e, ErrorKind::Connection, None);
        });
    }

    #[test]
    fn unreachable_server_is_connection() {
        let e = run(sqlx::PgConnection::connect("postgres://127.0.0.1:1/x")).expect_err("refused");
        let err = st(e);
        assert_eq!(
            (err.kind(), err.sqlstate()),
            (ErrorKind::Connection, None),
            "{err}"
        );
    }

    #[test]
    fn protocol_fault_is_other_and_pool_timeout_is_connection() {
        let err = st(sqlx::Error::Protocol("bad frame".into()));
        assert_eq!((err.kind(), err.sqlstate()), (ErrorKind::Other, None));
        let err = st(sqlx::Error::PoolTimedOut);
        assert_eq!((err.kind(), err.sqlstate()), (ErrorKind::Connection, None));
        for e in [sqlx::Error::PoolClosed, sqlx::Error::WorkerCrashed] {
            assert_eq!(st(e).kind(), ErrorKind::Other);
        }
    }

    #[test]
    fn ddl_denied_keeps_sqlstate() {
        let Some(url) = url() else { return };
        run(async {
            // A role with no CREATE on the database: CREATE SCHEMA is refused with 42501.
            let mut c = sqlx::PgConnection::connect(&url).await.expect("connect");
            sqlx::raw_sql(
                "DROP ROLE IF EXISTS errkind_nogrant; CREATE ROLE errkind_nogrant; \
                 SET ROLE errkind_nogrant",
            )
            .execute(&mut c)
            .await
            .expect("role");
            let e = sqlx::query("CREATE SCHEMA errkind_denied")
                .execute(&mut c)
                .await
                .expect_err("denied");
            let schema =
                crate::PgSchema::for_store(crate::PgStoreKind::Memory, None).expect("schema");
            let err = ddl_error(&schema, e);
            assert_eq!(err.sqlstate(), Some("42501"), "{err}");
            sqlx::raw_sql("RESET ROLE; DROP ROLE errkind_nogrant")
                .execute(&mut c)
                .await
                .expect("cleanup");
        });
    }

    /// Both rollback-also-failed wrappers keep the original kind and SQLSTATE, and the display
    /// form parses the same (the wrapper once added a second `storage error:` prefix).
    #[test]
    fn rollback_wrap_keeps_kind() {
        let e =
            Error::storage_classified(wicked_estate_core::ErrorKind::ReadOnly, Some("25006"), "ro")
                .with_note("rolling the batch back also failed (x)");
        assert_eq!(
            (e.kind(), e.sqlstate()),
            (ErrorKind::ReadOnly, Some("25006"))
        );
        let shown = e.to_string();
        assert_eq!(
            ErrorKind::from_message(&shown),
            Some((ErrorKind::ReadOnly, Some("25006")))
        );
    }
}
