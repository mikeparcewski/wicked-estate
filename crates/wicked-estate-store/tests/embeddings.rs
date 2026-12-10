//! C2 (Postgres team mode): embeddings through the `DomainStore` seam the memory and knowledge
//! engines hold. The same suites run on SQLite and on a live Postgres, and a parity test feeds
//! both the same rows and requires the same answer, bit for bit.
//!
//! The Postgres half skips when `TEST_POSTGRES_URL` is unset (the repo convention). Every
//! Postgres test runs in a schema of its own, dropped at the end: `nearest` scans the whole
//! `embeddings` table of its schema, so a shared schema would mix in other runs' vectors.

use wicked_estate_core::{
    Edge, EdgeKind, Language, Location, Node, NodeKind, ResolutionTier, Span, SymbolId,
};
use wicked_estate_store::{DomainStore, SqliteStore};

fn sym(name: &str) -> SymbolId {
    SymbolId(format!("emb::{name}"))
}

fn node(name: &str, file: &str, kind: NodeKind) -> Node {
    Node::new(
        sym(name),
        kind,
        name,
        Language::new("rust"),
        Location::new(file, Span::ZERO),
    )
}

/// The `i`-th unit vector of `dim` dimensions.
fn unit(dim: usize, i: usize) -> Vec<f32> {
    let mut v = vec![0.0_f32; dim];
    v[i] = 1.0;
    v
}

fn ids(hits: &[(SymbolId, f32)]) -> Vec<SymbolId> {
    hits.iter().map(|(id, _)| id.clone()).collect()
}

/// Set, nearest (order, scores, ties, k), replace, a dimension mismatch, and the empty cases.
fn nearest_suite(s: &mut dyn DomainStore) {
    assert!(
        s.set_embedding(&sym("empty"), &[]).is_err(),
        "an empty vector is refused"
    );
    s.set_embedding(&sym("a"), &unit(4, 0)).unwrap();
    s.set_embedding(&sym("b"), &unit(4, 1)).unwrap();
    s.set_embedding(&sym("c"), &unit(4, 2)).unwrap();

    let hits = s.nearest(&unit(4, 0), 3).unwrap();
    assert_eq!(ids(&hits), vec![sym("a"), sym("b"), sym("c")], "{hits:?}");
    assert_eq!(hits[0].1, 1.0);
    assert_eq!(
        (hits[1].1, hits[2].1),
        (0.0, 0.0),
        "orthogonal: ties by symbol"
    );
    assert_eq!(s.nearest(&unit(4, 0), 1).unwrap().len(), 1, "k truncates");

    // Replace: `a` now points where `c` does; the tie with `c` breaks by symbol.
    s.set_embedding(&sym("a"), &unit(4, 2)).unwrap();
    let hits = s.nearest(&unit(4, 2), 2).unwrap();
    assert_eq!(ids(&hits), vec![sym("a"), sym("c")], "{hits:?}");
    assert_eq!(
        s.nearest(&unit(4, 0), 1).unwrap()[0].1,
        0.0,
        "the old vector is gone"
    );

    // A vector of another dimension is skipped, and answers a query of its own dimension.
    s.set_embedding(&sym("d2"), &[1.0, 0.0]).unwrap();
    let four = s.nearest(&[1.0, 1.0, 1.0, 1.0], 10).unwrap();
    assert!(!ids(&four).contains(&sym("d2")), "{four:?}");
    assert_eq!(four.len(), 3);
    assert_eq!(ids(&s.nearest(&[1.0, 0.0], 10).unwrap()), vec![sym("d2")]);
    assert!(
        s.nearest(&[1.0, 0.0, 0.0], 10).unwrap().is_empty(),
        "no 3-d vectors"
    );

    assert!(s.nearest(&[], 10).unwrap().is_empty(), "empty query");
    assert!(s.nearest(&unit(4, 0), 0).unwrap().is_empty(), "k = 0");
    assert!(s.nearest(&[0.0; 4], 10).unwrap().is_empty(), "zero query");
    assert_eq!(
        s.nearest(&unit(4, 1), usize::MAX).unwrap().len(),
        3,
        "an unbounded k (the knowledge recall walk) returns every same-dimension vector"
    );
}

/// `remove_nodes` (memory erase, knowledge forget) deletes the nodes' embeddings.
fn remove_nodes_suite(s: &mut dyn DomainStore) {
    s.upsert_nodes(&[
        node("gone", "src/a.rs", NodeKind::Function),
        node("kept", "src/a.rs", NodeKind::Function),
    ])
    .unwrap();
    s.set_embedding(&sym("gone"), &unit(3, 0)).unwrap();
    s.set_embedding(&sym("kept"), &unit(3, 1)).unwrap();
    assert_eq!(s.remove_nodes(&[sym("gone")]).unwrap(), 1);
    assert_eq!(
        ids(&s.nearest(&[1.0, 1.0, 1.0], 10).unwrap()),
        vec![sym("kept")],
        "the erased node's vector is gone, the other stays"
    );
}

/// `remove_file` deletes the embeddings of the nodes it deletes, and keeps those of the nodes it
/// keeps: a shared Import node re-homed to a surviving importer (D5), and a node another file
/// still contributes (#152). Mirrors SQLite's `remove_owner_keeps_fts_and_embedding_for_kept_import_node`.
fn remove_file_suite(s: &mut dyn DomainStore) {
    let imports = |a: &str, b: &str, at: &str| {
        Edge::new(
            sym(a),
            sym(b),
            EdgeKind::Imports,
            ResolutionTier::Parsed,
            "test",
        )
        .with_location(Location::new(at, Span::ZERO))
    };
    s.begin_batch().unwrap();
    s.upsert_nodes(&[
        node("fa", "imp/a.rs", NodeKind::File),
        node("fo", "imp/o.rs", NodeKind::File),
        node("shared_spec", "imp/o.rs", NodeKind::Import),
        node("helper", "imp/o.rs", NodeKind::Function),
    ])
    .unwrap();
    // `twofile` is defined in imp/o.rs (its preferred home, the lower path) and in imp/z.rs.
    s.upsert_nodes(&[node("twofile", "imp/o.rs", NodeKind::Function)])
        .unwrap();
    s.upsert_nodes(&[node("twofile", "imp/z.rs", NodeKind::Function)])
        .unwrap();
    s.upsert_edges(&[
        imports("fa", "shared_spec", "imp/a.rs"),
        imports("fo", "shared_spec", "imp/o.rs"),
    ])
    .unwrap();
    s.commit_batch().unwrap();
    for (i, name) in ["fa", "fo", "shared_spec", "helper", "twofile"]
        .iter()
        .enumerate()
    {
        s.set_embedding(&sym(name), &unit(5, i)).unwrap();
    }

    s.remove_file("imp/o.rs").unwrap();

    let kept = s.get_node(&sym("shared_spec")).unwrap().unwrap();
    assert_eq!(kept.location.file, "imp/a.rs", "the Import is re-homed");
    let twofile = s.get_node(&sym("twofile")).unwrap().unwrap();
    assert_eq!(
        twofile.location.file, "imp/z.rs",
        "the survivor is re-homed"
    );
    let mut left = ids(&s.nearest(&[1.0; 5], 10).unwrap());
    left.sort();
    assert_eq!(
        left,
        vec![sym("fa"), sym("shared_spec"), sym("twofile")],
        "the removed file's own nodes lose their vectors; kept nodes keep theirs"
    );
}

/// A rolled-back batch discards its vector with its node (the knowledge flip writes both in one
/// batch and rolls back on error).
fn rollback_suite(s: &mut dyn DomainStore) {
    s.begin_batch().unwrap();
    s.upsert_nodes(&[node("flip", "k.md", NodeKind::Function)])
        .unwrap();
    s.set_embedding(&sym("flip"), &unit(2, 0)).unwrap();
    s.rollback_batch().unwrap();
    assert!(s.get_node(&sym("flip")).unwrap().is_none());
    assert!(
        s.nearest(&unit(2, 0), 10).unwrap().is_empty(),
        "the vector rolled back too"
    );
    s.begin_batch().unwrap();
    s.set_embedding(&sym("flip"), &unit(2, 1)).unwrap();
    s.commit_batch().unwrap();
    assert_eq!(ids(&s.nearest(&unit(2, 1), 10).unwrap()), vec![sym("flip")]);
}

/// The rows the parity test writes: vectors with non-trivial cosines (so float rounding shows),
/// two exact duplicates (a tie), and one of another dimension.
#[cfg(feature = "postgres")]
fn parity_rows() -> Vec<(SymbolId, Vec<f32>)> {
    let mut rows: Vec<(SymbolId, Vec<f32>)> = (0..40)
        .map(|i| {
            let x = i as f32;
            (
                sym(&format!("p{i:02}")),
                vec![
                    (x * 0.37).sin(),
                    (x * 1.3).cos(),
                    0.1 * x - 1.7,
                    1.0 / (x + 1.0),
                ],
            )
        })
        .collect();
    rows.push((sym("dup_b"), vec![0.3, -0.2, 0.9, 0.1]));
    rows.push((sym("dup_a"), vec![0.3, -0.2, 0.9, 0.1]));
    rows.push((sym("other_dim"), vec![0.3, -0.2, 0.9]));
    rows
}

#[cfg(feature = "postgres")]
fn parity_answers(s: &mut dyn DomainStore) -> Vec<Vec<(SymbolId, f32)>> {
    for (id, v) in parity_rows() {
        s.set_embedding(&id, &v).unwrap();
    }
    [
        vec![0.3, -0.2, 0.9, 0.1],
        vec![-1.0, 0.5, 0.25, 2.0],
        vec![0.3, -0.2, 0.9],
    ]
    .iter()
    .map(|q| s.nearest(q, 50).unwrap())
    .collect()
}

#[test]
fn sqlite_nearest() {
    nearest_suite(&mut SqliteStore::in_memory().unwrap());
}

#[test]
fn sqlite_remove_nodes_drops_embeddings() {
    remove_nodes_suite(&mut SqliteStore::in_memory().unwrap());
}

#[test]
fn sqlite_remove_file_drops_only_removed_nodes_embeddings() {
    remove_file_suite(&mut SqliteStore::in_memory().unwrap());
}

#[test]
fn sqlite_rollback_discards_embedding() {
    rollback_suite(&mut SqliteStore::in_memory().unwrap());
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    use wicked_estate_store::{PgSchema, PostgresStore};

    fn url() -> Option<String> {
        match std::env::var("TEST_POSTGRES_URL") {
            Ok(u) if !u.is_empty() => Some(u),
            _ => {
                eprintln!("embeddings: TEST_POSTGRES_URL not set — skipping");
                None
            }
        }
    }

    /// A schema of the test's own, dropped when it ends (pass or fail).
    struct Fresh {
        url: String,
        schema: PgSchema,
    }

    impl Fresh {
        fn new(url: &str, tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let schema =
                PgSchema::parse(&format!("pge_{}_{nanos}_{tag}", std::process::id())).unwrap();
            Self {
                url: url.to_string(),
                schema,
            }
        }

        fn open(&self) -> PostgresStore {
            PostgresStore::open(&self.url, &self.schema).unwrap()
        }

        /// Run `sql` on a connection of the test's own (no store, no schema on its path), and
        /// return its first column of its first row, if any, as text.
        fn try_admin(&self, sql: &str) -> Result<Option<String>, sqlx::Error> {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(async {
                use sqlx::{Connection, Row};
                let mut c = sqlx::PgConnection::connect(&self.url).await?;
                let row = sqlx::query(sql).fetch_optional(&mut c).await?;
                c.close().await?;
                Ok(row.and_then(|r| r.try_get::<Option<String>, _>(0).ok().flatten()))
            })
        }

        fn admin(&self, sql: &str) -> Option<String> {
            self.try_admin(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
        }
    }

    impl Drop for Fresh {
        fn drop(&mut self) {
            // Never panic here: a test already unwinding would abort the binary.
            let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema.quoted());
            if let Err(e) = self.try_admin(&sql) {
                eprintln!("embeddings: dropping schema {} failed: {e}", self.schema);
            }
        }
    }

    fn with_store(tag: &str, suite: fn(&mut dyn DomainStore)) {
        let Some(url) = url() else { return };
        let fresh = Fresh::new(&url, tag);
        suite(&mut fresh.open());
    }

    #[test]
    fn postgres_nearest() {
        with_store("nearest", nearest_suite);
    }

    #[test]
    fn postgres_remove_nodes_drops_embeddings() {
        with_store("rm_nodes", remove_nodes_suite);
    }

    #[test]
    fn postgres_remove_file_drops_only_removed_nodes_embeddings() {
        with_store("rm_file", remove_file_suite);
    }

    #[test]
    fn postgres_rollback_discards_embedding() {
        with_store("rollback", rollback_suite);
    }

    /// The same rows give the same answer on both backends: the same symbols in the same order
    /// with bit-identical scores (both score in Rust with one cosine), ties and the skipped
    /// dimension included.
    #[test]
    fn postgres_nearest_matches_sqlite_bit_for_bit() {
        let Some(url) = url() else { return };
        let fresh = Fresh::new(&url, "parity");
        let pg = parity_answers(&mut fresh.open());
        let lite = parity_answers(&mut SqliteStore::in_memory().unwrap());
        assert_eq!(lite[0].len(), 42, "the 4-d rows; the 3-d one is skipped");
        assert_eq!(lite[2].len(), 1, "only the 3-d row");
        let bits = |a: &[Vec<(SymbolId, f32)>]| -> Vec<Vec<(String, u32)>> {
            a.iter()
                .map(|hits| {
                    hits.iter()
                        .map(|(id, s)| (id.0.clone(), s.to_bits()))
                        .collect()
                })
                .collect()
        };
        assert_eq!(bits(&pg), bits(&lite));
    }

    /// `all_embeddings` (the semantic-clustering input) returns the same rows, bit for bit, on
    /// both backends, a replaced vector included.
    #[test]
    fn postgres_all_embeddings_matches_sqlite() {
        let Some(url) = url() else { return };
        let fresh = Fresh::new(&url, "all");
        let mut pg = fresh.open();
        let mut lite = SqliteStore::in_memory().unwrap();
        for (id, v) in parity_rows() {
            pg.set_embedding(&id, &v).unwrap();
            lite.set_embedding(&id, &v).unwrap();
        }
        pg.set_embedding(&sym("p00"), &[9.0, 8.0]).unwrap();
        lite.set_embedding(&sym("p00"), &[9.0, 8.0]).unwrap();
        let rows = |mut v: Vec<(SymbolId, Vec<f32>)>| -> Vec<(String, Vec<u32>)> {
            v.sort_by(|a, b| a.0.0.cmp(&b.0.0));
            v.into_iter()
                .map(|(id, v)| (id.0, v.iter().map(|f| f.to_bits()).collect()))
                .collect()
        };
        let pg_rows = rows(pg.all_embeddings().unwrap());
        assert_eq!(pg_rows.len(), 43);
        assert_eq!(pg_rows, rows(lite.all_embeddings().unwrap()));
    }

    /// A corrupt row (its byte length disagrees with its `dim`, or `dim` is not positive) is
    /// skipped by `nearest` and `all_embeddings`, which still return the good rows: SQLite's rule.
    #[test]
    fn postgres_corrupt_rows_are_skipped() {
        let Some(url) = url() else { return };
        let fresh = Fresh::new(&url, "corrupt");
        let mut store = fresh.open();
        store.set_embedding(&sym("good"), &unit(2, 0)).unwrap();
        let q = fresh.schema.quoted();
        fresh.admin(&format!(
            "INSERT INTO {q}.embeddings(symbol, dim, vec) VALUES \
             ('emb::short', 2, '\\x0000803f'::bytea), \
             ('emb::negative', -1, '\\x0000803f'::bytea)"
        ));
        assert_eq!(
            ids(&store.nearest(&unit(2, 0), 10).unwrap()),
            vec![sym("good")]
        );
        let all: Vec<SymbolId> = store
            .all_embeddings()
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(all, vec![sym("good")]);
    }

    /// A vector written through one open is read by another (the team store is shared): a
    /// second process's recall sees the first one's capture.
    #[test]
    fn postgres_embedding_is_visible_to_another_open() {
        let Some(url) = url() else { return };
        let fresh = Fresh::new(&url, "shared");
        let mut writer = fresh.open();
        DomainStore::set_embedding(&mut writer, &sym("shared"), &unit(3, 2)).unwrap();
        let reader = PostgresStore::open_readonly(&url, &fresh.schema).unwrap();
        let hits = DomainStore::nearest(&reader, &unit(3, 2), 5).unwrap();
        assert_eq!(ids(&hits), vec![sym("shared")]);
    }

    /// A read-only open refuses the write at the server instead of dropping it.
    #[test]
    fn postgres_read_only_open_refuses_set_embedding() {
        let Some(url) = url() else { return };
        let fresh = Fresh::new(&url, "ro");
        drop(fresh.open());
        let mut ro = PostgresStore::open_readonly(&url, &fresh.schema).unwrap();
        assert!(
            DomainStore::set_embedding(&mut ro, &sym("ro"), &unit(2, 0)).is_err(),
            "a read-only store must fail the write loudly"
        );
    }

    /// The table comes only from the gated DDL (#731): a store an older build brought up (its
    /// `schema_ddl_sha1` is another DDL's, and it has no `embeddings` table) gets the table on its
    /// next writable open, and a read-only open of it is refused, naming the table.
    #[test]
    fn postgres_older_store_gets_the_table_through_the_ddl_gate() {
        let Some(url) = url() else { return };
        let fresh = Fresh::new(&url, "older");
        drop(fresh.open());
        let q = fresh.schema.quoted();
        fresh.admin(&format!("DROP TABLE IF EXISTS {q}.embeddings"));
        fresh.admin(&format!(
            "UPDATE {q}.meta SET v = 'an-older-ddl' WHERE k = 'schema_ddl_sha1'"
        ));

        let err = match PostgresStore::open_readonly(&url, &fresh.schema) {
            Ok(_) => panic!("a read-only open of a store without embeddings succeeded"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("missing: embeddings"), "{err}");
        let table = format!(
            "SELECT to_regclass('{}.embeddings')::text",
            fresh.schema.name()
        );
        assert_eq!(
            fresh.admin(&table),
            None,
            "the read-only open created nothing"
        );

        let mut store = fresh.open();
        DomainStore::set_embedding(&mut store, &sym("up"), &unit(2, 1)).unwrap();
        assert_eq!(
            ids(&DomainStore::nearest(&store, &unit(2, 1), 5).unwrap()),
            vec![sym("up")]
        );
    }
}
