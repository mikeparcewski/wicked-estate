//! `DomainStore` (C1): the backend seam the memory and knowledge engines run on. Every method is
//! driven through a `Box<dyn DomainStore>`, the way the engines hold their store, so a backend
//! whose impl forwards to the wrong thing (or to nothing) fails here, not in an engine test.
//!
//! The Postgres half skips gracefully when `TEST_POSTGRES_URL` is unset (the repo convention, see
//! `postgres_conformance.rs`); CI's postgres-conformance job provides it.

use wicked_estate_core::{Language, Location, Node, NodeKind, Span, SymbolId};
use wicked_estate_store::{DomainStore, SqliteStore};

fn sym(name: &str) -> SymbolId {
    SymbolId(format!("domain-store::{name}"))
}

fn node(name: &str) -> Node {
    Node::new(
        sym(name),
        NodeKind::Function,
        name,
        Language::new("rust"),
        Location::new("src/lib.rs", Span::ZERO),
    )
}

/// A write inside a batch is discarded by `rollback_batch`; a later batch still commits.
fn rollback_discards(store: &mut dyn DomainStore, tag: &str) {
    let discarded = format!("discarded_{tag}");
    let later = format!("later_{tag}");
    store.rollback_batch().unwrap(); // no batch open: a no-op
    store.begin_batch().unwrap();
    store.upsert_nodes(&[node(&discarded)]).unwrap();
    store.rollback_batch().unwrap();
    store.begin_batch().unwrap();
    store.upsert_nodes(&[node(&later)]).unwrap();
    store.commit_batch().unwrap();
    assert!(
        store.get_node(&sym(&discarded)).unwrap().is_none(),
        "a rolled-back write must not be committed by a later batch"
    );
    assert!(store.get_node(&sym(&later)).unwrap().is_some());
    assert_eq!(store.remove_nodes(&[sym(&later)]).unwrap(), 1);
    assert!(store.get_node(&sym(&later)).unwrap().is_none());
    assert_eq!(
        store.remove_nodes(&[sym(&later)]).unwrap(),
        0,
        "removing an absent node removes nothing"
    );
}

#[test]
fn sqlite_rollback_and_remove_through_the_trait_object() {
    let mut store: Box<dyn DomainStore> = Box::new(SqliteStore::in_memory().unwrap());
    rollback_discards(store.as_mut(), "sqlite");
}

#[test]
fn sqlite_meta_get_through_the_trait_object() {
    let mut concrete = SqliteStore::in_memory().unwrap();
    concrete.meta_set("domain_store_probe", "7").unwrap();
    let store: Box<dyn DomainStore> = Box::new(concrete);
    assert_eq!(
        store.meta_get("domain_store_probe").unwrap().as_deref(),
        Some("7")
    );
    assert_eq!(store.meta_get("domain_store_absent").unwrap(), None);
}

/// SQLite's `data_version` moves on ANOTHER connection's commit, not on its own write (the
/// knowledge `neighbors` walk relies on exactly that).
#[test]
fn sqlite_data_version_through_the_trait_object() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.db");
    let mut a: Box<dyn DomainStore> = Box::new(SqliteStore::open(&path).unwrap());
    let mut b = SqliteStore::open(&path).unwrap();
    let v0 = a.data_version().unwrap();
    a.upsert_nodes(&[node("own")]).unwrap();
    assert_eq!(a.data_version().unwrap(), v0, "its own write");
    wicked_estate_core::GraphWrite::upsert_nodes(&mut b, &[node("other")]).unwrap();
    assert_ne!(a.data_version().unwrap(), v0, "another connection's commit");
}

#[test]
fn sqlite_embeddings_through_the_trait_object() {
    let mut store: Box<dyn DomainStore> = Box::new(SqliteStore::in_memory().unwrap());
    store.upsert_nodes(&[node("near"), node("far")]).unwrap();
    store.set_embedding(&sym("near"), &[1.0, 0.0]).unwrap();
    store.set_embedding(&sym("far"), &[0.0, 1.0]).unwrap();
    let hits = store.nearest(&[0.9, 0.1], 1).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, sym("near"));
}

#[test]
fn sqlite_checkpoint_truncate_through_the_trait_object() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.db");
    let mut store: Box<dyn DomainStore> = Box::new(SqliteStore::open(&path).unwrap());
    store.upsert_nodes(&[node("walled")]).unwrap();
    let stats = store.checkpoint_truncate().unwrap();
    assert!(!stats.busy, "an uncontended checkpoint completes");
    assert!(
        stats.log_frames >= 0 && stats.checkpointed_frames >= 0,
        "a real WAL checkpoint, not the no-WAL default: {stats:?}"
    );
    assert!(store.get_node(&sym("walled")).unwrap().is_some());
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    use wicked_estate_store::PostgresStore;

    /// One test at a time in this binary: concurrent first opens race the schema DDL.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn url() -> Option<String> {
        let u = std::env::var("TEST_POSTGRES_URL").ok();
        if u.is_none() {
            eprintln!("domain_store: TEST_POSTGRES_URL not set — skipping");
        }
        u
    }

    /// The tests' store: one schema of their own (every Postgres open names its schema), shared
    /// across runs like the names below.
    fn open(url: &str) -> wicked_estate_core::Result<PostgresStore> {
        let schema = wicked_estate_store::PgSchema::parse("conf_domain_store")?;
        PostgresStore::open(url, &schema)
    }

    /// Run-unique names: the test shares its database with other runs and never drops tables.
    fn tag() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("pg{nanos}")
    }

    #[test]
    fn postgres_rollback_and_remove_through_the_trait_object() {
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut store: Box<dyn DomainStore> = Box::new(open(&url).unwrap());
        rollback_discards(store.as_mut(), &tag());
    }

    #[test]
    fn postgres_meta_get_through_the_trait_object() {
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = format!("domain_store_probe_{}", tag());
        let mut concrete = open(&url).unwrap();
        concrete.meta_set(&key, "7").unwrap();
        let store: Box<dyn DomainStore> = Box::new(concrete);
        assert_eq!(store.meta_get(&key).unwrap().as_deref(), Some("7"));
        assert_eq!(store.meta_get(&format!("{key}_absent")).unwrap(), None);
    }

    /// C4: `data_version` moves when a write commits on ANOTHER handle, through every write path
    /// the engines use (unbatched writes run in an implicit transaction that bumps it, a batch
    /// bumps it at commit), and never for an uncommitted batch or a rolled-back one.
    #[test]
    fn postgres_data_version_moves_on_another_handles_commit() {
        use wicked_estate_core::GraphWrite as _;
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let t = tag();
        let reader: Box<dyn DomainStore> = Box::new(open(&url).unwrap());
        let mut w = open(&url).unwrap();
        let mut seen = reader.data_version().unwrap();
        let moved = |what: &str, seen: &mut u64| {
            let now = reader.data_version().unwrap();
            assert_ne!(now, *seen, "{what} moves data_version");
            *seen = now;
        };
        w.upsert_nodes(&[node(&t), node(&format!("{t}b"))]).unwrap();
        moved("upsert_nodes", &mut seen);
        w.meta_set(&format!("domain_store_probe_{t}"), "1").unwrap();
        moved("meta_set", &mut seen);
        w.upsert_edges(&[wicked_estate_core::Edge::new(
            sym(&t),
            sym(&format!("{t}b")),
            wicked_estate_core::EdgeKind::Calls,
            wicked_estate_core::ResolutionTier::Heuristic,
            "test",
        )])
        .unwrap();
        moved("upsert_edges", &mut seen);
        w.remove_nodes(&[sym(&format!("{t}b"))]).unwrap();
        moved("remove_nodes", &mut seen);

        // A batch moves it once, at commit; until then the reader sees the old value.
        w.begin_batch().unwrap();
        w.upsert_nodes(&[node(&format!("{t}c"))]).unwrap();
        assert_eq!(reader.data_version().unwrap(), seen, "uncommitted");
        w.commit_batch().unwrap();
        moved("a committed batch", &mut seen);

        // A rolled-back batch leaves it.
        w.begin_batch().unwrap();
        w.upsert_nodes(&[node(&format!("{t}d"))]).unwrap();
        w.rollback_batch().unwrap();
        assert_eq!(reader.data_version().unwrap(), seen, "rolled back");

        assert_eq!(
            w.remove_nodes(&[sym(&t), sym(&format!("{t}c"))]).unwrap(),
            2
        );
    }

    /// C4: on a fresh store `data_version` starts at 0 (opening, DDL included, writes no count),
    /// and every unbatched write through each write method moves it by exactly one commit.
    #[test]
    fn postgres_data_version_counts_each_write_path_once() {
        use wicked_estate_core::{Annotation, GraphWrite as _, NodeSemantics, SupportOwner};
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let t = tag();
        let (mut w, schema) = fresh(&url);
        let reader = PostgresStore::open(&url, &schema).unwrap();
        assert_eq!(reader.data_version().unwrap(), 0, "a fresh store");
        let mut seen = 0;
        let once = |what: &str, seen: &mut u64| {
            *seen += 1;
            assert_eq!(
                reader.data_version().unwrap(),
                *seen,
                "{what} is one counted commit"
            );
        };
        w.upsert_nodes(&[node(&t)]).unwrap();
        once("upsert_nodes", &mut seen);
        w.set_file_digest("src/lib.rs", "d1").unwrap();
        once("set_file_digest", &mut seen);
        w.set_file_content("src/lib.rs", "fn f() {}").unwrap();
        once("set_file_content", &mut seen);
        w.log_change(wicked_estate_core::ChangeOp::Upsert, &t)
            .unwrap();
        once("log_change", &mut seen);
        w.annotate(&sym(&t), Annotation::new("note", "k", "v"))
            .unwrap();
        once("annotate", &mut seen);
        w.delete_annotations(&sym(&t), None, "k").unwrap();
        once("delete_annotations", &mut seen);
        w.set_node_semantics(&sym(&t), Some("what it is"), None, None)
            .unwrap();
        once("set_node_semantics", &mut seen);
        w.restore_node_semantics(&sym(&t), &NodeSemantics::default())
            .unwrap();
        once("restore_node_semantics", &mut seen);
        w.replace_edge_supports(&SupportOwner::new("dv-test", "s1").unwrap(), 1, &[])
            .unwrap();
        once("replace_edge_supports", &mut seen);
        w.bump_version().unwrap();
        once("bump_version", &mut seen);
        w.set_embedding(&sym(&t), &[1.0, 0.0]).unwrap();
        once("set_embedding", &mut seen);
        w.meta_set("dv_probe", "1").unwrap();
        once("meta_set", &mut seen);
        w.prune_dangling_edges().unwrap();
        once("prune_dangling_edges", &mut seen);
        w.remove_file("src/lib.rs").unwrap();
        once("remove_file", &mut seen);
        w.upsert_nodes(&[node(&format!("{t}b"))]).unwrap();
        once("upsert_nodes again", &mut seen);
        assert_eq!(w.remove_nodes(&[]).unwrap(), 0);
        assert_eq!(
            reader.data_version().unwrap(),
            seen,
            "removing nothing is no write"
        );
        assert_eq!(w.remove_nodes(&[sym(&format!("{t}b"))]).unwrap(), 1);
        once("remove_nodes", &mut seen);
    }

    /// C4: a read-only handle never bumps. Its writes are refused and leave the count, and
    /// committing a batch on it (which a writable handle bumps) neither fails nor counts.
    #[test]
    fn postgres_read_only_handle_never_bumps_data_version() {
        use wicked_estate_core::GraphWrite as _;
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let t = tag();
        let (mut w, schema) = fresh(&url);
        w.upsert_nodes(&[node(&t)]).unwrap();
        let before = w.data_version().unwrap();
        assert_eq!(before, 1);
        let mut ro = PostgresStore::open_readonly(&url, &schema).unwrap();
        assert!(ro.upsert_nodes(&[node(&format!("{t}ro"))]).is_err());
        assert!(ro.meta_set("dv_probe", "1").is_err());
        ro.begin_batch().unwrap();
        ro.commit_batch().unwrap();
        assert_eq!(ro.data_version().unwrap(), before);
        assert_eq!(w.data_version().unwrap(), before);
    }

    /// C4 + multi-writer: concurrent writers on one store each commit through the same counter
    /// row; none deadlocks or is lost, so the count is exactly the number of commits.
    #[test]
    fn postgres_concurrent_writers_count_every_commit() {
        use wicked_estate_core::GraphWrite as _;
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let t = tag();
        let (_first, schema) = fresh(&url);
        const WRITERS: usize = 4;
        const EACH: usize = 10;
        std::thread::scope(|s| {
            for i in 0..WRITERS {
                let (url, schema, t) = (&url, &schema, &t);
                s.spawn(move || {
                    let mut w = PostgresStore::open(url, schema).unwrap();
                    for j in 0..EACH {
                        if j % 2 == 0 {
                            w.upsert_nodes(&[node(&format!("{t}_{i}_{j}"))]).unwrap();
                        } else {
                            w.begin_batch().unwrap();
                            w.upsert_nodes(&[node(&format!("{t}_{i}_{j}"))]).unwrap();
                            w.meta_set(&format!("dv_{i}"), &j.to_string()).unwrap();
                            w.commit_batch().unwrap();
                        }
                    }
                });
            }
        });
        let reader = PostgresStore::open(&url, &schema).unwrap();
        assert_eq!(reader.data_version().unwrap(), (WRITERS * EACH) as u64);
    }

    /// A schema of its own, for tests that need an empty store (the shared one holds every other
    /// test's rows). Left behind: the CI database is a throwaway.
    fn fresh(url: &str) -> (PostgresStore, wicked_estate_store::PgSchema) {
        let schema = wicked_estate_store::PgSchema::parse(&format!("conf_dv_{}", tag())).unwrap();
        (PostgresStore::open(url, &schema).unwrap(), schema)
    }

    /// `len` base64 characters that do not compress: Postgres compresses a long value before it
    /// indexes it, so repetitive text would never reach an index entry's size limit.
    fn incompressible(len: usize, mut x: u64) -> String {
        const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                B64[(x % 64) as usize] as char
            })
            .collect()
    }

    /// Long text in every indexed column a caller fills without a length cap (a node's name, as
    /// a knowledge chunk or a memory is, its scope, an annotation's key and type, a reference's
    /// written name) is stored and found again, at a size over a B-tree entry's 2704 bytes and
    /// one over any index entry's 8191. A name is found by its exact text and by a prefix longer
    /// than the indexed head, with a limit that a name sharing the head but not the prefix does
    /// not use up.
    fn long_text_round_trips(len: usize) {
        use wicked_estate_core::{Annotation, GraphRead as _, GraphWrite as _, SymbolQuery};
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut w, _schema) = fresh(&url);
        let long = incompressible(len, len as u64);
        let shared = &long[..280];
        // `!` sorts before every base64 character: the sibling comes first in name order.
        let sibling = format!("{shared}!a sibling that sorts first");
        let named = |id: &str, name: &str| {
            let mut n = node(id);
            n.name = name.to_string();
            n
        };
        // A scope of one long segment (`/` would split it), and a child scope below it.
        let scope = wicked_estate_core::Scope::parse(&format!("wiki:{}", long.replace('/', "_")));
        let child = wicked_estate_core::Scope::parse(&format!("{}/team:x", scope.as_path()));
        let mut scoped = named("long", &long);
        scoped.scope = scope.clone();
        let mut below = node("below");
        below.scope = child.clone();
        w.upsert_nodes(&[
            scoped,
            below,
            named("sibling", &sibling),
            named("short", "Alpha"),
        ])
        .unwrap_or_else(|e| panic!("{len}: a long name and scope are stored: {e}"));
        let in_scope = |prefix: &wicked_estate_core::Scope| -> Vec<SymbolId> {
            let mut found: Vec<SymbolId> = w
                .find_symbols(&SymbolQuery {
                    scope_prefix: Some(prefix.as_path()),
                    ..SymbolQuery::default()
                })
                .unwrap()
                .into_iter()
                .map(|n| n.symbol)
                .collect();
            found.sort();
            found
        };
        let mut both = vec![sym("below"), sym("long")];
        both.sort();
        assert_eq!(in_scope(&scope), both, "{len}: a long scope and its child");
        assert_eq!(
            in_scope(&child),
            vec![sym("below")],
            "{len}: the child scope"
        );
        let exact = w
            .find_symbols(&SymbolQuery {
                exact_name: Some(long.clone()),
                ..SymbolQuery::default()
            })
            .unwrap();
        assert_eq!(
            exact.iter().map(|n| n.symbol.clone()).collect::<Vec<_>>(),
            vec![sym("long")],
            "{len}: by exact name"
        );
        let by_prefix = w
            .find_symbols_by_name_prefix(&long[..300], Some(1))
            .unwrap();
        assert_eq!(
            by_prefix
                .iter()
                .map(|n| n.symbol.clone())
                .collect::<Vec<_>>(),
            vec![sym("long")],
            "{len}: by a 300-character prefix, limit 1"
        );
        let both = w.find_symbols_by_name_prefix(shared, None).unwrap();
        assert_eq!(both.len(), 2, "{len}: both share the 280-character head");
        let short = w.find_symbols_by_name_prefix("ALP", None).unwrap();
        assert_eq!(short.len(), 1, "{len}: a short prefix, folded");

        let key = format!("k{long}");
        w.annotate(&sym("long"), Annotation::new(format!("t{long}"), &key, "v"))
            .unwrap_or_else(|e| panic!("{len}: a long annotation key and type: {e}"));
        assert_eq!(w.delete_annotations(&sym("long"), None, &key).unwrap(), 1);

        let reference = wicked_estate_core::UnresolvedRef {
            from: sym("long"),
            raw_name: long.clone(),
            kind: wicked_estate_core::EdgeKind::Calls,
            location: wicked_estate_core::Location::new("src/lib.rs", Span::ZERO),
            hints: Default::default(),
        };
        w.upsert_unresolved_refs(std::slice::from_ref(&reference))
            .unwrap_or_else(|e| panic!("{len}: a long written name: {e}"));
        assert_eq!(w.delete_unresolved_refs(&[reference]).unwrap(), 1);
    }

    /// Over a B-tree entry's 2704 bytes.
    #[test]
    fn postgres_long_text_over_a_btree_entry_is_stored_and_found() {
        long_text_round_trips(4_000);
    }

    /// Over any index entry's 8191 bytes.
    #[test]
    fn postgres_long_text_over_8191_bytes_is_stored_and_found() {
        long_text_round_trips(10_000);
    }

    /// The name-prefix lookup returns what SQLite returns for the same names, in the same order
    /// and under the same limits: the Postgres head index changes how rows are found, not which.
    #[test]
    fn postgres_name_prefix_matches_sqlite() {
        use wicked_estate_core::{GraphRead as _, GraphWrite as _};
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut pg, _schema) = fresh(&url);
        let mut lite = SqliteStore::in_memory().unwrap();
        let head = incompressible(300, 11);
        let names: Vec<String> = vec![
            "alpha".into(),
            "Alpha".into(),
            "ALPHA_beta".into(),
            "alp".into(),
            "alq".into(),
            "Ålpha".into(),
            "al\u{10FFFF}x".into(),
            format!("{head}a"),
            format!("{head}B"),
            format!("{}!", &head[..256]),
            format!("{}~", &head[..256]),
            format!("{}{}", head, incompressible(9_000, 5)),
        ];
        let nodes: Vec<Node> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let mut n = node(&format!("order{i}"));
                n.name = name.clone();
                n
            })
            .collect();
        pg.upsert_nodes(&nodes).unwrap();
        lite.upsert_nodes(&nodes).unwrap();
        let prefixes = [
            "".to_string(),
            "a".into(),
            "AL".into(),
            "alp".into(),
            "al\u{10FFFF}".into(),
            head[..200].to_string(),
            head[..256].to_string(),
            head[..300].to_string(),
            format!("{head}a"),
        ];
        for prefix in &prefixes {
            for limit in [None, Some(1), Some(2), Some(3)] {
                let ids = |found: Vec<Node>| -> Vec<SymbolId> {
                    found.into_iter().map(|n| n.symbol).collect()
                };
                let on_pg = ids(pg.find_symbols_by_name_prefix(prefix, limit).unwrap());
                let on_lite = ids(lite.find_symbols_by_name_prefix(prefix, limit).unwrap());
                assert_eq!(
                    on_pg,
                    on_lite,
                    "prefix of {} characters, limit {limit:?}",
                    prefix.chars().count()
                );
            }
        }
    }

    /// C2: PG stores the vector and `nearest` answers from it (before C2 both were no-ops);
    /// `remove_nodes` takes the vector with the node. The full suites are in `embeddings.rs`.
    #[test]
    fn postgres_embeddings_through_the_trait_object() {
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let t = tag();
        let mut store: Box<dyn DomainStore> = Box::new(open(&url).unwrap());
        // The graph capability stays false: it gates the MCP's SemanticSearch, which has no
        // Postgres vector store yet. The engines' vectors do not read it.
        assert!(!store.capabilities().vector_search);
        store.upsert_nodes(&[node(&t)]).unwrap();
        // A dimension of the run's own: the schema is shared with other runs' vectors.
        let mut v = vec![0.0_f32; 11];
        v[3] = 1.0;
        store.set_embedding(&sym(&t), &v).unwrap();
        let hits = store.nearest(&v, usize::MAX).unwrap();
        assert!(hits.contains(&(sym(&t), 1.0)), "{hits:?}");
        assert_eq!(store.remove_nodes(&[sym(&t)]).unwrap(), 1);
        assert!(
            !store
                .nearest(&v, usize::MAX)
                .unwrap()
                .iter()
                .any(|(id, _)| id == &sym(&t)),
            "the removed node's vector is gone"
        );
    }
    /// The serialized-write lock (B2/C6): a second writer of the same store and engine waits,
    /// then is refused as WRITER-BUSY with no batch left open (the same store writes again right
    /// after); another engine's writer is not held up; a nested call is refused.
    #[test]
    fn postgres_serialized_write_is_exclusive_bounded_and_recoverable() {
        let Some(url) = url() else { return };
        let _g = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A writer name of this run's own: other runs on the database never contend with it.
        let writer = format!("probe{}", tag());
        let mut holder: Box<dyn DomainStore> = Box::new(open(&url).unwrap());
        let mut other: Box<dyn DomainStore> = Box::new(open(&url).unwrap());
        holder.begin_serialized_write(&writer).unwrap();

        let nested = holder
            .begin_serialized_write(&writer)
            .unwrap_err()
            .to_string();
        assert!(nested.contains("inside an open batch"), "{nested}");

        other
            .begin_serialized_write(&format!("{writer}b"))
            .expect("another engine's writer is not held up");
        other.rollback_batch().unwrap();

        let started = std::time::Instant::now();
        let busy = other
            .begin_serialized_write(&writer)
            .unwrap_err()
            .to_string();
        assert!(busy.contains("WRITER-BUSY"), "{busy}");
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(25),
            "it waited"
        );
        // Nothing is left open: the store reads, and once the holder ends, takes the lock.
        assert_eq!(other.meta_get(&format!("{writer}_absent")).unwrap(), None);
        holder.rollback_batch().unwrap();
        other.begin_serialized_write(&writer).unwrap();
        other.commit_batch().unwrap();
    }
}
