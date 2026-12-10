//! The knowledge engine on an explicit `DomainStore` backend (C1): the same write, ingest,
//! recall, relate and forget round trip on SQLite (always) and on a live Postgres (with
//! `--features postgres` and `TEST_POSTGRES_URL`; skips gracefully otherwise, the repo convention).
//!
//! The Postgres run shares its database with other runs and never drops tables: every scope and
//! word it writes is unique to the run, and it erases what it wrote.

use std::sync::Arc;

use wicked_estate_knowledge::{
    ForgetTarget, KClass, KNode, KnowledgeEngine, NeighborsQuery, Visible, XEdge, XedgeStore,
    XedgeWrite,
};
use wicked_estate_overlay::{Endpoint, TypedXEdge};
use wicked_estate_store::{DomainStore, SqliteStore};

/// `neighbors_ok`: whether the typed-neighbourhood walk can answer on this backend. It needs
/// `data_version`, which Postgres refuses until scope item C4.
fn round_trip(
    store: Box<dyn DomainStore>,
    spec: &str,
    tag: &str,
    neighbors_ok: bool,
    xedge: Arc<dyn XedgeWrite>,
) {
    let mut e = KnowledgeEngine::with_backend(store, spec)
        .expect("engine on the backend")
        .with_xedge_store(xedge.clone());
    let scope = format!("project:{tag}");
    let word = format!("zq{tag}");

    let note = KNode::new(
        KClass::Concept,
        format!("The {word} ledger settles nightly."),
        &scope,
        "notes/ledger.md",
        1,
    );
    let note_sym = e.write(&note).expect("write");
    let (doc, chunks) = e
        .ingest(
            "Settlement design",
            &[format!("Settlement for {word} runs after the close.")],
            &scope,
            "docs/settle.md",
            1,
        )
        .expect("ingest");
    assert_eq!(chunks.len(), 1);

    let hits = e.recall(&word, 2000, Some(&scope), 2).expect("recall");
    let contents: Vec<&str> = hits.iter().map(|h| h.content.as_str()).collect();
    assert!(
        contents.iter().any(|c| c.contains("ledger settles")),
        "recall surfaces the written note: {contents:?}"
    );
    assert!(
        contents.iter().any(|c| c.contains("runs after the close")),
        "recall surfaces the ingested chunk: {contents:?}"
    );

    e.relate(&note_sym, &doc, "explains", 0.8, 2, "test")
        .expect("relate both live endpoints");
    let out = e.out_edges(&note_sym).expect("out edges");
    assert!(out.iter().any(|x| x.target == doc), "the typed edge landed");

    // Cross-edges the note owns go with it; another owner's typed edge stays.
    let survivor = format!("survivor-{tag}");
    xedge
        .put_edge(&XEdge {
            source: Endpoint::new("knowledge", note_sym.0.as_str(), 0),
            target: Endpoint::new("estate", "code", 0),
            rel: "about".into(),
            confidence: 1.0,
            provenance: "test".into(),
        })
        .unwrap();
    for owner in [note_sym.0.as_str(), survivor.as_str()] {
        xedge
            .put_typed(&TypedXEdge {
                source: Endpoint::new("knowledge", note_sym.0.as_str(), 0),
                target: Endpoint::new("estate", "code", 0),
                rel: "describes".into(),
                owner: owner.to_string(),
                confidence: 1.0,
                meta: r#"{"repo":"r1"}"#.into(),
            })
            .unwrap();
    }

    // The walk reads the cross-edge store: from the note it finds the typed edge the note owns,
    // and drops the one whose owner is not a live knowledge node. A code end is visible only
    // with its repo's dep.
    let q = NeighborsQuery {
        store: "knowledge".into(),
        id: note_sym.0.clone(),
        rels: vec![],
        depth: 1,
        visible: Visible::from_deps(["repo:r1"]).unwrap(),
    };
    let walk = e.neighbors(&q, &SqliteStore::in_memory().unwrap());
    if neighbors_ok {
        let n = walk
            .expect("the walk answers on this backend")
            .expect("the note is known and visible");
        let edges: Vec<(&str, &str, &str)> = n
            .edges
            .iter()
            .map(|x| (x.rel.as_str(), x.to.1.as_str(), x.owner.as_str()))
            .collect();
        assert_eq!(edges, vec![("describes", "code", note_sym.0.as_str())]);
    } else {
        let err = walk
            .expect_err("the walk refuses without data_version")
            .to_string();
        assert!(err.contains("data_version"), "names the gap: {err}");
    }

    let report = e
        .forget(&ForgetTarget::ScopePrefix(scope.clone()))
        .expect("forget the run's scope");
    assert_eq!(report.forgotten, 3, "note, doc and its chunk");
    let r = xedge.reader();
    assert!(
        r.out_edges("knowledge", &note_sym.0, &[])
            .unwrap()
            .is_empty()
    );
    assert!(r.typed_by_owner(&note_sym.0).unwrap().is_empty());
    assert_eq!(r.typed_by_owner(&survivor).unwrap().len(), 1);
    assert_eq!(xedge.delete_typed_by_owner(&survivor).unwrap(), 1);
    assert!(e.node(&note_sym).expect("node").is_none());
    assert_eq!(e.count(None, Some(&scope)).expect("count"), 0);
}

#[test]
fn sqlite_backend_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("k.db");
    let spec = path.to_str().unwrap();
    let store: Box<dyn DomainStore> = Box::new(SqliteStore::open(spec).unwrap());
    round_trip(
        store,
        spec,
        "sqlite",
        true,
        Arc::new(XedgeStore::in_memory().unwrap()),
    );
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_backend_round_trips() {
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("knowledge_backend: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let tag = format!(
        "pg{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    // A schema of the run's own (every Postgres open names its schema).
    let schema = wicked_estate_store::PgSchema::for_store(
        wicked_estate_store::PgStoreKind::Knowledge,
        Some(&tag),
    )
    .expect("schema name");
    let store: Box<dyn DomainStore> =
        Box::new(wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres"));
    let sep = if url.contains('?') { '&' } else { '?' };
    round_trip(
        store,
        &format!("{url}{sep}schema={schema}"),
        &tag,
        false,
        pg_xedge(&url, "estate_xedge_ktest_pg"),
    );
}

/// The xedge overlay in a Postgres schema of its own (ruling D-2), one per test so a test's
/// writes never move the version another test's `neighbors` walk compares; every row a run
/// writes carries run-unique ids and is erased by the run.
#[cfg(feature = "postgres")]
fn pg_xedge(url: &str, schema: &str) -> Arc<dyn XedgeWrite> {
    let schema = wicked_estate_store::PgSchema::parse(schema).unwrap();
    Arc::new(wicked_estate_overlay::PgXedgeStore::open(url, &schema).expect("open pg xedge"))
}

/// SQLite knowledge with its cross-edges on Postgres: the `neighbors` walk answers, because both
/// versions it compares exist (SQLite's `data_version` and the PG overlay's version row).
#[cfg(feature = "postgres")]
#[test]
fn sqlite_knowledge_with_postgres_xedge_round_trips() {
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("knowledge_backend: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("k.db");
    let spec = path.to_str().unwrap();
    let tag = format!(
        "x{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let store: Box<dyn DomainStore> = Box::new(SqliteStore::open(spec).unwrap());
    round_trip(
        store,
        spec,
        &tag,
        true,
        pg_xedge(&url, "estate_xedge_ktest_sqlite"),
    );
}

/// `len` characters of text that does not compress (Postgres compresses a long value before it
/// indexes it, so repetitive text would never reach an index entry's size limit): base64
/// characters with a space after every 8th, so it is words a text index splits.
fn incompressible(len: usize, mut x: u64) -> String {
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    (0..len)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if i % 9 == 8 {
                ' '
            } else {
                B64[(x % 64) as usize] as char
            }
        })
        .collect()
}

/// `n` words of one character each, all different (CJK ideographs and Hangul syllables, three
/// or four UTF-8 bytes each), with a space after each: the text that makes Postgres' tsvector
/// largest per character, one lexeme and one position for every two characters.
fn one_char_words(n: usize) -> String {
    const RANGES: [(u32, u32); 6] = [
        (0x4E00, 0x9FFF),
        (0x3400, 0x4DBF),
        (0xAC00, 0xD7A3),
        (0x20000, 0x2A6DF),
        (0x2A700, 0x2EBE0),
        (0x30000, 0x3134A),
    ];
    let words: String = RANGES
        .iter()
        .flat_map(|&(lo, hi)| lo..=hi)
        .filter_map(char::from_u32)
        .take(n)
        .flat_map(|c| [c, ' '])
        .collect();
    assert_eq!(words.chars().count(), 2 * n, "enough distinct characters");
    words
}

/// A chunk of `len` characters, `body` then one word that appears nowhere else, is stored and
/// recalled by that last word. The chunk is its node's name, so no store index over names may
/// refuse it (#741), and the text index must reach its end (#745).
fn long_chunk_round_trips(
    store: Box<dyn DomainStore>,
    spec: &str,
    len: usize,
    body: impl FnOnce(usize) -> String,
) {
    let mut e = KnowledgeEngine::with_backend(store, spec).expect("engine on the backend");
    let tail = format!("tailword{len}zq");
    let chunk = format!("{}{tail}", body(len - tail.len()));
    assert_eq!(chunk.chars().count(), len);
    e.ingest(
        "Long",
        std::slice::from_ref(&chunk),
        "wiki:long",
        "wiki://long",
        1,
    )
    .unwrap_or_else(|err| panic!("a {len}-character chunk is stored: {err}"));
    let hits = e.recall(&tail, 2 * len, None, 2).expect("recall");
    assert!(
        hits.iter().any(|h| h.content == chunk),
        "the {len}-character chunk is recalled by its last word: {} hits",
        hits.len()
    );
}

/// `len` incompressible characters ending in a space.
fn prose(len: usize) -> String {
    format!("{} ", incompressible(len - 1, len as u64 * 7919))
}

/// The sizes: an 800-word chunk (the document chunker's cap; 7200 bytes, over a B-tree entry's
/// 2704), one over any index entry's 8191 bytes, and one past the 10922 characters Postgres'
/// text index read before #745.
const LONG_CHUNKS: [usize; 3] = [7_200, 10_000, 12_022];

/// The longest name Postgres' text index reads whole (`left(name, 200000)` in the store's DDL).
const TEXT_INDEX_CAP: usize = 200_000;

fn sqlite_long_chunk(len: usize, body: impl FnOnce(usize) -> String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("k.db");
    let spec = path.to_str().unwrap();
    long_chunk_round_trips(Box::new(SqliteStore::open(spec).unwrap()), spec, len, body);
}

#[test]
fn sqlite_stores_and_recalls_an_800_word_chunk() {
    sqlite_long_chunk(LONG_CHUNKS[0], prose);
}

#[test]
fn sqlite_stores_and_recalls_a_chunk_over_8191_bytes() {
    sqlite_long_chunk(LONG_CHUNKS[1], prose);
}

#[test]
fn sqlite_recalls_a_chunk_by_a_word_past_10922_characters() {
    sqlite_long_chunk(LONG_CHUNKS[2], prose);
}

#[test]
fn sqlite_recalls_a_worst_case_chunk_at_the_text_index_cap_by_its_last_word() {
    sqlite_long_chunk(TEXT_INDEX_CAP, |n| one_char_words(n / 2));
}

/// The same in a fresh knowledge schema on `TEST_POSTGRES_URL` (skips without one).
#[cfg(feature = "postgres")]
fn postgres_long_chunk(len: usize, body: impl FnOnce(usize) -> String) {
    let Ok(url) = std::env::var("TEST_POSTGRES_URL") else {
        eprintln!("knowledge_backend: TEST_POSTGRES_URL not set — skipping");
        return;
    };
    let tag = format!(
        "long{len}_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let schema = wicked_estate_store::PgSchema::for_store(
        wicked_estate_store::PgStoreKind::Knowledge,
        Some(&tag),
    )
    .expect("schema name");
    let store = wicked_estate_store::PostgresStore::open(&url, &schema).expect("open postgres");
    let sep = if url.contains('?') { '&' } else { '?' };
    long_chunk_round_trips(
        Box::new(store),
        &format!("{url}{sep}schema={schema}"),
        len,
        body,
    );
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_stores_and_recalls_an_800_word_chunk() {
    postgres_long_chunk(LONG_CHUNKS[0], prose);
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_stores_and_recalls_a_chunk_over_8191_bytes() {
    postgres_long_chunk(LONG_CHUNKS[1], prose);
}

/// #745: the word is found on Postgres as on SQLite (before the fix the text index stopped at
/// character 10922 and the chunk was not recalled).
#[cfg(feature = "postgres")]
#[test]
fn postgres_recalls_a_chunk_by_a_word_past_10922_characters() {
    postgres_long_chunk(LONG_CHUNKS[2], prose);
}

/// #745: at the cap, text that makes the tsvector as large as a name of that length can (about
/// 100,000 distinct one-character words) is stored without tsvector's 1 MB size error, and its last
/// word is found.
#[cfg(feature = "postgres")]
#[test]
fn postgres_recalls_a_worst_case_chunk_at_the_text_index_cap_by_its_last_word() {
    postgres_long_chunk(TEXT_INDEX_CAP, |n| one_char_words(n / 2));
}
