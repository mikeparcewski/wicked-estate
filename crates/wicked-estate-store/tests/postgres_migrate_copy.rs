//! `PostgresStore::insert_new_nodes`, the node copy of `wicked-estate migrate` (#750): one set of
//! statements per chunk of nodes, insert only.
//!
//! - It leaves the store as `upsert_nodes` would for symbols the store never held: the same
//!   `nodes`, `node_files` and `symbol_gen` rows, so a later write from another file picks the
//!   preferred contribution, and a later delete and re-write bumps the epoch, the same way.
//! - A node, a contribution or a `had_node` marker written since the copy was planned fails the
//!   call and replaces nothing.
//! - The statements it runs grow with the chunks, not the nodes, so the writer lock a migrate
//!   holds no longer scales with one round trip per node.
//!
//! Needs a live Postgres (`TEST_POSTGRES_URL`) and skips without one, like `postgres_schema.rs`.

#![cfg(feature = "postgres")]

use wicked_estate_core::node::DECLARATION_METADATA_KEY;
use wicked_estate_core::{
    GraphRead, GraphWrite, Language, Location, Node, NodeKind, Scope, Span, SymbolId,
};
use wicked_estate_store::postgres::MIGRATE_CHUNK;
use wicked_estate_store::{PgSchema, PostgresStore};

fn url() -> Option<String> {
    match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            eprintln!("postgres_migrate_copy: TEST_POSTGRES_URL not set — skipping");
            None
        }
    }
}

/// A per-process schema name, so a leftover from another run is never reused.
fn schema_name(tag: &str) -> String {
    format!("pgmc_{}_{tag}", std::process::id())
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

    fn text(&self, sql: &str) -> String {
        self.rt
            .block_on(sqlx::query_scalar::<_, Option<String>>(sql).fetch_one(&self.pool))
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .unwrap_or_default()
    }

    fn drop_schema(&self, schema: &str) {
        self.exec(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"));
    }

    /// Every row of the three tables a node write touches, in byte order, as one string.
    fn node_rows(&self, schema: &str) -> [String; 3] {
        [
            format!(
                "SELECT string_agg(concat_ws('|', symbol, name, kind, language, file, md5(data), \
                 scope), E'\\n' ORDER BY symbol COLLATE \"C\") FROM \"{schema}\".nodes"
            ),
            format!(
                "SELECT string_agg(concat_ws('|', symbol, file, is_def, md5(data)), E'\\n' \
                 ORDER BY symbol COLLATE \"C\", file COLLATE \"C\") FROM \"{schema}\".node_files"
            ),
            format!(
                "SELECT string_agg(concat_ws('|', symbol, gen, had_node), E'\\n' \
                 ORDER BY symbol COLLATE \"C\") FROM \"{schema}\".symbol_gen"
            ),
        ]
        .map(|q| self.text(&q))
    }
}

fn open(url: &str, schema: &str) -> PostgresStore {
    PostgresStore::open(url, &PgSchema::parse(schema).expect("schema name")).expect("open")
}

fn node(i: usize, file: &str) -> Node {
    let kind = match i % 3 {
        0 => NodeKind::Function,
        1 => NodeKind::Other("kconcept".into()),
        _ => NodeKind::Other("kchunk".into()),
    };
    let mut n = Node::new(
        SymbolId(format!("mc:{i:05}")),
        kind,
        format!("n{i}"),
        Language::new("text"),
        Location::new(file, Span::ZERO),
    );
    if i % 4 == 0 {
        n.metadata
            .insert(DECLARATION_METADATA_KEY.into(), serde_json::json!(true));
    }
    if i % 5 == 0 {
        n.scope = Scope::parse("org:acme/unit:pay");
    }
    n
}

fn sorted(s: &PostgresStore) -> Vec<String> {
    let mut v: Vec<String> = s
        .all_nodes()
        .unwrap()
        .iter()
        .map(|n| serde_json::to_string(n).unwrap())
        .collect();
    v.sort();
    v
}

#[test]
fn insert_new_nodes_leaves_the_store_as_upsert_nodes_would() {
    let Some(url) = url() else { return };
    let admin = Admin::new(&url);
    let (a, b) = (schema_name("upsert"), schema_name("insert"));
    for s in [&a, &b] {
        admin.drop_schema(s);
    }
    // Two chunks and a bit, every kind of node: declarations, scopes, several files.
    let nodes: Vec<Node> = (0..MIGRATE_CHUNK + 7)
        .map(|i| node(i, &format!("f{}.md", i % 3)))
        .collect();
    let solo = node(MIGRATE_CHUNK + 100, "solo.md");
    let mut all = nodes.clone();
    all.push(solo.clone());
    let mut by_upsert = open(&url, &a);
    by_upsert.begin_batch().unwrap();
    by_upsert.upsert_nodes(&all).unwrap();
    by_upsert.commit_batch().unwrap();
    let mut by_insert = open(&url, &b);
    by_insert.begin_batch().unwrap();
    by_insert.insert_new_nodes(&all).unwrap();
    by_insert.commit_batch().unwrap();
    assert_eq!(admin.node_rows(&a), admin.node_rows(&b));
    assert_eq!(sorted(&by_upsert), sorted(&by_insert));

    // Later writes from another file: the preferred contribution is chosen the same way.
    let declared = nodes[0].clone(); // i 0: a declaration in f0.md
    let defined = nodes[1].clone(); // i 1: a definition in f1.md
    let mut def_elsewhere = declared.clone();
    def_elsewhere.metadata.remove(DECLARATION_METADATA_KEY);
    def_elsewhere.location = Location::new("g.md", Span::ZERO);
    def_elsewhere.name = "defined in g".into();
    let mut decl_elsewhere = defined.clone();
    decl_elsewhere
        .metadata
        .insert(DECLARATION_METADATA_KEY.into(), serde_json::json!(true));
    decl_elsewhere.location = Location::new("g.md", Span::ZERO);
    for s in [&mut by_upsert, &mut by_insert] {
        s.upsert_nodes(&[def_elsewhere.clone(), decl_elsewhere.clone()])
            .unwrap();
        let d = s.get_node(&declared.symbol).unwrap().unwrap();
        assert_eq!(d.location.file, "g.md", "the definition wins");
        let k = s.get_node(&defined.symbol).unwrap().unwrap();
        assert_eq!(k.location.file, "f1.md", "the definition stays preferred");
    }
    assert_eq!(admin.node_rows(&a), admin.node_rows(&b));
    // Removing that file re-homes the survivor; removing a node's only file deletes it, and
    // writing it again bumps its epoch, on both.
    for s in [&mut by_upsert, &mut by_insert] {
        s.remove_file("g.md").unwrap();
        let d = s.get_node(&declared.symbol).unwrap().unwrap();
        assert_eq!(d.location.file, "f0.md");
        s.remove_file("solo.md").unwrap();
        assert!(s.get_node(&solo.symbol).unwrap().is_none());
        s.upsert_nodes(std::slice::from_ref(&solo)).unwrap();
        assert_eq!(s.symbol_epoch(&solo.symbol).unwrap(), Some(1));
    }
    assert_eq!(admin.node_rows(&a), admin.node_rows(&b));
    for s in [&a, &b] {
        admin.drop_schema(s);
    }
}

#[test]
fn insert_new_nodes_never_replaces_a_node_written_since_the_plan() {
    let Some(url) = url() else { return };
    let admin = Admin::new(&url);
    let s = schema_name("held");
    admin.drop_schema(&s);
    let mut team = open(&url, &s);
    let mut copy = open(&url, &s);
    let fresh = node(1, "a.md");
    let mut theirs = node(2, "a.md");
    theirs.name = "the team's".into();
    let mut ours = theirs.clone();
    ours.name = "the copy's".into();
    let gone = node(3, "gone.md");
    team.upsert_nodes(std::slice::from_ref(&gone)).unwrap();
    team.remove_file("gone.md").unwrap();

    // The copy is planned with the writer lock held; a knowledge write takes no such lock and
    // lands meanwhile.
    copy.begin_serialized_write("knowledge").unwrap();
    team.upsert_nodes(std::slice::from_ref(&theirs)).unwrap();
    let err = copy
        .insert_new_nodes(&[fresh.clone(), ours.clone()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("nothing was written"), "{err}");
    copy.rollback_batch().unwrap();
    let kept = team.get_node(&theirs.symbol).unwrap().unwrap();
    assert_eq!(kept.name, "the team's", "the team's node is not replaced");
    assert!(team.get_node(&fresh.symbol).unwrap().is_none());
    assert!(
        team.symbol_gens(std::slice::from_ref(&fresh.symbol))
            .unwrap()
            .is_empty(),
        "no marker is left behind"
    );

    // An id the store held and deleted is not revived; one listed twice is refused.
    copy.begin_serialized_write("knowledge").unwrap();
    let err = copy
        .insert_new_nodes(std::slice::from_ref(&gone))
        .unwrap_err()
        .to_string();
    assert!(err.contains("nothing was written"), "{err}");
    copy.rollback_batch().unwrap();
    assert!(team.get_node(&gone.symbol).unwrap().is_none());
    copy.begin_serialized_write("knowledge").unwrap();
    let err = copy
        .insert_new_nodes(&[fresh.clone(), fresh.clone()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("listed twice"), "{err}");
    copy.rollback_batch().unwrap();
    admin.drop_schema(&s);
}

/// The bound: the INSERT statements on each table a node write touches number one per chunk,
/// counted by statement triggers, where `upsert_nodes` makes one per node. Both are timed under
/// the writer lock for the record.
#[test]
fn insert_new_nodes_runs_statements_per_chunk_not_per_node() {
    let Some(url) = url() else { return };
    let admin = Admin::new(&url);
    let (s, base) = (schema_name("bound"), schema_name("perrow"));
    let probe = format!("{s}_probe");
    for x in [&s, &base, &probe] {
        admin.drop_schema(x);
    }
    let n = 4 * MIGRATE_CHUNK;
    let nodes: Vec<Node> = (0..n).map(|i| node(i, &format!("f{}.md", i % 7))).collect();

    let mut copy = open(&url, &s);
    admin.exec(&format!("CREATE SCHEMA \"{probe}\""));
    admin.exec(&format!(
        "CREATE TABLE \"{probe}\".stmts(tbl text PRIMARY KEY, n bigint NOT NULL)"
    ));
    admin.exec(&format!(
        "CREATE FUNCTION \"{probe}\".count_stmt() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO \"{probe}\".stmts VALUES (TG_TABLE_NAME, 1) ON CONFLICT (tbl) \
         DO UPDATE SET n = \"{probe}\".stmts.n + 1; RETURN NULL; END $$"
    ));
    for t in ["nodes", "node_files", "symbol_gen"] {
        admin.exec(&format!(
            "CREATE TRIGGER count_{t} AFTER INSERT ON \"{s}\".{t} FOR EACH STATEMENT \
             EXECUTE FUNCTION \"{probe}\".count_stmt()"
        ));
    }
    copy.begin_serialized_write("knowledge").unwrap();
    let t0 = std::time::Instant::now();
    copy.insert_new_nodes(&nodes).unwrap();
    let batched = t0.elapsed();
    copy.commit_batch().unwrap();
    let chunks = n.div_ceil(MIGRATE_CHUNK);
    for t in ["nodes", "node_files", "symbol_gen"] {
        let got = admin.text(&format!(
            "SELECT n::text FROM \"{probe}\".stmts WHERE tbl = '{t}'"
        ));
        assert_eq!(
            got,
            chunks.to_string(),
            "INSERT statements on {t} for {n} nodes"
        );
    }
    assert_eq!(copy.all_nodes().unwrap().len(), n);

    let mut per_row = open(&url, &base);
    per_row.begin_serialized_write("knowledge").unwrap();
    let t0 = std::time::Instant::now();
    per_row.upsert_nodes(&nodes).unwrap();
    let upserted = t0.elapsed();
    per_row.commit_batch().unwrap();
    eprintln!(
        "postgres_migrate_copy: {n} nodes under the writer lock: insert_new_nodes {batched:?} \
         ({chunks} chunks), upsert_nodes {upserted:?}"
    );
    for x in [&s, &base, &probe] {
        admin.drop_schema(x);
    }
}
