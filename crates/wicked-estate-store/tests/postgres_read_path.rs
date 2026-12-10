//! Team Postgres, wave 2 (graph MCP): the store seams the MCP server's graph path reads through.
//!
//! - A4: `GraphStoreMutExt::with_read_snapshot` is one `REPEATABLE READ, READ ONLY` transaction on
//!   Postgres, so an `ExportScope` answer and the index markers it is checked against come from one
//!   snapshot (wicked-garden#1652), and the methods that run inside it never deadlock on the batch
//!   slot (acquire late, drop early).
//! - A2: the L2 response cache is served through `cache_get_key`, and a store holding text written
//!   before the redaction policy serves no cached answer (as `SqliteStore` already did).
//! - A5 wiring: `open_store_readonly` is the factory's read-only open: no DDL, no schema, no write.
//!
//! Needs a live Postgres (`TEST_POSTGRES_URL`) and skips without one, like `postgres_schema.rs`.

#![cfg(feature = "postgres")]

use wicked_estate_core::{Language, Location, Node, NodeKind, Span, SymbolId};
use wicked_estate_store::{open_store_ext, open_store_readonly};

fn url() -> Option<String> {
    match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            eprintln!("postgres_read_path: TEST_POSTGRES_URL not set — skipping");
            None
        }
    }
}

fn spec(url: &str, schema: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}schema={schema}")
}

/// A per-process schema name, so a leftover from another run is never reused.
fn schema_name(tag: &str) -> String {
    format!("pgg_{}_{tag}", std::process::id())
}

/// A SQL client of the test's own: a runtime and a one-connection pool on `url` (no schema).
struct Admin {
    rt: tokio::runtime::Runtime,
    pool: sqlx::PgPool,
}

impl Admin {
    fn new(url: &str) -> Self {
        let rt = tokio::runtime::Runtime::new().expect("tokio");
        let pool = rt
            .block_on(
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect(url),
            )
            .expect("admin connect");
        Self { rt, pool }
    }

    fn exec(&self, sql: &str) {
        self.rt
            .block_on(sqlx::query(sql).execute(&self.pool))
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn text(&self, sql: &str) -> Option<String> {
        use sqlx::Row;
        self.rt
            .block_on(sqlx::query(sql).fetch_optional(&self.pool))
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .map(|r| r.get::<String, _>(0))
    }

    fn drop_schema(&self, schema: &str) {
        self.exec(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"));
    }

    fn schema_exists(&self, schema: &str) -> bool {
        self.text(&format!(
            "SELECT nspname::text FROM pg_namespace WHERE nspname = '{schema}'"
        ))
        .is_some()
    }
}

fn node(name: &str) -> Node {
    Node::new(
        SymbolId(format!("pgg:{name}")),
        NodeKind::Function,
        name,
        Language::new("rust"),
        Location::new("src/lib.rs", Span::ZERO),
    )
}

/// Run `f` on a thread of its own and fail (instead of hanging the suite) when it does not finish:
/// a method that re-takes the batch slot while holding it blocks forever.
fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(60)) {
        Ok(v) => v,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("{what}: did not finish in 60 s (deadlock on the batch slot?)")
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            panic!("{what}: its thread panicked (message above)")
        }
    }
}

/// A4: every read inside one snapshot sees the store as it was when the snapshot began, whatever
/// another connection commits meanwhile; the reads after it see the commit; and the store is left
/// writable (the snapshot does not stay in the batch slot).
#[test]
fn a_read_snapshot_does_not_see_a_write_committed_inside_it() {
    let Some(url) = url() else { return };
    let admin = Admin::new(&url);
    let schema = schema_name("snap");
    admin.drop_schema(&schema);
    let spec = spec(&url, &schema);

    within("snapshot", move || {
        let mut writer = open_store_ext(&spec).expect("writer");
        writer.upsert_nodes(&[node("before")]).expect("seed");
        writer.meta_put("probe", "before").expect("seed meta");
        let mut reader = open_store_ext(&spec).expect("reader");

        let mut seen: Vec<String> = Vec::new();
        reader
            .with_read_snapshot(&mut |s| {
                seen.push(format!("meta={:?}", s.meta_get_key("probe")));
                seen.push(format!(
                    "nodes={}",
                    s.all_nodes().map(|n| n.len()).unwrap_or(99)
                ));
                // Another connection commits a meta change and a node.
                writer.meta_put("probe", "after").expect("commit meta");
                writer.upsert_nodes(&[node("after")]).expect("commit node");
                seen.push(format!("meta={:?}", s.meta_get_key("probe")));
                seen.push(format!(
                    "nodes={}",
                    s.all_nodes().map(|n| n.len()).unwrap_or(99)
                ));
                // Methods that take the slot twice in turn (graph_version, then the row) and the
                // redaction guard: each releases it before the next takes it.
                seen.push(format!("cache={:?}", s.cache_get_key("k")));
                seen.push(format!("pending={}", s.redaction_pending()));
            })
            .expect("snapshot");
        assert_eq!(
            seen,
            vec![
                "meta=Some(\"before\")",
                "nodes=1",
                "meta=Some(\"before\")",
                "nodes=1",
                "cache=None",
                "pending=false",
            ],
            "the snapshot saw a commit made inside it"
        );
        assert_eq!(
            reader.meta_get_key("probe").as_deref(),
            Some("after"),
            "a read after the snapshot must see the commit"
        );
        reader
            .meta_put("written_after_snapshot", "1")
            .expect("the store is writable again once the snapshot ends");
    });
    admin.drop_schema(&schema);
}

/// A4: one handle shared by two threads. While thread A holds a snapshot, thread B's own snapshot
/// is refused (it would ride A's transaction and lose it when A ends), and B's plain reads use a
/// pooled connection, so they see a commit A's snapshot does not. A's snapshot stays intact.
#[test]
fn a_snapshot_belongs_to_the_thread_that_took_it() {
    let Some(url) = url() else { return };
    let admin = Admin::new(&url);
    let schema = schema_name("snap_threads");
    admin.drop_schema(&schema);
    let name = wicked_estate_store::PgSchema::parse(&schema).expect("schema name");

    within("shared-handle snapshot", move || {
        use std::sync::{Arc, Barrier};
        let mut writer = wicked_estate_store::PostgresStore::open(&url, &name).expect("writer");
        writer.meta_set("probe", "before").expect("seed");
        let shared =
            Arc::new(wicked_estate_store::PostgresStore::open(&url, &name).expect("shared"));
        let (inside, done) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        let a = {
            let (shared, inside, done) = (shared.clone(), inside.clone(), done.clone());
            std::thread::spawn(move || {
                shared
                    .read_snapshot(|s| {
                        let first = s.meta_get("probe").unwrap();
                        inside.wait();
                        done.wait();
                        (first, s.meta_get("probe").unwrap())
                    })
                    .expect("thread A's snapshot")
            })
        };
        inside.wait();
        let refused = shared.read_snapshot(|_| ());
        writer.meta_set("probe", "after").expect("commit");
        let plain = shared.meta_get("probe").unwrap();
        done.wait();
        let (first, second) = a.join().expect("thread A");
        assert!(
            refused.is_err(),
            "a second thread's snapshot rode the first thread's transaction"
        );
        assert_eq!(
            plain.as_deref(),
            Some("after"),
            "a plain read on another thread rode the snapshot"
        );
        assert_eq!(first.as_deref(), Some("before"));
        assert_eq!(
            second.as_deref(),
            Some("before"),
            "thread A's snapshot saw a commit made inside it"
        );
    });
    admin.drop_schema(&schema);
}

/// A4: a snapshot whose closure panics leaves no transaction in the batch slot, so the store
/// still reads fresh and writes afterwards.
#[test]
fn a_panicking_snapshot_leaves_the_store_usable() {
    let Some(url) = url() else { return };
    let admin = Admin::new(&url);
    let schema = schema_name("snap_panic");
    admin.drop_schema(&schema);
    let spec = spec(&url, &schema);

    within("panicking snapshot", move || {
        let mut store = open_store_ext(&spec).expect("open");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = store.with_read_snapshot(&mut |_| panic!("boom"));
        }));
        assert!(panicked.is_err());
        store
            .meta_put("after_panic", "1")
            .expect("a write after a panicking snapshot");
        assert_eq!(store.meta_get_key("after_panic").as_deref(), Some("1"));
    });
    admin.drop_schema(&schema);
}

/// A2: a Postgres store holding a code graph written before the redaction policy serves no cached
/// answer: the answer may carry secret text (#405), as `SqliteStore::cache_get` already guards.
#[test]
fn a_store_pending_redaction_serves_no_cached_answer() {
    let Some(url) = url() else { return };
    let admin = Admin::new(&url);
    let schema = schema_name("cache_redact");
    admin.drop_schema(&schema);
    let spec = spec(&url, &schema);

    let mut store = open_store_ext(&spec).expect("open");
    store.cache_put_key("k", "cached answer");
    assert_eq!(
        store.cache_get_key("k").as_deref(),
        Some("cached answer"),
        "a current store serves its cache"
    );
    // A code graph an older build wrote: an indexed root, no redaction epoch.
    store.meta_put("indexed_root", "/repo").expect("root");
    admin.exec(&format!(
        "DELETE FROM \"{schema}\".meta WHERE k = '{}'",
        wicked_estate_core::redact::REDACTION_EPOCH_KEY
    ));
    // A fresh handle: the pending answer is cached per handle for a few seconds.
    let pending = open_store_ext(&spec).expect("reopen");
    assert!(pending.redaction_pending(), "fixture: the store is pending");
    assert_eq!(
        pending.cache_get_key("k"),
        None,
        "a store pending redaction served a cached answer"
    );
    admin.drop_schema(&schema);
}

/// A5 wiring: the factory's read-only open of a Postgres spec runs no DDL, creates no schema and
/// writes nothing; a missing schema is refused, and so is a store not at this build's DDL (#730).
#[test]
fn the_factory_read_only_open_writes_nothing() {
    let Some(url) = url() else { return };
    let admin = Admin::new(&url);
    let schema = schema_name("ro_factory");
    admin.drop_schema(&schema);
    let spec = spec(&url, &schema);

    let err = match open_store_readonly(&spec) {
        Ok(_) => panic!("a read-only open of a missing schema succeeded"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("read-only open never creates"), "{err}");
    assert!(
        !admin.schema_exists(&schema),
        "a read-only open created the schema"
    );

    let mut writer = open_store_ext(&spec).expect("writer");
    writer.upsert_nodes(&[node("seen")]).expect("seed");
    let mut ro = open_store_readonly(&spec).expect("read-only open");
    assert_eq!(ro.all_nodes().expect("read").len(), 1);
    assert!(
        ro.meta_put("x", "1").is_err(),
        "a write through a read-only open must fail"
    );
    assert_eq!(
        admin.text(&format!("SELECT v FROM \"{schema}\".meta WHERE k = 'x'")),
        None
    );
    drop(ro);

    // Set the DDL version back: a writable open would now re-run the DDL and rewrite it. The
    // read-only open refuses the store instead, and runs nothing.
    admin.exec(&format!(
        "UPDATE \"{schema}\".meta SET v = 'stale' WHERE k = 'schema_ddl_sha1'"
    ));
    let err = match open_store_readonly(&spec) {
        Ok(_) => panic!("a read-only open of a stale store succeeded"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("not at this build's DDL"), "{err}");
    assert_eq!(
        admin
            .text(&format!(
                "SELECT v FROM \"{schema}\".meta WHERE k = 'schema_ddl_sha1'"
            ))
            .as_deref(),
        Some("stale"),
        "the read-only open ran the DDL"
    );
    admin.drop_schema(&schema);
}
