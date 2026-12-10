//! Postgres conformance tests — skip gracefully when `TEST_POSTGRES_URL` is not set.
//!
//! Run against a real Postgres instance:
//!   TEST_POSTGRES_URL=postgres://user:pass@localhost/wicked_test \
//!   cargo test -p wicked-estate-store --features postgres

#![cfg(feature = "postgres")]

use wicked_estate_core::{
    Edge, EdgeKind, GraphRead, GraphWrite, Language, Location, Node, NodeKind, ResolutionTier,
    Span, SymbolId,
};

/// Both tests hit the same database (same table names). The Rust test harness runs tests in one
/// binary concurrently, so serialize them — a fresh-schema drop racing another test's writes
/// would produce phantom failures unrelated to the contract.
static PG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Cross-BINARY serialization: this file and `team_runtime.rs` share one database. Cargo
/// currently runs integration-test binaries sequentially, but that is an implementation
/// detail, not a contract — a session-level Postgres advisory lock makes the isolation
/// explicit. Held for the whole test; released on drop (and by the server if the session
/// dies). Same key in both files.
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
    let schema = wicked_estate_store::PgSchema::parse(&format!("conf_{tag}")).expect("schema name");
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
fn postgres_store_satisfies_graph_store_contract() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);

    let schema = fresh_schema(&url, "postgres_store_satisfies_graph_store_con");

    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    store.set_history_enabled(true).expect("enable history");
    wicked_estate_core::conformance::graph_store_suite(&mut store);
}

/// Ranked text search (X1) on a live Postgres: the SAME suite SQLite runs (tests/conformance.rs),
/// so the generated `tsvector`, its identifier split and the `ts_rank_cd` order are pinned
/// against the orders BM25 also produces.
#[test]
fn postgres_store_satisfies_text_search_contract() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);
    let schema = fresh_schema(&url, "text_search");
    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    assert_eq!(
        store.search_mode().as_str(),
        "tsvector",
        "the suite pins the baseline: run it on a database without pg_trgm"
    );
    wicked_estate_core::conformance::text_search_suite(&mut store);
}

/// Multi-file symbol contributions (M4 / Option A — wicked-estate#152) on a live Postgres — the
/// SAME shared suite the Mem/Sqlite tests pin (tests/conformance.rs), so the PG `node_files`
/// contribution table, definition-preferred derived primary, and remove_file survivor re-home
/// cannot drift without a test signal.
#[test]
fn postgres_store_satisfies_multi_file_contribution_contract() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);

    let schema = fresh_schema(&url, "postgres_store_satisfies_multi_file_cont");

    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    wicked_estate_core::conformance::multi_file_contribution_suite(&mut store);
}

/// Edge contributions (wicked-estate#543) on a live Postgres: the SAME shared suite the
/// Mem/Sqlite/Surreal tests run, so the PG `edge_files` table cannot drift silently.
#[test]
fn postgres_store_satisfies_edge_contribution_contract() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);

    let schema = fresh_schema(&url, "postgres_store_satisfies_edge_contributi");

    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    wicked_estate_core::conformance::edge_contribution_suite(&mut store);
}

/// TS-S2A authoritative, replaceable edge support on a live Postgres — the SAME shared suite the
/// Mem/Sqlite/Surreal tests run, so the PG support tables, the per-replacement transaction (a
/// SAVEPOINT inside an open batch) and the remove_file/prune heal cannot drift silently.
#[test]
fn postgres_store_satisfies_support_replacement_contract() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);

    let schema = fresh_schema(&url, "postgres_store_satisfies_support_replace");

    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    wicked_estate_core::conformance::support_replacement_suite(&mut store);
}

/// TS-S2C semantic evidence on a live Postgres — the same shared suite every backend runs.
#[test]
fn postgres_store_satisfies_semantic_evidence_contract() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);

    let schema = fresh_schema(&url, "postgres_store_satisfies_semantic_eviden");

    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    wicked_estate_core::conformance::semantic_evidence_suite(&mut store);
}

/// The back-fill support surface (#141) on a live Postgres — the SAME shared body the
/// Mem/Sqlite unit tests pin, so the PG implementations of `parked_relative_import_refs`
/// and `delete_unresolved_refs` cannot drift without a test signal.
#[test]
fn postgres_store_satisfies_backfill_support_contract() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);

    let schema = fresh_schema(&url, "postgres_store_satisfies_backfill_suppor");

    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    wicked_estate_store::backfill_conformance::backfill_support_suite(&mut store);
}

fn node(name: &str, file: &str) -> Node {
    Node::new(
        SymbolId(format!("torn:{name}")),
        NodeKind::Function,
        name,
        Language::new("rust"),
        Location::new(file, Span::ZERO),
    )
}

fn edge(a: &Node, b: &Node) -> Edge {
    Edge::new(
        a.symbol.clone(),
        b.symbol.clone(),
        EdgeKind::Calls,
        ResolutionTier::Scip,
        "torn-read-test",
    )
}

/// Locked decision #8 regression test: the graph batch must be ONE transaction — a concurrent
/// reader on its own connection sees the pre-batch state or the full committed batch, NEVER a
/// partial batch (the torn read).
///
/// Choreography (channel-synchronized, deterministic — not a timing lottery):
///   writer:  begin_batch → upsert first half → [A] → wait [B] → upsert second half + edges
///            → commit_batch → [C]
///   reader:  wait [A] → sample counts (must be 0 or FULL; the old per-statement auto-commit
///            impl deterministically shows the half-written batch here) → [B] → wait [C]
///            → sample counts (must be FULL)
///
/// Also pins read-your-own-writes INSIDE the batch on the writer store: the resolver's
/// `SymbolIndex` lookups during `index_path` must see nodes written earlier in the same batch.
#[test]
fn postgres_batch_commits_atomically_no_torn_reads() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_torn_read: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);

    let schema = fresh_schema(&url, "postgres_batch_commits_atomically_no_tor");

    const HALF: usize = 50;
    const FULL: u64 = (HALF as u64) * 2;

    let nodes: Vec<Node> = (0..HALF * 2)
        .map(|i| node(&format!("fn_{i:03}"), "src/torn.rs"))
        .collect();
    let edges: Vec<Edge> = nodes.windows(2).map(|w| edge(&w[0], &w[1])).collect();

    // Open BOTH stores before the batch starts: `open` runs `ALTER TABLE … IF NOT EXISTS`
    // migrations that need locks an open batch transaction would block on.
    let reader =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open reader store");
    let mut writer =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open writer store");

    let (tx_a, rx_a) = std::sync::mpsc::channel::<()>();
    let (tx_b, rx_b) = std::sync::mpsc::channel::<()>();
    let (tx_c, rx_c) = std::sync::mpsc::channel::<()>();

    let writer_nodes = nodes.clone();
    let writer_edges = edges.clone();
    let writer_thread = std::thread::spawn(move || {
        writer.begin_batch().expect("begin_batch");
        writer
            .upsert_nodes(&writer_nodes[..HALF])
            .expect("upsert first half");

        // Read-your-own-writes inside the open batch (same store, same transaction).
        let own = writer.stats().expect("writer stats").node_count;
        assert_eq!(
            own, HALF as u64,
            "writer must see its own uncommitted batch writes (resolver depends on this)"
        );

        tx_a.send(()).expect("signal A");
        rx_b.recv().expect("wait B");

        writer
            .upsert_nodes(&writer_nodes[HALF..])
            .expect("upsert second half");
        writer.upsert_edges(&writer_edges).expect("upsert edges");
        writer.commit_batch().expect("commit_batch");
        tx_c.send(()).expect("signal C");
    });

    // [A] — the writer is mid-batch with exactly HALF nodes written and uncommitted.
    rx_a.recv().expect("wait A");
    let mid = reader.stats().expect("reader stats mid-batch");
    assert!(
        mid.node_count == 0 || mid.node_count == FULL,
        "TORN READ: concurrent reader saw {} of {FULL} nodes mid-batch — \
         the graph batch is not one transaction (locked decision #8)",
        mid.node_count
    );
    assert!(
        mid.edge_count == 0 || mid.edge_count == FULL - 1,
        "TORN READ: concurrent reader saw {} of {} edges mid-batch",
        mid.edge_count,
        FULL - 1
    );

    tx_b.send(()).expect("signal B");
    rx_c.recv().expect("wait C");
    writer_thread.join().expect("writer thread");

    // After commit the full batch is visible — all nodes AND all edges.
    let after = reader.stats().expect("reader stats post-commit");
    assert_eq!(after.node_count, FULL, "full batch visible after commit");
    assert_eq!(
        after.edge_count,
        FULL - 1,
        "all batch edges visible after commit"
    );
}

/// TS-S2A on concurrent Postgres writers (`shared_writers: true`): replacements are serialized by
/// the support advisory lock, so racing generations can never move an owner backwards or leave it
/// holding a mix of two generations' facts. Generation 3 always wins; generation 2 either applied
/// first (and was replaced) or was refused as stale. Repeated to give the race room to happen.
#[test]
fn postgres_concurrent_support_replacements_serialize() {
    use wicked_estate_core::SupportOwner;
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);
    let schema = fresh_schema(&url, "postgres_concurrent_support_replacements");

    let fact = |target: &str| {
        Edge::new(
            SymbolId("race:src".into()),
            SymbolId(format!("race:{target}")),
            EdgeKind::Calls,
            ResolutionTier::Scip,
            "scip-typescript",
        )
    };
    let gen2: Vec<Edge> = (0..20).map(|i| fact(&format!("two{i}"))).collect();
    let gen3: Vec<Edge> = (0..20).map(|i| fact(&format!("three{i}"))).collect();
    for round in 0..10 {
        let owner = SupportOwner::new("race", format!("round{round}")).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        // Both stores are opened up front: concurrent `CREATE TABLE IF NOT EXISTS` is itself a
        // Postgres race, and a panic before the barrier would strand the other thread.
        let spawn = |generation: u64, facts: Vec<Edge>| {
            let (owner, barrier) = (owner.clone(), barrier.clone());
            let mut store = wicked_estate_store::PostgresStore::open(&url, &schema).expect("open");
            let facts: Vec<wicked_estate_core::SupportFact> = facts
                .into_iter()
                .map(|e| wicked_estate_core::SupportFact::from_edge(e).expect("valid fact"))
                .collect();
            std::thread::spawn(move || {
                barrier.wait();
                store.replace_edge_supports(&owner, generation, &facts)
            })
        };
        let a = spawn(2, gen2.clone());
        let b = spawn(3, gen3.clone());
        let ra = a.join().expect("thread a");
        b.join()
            .expect("thread b")
            .expect("generation 3 always applies");
        if let Err(e) = ra {
            assert!(e.to_string().contains("stale generation"), "{e}");
        }
        let store = wicked_estate_store::PostgresStore::open(&url, &schema).expect("open");
        assert_eq!(
            store.support_generation(&owner).unwrap(),
            Some(3),
            "round {round}"
        );
        for f in &gen2 {
            assert!(
                store
                    .edge_supports(&f.source, &f.target, &f.kind)
                    .unwrap()
                    .iter()
                    .all(|r| r.owner != owner),
                "round {round}: a generation-2 fact survived generation 3"
            );
        }
        for f in &gen3 {
            assert_eq!(
                store
                    .edge_supports(&f.source, &f.target, &f.kind)
                    .unwrap()
                    .iter()
                    .filter(|r| r.owner == owner)
                    .count(),
                1,
                "round {round}: every generation-3 fact is held once"
            );
        }
    }
}

/// TS-S2A atomicity on a live Postgres, with the failure INSIDE the write: a trigger raises on a
/// poison row after the replacement already deleted a retracted fact and inserted a new one.
/// The store must be unchanged afterwards — outside a batch (the replacement's own transaction)
/// and inside one (a SAVEPOINT), where the caller's earlier batch writes must survive the commit.
#[test]
fn postgres_replacement_rolls_back_a_failure_inside_the_transaction() {
    use wicked_estate_core::{SupportFact, SupportOwner};
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);
    let schema = fresh_schema(&url, "postgres_replacement_rolls_back_a_failur");

    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    let raw = |sql: &str| {
        use sqlx::postgres::PgPoolOptions;
        let rt = tokio::runtime::Runtime::new().expect("tokio");
        let pool = rt
            .block_on(PgPoolOptions::new().max_connections(1).connect(&url))
            .expect("connect");
        // On this test's schema, where the store's tables are.
        let sql = format!("SET search_path TO {}; {sql}", schema.quoted());
        rt.block_on(sqlx::raw_sql(&sql).execute(&pool))
            .expect("raw sql");
    };
    let fact = |t: &str, by: &str| {
        SupportFact::new(
            format!("occ:{t}"),
            Edge::new(
                SymbolId("pg:src".into()),
                SymbolId(format!("pg:{t}")),
                EdgeKind::Calls,
                ResolutionTier::Scip,
                by,
            ),
        )
        .expect("fact")
    };
    let snapshot = |store: &wicked_estate_store::PostgresStore, owner: &SupportOwner| {
        let mut edges = store.all_edges().unwrap();
        edges.sort_by_key(|e| e.dedup_key());
        let mut rows = Vec::new();
        for t in ["a", "b", "c", "d"] {
            let f = fact(t, "x");
            rows.extend(
                store
                    .edge_supports(&f.edge.source, &f.edge.target, &f.edge.kind)
                    .unwrap(),
            );
        }
        (edges, rows, store.support_generation(owner).unwrap())
    };
    for in_batch in [false, true] {
        let owner = SupportOwner::new("scip-typescript", format!("web-{in_batch}")).unwrap();
        raw("DROP TRIGGER IF EXISTS ts_s2a_poison ON edge_supports;");
        store
            .replace_edge_supports(&owner, 1, &[fact("a", "scip"), fact("b", "scip")])
            .unwrap();
        raw(
            "CREATE OR REPLACE FUNCTION ts_s2a_poison() RETURNS trigger AS $$ \
             BEGIN IF NEW.data LIKE '%poison%' THEN RAISE EXCEPTION 'injected storage failure'; \
             END IF; RETURN NEW; END $$ LANGUAGE plpgsql; \
             CREATE TRIGGER ts_s2a_poison BEFORE INSERT ON edge_supports \
             FOR EACH ROW EXECUTE FUNCTION ts_s2a_poison();",
        );
        let before = snapshot(&store, &owner);
        if in_batch {
            store.begin_batch().unwrap();
            store
                .upsert_nodes(&[Node::new(
                    SymbolId(format!("pg:batch_node_{in_batch}")),
                    NodeKind::Function,
                    "batch_node",
                    Language::new("rust"),
                    Location::new("b.rs", Span::ZERO),
                )])
                .unwrap();
        }
        // `{a,b}` → `{b,c,d}`: a's delete and c's insert run before the poison row (d).
        let err = store
            .replace_edge_supports(
                &owner,
                2,
                &[fact("b", "scip"), fact("c", "scip"), fact("d", "poison")],
            )
            .expect_err("the trigger aborts the replacement");
        assert!(
            err.to_string().contains("injected storage failure"),
            "{err}"
        );
        if in_batch {
            store.commit_batch().unwrap();
            assert!(
                store
                    .get_node(&SymbolId(format!("pg:batch_node_{in_batch}")))
                    .unwrap()
                    .is_some(),
                "a failed replacement must not roll back the caller's batch"
            );
        }
        assert_eq!(
            snapshot(&store, &owner),
            before,
            "no half-old/half-new generation (in_batch={in_batch})"
        );
        raw("DROP TRIGGER IF EXISTS ts_s2a_poison ON edge_supports;");
        let ok = store
            .replace_edge_supports(&owner, 2, &[fact("b", "scip"), fact("c", "scip")])
            .expect("generation 2 is still free after the rollback");
        assert_eq!((ok.asserted, ok.retained, ok.retracted), (1, 1, 1));
        store.replace_edge_supports(&owner, 3, &[]).unwrap();
    }
}

/// #463: a semantic writer waits until a re-index batch has restored its snapshot.
#[test]
fn postgres_semantic_write_waits_for_reindex_restore() {
    use sqlx::postgres::PgPoolOptions;
    use std::time::Duration;
    use wicked_estate_core::ValidationClaim;

    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);
    let schema = fresh_schema(&url, "postgres_semantic_write_waits_for_reinde");

    // Open both stores before A's transaction so schema setup cannot block the writer thread.
    let mut a = wicked_estate_store::PostgresStore::open(&url, &schema).expect("open store A");
    let mut b = wicked_estate_store::PostgresStore::open(&url, &schema).expect("open store B");
    let node = Node::new(
        SymbolId("pg:semantic_claim".into()),
        NodeKind::Function,
        "pay",
        Language::new("rust"),
        Location::new("a.rs", Span::ZERO),
    );
    a.upsert_nodes(std::slice::from_ref(&node)).unwrap();
    a.set_node_semantics(
        &node.symbol,
        None,
        None,
        Some(&ValidationClaim::new(true, "alice").unwrap()),
    )
    .unwrap();
    a.begin_batch().unwrap();
    let snapshot = a.semantics_in_files(&["a.rs"]).unwrap();
    assert_eq!(snapshot.len(), 1);
    let symbol = node.symbol.clone();
    let writer = std::thread::spawn(move || {
        b.set_node_semantics(
            &symbol,
            None,
            None,
            Some(&ValidationClaim::new(false, "bob").unwrap()),
        )
    });

    // Poll on an independent connection: A's connection holds the shared semantics lock.
    // The test lease's advisory lock is always granted, so it cannot satisfy this query.
    let rt = tokio::runtime::Runtime::new().expect("tokio for lock poll");
    let pool = rt
        .block_on(PgPoolOptions::new().max_connections(1).connect(&url))
        .expect("connect for lock poll");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if writer.is_finished() {
            break;
        }
        let waiting: bool = rt
            .block_on(
                sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks \
                     WHERE locktype = 'advisory' AND NOT granted)",
                )
                .fetch_one(&pool),
            )
            .expect("poll waiting advisory lock");
        if waiting || writer.is_finished() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "store B neither finished nor waited on an advisory lock within 10 seconds"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    rt.block_on(pool.close());

    a.remove_file("a.rs").unwrap();
    a.upsert_nodes(std::slice::from_ref(&node)).unwrap();
    for (_, symbol, semantics) in snapshot {
        a.restore_node_semantics(&symbol, &semantics).unwrap();
    }
    a.commit_batch().unwrap();
    writer
        .join()
        .expect("semantic writer thread")
        .expect("Bob's semantic write");

    let claim = a.node_semantics(&node.symbol).unwrap().unwrap();
    assert!(
        !claim.requirement_validated,
        "Bob's retraction must survive"
    );
    assert_eq!(claim.requirement_validated_by.as_deref(), Some("bob"));
}

/// #472: trait rollback preserves five semantic fields after a failed remove-and-reinsert batch.
#[test]
fn postgres_failed_reextract_batch_rolls_back_semantics_and_retries() {
    use sqlx::postgres::PgPoolOptions;
    use wicked_estate_core::ValidationClaim;

    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);
    let schema = fresh_schema(&url, "postgres_failed_reextract_batch_rolls_ba");

    let rt = tokio::runtime::Runtime::new().expect("tokio");
    let pool = rt
        .block_on(PgPoolOptions::new().max_connections(1).connect(&url))
        .expect("connect for poison trigger");
    let raw = |sql: &str| {
        // On this test's schema, where the store's tables are.
        let sql = format!("SET search_path TO {}; {sql}", schema.quoted());
        rt.block_on(sqlx::raw_sql(&sql).execute(&pool))
            .expect("poison trigger SQL");
    };
    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    let node = node("pay", "a.rs");
    store
        .upsert_nodes(std::slice::from_ref(&node))
        .expect("seed node");
    store
        .set_node_semantics(
            &node.symbol,
            Some("pays"),
            Some("REQ-472"),
            Some(&ValidationClaim::new(true, "alice").expect("named actor")),
        )
        .expect("seed semantic fields");
    let mut before = store
        .node_semantics(&node.symbol)
        .expect("read seeded semantics")
        .expect("seeded semantics");
    before.requirement_validated_at = Some(1_000_000_000);
    store
        .restore_node_semantics(&node.symbol, &before)
        .expect("seed past validation time");

    raw(
        "CREATE OR REPLACE FUNCTION we472_poison() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'we472 poisoned node insert'; END; $$; \
         CREATE TRIGGER we472_poison BEFORE INSERT ON nodes \
         FOR EACH ROW EXECUTE FUNCTION we472_poison();",
    );
    // Keep cleanup ahead of the assertions even if the rollback expectation panics. Dropping the
    // store first releases any transaction locks before the side pool drops the trigger.
    let failed_batch = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.begin_batch().expect("begin failed batch");
        let snapshot = store
            .semantics_in_files(&["a.rs"])
            .expect("snapshot before removal");
        store.remove_file("a.rs").expect("remove old contribution");
        let insert = store.upsert_nodes(std::slice::from_ref(&node));
        wicked_estate_store::GraphStoreMutExt::rollback_batch(&mut store)
            .expect("roll back failed re-extraction through the trait override");
        let restored = store.node_semantics(&node.symbol);
        (snapshot, insert, restored)
    }));
    if let Err(panic) = failed_batch {
        drop(store);
        raw("DROP TRIGGER IF EXISTS we472_poison ON nodes; \
             DROP FUNCTION IF EXISTS we472_poison();");
        std::panic::resume_unwind(panic);
    }
    raw("DROP TRIGGER IF EXISTS we472_poison ON nodes; \
         DROP FUNCTION IF EXISTS we472_poison();");
    let (snapshot, insert, restored) = failed_batch.expect("failed batch completed");
    assert_eq!(
        snapshot,
        vec![("a.rs".into(), node.symbol.clone(), before.clone())]
    );
    let error = insert.expect_err("the trigger must fail the node insert");
    assert!(
        error.to_string().contains("we472 poisoned node insert"),
        "{error}"
    );
    assert_eq!(
        restored.expect("read semantics on the same store immediately after rollback"),
        Some(before.clone()),
        "rollback must discard the removal and preserve all five semantic fields"
    );

    store.begin_batch().expect("begin retry batch");
    let snapshot = store
        .semantics_in_files(&["a.rs"])
        .expect("snapshot retry semantics");
    store
        .remove_file("a.rs")
        .expect("remove retry contribution");
    store
        .upsert_nodes(std::slice::from_ref(&node))
        .expect("retry node insert without poison");
    for (_, symbol, semantics) in snapshot {
        store
            .restore_node_semantics(&symbol, &semantics)
            .expect("restore retry semantics");
    }
    store.commit_batch().expect("commit retry");
    assert_eq!(
        store
            .node_semantics(&node.symbol)
            .expect("read retry semantics"),
        Some(before),
        "retry must retain the original validator and seeded past time"
    );
}

/// #405: the secret backstop on a live Postgres — the same shared suite every backend runs.
#[test]
fn postgres_store_satisfies_secret_backstop_contract() {
    let url = match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) => u,
        Err(_) => {
            eprintln!("postgres_conformance: TEST_POSTGRES_URL not set — skipping");
            return;
        }
    };
    let _guard = PG_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _lease = PgTestLease::acquire(&url);

    let schema = fresh_schema(&url, "postgres_store_satisfies_secret_backstop");

    let mut store =
        wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres store");
    wicked_estate_core::conformance::secret_backstop_suite(&mut store);
}
