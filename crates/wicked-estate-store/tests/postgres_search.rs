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
use wicked_estate_store::postgres::{SearchMode, provision_extensions};
use wicked_estate_store::{PgSchema, PostgresStore};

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

/// The store's schema in every scratch database.
const STORE_SCHEMA: &str = "estate_x1";

/// A fresh database (and an app role that owns nothing and may not install extensions), dropped
/// with the value. The app role may create schemas there; its store lives in [`STORE_SCHEMA`].
struct Scratch {
    rt: tokio::runtime::Runtime,
    admin_root: String,
    /// Superuser URL of the scratch database.
    admin: String,
    /// Non-superuser app-role URL of the scratch database.
    app: String,
    db: String,
    role: String,
    /// The app role's password, for leak checks.
    password: String,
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
        exec(&admin, format!("GRANT CREATE ON DATABASE {db} TO {role}"));
        let app = with_login(&admin, &role, &password);
        Some(Self {
            rt,
            admin_root: root,
            admin,
            app,
            db,
            role,
            password,
        })
    }

    fn schema(&self) -> PgSchema {
        PgSchema::parse(STORE_SCHEMA).expect("schema name")
    }

    /// A writable open of the scratch store as the app role.
    fn open(&self) -> wicked_estate_core::Result<PostgresStore> {
        PostgresStore::open(&self.app, &self.schema())
    }

    /// One statement on a fresh connection to `url`, with the store's schema first on its path.
    fn sql(&self, url: &str, sql: &str) -> Vec<String> {
        self.rt.block_on(async {
            use sqlx::Connection;
            let mut c = sqlx::PgConnection::connect(url).await.expect("connect");
            sqlx::query(&format!("SET search_path TO {STORE_SCHEMA}, public"))
                .execute(&mut c)
                .await
                .expect("search_path");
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
    let mut store = s.open().expect("open");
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
    let mut store = s.open().expect("open");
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
    let mut store = s.open().expect("open");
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

    // `language` and `scope_prefix` cut before the limit too; a scope prefix ends at a segment
    // boundary (`org:acme` is not `org:acme2`), as `Scope::path_in_prefix`.
    let mut scoped = Vec::new();
    for (id, scope, lang) in [
        ("x1::s1", "org:acme", "rust"),
        ("x1::s2", "org:acme/unit:pay", "rust"),
        ("x1::s3", "org:acme2", "rust"),
        ("x1::s4", "org:acme/unit:pay", "python"),
    ] {
        let mut n = node(id, NodeKind::Function, "gadget", "src/g.rs", None);
        n.scope = wicked_estate_core::Scope::parse(scope);
        n.language = Language::new(lang);
        scoped.push(n);
    }
    store.upsert_nodes(&scoped).expect("upsert scoped");
    let q = |prefix: &str, lang: Option<&str>, limit: Option<usize>| SymbolQuery {
        text: Some("gadget".into()),
        scope_prefix: Some(prefix.into()),
        language: lang.map(Language::new),
        limit,
        ..Default::default()
    };
    assert_eq!(
        ids(&store, q("org:acme", None, None)),
        vec!["x1::s1", "x1::s2", "x1::s4"]
    );
    assert_eq!(
        ids(&store, q("org:acme/unit:pay", Some("python"), Some(1))),
        vec!["x1::s4"]
    );
    assert_eq!(ids(&store, q("org:acme2", None, Some(5))), vec!["x1::s3"]);
    assert!(ids(&store, q("org:acme/", None, None)).is_empty());
    assert!(ids(&store, q("org:acm", None, None)).is_empty());
}

/// No node payload can fail a write through the generated column: a field past the cap, a
/// multi-byte doc far past the 1 MB tsvector limit, and a NUL (stored JSON `\u0000`, which
/// jsonb refuses) in a searched field and in one that is not. A phrase at the end of a long
/// signature's neighbour keeps its positions (tsvector has 16383).
#[test]
fn no_payload_fails_a_write_and_long_fields_keep_phrases() {
    let Some(s) = Scratch::new("big") else {
        return;
    };
    let mut store = s.open().expect("open");
    let mut long_sig = node(
        "x1::long_sig",
        NodeKind::Function,
        "n",
        "src/a.rs",
        Some("parse config"),
    );
    long_sig.signature = Some("x ".repeat(16382) + "y");
    let huge_doc: String = (0..120_000).map(|i| format!("wörd{i} ")).collect();
    let huge = node(
        "x1::huge",
        NodeKind::Function,
        "huge",
        "src/a.rs",
        Some(&huge_doc),
    );
    // A raw NUL in a bound column (name, file) is refused by Postgres text before and after this
    // change; in the JSON-only fields it arrives as the escape `\u0000`.
    let mut nul = node(
        "x1::nul",
        NodeKind::Function,
        "nul",
        "src/a.rs",
        Some("alpha \0 beta"),
    );
    nul.metadata
        .insert("note".into(), serde_json::json!("x\0y"));
    store
        .upsert_nodes(&[long_sig, huge, nul])
        .expect("every payload writes");
    assert_eq!(ids(&store, text("parse config")), vec!["x1::long_sig"]);
    assert_eq!(ids(&store, text("wörd0")), vec!["x1::huge"]);
    assert_eq!(ids(&store, text("alpha")), vec!["x1::nul"]);
    assert_eq!(
        store
            .get_node(&SymbolId("x1::nul".into()))
            .expect("get")
            .and_then(|n| n.doc),
        Some("alpha \0 beta".to_string()),
        "the stored node is unchanged"
    );
}

/// D-5 baseline: no extension installed, so the store runs `tsvector` and says so.
#[test]
fn baseline_is_tsvector_with_no_extension() {
    let Some(s) = Scratch::new("base") else {
        return;
    };
    let store = s.open().expect("open");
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
    let mut before = s.open().expect("open before");
    seed(&mut before);

    // pg_trgm is trusted (Postgres 13+): a role with CREATE on the database may install it. The
    // store, once created, needs no CREATE there (its DDL is recorded as current), so this app
    // role keeps only what it needs to run.
    s.sql(
        &s.admin,
        &format!("REVOKE CREATE ON DATABASE {} FROM {}", s.db, s.role),
    );
    let err = provision_extensions(&s.app, &["pg_trgm"]).expect_err("app role must be refused");
    let msg = err.to_string();
    assert!(
        msg.contains("as a role with CREATE on this database"),
        "{msg}"
    );
    assert!(
        !msg.contains(&s.password),
        "the password must not reach the message"
    );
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

    let after = s.open().expect("open after");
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
    // Still never the stored JSON, and an empty query is not a `%%` match-all.
    assert!(ids(&after, text("payments")).is_empty());
    assert!(ids(&after, text("")).is_empty());

    // Order: every phrase match first (by rank), then the fuzzy-only rows by similarity alone,
    // whatever their symbols. `x1::0_settler` sorts first by symbol but is only fuzzy. For
    // `load config`, `x1::1_cross` holds the phrase across name and signature (a rank score,
    // not a match) and must not jump the more similar `x1::2_close`.
    let settler = node(
        "x1::0_settler",
        NodeKind::Function,
        "settler",
        "src/a.rs",
        None,
    );
    let mut cross = node(
        "x1::1_cross",
        NodeKind::Function,
        "configure_load",
        "src/a.rs",
        None,
    );
    cross.signature = Some("config".into());
    let close = node(
        "x1::2_close",
        NodeKind::Function,
        "load_configg",
        "src/a.rs",
        None,
    );
    let phrase = node(
        "x1::9_phrase",
        NodeKind::Function,
        "reader",
        "src/a.rs",
        Some("load config now"),
    );
    let mut after = after;
    after
        .upsert_nodes(&[settler, cross, close, phrase])
        .expect("competitors");
    assert_eq!(
        ids(&after, text("settle")),
        vec!["x1::a_payment", "x1::0_settler"]
    );
    let r = ids(&after, text("load config"));
    assert_eq!(r.first().map(String::as_str), Some("x1::9_phrase"), "{r:?}");
    let sims: Vec<f64> = r[1..]
        .iter()
        .map(|id| {
            s.sql(
                &s.admin,
                &format!(
                    "SELECT word_similarity('load config', name)::text FROM nodes \
                     WHERE symbol = '{id}'"
                ),
            )[0]
            .parse()
            .expect("similarity")
        })
        .collect();
    assert!(
        sims.windows(2).all(|w| w[0] >= w[1]),
        "fuzzy rows by similarity: {r:?} {sims:?}"
    );
    assert!(r.contains(&"x1::2_close".to_string()), "{r:?}");
}

/// pg_trgm in a schema of its own (a quoted, mixed-case name): without USAGE on it the open fails
/// loud, naming the fix; with USAGE the store runs the fuzzy leg through that schema.
#[test]
fn pg_trgm_in_its_own_schema_needs_usage_and_is_quoted() {
    let Some(s) = Scratch::new("schema") else {
        return;
    };
    drop(s.open().expect("baseline open creates the tables"));
    for stmt in [
        "CREATE SCHEMA \"Trgm Ext\"",
        "CREATE EXTENSION pg_trgm SCHEMA \"Trgm Ext\"",
    ] {
        s.sql(&s.admin, stmt);
    }
    let err = s
        .open()
        .err()
        .expect("no USAGE: the open must fail")
        .to_string();
    assert!(
        err.contains("may not use") && err.contains("USAGE"),
        "{err}"
    );
    assert!(!err.contains(&s.password), "{err}");
    s.sql(
        &s.admin,
        &format!("GRANT USAGE ON SCHEMA \"Trgm Ext\" TO {}", s.role),
    );
    let mut store = s.open().expect("open with USAGE");
    assert_eq!(
        store.search_mode(),
        &SearchMode::TsvectorTrgm {
            schema: "Trgm Ext".into()
        }
    );
    seed(&mut store);
    assert_eq!(ids(&store, text("submitt")), vec!["x1::b_prompt"]);
}

/// A read-only open only detects (D-5): with pg_trgm installed and no fuzzy name index yet, it
/// runs, and reports, the baseline and builds nothing. Once a writable open has built the index,
/// a read-only open runs the fuzzy leg.
#[test]
fn readonly_open_detects_pg_trgm_and_never_builds_its_index() {
    let Some(s) = Scratch::new("ro") else {
        return;
    };
    let mut store = s.open().expect("create");
    seed(&mut store);
    drop(store);
    provision_extensions(&s.admin, &["pg_trgm"]).expect("provision");
    let trgm_index =
        "SELECT indexname::text FROM pg_indexes WHERE indexname = 'idx_nodes_name_trgm'";
    let ro = PostgresStore::open_readonly(&s.app, &s.schema()).expect("read-only open");
    assert_eq!(ro.search_mode(), &SearchMode::Tsvector);
    assert!(ids(&ro, text("submitt")).is_empty());
    assert!(s.sql(&s.admin, trgm_index).is_empty(), "read-only built it");
    drop(s.open().expect("a writable open builds the index"));
    let ro = PostgresStore::open_readonly(&s.app, &s.schema()).expect("read-only open");
    assert_eq!(
        ro.search_mode(),
        &SearchMode::TsvectorTrgm {
            schema: "public".into()
        }
    );
    assert_eq!(ids(&ro, text("submitt")), vec!["x1::b_prompt"]);
}

/// The `schema_ddl_sha1` that main 524f04d (#731) records: the SHA-1 of its `SCHEMA`, which is this
/// build's list without the two X1 statements (the search column and its GIN index).
const MAIN_524F04D_DDL: &str = "41abaf02ae7edc5cb658e99919976dc003eab966";

/// R-B r2 (W12): a read-only open runs no DDL, so it refuses a store that is not at this build's
/// DDL, naming the fix, instead of opening one whose text queries fail on a missing `search_tsv2`.
/// One writable open brings the store up; it then opens read-only and searches.
#[test]
fn readonly_open_refuses_a_store_older_than_this_build() {
    let Some(s) = Scratch::new("rostale") else {
        return;
    };
    let mut store = s.open().expect("create");
    seed(&mut store);
    drop(store);
    // The store as main 524f04d leaves it. Dropping the column drops its GIN index too.
    s.sql(&s.admin, "ALTER TABLE nodes DROP COLUMN search_tsv2");
    s.sql(
        &s.admin,
        &format!("UPDATE meta SET v = '{MAIN_524F04D_DDL}' WHERE k = 'schema_ddl_sha1'"),
    );
    let refusal = |what: &str| match PostgresStore::open_readonly(&s.app, &s.schema()) {
        Ok(ro) => panic!(
            "{what}: the read-only open must refuse; it opened, and a text query returned {:?}",
            ro.find_symbols(&text("settle")).map(|hits| hits.len())
        ),
        Err(e) => e.to_string(),
    };
    let err = refusal("older store");
    assert!(
        err.contains(STORE_SCHEMA) && err.contains("writable open"),
        "{err}"
    );
    assert!(!err.contains(&s.password), "{err}");
    // A store with no recorded DDL version (written before #731) is refused the same way.
    s.sql(&s.admin, "DELETE FROM meta WHERE k = 'schema_ddl_sha1'");
    let err = refusal("no recorded version");
    assert!(err.contains("writable open"), "{err}");

    drop(s.open().expect("a writable open brings the store up"));
    let ro = PostgresStore::open_readonly(&s.app, &s.schema()).expect("a current store opens");
    assert_eq!(ids(&ro, text("settle")), vec!["x1::a_payment"]);
}

/// The search column as #730 added it and every build up to #745 kept it (`SCHEMA` in
/// src/postgres.rs at 845eef6, lines 960-965): the name read only to its 10922nd character.
const SEARCH_TSV_BEFORE_745: [&str; 2] = [
    r#"ALTER TABLE nodes ADD COLUMN IF NOT EXISTS search_tsv tsvector GENERATED ALWAYS AS (
  setweight(to_tsvector('simple'::regconfig, regexp_replace(left(name, 10922), '[\x01-\x2f\x3a-\x40\x5b-\x60\x7b-\x7f]+', ' ', 'g')), 'A')
  || setweight(to_tsvector('simple'::regconfig, regexp_replace(left(COALESCE(replace(data, '\u0000', '�')::jsonb->>'signature', ''), 10922), '[\x01-\x2f\x3a-\x40\x5b-\x60\x7b-\x7f]+', ' ', 'g')), 'B')
  || setweight(to_tsvector('simple'::regconfig, regexp_replace(left(COALESCE(replace(data, '\u0000', '�')::jsonb->>'doc', ''), 10922), '[\x01-\x2f\x3a-\x40\x5b-\x60\x7b-\x7f]+', ' ', 'g')), 'C')
) STORED"#,
    "CREATE INDEX IF NOT EXISTS idx_nodes_search_tsv ON nodes USING GIN (search_tsv)",
];

/// #745: a store written before the fix, holding a name whose last word is past character 10922,
/// is upgraded by one writable open: the old search column and its index are gone, and the last
/// word is found.
#[test]
fn an_upgrade_indexes_a_long_name_to_its_end() {
    let Some(s) = Scratch::new("tsvup") else {
        return;
    };
    let words: String = (0..2_000).map(|i| format!("w{i:05} ")).collect();
    let name = format!("headwordzq {words}tailwordzq");
    assert!(name.chars().count() > 10_922);
    let mut store = s.open().expect("create");
    store
        .upsert_nodes(&[node(
            "x1::long",
            NodeKind::Function,
            &name,
            "src/a.rs",
            None,
        )])
        .expect("write");
    drop(store);
    // The store as the build before #745 left it.
    s.sql(&s.admin, "ALTER TABLE nodes DROP COLUMN search_tsv2");
    for stmt in SEARCH_TSV_BEFORE_745 {
        s.sql(&s.admin, stmt);
    }
    s.sql(
        &s.admin,
        "UPDATE meta SET v = 'before-745' WHERE k = 'schema_ddl_sha1'",
    );
    let hits = |word: &str| {
        s.sql(
            &s.admin,
            &format!("SELECT count(*)::text FROM nodes WHERE search_tsv @@ '{word}'::tsquery"),
        )
    };
    assert_eq!(
        hits("headwordzq"),
        vec!["1"],
        "the old column reads the head"
    );
    assert_eq!(
        hits("tailwordzq"),
        vec!["0"],
        "the old column misses the tail"
    );

    let store = s.open().expect("a writable open upgrades the store");
    assert_eq!(ids(&store, text("tailwordzq")), vec!["x1::long"]);
    assert_eq!(ids(&store, text("headwordzq")), vec!["x1::long"]);
    let left = |sql: &str| {
        s.sql(
            &s.admin,
            &format!("{sql} AND schemaname = '{STORE_SCHEMA}'"),
        )
    };
    assert_eq!(
        left("SELECT indexname::text FROM pg_indexes WHERE indexname LIKE 'idx_nodes_search%'"),
        vec!["idx_nodes_search_tsv2"]
    );
    assert_eq!(
        s.sql(
            &s.admin,
            &format!(
                "SELECT column_name::text FROM information_schema.columns WHERE table_schema = \
                 '{STORE_SCHEMA}' AND table_name = 'nodes' AND column_name LIKE 'search%'"
            ),
        ),
        vec!["search_tsv2"]
    );
}

/// R-B r1 (W12): concurrent opens that each find DDL to run all succeed, and the store answers
/// text queries afterwards. The search DDL (the generated column, its GIN index and, with pg_trgm
/// installed, the trigram index) runs once, under the store's DDL lock; `CREATE ... IF NOT
/// EXISTS` alone races. `pre_x1` turns the store back into one written before the search column
/// existed; `with_trgm` installs pg_trgm before the opens.
fn concurrent_upgrade_opens(tag: &str, pre_x1: bool, with_trgm: bool) {
    let Some(s) = Scratch::new(tag) else {
        return;
    };
    {
        let mut store = s.open().expect("first open");
        let nodes: Vec<Node> = (0..2_000)
            .map(|i| {
                node(
                    &format!("x1::up{i:05}"),
                    NodeKind::Function,
                    &format!("upgrade_target_{i}"),
                    "src/up.rs",
                    Some("an old row"),
                )
            })
            .collect();
        store.begin_batch().expect("batch");
        store.upsert_nodes(&nodes).expect("rows");
        store.commit_batch().expect("commit");
    }
    if pre_x1 {
        // The store as the build before X1 left it: no search column, no search indexes.
        s.sql(&s.admin, "ALTER TABLE nodes DROP COLUMN search_tsv2");
        s.sql(
            &s.admin,
            "UPDATE meta SET v = 'pre-x1' WHERE k = 'schema_ddl_sha1'",
        );
    }
    if with_trgm {
        provision_extensions(&s.admin, &["pg_trgm"]).expect("provision");
    }
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let (url, schema, barrier) = (s.app.clone(), s.schema(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                PostgresStore::open(&url, &schema)
                    .map(drop)
                    .map_err(|e| e.to_string())
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("open thread"))
        .collect();
    let failed: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert!(
        failed.is_empty(),
        "concurrent upgrade opens failed: {failed:?}"
    );
    let store = s.open().expect("open after");
    // The exact name ranks first; with pg_trgm the fuzzy leg also returns near names after it.
    let hits = ids(&store, text("upgrade_target_17"));
    assert_eq!(
        hits.first().map(|h| h.as_str()),
        Some("x1::up00017"),
        "{hits:?}"
    );
    if !with_trgm {
        assert_eq!(hits, vec!["x1::up00017"]);
    }
    if with_trgm {
        assert_eq!(store.text_search_mode(), Some("tsvector+pg_trgm"));
        assert_eq!(
            s.sql(
                &s.admin,
                "SELECT indexname::text FROM pg_indexes WHERE indexname = 'idx_nodes_name_trgm'"
            ),
            vec!["idx_nodes_name_trgm"]
        );
    }
}

#[test]
fn concurrent_upgrade_opens_all_succeed() {
    concurrent_upgrade_opens("race", true, false);
}

#[test]
fn concurrent_upgrade_opens_with_pg_trgm_all_succeed() {
    concurrent_upgrade_opens("racet", true, true);
}

#[test]
fn concurrent_opens_after_provision_build_the_trgm_index_once() {
    concurrent_upgrade_opens("raceprov", false, true);
}
