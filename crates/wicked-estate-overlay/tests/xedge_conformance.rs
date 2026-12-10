//! Xedge backend conformance (C5): one suite, driven only through the `XedgeWrite` / `XedgeRead`
//! seam, run on SQLite (always) and on a live Postgres (with `--features postgres` and
//! `TEST_POSTGRES_URL`; skips gracefully otherwise, the repo convention). Every backend must give
//! the same rows, in the same order, with the same refusals, so the knowledge plane and memory's
//! about-edges behave alike on either.

use std::sync::Arc;

use wicked_estate_overlay::{
    Endpoint, TypedXEdge, XEDGE_SCHEMA_VERSION, XEdge, XedgeRead, XedgeStore, XedgeWrite,
};

fn plain(src: &str, tgt: &str, rel: &str, tgt_epoch: u64, conf: f32, prov: &str) -> XEdge {
    XEdge {
        source: Endpoint::new("memory", src, 0),
        target: Endpoint::new("estate", tgt, tgt_epoch),
        rel: rel.into(),
        confidence: conf,
        provenance: prov.into(),
    }
}

fn typed(src: &str, tgt: &str, rel: &str, owner: &str) -> TypedXEdge {
    TypedXEdge {
        source: Endpoint::new("knowledge", src, 0),
        target: Endpoint::new("estate", tgt, 2),
        rel: rel.into(),
        owner: owner.into(),
        confidence: 0.9,
        meta: r#"{"deps":["source:s1"],"note":"ünïcode"}"#.into(),
    }
}

/// Plain reads have no defined order (SQLite's has no ORDER BY), so compare them sorted.
fn sorted(mut v: Vec<XEdge>) -> Vec<XEdge> {
    let key = |e: &XEdge| {
        (
            e.source.stable_id.clone(),
            e.target.stable_id.clone(),
            e.target.epoch,
            e.rel.clone(),
        )
    };
    v.sort_by_key(key);
    v
}

/// The plain (`about`-style) rows: upsert on the full key, endpoint and rel filters, deletes.
fn untyped_rows(s: &dyn XedgeWrite) {
    assert_eq!(s.schema_version().unwrap(), XEDGE_SCHEMA_VERSION);
    assert_eq!(s.len().unwrap(), 0);
    assert!(s.is_empty().unwrap());

    let big = 1u64 << 40;
    let m1 = XEdge::about("m1", "c1", 3);
    let m2 = XEdge::about("m2", "c1", big);
    let men = plain("m1", "c2", "mentions", 0, 0.25, "subscriber:x");
    s.put_edge(&m1).unwrap();
    s.put_edge(&m2).unwrap();
    s.put_edge(&men).unwrap();
    assert_eq!(s.len().unwrap(), 3);

    let r = s.reader();
    assert_eq!(
        sorted(r.in_edges("estate", "c1", &["about"]).unwrap()),
        vec![m1.clone(), m2.clone()],
        "both about rows target c1; the epoch above 2^32 round-trips"
    );
    assert!(r.in_edges("estate", "c2", &["about"]).unwrap().is_empty());
    assert_eq!(r.in_edges("estate", "c2", &[]).unwrap(), vec![men.clone()]);
    assert_eq!(
        sorted(r.out_edges("memory", "m1", &[]).unwrap()),
        vec![m1.clone(), men.clone()]
    );
    assert_eq!(
        sorted(r.out_edges("memory", "m1", &["about", "mentions"]).unwrap()),
        vec![m1.clone(), men.clone()]
    );
    assert!(
        r.out_edges("estate", "m1", &[]).unwrap().is_empty(),
        "engine is part of the key"
    );

    // Re-put on the full key refreshes confidence and provenance; another epoch is another row.
    let again = plain("m1", "c1", "about", 3, 0.5, "again");
    s.put_edge(&again).unwrap();
    assert_eq!(s.len().unwrap(), 3);
    let m1_e4 = XEdge::about("m1", "c1", 4);
    s.put_edge(&m1_e4).unwrap();
    assert_eq!(s.len().unwrap(), 4);
    assert_eq!(
        sorted(r.in_edges("estate", "c1", &["about"]).unwrap()),
        vec![
            plain("m1", "c1", "about", 3, 0.5, "again"),
            m1_e4,
            m2.clone()
        ]
    );

    assert!(r.has_link("estate", "c1").unwrap());
    assert!(r.has_link("memory", "m1").unwrap());
    assert!(!r.has_link("estate", "nowhere").unwrap());

    assert_eq!(s.delete_by_src_id("memory", "m1").unwrap(), 3);
    assert_eq!(s.delete_by_src_id("memory", "m1").unwrap(), 0);
    assert_eq!(s.len().unwrap(), 1);
    assert!(!r.has_link("memory", "m1").unwrap());
    assert_eq!(r.in_edges("estate", "c1", &[]).unwrap(), vec![m2]);
}

/// The typed rows: refusals, atomic batches, byte-order ordering and owner-prefix ranges.
fn typed_rows(s: &dyn XedgeWrite) {
    let r = s.reader();
    assert_eq!(s.typed_len().unwrap(), 0);
    assert!(r.typed_by_owner("shape:a").unwrap().is_empty());
    assert!(r.typed_owners_with_prefix("shape:", 10).unwrap().is_empty());
    assert_eq!(s.delete_typed_by_owner("shape:a").unwrap(), 0);
    assert_eq!(s.delete_typed_by_owners(&["shape:a".into()]).unwrap(), 0);

    // Refusals write nothing.
    assert!(
        s.put_typed(&typed("doc:a", "T", "likes", "shape:a"))
            .is_err()
    );
    assert!(s.put_typed(&typed("doc:a", "T", "describes", "")).is_err());
    let mut lp = typed("doc:a", "T", "describes", "shape:a");
    lp.target = lp.source.clone();
    assert!(s.put_typed(&lp).is_err());
    assert!(
        s.put_typed_batch(&[
            typed("doc:a", "T", "describes", "shape:a"),
            typed("doc:a", "T", "likes", "shape:a"),
        ])
        .is_err(),
        "one bad edge refuses the whole batch"
    );
    assert_eq!(s.typed_len().unwrap(), 0);
    s.put_typed_batch(&[]).unwrap();

    // Ids and owners whose byte order differs from a linguistic collation: B (0x42) < _ (0x5f) < a.
    let rows = [
        typed("doc:a", "T", "describes", "shape:a"),
        typed("doc:B", "T", "describes", "shape:B"),
        typed("doc:_x", "T", "describes", "shape:_"),
        typed("doc:a", "U", "governed_by", "shape:a"),
        typed("doc:a", "T", "describes", "other:z"),
    ];
    s.put_typed_batch(&rows[..4]).unwrap();
    s.put_typed(&rows[4]).unwrap();
    assert_eq!(s.typed_len().unwrap(), 5);

    let ids = |v: Vec<TypedXEdge>| -> Vec<(String, String, String)> {
        v.into_iter()
            .map(|e| (e.rel, e.source.stable_id, e.owner))
            .collect()
    };
    let t = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
    assert_eq!(
        ids(r.typed_in("estate", "T", &[], 100).unwrap()),
        vec![
            t("describes", "doc:B", "shape:B"),
            t("describes", "doc:_x", "shape:_"),
            t("describes", "doc:a", "other:z"),
            t("describes", "doc:a", "shape:a"),
        ],
        "ORDER BY rel, src_store, src_id, tgt_store, tgt_id, owner in byte order"
    );
    assert_eq!(
        ids(r.typed_in("estate", "T", &["describes"], 1).unwrap()),
        vec![t("describes", "doc:B", "shape:B")],
        "LIMIT applies after the order"
    );
    assert_eq!(
        ids(r.typed_out("knowledge", "doc:a", &[], 100).unwrap()),
        vec![
            t("describes", "doc:a", "other:z"),
            t("describes", "doc:a", "shape:a"),
            t("governed_by", "doc:a", "shape:a"),
        ]
    );
    assert_eq!(
        ids(r
            .typed_out("knowledge", "doc:a", &["governed_by", "joins"], 100)
            .unwrap()),
        vec![t("governed_by", "doc:a", "shape:a")]
    );
    assert!(r.typed_out("estate", "doc:a", &[], 100).unwrap().is_empty());

    let full = r.typed_by_owner("shape:a").unwrap();
    assert_eq!(
        full,
        vec![rows[0].clone(), rows[3].clone()],
        "every field round-trips"
    );

    assert_eq!(
        r.typed_owners_with_prefix("shape:", 10).unwrap(),
        vec!["shape:B", "shape:_", "shape:a"],
        "distinct owners in byte order"
    );
    assert_eq!(
        r.typed_owners_with_prefix("shape:", 2).unwrap(),
        vec!["shape:B", "shape:_"]
    );
    assert_eq!(
        r.typed_owners_with_prefix("shape:a", 10).unwrap(),
        vec!["shape:a"]
    );
    assert!(r.typed_owners_with_prefix("shape:\u{1}", 10).is_err());
    assert!(r.typed_owners_with_prefix("", 10).is_err());

    // Re-put on the key refreshes epochs, confidence and meta; the count holds.
    let mut moved = rows[0].clone();
    moved.target.epoch = 9;
    moved.confidence = 0.5;
    moved.meta = "{}".into();
    s.put_typed(&moved).unwrap();
    assert_eq!(s.typed_len().unwrap(), 5);
    assert_eq!(r.typed_by_owner("shape:a").unwrap()[0], moved);

    assert!(
        r.has_link("knowledge", "doc:_x").unwrap(),
        "a typed row is a link"
    );
    assert!(r.has_link("estate", "U").unwrap());

    assert_eq!(s.delete_typed_by_owner("shape:_").unwrap(), 1);
    assert!(!r.has_link("knowledge", "doc:_x").unwrap());
    assert_eq!(
        s.delete_typed_by_owners(&["shape:B".into(), "shape:a".into()])
            .unwrap(),
        3
    );
    assert_eq!(s.typed_len().unwrap(), 1);
    assert_eq!(r.typed_by_owner("other:z").unwrap(), vec![rows[4].clone()]);
}

/// `data_version` holds while nothing commits and moves when ANOTHER handle on the same store
/// commits a plain or a typed write (the knowledge `neighbors` walk relies on exactly that).
fn data_version_moves_on_other_commits(open: &dyn Fn() -> Arc<dyn XedgeWrite>) {
    let a = open();
    let b = open();
    let ra = a.reader();
    let v0 = ra.data_version().unwrap();
    assert_eq!(ra.data_version().unwrap(), v0, "no commit, no change");
    b.put_edge(&XEdge::about("dv", "c", 0)).unwrap();
    let v1 = ra.data_version().unwrap();
    assert_ne!(v1, v0, "another handle's plain write");
    b.put_typed(&typed("doc:dv", "T", "describes", "shape:dv"))
        .unwrap();
    let v2 = ra.data_version().unwrap();
    assert_ne!(v2, v1, "another handle's typed write");
    b.delete_typed_by_owner("shape:dv").unwrap();
    let v3 = ra.data_version().unwrap();
    assert_ne!(v3, v2, "another handle's delete");
    b.delete_by_src_id("memory", "dv").unwrap();
    assert_ne!(
        ra.data_version().unwrap(),
        v3,
        "another handle's plain delete"
    );
}

fn suite(open: &dyn Fn() -> Arc<dyn XedgeWrite>) {
    let s = open();
    untyped_rows(s.as_ref());
    typed_rows(s.as_ref());
    data_version_moves_on_other_commits(open);
}

#[test]
fn sqlite_xedge_conforms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xedge.db");
    let path = path.to_str().unwrap().to_string();
    suite(&|| Arc::new(XedgeStore::open(&path).unwrap()) as Arc<dyn XedgeWrite>);
}

/// The SQLite reader handle is the same database as its store (an in-memory store included).
#[test]
fn sqlite_in_memory_reader_shares_the_store() {
    let s: Arc<dyn XedgeWrite> = Arc::new(XedgeStore::in_memory().unwrap());
    let r: Arc<dyn XedgeRead> = s.reader();
    s.put_edge(&XEdge::about("m", "c", 1)).unwrap();
    assert_eq!(r.in_edges("estate", "c", &[]).unwrap().len(), 1);
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    use wicked_estate_overlay::PgXedgeStore;
    use wicked_estate_overlay::pg_shim::PgSchema;

    /// A run-unique schema, dropped when the test ends (pass or fail).
    struct Scratch {
        url: String,
        name: String,
    }

    impl Scratch {
        fn new(url: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            Self {
                url: url.to_string(),
                name: format!("estate_xedge_t{nanos}"),
            }
        }
        fn schema(&self) -> PgSchema {
            PgSchema::parse(&self.name).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _ = rt.block_on(async {
                let pool = sqlx::PgPool::connect(&self.url).await?;
                sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.name))
                    .execute(&pool)
                    .await
            });
        }
    }

    fn url() -> Option<String> {
        let u = std::env::var("TEST_POSTGRES_URL").ok();
        if u.is_none() {
            eprintln!("xedge_conformance: TEST_POSTGRES_URL not set — skipping");
        }
        u
    }

    #[test]
    fn postgres_xedge_conforms() {
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        let schema = scratch.schema();
        suite(&|| Arc::new(PgXedgeStore::open(&url, &schema).unwrap()) as Arc<dyn XedgeWrite>);
    }

    /// A read-only open runs no DDL: it refuses a schema without the overlay tables, and reads
    /// what a writable open wrote.
    #[test]
    fn postgres_readonly_open_creates_nothing() {
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        let schema = scratch.schema();
        let err = PgXedgeStore::open_readonly(&url, &schema)
            .err()
            .expect("no overlay tables yet")
            .to_string();
        assert!(err.contains("xedges"), "names the missing tables: {err}");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let present: bool = rt.block_on(async {
            let pool = sqlx::PgPool::connect(&url).await.unwrap();
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
                .bind(&scratch.name)
                .fetch_one(&pool)
                .await
                .unwrap()
        });
        assert!(!present, "the read-only open created no schema");

        let w = PgXedgeStore::open(&url, &schema).unwrap();
        w.put_edge(&XEdge::about("m", "c", 1)).unwrap();
        let r = PgXedgeStore::open_readonly(&url, &schema).unwrap();
        assert_eq!(r.in_edges("estate", "c", &[]).unwrap().len(), 1);
    }
}
