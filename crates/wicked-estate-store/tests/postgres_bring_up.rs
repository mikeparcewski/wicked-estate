//! `postgres::bring_up`: the one gated-DDL path every Postgres store kind uses, driven with a
//! `SchemaDdl` that is not the graph store's (as the cross-edge overlay will be). Needs a live
//! Postgres (`TEST_POSTGRES_URL`) and skips without one, like `postgres_schema.rs`.

#![cfg(feature = "postgres")]

use wicked_estate_store::PgSchema;
use wicked_estate_store::postgres::{SchemaDdl, bring_up};

fn url() -> Option<String> {
    match std::env::var("TEST_POSTGRES_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            eprintln!("postgres_bring_up: TEST_POSTGRES_URL not set — skipping");
            None
        }
    }
}

/// A run-unique schema, dropped when the test ends (pass or fail).
struct Scratch {
    admin: Admin,
    name: String,
}

impl Scratch {
    fn new(url: &str, tag: &str) -> Self {
        let name = format!("pgsx_{}_{tag}", std::process::id());
        let admin = Admin::new(url);
        admin.exec(&format!("DROP SCHEMA IF EXISTS \"{name}\" CASCADE"));
        Self { admin, name }
    }
    fn schema(&self) -> PgSchema {
        PgSchema::parse(&self.name).unwrap()
    }
    fn count(&self, table: &str) -> i64 {
        self.admin
            .count(&format!("SELECT count(*) FROM \"{}\".{table}", self.name))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.admin.rt.block_on(
            sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.name))
                .execute(&self.admin.pool),
        );
    }
}

/// A SQL client of the test's own on `url` (no schema).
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
        self.rt
            .block_on(sqlx::query_scalar::<_, i64>(sql).fetch_one(&self.pool))
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }
}

const DDL_V1: &str = "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS runs (n INT NOT NULL)";
const DDL_V2: &str = "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS runs (n INT NOT NULL);
CREATE TABLE IF NOT EXISTS added (n INT)";

/// [`DDL_V1`] with a pause, so concurrent first bring-ups overlap inside the DDL.
const DDL_SLOW: &str = "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS runs (n INT NOT NULL);
SELECT pg_sleep(0.3)";

/// The seed is deliberately not idempotent (a real `SchemaDdl`'s must be): each DDL run adds one
/// row to `runs`, so the row count is the number of times the gated path ran.
fn spec(ddl: &'static str) -> SchemaDdl {
    SchemaDdl {
        ddl,
        seed: vec!["INSERT INTO runs (n) VALUES (1)".into()],
    }
}

/// A new schema is created and brought up once; a later bring-up of the same DDL runs nothing;
/// changed DDL runs once more and records its own version.
#[test]
fn bring_up_runs_a_kinds_ddl_once_per_version() {
    let Some(url) = url() else { return };
    let s = Scratch::new(&url, "once");
    bring_up(&url, &s.schema(), &spec(DDL_V1)).expect("first bring-up");
    assert_eq!(s.count("runs"), 1, "the DDL and seed ran");
    bring_up(&url, &s.schema(), &spec(DDL_V1)).expect("second bring-up");
    assert_eq!(s.count("runs"), 1, "current DDL: nothing ran");
    bring_up(&url, &s.schema(), &spec(DDL_V2)).expect("upgrade");
    assert_eq!(s.count("runs"), 2, "changed DDL ran once more");
    assert_eq!(s.count("added"), 0, "the new table exists");
    bring_up(&url, &s.schema(), &spec(DDL_V2)).expect("second bring-up of the new DDL");
    assert_eq!(
        s.count("runs"),
        2,
        "the upgrade recorded its version: nothing ran"
    );
    assert_eq!(
        s.admin.count(&format!(
            "SELECT count(*) FROM \"{}\".meta WHERE k = 'schema_ddl_sha1'",
            s.name
        )),
        1
    );
}

/// Simultaneous first bring-ups of one new schema all succeed and run the DDL once (the
/// per-schema advisory lock, re-checked inside).
#[test]
fn concurrent_first_bring_ups_run_the_ddl_once() {
    const N: usize = 6;
    let Some(url) = url() else { return };
    let s = Scratch::new(&url, "race");
    let schema = s.schema();
    let gate = std::sync::Barrier::new(N);
    std::thread::scope(|sc| {
        for _ in 0..N {
            let (url, schema, gate) = (&url, &schema, &gate);
            sc.spawn(move || {
                gate.wait();
                bring_up(url, schema, &spec(DDL_SLOW)).expect("every concurrent bring-up succeeds");
            });
        }
    });
    assert_eq!(s.count("runs"), 1, "the DDL ran once");
}

/// A login role a test made, dropped with what it owns when the test ends (pass or fail).
struct Role {
    admin: Admin,
    name: String,
}

impl Drop for Role {
    fn drop(&mut self) {
        for sql in [
            format!("DROP OWNED BY {}", self.name),
            format!("DROP ROLE {}", self.name),
        ] {
            let _ = self
                .admin
                .rt
                .block_on(sqlx::query(&sql).execute(&self.admin.pool));
        }
    }
}

/// A role that may use the schema but not read its `meta` fails on the fast path's version read
/// with the error that names the grants, as a failure inside the lock does.
#[test]
fn a_role_that_cannot_read_meta_gets_the_grants_error() {
    let Some(url) = url() else { return };
    let s = Scratch::new(&url, "grants");
    bring_up(&url, &s.schema(), &spec(DDL_V1)).expect("the admin brings it up");
    let role = Role {
        admin: Admin::new(&url),
        name: format!("pgsx_ro_{}", std::process::id()),
    };
    // Made up per run; the role is dropped at the end.
    let password = format!("pgsx-ro-{}-not-a-secret", std::process::id()); // ggignore: made-up test value
    role.admin.exec(&format!(
        "CREATE ROLE {} LOGIN PASSWORD '{password}'",
        role.name
    ));
    role.admin.exec(&format!(
        "GRANT USAGE ON SCHEMA \"{}\" TO {}",
        s.name, role.name
    ));
    let sep = if url.contains('?') { '&' } else { '?' };
    let app = format!("{url}{sep}user={}&password={password}", role.name);
    let err = bring_up(&app, &s.schema(), &spec(DDL_V1))
        .expect_err("a role that cannot read meta was let through")
        .to_string();
    assert!(err.contains("needs these grants"), "{err}");
    assert!(!err.contains(&password), "no password in the error");
}
