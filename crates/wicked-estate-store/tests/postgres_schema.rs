//! Team Postgres foundations (estate team mode, wave 1): one team database holds one schema per
//! store, every open names its schema, a read-only open writes nothing, one pool per process, and
//! a fresh store carries the redaction epochs. Needs a live Postgres (`TEST_POSTGRES_URL`) and
//! skips without one, like `postgres_conformance.rs`.
//!
//! The `spec`-based tests open through the store factory with a `?schema=` spec, the form every
//! CLI or MCP caller uses.

#![cfg(feature = "postgres")]

use wicked_estate_core::{
    GraphRead, GraphWrite, Language, Location, Node, NodeKind, Span, SymbolId,
};
use wicked_estate_store::open_store_ext;

/// The tests in this binary share one database and count its connections: one at a time.
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn url() -> Option<String> {
    match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            eprintln!("postgres_schema: TEST_POSTGRES_URL not set — skipping");
            None
        }
    }
}

/// `url` with the store's schema named the way a team spec names it.
fn spec(url: &str, schema: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}schema={schema}")
}

/// A per-process schema name, so a leftover from another run is never reused.
fn schema_name(tag: &str) -> String {
    format!("pgf1_{}_{tag}", std::process::id())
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

    fn count(&self, sql: &str) -> i64 {
        use sqlx::Row;
        self.rt
            .block_on(sqlx::query(sql).fetch_one(&self.pool))
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .get::<i64, _>(0)
    }

    fn drop_schema(&self, schema: &str) {
        self.exec(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"));
    }

    fn schema_exists(&self, schema: &str) -> bool {
        self.count(&format!(
            "SELECT count(*) FROM pg_namespace WHERE nspname = '{schema}'"
        )) == 1
    }

    /// Server connections of this role to this database, the admin's own excluded.
    fn connections(&self) -> i64 {
        self.count(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND usename = current_user AND pid <> pg_backend_pid()",
        )
    }
}

fn node(name: &str) -> Node {
    Node::new(
        SymbolId(format!("pgf1:{name}")),
        NodeKind::Function,
        name,
        Language::new("rust"),
        Location::new("src/lib.rs", Span::ZERO),
    )
}

/// X2: two stores on one URL are isolated by their schemas. A node written through one schema's
/// spec is not visible through the other's.
#[test]
fn stores_on_one_url_are_isolated_by_schema() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let (a, b) = (schema_name("iso_a"), schema_name("iso_b"));
    admin.drop_schema(&a);
    admin.drop_schema(&b);

    let mut sa = open_store_ext(&spec(&url, &a)).expect("open schema a");
    let mut sb = open_store_ext(&spec(&url, &b)).expect("open schema b");
    sa.upsert_nodes(&[node("only_in_a")]).expect("write a");
    sb.upsert_nodes(&[node("only_in_b")]).expect("write b");
    // Alternate the two stores so they take turns on the same pooled connections.
    for _ in 0..3 {
        assert!(
            sb.get_node(&SymbolId("pgf1:only_in_a".into()))
                .expect("read b")
                .is_none(),
            "schema b sees a node written to schema a"
        );
        assert!(
            sa.get_node(&SymbolId("pgf1:only_in_b".into()))
                .expect("read a")
                .is_none(),
            "schema a sees a node written to schema b"
        );
    }
    assert_eq!(sa.stats().expect("stats a").node_count, 1);
    assert_eq!(sb.stats().expect("stats b").node_count, 1);
    // The tables live in the named schemas, not in `public`.
    for s in [&a, &b] {
        assert_eq!(
            admin.count(&format!(
                "SELECT count(*) FROM \"{s}\".nodes WHERE symbol LIKE 'pgf1:%'"
            )),
            1,
            "{s}.nodes"
        );
    }
    drop((sa, sb));
    admin.drop_schema(&a);
    admin.drop_schema(&b);
}

/// X2: a Postgres spec that names no schema is refused before anything is opened, and the error
/// names the rule without repeating the URL.
#[test]
fn a_spec_without_a_schema_is_refused() {
    // No server needed: the spec is refused before any connection.
    let bare = "postgres://wicked:pw-not-real@127.0.0.1:1/estate"; // ggignore: made-up test value
    let err = match open_store_ext(bare) {
        Ok(_) => panic!("a spec without a schema opened"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("?schema="),
        "error does not name the rule: {err}"
    );
    assert!(
        !err.contains("pw-not-real"),
        "the error repeats the password"
    );
    assert!(!err.contains("127.0.0.1"), "the error repeats the URL");
}

/// A6: every open on one URL shares one pool, so opening several stores does not open a server
/// connection per store.
#[test]
fn every_open_on_a_url_shares_one_pool() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let names: Vec<String> = (0..6).map(|i| schema_name(&format!("pool_{i}"))).collect();
    for s in &names {
        admin.drop_schema(s);
    }
    let before = admin.connections();
    let mut stores = Vec::new();
    for s in &names {
        let st = open_store_ext(&spec(&url, s)).expect("open");
        st.stats().expect("read");
        stores.push(st);
    }
    let added = admin.connections() - before;
    assert!(
        added <= 2,
        "6 stores on one URL hold {added} new server connections (want one pool, at most 2)"
    );
    drop(stores);
    for s in &names {
        admin.drop_schema(s);
    }
}

/// B4: a writable open of an empty schema records both redaction epochs, as a fresh SQLite store
/// does, so a memory or knowledge store on Postgres is never reported as pending.
#[test]
fn a_fresh_store_records_both_redaction_epochs() {
    use wicked_estate_core::redact as r;
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let s = schema_name("epoch_fresh");
    admin.drop_schema(&s);
    let st = open_store_ext(&spec(&url, &s)).expect("open");
    assert_eq!(
        st.meta_get_key(r::TEXT_REDACTION_EPOCH_KEY).as_deref(),
        Some(r::TEXT_REDACTION_EPOCH.to_string().as_str())
    );
    assert_eq!(
        st.meta_get_key(r::REDACTION_EPOCH_KEY).as_deref(),
        Some(r::REDACTION_EPOCH.to_string().as_str())
    );
    assert!(!st.redaction_pending(), "a fresh store is not pending");
    drop(st);
    admin.drop_schema(&s);
}

/// B4: a store that holds text but no epoch is NOT stamped on a later open, and a code graph in
/// that state reports `redaction_pending` (the trait default said false for every PG store).
#[test]
fn a_code_graph_without_an_epoch_is_pending_and_not_restamped() {
    use wicked_estate_core::redact as r;
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let s = schema_name("epoch_old");
    admin.drop_schema(&s);
    let mut st = open_store_ext(&spec(&url, &s)).expect("open");
    st.set_file_digest("src/lib.rs", "d1").expect("file row");
    st.upsert_nodes(&[node("old")]).expect("node");
    drop(st);
    // An older build wrote this store: no epoch recorded.
    admin.exec(&format!(
        "DELETE FROM \"{s}\".meta WHERE k IN ('{}', '{}')",
        r::REDACTION_EPOCH_KEY,
        r::TEXT_REDACTION_EPOCH_KEY
    ));
    let st = open_store_ext(&spec(&url, &s)).expect("reopen");
    assert_eq!(st.meta_get_key(r::REDACTION_EPOCH_KEY), None, "restamped");
    assert_eq!(
        st.meta_get_key(r::TEXT_REDACTION_EPOCH_KEY),
        None,
        "restamped"
    );
    assert!(
        st.redaction_pending(),
        "a code graph with no epoch is pending"
    );
    drop(st);
    admin.drop_schema(&s);
}

/// A5: a read-only open of a schema that does not exist fails, and creates nothing.
#[test]
fn a_read_only_open_never_creates_a_schema() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let s = schema_name("ro_missing");
    admin.drop_schema(&s);
    let schema = wicked_estate_store::PgSchema::parse(&s).unwrap();
    let err = match wicked_estate_store::PostgresStore::open_readonly(&url, &schema) {
        Ok(_) => panic!("a read-only open of a missing schema succeeded"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("no complete estate store"), "{err}");
    assert!(
        !admin.schema_exists(&s),
        "the read-only open created the schema"
    );
    // An empty schema (no store tables) is refused the same way, and stays empty.
    admin.exec(&format!("CREATE SCHEMA \"{s}\""));
    assert!(wicked_estate_store::PostgresStore::open_readonly(&url, &schema).is_err());
    assert_eq!(
        admin.count(&format!(
            "SELECT count(*) FROM pg_tables WHERE schemaname = '{s}'"
        )),
        0,
        "the read-only open created tables"
    );
    admin.drop_schema(&s);
}

/// A5: a read-only open runs no DDL and no meta INSERT, reads the store, and every write fails at
/// the server as a read-only transaction, in and out of a batch. A writable store sharing the
/// pool still writes: the read-only mode never sticks to a pooled connection.
#[test]
fn a_read_only_open_writes_nothing() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let s = schema_name("ro");
    admin.drop_schema(&s);
    let schema = wicked_estate_store::PgSchema::parse(&s).unwrap();
    let mut rw = wicked_estate_store::PostgresStore::open(&url, &schema).expect("writable open");
    rw.upsert_nodes(&[node("seen")]).expect("write");
    // What a writable open would put back: the graph_version row and an index.
    admin.exec(&format!(
        "DELETE FROM \"{s}\".meta WHERE k = 'graph_version'"
    ));
    admin.exec(&format!("DROP INDEX \"{s}\".idx_nodes_kind"));

    let mut ro =
        wicked_estate_store::PostgresStore::open_readonly(&url, &schema).expect("read-only open");
    assert!(
        ro.get_node(&SymbolId("pgf1:seen".into()))
            .expect("read")
            .is_some()
    );
    assert_eq!(
        admin.count(&format!(
            "SELECT count(*) FROM \"{s}\".meta WHERE k = 'graph_version'"
        )),
        0,
        "the read-only open inserted a meta row"
    );
    assert_eq!(
        admin.count(&format!(
            "SELECT count(*) FROM pg_indexes WHERE schemaname = '{s}' AND indexname = 'idx_nodes_kind'"
        )),
        0,
        "the read-only open ran DDL"
    );
    for round in 0..3 {
        let err = ro
            .upsert_nodes(&[node("ro_write")])
            .expect_err("a read-only store wrote")
            .to_string();
        assert!(
            err.contains("read-only transaction"),
            "round {round}: {err}"
        );
        ro.begin_batch().expect("read-only batch");
        let err = ro
            .upsert_nodes(&[node("ro_batch_write")])
            .expect_err("a read-only batch wrote")
            .to_string();
        assert!(
            err.contains("read-only transaction"),
            "round {round}: {err}"
        );
        ro.rollback_batch().expect("rollback");
        // The writable store, on the same pool, between the read-only store's checkouts.
        rw.upsert_nodes(&[node(&format!("rw_{round}"))])
            .unwrap_or_else(|e| panic!("round {round}: the writable store cannot write: {e}"));
        rw.begin_batch().expect("batch");
        rw.upsert_nodes(&[node(&format!("rw_batch_{round}"))])
            .unwrap_or_else(|e| panic!("round {round}: batch write: {e}"));
        rw.commit_batch().expect("commit");
    }
    assert_eq!(
        admin.count(&format!(
            "SELECT count(*) FROM \"{s}\".nodes WHERE symbol LIKE 'pgf1:ro_%'"
        )),
        0
    );
    assert_eq!(ro.stats().expect("stats").node_count, 7);
    // A URL that also names a schema is ambiguous: refused.
    let both = spec(&url, &s);
    assert!(wicked_estate_store::PostgresStore::open_readonly(&both, &schema).is_err());
    assert!(wicked_estate_store::PostgresStore::open(&both, &schema).is_err());
    drop((ro, rw));
    admin.drop_schema(&s);
}

/// The shared pool outlives the runtime of the caller that first opened it: a store opened and
/// used inside a multi-thread runtime that then ends, and another opened afterwards, both work.
#[test]
fn the_pool_outlives_a_callers_runtime() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let s = schema_name("rt");
    admin.drop_schema(&s);
    let schema = wicked_estate_store::PgSchema::parse(&s).unwrap();
    let first = {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            tokio::task::spawn_blocking({
                let (url, schema) = (url.clone(), schema.clone());
                move || {
                    let mut st = wicked_estate_store::PostgresStore::open(&url, &schema).unwrap();
                    st.upsert_nodes(&[node("rt")]).unwrap();
                    st
                }
            })
            .await
            .unwrap()
        })
    };
    // Called from inside a multi-thread runtime's worker (the block_in_place path).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let n = rt.block_on(async {
        let (url, schema) = (url.clone(), schema.clone());
        tokio::spawn(async move {
            let st = wicked_estate_store::PostgresStore::open(&url, &schema).unwrap();
            st.stats().unwrap().node_count
        })
        .await
        .unwrap()
    });
    assert_eq!(n, 1);
    drop(rt);
    // Both runtimes are gone; the first store still reads.
    assert_eq!(
        first.stats().expect("read after runtimes ended").node_count,
        1
    );
    drop(first);
    admin.drop_schema(&s);
}

/// Concurrent first opens of one new schema all succeed: `CREATE SCHEMA/TABLE IF NOT EXISTS`
/// race on Postgres, so the creating opens are serialized.
#[test]
fn concurrent_first_opens_of_a_schema_all_succeed() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    for round in 0..3 {
        let s = schema_name(&format!("race_{round}"));
        admin.drop_schema(&s);
        let schema = wicked_estate_store::PgSchema::parse(&s).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let (url, schema, barrier) = (url.clone(), schema.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    wicked_estate_store::PostgresStore::open(&url, &schema).map(drop)
                })
            })
            .collect();
        for h in handles {
            h.join()
                .expect("thread")
                .unwrap_or_else(|e| panic!("round {round}: a concurrent first open failed: {e}"));
        }
        admin.drop_schema(&s);
    }
}
