//! Functional test for the team store (Phase 8, foundation team leg): the SAME
//! estate operations that define the local `GraphStore` contract must pass
//! against the shared Postgres a team store URL (`WICKED_STORE_URL`) selects.
//!
//! Skips gracefully when `TEST_POSTGRES_URL` is not set (same convention as
//! `postgres_conformance.rs`; CI's postgres-conformance job provides it).
//!
//! Store selection is exercised through the PURE seam
//! (`resolve_store_spec_from`) rather than by mutating process env — env vars
//! are process-global and the thin `resolve_store_spec` wrapper only reads
//! two of them (unit-tested separately in the lib).

#![cfg(feature = "postgres")]

/// Cross-BINARY serialization: this file and `postgres_conformance.rs` share one database
/// (same table names, fresh-schema drops). Cargo currently runs integration-test binaries
/// sequentially, but that is an implementation detail, not a contract — a session-level
/// Postgres advisory lock makes the isolation explicit. Held for the whole test; released
/// on drop (and by the server if the session dies). Same key in both files.
struct PgTestLease {
    rt: tokio::runtime::Runtime,
    pool: sqlx::PgPool,
}

impl PgTestLease {
    const KEY: i64 = 0x5749_434B; // "WICK"

    fn acquire(url: &str) -> Self {
        use sqlx::postgres::PgPoolOptions;
        let rt = tokio::runtime::Runtime::new().expect("tokio");
        // max_connections(1): the advisory lock is session-scoped, so it must live on the
        // one connection this pool will ever hand out.
        let pool = rt
            .block_on(PgPoolOptions::new().max_connections(1).connect(url))
            .expect("connect for test lease");
        rt.block_on(
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(Self::KEY)
                .execute(&pool),
        )
        .expect("acquire pg advisory test lock");
        Self { rt, pool }
    }
}

impl Drop for PgTestLease {
    fn drop(&mut self) {
        let _ = self.rt.block_on(
            sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(Self::KEY)
                .execute(&self.pool),
        );
    }
}

/// A fresh schema for one test: dropped with everything in it, then handed to the open, which
/// creates it again. The name is per test (the caller's tag), so a leftover from another run or
/// test is never reused. `symbol_gen` is why a fresh one matters: its `had_node` marker is sticky
/// by design, so a leftover row would flip first-insert epochs from 0 to 1.
fn fresh_schema(url: &str, tag: &str) -> wicked_estate_store::PgSchema {
    use sqlx::postgres::PgPoolOptions;
    let schema = wicked_estate_store::PgSchema::parse(&format!("team_{tag}")).expect("schema name");
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    let pool = rt
        .block_on(PgPoolOptions::new().max_connections(1).connect(url))
        .expect("connect for cleanup");
    rt.block_on(
        sqlx::query(&format!(
            "DROP SCHEMA IF EXISTS {} CASCADE",
            schema.quoted()
        ))
        .execute(&pool),
    )
    .expect("drop the test schema");
    schema
}

#[test]
fn team_store_selection_drives_postgres_conformance() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("team_runtime: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _lease = PgTestLease::acquire(&url);

    // 1. The seam: a team store URL is the store over the local default (WICKED_ESTATE_DB, a
    //    narrower pin, would outrank it with a warning). The team URL names the store's schema
    //    (one team database, one schema per store and repo).
    let schema = fresh_schema(&url, "team_profile");
    let sep = if url.contains('?') { '&' } else { '?' };
    let team_url = format!("{url}{sep}schema={schema}");
    let spec = wicked_estate_store::resolve_store_spec_from(
        None,
        Some(&team_url),
        None,
        ".wicked-estate/graph.db",
    )
    .expect("the team store URL resolves")
    .spec;
    assert_eq!(spec, team_url, "the team store must be WICKED_STORE_URL");

    // A team URL that names no schema is refused before any connection, by the selection and by
    // the factory: no schema is assumed.
    let bare = wicked_estate_store::resolve_store_spec_from(None, Some(&url), None, "g.db")
        .expect_err("a team URL without a schema was selected")
        .to_string();
    assert!(bare.contains("?schema="), "{bare}");
    let bare = match wicked_estate_store::open_store(&url) {
        Ok(_) => panic!("a team URL without a schema opened"),
        Err(e) => e.to_string(),
    };
    assert!(bare.contains("?schema="), "{bare}");

    // 2. The factory seam (ADR-003): the resolved spec opens through the same
    //    open_store entrypoint every binary uses — no caller-side special-casing.
    let store = wicked_estate_store::open_store(&spec).expect("factory opens resolved spec");
    let caps = wicked_estate_core::GraphRead::capabilities(&*store);
    assert!(
        caps.shared_writers,
        "team store must support shared writers"
    );
    assert!(
        caps.transactional_batch,
        "team store must have transactional batches (torn-read fix, decision #8)"
    );
    drop(store);

    // 3. The contract: the full GraphStore conformance suite — the exact operations the
    //    local SQLite store is held to — against the team-resolved Postgres.
    let schema = fresh_schema(&url, "team_profile");
    let (store_url, spec_schema) = wicked_estate_store::split_pg_spec(&spec).expect("split spec");
    assert_eq!(spec_schema, schema);
    let mut store =
        wicked_estate_store::PostgresStore::open(&store_url, &schema).expect("open postgres store");
    store.set_history_enabled(true).expect("enable history");
    wicked_estate_core::conformance::graph_store_suite(&mut store);
}
