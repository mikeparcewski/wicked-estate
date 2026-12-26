//! Xedge backend conformance (C5): one suite, driven only through the `XedgeWrite` / `XedgeRead`
//! seam, run on SQLite (always) and on a live Postgres (with `--features postgres` and
//! `TEST_POSTGRES_URL`; skips gracefully otherwise, the repo convention). Every backend must give
//! the same rows, in the same order, with the same refusals, so the knowledge plane and memory's
//! about-edges behave alike on either.

use std::sync::Arc;

use wicked_estate_overlay::{
    Endpoint, TypedXEdge, XEDGE_SCHEMA_VERSION, XEdge, XedgeRead, XedgeReader, XedgeStore,
    XedgeWrite,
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

    // A NaN confidence is refused (SQLite stores NaN as NULL, which `NOT NULL` refuses).
    assert!(
        s.put_edge(&plain("m1", "c1", "about", 0, f32::NAN, "p"))
            .is_err()
    );
    assert_eq!(s.len().unwrap(), 0);

    let big = u64::MAX;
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
    let mut nan = typed("doc:a", "T", "describes", "shape:a");
    nan.confidence = f32::NAN;
    assert!(s.put_typed(&nan).is_err(), "a NaN confidence is refused");
    assert!(
        s.put_typed_batch(&[typed("doc:a", "U", "describes", "shape:a"), nan])
            .is_err(),
        "a NaN confidence refuses the whole batch"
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
    assert!(
        r.typed_out("knowledge", "doc:a", &[], 0)
            .unwrap()
            .is_empty()
    );
    assert!(r.typed_in("estate", "T", &[], 0).unwrap().is_empty());
    assert_eq!(r.typed_in("estate", "T", &[], usize::MAX).unwrap().len(), 4);
    assert!(r.typed_owners_with_prefix("shape:", 0).unwrap().is_empty());
    assert_eq!(
        r.typed_owners_with_prefix("shape:", usize::MAX)
            .unwrap()
            .len(),
        3
    );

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

    // One batch that puts the same key twice keeps the last; epochs keep all 64 bits.
    let mut first = rows[0].clone();
    first.meta = r#"{"n":1}"#.into();
    let mut last = rows[0].clone();
    last.source.epoch = u64::MAX;
    last.target.epoch = 1 << 40;
    last.meta = r#"{"n":2}"#.into();
    s.put_typed_batch(&[first, last.clone()]).unwrap();
    assert_eq!(s.typed_len().unwrap(), 5);
    assert_eq!(r.typed_by_owner("shape:a").unwrap()[0], last);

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
    let v4 = ra.data_version().unwrap();
    assert_ne!(v4, v3, "another handle's plain delete");

    // Writes that change nothing leave it.
    assert_eq!(b.delete_by_src_id("memory", "none").unwrap(), 0);
    assert_eq!(b.delete_typed_by_owner("shape:none").unwrap(), 0);
    assert_eq!(b.delete_typed_by_owners(&[]).unwrap(), 0);
    b.put_typed_batch(&[]).unwrap();
    assert!(
        b.put_typed(&typed("doc:dv", "T", "likes", "shape:dv"))
            .is_err()
    );
    assert_eq!(ra.data_version().unwrap(), v4, "no change, no move");
}

/// `delete_links` (#744): the plain rows of the ids under the named engines and the typed rows
/// the ids own go in one call; a row of another engine or id, or one the id only touches (another
/// owner asserted it), stays.
fn delete_links_rows(s: &dyn XedgeWrite) {
    let bound = std::time::Duration::from_secs(5);
    assert_eq!(
        s.delete_links(&["knowledge", "memory"], &[], bound)
            .unwrap(),
        0
    );
    let row = |engine: &str, src: &str, tgt: &str| XEdge {
        source: Endpoint::new(engine, src, 0),
        target: Endpoint::new("estate", tgt, 0),
        rel: "about".into(),
        confidence: 1.0,
        provenance: "t".into(),
    };
    for e in [
        row("knowledge", "dl:a", "c1"),
        row("memory", "dl:a", "c2"),
        row("other", "dl:a", "c3"),
        row("knowledge", "dl:b", "c4"),
    ] {
        s.put_edge(&e).unwrap();
    }
    s.put_typed_batch(&[
        typed("dl:x", "T", "describes", "dl:a"),
        typed("dl:a", "T", "describes", "dl:other"),
    ])
    .unwrap();
    let (plain0, typed0) = (s.len().unwrap(), s.typed_len().unwrap());
    let ids = ["dl:a".to_string()];
    assert_eq!(
        s.delete_links(&["knowledge", "memory"], &ids, bound)
            .unwrap(),
        3
    );
    assert_eq!(s.len().unwrap(), plain0 - 2);
    assert_eq!(s.typed_len().unwrap(), typed0 - 1);
    let r = s.reader();
    assert_eq!(
        r.out_edges("other", "dl:a", &[]).unwrap().len(),
        1,
        "another engine's row"
    );
    assert_eq!(
        r.out_edges("knowledge", "dl:b", &[]).unwrap().len(),
        1,
        "another id's row"
    );
    let touched = r.typed_out("knowledge", "dl:a", &[], 10).unwrap();
    assert_eq!(touched.len(), 1, "a row another owner asserted");
    assert_eq!(touched[0].owner, "dl:other");
    assert_eq!(
        s.delete_links(&["knowledge", "memory"], &ids, bound)
            .unwrap(),
        0
    );
}

fn suite(open: &dyn Fn() -> Arc<dyn XedgeWrite>) {
    let s = open();
    untyped_rows(s.as_ref());
    typed_rows(s.as_ref());
    delete_links_rows(s.as_ref());
    data_version_moves_on_other_commits(open);
}

#[test]
fn sqlite_xedge_conforms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xedge.db");
    let path = path.to_str().unwrap().to_string();
    suite(&|| Arc::new(XedgeStore::open(&path).unwrap()) as Arc<dyn XedgeWrite>);
}

/// A whole-store copy (`wicked-estate migrate`) reads plain and typed rows in one snapshot: rows
/// another writer commits between the two reads are in neither list, never in one only.
#[test]
fn sqlite_read_snapshot_does_not_see_a_write_committed_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xedge.db").to_str().unwrap().to_string();
    let w = XedgeStore::open(&path).unwrap();
    w.put_edge(&plain("m1", "c1", "about", 0, 1.0, "t"))
        .unwrap();
    w.put_typed(&typed("doc:a", "T", "describes", "shape:a"))
        .unwrap();
    let r = XedgeReader::open_read_only(&path).unwrap();
    let (plain_rows, typed_rows) = r
        .read_snapshot(|r| {
            let plain_rows = r.all_edges().unwrap();
            w.put_edge(&plain("m2", "c2", "about", 0, 1.0, "t"))
                .unwrap();
            w.put_typed(&typed("doc:b", "T", "describes", "shape:b"))
                .unwrap();
            (plain_rows, r.all_typed().unwrap())
        })
        .unwrap();
    assert_eq!(plain_rows.len(), 1);
    assert_eq!(
        typed_rows.len(),
        1,
        "the typed read sees the plain read's state"
    );
    assert_eq!(r.all_edges().unwrap().len(), 2, "the snapshot ended");
    assert_eq!(r.all_typed().unwrap().len(), 2);
}

/// A row of `id`'s links: one plain row under `knowledge` and one typed row it owns.
fn seed_links(s: &dyn XedgeWrite, id: &str) {
    s.put_edge(&XEdge {
        source: Endpoint::new("knowledge", id, 0),
        target: Endpoint::new("estate", "code", 0),
        rel: "about".into(),
        confidence: 1.0,
        provenance: "t".into(),
    })
    .unwrap();
    s.put_typed(&typed("doc:s", "T", "describes", id)).unwrap();
}

/// #744 r3: `delete_links` gives up within its bound (here shorter than the connection's
/// 5 s busy timeout) while another connection holds the write lock, and deletes nothing.
#[test]
fn sqlite_delete_links_gives_up_within_its_bound_on_a_held_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xedge.db").to_str().unwrap().to_string();
    let s = XedgeStore::open(&path).unwrap();
    seed_links(&s, "k:1");
    let holder = rusqlite::Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let t0 = std::time::Instant::now();
    let r = XedgeWrite::delete_links(
        &s,
        &["knowledge"],
        &["k:1".to_string()],
        std::time::Duration::from_millis(300),
    );
    let took = t0.elapsed();
    assert!(r.is_err(), "{r:?}");
    assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    holder.execute_batch("ROLLBACK").unwrap();
    assert_eq!((s.len().unwrap(), s.typed_len().unwrap()), (1, 1));
}

/// #759: the call waits for a held write lock itself (SQLite's busy timeout is 0 meanwhile), so a
/// lock released within the bound costs a wait, not a failure.
#[test]
fn sqlite_delete_links_deletes_once_the_lock_is_free() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xedge.db").to_str().unwrap().to_string();
    let s = XedgeStore::open(&path).unwrap();
    seed_links(&s, "k:1");
    let holder = rusqlite::Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        holder.execute_batch("ROLLBACK").unwrap();
    });
    let deleted = XedgeWrite::delete_links(
        &s,
        &["knowledge"],
        &["k:1".to_string()],
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    release.join().unwrap();
    assert_eq!(deleted, 2);
    assert_eq!((s.len().unwrap(), s.typed_len().unwrap()), (0, 0));
}

/// #744 r3: a delete that fails after the plain rows went (a trigger refuses the typed delete)
/// leaves every row: the call is one transaction.
#[test]
fn sqlite_delete_links_rolls_back_when_a_later_delete_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xedge.db").to_str().unwrap().to_string();
    let s = XedgeStore::open(&path).unwrap();
    seed_links(&s, "k:1");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER boom BEFORE DELETE ON typed_xedges BEGIN SELECT RAISE(ABORT, 'boom'); END",
        )
        .unwrap();
    let r = XedgeWrite::delete_links(
        &s,
        &["knowledge"],
        &["k:1".to_string()],
        std::time::Duration::from_secs(5),
    );
    assert!(r.is_err(), "{r:?}");
    assert_eq!((s.len().unwrap(), s.typed_len().unwrap()), (1, 1));
}

/// #744 r3: the bound covers running the deletes too: a call over many ids stops at its
/// deadline, rolls back, and deletes nothing. Without the bound it runs every delete.
#[test]
fn sqlite_delete_links_stops_running_at_its_bound() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xedge.db").to_str().unwrap().to_string();
    let s = XedgeStore::open(&path).unwrap();
    seed_links(&s, "k:0");
    let ids: Vec<String> = (0..200_000).map(|i| format!("k:{i}")).collect();
    let t0 = std::time::Instant::now();
    let r = XedgeWrite::delete_links(
        &s,
        &["knowledge", "memory"],
        &ids,
        std::time::Duration::from_millis(100),
    );
    let took = t0.elapsed();
    assert!(r.is_err(), "{r:?} after {took:?}");
    assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    assert_eq!((s.len().unwrap(), s.typed_len().unwrap()), (1, 1));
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
    use wicked_estate_store::PgSchema;

    /// A run-unique schema, dropped when the test ends (pass or fail).
    struct Scratch {
        url: String,
        name: String,
    }

    impl Scratch {
        fn new(url: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Self {
                url: url.to_string(),
                name: format!("estate_xedge_t{nanos}_{}_{seq}", std::process::id()),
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

    fn exec(url: &str, sql: &str) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let pool = sqlx::PgPool::connect(url).await.unwrap();
            sqlx::query(sql).execute(&pool).await.unwrap();
        });
    }

    /// A batch that fails inside Postgres (here a trigger refuses its second row, after the first
    /// row's INSERT ran) lands nothing and leaves `data_version` where it was.
    #[test]
    fn postgres_batch_rolls_back_on_a_database_failure() {
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        let s = PgXedgeStore::open(&url, &scratch.schema()).unwrap();
        let q = format!("\"{}\"", scratch.name);
        exec(
            &url,
            &format!(
                "CREATE FUNCTION {q}.boom() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN IF NEW.tgt_id = 'boom' THEN RAISE EXCEPTION 'boom'; END IF; RETURN NEW; END $$"
            ),
        );
        exec(
            &url,
            &format!(
                "CREATE TRIGGER boom BEFORE INSERT ON {q}.typed_xedges \
                 FOR EACH ROW EXECUTE FUNCTION {q}.boom()"
            ),
        );
        let r = s.reader();
        let v0 = r.data_version().unwrap();
        assert!(
            s.put_typed_batch(&[
                typed("doc:a", "T", "describes", "shape:a"),
                typed("doc:a", "boom", "describes", "shape:a"),
            ])
            .is_err()
        );
        assert_eq!(s.typed_len().unwrap(), 0, "the first row rolled back");
        assert_eq!(r.data_version().unwrap(), v0, "no bump without a commit");
    }

    /// #744 r3: `delete_links` gives up within its bound while another transaction holds the
    /// overlay's writer row, and deletes nothing.
    #[test]
    fn postgres_delete_links_gives_up_within_its_bound_on_a_held_writer_row() {
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        let s = PgXedgeStore::open(&url, &scratch.schema()).unwrap();
        seed_links(&s, "k:1");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let pool = rt.block_on(sqlx::PgPool::connect(&url)).unwrap();
        let mut holder = rt.block_on(pool.begin()).unwrap();
        let lock = format!(
            "SELECT v FROM \"{}\".meta WHERE k = 'data_version' FOR UPDATE",
            scratch.name
        );
        rt.block_on(sqlx::query(&lock).execute(&mut *holder))
            .unwrap();
        let t0 = std::time::Instant::now();
        let r = s.delete_links(
            &["knowledge"],
            &["k:1".to_string()],
            std::time::Duration::from_millis(300),
        );
        let took = t0.elapsed();
        assert!(r.is_err(), "{r:?}");
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        rt.block_on(holder.rollback()).unwrap();
        assert_eq!((s.len().unwrap(), s.typed_len().unwrap()), (1, 1));
    }

    /// #744 r3: the bound covers getting a connection: with every connection of the process's
    /// pool taken, the call gives up within its bound (the pool's own wait is 30 s). The URL
    /// carries its own `application_name`, so this test has a pool no other test uses.
    #[test]
    fn postgres_delete_links_gives_up_when_the_pool_has_no_connection() {
        let Some(base) = url() else { return };
        let sep = if base.contains('?') { '&' } else { '?' };
        let url = format!("{base}{sep}application_name=xedge_pool_bound");
        let scratch = Scratch::new(&url);
        let s = PgXedgeStore::open(&url, &scratch.schema()).unwrap();
        seed_links(&s, "k:1");
        let pool = wicked_estate_store::postgres::shared_pool(&url).unwrap();
        let mut taken = Vec::new();
        while let Ok(Some(c)) = wicked_estate_store::postgres::rt_block(async {
            tokio::time::timeout(std::time::Duration::from_secs(2), pool.acquire())
                .await
                .map(Result::ok)
        }) {
            taken.push(c);
        }
        assert!(!taken.is_empty());
        let t0 = std::time::Instant::now();
        let r = s.delete_links(
            &["knowledge"],
            &["k:1".to_string()],
            std::time::Duration::from_millis(300),
        );
        let took = t0.elapsed();
        // A pooled connection is returned on the runtime (dropping one outside it panics).
        wicked_estate_store::postgres::rt_block(async move { drop(taken) });
        assert!(r.is_err(), "{r:?}");
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        assert_eq!((s.len().unwrap(), s.typed_len().unwrap()), (1, 1));
    }

    /// #744 r3: a delete that fails after the plain rows went (a trigger refuses the typed
    /// delete) leaves every row and `data_version` where it was.
    #[test]
    fn postgres_delete_links_rolls_back_when_a_later_delete_fails() {
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        let s = PgXedgeStore::open(&url, &scratch.schema()).unwrap();
        seed_links(&s, "k:1");
        let q = format!("\"{}\"", scratch.name);
        exec(
            &url,
            &format!(
                "CREATE FUNCTION {q}.no_delete() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN RAISE EXCEPTION 'boom'; END $$"
            ),
        );
        exec(
            &url,
            &format!(
                "CREATE TRIGGER no_delete BEFORE DELETE ON {q}.typed_xedges \
                 FOR EACH ROW EXECUTE FUNCTION {q}.no_delete()"
            ),
        );
        let r = s.reader();
        let v0 = r.data_version().unwrap();
        let out = s.delete_links(
            &["knowledge"],
            &["k:1".to_string()],
            std::time::Duration::from_secs(5),
        );
        assert!(out.is_err(), "{out:?}");
        assert_eq!((s.len().unwrap(), s.typed_len().unwrap()), (1, 1));
        assert_eq!(r.data_version().unwrap(), v0, "no bump without a commit");
    }

    /// Simultaneous first opens of one new schema all succeed (the DDL is serialised), and
    /// concurrent writers each move `data_version` once per committed write.
    #[test]
    fn postgres_concurrent_first_opens_and_writers() {
        const N: usize = 6;
        const WRITES: usize = 10;
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        let schema = scratch.schema();
        let gate = std::sync::Barrier::new(N);
        let stores: Vec<PgXedgeStore> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..N)
                .map(|_| {
                    sc.spawn(|| {
                        gate.wait();
                        PgXedgeStore::open(&url, &schema)
                    })
                })
                .collect();
            hs.into_iter()
                .map(|h| {
                    h.join()
                        .unwrap()
                        .expect("every concurrent first open succeeds")
                })
                .collect()
        });
        let v0 = stores[0].reader().data_version().unwrap();
        std::thread::scope(|sc| {
            for (i, s) in stores.iter().enumerate() {
                let gate = &gate;
                sc.spawn(move || {
                    gate.wait();
                    for j in 0..WRITES {
                        s.put_edge(&XEdge::about(format!("w{i}"), format!("c{j}"), 0))
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(stores[0].len().unwrap(), (N * WRITES) as u64);
        assert_eq!(
            stores[0].reader().data_version().unwrap() - v0,
            (N * WRITES) as u64,
            "one bump per committed write, none lost"
        );
    }

    /// Two writers putting the same keys in opposite orders, over and over, never deadlock: the
    /// writes run one at a time, as on SQLite.
    #[test]
    fn postgres_opposite_order_batches_do_not_deadlock() {
        const ROUNDS: usize = 40;
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        let s = PgXedgeStore::open(&url, &scratch.schema()).unwrap();
        let e1 = typed("doc:a", "T", "describes", "shape:a");
        let e2 = typed("doc:b", "T", "describes", "shape:a");
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|sc| {
            for batch in [[e1.clone(), e2.clone()], [e2.clone(), e1.clone()]] {
                let (s, gate) = (&s, &gate);
                sc.spawn(move || {
                    gate.wait();
                    for _ in 0..ROUNDS {
                        s.put_typed_batch(&batch).expect("no deadlock");
                        s.delete_typed_by_owners(&["shape:a".into()])
                            .expect("no deadlock");
                    }
                });
            }
        });
    }

    /// A login role a test made, dropped with what it owns when the test ends (pass or fail).
    struct Role {
        url: String,
        name: String,
    }

    impl Drop for Role {
        fn drop(&mut self) {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _ = rt.block_on(async {
                let pool = sqlx::PgPool::connect(&self.url).await?;
                sqlx::query(&format!("DROP OWNED BY {}", self.name))
                    .execute(&pool)
                    .await?;
                sqlx::query(&format!("DROP ROLE {}", self.name))
                    .execute(&pool)
                    .await
            });
        }
    }

    /// Grants. An app role without CREATE on the database brings the overlay up in a schema an
    /// admin made and gave it (the open must not issue `CREATE SCHEMA IF NOT EXISTS`, which checks
    /// that grant first). A missing schema it may not create fails loud and names the grants.
    #[test]
    fn postgres_schema_owner_without_database_create_brings_the_overlay_up() {
        let Some(url) = url() else { return };
        let (owned, missing) = (Scratch::new(&url), Scratch::new(&url));
        let role = format!("pgsx_app_{}", std::process::id());
        // Made up per run; the role is dropped at the end.
        let password = format!("pgsx-app-{}-not-a-secret", std::process::id()); // ggignore: made-up test value
        exec(
            &url,
            &format!("CREATE ROLE {role} LOGIN PASSWORD '{password}'"),
        );
        // Dropped first (pass or fail), with everything it owns, before the scratch schemas.
        let _role = Role {
            url: url.clone(),
            name: role.clone(),
        };
        exec(
            &url,
            &format!("CREATE SCHEMA \"{}\" AUTHORIZATION {role}", owned.name),
        );
        let sep = if url.contains('?') { '&' } else { '?' };
        let app = format!("{url}{sep}user={role}&password={password}");

        let s = PgXedgeStore::open(&app, &owned.schema()).expect("the owner brings it up");
        s.put_edge(&XEdge::about("m", "c", 1))
            .expect("the owner writes");
        assert_eq!(s.len().unwrap(), 1);
        drop(s);

        let err = PgXedgeStore::open(&app, &missing.schema())
            .err()
            .expect("a role without database CREATE created a schema")
            .to_string();
        assert!(
            err.contains("CREATE on the database") && err.contains("owner"),
            "the error names the grants: {err}"
        );
        assert!(!err.contains(&password), "no password in the error");
    }

    /// A read-only open of a schema missing one overlay table names that table.
    #[test]
    fn postgres_readonly_open_names_a_missing_table() {
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        drop(PgXedgeStore::open(&url, &scratch.schema()).unwrap());
        exec(
            &url,
            &format!("DROP TABLE \"{}\".typed_xedges", scratch.name),
        );
        let err = PgXedgeStore::open_readonly(&url, &scratch.schema())
            .err()
            .expect("a table is missing")
            .to_string();
        assert!(err.contains("typed_xedges"), "{err}");
        assert!(!err.contains("meta,"), "only the missing table: {err}");
    }

    /// The overlay and the graph store share one pool per URL, and both read their `meta` with
    /// the same SQL text, each under its own `search_path`. Postgres re-plans a cached statement
    /// when the `search_path` changes and refuses the plan when its result type changed (column
    /// collation included), so the overlay's `meta` has the store's column types.
    #[test]
    fn postgres_overlay_and_graph_store_take_turns_on_one_connection() {
        let Some(url) = url() else { return };
        let (x, g) = (Scratch::new(&url), Scratch::new(&url));
        // A URL of the test's own, so its pool is new and these opens, one after another, reuse
        // one connection.
        let sep = if url.contains('?') { '&' } else { '?' };
        let own = format!("{url}{sep}application_name={}", x.name);
        for _ in 0..2 {
            drop(PgXedgeStore::open(&own, &x.schema()).expect("the overlay opens"));
            drop(
                wicked_estate_store::PostgresStore::open(&own, &g.schema())
                    .expect("the graph store opens after the overlay"),
            );
        }
    }

    /// A read-only open refuses an overlay an older build brought up (its recorded DDL version is
    /// not this build's), naming the fix; one writable open by this build brings it up to date.
    #[test]
    fn postgres_readonly_open_refuses_an_older_ddl() {
        let Some(url) = url() else { return };
        let scratch = Scratch::new(&url);
        drop(PgXedgeStore::open(&url, &scratch.schema()).unwrap());
        exec(
            &url,
            &format!(
                "UPDATE \"{}\".meta SET v = 'an-older-build' WHERE k = 'schema_ddl_sha1'",
                scratch.name
            ),
        );
        let err = PgXedgeStore::open_readonly(&url, &scratch.schema())
            .err()
            .expect("an older DDL is refused")
            .to_string();
        assert!(
            err.contains("not at this build's DDL") && err.contains("writable open"),
            "{err}"
        );
        drop(PgXedgeStore::open(&url, &scratch.schema()).unwrap());
        PgXedgeStore::open_readonly(&url, &scratch.schema()).expect("brought up to date");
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
        assert_eq!(r.reader().in_edges("estate", "c", &[]).unwrap().len(), 1);
        // C7: the read-only handle refuses every write, and writes nothing.
        w.put_typed(&typed("doc:a", "T", "describes", "shape:a"))
            .unwrap();
        let v = r.reader().data_version().unwrap();
        let refused: [(&str, wicked_estate_core::Result<()>); 6] = [
            ("put_edge", r.put_edge(&XEdge::about("m2", "c", 1))),
            (
                "delete_by_src_id",
                r.delete_by_src_id("memory", "m").map(drop),
            ),
            (
                "put_typed",
                r.put_typed(&typed("doc:b", "T", "describes", "shape:b")),
            ),
            (
                "put_typed_batch",
                r.put_typed_batch(&[typed("doc:c", "T", "describes", "shape:c")]),
            ),
            (
                "delete_typed_by_owners",
                r.delete_typed_by_owners(&["shape:a".into()]).map(drop),
            ),
            (
                "delete_typed_by_owner",
                r.delete_typed_by_owner("shape:a").map(drop),
            ),
        ];
        for (what, result) in refused {
            let err = result.expect_err(what).to_string();
            assert!(err.contains("read-only"), "{what}: {err}");
        }
        assert_eq!(r.len().unwrap(), 1, "nothing was written");
        assert_eq!(r.typed_len().unwrap(), 1, "nothing was written or deleted");
        assert_eq!(
            r.reader().data_version().unwrap(),
            v,
            "and nothing was counted"
        );
    }
}
