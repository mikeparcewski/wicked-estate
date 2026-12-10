//! Team Postgres foundations (estate team mode, wave 1): one team database holds one schema per
//! store, every open names its schema, a read-only open writes nothing, one pool per process, and
//! a fresh store carries the redaction epochs. Needs a live Postgres (`TEST_POSTGRES_URL`) and
//! skips without one, like `postgres_conformance.rs`.
//!
//! The `spec`-based tests open through the store factory with a `?schema=` spec, the form every
//! CLI or MCP caller uses.

#![cfg(feature = "postgres")]

use wicked_estate_core::{
    Edge, EdgeKind, GraphRead, GraphWrite, Language, Location, Node, NodeKind, ResolutionTier,
    Span, SupportFact, SupportOwner, SymbolId,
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

    /// Server connections that name themselves `app` (their `application_name`).
    fn connections(&self, app: &str) -> i64 {
        self.count(&format!(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name = '{app}'"
        ))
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
    // Only this test's connections carry this name, whatever else uses the server.
    let app = format!("pgf1_pool_{}", std::process::id());
    let sep = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{sep}application_name={app}");
    let mut stores = Vec::new();
    for s in &names {
        let st = open_store_ext(&spec(&url, s)).expect("open");
        st.stats().expect("read");
        stores.push(st);
    }
    let held = admin.connections(&app);
    assert!(
        (1..=2).contains(&held),
        "6 stores on one URL hold {held} server connections (want one pool, at most 2)"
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
    // A memory or knowledge store (nodes, no file and no indexed root) is not a code graph: it
    // is never pending on the code-graph epoch.
    admin.exec(&format!("DELETE FROM \"{s}\".files"));
    let st = open_store_ext(&spec(&url, &s)).expect("reopen");
    assert!(st.stats().unwrap().node_count > 0);
    assert!(
        !st.redaction_pending(),
        "a text store is pending on the code epoch"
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
    // A store missing one table is refused too, and the error names the table.
    admin.drop_schema(&s);
    drop(wicked_estate_store::PostgresStore::open(&url, &schema).expect("writable open"));
    admin.exec(&format!("DROP TABLE \"{s}\".edge_history"));
    let err = match wicked_estate_store::PostgresStore::open_readonly(&url, &schema) {
        Ok(_) => panic!("a read-only open of a store missing a table succeeded"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("missing: edge_history"), "{err}");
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
    // A URL no earlier test used, so this test's first open creates the pool, inside the
    // runtime that ends below.
    let url = format!(
        "{url}{}application_name=pgf1_rt_{}",
        if url.contains('?') { '&' } else { '?' },
        std::process::id()
    );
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

/// Batches hand pooled connections from store to store with no ordinary checkout between them:
/// schema A's batch, then schema B's, then a read-only batch, then a writable one. Each batch
/// sets its own schema and access mode, so every row lands in its own schema and the read-only
/// batch never writes.
#[test]
fn batches_never_inherit_another_stores_schema_or_mode() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let (a, b) = (schema_name("hand_a"), schema_name("hand_b"));
    admin.drop_schema(&a);
    admin.drop_schema(&b);
    let (sa, sb) = (
        wicked_estate_store::PgSchema::parse(&a).unwrap(),
        wicked_estate_store::PgSchema::parse(&b).unwrap(),
    );
    let mut wa = wicked_estate_store::PostgresStore::open(&url, &sa).expect("open a");
    let mut wb = wicked_estate_store::PostgresStore::open(&url, &sb).expect("open b");
    let mut ro = wicked_estate_store::PostgresStore::open_readonly(&url, &sa).expect("ro a");
    for i in 0..6 {
        wa.begin_batch().unwrap();
        wa.upsert_nodes(&[node(&format!("a{i}"))]).unwrap();
        wa.commit_batch().unwrap();
        wb.begin_batch().unwrap();
        wb.upsert_nodes(&[node(&format!("b{i}"))]).unwrap();
        wb.commit_batch().unwrap();
        ro.begin_batch().unwrap();
        let err = ro
            .upsert_nodes(&[node(&format!("ro{i}"))])
            .expect_err("a read-only batch wrote");
        assert!(err.to_string().contains("read-only transaction"), "{err}");
        ro.rollback_batch().unwrap();
        wb.begin_batch().unwrap();
        wb.upsert_nodes(&[node(&format!("b_after_ro{i}"))])
            .unwrap_or_else(|e| panic!("round {i}: a writable batch after a read-only one: {e}"));
        wb.commit_batch().unwrap();
    }
    let count = |schema: &str, like: &str| {
        admin.count(&format!(
            "SELECT count(*) FROM \"{schema}\".nodes WHERE symbol LIKE 'pgf1:{like}%'"
        ))
    };
    assert_eq!(count(&a, "a"), 6, "schema a");
    assert_eq!(count(&a, "b"), 0, "schema a holds b's rows");
    assert_eq!(count(&b, "b"), 12, "schema b");
    assert_eq!(count(&b, "a"), 0, "schema b holds a's rows");
    assert_eq!(
        count(&a, "ro") + count(&b, "ro"),
        0,
        "the read-only batch wrote"
    );
    drop((wa, wb, ro));
    admin.drop_schema(&a);
    admin.drop_schema(&b);
}

/// The support and semantics advisory locks are per store. A writer in schema B is never
/// blocked by schema A's exclusive support lock, held by A's open batch. (Before, the lock key
/// was one constant for the whole database: B waited on A, and a caller holding A's batch
/// while writing B hung, with nothing for Postgres's deadlock detector to see.)
#[test]
fn one_stores_batch_lock_never_blocks_another_store() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let (a, b) = (schema_name("lock_a"), schema_name("lock_b"));
    admin.drop_schema(&a);
    admin.drop_schema(&b);
    let open = |s: &str| {
        wicked_estate_store::PostgresStore::open(
            &url,
            &wicked_estate_store::PgSchema::parse(s).unwrap(),
        )
        .expect("open")
    };
    let (mut sa, mut sb) = (open(&a), open(&b));
    let edge = || {
        Edge::new(
            SymbolId("pgf1:src".into()),
            SymbolId("pgf1:dst".into()),
            EdgeKind::Calls,
            ResolutionTier::Scip,
            "scip-typescript",
        )
    };
    let owner = SupportOwner::new("pgf1", "snap").unwrap();
    let fact = SupportFact::from_edge(edge()).expect("fact");
    sa.begin_batch().unwrap();
    // A's batch now holds A's support lock EXCLUSIVE until it commits.
    sa.replace_edge_supports(&owner, 1, &[fact]).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        // `upsert_edges` takes the support lock SHARED first.
        let _ = tx.send(sb.upsert_edges(&[edge()]).map_err(|e| e.to_string()));
        sb
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(10));
    // Release A either way, so a blocked writer finishes and the test never hangs.
    sa.commit_batch().unwrap();
    let sb = writer.join().expect("writer thread");
    match got {
        Ok(r) => r.expect("schema b's write"),
        Err(_) => panic!("schema b's write waited on schema a's batch lock"),
    }
    assert_eq!(sb.all_edges().unwrap().len(), 1);
    drop((sa, sb));
    admin.drop_schema(&a);
    admin.drop_schema(&b);
}

/// A writable open of a store already at this build's DDL runs no DDL: it takes no lock that
/// conflicts with the store's writers. The probe is a transaction that holds ROW EXCLUSIVE (what
/// every writer holds) on `nodes` and `unresolved_refs`. `ALTER TABLE ... ADD COLUMN IF NOT
/// EXISTS` (ACCESS EXCLUSIVE) and `CREATE INDEX IF NOT EXISTS` (SHARE) on them would wait for it.
/// The second half shows the probe catches DDL: with the version row gone, the open waits.
#[test]
fn a_second_open_of_a_current_store_runs_no_ddl() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let probe = Admin::new(&url);
    let s = schema_name("ddl_once");
    admin.drop_schema(&s);
    let schema = wicked_estate_store::PgSchema::parse(&s).unwrap();
    drop(wicked_estate_store::PostgresStore::open(&url, &schema).expect("first open"));
    assert_eq!(
        admin.count(&format!(
            "SELECT count(*) FROM \"{s}\".meta WHERE k = 'schema_ddl_sha1'"
        )),
        1,
        "the first open records the DDL version"
    );
    // Open in a thread; Some(result) if it finished within `wait`.
    let open_within = |wait: std::time::Duration| {
        let (tx, rx) = std::sync::mpsc::channel();
        let (url, schema) = (url.clone(), schema.clone());
        let t = std::thread::spawn(move || {
            let _ = tx.send(
                wicked_estate_store::PostgresStore::open(&url, &schema)
                    .map(drop)
                    .map_err(|e| e.to_string()),
            );
        });
        (rx.recv_timeout(wait).ok(), t, rx)
    };
    let hold = || {
        let mut tx = probe.rt.block_on(probe.pool.begin()).expect("probe tx");
        probe
            .rt
            .block_on(
                sqlx::query(&format!(
                    "LOCK TABLE \"{s}\".nodes, \"{s}\".unresolved_refs IN ROW EXCLUSIVE MODE"
                ))
                .execute(&mut *tx),
            )
            .expect("probe lock");
        tx
    };

    let tx = hold();
    let (done, t, _rx) = open_within(std::time::Duration::from_secs(10));
    probe.rt.block_on(tx.rollback()).unwrap();
    t.join().unwrap();
    match done {
        Some(r) => r.expect("second open"),
        None => panic!("a second open of a current store waited on a writer's lock (it ran DDL)"),
    }

    admin.exec(&format!(
        "DELETE FROM \"{s}\".meta WHERE k = 'schema_ddl_sha1'"
    ));
    let tx = hold();
    let (done, t, rx) = open_within(std::time::Duration::from_secs(3));
    assert!(
        done.is_none(),
        "with no DDL version the open ran DDL without waiting: the probe sees nothing"
    );
    probe.rt.block_on(tx.rollback()).unwrap();
    t.join().unwrap();
    rx.recv()
        .expect("open result")
        .expect("the open completes once the writer ends");
    assert_eq!(
        admin.count(&format!(
            "SELECT count(*) FROM \"{s}\".meta WHERE k = 'schema_ddl_sha1'"
        )),
        1,
        "the DDL run records the version again"
    );
    admin.drop_schema(&s);
}

/// Grants. `CREATE SCHEMA IF NOT EXISTS` checks CREATE on the database before it checks whether
/// the schema exists, so an app role that owns its store's schema but may not create schemas
/// must never issue it. An admin creates the schema and makes the app role its owner; the app
/// role then brings the store up and later upgrades its DDL with no database CREATE. A missing
/// schema the role may not create fails loud and names the grants.
#[test]
fn a_schema_owner_without_database_create_brings_its_store_up() {
    let Some(url) = url() else { return };
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let admin = Admin::new(&url);
    let role = format!("pgf1_app_{}", std::process::id());
    // Made up per run; the role is dropped at the end.
    let password = format!("pgf1-app-{}-not-a-secret", std::process::id()); // ggignore: made-up test value
    let (s, missing) = (schema_name("owner"), schema_name("owner_missing"));
    admin.drop_schema(&s);
    admin.drop_schema(&missing);
    admin.exec(&format!("CREATE ROLE {role} LOGIN PASSWORD '{password}'"));
    assert_eq!(
        admin.count(&format!(
            "SELECT count(*) FROM (SELECT 1 WHERE has_database_privilege('{role}', \
             current_database(), 'CREATE')) t"
        )),
        0,
        "the app role has no CREATE on the database"
    );
    admin.exec(&format!("CREATE SCHEMA \"{s}\" AUTHORIZATION {role}"));
    let sep = if url.contains('?') { '&' } else { '?' };
    let app = format!("{url}{sep}user={role}&password={password}");

    // First bring-up, into the schema the admin made and gave to the app role.
    let mut first = open_store_ext(&spec(&app, &s)).expect("the owner brings up its schema");
    first
        .upsert_nodes(&[node("kept")])
        .expect("the owner writes");
    drop(first);

    // A DDL upgrade: the store records an older DDL version, so the open runs the DDL again.
    admin.exec(&format!(
        "UPDATE \"{s}\".meta SET v = 'older-ddl' WHERE k = 'schema_ddl_sha1'"
    ));
    let upgraded = open_store_ext(&spec(&app, &s)).expect("the owner upgrades its schema");
    assert_eq!(
        admin.count(&format!(
            "SELECT count(*) FROM \"{s}\".meta WHERE k = 'schema_ddl_sha1' AND v <> 'older-ddl'"
        )),
        1,
        "the upgrade records this build's DDL version"
    );
    assert!(
        upgraded
            .get_node(&SymbolId("pgf1:kept".into()))
            .expect("read")
            .is_some(),
        "the upgrade keeps the store's rows"
    );
    drop(upgraded);

    // A schema the role may not create: refused, and the error names the grants.
    let err = match open_store_ext(&spec(&app, &missing)) {
        Ok(_) => panic!("a role without database CREATE created a schema"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("CREATE on the database") && err.contains("owner"),
        "the error names the grants: {err}"
    );
    assert!(
        !err.contains(&password),
        "the error never carries the password"
    );
    assert!(!admin.schema_exists(&missing));

    admin.drop_schema(&s);
    admin.exec(&format!("DROP OWNED BY {role}"));
    admin.exec(&format!("DROP ROLE {role}"));
}
