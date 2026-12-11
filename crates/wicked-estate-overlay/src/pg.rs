//! The cross-edge overlay on a team Postgres (C5): [`PgXedgeStore`] / [`PgXedgeReader`], the
//! Postgres side of the [`XedgeWrite`] / [`XedgeRead`] seam, in a schema of its own (ruling D-2:
//! one team database, a schema per store). It passes the same conformance suite as `xedge.db`.
//!
//! How it matches SQLite:
//! - Every text column of the edge tables is `COLLATE "C"`, so ordering and the owner-prefix
//!   range read compare bytes, as SQLite's `BINARY` collation does.
//! - Epochs are `BIGINT` and confidence is `DOUBLE PRECISION` (SQLite's `INTEGER` and `REAL`).
//! - `data_version` is a `meta` row that every write that changes rows bumps in its own
//!   transaction, so it becomes visible exactly when the write does. SQLite's
//!   `PRAGMA data_version` ignores the reading connection's own commits; this row counts every
//!   commit. Readers only compare it for equality around a read, so an own commit can only cause
//!   one extra re-read.
//! - Reads and writes name tables with their schema (`"<schema>".xedges`), so they do not depend
//!   on the pooled connection's `search_path`.
//!
//! The schema and its tables are brought up by the store crate's one gated-DDL path
//! ([`bring_up`]), the same path as the graph store's.

use std::sync::Arc;

use sqlx::Row;
use wicked_estate_core::{Error, Result};

use crate::seam::{XedgeRead, XedgeWrite};
use crate::typed::{check_typed, prefix_upper};
use crate::xedge::XEDGE_SCHEMA_VERSION;
use crate::{Endpoint, TypedXEdge, XEdge};
use wicked_estate_store::PgSchema;
use wicked_estate_store::postgres::{
    MIGRATE_CHUNK, SCHEMA_DDL_KEY, SchemaDdl, bring_up, bump_data_version_sql, rt_block,
    shared_pool,
};

fn pg_err(e: sqlx::Error) -> Error {
    Error::Invalid(format!("xedge (postgres): {e}"))
}

struct Inner {
    pool: sqlx::PgPool,
    /// The quoted schema name, e.g. `"estate_xedge"`.
    schema: String,
    /// Opened by [`PgXedgeStore::open_readonly`]: every write is refused.
    read_only: bool,
}

impl Inner {
    fn t(&self, table: &str) -> String {
        format!("{}.{table}", self.schema)
    }

    /// The overlay tables this schema does not have yet (one statement, one snapshot).
    async fn missing_on<'e, E>(&self, ex: E) -> std::result::Result<Vec<&'static str>, sqlx::Error>
    where
        E: sqlx::PgExecutor<'e>,
    {
        let names: Vec<String> = TABLES.iter().map(|t| self.t(t)).collect();
        let present: Vec<bool> = sqlx::query_scalar(
            "SELECT to_regclass(t) IS NOT NULL FROM unnest($1::TEXT[]) WITH ORDINALITY AS u(t, i)
             ORDER BY i",
        )
        .bind(&names)
        .fetch_all(ex)
        .await?;
        Ok(TABLES
            .iter()
            .zip(present)
            .filter(|(_, p)| !p)
            .map(|(t, _)| *t)
            .collect())
    }

    fn missing_tables(&self) -> Result<Vec<&'static str>> {
        rt_block(self.missing_on(&self.pool)).map_err(pg_err)
    }
}

/// The xedge overlay in a Postgres schema.
pub struct PgXedgeStore {
    inner: Arc<Inner>,
}

/// A read handle on a [`PgXedgeStore`]'s schema (shares its pool).
#[derive(Clone)]
pub struct PgXedgeReader {
    inner: Arc<Inner>,
}

const PLAIN_COLS: &str =
    "src_engine, src_id, src_epoch, tgt_engine, tgt_id, tgt_epoch, rel, confidence, provenance";
const TYPED_COLS: &str =
    "src_store, src_id, src_epoch, tgt_store, tgt_id, tgt_epoch, rel, owner, confidence, meta";
const ORDER_TYPED: &str = "ORDER BY rel, src_store, src_id, tgt_store, tgt_id, owner";

/// The overlay's tables and indexes, brought up by the store crate's one gated-DDL path
/// ([`bring_up`]): its SHA-1 is the version recorded in `meta`, so a change runs once.
///
/// `meta` has exactly the graph store's column types, without `COLLATE "C"`: both read it with
/// the same SQL text on one shared pool, and Postgres refuses a cached statement whose result
/// type (collation included) changes with the `search_path`.
const OVERLAY_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS xedges (
    src_engine TEXT COLLATE "C" NOT NULL,
    src_id     TEXT COLLATE "C" NOT NULL,
    src_epoch  BIGINT NOT NULL,
    tgt_engine TEXT COLLATE "C" NOT NULL,
    tgt_id     TEXT COLLATE "C" NOT NULL,
    tgt_epoch  BIGINT NOT NULL,
    rel        TEXT COLLATE "C" NOT NULL,
    confidence DOUBLE PRECISION NOT NULL,
    provenance TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (src_engine, src_id, src_epoch, tgt_engine, tgt_id, tgt_epoch, rel)
);
CREATE INDEX IF NOT EXISTS idx_xedges_tgt ON xedges (tgt_engine, tgt_id, rel);
CREATE INDEX IF NOT EXISTS idx_xedges_src ON xedges (src_engine, src_id, rel);
CREATE TABLE IF NOT EXISTS typed_xedges (
    src_store  TEXT COLLATE "C" NOT NULL,
    src_id     TEXT COLLATE "C" NOT NULL,
    src_epoch  BIGINT NOT NULL,
    tgt_store  TEXT COLLATE "C" NOT NULL,
    tgt_id     TEXT COLLATE "C" NOT NULL,
    tgt_epoch  BIGINT NOT NULL,
    rel        TEXT COLLATE "C" NOT NULL,
    owner      TEXT COLLATE "C" NOT NULL,
    confidence DOUBLE PRECISION NOT NULL,
    meta       TEXT COLLATE "C" NOT NULL DEFAULT '{}',
    PRIMARY KEY (src_store, src_id, tgt_store, tgt_id, rel, owner)
);
CREATE INDEX IF NOT EXISTS idx_typed_xedges_src ON typed_xedges (src_store, src_id, rel);
CREATE INDEX IF NOT EXISTS idx_typed_xedges_tgt ON typed_xedges (tgt_store, tgt_id, rel);
CREATE INDEX IF NOT EXISTS idx_typed_xedges_owner ON typed_xedges (owner);
"#;

/// The overlay's [`SchemaDdl`]: [`OVERLAY_DDL`] and its `meta` rows.
fn overlay_ddl() -> SchemaDdl {
    SchemaDdl {
        ddl: OVERLAY_DDL,
        seed: vec![format!(
            "INSERT INTO meta (k, v) VALUES ('XEDGE_SCHEMA_VERSION', '{XEDGE_SCHEMA_VERSION}'), \
             ('data_version', '0') ON CONFLICT (k) DO NOTHING"
        )],
    }
}

/// The tables a read-only open requires.
const TABLES: [&str; 3] = ["meta", "xedges", "typed_xedges"];

/// Test support (feature `test-support`): another transaction holding this store's writer row, as
/// a concurrent writer does, until [`PgWriterLockHold`] is dropped.
#[cfg(feature = "test-support")]
pub struct PgWriterLockHold(Option<sqlx::Transaction<'static, sqlx::Postgres>>);

#[cfg(feature = "test-support")]
impl Drop for PgWriterLockHold {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = rt_block(tx.rollback());
        }
    }
}

impl PgXedgeStore {
    /// Test support (feature `test-support`): take this store's writer row in another
    /// transaction and keep it until the returned guard is dropped.
    #[cfg(feature = "test-support")]
    pub fn hold_writer_lock(&self) -> Result<PgWriterLockHold> {
        let inner = &*self.inner;
        let lock = format!(
            "SELECT v FROM {} WHERE k = 'data_version' FOR UPDATE",
            inner.t("meta")
        );
        rt_block(async {
            let mut tx = inner.pool.begin().await?;
            sqlx::query(&lock).execute(&mut *tx).await?;
            Ok::<_, sqlx::Error>(PgWriterLockHold(Some(tx)))
        })
        .map_err(pg_err)
    }

    /// Open the overlay in `schema` on the team database at `url`, bringing the schema up to
    /// [`OVERLAY_DDL`] through the store crate's gated-DDL path ([`bring_up`]: the schema is
    /// created only when missing, the DDL runs once per version under a per-schema advisory lock
    /// re-checked inside it, and a missing grant fails loud naming the grants).
    pub fn open(url: &str, schema: &PgSchema) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Inner {
                pool: bring_up(url, schema, &overlay_ddl())?,
                schema: schema.quoted(),
                read_only: false,
            }),
        })
    }

    /// Open an existing overlay for reading only: no DDL, no `meta` write, and every write
    /// through the handle is refused (a `--readonly` MCP server holds one; C7). A schema missing
    /// any overlay table, or not at this build's [`OVERLAY_DDL`] version, is an error.
    pub fn open_readonly(url: &str, schema: &PgSchema) -> Result<Self> {
        let inner = Inner {
            pool: shared_pool(url)?,
            schema: schema.quoted(),
            read_only: true,
        };
        let missing = inner.missing_tables()?;
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "xedge (postgres): schema {} has no {} table; open it writable once to create it",
                schema.name(),
                missing.join(", ")
            )));
        }
        // A schema an older build brought up may lack what this build's reads need, and a
        // read-only open cannot add it, so it is refused, as the graph store's read-only open is.
        let version = overlay_ddl().version();
        let sql = format!("SELECT v FROM {} WHERE k = $1", inner.t("meta"));
        let recorded: Option<String> = rt_block(
            sqlx::query_scalar(&sql)
                .bind(SCHEMA_DDL_KEY)
                .fetch_optional(&inner.pool),
        )
        .map_err(pg_err)?;
        if recorded.as_deref() != Some(version.as_str()) {
            let short = |v: &str| v.chars().take(12).collect::<String>();
            return Err(Error::Invalid(format!(
                "xedge (postgres): schema {} is not at this build's DDL (recorded: {}; this \
                 build: {}), and a read-only open runs no DDL; one writable open by this build \
                 brings it up to date",
                schema.name(),
                recorded
                    .as_deref()
                    .map_or_else(|| "none".to_string(), short),
                short(&version)
            )));
        }
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Run `body` in one transaction that also bumps `data_version` when `changed` says the body
    /// changed rows, so the bump commits with the write and only with it (a delete of nothing
    /// leaves it, as SQLite's does). The transaction locks the version row first, so writers run
    /// one at a time, as on SQLite: two batches touching the same keys in opposite orders wait
    /// for each other instead of deadlocking.
    fn write<T, F>(&self, changed: fn(&T) -> bool, body: F) -> Result<T>
    where
        F: for<'c> FnOnce(
            &'c mut sqlx::PgConnection,
            &'c Inner,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::result::Result<T, sqlx::Error>> + Send + 'c>,
        >,
    {
        self.write_within(None, changed, body)
    }

    /// [`Self::write`], and with a `bound` the whole call gives up after that long: getting a
    /// connection from the pool, every statement and the commit run under one client-side
    /// deadline, and dropping the unfinished transaction rolls it back. `SET LOCAL lock_timeout`
    /// and `statement_timeout` (set before the writer row is taken) are the server's own
    /// backstop, so a transaction the client gave up on stops waiting there too.
    fn write_within<T, F>(
        &self,
        bound: Option<std::time::Duration>,
        changed: fn(&T) -> bool,
        body: F,
    ) -> Result<T>
    where
        F: for<'c> FnOnce(
            &'c mut sqlx::PgConnection,
            &'c Inner,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::result::Result<T, sqlx::Error>> + Send + 'c>,
        >,
    {
        let inner = &*self.inner;
        if inner.read_only {
            return Err(Error::Invalid(
                "xedge (postgres): this handle was opened read-only; nothing was written".into(),
            ));
        }
        let lock = format!(
            "SELECT v FROM {} WHERE k = 'data_version' FOR UPDATE",
            inner.t("meta")
        );
        // The store's one data_version bump (C4 shares it), run last before COMMIT.
        let bump = bump_data_version_sql(&inner.t("meta"));
        let work = async {
            let mut tx = inner.pool.begin().await?;
            sqlx::query("SET TRANSACTION READ WRITE")
                .execute(&mut *tx)
                .await?;
            if let Some(bound) = bound {
                let ms = bound.as_millis().clamp(1, i32::MAX as u128);
                for setting in ["lock_timeout", "statement_timeout"] {
                    sqlx::query(&format!("SET LOCAL {setting} = {ms}"))
                        .execute(&mut *tx)
                        .await?;
                }
            } else {
                // Unbounded by estate, as before. The pooled session may carry a read-only graph
                // store's statement bound (its checkout sets one; READ_STATEMENT_TIMEOUT), and a
                // write must not inherit it: it goes back to the connection's own default.
                sqlx::query("SET LOCAL statement_timeout TO DEFAULT")
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query(&lock).execute(&mut *tx).await?;
            let out = body(&mut tx, inner).await?;
            if changed(&out) {
                sqlx::query(&bump).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            Ok(out)
        };
        match bound {
            None => rt_block(work).map_err(pg_err),
            // The timer is made inside the runtime (a tokio timer needs one).
            Some(b) => match rt_block(async move { tokio::time::timeout(b, work).await }) {
                Ok(r) => r.map_err(pg_err),
                Err(_) => Err(Error::Storage(format!(
                    "xedge (postgres): the write gave up after {b:?} and was rolled back"
                ))),
            },
        }
    }

    fn count(&self, table: &str) -> Result<u64> {
        let inner = &*self.inner;
        let sql = format!("SELECT COUNT(*) FROM {}", inner.t(table));
        let n: i64 = rt_block(sqlx::query_scalar(&sql).fetch_one(&inner.pool)).map_err(pg_err)?;
        Ok(n as u64)
    }
    /// Insert `plain` and `typed` rows in ONE transaction under the writer lock
    /// (`wicked-estate migrate`), [`MIGRATE_CHUNK`] rows per statement: all land or none. Every row is checked first, as
    /// [`XedgeWrite::put_edge`] and [`XedgeWrite::put_typed`] check it. Insert only: a row whose
    /// key the store already holds fails the whole call and nothing is written, so a copy planned
    /// against an earlier read never replaces a row another writer added since.
    pub fn put_all(&self, plain: &[XEdge], typed: &[TypedXEdge]) -> Result<()> {
        for e in plain {
            check_confidence(e.confidence)?;
        }
        for e in typed {
            check_typed(e)?;
            check_confidence(e.confidence)?;
        }
        if plain.is_empty() && typed.is_empty() {
            return Ok(());
        }
        let (plain, typed) = (plain.to_vec(), typed.to_vec());
        self.write(
            |_| true,
            move |c, inner| {
                Box::pin(async move {
                    let held = |table: &str, rows: usize, inserted: u64| {
                        sqlx::Error::Protocol(format!(
                            "{} row(s) to copy are already in {table} (written since the copy \
                             was planned); nothing was written, re-run to plan again",
                            rows as u64 - inserted
                        ))
                    };
                    let sql = format!(
                        "INSERT INTO {} ({PLAIN_COLS}) SELECT * FROM unnest($1::text[], \
                         $2::text[], $3::bigint[], $4::text[], $5::text[], $6::bigint[], \
                         $7::text[], $8::float8[], $9::text[]) ON CONFLICT DO NOTHING",
                        inner.t("xedges")
                    );
                    for chunk in plain.chunks(MIGRATE_CHUNK) {
                        let text =
                            |f: fn(&XEdge) -> &str| -> Vec<&str> { chunk.iter().map(f).collect() };
                        let done = sqlx::query(&sql)
                            .bind(text(|e| &e.source.engine))
                            .bind(text(|e| &e.source.stable_id))
                            .bind(
                                chunk
                                    .iter()
                                    .map(|e| e.source.epoch as i64)
                                    .collect::<Vec<_>>(),
                            )
                            .bind(text(|e| &e.target.engine))
                            .bind(text(|e| &e.target.stable_id))
                            .bind(
                                chunk
                                    .iter()
                                    .map(|e| e.target.epoch as i64)
                                    .collect::<Vec<_>>(),
                            )
                            .bind(text(|e| &e.rel))
                            .bind(
                                chunk
                                    .iter()
                                    .map(|e| e.confidence as f64)
                                    .collect::<Vec<_>>(),
                            )
                            .bind(text(|e| &e.provenance))
                            .execute(&mut *c)
                            .await?;
                        if done.rows_affected() != chunk.len() as u64 {
                            return Err(held("xedges", chunk.len(), done.rows_affected()));
                        }
                    }
                    let sql = format!(
                        "INSERT INTO {} ({TYPED_COLS}) SELECT * FROM unnest($1::text[], \
                         $2::text[], $3::bigint[], $4::text[], $5::text[], $6::bigint[], \
                         $7::text[], $8::text[], $9::float8[], $10::text[]) ON CONFLICT DO NOTHING",
                        inner.t("typed_xedges")
                    );
                    for chunk in typed.chunks(MIGRATE_CHUNK) {
                        let text = |f: fn(&TypedXEdge) -> &str| -> Vec<&str> {
                            chunk.iter().map(f).collect()
                        };
                        let done = sqlx::query(&sql)
                            .bind(text(|e| &e.source.engine))
                            .bind(text(|e| &e.source.stable_id))
                            .bind(
                                chunk
                                    .iter()
                                    .map(|e| e.source.epoch as i64)
                                    .collect::<Vec<_>>(),
                            )
                            .bind(text(|e| &e.target.engine))
                            .bind(text(|e| &e.target.stable_id))
                            .bind(
                                chunk
                                    .iter()
                                    .map(|e| e.target.epoch as i64)
                                    .collect::<Vec<_>>(),
                            )
                            .bind(text(|e| &e.rel))
                            .bind(text(|e| &e.owner))
                            .bind(
                                chunk
                                    .iter()
                                    .map(|e| e.confidence as f64)
                                    .collect::<Vec<_>>(),
                            )
                            .bind(text(|e| &e.meta))
                            .execute(&mut *c)
                            .await?;
                        if done.rows_affected() != chunk.len() as u64 {
                            return Err(held("typed_xedges", chunk.len(), done.rows_affected()));
                        }
                    }
                    Ok(())
                })
            },
        )
    }
}

/// SQLite stores a NaN confidence as NULL, which the `NOT NULL` column refuses; Postgres would keep
/// the NaN. Refused here, before any write, so both backends refuse the same edges.
fn check_confidence(confidence: f32) -> Result<()> {
    if confidence.is_nan() {
        return Err(Error::Invalid(
            "xedge: confidence is NaN; it must be a number".into(),
        ));
    }
    Ok(())
}

async fn upsert_typed(
    c: &mut sqlx::PgConnection,
    inner: &Inner,
    e: &TypedXEdge,
) -> std::result::Result<(), sqlx::Error> {
    let sql = format!(
        "INSERT INTO {} ({TYPED_COLS}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (src_store, src_id, tgt_store, tgt_id, rel, owner)
         DO UPDATE SET src_epoch = EXCLUDED.src_epoch, tgt_epoch = EXCLUDED.tgt_epoch,
                       confidence = EXCLUDED.confidence, meta = EXCLUDED.meta",
        inner.t("typed_xedges")
    );
    sqlx::query(&sql)
        .bind(&e.source.engine)
        .bind(&e.source.stable_id)
        .bind(e.source.epoch as i64)
        .bind(&e.target.engine)
        .bind(&e.target.stable_id)
        .bind(e.target.epoch as i64)
        .bind(&e.rel)
        .bind(&e.owner)
        .bind(e.confidence as f64)
        .bind(&e.meta)
        .execute(c)
        .await?;
    Ok(())
}

impl XedgeWrite for PgXedgeStore {
    fn schema_version(&self) -> Result<i64> {
        let inner = &*self.inner;
        let sql = format!(
            "SELECT v FROM {} WHERE k = 'XEDGE_SCHEMA_VERSION'",
            inner.t("meta")
        );
        let v: Option<String> =
            rt_block(sqlx::query_scalar(&sql).fetch_optional(&inner.pool)).map_err(pg_err)?;
        Ok(v.and_then(|s| s.parse().ok()).unwrap_or(0))
    }

    fn put_edge(&self, edge: &XEdge) -> Result<()> {
        check_confidence(edge.confidence)?;
        let edge = edge.clone();
        self.write(|_| true, move |c, inner| {
            Box::pin(async move {
                let sql = format!(
                    "INSERT INTO {} ({PLAIN_COLS}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (src_engine, src_id, src_epoch, tgt_engine, tgt_id, tgt_epoch, rel)
                     DO UPDATE SET confidence = EXCLUDED.confidence, provenance = EXCLUDED.provenance",
                    inner.t("xedges")
                );
                sqlx::query(&sql)
                    .bind(&edge.source.engine)
                    .bind(&edge.source.stable_id)
                    .bind(edge.source.epoch as i64)
                    .bind(&edge.target.engine)
                    .bind(&edge.target.stable_id)
                    .bind(edge.target.epoch as i64)
                    .bind(&edge.rel)
                    .bind(edge.confidence as f64)
                    .bind(&edge.provenance)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
    }

    fn len(&self) -> Result<u64> {
        self.count("xedges")
    }

    fn delete_by_src_id(&self, src_engine: &str, src_id: &str) -> Result<u64> {
        let (engine, id) = (src_engine.to_string(), src_id.to_string());
        self.write(
            |n| *n > 0,
            move |c, inner| {
                Box::pin(async move {
                    let sql = format!(
                        "DELETE FROM {} WHERE src_engine = $1 AND src_id = $2",
                        inner.t("xedges")
                    );
                    let r = sqlx::query(&sql).bind(&engine).bind(&id).execute(c).await?;
                    Ok(r.rows_affected())
                })
            },
        )
    }

    fn put_typed(&self, e: &TypedXEdge) -> Result<()> {
        check_typed(e)?;
        check_confidence(e.confidence)?;
        let e = e.clone();
        self.write(
            |_| true,
            move |c, inner| Box::pin(async move { upsert_typed(c, inner, &e).await }),
        )
    }

    fn put_typed_batch(&self, edges: &[TypedXEdge]) -> Result<()> {
        for e in edges {
            check_typed(e)?;
            check_confidence(e.confidence)?;
        }
        if edges.is_empty() {
            return Ok(());
        }
        let edges = edges.to_vec();
        self.write(
            |_| true,
            move |c, inner| {
                Box::pin(async move {
                    for e in &edges {
                        upsert_typed(&mut *c, inner, e).await?;
                    }
                    Ok(())
                })
            },
        )
    }

    fn delete_typed_by_owners(&self, owners: &[String]) -> Result<u64> {
        if owners.is_empty() {
            return Ok(0);
        }
        let owners = owners.to_vec();
        self.write(
            |n| *n > 0,
            move |c, inner| {
                Box::pin(async move {
                    let sql = format!(
                        "DELETE FROM {} WHERE owner = ANY($1)",
                        inner.t("typed_xedges")
                    );
                    let r = sqlx::query(&sql).bind(&owners).execute(c).await?;
                    Ok(r.rows_affected())
                })
            },
        )
    }

    fn delete_typed_by_owner(&self, owner: &str) -> Result<u64> {
        self.delete_typed_by_owners(&[owner.to_string()])
    }

    fn delete_links(
        &self,
        src_engines: &[&str],
        src_ids: &[String],
        bound: std::time::Duration,
    ) -> Result<u64> {
        if src_ids.is_empty() {
            return Ok(0);
        }
        let engines: Vec<String> = src_engines.iter().map(|e| e.to_string()).collect();
        let ids = src_ids.to_vec();
        self.write_within(
            Some(bound),
            |n| *n > 0,
            move |c, inner| {
                Box::pin(async move {
                    let plain = format!(
                        "DELETE FROM {} WHERE src_engine = ANY($1) AND src_id = ANY($2)",
                        inner.t("xedges")
                    );
                    let typed = format!(
                        "DELETE FROM {} WHERE owner = ANY($1)",
                        inner.t("typed_xedges")
                    );
                    let a = sqlx::query(&plain)
                        .bind(&engines)
                        .bind(&ids)
                        .execute(&mut *c)
                        .await?
                        .rows_affected();
                    let b = sqlx::query(&typed)
                        .bind(&ids)
                        .execute(&mut *c)
                        .await?
                        .rows_affected();
                    Ok(a + b)
                })
            },
        )
    }

    fn typed_len(&self) -> Result<u64> {
        self.count("typed_xedges")
    }

    fn reader(&self) -> Arc<dyn XedgeRead> {
        Arc::new(PgXedgeReader {
            inner: Arc::clone(&self.inner),
        })
    }
}

fn row_to_plain(r: &sqlx::postgres::PgRow) -> std::result::Result<XEdge, sqlx::Error> {
    Ok(XEdge {
        source: Endpoint::new(
            r.try_get::<String, _>(0)?,
            r.try_get::<String, _>(1)?,
            r.try_get::<i64, _>(2)? as u64,
        ),
        target: Endpoint::new(
            r.try_get::<String, _>(3)?,
            r.try_get::<String, _>(4)?,
            r.try_get::<i64, _>(5)? as u64,
        ),
        rel: r.try_get(6)?,
        confidence: r.try_get::<f64, _>(7)? as f32,
        provenance: r.try_get(8)?,
    })
}

fn row_to_typed(r: &sqlx::postgres::PgRow) -> std::result::Result<TypedXEdge, sqlx::Error> {
    Ok(TypedXEdge {
        source: Endpoint::new(
            r.try_get::<String, _>(0)?,
            r.try_get::<String, _>(1)?,
            r.try_get::<i64, _>(2)? as u64,
        ),
        target: Endpoint::new(
            r.try_get::<String, _>(3)?,
            r.try_get::<String, _>(4)?,
            r.try_get::<i64, _>(5)? as u64,
        ),
        rel: r.try_get(6)?,
        owner: r.try_get(7)?,
        confidence: r.try_get::<f64, _>(8)? as f32,
        meta: r.try_get(9)?,
    })
}

fn limit_i64(limit: usize) -> i64 {
    limit.min(i64::MAX as usize) as i64
}

impl PgXedgeReader {
    fn plain_by(
        &self,
        engine_col: &str,
        id_col: &str,
        engine: &str,
        id: &str,
        rels: &[&str],
    ) -> Result<Vec<XEdge>> {
        let inner = &*self.inner;
        let rels: Vec<String> = rels.iter().map(|r| r.to_string()).collect();
        let sql = format!(
            "SELECT {PLAIN_COLS} FROM {} WHERE {engine_col} = $1 AND {id_col} = $2
             AND (cardinality($3::TEXT[]) = 0 OR rel = ANY($3))",
            inner.t("xedges")
        );
        let rows = rt_block(
            sqlx::query(&sql)
                .bind(engine)
                .bind(id)
                .bind(&rels)
                .fetch_all(&inner.pool),
        )
        .map_err(pg_err)?;
        rows.iter()
            .map(|r| row_to_plain(r).map_err(pg_err))
            .collect()
    }

    fn typed_by(
        &self,
        store_col: &str,
        id_col: &str,
        store: &str,
        id: &str,
        rels: &[&str],
        limit: usize,
    ) -> Result<Vec<TypedXEdge>> {
        let inner = &*self.inner;
        let rels: Vec<String> = rels.iter().map(|r| r.to_string()).collect();
        let sql = format!(
            "SELECT {TYPED_COLS} FROM {} WHERE {store_col} = $1 AND {id_col} = $2
             AND (cardinality($3::TEXT[]) = 0 OR rel = ANY($3)) {ORDER_TYPED} LIMIT $4",
            inner.t("typed_xedges")
        );
        let rows = rt_block(
            sqlx::query(&sql)
                .bind(store)
                .bind(id)
                .bind(&rels)
                .bind(limit_i64(limit))
                .fetch_all(&inner.pool),
        )
        .map_err(pg_err)?;
        rows.iter()
            .map(|r| row_to_typed(r).map_err(pg_err))
            .collect()
    }
}

impl XedgeRead for PgXedgeReader {
    fn in_edges(&self, engine: &str, id: &str, rels: &[&str]) -> Result<Vec<XEdge>> {
        self.plain_by("tgt_engine", "tgt_id", engine, id, rels)
    }

    fn out_edges(&self, engine: &str, id: &str, rels: &[&str]) -> Result<Vec<XEdge>> {
        self.plain_by("src_engine", "src_id", engine, id, rels)
    }

    fn typed_out(
        &self,
        store: &str,
        id: &str,
        rels: &[&str],
        limit: usize,
    ) -> Result<Vec<TypedXEdge>> {
        self.typed_by("src_store", "src_id", store, id, rels, limit)
    }

    fn typed_in(
        &self,
        store: &str,
        id: &str,
        rels: &[&str],
        limit: usize,
    ) -> Result<Vec<TypedXEdge>> {
        self.typed_by("tgt_store", "tgt_id", store, id, rels, limit)
    }

    fn has_link(&self, engine: &str, id: &str) -> Result<bool> {
        let inner = &*self.inner;
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM {x} WHERE (tgt_engine = $1 AND tgt_id = $2)
                                                 OR (src_engine = $1 AND src_id = $2))
                 OR EXISTS (SELECT 1 FROM {t} WHERE (tgt_store = $1 AND tgt_id = $2)
                                                 OR (src_store = $1 AND src_id = $2))",
            x = inner.t("xedges"),
            t = inner.t("typed_xedges")
        );
        rt_block(
            sqlx::query_scalar::<_, bool>(&sql)
                .bind(engine)
                .bind(id)
                .fetch_one(&inner.pool),
        )
        .map_err(pg_err)
    }

    fn data_version(&self) -> Result<u64> {
        let inner = &*self.inner;
        let sql = format!("SELECT v FROM {} WHERE k = 'data_version'", inner.t("meta"));
        let v: String =
            rt_block(sqlx::query_scalar(&sql).fetch_one(&inner.pool)).map_err(pg_err)?;
        v.parse()
            .map_err(|e| Error::Invalid(format!("xedge (postgres): data_version {v:?}: {e}")))
    }

    fn typed_owners_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<String>> {
        let upper = prefix_upper(prefix).ok_or_else(|| {
            Error::Invalid(format!(
                "typed xedge: owner prefix {prefix:?} must end in printable ASCII"
            ))
        })?;
        let inner = &*self.inner;
        let sql = format!(
            "SELECT DISTINCT owner FROM {} WHERE owner >= $1 AND owner < $2 ORDER BY owner LIMIT $3",
            inner.t("typed_xedges")
        );
        rt_block(
            sqlx::query_scalar::<_, String>(&sql)
                .bind(prefix)
                .bind(&upper)
                .bind(limit_i64(limit))
                .fetch_all(&inner.pool),
        )
        .map_err(pg_err)
    }

    fn typed_by_owner(&self, owner: &str) -> Result<Vec<TypedXEdge>> {
        let inner = &*self.inner;
        let sql = format!(
            "SELECT {TYPED_COLS} FROM {} WHERE owner = $1 {ORDER_TYPED}",
            inner.t("typed_xedges")
        );
        let rows =
            rt_block(sqlx::query(&sql).bind(owner).fetch_all(&inner.pool)).map_err(pg_err)?;
        rows.iter()
            .map(|r| row_to_typed(r).map_err(pg_err))
            .collect()
    }
    // Both full reads sort text by bytes (`COLLATE "C"`), as SQLite does, whatever the
    // database's collation: the order `XedgeRead` promises.
    fn all_edges(&self) -> Result<Vec<XEdge>> {
        let inner = &*self.inner;
        let sql = format!(
            "SELECT {PLAIN_COLS} FROM {} \
             ORDER BY src_engine COLLATE \"C\", src_id COLLATE \"C\", src_epoch, \
             tgt_engine COLLATE \"C\", tgt_id COLLATE \"C\", tgt_epoch, rel COLLATE \"C\"",
            inner.t("xedges")
        );
        let rows = rt_block(sqlx::query(&sql).fetch_all(&inner.pool)).map_err(pg_err)?;
        rows.iter()
            .map(|r| row_to_plain(r).map_err(pg_err))
            .collect()
    }

    fn all_typed(&self) -> Result<Vec<TypedXEdge>> {
        let inner = &*self.inner;
        let sql = format!(
            "SELECT {TYPED_COLS} FROM {} ORDER BY rel COLLATE \"C\", src_store COLLATE \"C\", \
             src_id COLLATE \"C\", tgt_store COLLATE \"C\", tgt_id COLLATE \"C\", \
             owner COLLATE \"C\"",
            inner.t("typed_xedges")
        );
        let rows = rt_block(sqlx::query(&sql).fetch_all(&inner.pool)).map_err(pg_err)?;
        rows.iter()
            .map(|r| row_to_typed(r).map_err(pg_err))
            .collect()
    }
}

/// The statement bound of an overlay write on a live Postgres (wicked-crew#2131; skips without
/// `TEST_POSTGRES_URL`). The pool is shared with the graph store, whose read-only checkouts set
/// a `statement_timeout`; an unbounded overlay write must not run under it.
#[cfg(test)]
mod statement_bound_tests {
    use super::{Inner, PgXedgeStore};
    use std::sync::Arc;
    use wicked_estate_store::PgSchema;
    use wicked_estate_store::postgres::rt_block;

    #[test]
    fn an_unbounded_write_never_keeps_a_sessions_statement_timeout() {
        let url = match std::env::var("TEST_POSTGRES_URL") {
            Ok(u) => u,
            Err(_) => {
                eprintln!("statement_bound_tests: TEST_POSTGRES_URL not set — skipping");
                return;
            }
        };
        let schema = PgSchema::parse(&format!("pgx_{}_stmt", std::process::id())).expect("schema");
        drop(PgXedgeStore::open(&url, &schema).expect("create the overlay"));
        // A pool of ONE connection, so the write runs on the session bounded below. It is opened
        // with a 10 s default, spelled as wicked-core's bounded read writes it
        // (`options[statement_timeout]=<ms>`): the write goes back to that, never to 0.
        let sep = if url.contains('?') { '&' } else { '?' };
        let one = rt_block(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(std::time::Duration::from_secs(30))
                .connect(&format!("{url}{sep}options[statement_timeout]=10000")),
        )
        .expect("a one-connection pool");
        let store = PgXedgeStore {
            inner: Arc::new(Inner {
                pool: one.clone(),
                schema: schema.quoted(),
                read_only: false,
            }),
        };
        // The session as a read-only graph store's checkout leaves it: with a statement bound.
        let pid: i32 = rt_block(async {
            let mut c = one.acquire().await?;
            sqlx::query("SET statement_timeout = '7s'")
                .execute(&mut *c)
                .await?;
            sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *c)
                .await
        })
        .expect("bound the session");
        let (t, write_pid) = store
            .write(
                |_| false,
                |conn, _| {
                    Box::pin(async move {
                        let t: String =
                            sqlx::query_scalar("SELECT current_setting('statement_timeout')")
                                .fetch_one(&mut *conn)
                                .await?;
                        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                            .fetch_one(&mut *conn)
                            .await?;
                        Ok((t, pid))
                    })
                },
            )
            .expect("write");
        assert_eq!(write_pid, pid, "the write runs on the bounded session");
        assert_eq!(
            t, "10s",
            "an unbounded write runs under the connection's own default, never a session's bound"
        );
        drop(store);
        rt_block(
            sqlx::raw_sql(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                schema.quoted()
            ))
            .execute(&one),
        )
        .expect("drop schema");
        rt_block(one.close());
    }
}
