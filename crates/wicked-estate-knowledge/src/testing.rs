//! The knowledge suite's backend switch (C8): one suite, run on SQLite and on a live Postgres.
//!
//! Tests build their engines here instead of naming a store. By default every engine is SQLite
//! (in memory, or a temp file when the test reopens it). With
//! `WICKED_TEST_KNOWLEDGE_BACKEND=postgres` every engine is a `PostgresStore` in a fresh schema
//! of its own on `TEST_POSTGRES_URL`, so the same tests run against the team backend. A switch
//! set to Postgres in a build without the `postgres` feature, or without a URL, panics: a suite
//! asked to run on Postgres never runs on SQLite instead.
//!
//! Compiled for this crate's tests and, through the `test-support` feature, for other crates'
//! tests (the MCP server's knowledge tests). Not part of the library's API.

use crate::KnowledgeEngine;

/// The environment variable that selects the backend: unset or `sqlite`, or `postgres`.
pub const BACKEND_VAR: &str = "WICKED_TEST_KNOWLEDGE_BACKEND";

/// The backend the suite runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    /// The team database URL (without a schema; each store takes a fresh one).
    Postgres(String),
}

/// The backend `WICKED_TEST_KNOWLEDGE_BACKEND` selects. Panics on any value it cannot honour,
/// so a run asked for Postgres can never quietly become a SQLite run.
pub fn backend() -> Backend {
    match std::env::var(BACKEND_VAR) {
        Err(std::env::VarError::NotPresent) => Backend::Sqlite,
        Err(e) => panic!("{BACKEND_VAR}: {e}"),
        Ok(v) if v.is_empty() || v == "sqlite" => Backend::Sqlite,
        Ok(v) if v == "postgres" => {
            #[cfg(not(feature = "postgres"))]
            panic!("{BACKEND_VAR}=postgres needs a build with the `postgres` feature");
            #[cfg(feature = "postgres")]
            Backend::Postgres(postgres_url(std::env::var("TEST_POSTGRES_URL")))
        }
        Ok(other) => panic!("{BACKEND_VAR}={other:?}: expected `sqlite` or `postgres`"),
    }
}

/// `TEST_POSTGRES_URL` as the Postgres backend's base URL: present, a `postgres://` URL, and
/// without a `schema=` of its own (every store adds a fresh one).
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
fn postgres_url(var: Result<String, std::env::VarError>) -> String {
    let url = var.unwrap_or_else(|e| panic!("{BACKEND_VAR}=postgres needs TEST_POSTGRES_URL: {e}"));
    if !(url.starts_with("postgres://") || url.starts_with("postgresql://")) {
        panic!("{BACKEND_VAR}=postgres: TEST_POSTGRES_URL must be a postgres:// URL");
    }
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
    if query.split('&').any(|kv| kv.starts_with("schema=")) {
        panic!(
            "{BACKEND_VAR}=postgres: TEST_POSTGRES_URL must not carry a schema= (each store takes a fresh one)"
        );
    }
    url
}

/// A store this suite can open, and open again (a second engine on the same store, or the same
/// store after a restart): a temp file on SQLite, a fresh schema on Postgres.
pub struct Durable {
    spec: String,
    postgres: bool,
    _dir: Option<tempfile::TempDir>,
}

impl Durable {
    /// A new, empty store on the selected backend.
    pub fn new() -> Self {
        match backend() {
            Backend::Sqlite => {
                let dir = tempfile::tempdir().expect("temp dir");
                let spec = dir
                    .path()
                    .join("knowledge.db")
                    .to_string_lossy()
                    .into_owned();
                Self {
                    spec,
                    postgres: false,
                    _dir: Some(dir),
                }
            }
            Backend::Postgres(url) => {
                let sep = if url.contains('?') { '&' } else { '?' };
                Self {
                    spec: format!("{url}{sep}schema={}", fresh_schema()),
                    postgres: true,
                    _dir: None,
                }
            }
        }
    }

    /// The store's spec: a file path, or a `postgres://…?schema=` URL.
    pub fn spec(&self) -> &str {
        &self.spec
    }

    /// An engine on this store (each call is a new engine and a new connection to the store).
    pub fn open(&self) -> KnowledgeEngine {
        if self.postgres {
            return open_postgres(&self.spec);
        }
        KnowledgeEngine::open(&self.spec).expect("knowledge engine on the test store")
    }
}

impl Default for Durable {
    fn default() -> Self {
        Self::new()
    }
}

/// An engine on a new, empty store of the selected backend: SQLite in memory, or a fresh
/// Postgres schema (left behind; the suite's database is a throwaway one). A `Result`, as
/// [`KnowledgeEngine::in_memory`] is, so a test swaps one call for the other.
pub fn engine() -> wicked_estate_core::Result<KnowledgeEngine> {
    match backend() {
        Backend::Sqlite => KnowledgeEngine::in_memory(),
        Backend::Postgres(_) => Ok(Durable::new().open()),
    }
}

/// A cross-edge (xedge) store on the selected backend: SQLite in memory, or a fresh Postgres
/// schema of its own (left behind, like [`engine`]'s).
pub fn xedge() -> std::sync::Arc<dyn wicked_estate_overlay::XedgeWrite> {
    match backend() {
        Backend::Sqlite => std::sync::Arc::new(
            wicked_estate_overlay::XedgeStore::in_memory().expect("in-memory xedge store"),
        ),
        Backend::Postgres(url) => open_postgres_xedge(&url),
    }
}

/// An overlay on the selected backend that a test can lock from another transaction, as a
/// concurrent overlay writer does: a SQLite file (a second connection takes its write lock), or
/// a fresh Postgres schema (another transaction takes its writer row).
pub struct LockableXedge {
    pub xedge: std::sync::Arc<dyn wicked_estate_overlay::XedgeWrite>,
    hold: Box<dyn Fn() -> Box<dyn Send> + Send + Sync>,
    _dir: Option<tempfile::TempDir>,
}

impl LockableXedge {
    pub fn new() -> Self {
        match backend() {
            Backend::Sqlite => {
                let dir = tempfile::tempdir().expect("temp dir");
                let path = dir.path().join("xedge.db").to_string_lossy().into_owned();
                let xedge = std::sync::Arc::new(
                    wicked_estate_overlay::XedgeStore::open(&path).expect("xedge file"),
                );
                Self {
                    xedge,
                    hold: Box::new(move || {
                        Box::new(
                            wicked_estate_overlay::XedgeStore::hold_writer_lock(&path)
                                .expect("hold the xedge write lock"),
                        )
                    }),
                    _dir: Some(dir),
                }
            }
            Backend::Postgres(url) => lockable_postgres_xedge(&url),
        }
    }

    /// Take the overlay's writer lock in another transaction until the guard is dropped.
    pub fn hold_writer_lock(&self) -> Box<dyn Send> {
        (self.hold)()
    }
}

impl Default for LockableXedge {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "postgres")]
fn lockable_postgres_xedge(url: &str) -> LockableXedge {
    let schema = wicked_estate_store::PgSchema::parse(&fresh_schema()).expect("a test schema");
    let store = std::sync::Arc::new(
        wicked_estate_overlay::PgXedgeStore::open(url, &schema)
            .unwrap_or_else(|e| panic!("open the Postgres test xedge store {schema}: {e}")),
    );
    let holder = std::sync::Arc::clone(&store);
    LockableXedge {
        xedge: store,
        hold: Box::new(move || {
            Box::new(
                holder
                    .hold_writer_lock()
                    .expect("hold the xedge writer row"),
            )
        }),
        _dir: None,
    }
}

#[cfg(not(feature = "postgres"))]
fn lockable_postgres_xedge(_url: &str) -> LockableXedge {
    unreachable!("backend() refuses postgres without the `postgres` feature")
}

#[cfg(feature = "postgres")]
fn open_postgres_xedge(url: &str) -> std::sync::Arc<dyn wicked_estate_overlay::XedgeWrite> {
    let schema = wicked_estate_store::PgSchema::parse(&fresh_schema()).expect("a test schema");
    std::sync::Arc::new(
        wicked_estate_overlay::PgXedgeStore::open(url, &schema)
            .unwrap_or_else(|e| panic!("open the Postgres test xedge store {schema}: {e}")),
    )
}

#[cfg(not(feature = "postgres"))]
fn open_postgres_xedge(_url: &str) -> std::sync::Arc<dyn wicked_estate_overlay::XedgeWrite> {
    unreachable!("backend() refuses postgres without the `postgres` feature")
}

/// The backend's choice, never the spec's shape, decides the store: a Postgres `Durable` opens
/// only through here.
#[cfg(feature = "postgres")]
fn open_postgres(spec: &str) -> KnowledgeEngine {
    let (url, schema) = wicked_estate_store::split_pg_spec(spec).expect("a test store spec");
    let store = wicked_estate_store::PostgresStore::open(&url, &schema)
        .unwrap_or_else(|e| panic!("open the Postgres test store {schema}: {e}"));
    KnowledgeEngine::with_backend(Box::new(store), spec).expect("knowledge engine on Postgres")
}

#[cfg(not(feature = "postgres"))]
fn open_postgres(_spec: &str) -> KnowledgeEngine {
    unreachable!("backend() refuses postgres without the `postgres` feature")
}

/// A schema name no other store in any run uses: process id, a per-process counter and the
/// clock, so parallel tests and repeated runs on one database never meet.
fn fresh_schema() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "kt_{}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        nanos
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env::VarError;

    #[test]
    fn a_postgres_url_is_required_and_must_not_carry_a_schema() {
        let ok = "postgres://u@h:5/db?sslmode=disable";
        assert_eq!(postgres_url(Ok(ok.into())), ok);
        assert_eq!(
            postgres_url(Ok("postgresql://h/db".into())),
            "postgresql://h/db"
        );
        for bad in [
            Err(VarError::NotPresent),
            Ok(String::new()),
            Ok("/tmp/knowledge.db".into()),
            Ok("postgres://h/db?schema=s".into()),
            Ok("postgres://h/db?sslmode=disable&schema=s".into()),
        ] {
            let shown = format!("{bad:?}");
            assert!(
                std::panic::catch_unwind(|| postgres_url(bad)).is_err(),
                "accepted {shown}"
            );
        }
    }
}
