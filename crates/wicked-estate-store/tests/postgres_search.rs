//! PostgresStore text search on a live Postgres (wicked-estate X1, operator ruling D-5). Each
//! test runs in a database of its own, created and dropped here through the superuser
//! `TEST_POSTGRES_URL`, so an extension installed by one test is never seen by another (or by
//! tests/postgres_conformance.rs). Skips when `TEST_POSTGRES_URL` is not set.

#![cfg(feature = "postgres")]

use std::hash::{BuildHasher, Hasher};
use wicked_estate_core::{
    GraphRead, GraphWrite, Language, Location, Node, NodeKind, Span, SymbolId, SymbolQuery,
};
use wicked_estate_store::GraphStoreMutExt;
use wicked_estate_store::PostgresStore;
use wicked_estate_store::postgres::{SearchMode, provision_extensions};

/// `url` with its path (database) replaced by `db`, query string dropped.
fn with_db(url: &str, db: &str) -> String {
    let base = url.split('?').next().unwrap_or(url);
    let (head, _) = base
        .rsplit_once('/')
        .expect("a database path in TEST_POSTGRES_URL");
    format!("{head}/{db}")
}

/// `url` logging in as `user` / `password` instead of its own credentials.
fn with_login(url: &str, user: &str, password: &str) -> String {
    let (scheme, rest) = url.split_once("://").expect("scheme");
    let host = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    format!("{scheme}://{user}:{password}@{host}")
}

fn random_hex() -> String {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    format!("{:016x}", h.finish())
}

/// A fresh database (and an app role that owns nothing and may not install extensions), dropped
/// with the value.
struct Scratch {
    rt: tokio::runtime::Runtime,
    admin_root: String,
    /// Superuser URL of the scratch database.
    admin: String,
    /// Non-superuser app-role URL of the scratch database.
    app: String,
    db: String,
    role: String,
}

impl Scratch {
    fn new(tag: &str) -> Option<Self> {
        let Ok(root) = std::env::var("TEST_POSTGRES_URL") else {
            eprintln!("postgres_search: TEST_POSTGRES_URL not set — skipping");
            return None;
        };
        let suffix = format!("{}_{}", std::process::id(), &random_hex()[..8]);
        let db = format!("estate_x1_{tag}_{suffix}");
        let role = format!("estate_x1_app_{suffix}");
        let password = random_hex() + &random_hex();
        let rt = tokio::runtime::Runtime::new().expect("tokio");
        let exec = |url: &str, sql: String| {
            rt.block_on(async {
                use sqlx::Connection;
                let mut c = sqlx::PgConnection::connect(url).await.expect("connect");
                sqlx::query(&sql)
                    .execute(&mut c)
                    .await
                    .expect("scratch setup");
                c.close().await.expect("close");
            })
        };
        exec(&root, format!("CREATE DATABASE {db}"));
        exec(
            &root,
            format!("CREATE ROLE {role} LOGIN NOSUPERUSER PASSWORD '{password}'"),
        );
        let admin = with_db(&root, &db);
        exec(&admin, format!("GRANT ALL ON SCHEMA public TO {role}"));
        let app = with_login(&admin, &role, &password);
        Some(Self {
            rt,
            admin_root: root,
            admin,
            app,
            db,
            role,
        })
    }

    fn sql(&self, url: &str, sql: &str) -> Vec<String> {
        self.rt.block_on(async {
            use sqlx::Connection;
            let mut c = sqlx::PgConnection::connect(url).await.expect("connect");
            let rows: Vec<Option<String>> = sqlx::query_scalar(sql)
                .fetch_all(&mut c)
                .await
                .expect("query");
            c.close().await.expect("close");
            rows.into_iter().map(Option::unwrap_or_default).collect()
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let (root, db, role) = (&self.admin_root, &self.db, &self.role);
        self.rt.block_on(async {
            use sqlx::Connection;
            if let Ok(mut c) = sqlx::PgConnection::connect(root).await {
                let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"))
                    .execute(&mut c)
                    .await;
                let _ = sqlx::query(&format!("DROP ROLE IF EXISTS {role}"))
                    .execute(&mut c)
                    .await;
                let _ = c.close().await;
            }
        });
    }
}

fn node(id: &str, kind: NodeKind, name: &str, file: &str, doc: Option<&str>) -> Node {
    let mut n = Node::new(
        SymbolId(id.to_string()),
        kind,
        name,
        Language::new("rust"),
        Location::new(file, Span::ZERO),
    );
    n.doc = doc.map(str::to_string);
    n
}

fn ids(store: &PostgresStore, q: SymbolQuery) -> Vec<String> {
    store
        .find_symbols(&q)
        .expect("find_symbols")
        .into_iter()
        .map(|n| n.symbol.0)
        .collect()
}

fn text(t: &str) -> SymbolQuery {
    SymbolQuery {
        text: Some(t.to_string()),
        ..Default::default()
    }
}

fn seed(store: &mut PostgresStore) {
    store
        .upsert_nodes(&[
            node(
                "x1::a_payment",
                NodeKind::Function,
                "settle",
                "src/payments/ledger.rs",
                Some("settle one invoice"),
            ),
            node(
                "x1::b_prompt",
                NodeKind::Module,
                "prompt_submit",
                "hooks/prompt_submit.py",
                None,
            ),
            node("x1::c_axb", NodeKind::Function, "axb", "src/a.rs", None),
            node("x1::d_a_b", NodeKind::Function, "a_b", "src/a.rs", None),
            node(
                "x1::e_pct",
                NodeKind::Function,
                "rate_100pct",
                "src/a.rs",
                None,
            ),
        ])
        .expect("seed");
}

/// The stored JSON (file path, kind, language, every other field) is never searched: before X1 the
/// query was `name ILIKE $1 OR data ILIKE $1`.
#[test]
fn text_search_never_matches_the_stored_json() {
    let Some(s) = Scratch::new("json") else {
        return;
    };
    let mut store = PostgresStore::open(&s.app).expect("open");
    seed(&mut store);
    for q in [
        "payments", "ledger", "hooks", "Function", "rust", "src", "symbol",
    ] {
        assert!(ids(&store, text(q)).is_empty(), "{q:?} matched stored JSON");
    }
    assert_eq!(ids(&store, text("invoice")), vec!["x1::a_payment"]);
}

/// `%`, `_` and `\` in a text query are literal: before X1 the pattern was an unescaped
/// `%{text}%`, so `%` matched every node and `a_b` matched `axb`.
#[test]
fn like_metacharacters_in_a_text_query_are_literal() {
    let Some(s) = Scratch::new("like") else {
        return;
    };
    let mut store = PostgresStore::open(&s.app).expect("open");
    seed(&mut store);
    assert!(ids(&store, text("%")).is_empty());
    assert!(ids(&store, text("_")).is_empty());
    assert!(ids(&store, text("\\")).is_empty());
    assert_eq!(ids(&store, text("a_b")), vec!["x1::d_a_b"]);
    assert_eq!(ids(&store, text("100pct")), vec!["x1::e_pct"]);
}

/// `kinds`, `scope_prefix` and `limit` are SQL predicates: the limit cuts the filtered list,
/// never an unfiltered one truncated in Rust.
#[test]
fn kinds_and_limit_apply_before_the_cut() {
    let Some(s) = Scratch::new("limit") else {
        return;
    };
    let mut store = PostgresStore::open(&s.app).expect("open");
    let mut nodes: Vec<Node> = (0..30)
        .map(|i| {
            node(
                &format!("x1::c{i:02}"),
                NodeKind::Class,
                &format!("widget_{i}"),
                "src/w.rs",
                None,
            )
        })
        .collect();
    nodes.push(node(
        "x1::z_fn",
        NodeKind::Function,
        "widget_fn",
        "src/w.rs",
        None,
    ));
    store.upsert_nodes(&nodes).expect("upsert");
    let q = SymbolQuery {
        text: Some("widget".into()),
        kinds: vec![NodeKind::Function],
        limit: Some(1),
        ..Default::default()
    };
    assert_eq!(ids(&store, q), vec!["x1::z_fn"]);
    let q = SymbolQuery {
        kinds: vec![NodeKind::Class],
        limit: Some(3),
        ..Default::default()
    };
    assert_eq!(ids(&store, q), vec!["x1::c00", "x1::c01", "x1::c02"]);
}

/// D-5 baseline: no extension installed, so the store runs `tsvector` and says so.
#[test]
fn baseline_is_tsvector_with_no_extension() {
    let Some(s) = Scratch::new("base") else {
        return;
    };
    let store = PostgresStore::open(&s.app).expect("open");
    assert_eq!(store.search_mode(), &SearchMode::Tsvector);
    assert_eq!(store.text_search_mode(), Some("tsvector"));
    assert!(
        s.sql(
            &s.admin,
            "SELECT extname::text FROM pg_extension WHERE extname = 'pg_trgm'"
        )
        .is_empty()
    );
    assert_eq!(
        s.sql(
            &s.admin,
            "SELECT indexname::text FROM pg_indexes WHERE indexname = 'idx_nodes_name_trgm'"
        ),
        Vec::<String>::new(),
        "no trigram index without the extension"
    );
}

/// The app role may not install pg_trgm: provision run as it fails with a message that names the
/// fix, and nothing changes. The admin role installs it; a store opened afterwards (as the app
/// role) detects it, builds its index and reports the mode. A store opened BEFORE keeps the
/// baseline: there is no switch under a running process.
#[test]
fn provision_installs_pg_trgm_and_only_a_new_open_uses_it() {
    let Some(s) = Scratch::new("prov") else {
        return;
    };
    let mut before = PostgresStore::open(&s.app).expect("open before");
    seed(&mut before);

    let err = provision_extensions(&s.app, &["pg_trgm"]).expect_err("app role must be refused");
    let msg = err.to_string();
    assert!(msg.contains("superuser or the database owner"), "{msg}");
    assert!(!msg.contains(&s.app), "the URL must not reach the message");
    assert!(
        provision_extensions(&s.admin, &["pgvector"]).is_err(),
        "only listed extensions"
    );

    let done = provision_extensions(&s.admin, &["pg_trgm"]).expect("admin provisions");
    assert_eq!(done.len(), 1);
    assert!(!done[0].already_installed);
    assert_eq!(done[0].schema, "public");
    let again = provision_extensions(&s.admin, &["pg_trgm", "pg_trgm"]).expect("idempotent");
    assert_eq!(again.len(), 1);
    assert!(again[0].already_installed);

    assert_eq!(
        before.text_search_mode(),
        Some("tsvector"),
        "no silent switch"
    );
    assert!(ids(&before, text("submitt")).is_empty());

    let after = PostgresStore::open(&s.app).expect("open after");
    assert_eq!(
        after.search_mode(),
        &SearchMode::TsvectorTrgm {
            schema: "public".into()
        }
    );
    assert_eq!(after.text_search_mode(), Some("tsvector+pg_trgm"));
    assert_eq!(
        s.sql(
            &s.admin,
            "SELECT indexname::text FROM pg_indexes WHERE indexname = 'idx_nodes_name_trgm'"
        ),
        vec!["idx_nodes_name_trgm"]
    );

    // The fuzzy leg: a typo finds the name, and phrase matches still come first.
    assert_eq!(ids(&after, text("submitt")), vec!["x1::b_prompt"]);
    let r = ids(&after, text("settle"));
    assert_eq!(r.first().map(String::as_str), Some("x1::a_payment"));
    // Its LIKE pattern is escaped: `a_b` is not `axb`, `%` is not everything.
    assert_eq!(ids(&after, text("a_b")), vec!["x1::d_a_b"]);
    assert!(ids(&after, text("%")).is_empty());
    // `_` is the literal character: the names that contain one, not every name.
    let mut underscored = ids(&after, text("_"));
    underscored.sort();
    assert_eq!(underscored, vec!["x1::b_prompt", "x1::d_a_b", "x1::e_pct"]);
    // A substring of a name is found by the leg (the baseline matches whole tokens only).
    assert!(ids(&before, text("ettl")).is_empty());
    assert_eq!(ids(&after, text("ettl")), vec!["x1::a_payment"]);
    // Still never the stored JSON.
    assert!(ids(&after, text("payments")).is_empty());
}

/// A text query is answered from the GIN index, not a scan of `nodes`.
#[test]
fn text_search_uses_the_gin_index() {
    let Some(s) = Scratch::new("plan") else {
        return;
    };
    drop(PostgresStore::open(&s.app).expect("open"));
    let plan: Vec<String> = s.rt.block_on(async {
        use sqlx::Connection;
        let mut c = sqlx::PgConnection::connect(&s.admin)
            .await
            .expect("connect");
        sqlx::query("SET enable_seqscan = off")
            .execute(&mut c)
            .await
            .expect("set");
        sqlx::query_scalar(
            "EXPLAIN SELECT symbol FROM nodes n, \
             (SELECT phraseto_tsquery('simple', 'prompt submit') AS q) q \
             WHERE n.search_tsv @@ q.q",
        )
        .fetch_all(&mut c)
        .await
        .expect("explain")
    });
    let plan = plan.join("\n");
    assert!(plan.contains("idx_nodes_search_tsv"), "{plan}");
}
