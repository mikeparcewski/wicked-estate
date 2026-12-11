//! `SqliteStore` — the research-backed default backend (SQLite + WAL; FTS5 + sqlite-vec land at
//! W5). Stores nodes/edges with a few indexed query columns plus the full record as JSON, and
//! implements bounded reverse-reachability as a `WITH RECURSIVE` CTE (not N statements — fixing
//! the per-node-query BFS in prior art/prior art). Passes the same conformance suite as
//! `MemStore`, proving the `GraphStore` trait abstraction holds across backends (the W1.5 premise).

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use wicked_estate_core::support::{
    EdgeKey, EdgeSupport, StoredFacts, SupportFact, SupportOwner, SupportOwnerState,
    SupportReplacement, base_upsert_wins, fact_key, normalize_facts, plan_replacement,
    project_edge,
};
use wicked_estate_core::{
    Annotation, Change, ChangeOp, Direction, Edge, EdgeKind, Error, GraphRead, GraphStats,
    GraphWrite, HistoricalEdge, Node, NodeKind, NodeSemantics, RepoInfo, Result, StoreCapabilities,
    Subgraph, SymbolId, SymbolIndex, SymbolQuery, TraversalSpec, UnresolvedRef,
    is_structural_symbol,
};

const SCHEMA: &str = include_str!("schema.sql");

/// One access-telemetry row (brain consolidation) — the estate destination for a wicked-brain
/// `access_log` row. `item_id` is the accessed item's stable id (a knowledge-node `SymbolId` string
/// for the knowledge store; any node/document id otherwise). `accessed_at` is epoch **millis** (the
/// brain source clock). Serde field names ARE the import wire contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRecord {
    pub item_id: String,
    pub session_id: String,
    pub accessed_at: i64,
}

/// One search-miss row (brain consolidation) — the estate destination for a wicked-brain
/// `search_misses` row. `session_id` is optional (a miss may be logged outside any session).
/// `searched_at` is epoch **millis**. Serde field names ARE the import wire contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMissRecord {
    pub query: String,
    pub searched_at: i64,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// The telemetry-import envelope the `wicked-estate import-telemetry <file.json>` CLI accepts and
/// the brain-side export tool targets. Both arrays default empty, so a file may carry either signal
/// alone. This struct IS the documented import contract shape.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelemetryImport {
    #[serde(default)]
    pub access_log: Vec<AccessRecord>,
    #[serde(default)]
    pub search_misses: Vec<SearchMissRecord>,
}

/// Apply idempotent in-place schema migrations on an opened connection.
///
/// `CREATE TABLE IF NOT EXISTS` in `SCHEMA` does NOT add new columns to a table that already
/// exists from an older build — so a DB created before the `annotations.type` column was added
/// would lack it. This adds it via `ALTER TABLE ... ADD COLUMN type TEXT NOT NULL DEFAULT 'note'`,
/// guarded by a `PRAGMA table_info` check so it runs at most once and is a no-op on fresh DBs
/// (where `SCHEMA` already created the column). No data rewrite: the `DEFAULT 'note'` backfills
/// every pre-existing row on read. There is no schema-version row in this codebase, so the
/// presence check IS the version gate.
///
/// The same presence-guarded pattern backfills the evidence-envelope columns (`source_type`,
/// `extraction_method`, `last_verified`) onto DBs created before they existed — each ALTER runs at
/// most once and the column DEFAULT backfills every pre-existing row on read (no data rewrite).
/// A store with no stored text (no file, content or node rows) holds nothing written before the
/// current redaction policy: record the policy epoch so it is never served as pending (#405).
/// A store an older build wrote has file rows and is left for the migration.
fn stamp_fresh_redaction_epoch(conn: &Connection) -> Result<()> {
    use wicked_estate_core::redact as r;
    for (key, epoch) in [
        (r::REDACTION_EPOCH_KEY, r::REDACTION_EPOCH),
        (r::TEXT_REDACTION_EPOCH_KEY, r::TEXT_REDACTION_EPOCH),
    ] {
        conn.execute(
            "INSERT OR IGNORE INTO meta(k, v) \
             SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM files) \
               AND NOT EXISTS (SELECT 1 FROM content) AND NOT EXISTS (SELECT 1 FROM nodes)",
            params![key, epoch.to_string()],
        )
        .map_err(st)?;
    }
    Ok(())
}

/// Meta key recording that every `nodes_fts` row is keyed by `rowid = nodes.symbol` (#420).
/// Written by every rebuild for older readers; this build checks the rows themselves
/// ([`fts_rowid_migrated`]), not the marker.
pub const FTS_ROWID_KEY: &str = "fts_rowid";
/// The only value of [`FTS_ROWID_KEY`]: FTS rowid = the node's interned sid.
const FTS_ROWID_SID: &str = "sid";
/// The guard trigger 0.35.x builds installed on FTS5's content shadow table `nodes_fts_content`
/// (#420). SQLite refuses a trigger on a shadow table under `SQLITE_DBCONFIG_DEFENSIVE`, and the
/// check runs when it parses the schema, so a defensive client (`node:sqlite`, `better-sqlite3`)
/// could not read a store that held it (#570). Every writer open drops it
/// ([`drop_legacy_fts_guard`]); [`fts_rowid_migrated`] checks the rows instead.
const LEGACY_FTS_ROWID_GUARD: &str = "nodes_fts_rowid_guard";

/// Rebuild `nodes_fts` from `nodes`, one row per node with `rowid = nodes.symbol` (#420).
///
/// FTS5 looks a row up only by `rowid` (or MATCH): `nodes_fts.symbol` is UNINDEXED, so a
/// `DELETE … WHERE symbol = ?` scans the WHOLE table, every co-located repo included. Keying the
/// row by the sid (the `nodes` primary key, never reused: `symbols.sid` is AUTOINCREMENT) makes
/// every maintenance delete a rowid lookup. The table is dropped and re-created from its own stored
/// definition, so no old segment (and no old term) survives, and the new segments are written in
/// one pass. Callers run this inside their own transaction.
fn rebuild_fts_all(conn: &Connection) -> Result<()> {
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='nodes_fts'",
            [],
            |r| r.get(0),
        )
        .map_err(st)?;
    conn.execute_batch("DROP TABLE nodes_fts").map_err(st)?;
    conn.execute_batch(&ddl).map_err(st)?;
    conn.execute_batch(
        "INSERT INTO nodes_fts(rowid, symbol, name, signature, doc) \
           SELECT n.symbol, s.sym, n.name, \
                  COALESCE(json_extract(n.data, '$.signature'), ''), \
                  COALESCE(json_extract(n.data, '$.doc'), '') \
           FROM nodes n JOIN symbols s ON s.sid = n.symbol",
    )
    .map_err(st)?;
    conn.execute(
        "INSERT OR REPLACE INTO meta(k, v) VALUES(?1, ?2)",
        params![FTS_ROWID_KEY, FTS_ROWID_SID],
    )
    .map_err(st)?;
    Ok(())
}

/// Migrated = `nodes_fts` holds exactly one row per node, keyed by the node's sid and carrying
/// its symbol (#420, #570): every FTS row's rowid is a node's sid with that sid's symbol, and
/// there are as many FTS rows as nodes (rowids are unique, so that is one row per node).
///
/// The rows themselves are the evidence, so no marker or trigger has to be trusted: a store
/// written before #420 (automatic rowids), one an OLDER binary wrote to since (it deletes by
/// symbol text and inserts with an automatic rowid), and a populated store with a missing or
/// partial FTS table all fail it, and the next writer open rebuilds. One pass over the FTS rows
/// with primary-key lookups; it runs on opens, not per query.
fn fts_rowid_migrated(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM nodes) = (SELECT COUNT(*) FROM nodes_fts) \
            AND NOT EXISTS(SELECT 1 FROM nodes_fts f WHERE NOT EXISTS( \
                SELECT 1 FROM nodes n JOIN symbols s ON s.sid = n.symbol \
                WHERE n.symbol = f.rowid AND s.sym = f.symbol))",
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|v| v != 0)
    .map_err(st)
}

/// Meta key (#589): the FTS state ([`fts_fingerprint`]) at which every `nodes_fts` row was last
/// verified keyed by its node's sid. An open whose FTS state is still that one skips the row check.
/// Any write that changes what the check reads besides `nodes_fts` (a node inserted or deleted, a
/// node's sid or a symbol's text changed) deletes it in the writing statement's own transaction
/// ([`FTS_STAMP_TRIGGERS`]). While a writer open checks, it holds a
/// pending nonce ([`mark_fts_pending`]) that such a write deletes the same way.
const FTS_VERIFIED_KEY: &str = "fts_verified";

/// (#589) The triggers that delete the stamp ([`FTS_VERIFIED_KEY`]) on every write that changes
/// what [`fts_rowid_migrated`] reads besides `nodes_fts`: a node inserted or deleted (the counts),
/// a node's sid or a symbol's text changed (the keys). SQLite runs a schema's triggers for every
/// binary that writes the store, older ones too, inside the write's own transaction, so a node
/// written without its FTS row (or a crash between the two) never leaves a stamp behind. Other
/// columns are not watched: a re-index rewrites them on every node, and they are not what the
/// check reads. Ordinary tables only: a trigger on
/// an FTS5 shadow table makes the schema unreadable to a defensive client (#570). A `nodes_fts`
/// write itself changes [`fts_fingerprint`].
const FTS_STAMP_TRIGGERS: &[(&str, &str)] = &[
    ("fts_verified_on_node_insert", "AFTER INSERT ON nodes"),
    ("fts_verified_on_node_delete", "AFTER DELETE ON nodes"),
    (
        "fts_verified_on_node_update",
        "AFTER UPDATE OF symbol ON nodes",
    ),
    ("fts_verified_on_symbol_delete", "AFTER DELETE ON symbols"),
    (
        "fts_verified_on_symbol_update",
        "AFTER UPDATE OF sym ON symbols",
    ),
];

/// Create the [`FTS_STAMP_TRIGGERS`] a store lacks (#589). Writer opens only: a schema write.
fn install_fts_stamp_triggers(conn: &Connection) -> Result<()> {
    for (name, on) in FTS_STAMP_TRIGGERS {
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS {name} {on} \
             BEGIN DELETE FROM meta WHERE k = '{FTS_VERIFIED_KEY}'; END"
        ))
        .map_err(st)?;
    }
    Ok(())
}

/// The FTS state (#589): FTS5's averages record (`nodes_fts_data` id 1: the row count and token
/// totals) and its structure record (id 10, which carries a write counter every flush raises), as
/// hex, and the schema's version. Two rowid reads and a header read. Every commit that writes a
/// token to `nodes_fts`, by any build, changes it (a rewrite of the same text too); a rollback or
/// a read does not. A `DROP` and re-`CREATE` of the table (the keyed rebuilds, #420 and later)
/// resets the counter but changes the schema version, as does a dropped stamp trigger. FTS5's own
/// `rebuild` command also resets the counter; no build issues it, and it keeps every rowid. A row
/// rewrite that carries no token changes none of it, and is not caught: the only read of
/// `nodes_fts` is a `MATCH` (`find_symbols`), which such a row never answers
/// (`symbol` is UNINDEXED), so it gives no wrong hit, before or after its node is erased. `None`
/// when a record is absent.
fn fts_fingerprint(conn: &Connection) -> Result<Option<String>> {
    let mut stmt = conn
        .prepare_cached("SELECT block FROM nodes_fts_data WHERE id IN (1, 10) ORDER BY id")
        .map_err(st)?;
    let blocks: Vec<Vec<u8>> = stmt
        .query_map([], |r| r.get(0))
        .map_err(st)?
        .collect::<rusqlite::Result<_>>()
        .map_err(st)?;
    if blocks.len() != 2 {
        return Ok(None);
    }
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let schema: i64 = conn
        .query_row("PRAGMA schema_version", [], |r| r.get(0))
        .map_err(st)?;
    Ok(Some(format!(
        "{}.{}.{schema}",
        hex(&blocks[0]),
        hex(&blocks[1])
    )))
}

/// The stamped FTS state ([`FTS_VERIFIED_KEY`]), if any.
fn fts_stamp(conn: &Connection) -> Result<Option<String>> {
    conn.query_row(
        "SELECT v FROM meta WHERE k = ?1",
        params![FTS_VERIFIED_KEY],
        |r| r.get(0),
    )
    .optional()
    .map_err(st)
}

/// Whether the rows were verified keyed at exactly the FTS state now (#589): O(log n).
fn fts_stamped(conn: &Connection) -> Result<bool> {
    let Some(now) = fts_fingerprint(conn)? else {
        return Ok(false);
    };
    Ok(fts_stamp(conn)?.as_deref() == Some(now.as_str()))
}

/// Record the FTS state now as verified (#589), inside the caller's write transaction, whose rows
/// are keyed. FTS5 writes its pending changes out on a savepoint, so the state read is the one the
/// commit leaves. A state already stamped writes nothing (a read-only handle's batch).
fn stamp_fts(conn: &Connection) -> Result<()> {
    conn.execute_batch("SAVEPOINT fts_stamp; RELEASE fts_stamp")
        .map_err(st)?;
    let now = fts_fingerprint(conn)?;
    if fts_stamp(conn)? == now {
        return Ok(());
    }
    match now {
        Some(now) => conn.execute(
            "INSERT OR REPLACE INTO meta(k, v) VALUES(?1, ?2)",
            params![FTS_VERIFIED_KEY, now],
        ),
        None => conn.execute("DELETE FROM meta WHERE k = ?1", params![FTS_VERIFIED_KEY]),
    }
    .map(|_| ())
    .map_err(st)
}

/// (#589) Under the write lock, before a writer open's full row check: install the stamp
/// triggers and hold a pending nonce in the stamp's place, unique to this check. A write to
/// `nodes` or `symbols` from here on deletes it ([`FTS_STAMP_TRIGGERS`]), so [`settle_fts`] can
/// tell whether one happened since. Returns the nonce.
fn mark_fts_pending(conn: &Connection) -> Result<String> {
    static CHECKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let nonce = format!(
        "pending:{}:{nanos}:{}",
        std::process::id(),
        CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    conn.execute_batch("BEGIN IMMEDIATE").map_err(st)?;
    let res = install_fts_stamp_triggers(conn).and_then(|()| {
        conn.execute(
            "INSERT OR REPLACE INTO meta(k, v) VALUES(?1, ?2)",
            params![FTS_VERIFIED_KEY, nonce],
        )
        .map(|_| ())
        .map_err(st)
    });
    match res {
        Ok(()) => conn.execute_batch("COMMIT").map_err(st)?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    Ok(nonce)
}

/// What a full row check saw (#589): the FTS state, the stamp's value (a check's nonce), and
/// whether every row was keyed.
struct FtsCheck {
    state: Option<String>,
    stamp: Option<String>,
    keyed: bool,
}

/// The full row check ([`fts_rowid_migrated`]), the FTS state it covers and the stamp, read in one
/// snapshot (#589).
fn fts_check_snapshot(conn: &Connection) -> Result<FtsCheck> {
    conn.execute_batch("BEGIN").map_err(st)?;
    let res = (|| -> Result<FtsCheck> {
        Ok(FtsCheck {
            state: fts_fingerprint(conn)?,
            stamp: fts_stamp(conn)?,
            keyed: fts_rowid_migrated(conn)?,
        })
    })();
    if res.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
        return res;
    }
    conn.execute_batch("COMMIT").map_err(st)?;
    res
}

/// Under the write lock (#589): when the snapshot (`seen`) found the rows keyed, its check's
/// `nonce` still holds the stamp's place (no write to `nodes` or `symbols` since) and the FTS state
/// is still the one it checked, stamp it. Otherwise another writer wrote since: check again,
/// rebuild rows not keyed (#420), and stamp the state that leaves.
fn settle_fts(conn: &Connection, nonce: &str, seen: &FtsCheck) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE").map_err(st)?;
    let res = (|| -> Result<()> {
        install_fts_stamp_triggers(conn)?;
        let unchanged = seen.keyed
            && seen.stamp.as_deref() == Some(nonce)
            && fts_stamp(conn)?.as_deref() == Some(nonce)
            && fts_fingerprint(conn)? == seen.state;
        if !unchanged && !fts_rowid_migrated(conn)? {
            rebuild_fts_all(conn)?;
        }
        stamp_fts(conn)
    })();
    match res {
        Ok(()) => conn.execute_batch("COMMIT").map_err(st),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Drop the 0.35.x shadow-table guard trigger when a store still has it (#570). Writer opens only:
/// it is a schema write, and a read-only reader using this build is not defensive, so it can
/// read the store either way.
fn drop_legacy_fts_guard(conn: &Connection) -> Result<()> {
    let present: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND name=?1)",
            params![LEGACY_FTS_ROWID_GUARD],
            |r| r.get(0),
        )
        .map_err(st)?;
    if present {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {LEGACY_FTS_ROWID_GUARD}"))
            .map_err(st)?;
    }
    Ok(())
}

/// One-time migration of a store written before #420, whose FTS rows carry arbitrary rowids
/// (or one an older binary wrote to since): rebuild them keyed by sid, in ONE `BEGIN IMMEDIATE`
/// transaction. A crash rolls back to the old rows, so the next writer open re-runs it.
/// Re-checked inside the transaction, so two first opens never both rebuild. Writer opens
/// ([`SqliteStore::open`] / `in_memory`) and the read-only currency check, which refuses a graph
/// that would need the rebuild: reads join on `symbol` text, so a plain read-only opener of an
/// unmigrated store still answers right.
///
/// A store verified at its FTS state now ([`fts_stamped`], #589) skips the row check: two rowid
/// reads. Otherwise a pending nonce takes the stamp's place ([`mark_fts_pending`]), the check runs
/// outside the write lock ([`fts_check_snapshot`]), and [`settle_fts`] stamps or rebuilds under it.
fn migrate_fts_rowids(conn: &Connection) -> Result<()> {
    if fts_stamped(conn)? {
        return Ok(());
    }
    let nonce = mark_fts_pending(conn)?;
    let seen = fts_check_snapshot(conn)?;
    settle_fts(conn, &nonce, &seen)
}

/// Schema objects only writes touch (wicked-estate#601): no read path names them, so a graph
/// without one answers every read exactly as with it, and the read-only currency check does not
/// require them. A writer open creates them. An additive object goes here only when no read path
/// names it (`grep` the read paths for it); a table reads use stays required, or reads it through
/// a check for its presence. `edge_files` (#543) and its index: `upsert_edges`, `remove_file`,
/// `remove_nodes_inner`, `prune_dangling_edges` and the redaction scrub, all writes.
const WRITER_ONLY_OBJECTS: &[&str] = &["edge_files", "idx_edge_files_file"];

/// Every table, index and trigger [`SCHEMA`] creates, other than [`WRITER_ONLY_OBJECTS`], is in
/// the database (a pure read). A writer open creates a missing one with `CREATE … IF NOT EXISTS`;
/// a read-only connection cannot, so [`SqliteStore::open_readonly_current`] refuses a graph that
/// lacks one (wicked-crew#1497).
fn schema_objects_present(conn: &Connection) -> Result<()> {
    let mut have = conn
        .prepare("SELECT 1 FROM sqlite_master WHERE name = ?1")
        .map_err(st)?;
    // The statements only: `--` comments may quote a CREATE of their own.
    let sql: Vec<&str> = SCHEMA
        .lines()
        .map(|l| l.split("--").next().unwrap_or(""))
        .collect();
    let words: Vec<&str> = sql.iter().flat_map(|l| l.split_whitespace()).collect();
    for (i, w) in words.iter().enumerate() {
        if *w != "CREATE" {
            continue;
        }
        let rest = &words[i + 1..];
        let name = match rest {
            [
                "TABLE" | "INDEX" | "TRIGGER",
                "IF",
                "NOT",
                "EXISTS",
                name,
                ..,
            ] => name,
            ["VIRTUAL", "TABLE", "IF", "NOT", "EXISTS", name, ..] => name,
            _ => continue,
        };
        let name = name.split('(').next().unwrap_or(name);
        if WRITER_ONLY_OBJECTS.contains(&name) {
            continue;
        }
        if !have.exists(params![name]).map_err(st)? {
            return Err(wicked_estate_core::Error::Invalid(format!(
                "the graph has no {name}: its schema predates this build"
            )));
        }
    }
    Ok(())
}

/// (#589) The read-only check's refusal of FTS rows not all keyed by their node's sid: the graph
/// awaits a writer's #420 rebuild, which a read-only check never runs.
const FTS_NOT_KEYED: &str = "the FTS rows are not all keyed by their node's sid";

/// Meta key (wicked-estate#601): the version of the last build that opened the graph for writing.
/// A writer open creates every object its build's schema has, so while a read-only reader finds
/// one missing, this names a build that lacks it (or none, for a graph only older builds wrote).
const WRITER_VERSION_KEY: &str = "writer_version";

/// This build's store version, as writer opens record it and refusals name it.
const STORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Record this build as the graph's last writer (#601). Writer opens only; no write when it
/// already is.
fn record_writer_version(conn: &Connection) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(k, v) VALUES(?1, ?2) \
         ON CONFLICT(k) DO UPDATE SET v = excluded.v WHERE v <> excluded.v",
        params![WRITER_VERSION_KEY, STORE_VERSION],
    )
    .map(|_| ())
    .map_err(st)
}

/// Which build last opened the graph for writing and which is reading it, for a refusal (#601).
/// The recorded value comes from the graph file, so only a version-shaped one is quoted, and only
/// a text value of 1 to 64 bytes is read at all: `typeof` and `octet_length` of a column read its
/// header, not its content, so a huge value is never loaded (`''` stands for any other, #601
/// codex-check).
fn writer_and_reader(conn: &Connection) -> String {
    let recorded: Option<String> = conn
        .query_row(
            "SELECT CASE WHEN typeof(v) = 'text' AND octet_length(v) BETWEEN 1 AND 64 \
             THEN v ELSE '' END FROM meta WHERE k = ?1",
            params![WRITER_VERSION_KEY],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let writer = match recorded {
        Some(v)
            if !v.is_empty()
                && v.len() <= 64
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+')) =>
        {
            format!("wicked-estate-store {v}")
        }
        Some(_) => "a build whose recorded version is not a version".to_string(),
        None => "a build that records no version".to_string(),
    };
    format!(
        "last opened for writing by {writer}; this reader is wicked-estate-store {STORE_VERSION}"
    )
}

#[cfg(test)]
thread_local! {
    /// Called when the read-only check has refused, before the refusal's diagnostics read the
    /// graph: a test writes the graph here, as a concurrent writer can (#601 round 1).
    static TEST_AFTER_REFUSED_CHECK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// The read-only currency check behind [`SqliteStore::open_readonly_current`]. Its error names
/// what is missing: a schema object, or the columns this build's schema has that the graph lacks,
/// and which builds last wrote and are reading the graph.
fn check_current(conn: &Connection) -> Result<()> {
    // One read transaction for the check and the refusal's diagnostics (#601 round 1): a writer
    // that repairs the graph in between is never named as the build that lacked the object.
    let own = conn.is_autocommit();
    if own {
        conn.execute_batch("BEGIN").map_err(st)?;
    }
    let res = check_current_in(conn);
    if own {
        // A read transaction: ending it changes nothing.
        let _ = conn.execute_batch("ROLLBACK");
    }
    res
}

/// [`check_current`] inside the caller's read transaction.
fn check_current_in(conn: &Connection) -> Result<()> {
    schema_objects_present(conn)
        .and_then(|()| migrate_schema(conn))
        .and_then(|()| {
            // A pure read (#589): the stamp or the full row check, never the rebuild's write.
            if fts_stamped(conn)? || fts_rowid_migrated(conn)? {
                Ok(())
            } else {
                Err(wicked_estate_core::Error::Invalid(FTS_NOT_KEYED.into()))
            }
        })
        .map_err(|e| {
            #[cfg(test)]
            TEST_AFTER_REFUSED_CHECK.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook();
                }
            });
            let missing = missing_columns(conn);
            let builds = writer_and_reader(conn);
            if missing.is_empty() {
                wicked_estate_core::Error::Invalid(format!(
                    "the graph's schema predates this build and needs a writer's migration ({e}; \
                     {builds})"
                ))
            } else {
                wicked_estate_core::Error::Invalid(format!(
                    "the graph has no column {}: its schema predates this build ({builds})",
                    missing.join(", ")
                ))
            }
        })
}

/// The `table.column` pairs a fresh graph of this build has that `conn`'s graph lacks, for tables
/// both have. Only names a refusal the migration check already made (wicked-estate#491).
fn missing_columns(conn: &Connection) -> Vec<String> {
    let columns = |c: &Connection, table: &str| -> BTreeSet<String> {
        let Ok(mut s) = c.prepare(&format!("PRAGMA table_info(\"{table}\")")) else {
            return BTreeSet::new();
        };
        s.query_map([], |r| r.get::<_, String>(1))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    let Ok(fresh) = SqliteStore::in_memory() else {
        return Vec::new();
    };
    let tables: Vec<String> = fresh
        .conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(0))
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for t in tables {
        let have = columns(conn, &t);
        if have.is_empty() {
            continue; // A missing table is named by schema_objects_present.
        }
        for c in columns(&fresh.conn, &t).difference(&have) {
            out.push(format!("{t}.{c}"));
        }
    }
    out
}

/// Whether the database file's header says WAL (file format bytes 18-19 are 2).
#[cfg(unix)]
fn is_wal_format(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 20];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && head[18] == 2
}

#[cfg(unix)]
fn wal_sibling(path: &std::path::Path) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push("-wal");
    std::path::PathBuf::from(s)
}

#[cfg(unix)]
fn shm_sibling(path: &std::path::Path) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push("-shm");
    std::path::PathBuf::from(s)
}

/// The largest graph (database plus `-wal`, as sampled before the check) `check_private_copy`
/// copies; a larger one with a framed `-wal` goes to the ordinary read-only open.
#[cfg(unix)]
const PRIVATE_CHECK_MAX_BYTES: u64 = 1 << 30;

/// The name prefix of `check_private_copy`'s temp directories.
#[cfg(unix)]
const PRIVATE_CHECK_PREFIX: &str = "wicked-estate-rocheck-";

/// The marker `check_private_copy` writes first into each directory it creates; only a directory
/// holding it is ever removed, and only of the files the check writes there.
#[cfg(unix)]
const PRIVATE_CHECK_MARKER: &str = ".wicked-estate-rocheck";

/// The files a private check directory may hold: its marker, the copy and SQLite's sidecars.
#[cfg(unix)]
const PRIVATE_CHECK_FILES: [&str; 5] = [
    PRIVATE_CHECK_MARKER,
    "g.db",
    "g.db-wal",
    "g.db-shm",
    "g.db-journal",
];

/// Remove a private check directory: only one that is a real directory (not a link) holding the
/// marker, only the files the check writes, then the directory itself if that left it empty.
/// Anything else in it, and any directory without the marker, is left alone (wicked-estate#507).
#[cfg(unix)]
fn remove_private_check(dir: &std::path::Path) {
    let is_dir = std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir());
    if !is_dir || !dir.join(PRIVATE_CHECK_MARKER).is_file() {
        return;
    }
    for name in PRIVATE_CHECK_FILES.iter().rev() {
        let _ = std::fs::remove_file(dir.join(name));
    }
    let _ = std::fs::remove_dir(dir);
}

/// Removes a private check directory when dropped, on every return and on unwinding.
#[cfg(unix)]
struct RemoveOnDrop(std::path::PathBuf);

#[cfg(unix)]
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        remove_private_check(&self.0);
    }
}

/// Whether a failed currency check ended on SQLite's refusal of a write on a read-only
/// connection (`SQLITE_READONLY`, "attempt to write a readonly database"). The check only reads
/// unless a migration has work to do, so on a connection to a plain private copy that error is the
/// graph's own evidence that a writer's migration is pending, with no missing object or column to
/// name (for example only the FTS rowid marker, wicked-estate#508). Every other error stays
/// undecided: a lock, an I/O failure or a corrupt copy says nothing about the schema.
#[cfg(unix)]
fn wanted_a_write(e: &Error) -> bool {
    e.to_string()
        .contains("attempt to write a readonly database")
}

/// The currency check of a WAL graph whose `-wal` holds frames and that has no `-shm`, run on a
/// private copy of the database and its `-wal` in a fresh `0700` temp directory, so SQLite's
/// sidecars are created there and never beside the graph (wicked-estate#506). The originals are
/// only read, as plain files. `Some(Err)` only on evidence that the graph's schema predates this
/// build (an object or a column it lacks, a migration that wants to write, or FTS rows that await
/// a writer's rebuild, #589); anything else that goes wrong with the copy (no temp
/// space, a temp directory that is the graph's own, a copy SQLite cannot open) is `None`, and the
/// ordinary open decides. A directory a killed process left behind is removed by the next check
/// once it is ten minutes old.
#[cfg(unix)]
fn check_private_copy(real: &std::path::Path) -> Option<Result<()>> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let tmp = std::env::temp_dir();
    let tmp_real = std::fs::canonicalize(&tmp).ok()?;
    if real.parent() == Some(tmp_real.as_path()) {
        return None;
    }
    sweep_private_checks(&tmp);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = tmp.join(format!(
        "{PRIVATE_CHECK_PREFIX}{}-{nanos}",
        std::process::id()
    ));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
    // The marker first: without it no sweep or guard ever removes the directory.
    if std::fs::write(dir.join(PRIVATE_CHECK_MARKER), b"").is_err() {
        let _ = std::fs::remove_dir(&dir);
        return None;
    }
    let guard = RemoveOnDrop(dir);
    let db = guard.0.join("g.db");
    for (from, to) in [
        (real.to_path_buf(), db.clone()),
        (wal_sibling(real), wal_sibling(&db)),
    ] {
        std::fs::copy(&from, &to).ok()?;
        // The copy is the reader's own: readable and writable by it whatever the original's mode.
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600)).ok()?;
    }
    let conn = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let out = match check_current(&conn) {
        Ok(()) => Some(Ok(())),
        Err(e)
            if matches!(schema_objects_present(&conn), Err(Error::Invalid(_)))
                || !missing_columns(&conn).is_empty()
                || wanted_a_write(&e)
                || e.to_string().contains(FTS_NOT_KEYED) =>
        {
            Some(Err(e))
        }
        Err(_) => None,
    };
    drop(conn);
    drop(guard);
    out
}

/// Remove `check_private_copy` directories in `tmp` older than ten minutes (a killed process's).
#[cfg(unix)]
fn sweep_private_checks(tmp: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(tmp) else {
        return;
    };
    let old = std::time::Duration::from_secs(600);
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(PRIVATE_CHECK_PREFIX)
        {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > old);
        if stale {
            remove_private_check(&entry.path());
        }
    }
}

/// `file:<path>?immutable=1` for an absolute Unix path, its bytes percent-encoded (RFC 3986
/// unreserved characters and `/` kept), so any byte, a backslash or invalid UTF-8 included, names
/// the same file. A canonical path starts with exactly one `/`, so it is never read as a URI
/// authority.
#[cfg(unix)]
fn immutable_uri(path: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file:");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out.push_str("?immutable=1");
    out
}

fn migrate_schema(conn: &Connection) -> Result<()> {
    // Snapshot the current annotations columns once; the presence check IS the version gate.
    let mut stmt = conn.prepare("PRAGMA table_info(annotations)").map_err(st)?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1)) // column 1 = name
        .map_err(st)?
        .filter_map(|r| r.ok())
        .collect();
    if !cols.iter().any(|c| c == "type") {
        // Idempotent: only reached when the column is absent.
        conn.execute_batch(
            "ALTER TABLE annotations ADD COLUMN type TEXT NOT NULL DEFAULT 'note'; \
             CREATE INDEX IF NOT EXISTS idx_annotations_type ON annotations(type);",
        )
        .map_err(st)?;
    }
    // Validation AUTHORSHIP on nodes (wicked-estate#79). `requirement_validated` was a bare flag,
    // so a row could claim a requirement was satisfied with nothing recording who decided that —
    // and a consumer's evaluator≠creator rule had nowhere to look (wicked-core#131). Additive and
    // NULLable: an existing row keeps its flag and gains a NULL author, which is the honest
    // representation of a claim nobody signed.
    {
        let mut nstmt = conn.prepare("PRAGMA table_info(nodes)").map_err(st)?;
        let ncols: Vec<String> = nstmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(st)?
            .filter_map(|r| r.ok())
            .collect();
        // An EMPTY column list means the table is absent, not that the column is missing. A legacy
        // database can carry `annotations` with no `nodes` yet, and an unconditional ALTER there
        // aborts the whole migration with "no such table: nodes" — taking the other migrations
        // (which that database does need) down with it.
        // Each column is checked and added INDEPENDENTLY. Inferring one from the other means a
        // database that somehow has only one (a partial or hand-run migration) never gets the
        // second, while the reader selects both unconditionally — a hard failure on every read.
        if !ncols.is_empty() {
            if !ncols.iter().any(|c| c == "requirement_validated_by") {
                conn.execute(
                    "ALTER TABLE nodes ADD COLUMN requirement_validated_by TEXT",
                    [],
                )
                .map_err(st)?;
            }
            if !ncols.iter().any(|c| c == "requirement_validated_at") {
                conn.execute(
                    "ALTER TABLE nodes ADD COLUMN requirement_validated_at INTEGER",
                    [],
                )
                .map_err(st)?;
            }
        }
    }

    // Evidence envelope — additive columns. Defaults match `Annotation`'s serde defaults so old
    // rows backfill identically whether they arrive via JSON deserialization or a DB read.
    if !cols.iter().any(|c| c == "source_type") {
        conn.execute_batch(
            "ALTER TABLE annotations ADD COLUMN source_type TEXT NOT NULL DEFAULT 'unspecified';",
        )
        .map_err(st)?;
    }
    if !cols.iter().any(|c| c == "extraction_method") {
        conn.execute_batch(
            "ALTER TABLE annotations ADD COLUMN extraction_method TEXT NOT NULL DEFAULT 'manual';",
        )
        .map_err(st)?;
    }
    if !cols.iter().any(|c| c == "last_verified") {
        conn.execute_batch(
            "ALTER TABLE annotations ADD COLUMN last_verified INTEGER NOT NULL DEFAULT 0; \
             CREATE INDEX IF NOT EXISTS idx_annotations_last_verified ON annotations(last_verified);",
        )
        .map_err(st)?;
    }
    // Hierarchical scope (multi-tenant/partition) — additive `nodes.scope` column. DEFAULT '' (root)
    // backfills every pre-existing row, so old graphs behave exactly as before (no data rewrite).
    let mut nstmt = conn.prepare("PRAGMA table_info(nodes)").map_err(st)?;
    let ncols: Vec<String> = nstmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(st)?
        .filter_map(|r| r.ok())
        .collect();
    // `!ncols.is_empty()` guards the case where the `nodes` table doesn't exist yet (e.g. a partial
    // legacy DB / a fixture with only `annotations`): an empty PRAGMA means no table, so skip the
    // ALTER (the SCHEMA `CREATE TABLE` already includes `scope` on a real open).
    if !ncols.is_empty() && !ncols.iter().any(|c| c == "scope") {
        conn.execute_batch(
            "ALTER TABLE nodes ADD COLUMN scope TEXT NOT NULL DEFAULT ''; \
             CREATE INDEX IF NOT EXISTS idx_nodes_scope ON nodes(scope);",
        )
        .map_err(st)?;
    }
    // M8/DoD-XA4: additive `symbols.gen` (live-node epoch) + `symbols.had_node` (sticky "ever had a
    // node" marker). DEFAULT 0 backfills every pre-existing interned symbol, so a graph captured
    // before these columns reads back at epoch 0 with had_node=0 (no data rewrite). NOTE: had_node=0
    // on a legacy DB means the FIRST upsert after migration is treated as a first-ever node and will
    // NOT bump even if that symbol already has a live node row — acceptable: pre-`gen` graphs carry no
    // epoch history, and the about-arm consumers only rely on POST-capture reuse being detected, which
    // it is (the next remove_file→re-add cycle bumps correctly). We backfill had_node=1 for any sid
    // that currently HAS a live node so existing live symbols are correctly marked, making the very
    // next delete→re-add a detected reuse.
    let mut sstmt = conn.prepare("PRAGMA table_info(symbols)").map_err(st)?;
    let scols: Vec<String> = sstmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(st)?
        .filter_map(|r| r.ok())
        .collect();
    if !scols.is_empty() && !scols.iter().any(|c| c == "gen") {
        conn.execute_batch("ALTER TABLE symbols ADD COLUMN gen INTEGER NOT NULL DEFAULT 0;")
            .map_err(st)?;
    }
    if !scols.is_empty() && !scols.iter().any(|c| c == "had_node") {
        conn.execute_batch(
            "ALTER TABLE symbols ADD COLUMN had_node INTEGER NOT NULL DEFAULT 0; \
             UPDATE symbols SET had_node = 1 \
               WHERE sid IN (SELECT symbol FROM nodes);",
        )
        .map_err(st)?;
    }
    // Brain-consolidation: promoted `edges.evidence_count` audit counter. DEFAULT 0 backfills every
    // pre-existing edge (no data rewrite); the authoritative value is the first-class
    // `Edge.evidence_count` field, which round-trips inside `data` — this column is a queryable
    // mirror written in lockstep by upsert_edges, never the sole source. The
    // `!ecols.is_empty()` guard skips the ALTER on a partial/legacy DB with no `edges` table (SCHEMA's
    // CREATE covers fresh opens). The new telemetry TABLES (access_log, search_misses) need no ALTER —
    // SCHEMA's `CREATE TABLE IF NOT EXISTS` creates them on the next open of any existing DB.
    let mut estmt = conn.prepare("PRAGMA table_info(edges)").map_err(st)?;
    let ecols: Vec<String> = estmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(st)?
        .filter_map(|r| r.ok())
        .collect();
    if !ecols.is_empty() && !ecols.iter().any(|c| c == "evidence_count") {
        conn.execute_batch(
            "ALTER TABLE edges ADD COLUMN evidence_count INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(st)?;
    }
    // Admissibility F-B: byte-exact site identity on unresolved_refs. Additive columns with
    // DEFAULT 0 (the Span::ZERO sentinel synthetic refs carry by design), each checked and
    // added independently; the `!ucols.is_empty()` guard skips a DB with no unresolved_refs
    // table yet (SCHEMA's CREATE covers fresh opens). Pre-existing rows read back span-zero
    // until their file is re-persisted — no data rewrite.
    let mut ustmt = conn
        .prepare("PRAGMA table_info(unresolved_refs)")
        .map_err(st)?;
    let ucols: Vec<String> = ustmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(st)?
        .filter_map(|r| r.ok())
        .collect();
    if !ucols.is_empty() && !ucols.iter().any(|c| c == "start_byte") {
        conn.execute_batch(
            "ALTER TABLE unresolved_refs ADD COLUMN start_byte INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(st)?;
    }
    if !ucols.is_empty() && !ucols.iter().any(|c| c == "end_byte") {
        conn.execute_batch(
            "ALTER TABLE unresolved_refs ADD COLUMN end_byte INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(st)?;
    }
    // Multi-file contributions backfill (M4 / Option A — wicked-estate#152). The `node_files`
    // table itself comes from SCHEMA's CREATE TABLE IF NOT EXISTS on open; a DB created before it
    // existed then has the table EMPTY while `nodes` is populated — the emptiness check IS the
    // version gate (same idiom as the column-presence checks above; a fresh DB has both empty, an
    // up-to-date DB has one contribution row per node minimum, so the seed runs at most once).
    // Each existing node seeds exactly one contribution: its current file/data, with `is_def`
    // derived from the stored JSON's `metadata.is_declaration` (absent → definition, matching the
    // serde default) — so post-migration the derived-primary invariant "the nodes row equals the
    // preferred contribution" holds by construction and remove_file's survivor logic sees every
    // pre-existing node. No data rewrite of `nodes` itself.
    {
        let mut nfstmt = conn.prepare("PRAGMA table_info(node_files)").map_err(st)?;
        let nfcols: Vec<String> = nfstmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(st)?
            .filter_map(|r| r.ok())
            .collect();
        let mut ncstmt = conn.prepare("PRAGMA table_info(nodes)").map_err(st)?;
        let nodes_present = ncstmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(st)?
            .filter_map(|r| r.ok())
            .next()
            .is_some();
        // Empty PRAGMA = table absent (a legacy fixture that never ran SCHEMA) — skip; the real
        // open path always creates both tables first.
        if !nfcols.is_empty() && nodes_present {
            // Only when there is something to seed: a graph with no nodes has nothing to backfill,
            // and skipping the (empty) INSERT keeps this check a pure read on a current graph, so
            // `open_readonly_current` can run it on a read-only connection (wicked-crew#1497).
            let nf_empty: bool = conn
                .query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM node_files) AND EXISTS(SELECT 1 FROM nodes)",
                    [],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(st)?;
            if nf_empty {
                conn.execute_batch(
                    "INSERT OR IGNORE INTO node_files(symbol, file, is_def, data) \
                     SELECT symbol, file, \
                            CASE WHEN json_extract(data, '$.metadata.is_declaration') \
                                 THEN 0 ELSE 1 END, \
                            data \
                     FROM nodes;",
                )
                .map_err(st)?;
            }
        }
    }
    Ok(())
}

// ── Vector math helpers (no external deps) ─────────────────────────────────

/// Compute the L2 (Euclidean) norm of `v`.
#[inline]
pub(crate) fn l2_norm(v: &[f32]) -> f32 {
    v.iter().map(|x| x * x).sum::<f32>().sqrt()
}

/// Cosine similarity between `a` and `b`.  `a_norm` is the pre-computed L2 norm of `a`.
/// Returns 0.0 if either vector is zero-magnitude.
#[inline]
pub(crate) fn cosine_similarity(a: &[f32], b: &[f32], a_norm: f32) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let b_norm = l2_norm(b);
    if a_norm == 0.0 || b_norm == 0.0 {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    (dot / (a_norm * b_norm)).clamp(-1.0, 1.0)
}

/// Map any displayable error (e.g. `rusqlite::Error`) into our storage error.
fn st<E: std::fmt::Display>(e: E) -> Error {
    Error::Storage(e.to_string())
}

/// A failed open: SQLite names the spec it was handed, which can be a misplaced URL carrying a
/// password, so the message goes through [`crate::scrub_spec`] (wicked-estate#725). The SQLite
/// error code is kept, so a withheld message still says why the open failed.
fn open_failed(path: &std::path::Path, e: rusqlite::Error) -> Error {
    let raw = e.to_string();
    let message = crate::scrub_spec(&raw, &path.to_string_lossy());
    match e {
        rusqlite::Error::SqliteFailure(f, _) if message != raw => {
            Error::Storage(format!("{message} (SQLite {:?})", f.code))
        }
        _ => Error::Storage(message),
    }
}

/// Escape a user-supplied string for use in an FTS5 `MATCH` expression.
///
/// FTS5 phrase syntax: `"<term>"` treats the content as a phrase / prefix search and bypasses
/// operator parsing.  Interior double-quotes are doubled (`""`) — the same escaping SQLite uses
/// for identifiers.  This prevents any user input from injecting FTS5 boolean operators
/// (`AND`, `OR`, `NOT`, `*`, `^`, `{ }`, etc.).
fn fts5_quote(term: &str) -> String {
    // Replace each `"` with `""` then wrap in `"…"`.
    let inner = term.replace('"', "\"\"");
    format!("\"{inner}\"")
}

/// Compute the git blob SHA for `text`: `hex(SHA1("blob " + byte_len + "\0" + text))`.
///
/// This is exactly what `git hash-object` computes, so the value correlates to git history
/// and is stable across renames, identical for identical content.
pub fn git_blob_sha(text: &str) -> String {
    let bytes = text.as_bytes();
    let header = format!("blob {}\0", bytes.len());
    let mut h = Sha1::new();
    h.update(header.as_bytes());
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// Statistics returned by [`SqliteStore::compact`] / [`MemStore::compact`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactStats {
    /// Edges removed because their source or target node no longer exists.
    pub dangling_edges: usize,
    /// Cache rows removed because their stored version is older than the current graph version.
    pub stale_cache_rows: usize,
    /// Embedding rows removed because their symbol is no longer in the nodes table.
    pub orphan_embeddings: usize,
    /// Content rows removed because no file or edge_history row references them.
    pub orphan_content: usize,
    /// Edge-history rows removed by the retention window (keep newest 20 per file).
    pub history_rows_pruned: usize,
}
/// Counts from [`SqliteStore::migrate_redaction`]; never values (#405).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RedactionReport {
    /// Stored file texts (current or archived) whose masked form differed and was re-keyed.
    pub files_rewritten: usize,
    /// Content blobs deleted (the pre-redaction texts and orphans).
    pub blobs_dropped: usize,
    /// Node / contribution rows whose signature was re-sliced or scrubbed.
    pub nodes_rewritten: usize,
    /// Other free-text rows changed by the token-shape scrub.
    pub rows_scrubbed: usize,
    /// Files marked for re-extraction (every indexed file).
    pub files_marked: usize,
    /// False when a live reader kept the WAL from being truncated; the old pages then stay in
    /// the WAL until the next checkpoint (re-run `wicked-estate redact-store` when idle).
    pub wal_truncated: bool,
}

/// Outcome of a [`SqliteStore::checkpoint_truncate`] call — the row `PRAGMA
/// wal_checkpoint(TRUNCATE)` returns, decoded.
///
/// `busy: true` is NOT an error: a concurrent reader (e.g. an `open_readonly` gate-hook
/// subprocess) still rides the WAL, so the truncate deferred; the caller simply tries again on a
/// later tick, and the `wal_autocheckpoint` bound set in [`SqliteStore::open`] keeps the log from
/// starving in the meantime. `Default` is the no-op result non-WAL backends return, and it carries
/// the same `-1` "no WAL here" sentinels SQLite itself reports for a non-WAL database — so a
/// no-op backend is distinguishable from a real WAL that happened to be empty (0 frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalCheckpointStats {
    /// True when the TRUNCATE could not fully complete because of concurrent readers/writers —
    /// the checkpoint deferred (it never blocks or corrupts).
    pub busy: bool,
    /// Total frames in the WAL log (`-1` when the database is not in WAL mode).
    pub log_frames: i64,
    /// Frames successfully moved into the main database file (`-1` when not in WAL mode).
    pub checkpointed_frames: i64,
}

impl Default for WalCheckpointStats {
    /// The no-op result for backends without a SQLite WAL (e.g. Postgres): NOT derived, because
    /// derived zeros would read as "a WAL with 0 frames, fully checkpointed" — a different claim.
    /// `-1` matches what `PRAGMA wal_checkpoint` itself returns on a non-WAL database, so the
    /// documented sentinel holds for every source of this struct.
    fn default() -> Self {
        Self {
            busy: false,
            log_frames: -1,
            checkpointed_frames: -1,
        }
    }
}

/// SQLite-backed graph store.
pub struct SqliteStore {
    conn: Connection,
    in_batch: bool,
    /// Whether to archive edges to `edge_history` on `remove_file`. Default: `false` (opt-in).
    /// Enable with [`set_history_enabled`](SqliteStore::set_history_enabled) or pass `--history`
    /// on the CLI when edge provenance archival is desired.
    history_enabled: bool,
    /// Serve-time secret guard (#405): `(checked_at_ms, pending)`. `pending` is true for a code
    /// graph (`indexed_root` set) whose `redaction_epoch` is older than this build's policy, i.e.
    /// a store written before redaction that has not been migrated yet. While pending, reads
    /// withhold stored source text, signatures and docs, and bypass the query cache. Re-checked at
    /// most every [`GUARD_RECHECK`], so a long-lived reader sees a migration another process
    /// ran.
    guard: std::cell::Cell<Option<(std::time::Instant, bool)>>,
    /// The open batch began on a verified FTS state ([`fts_stamped`], #589): its commit restamps.
    fts_batch_verified: bool,
    /// The open batch wrote nodes without their FTS rows ([`SqliteStore::upsert_nodes_no_fts`],
    /// #589): its commit checks every row before it restamps.
    fts_owed: bool,
}

/// How often a reader re-reads the redaction epoch (see [`SqliteStore::redaction_pending`]).
const GUARD_RECHECK: std::time::Duration = std::time::Duration::from_secs(2);

/// Meta key set while the physical cleanup after a redaction migration (WAL truncate + VACUUM)
/// has not completed; `wicked-estate redact-store` retries it (#405).
pub const REDACTION_CLEANUP_KEY: &str = "redaction_cleanup_pending";

impl SqliteStore {
    /// True while this store holds text written before the current redaction policy (#405).
    pub fn redaction_pending(&self) -> bool {
        if let Some((at, pending)) = self.guard.get() {
            if at.elapsed() < GUARD_RECHECK {
                return pending;
            }
        }
        let pending = self.holds_code_graph()
            && self
                .meta_value(wicked_estate_core::redact::REDACTION_EPOCH_KEY)
                .and_then(|v| v.parse::<u32>().ok())
                .is_none_or(|e| e < wicked_estate_core::redact::REDACTION_EPOCH);
        self.guard.set(Some((std::time::Instant::now(), pending)));
        pending
    }

    /// A code graph: an indexed root is recorded, or any file was indexed (graphs written before
    /// `indexed_root` existed have file rows only). Memory and knowledge stores have neither.
    pub fn holds_code_graph(&self) -> bool {
        self.meta_value("indexed_root").is_some()
            || self
                .conn
                .query_row("SELECT EXISTS(SELECT 1 FROM files)", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap_or(0)
                != 0
    }

    fn meta_value(&self, k: &str) -> Option<String> {
        self.conn
            .query_row("SELECT v FROM meta WHERE k=?1", params![k], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// Forget the cached guard decision (after a migration or an index in this process).
    pub fn reset_redaction_guard(&self) {
        self.guard.set(None);
    }

    /// A node as served to readers: while [`redaction_pending`](Self::redaction_pending), its
    /// signature and doc (text copied from the source) are withheld and its metadata scrubbed.
    fn serve_node(&self, n: Node) -> Node {
        let pending = self.redaction_pending();
        self.serve_node_as(n, pending)
    }

    /// [`serve_node`](Self::serve_node) with the guard decision captured BEFORE the row was read,
    /// so a migration committed by another process between the read and the serve cannot make a
    /// pre-migration row look clean.
    fn serve_node_as(&self, mut n: Node, pending: bool) -> Node {
        if pending {
            n.signature = None;
            n.doc = None;
            wicked_estate_core::redact::scrub_string(&mut n.name);
            wicked_estate_core::redact::scrub_string(&mut n.symbol.0);
            for v in n.metadata.values_mut() {
                wicked_estate_core::redact::scrub_json(v);
            }
        }
        n
    }

    /// An edge as served to readers: while pending, its endpoint ids and metadata pass the
    /// token-shape scrub (an id minted from a committed literal may carry a credential shape).
    /// Free text as served: scrubbed while pending.
    fn serve_text(&self, mut t: String) -> String {
        if self.redaction_pending() {
            wicked_estate_core::redact::scrub_string(&mut t);
        }
        t
    }

    /// `(symbol, annotation)` rows as served: scrubbed while pending.
    fn serve_pairs(&self, mut rows: Vec<(SymbolId, Annotation)>) -> Vec<(SymbolId, Annotation)> {
        if self.redaction_pending() {
            for (s, a) in &mut rows {
                wicked_estate_core::redact::scrub_string(&mut s.0);
                wicked_estate_core::redact::scrub_annotation(a);
            }
        }
        rows
    }

    /// A traversal as served: its depth keys are symbol ids, scrubbed while pending (nodes and
    /// edges already went through `serve_node` / `serve_edge`).
    fn serve_subgraph(&self, mut g: Subgraph) -> Subgraph {
        if self.redaction_pending() {
            g.depths = std::mem::take(&mut g.depths)
                .into_iter()
                .map(|(mut k, v)| {
                    wicked_estate_core::redact::scrub_string(&mut k);
                    (k, v)
                })
                .collect();
        }
        g
    }

    fn serve_edge(&self, mut e: Edge) -> Edge {
        if self.redaction_pending() {
            wicked_estate_core::redact::scrub_string(&mut e.source.0);
            wicked_estate_core::redact::scrub_string(&mut e.target.0);
            if let Some(clean) = wicked_estate_core::redact::scrub_edge(&e) {
                e = clean;
            }
        }
        e
    }

    // -----------------------------------------------------------------------
    // Symbol-string intern helpers (internal only; callers always pass/receive
    // SymbolId(String); interning is an on-disk representation detail).
    // -----------------------------------------------------------------------

    /// Intern `sym` into the `symbols` table and return its integer `sid`.
    ///
    /// Uses INSERT … ON CONFLICT DO NOTHING + a SELECT so one round-trip is
    /// sufficient for already-interned strings (the common case on upsert).
    fn intern(&self, sym: &str) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO symbols(sym) VALUES(?1) ON CONFLICT(sym) DO NOTHING",
                params![sym],
            )
            .map_err(st)?;
        let sid: i64 = self
            .conn
            .query_row("SELECT sid FROM symbols WHERE sym=?1", params![sym], |r| {
                r.get(0)
            })
            .map_err(st)?;
        Ok(sid)
    }

    /// Upsert nodes into the `nodes` table WITHOUT touching `nodes_fts`.
    ///
    /// Used by the hot write path: write all nodes first, then call
    /// [`rebuild_fts_for_files`] once for a bulk FTS rebuild.  This avoids the
    /// O(2 × nodes) per-node DELETE+INSERT into the FTS5 shadow tables.
    pub fn upsert_nodes_no_fts(&mut self, nodes: &[Node]) -> Result<()> {
        self.upsert_nodes_inner(nodes, false)
    }

    /// Shared node-upsert seam for BOTH the FTS path ([`upsert_nodes`], `with_fts=true`) and the
    /// skip-FTS reindex hot path ([`upsert_nodes_no_fts`], `with_fts=false`). Previously these two
    /// were physically duplicated; that duplication is the exact hazard that would let the epoch bump
    /// ship INERT on one path. Folding both here means the bump (and the intern-then-insert preamble)
    /// is written ONCE and covers both paths — the watch/`index_path` reindex hot path goes through
    /// the skip-FTS variant (`lib.rs:585`), so the bump MUST live below the `with_fts` split.
    ///
    /// **Epoch bump (M8/DoD-XA4), keyed on NODE insertion — NOT in `intern`.** `intern` runs for edge
    /// endpoints and unresolved-refs too (5 call sites), so a bump there would fire spuriously on every
    /// edge to a not-yet-defined symbol. The bump is here, per node, gated on a durable per-symbol
    /// marker that distinguishes the three states a sid with NO live `nodes` row can be in:
    ///   (a) brand-new symbol just interned by this call            → `had_node = 0` → NO bump (gen 0)
    ///   (b) interned only as an edge endpoint / unresolved-ref     → `had_node = 0` → NO bump (gen 0)
    ///   (c) reuse-after-delete (`remove_file` deleted the node row,
    ///       leaving `sym` + the sticky `had_node = 1`)             → `had_node = 1` → `gen += 1`
    /// `had_node` is a sticky bit set to 1 the first time a node is created for the sid and never
    /// cleared (`remove_file` deletes the `nodes` row but leaves `symbols` intact, by design — see the
    /// `symbols`/`nodes` split in schema.sql), so it survives process restarts and a multi-run
    /// reindex. The bump therefore fires iff the sid HAD a node before and has none now — a true reuse.
    fn upsert_nodes_inner(&mut self, nodes: &[Node], with_fts: bool) -> Result<()> {
        if !with_fts && !nodes.is_empty() {
            // #589: these nodes have no FTS rows until the bulk rebuild, so this batch's commit
            // checks the rows before it restamps (the node writes delete the stamp themselves).
            self.fts_owed = true;
        }
        // Secret backstop (#405): token shapes in signatures/docs/metadata never reach the row,
        // the contribution record or the FTS index (both derive from this slice).
        let nodes =
            &*wicked_estate_core::redact::scrub_all(nodes, wicked_estate_core::redact::scrub_node);
        // Intern all symbols first, before prepare_cached borrows conn.
        // `prepare_cached` reuses ONE prepared statement across the loop (no per-row re-prepare —
        // the difference between ~300k VM compiles and ~3 on a large repo). §9: slow is a defect.
        let sids: Vec<i64> = nodes
            .iter()
            .map(|n| self.intern(&n.symbol.0))
            .collect::<Result<_>>()?;

        // Epoch pre-pass (M8/DoD-XA4): decide which sids must bump BEFORE we insert any node row, so
        // the `gen` reflects the reuse at the instant the node comes back. Bump iff
        // `had_node = 1 AND no live nodes row` (state (c) above). We read both flags in one query per
        // sid against the marker (`had_node`) and the live-node existence check.
        let mut to_bump: Vec<i64> = Vec::new();
        {
            let mut probe = self
                .conn
                .prepare_cached(
                    "SELECT s.had_node, EXISTS(SELECT 1 FROM nodes n WHERE n.symbol = s.sid) \
                     FROM symbols s WHERE s.sid = ?1",
                )
                .map_err(st)?;
            for sid in &sids {
                let (had_node, has_live): (i64, i64) = probe
                    .query_row(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(st)?;
                if had_node == 1 && has_live == 0 {
                    to_bump.push(*sid);
                }
            }
        }
        // Apply the bumps, then mark EVERY upserted sid as having had a node (sticky). Both run before
        // the node insert; ordering between them is irrelevant (disjoint columns, `gen` vs `had_node`).
        for sid in &to_bump {
            self.conn
                .execute(
                    "UPDATE symbols SET gen = gen + 1 WHERE sid = ?1",
                    params![sid],
                )
                .map_err(st)?;
        }
        {
            let mut mark = self
                .conn
                .prepare_cached("UPDATE symbols SET had_node = 1 WHERE sid = ?1")
                .map_err(st)?;
            for sid in &sids {
                mark.execute(params![sid]).map_err(st)?;
            }
        }

        // Multi-file contributions (M4 / Option A — wicked-estate#152). Each upsert records the
        // node as a per-(symbol, file) CONTRIBUTION, then writes the `nodes` row as a DERIVED
        // projection of the PREFERRED contribution — definition first (`is_def DESC`), then the
        // deterministic lexicographic file tiebreak. This kills the last-write-wins file/kind flap:
        // whichever of `foo.h` / `foo.cpp` extracts last, the primary is re-derived from ALL
        // contributions, not overwritten by the most recent writer. For the overwhelmingly common
        // single-contribution node the preferred row is the one just written, so the `nodes` row is
        // byte-identical to the pre-#152 behavior.
        let mut cup = self
            .conn
            .prepare_cached(
                "INSERT INTO node_files(symbol, file, is_def, data) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(symbol, file) DO UPDATE SET
                   is_def=excluded.is_def, data=excluded.data",
            )
            .map_err(st)?;
        let mut pref = self
            .conn
            .prepare_cached(
                "SELECT file, data FROM node_files WHERE symbol=?1 \
                 ORDER BY is_def DESC, file ASC LIMIT 1",
            )
            .map_err(st)?;
        let mut up = self
            .conn
            .prepare_cached(
                "INSERT INTO nodes(symbol,name,kind,language,file,data,scope) VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(symbol) DO UPDATE SET
                   name=excluded.name, kind=excluded.kind,
                   language=excluded.language, file=excluded.file, data=excluded.data,
                   scope=excluded.scope",
            )
            .map_err(st)?;
        // W5.1: keep the FTS table in sync ONLY on the FTS path. DELETE + INSERT (no `ON CONFLICT`
        // for virtual tables), both keyed by `rowid = sid` (#420): `nodes_fts.symbol` is
        // UNINDEXED, so a delete by symbol text would scan the whole FTS table once per node. On
        // the skip-FTS path these statements are not prepared at all — the caller
        // (`bulk_rebuild_fts_for_files`) rebuilds FTS once after all node rows exist.
        let mut fts = if with_fts {
            let del = self
                .conn
                .prepare_cached("DELETE FROM nodes_fts WHERE rowid = ?1")
                .map_err(st)?;
            let ins = self
                .conn
                .prepare_cached(
                    "INSERT INTO nodes_fts(rowid, symbol, name, signature, doc) \
                     VALUES(?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(st)?;
            Some((del, ins))
        } else {
            None
        };
        for (n, sid) in nodes.iter().zip(sids.iter()) {
            let data = serde_json::to_string(n)?;
            let is_def: i64 = if n.is_declaration() { 0 } else { 1 };
            cup.execute(params![sid, n.location.file, is_def, data])
                .map_err(st)?;
            // Re-derive the primary. When the preferred contribution is the record just written
            // (the single-contribution common case, or this write IS the definition), use `n`
            // directly — no JSON re-parse. Otherwise the primary is a DIFFERENT file's record:
            // parse it and project it wholesale, so the node reads exactly as if only the
            // preferred file had been indexed.
            let (pref_file, pref_data): (String, String) = pref
                .query_row(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(st)?;
            let parsed: Option<Node> = if pref_file == n.location.file {
                None
            } else {
                Some(serde_json::from_str(&pref_data)?)
            };
            let p: &Node = parsed.as_ref().unwrap_or(n);
            let p_data: &str = if parsed.is_some() { &pref_data } else { &data };
            let kind = serde_json::to_string(&p.kind)?;
            up.execute(params![
                sid,
                p.name,
                kind,
                p.language.0,
                p.location.file,
                p_data,
                p.scope.as_path()
            ])
            .map_err(st)?;
            if let Some((fts_del, fts_ins)) = fts.as_mut() {
                // The row is keyed by the sid, carries the string symbol for the join-back and
                // mirrors the PRIMARY record (name/signature/doc), matching the derived `nodes` row.
                fts_del.execute(params![sid]).map_err(st)?;
                fts_ins
                    .execute(params![
                        sid,
                        n.symbol.0,
                        p.name,
                        p.signature.as_deref().unwrap_or(""),
                        p.doc.as_deref().unwrap_or(""),
                    ])
                    .map_err(st)?;
            }
        }
        Ok(())
    }

    /// Bulk-rebuild `nodes_fts` for every node that belongs to any of the given `files`.
    ///
    /// Two SQL statements regardless of the number of nodes:
    /// 1. DELETE stale FTS rows for the affected files.
    /// 2. INSERT all node rows for those files in a single SELECT.
    ///
    /// This replaces the old O(2 × nodes) per-node loop and avoids repeated incremental
    /// updates to the FTS5 shadow tables.
    ///
    /// `files` is a slice of repo-relative file paths (the same value stored in `nodes.file`).
    /// Passing an empty slice is a no-op.
    pub fn rebuild_fts_for_files(&mut self, files: &[&str]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let t_fts = std::time::Instant::now();
        // CHUNK to stay under SQLite's bound-parameter limit (SQLITE_MAX_VARIABLE_NUMBER = 32766).
        // A monorepo with >32k changed files on first index (e.g. eliza: 33k+ files) would otherwise
        // blow the `IN (?1, …, ?N)` clause with "variable number must be between ?1 and ?32766".
        // Each chunk runs its own DELETE + INSERT, which is correct: every file's FTS rows are
        // handled in the chunk that contains it.
        const CHUNK: usize = 16_000;
        for chunk in files.chunks(CHUNK) {
            // Build an SQL `IN (?1, ?2, ...)` placeholder list for this chunk.
            // File paths are data — never interpolated as SQL identifiers, only as bound params.
            let placeholders: String = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");

            // Step 1: delete stale FTS rows for this chunk's files in one statement. FTS rows are
            // keyed by `rowid = nodes.symbol` (#420), so this is one rowid lookup per node of the
            // chunk's files, not a scan of the whole FTS table (every co-located repo included).
            // `prepare` (not `prepare_cached`) because the SQL length varies with the chunk size.
            let del_sql = format!(
                "DELETE FROM nodes_fts WHERE rowid IN \
                 (SELECT n.symbol FROM nodes n WHERE n.file IN ({placeholders}))"
            );
            let mut del_stmt = self.conn.prepare(&del_sql).map_err(st)?;
            for (i, f) in chunk.iter().enumerate() {
                del_stmt.raw_bind_parameter(i + 1, *f).map_err(st)?;
            }
            del_stmt.raw_execute().map_err(st)?;

            // Step 2: bulk-insert FTS rows for all nodes that belong to this chunk's files.
            // signature and doc may be NULL in the JSON; COALESCE to empty string for FTS.
            // nodes.symbol is INTEGER; join symbols to get the string sym for FTS.symbol.
            let ins_sql = format!(
                "INSERT INTO nodes_fts(rowid, symbol, name, signature, doc) \
                 SELECT n.symbol, s.sym, n.name, \
                        COALESCE(json_extract(n.data, '$.signature'), ''), \
                        COALESCE(json_extract(n.data, '$.doc'), '') \
                 FROM nodes n \
                 JOIN symbols s ON s.sid = n.symbol \
                 WHERE n.file IN ({placeholders})"
            );
            let mut ins_stmt = self.conn.prepare(&ins_sql).map_err(st)?;
            for (i, f) in chunk.iter().enumerate() {
                ins_stmt.raw_bind_parameter(i + 1, *f).map_err(st)?;
            }
            ins_stmt.raw_execute().map_err(st)?;
        }

        // Emit FTS rebuild duration metric (best-effort).
        {
            let duration_ms = t_fts.elapsed().as_millis() as f64;
            let sink = wicked_estate_observe::init_sink_from_env();
            let resource = wicked_estate_core::observability::Resource::service(
                "wicked_estate_store",
                env!("CARGO_PKG_VERSION"),
            );
            let scope =
                wicked_estate_core::observability::InstrumentationScope::new("wicked_estate.store");
            use wicked_estate_core::observability::*;
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let metric = Metric {
                name: "wicked_estate.store.fts_rebuild_duration_ms".to_string(),
                description: "FTS rebuild duration".to_string(),
                unit: "ms".to_string(),
                data: MetricData::Histogram {
                    data_points: vec![HistogramDataPoint {
                        attributes: vec![],
                        start_time_unix_nano: t,
                        time_unix_nano: t,
                        count: 1,
                        sum: duration_ms,
                        bucket_counts: vec![1],
                        explicit_bounds: vec![],
                    }],
                    temporality: AggregationTemporality::Delta,
                },
            };
            if let Err(e) = sink.export_metrics(&resource, &scope, &[metric]) {
                eprintln!("telemetry: {e}");
            }
        }

        Ok(())
    }
    /// Open an on-disk store (WAL mode), creating the schema if needed.
    ///
    /// `wal_autocheckpoint=512` (pages, ≈2MB at the 4KB default page size) halves SQLite's
    /// default 1000-page threshold: with many `open_readonly` gate-hook subprocesses riding the
    /// WAL, passive auto-checkpoints frequently land while a reader mark blocks full truncation,
    /// so a tighter bound is the backstop that keeps the log from outgrowing the database
    /// between explicit [`checkpoint_truncate`](Self::checkpoint_truncate) calls.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let path = path.as_ref();
        let conn = Connection::open(path).map_err(|e| open_failed(path, e))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; \
             PRAGMA synchronous=NORMAL; \
             PRAGMA auto_vacuum=INCREMENTAL; \
             PRAGMA busy_timeout=30000; \
             PRAGMA wal_autocheckpoint=512; \
             PRAGMA cache_size=-65536; \
             PRAGMA temp_store=MEMORY; \
             PRAGMA mmap_size=268435456;",
        )
        .map_err(st)?;
        conn.execute_batch(SCHEMA).map_err(st)?;
        // Idempotent in-place migrations for DBs created by an older build (e.g. adds the
        // annotations.type column when missing). No-op on fresh DBs.
        migrate_schema(&conn)?;
        stamp_fresh_redaction_epoch(&conn)?;
        migrate_fts_rowids(&conn)?;
        drop_legacy_fts_guard(&conn)?;
        record_writer_version(&conn)?;
        // Read history_enabled flag from meta (absent → OFF, the new default).
        // Old databases that never set this key default to OFF (no history) rather than ON.
        // Callers that want history must pass `--history` (or call set_history_enabled(true)).
        let history_enabled = {
            let v: Option<String> = conn
                .query_row("SELECT v FROM meta WHERE k='history_enabled'", [], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(st)?;
            // Absent → "0" (off). Explicit "1" → on. Anything else → off.
            v.is_some_and(|s| s == "1")
        };
        Ok(Self {
            conn,
            in_batch: false,
            history_enabled,
            guard: std::cell::Cell::new(None),
            fts_batch_verified: false,
            fts_owed: false,
        })
    }

    /// Open an on-disk store from a [`std::path::Path`] — thin delegate to [`Self::open`].
    /// Used by the connection-pool manager, which holds a `PathBuf`.
    pub fn open_file(path: &std::path::Path) -> Result<Self> {
        Self::open(path)
    }

    /// Open an existing on-disk store **read-only** (`SQLITE_OPEN_READONLY`).
    ///
    /// Unlike [`Self::open`], this path skips all WAL/schema DDL — it never writes a byte to
    /// the file, so it is safe to call from a subprocess while the single-writer actor holds the
    /// store open. Use this for gate-hook subprocesses and other read-only consumers (policy
    /// recall, coverage reads) that must not race the actor's write path.
    ///
    /// Returns an error if the file does not already exist (there is no schema to create and
    /// nothing to read anyway).
    pub fn open_readonly(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let path = path.as_ref();
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| open_failed(path, e))?;
        // Tuning only — no schema DDL, no WAL pragma (WAL mode is set on the writer side; a
        // read-only connection rides the existing WAL automatically).
        conn.execute_batch(
            "PRAGMA busy_timeout=5000; \
             PRAGMA cache_size=-65536; \
             PRAGMA temp_store=MEMORY; \
             PRAGMA mmap_size=268435456;",
        )
        .map_err(st)?;
        let history_enabled = {
            let v: Option<String> = conn
                .query_row("SELECT v FROM meta WHERE k='history_enabled'", [], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(st)?;
            v.is_some_and(|s| s == "1")
        };
        Ok(Self {
            conn,
            in_batch: false,
            history_enabled,
            guard: std::cell::Cell::new(None),
            fts_batch_verified: false,
            fts_owed: false,
        })
    }

    /// [`Self::open_readonly`] for a graph whose schema is CURRENT, refused otherwise
    /// (wicked-crew#1497). Readers select columns and rely on FTS state that [`Self::open`]'s
    /// migrations add, so a graph written by an older build answers wrongly or not at all through a
    /// connection that cannot migrate it. The check runs those same migrations on the read-only
    /// connection: each one reads before it writes, so on a current graph they write nothing and
    /// succeed, and on a stale one the first write they attempt fails, which is the answer. A
    /// refused graph is never opened any other way: its owner migrates it on its next write.
    ///
    /// On Unix, a WAL graph is first checked in a way that leaves nothing beside it
    /// (wicked-estate#491, #500, #506):
    /// - a `-wal` that is absent or empty holds no frames: an `immutable` connection reads the
    ///   database file alone and creates nothing;
    /// - a `-wal` with frames and no `-shm`, up to `PRIVATE_CHECK_MAX_BYTES` (1 GiB, as sampled):
    ///   a private copy of the database and its `-wal` is checked in a temp directory
    ///   (`check_private_copy`); the originals are only read.
    ///
    /// A refusal by that first check stands only when the database and its sidecars look the same
    /// (sizes, modification times, the `-shm` there or not) after it as before it. Everything else
    /// goes to the ordinary open: a framed `-wal` beside an existing `-shm`, a larger graph, a
    /// private copy that could not be made or checked, a first check that passed, and a first
    /// refusal the stamps do not confirm. That open can create the sidecars, or reset an existing
    /// `-shm` no one holds, before it refuses an older graph, and a reader of a served graph
    /// updates its read-mark in the `-shm` (ordinary SQLite reader coordination). Known limit
    /// (wicked-estate#508): when no private copy can be made or checked, the ordinary open runs
    /// and can create a `-shm` before refusing: a plain read-only open cannot read a framed `-wal`
    /// without one (`immutable` ignores the `-wal`; `nolock` cannot open it), and the no-lock VFS
    /// (`unix-none`) that keeps the wal-index in memory takes no locks, so it can read a torn state
    /// under a live writer (https://www.sqlite.org/vfs.html). The checks and
    /// the open use the resolved path, where SQLite keeps the sidecars.
    pub fn open_readonly_current(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let path = path.as_ref();
        #[cfg(unix)]
        let resolved = std::fs::canonicalize(path).ok();
        #[cfg(unix)]
        if let Some(real) = resolved.as_deref() {
            let (wal, shm) = (wal_sibling(real), shm_sibling(real));
            let stamp = |p: &std::path::Path| {
                std::fs::metadata(p)
                    .ok()
                    .map(|m| (m.len(), m.modified().ok()))
            };
            let state = || (stamp(real), stamp(wal.as_path()), shm.exists());
            let before = state();
            let db_len = before.0.map_or(0, |(len, _)| len);
            let wal_len = before.1.map_or(0, |(len, _)| len);
            let checked = if !is_wal_format(real) {
                None
            } else if wal_len == 0 {
                let immutable = || -> Result<()> {
                    let conn = Connection::open_with_flags(
                        immutable_uri(real),
                        OpenFlags::SQLITE_OPEN_READ_ONLY
                            | OpenFlags::SQLITE_OPEN_URI
                            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    )
                    .map_err(st)?;
                    check_current(&conn)
                };
                Some(immutable())
            } else if !before.2 && db_len.saturating_add(wal_len) <= PRIVATE_CHECK_MAX_BYTES {
                check_private_copy(real)
            } else {
                None
            };
            if let Some(Err(e)) = checked {
                if state() == before {
                    return Err(e);
                }
            }
        }
        #[cfg(unix)]
        let path = resolved.as_deref().unwrap_or(path);
        let store = Self::open_readonly(path)?;
        check_current(&store.conn)?;
        Ok(store)
    }

    /// Leave an on-disk graph in rollback-journal (DELETE) mode: checkpoint its WAL into the
    /// database, then switch the journal mode (wicked-crew#1497). A reader that may not write the
    /// graph's directory can read a WAL graph only while its `-wal` and `-shm` exist, and SQLite
    /// normally removes both when the last connection closes cleanly; with no `-shm` it would have
    /// to create one, which it cannot there. A DELETE graph needs neither, so the owner calls this
    /// after its last write. Any later writer open switches it back to WAL. Waits up to
    /// 15 s for other connections; an error if the mode did not change.
    pub fn leave_in_delete_journal(path: impl AsRef<std::path::Path>) -> Result<()> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(st)?;
        conn.busy_timeout(std::time::Duration::from_secs(15))
            .map_err(st)?;
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .map_err(st)?;
        // Stepped to its end, so a failed commit of the header change is an error here (query_row
        // would drop it), then read back: the mode a fresh statement reports is the mode that landed.
        {
            let mut stmt = conn.prepare("PRAGMA journal_mode=DELETE").map_err(st)?;
            let mut rows = stmt.query([]).map_err(st)?;
            while rows.next().map_err(st)?.is_some() {}
        }
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .map_err(st)?;
        if mode.eq_ignore_ascii_case("delete") {
            Ok(())
        } else {
            Err(wicked_estate_core::Error::Invalid(format!(
                "the journal mode stayed {mode} (another connection holds the graph)"
            )))
        }
    }

    /// Open an in-memory store (tests, ephemeral use).
    /// history_enabled defaults to false (opt-in, same as on-disk stores).
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(st)?;
        conn.execute_batch(SCHEMA).map_err(st)?;
        migrate_schema(&conn)?;
        stamp_fresh_redaction_epoch(&conn)?;
        migrate_fts_rowids(&conn)?;
        drop_legacy_fts_guard(&conn)?;
        Ok(Self {
            conn,
            in_batch: false,
            history_enabled: false,
            guard: std::cell::Cell::new(None),
            fts_batch_verified: false,
            fts_owed: false,
        })
    }

    /// Run `f` on one read snapshot: every statement it makes sees the database as it was at its
    /// first read, whatever another connection commits meanwhile (wicked-garden#1652: a scope
    /// export and the index markers it is checked against). Inside a caller's own transaction `f`
    /// simply runs in it. A snapshot that cannot be closed is rolled back and reported, so no
    /// later call is left reading it.
    pub fn read_snapshot<R>(&self, f: impl FnOnce(&Self) -> R) -> Result<R> {
        if !self.conn.is_autocommit() {
            return Ok(f(self));
        }
        self.conn.execute_batch("BEGIN DEFERRED").map_err(st)?;
        let r = f(self);
        if let Err(e) = self.conn.execute_batch("COMMIT") {
            self.conn.execute_batch("ROLLBACK").map_err(st)?;
            return Err(st(e));
        }
        Ok(r)
    }

    /// Enable or disable edge-history archival (default: `false`).
    ///
    /// Persists the flag to `meta` so it survives across open/close cycles on on-disk stores.
    /// Pass `true` (via `--history` CLI flag) when edge provenance archival is desired.
    pub fn set_history_enabled(&mut self, on: bool) -> Result<()> {
        self.history_enabled = on;
        self.meta_set("history_enabled", if on { "1" } else { "0" })?;
        Ok(())
    }

    /// All file paths that have a stored digest (i.e. were indexed). Used by the incremental
    /// CLI to detect deleted files (present in `files` but absent from the current directory scan).
    pub fn indexed_files(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT path FROM files").map_err(st)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(st)?);
        }
        Ok(out)
    }

    /// Remove the digest entry for `file` from the `files` table. Called when a file is deleted.
    pub fn remove_file_digest(&mut self, file: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM files WHERE path=?1", params![file])
            .map_err(st)?;
        Ok(())
    }

    /// Invalidate all stored file digests, causing the next `index_path` call to
    /// treat every file as changed and re-extract it. Used by `--force`.
    pub fn clear_file_digests(&mut self) -> Result<()> {
        self.clear_file_digests_under(None)
    }

    /// [`Self::clear_file_digests`] restricted to one repo's path prefix (`"ledger/"`).
    ///
    /// `--force` on ONE repo of a multi-repo graph must not invalidate the others: they would each
    /// re-extract every file on their next run, work the caller did not ask for and cannot see
    /// they triggered. `None` clears the whole table, the single-repo behaviour.
    pub fn clear_file_digests_under(&mut self, prefix: Option<&str>) -> Result<()> {
        match prefix {
            // `substr(path, 1, n) = prefix`, NOT `LIKE` (Copilot on #117). SQLite's LIKE is
            // case-INSENSITIVE for ASCII by default, so `--force --repo alpha` also cleared
            // `Alpha/`'s digests — two DIFFERENT repos, since the guard rightly allows
            // case-variant labels for distinct repos. Forcing one repo would then silently
            // re-extract the other's whole tree: work the caller did not ask for and cannot see
            // they triggered, which is the very thing this function exists to prevent.
            //
            // An exact prefix compare is case-SENSITIVE and needs no wildcard escaping at all —
            // `%` and `_` are literal here, so the previous ESCAPE dance is gone with it.
            Some(p) => self
                .conn
                .execute(
                    "UPDATE files SET digest = '' WHERE substr(path, 1, ?2) = ?1",
                    params![p, i64::try_from(p.chars().count()).unwrap_or(i64::MAX)],
                )
                .map_err(st)?,
            None => self
                .conn
                .execute("UPDATE files SET digest = ''", [])
                .map_err(st)?,
        };
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Brain-consolidation telemetry: access_log + search_misses record/import.
    // The bulk `import_*` paths are the migrator's write surface; the single-row
    // `record_*` paths let a live consumer log telemetry as it happens. Reads
    // (`access_stats`, `search_misses`) mirror wicked-brain's ranking-boost /
    // synonym-suggestion aggregations so the signal stays USABLE post-migration.
    // -----------------------------------------------------------------------

    /// Record ONE access event (an item surfaced by search/recall). `accessed_at` is epoch millis.
    pub fn record_access(
        &mut self,
        item_id: &str,
        session_id: &str,
        accessed_at: i64,
    ) -> Result<()> {
        let item_id = &*wicked_estate_core::redact::scrub(item_id);
        self.conn
            .execute(
                "INSERT INTO access_log(item_id, session_id, accessed_at) VALUES(?1, ?2, ?3)",
                params![item_id, session_id, accessed_at],
            )
            .map_err(st)?;
        Ok(())
    }

    /// Bulk-import access-telemetry rows atomically (the migrator's write path). A SAVEPOINT nests
    /// safely whether or not an outer batch is open. Returns the number of rows written.
    pub fn import_access_log(&mut self, rows: &[AccessRecord]) -> Result<usize> {
        self.conn
            .execute_batch("SAVEPOINT imp_access")
            .map_err(st)?;
        let res = (|| -> Result<()> {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "INSERT INTO access_log(item_id, session_id, accessed_at) VALUES(?1, ?2, ?3)",
                )
                .map_err(st)?;
            for r in rows {
                let item_id = wicked_estate_core::redact::scrub(&r.item_id);
                stmt.execute(params![&*item_id, r.session_id, r.accessed_at])
                    .map_err(st)?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.conn.execute_batch("RELEASE imp_access").map_err(st)?;
                Ok(rows.len())
            }
            Err(e) => {
                let _ = self
                    .conn
                    .execute_batch("ROLLBACK TO imp_access; RELEASE imp_access");
                Err(e)
            }
        }
    }

    /// Aggregate access stats for one item: `(total_accesses, distinct_sessions)`. Mirrors
    /// wicked-brain's `access_log` ranking-boost aggregation. Both zero when never accessed.
    pub fn access_stats(&self, item_id: &str) -> Result<(u64, u64)> {
        self.conn
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT session_id) FROM access_log WHERE item_id=?1",
                params![item_id],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .map_err(st)
    }

    /// Bulk-import search-miss rows atomically (the migrator's write path). Returns rows written.
    pub fn import_search_misses(&mut self, rows: &[SearchMissRecord]) -> Result<usize> {
        self.conn.execute_batch("SAVEPOINT imp_miss").map_err(st)?;
        let res = (|| -> Result<()> {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "INSERT INTO search_misses(query, searched_at, session_id) VALUES(?1, ?2, ?3)",
                )
                .map_err(st)?;
            for r in rows {
                let query = wicked_estate_core::redact::scrub(&r.query);
                stmt.execute(params![&*query, r.searched_at, r.session_id])
                    .map_err(st)?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.conn.execute_batch("RELEASE imp_miss").map_err(st)?;
                Ok(rows.len())
            }
            Err(e) => {
                let _ = self
                    .conn
                    .execute_batch("ROLLBACK TO imp_miss; RELEASE imp_miss");
                Err(e)
            }
        }
    }

    /// Read logged search misses, most-recent-first. `since` (epoch millis, inclusive) and `limit`
    /// bound the result. Mirrors wicked-brain's `search_misses` read.
    pub fn search_misses(&self, limit: usize, since: Option<i64>) -> Result<Vec<SearchMissRecord>> {
        // #405: queries logged by an unmigrated store pass the token-shape scrub when served.
        let pending = self.redaction_pending();
        let to_row = |r: &rusqlite::Row<'_>| {
            let mut query = r.get::<_, String>(0)?;
            if pending {
                wicked_estate_core::redact::scrub_string(&mut query);
            }
            Ok(SearchMissRecord {
                query,
                searched_at: r.get::<_, i64>(1)?,
                session_id: r.get::<_, Option<String>>(2)?,
            })
        };
        let mut out = Vec::new();
        match since {
            Some(s) => {
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT query, searched_at, session_id FROM search_misses \
                         WHERE searched_at >= ?1 ORDER BY searched_at DESC LIMIT ?2",
                    )
                    .map_err(st)?;
                let rows = stmt
                    .query_map(params![s, limit as i64], to_row)
                    .map_err(st)?;
                for r in rows {
                    out.push(r.map_err(st)?);
                }
            }
            None => {
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT query, searched_at, session_id FROM search_misses \
                         ORDER BY searched_at DESC LIMIT ?1",
                    )
                    .map_err(st)?;
                let rows = stmt.query_map(params![limit as i64], to_row).map_err(st)?;
                for r in rows {
                    out.push(r.map_err(st)?);
                }
            }
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // W11.2 — Versioned query cache (prior art versioned cache-port pattern).
    // -----------------------------------------------------------------------

    /// Current graph version (integer stored in `meta`).
    fn graph_version(&self) -> Result<i64> {
        let v: String = self
            .conn
            .query_row("SELECT v FROM meta WHERE k='graph_version'", [], |r| {
                r.get(0)
            })
            .map_err(st)?;
        v.parse::<i64>().map_err(st)
    }

    /// Return the cached value for `key` only if it was stored at the current graph version.
    /// Returns `None` when the key is absent or was stored at a prior version.
    pub fn cache_get(&self, key: &str) -> Result<Option<String>> {
        // #405: a cached answer of an unmigrated store may carry secret text.
        if self.redaction_pending() {
            return Ok(None);
        }
        let ver = self.graph_version()?;
        let value: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM cache WHERE key=?1 AND version=?2",
                params![key, ver],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        Ok(value)
    }

    /// Store `value` for `key` at the current graph version.
    pub fn cache_put(&mut self, key: &str, value: &str) -> Result<()> {
        let value = &*wicked_estate_core::redact::scrub(value);
        let ver = self.graph_version()?;
        self.conn
            .execute(
                "INSERT INTO cache(key, version, value) VALUES(?1, ?2, ?3)
                 ON CONFLICT(key, version) DO UPDATE SET value=excluded.value",
                params![key, ver, value],
            )
            .map_err(st)?;
        Ok(())
    }

    /// Increment the graph version. All cache entries stored at prior versions become stale
    /// (cache_get will return None for them) without requiring a DELETE sweep.
    pub fn bump_version(&mut self) -> Result<()> {
        self.conn
            .execute(
                "UPDATE meta SET v=CAST(CAST(v AS INTEGER)+1 AS TEXT) WHERE k='graph_version'",
                [],
            )
            .map_err(st)?;
        Ok(())
    }

    /// Read an arbitrary string value from the `meta` table.
    /// Returns `None` when the key is absent.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let val: Option<String> = self
            .conn
            .query_row("SELECT v FROM meta WHERE k=?1", params![key], |r| r.get(0))
            .optional()
            .map_err(st)?;
        Ok(val)
    }

    /// Write an arbitrary string value to the `meta` table (insert or replace).
    pub fn meta_set(&mut self, key: &str, value: &str) -> Result<()> {
        let value = &*wicked_estate_core::redact::scrub(value);
        self.conn
            .execute(
                "INSERT INTO meta(k, v) VALUES(?1, ?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
                params![key, value],
            )
            .map_err(st)?;
        Ok(())
    }

    /// Returns a stable hex fingerprint for the named symbol.
    /// The fingerprint covers: string SymbolId + name + kind + file + signature (if any).
    /// Returns None if the symbol is not indexed.
    pub fn node_fingerprint(&self, symbol: &SymbolId) -> Result<Option<String>> {
        let row: Option<(String, String, String, String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT s.sym, n.name, n.kind, n.file, json_extract(n.data, '$.signature')
                 FROM nodes n
                 JOIN symbols s ON s.sid = n.symbol
                 WHERE s.sym = ?1",
                rusqlite::params![symbol.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(st)?;
        let Some((sym_str, name, kind, file, sig)) = row else {
            return Ok(None);
        };
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        sym_str.hash(&mut h);
        name.hash(&mut h);
        kind.hash(&mut h);
        file.hash(&mut h);
        sig.unwrap_or_default().hash(&mut h);
        Ok(Some(format!("{:016x}", h.finish())))
    }

    /// Returns all nodes whose `file` column matches `file`.
    pub fn nodes_in_file(&self, file: &str) -> Result<Vec<wicked_estate_core::Node>> {
        let mut stmt = self
            .conn
            .prepare("SELECT data FROM nodes WHERE file = ?1")
            .map_err(st)?;
        let rows = stmt
            .query_map(rusqlite::params![file], |r| r.get::<_, String>(0))
            .map_err(st)?
            .filter_map(|r| r.ok())
            .filter_map(|json| serde_json::from_str::<wicked_estate_core::Node>(&json).ok())
            .map(|n| self.serve_node(n))
            .collect();
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Annotation store — `find_by_annotation` only (the remaining inherent helper).
    //
    // The typed annotation API lives entirely on the GraphRead/GraphWrite trait
    // impls below (`annotate` / `annotations` / `annotations_by_type` /
    // `delete_annotations`). The CLI calls those directly; the old default-typed
    // shims (`annotate_node` / `get_annotations` / `delete_annotation`) are RETIRED.
    // `find_by_annotation` stays — it queries by key/value (not type) and powers
    // `nodes --annotated-with`, which the trait does not express.
    // -----------------------------------------------------------------------

    /// Return all nodes that have at least one annotation matching `key` and
    /// optionally `value`. Nodes are returned in name order; each node appears
    /// at most once regardless of how many annotations match. (Inherent — CLI
    /// `nodes --annotated-with`; not on the trait, queries by key/value not type.)
    pub fn find_by_annotation(
        &self,
        key: &str,
        value: Option<&str>,
    ) -> Result<Vec<wicked_estate_core::Node>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT n.data
                 FROM nodes n
                 JOIN annotations a ON a.node_sym = n.symbol
                 WHERE a.key = ?1
                   AND (?2 IS NULL OR a.value = ?2)
                 ORDER BY n.name",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(rusqlite::params![key, value], |r| r.get::<_, String>(0))
            .map_err(st)?;
        let mut nodes = Vec::new();
        for row in rows {
            let data = row.map_err(st)?;
            if let Ok(node) = serde_json::from_str::<wicked_estate_core::Node>(&data) {
                nodes.push(self.serve_node(node));
            }
        }
        Ok(nodes)
    }

    // -----------------------------------------------------------------------
    // W5.2 — Vector embeddings store (inherent, not on the trait).
    //
    // These are intentionally NOT on GraphRead/GraphWrite: the trait is
    // object-safe and designed for graph topology; vector search is an
    // optional sidecar used through concrete types or the VectorStore helper
    // in wicked-estate-retrieve.  The pattern mirrors set_file_content/cache_get above.
    //
    // Storage: vec is packed little-endian f32 bytes (dim * 4 bytes).
    // Brute-force cosine similarity over all stored vectors.  An ANN index
    // (HNSW or similar) is a future optimisation; brute-force is correct
    // and sufficient for local-first scale (≤100k symbols).
    // -----------------------------------------------------------------------

    /// Store (or replace) the embedding vector for `symbol`.
    ///
    /// `vec` must be non-empty; the dimensionality is inferred from `vec.len()`.
    pub fn set_embedding(&mut self, symbol: &SymbolId, vec: &[f32]) -> Result<()> {
        if vec.is_empty() {
            return Err(Error::Invalid("embedding vector must be non-empty".into()));
        }
        let dim = vec.len() as i64;
        // Pack f32 → little-endian bytes.
        let blob: Vec<u8> = vec.iter().flat_map(|f| f.to_le_bytes()).collect();
        self.conn
            .execute(
                "INSERT INTO embeddings(symbol, dim, vec) VALUES(?1, ?2, ?3)
                 ON CONFLICT(symbol) DO UPDATE SET dim=excluded.dim, vec=excluded.vec",
                params![symbol.0, dim, blob],
            )
            .map_err(st)?;
        Ok(())
    }

    /// Abort the batch [`begin_batch`](GraphWrite::begin_batch) opened: every write since then is
    /// discarded. A no-op when no batch is open, or when SQLite already rolled the transaction back
    /// itself (some errors, e.g. `SQLITE_FULL`, end it). A caller that writes one logical unit
    /// inside a batch calls this on any error, so a later `commit_batch` never commits half of it
    /// (the knowledge store's whole-generation `replace_source`).
    pub fn rollback_batch(&mut self) -> Result<()> {
        if !self.in_batch {
            return Ok(());
        }
        self.in_batch = false;
        self.fts_owed = false;
        if self.conn.is_autocommit() {
            return Ok(());
        }
        self.conn.execute_batch("ROLLBACK").map_err(st)
    }

    /// SQLite's `PRAGMA data_version` on this connection: it changes whenever ANOTHER connection
    /// (another process, or another handle on the same file) commits to the database. A reader
    /// that reads it before and after a multi-step read knows whether a writer committed in
    /// between (the knowledge plane's `neighbors` retries then; DES-PM-001 §3.4).
    pub fn data_version(&self) -> Result<u64> {
        self.conn
            .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
            .map(|v| v as u64)
            .map_err(st)
    }

    /// Hard-delete nodes by id, plus their FTS rows, embeddings, and incident edges (both
    /// directions). Returns the number of node rows removed. Used for right-to-erasure (the memory
    /// layer computes the in-scope, memory-kind ids and calls this — see `wicked-memory` `erase`).
    /// Unlike `remove_file`, this does NOT archive to edge_history (erasure is a true delete).
    pub fn remove_nodes(&mut self, ids: &[SymbolId]) -> Result<usize> {
        // Atomic: all deletes commit together or none. A SAVEPOINT (not BEGIN) nests safely whether
        // or not an outer transaction/batch is already open.
        self.conn.execute_batch("SAVEPOINT rm_nodes").map_err(st)?;
        match self.remove_nodes_inner(ids) {
            Ok(n) => {
                self.conn.execute_batch("RELEASE rm_nodes").map_err(st)?;
                Ok(n)
            }
            Err(e) => {
                let _ = self
                    .conn
                    .execute_batch("ROLLBACK TO rm_nodes; RELEASE rm_nodes");
                Err(e)
            }
        }
    }

    fn remove_nodes_inner(&self, ids: &[SymbolId]) -> Result<usize> {
        let mut removed = 0usize;
        for id in ids {
            let s = &id.0;
            removed += self
                .conn
                .execute(
                    "DELETE FROM nodes WHERE symbol IN (SELECT sid FROM symbols WHERE sym=?1)",
                    params![s],
                )
                .map_err(st)?;
            // Erasure removes the symbol's whole contribution record too (wicked-estate#152) —
            // a lingering row would resurrect the node's file provenance on a later re-add.
            self.conn
                .execute(
                    "DELETE FROM node_files WHERE symbol IN (SELECT sid FROM symbols WHERE sym=?1)",
                    params![s],
                )
                .map_err(st)?;
            // Keyed by rowid = sid (#420): a lookup, not a scan of the whole FTS table.
            self.conn
                .execute(
                    "DELETE FROM nodes_fts WHERE rowid IN (SELECT sid FROM symbols WHERE sym=?1)",
                    params![s],
                )
                .map_err(st)?;
            self.conn
                .execute("DELETE FROM embeddings WHERE symbol=?1", params![s])
                .map_err(st)?;
            // edges.source/target are INTEGER sids (interned), NOT the string id — resolve via the
            // symbols table, else incident edges would leak after erasure.
            self.conn
                .execute(
                    "DELETE FROM edges WHERE source IN (SELECT sid FROM symbols WHERE sym=?1) \
                        OR target IN (SELECT sid FROM symbols WHERE sym=?1)",
                    params![s],
                )
                .map_err(st)?;
            // TS-S2A: erasure is total — support facts and base contributions naming the symbol
            // go too (support is otherwise never deleted outside `replace_edge_supports`).
            for table in ["edge_supports", "edge_base", "edge_files"] {
                self.conn
                    .execute(
                        &format!(
                            "DELETE FROM {table} WHERE source IN (SELECT sid FROM symbols WHERE sym=?1) \
                                OR target IN (SELECT sid FROM symbols WHERE sym=?1)"
                        ),
                        params![s],
                    )
                    .map_err(st)?;
            }
        }
        Ok(removed)
    }

    /// Retrieve the stored embedding vector for `symbol`, or `None` if absent.
    pub fn embedding(&self, symbol: &SymbolId) -> Result<Option<Vec<f32>>> {
        let row: Option<(i64, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT dim, vec FROM embeddings WHERE symbol=?1",
                params![symbol.0],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .optional()
            .map_err(st)?;
        match row {
            None => Ok(None),
            Some((dim, blob)) => {
                let expected = dim as usize * 4;
                if blob.len() != expected {
                    return Err(Error::Storage(format!(
                        "embedding blob length mismatch: expected {expected}, got {}",
                        blob.len()
                    )));
                }
                let vec: Vec<f32> = blob
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .collect();
                Ok(Some(vec))
            }
        }
    }

    /// Find the `k` nearest symbols to `query` by cosine similarity (brute-force).
    ///
    /// Returns `(SymbolId, cosine_similarity)` pairs sorted descending (highest similarity
    /// first).  Symbols whose stored dimensionality does not match `query.len()` are silently
    /// skipped so a mixed-dimension store does not panic.  Ties are broken by `SymbolId`
    /// lexicographic order for deterministic output.
    ///
    /// Time complexity: O(n × d) where n = number of stored embeddings, d = dimension.
    /// An ANN index (HNSW) is a future optimisation task — track it in WAVE-PLAN W5.2.
    pub fn nearest(&self, query: &[f32], k: usize) -> Result<Vec<(SymbolId, f32)>> {
        if query.is_empty() || k == 0 {
            return Ok(vec![]);
        }
        // Pre-compute the L2 norm of the query vector once.
        let q_norm = l2_norm(query);
        if q_norm == 0.0 {
            return Ok(vec![]);
        }

        // Pull all embeddings from SQLite and score in Rust.  For large corpora a
        // materialised ANN index would replace this scan; see WAVE-PLAN W5.2.
        let mut stmt = self
            .conn
            .prepare("SELECT symbol, dim, vec FROM embeddings")
            .map_err(st)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })
            .map_err(st)?;

        let dim = query.len();
        let mut scored: Vec<(SymbolId, f32)> = Vec::new();

        for row in rows {
            let (sym_str, stored_dim, blob) = row.map_err(st)?;
            if stored_dim as usize != dim {
                continue; // dimension mismatch — skip gracefully
            }
            if blob.len() != dim * 4 {
                continue; // corrupt blob — skip gracefully
            }
            let stored: Vec<f32> = blob
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            let sim = cosine_similarity(query, &stored, q_norm);
            scored.push((SymbolId(sym_str), sim));
        }

        // Sort: descending similarity, then ascending SymbolId for ties (deterministic).
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.0.cmp(&b.0.0))
        });
        scored.truncate(k);
        Ok(scored)
    }

    /// Return every stored `(symbol, embedding)` pair. Order is unspecified.
    ///
    /// Decodes each little-endian `f32` blob exactly as [`nearest`](Self::nearest) does. Rows whose
    /// blob length disagrees with the stored `dim` are skipped (corrupt). Hands back the full
    /// vector set for analyses that operate over *all* embeddings (semantic clustering) without
    /// issuing N point queries. O(n·d) over the `embeddings` table.
    pub fn all_embeddings(&self) -> Result<Vec<(SymbolId, Vec<f32>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT symbol, dim, vec FROM embeddings")
            .map_err(st)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })
            .map_err(st)?;
        let mut out: Vec<(SymbolId, Vec<f32>)> = Vec::new();
        for row in rows {
            let (sym_str, stored_dim, blob) = row.map_err(st)?;
            let dim = stored_dim as usize;
            if blob.len() != dim * 4 {
                continue; // corrupt blob — skip gracefully
            }
            let stored: Vec<f32> = blob
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            out.push((SymbolId(sym_str), stored));
        }
        Ok(out)
    }

    /// The number of rows in `embeddings`, corrupt ones included: a whole-store copy (`wicked-estate
    /// migrate`) compares it with [`all_embeddings`](Self::all_embeddings), which skips those.
    pub fn embedding_rows(&self) -> Result<u64> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))
            .map_err(st)?;
        Ok(n as u64)
    }

    /// Every id that had a node and has none now, with its epoch (`symbols.gen`): the store's
    /// deleted ids. A node re-created under one bumps past that epoch, so cross-edges stamped for
    /// the deleted node stay stale; a whole-store copy (`wicked-estate migrate`) carries them.
    pub fn deleted_symbol_gens(&self) -> Result<Vec<(SymbolId, u64)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.sym, s.gen FROM symbols s WHERE s.had_node = 1 \
                 AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.symbol = s.sid) ORDER BY s.sym",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(st)?;
        rows.map(|r| r.map(|(s, g)| (SymbolId(s), g as u64)).map_err(st))
            .collect()
    }

    /// Compact the store: prune dangling edges, stale cache rows, orphan embeddings and content,
    /// edge-history beyond the 20-row-per-file retention window, then checkpoint the WAL and VACUUM.
    ///
    /// This is an **inherent** method (not on the trait) so the CLI can open a concrete
    /// `SqliteStore` and call it directly.  It is intentionally not on `GraphWrite` — compact
    /// is an operational / DBA-style operation, not part of the core graph mutation contract.
    pub fn compact(&mut self) -> Result<CompactStats> {
        // (1) prune dangling edges (reuses the GraphWrite impl).
        let dangling_edges = self.prune_dangling_edges()?;

        // (2) prune stale cache rows: version < current graph_version.
        let ver = self.graph_version()?;
        let stale_cache_rows = self
            .conn
            .execute("DELETE FROM cache WHERE version < ?1", params![ver])
            .map_err(st)?;

        // (3) orphan embeddings: symbol (TEXT) not referenced by any interned node.
        // embeddings.symbol is TEXT (the string sym); nodes.symbol is INTEGER (sid).
        // We join through the symbols table: an embedding is live when its sym exists in
        // symbols AND that sym's sid is present in nodes.
        let orphan_embeddings = self
            .conn
            .execute(
                "DELETE FROM embeddings \
                 WHERE symbol NOT IN ( \
                   SELECT s.sym FROM nodes n JOIN symbols s ON s.sid = n.symbol \
                 )",
                [],
            )
            .map_err(st)?;

        // (3b) orphan contribution rows: symbol no longer a live node (wicked-estate#152).
        // remove_file / remove_nodes keep the two tables in lockstep; this is belt-and-braces
        // for rows stranded by out-of-band writes, uncounted (same policy as the WAL step).
        self.conn
            .execute(
                "DELETE FROM node_files WHERE symbol NOT IN (SELECT symbol FROM nodes)",
                [],
            )
            .map_err(st)?;

        // (4) orphan content: git_sha not referenced by any files row AND not referenced by
        //     any edge_history row (history preserves old content until the history itself is pruned).
        let orphan_content = self
            .conn
            .execute(
                "DELETE FROM content \
                 WHERE git_sha NOT IN (SELECT git_sha FROM files WHERE git_sha IS NOT NULL) \
                   AND git_sha NOT IN (SELECT DISTINCT git_sha FROM edge_history WHERE git_sha != '')",
                [],
            )
            .map_err(st)?;

        // (5) edge_history retention: keep the newest 20 rows per file; delete older ones.
        //     We identify the cut-off archived_seq per file and delete everything below it.
        let history_rows_pruned = self
            .conn
            .execute(
                "DELETE FROM edge_history \
                 WHERE archived_seq NOT IN ( \
                   SELECT archived_seq FROM edge_history h2 \
                   WHERE h2.file = edge_history.file \
                   ORDER BY archived_seq DESC \
                   LIMIT 20 \
                 )",
                [],
            )
            .map_err(st)?;

        // (6) SQLite-specific: checkpoint WAL then VACUUM to reclaim disk space.
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")
            .map_err(st)?;

        Ok(CompactStats {
            dangling_edges,
            stale_cache_rows,
            orphan_embeddings,
            orphan_content,
            history_rows_pruned,
        })
    }

    /// Clean a code-graph store written before the current secret-redaction policy (#405,
    /// DES-S7 §5 "Existing databases"). In ONE write transaction:
    ///
    /// 1. every stored file text (current and `edge_history` versions) is re-redacted with
    ///    `redact_file(path, text)` (the same pure function the indexer applies before parsing)
    ///    and re-keyed by the blob sha of the masked text; the old blobs are deleted;
    /// 2. each node of a rewritten file gets the masked slice of its signature, and every node,
    ///    edge, support fact, unresolved ref, annotation, semantic note, telemetry row and meta
    ///    value passes the token-shape scrub;
    /// 3. the query cache and the per-file call-ref records are dropped and every file digest is
    ///    cleared, so the next `index` re-extracts every file from masked text;
    /// 4. the full-text index is dropped and rebuilt from the cleaned nodes (no old segment
    ///    survives; rows keyed by sid, #420), and the redaction epoch + rules digest are recorded.
    ///
    /// Then (outside the transaction) the WAL is checkpointed with TRUNCATE and the file is
    /// `VACUUM`ed, so freed pages that held old text are not left in the database file. The
    /// report carries counts only, never values. Copies and backups of the file made before are
    /// outside its reach.
    pub fn migrate_redaction(
        &mut self,
        redact_file: &dyn Fn(&str, &str) -> String,
        rules_digest: &str,
    ) -> Result<RedactionReport> {
        use wicked_estate_core::redact as r;
        if self.in_batch {
            return Err(Error::Invalid(
                "migrate_redaction inside an open batch".into(),
            ));
        }
        let mut rep = RedactionReport::default();
        self.conn.execute_batch("BEGIN IMMEDIATE").map_err(st)?;
        let res = (|| -> Result<()> {
            // (1) current file texts.
            let files: Vec<(String, String)> = {
                let mut q = self
                    .conn
                    .prepare("SELECT path, git_sha FROM files WHERE git_sha IS NOT NULL AND git_sha != ''")
                    .map_err(st)?;
                q.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .map_err(st)?
                    .collect::<std::result::Result<_, _>>()
                    .map_err(st)?
            };
            let mut with_text: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (path, sha) in &files {
                let Some(text) = self.raw_content(sha)? else {
                    continue;
                };
                with_text.insert(path.clone());
                let red = redact_file(path, &text);
                rep.nodes_rewritten += self.migrate_file_nodes(path, &text, &red)?;
                if red != text {
                    let new_sha = self.put_raw_content(&red)?;
                    self.conn
                        .execute(
                            "UPDATE files SET git_sha=?2 WHERE path=?1",
                            params![path, new_sha],
                        )
                        .map_err(st)?;
                    rep.files_rewritten += 1;
                }
            }
            // (1b) archived versions referenced by edge history.
            let hist: Vec<(String, String)> = {
                let mut q = self
                    .conn
                    .prepare("SELECT DISTINCT git_sha, file FROM edge_history WHERE git_sha != ''")
                    .map_err(st)?;
                q.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .map_err(st)?
                    .collect::<std::result::Result<_, _>>()
                    .map_err(st)?
            };
            for (sha, file) in &hist {
                let Some(text) = self.raw_content(sha)? else {
                    continue;
                };
                let red = redact_file(file, &text);
                if red != text {
                    let new_sha = self.put_raw_content(&red)?;
                    self.conn
                        .execute(
                            "UPDATE edge_history SET git_sha=?3 WHERE git_sha=?1 AND file=?2",
                            params![sha, file, new_sha],
                        )
                        .map_err(st)?;
                    rep.files_rewritten += 1;
                }
            }
            // Blobs no file or history row references any more (the pre-redaction texts, and any
            // orphan an older build left behind).
            rep.blobs_dropped = self
                .conn
                .execute(
                    "DELETE FROM content WHERE git_sha NOT IN \
                       (SELECT git_sha FROM files WHERE git_sha IS NOT NULL) \
                     AND git_sha NOT IN (SELECT git_sha FROM edge_history)",
                    [],
                )
                .map_err(st)?;
            // (1c) nodes of an indexed file whose text is missing or not decodable: their
            // signature and doc cannot be re-sliced from masked text, so they are dropped (the
            // next index re-derives them).
            let all_files: std::collections::HashSet<String> = {
                let mut q = self.conn.prepare("SELECT path FROM files").map_err(st)?;
                q.query_map([], |row| row.get(0))
                    .map_err(st)?
                    .collect::<std::result::Result<_, _>>()
                    .map_err(st)?
            };
            for path in all_files.difference(&with_text) {
                rep.nodes_rewritten += self.drop_node_text(path)?;
            }
            // (2) token-shape scrub over every other free-text column, identity strings included
            // (`symbols.sym`, `nodes.name`): the scrub is deterministic, so every copy of an id
            // (the symbols row, serialized ids in node/edge JSON, embeddings) masks identically.
            rep.rows_scrubbed += self.scrub_redaction_columns()?;
            // (3) derived records re-derive from masked text on the next index.
            self.conn
                .execute_batch(
                    "DELETE FROM cache; DELETE FROM file_call_refs; UPDATE files SET digest = '';",
                )
                .map_err(st)?;
            rep.files_marked = files.len();
            // (4) the full-text index, rebuilt from the cleaned nodes, keyed by sid (#420). The
            // table is dropped and re-created, so no old segment keeps an old term.
            rebuild_fts_all(&self.conn)?;
            self.meta_set(r::REDACTION_EPOCH_KEY, &r::REDACTION_EPOCH.to_string())?;
            self.meta_set("redaction_rules", rules_digest)?;
            // Cleared only when the physical cleanup below completes.
            self.meta_set(REDACTION_CLEANUP_KEY, "1")?;
            Ok(())
        })();
        match res {
            Ok(()) => self.conn.execute_batch("COMMIT").map_err(st)?,
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        self.reset_redaction_guard();
        rep.wal_truncated = self.finish_redaction_cleanup()?;
        Ok(rep)
    }

    /// Explicitly clean memory/knowledge text in one transaction, then remove old DB/WAL pages.
    /// Callers select this migration only for stores without a code graph.
    pub fn migrate_text_redaction(&mut self) -> Result<RedactionReport> {
        use wicked_estate_core::redact as r;
        if self.in_batch {
            return Err(Error::Invalid(
                "migrate_text_redaction inside an open batch".into(),
            ));
        }
        let mut rep = RedactionReport::default();
        self.conn.execute_batch("BEGIN IMMEDIATE").map_err(st)?;
        let result = (|| -> Result<()> {
            for (table, key) in [("nodes", "symbol"), ("node_files", "rowid")] {
                let rows: Vec<(i64, String)> = {
                    let mut q = self
                        .conn
                        .prepare(&format!("SELECT {key}, data FROM {table}"))
                        .map_err(st)?;
                    q.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                        .map_err(st)?
                        .collect::<std::result::Result<_, _>>()
                        .map_err(st)?
                };
                for (id, data) in rows {
                    let node: Node = serde_json::from_str(&data)?;
                    let Some(redacted) = r::redact_text_node(&node) else {
                        continue;
                    };
                    let data = serde_json::to_string(&redacted)?;
                    if table == "nodes" {
                        self.conn
                            .execute(
                                "UPDATE nodes SET name=?2, data=?3 WHERE symbol=?1",
                                params![id, redacted.name, data],
                            )
                            .map_err(st)?;
                    } else {
                        self.conn
                            .execute(
                                "UPDATE node_files SET data=?2 WHERE rowid=?1",
                                params![id, data],
                            )
                            .map_err(st)?;
                    }
                    rep.nodes_rewritten += 1;
                }
            }
            rep.rows_scrubbed += self.scrub_redaction_columns()?;
            rebuild_fts_all(&self.conn)?;
            self.meta_set(
                r::TEXT_REDACTION_EPOCH_KEY,
                &r::TEXT_REDACTION_EPOCH.to_string(),
            )?;
            self.meta_set(REDACTION_CLEANUP_KEY, "1")?;
            Ok(())
        })();
        match result {
            Ok(()) => self.conn.execute_batch("COMMIT").map_err(st)?,
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        rep.wal_truncated = self.finish_redaction_cleanup()?;
        Ok(rep)
    }

    /// The token-shape backstop over all persisted text columns, shared by both migrations.
    fn scrub_redaction_columns(&mut self) -> Result<usize> {
        let mut rows_scrubbed = 0;
        for (table, col) in [
            ("symbols", "sym"),
            ("nodes", "name"),
            ("embeddings", "symbol"),
            ("nodes", "requirement_validated_by"),
            ("annotations", "type"),
            ("annotations", "source_type"),
            ("annotations", "extraction_method"),
            ("search_misses", "session_id"),
            ("access_log", "session_id"),
            ("nodes", "data"),
            ("nodes", "description"),
            ("nodes", "requirement"),
            ("node_files", "data"),
            ("edges", "data"),
            ("edge_base", "data"),
            ("edge_files", "data"),
            ("edge_supports", "data"),
            ("edge_supports", "fact_id"),
            ("edge_history", "edge_json"),
            ("unresolved_refs", "raw_name"),
            ("annotations", "key"),
            ("annotations", "value"),
            ("annotations", "provenance"),
            ("annotations", "author"),
            ("search_misses", "query"),
            ("access_log", "item_id"),
            ("changes", "target"),
            ("meta", "v"),
        ] {
            rows_scrubbed += self.scrub_column(table, col, &wicked_estate_core::redact::scrub)?;
        }
        Ok(rows_scrubbed)
    }

    /// The physical half of a redaction migration: fold the WAL into the main file, rebuild the
    /// file (`VACUUM`, so freed pages that held old text are gone), fold again. Clears
    /// [`REDACTION_CLEANUP_KEY`] only when both checkpoints truncated the WAL; returns whether
    /// they did. A live reader blocks truncation: run it again when the store is idle.
    pub fn finish_redaction_cleanup(&mut self) -> Result<bool> {
        let first = self.checkpoint_truncate()?;
        self.conn.execute_batch("VACUUM").map_err(st)?;
        let last = self.checkpoint_truncate()?;
        if first.busy || last.busy {
            return Ok(false);
        }
        self.conn
            .execute(
                "DELETE FROM meta WHERE k=?1",
                params![REDACTION_CLEANUP_KEY],
            )
            .map_err(st)?;
        Ok(!self.checkpoint_truncate()?.busy)
    }

    /// True when a redaction migration committed but its physical cleanup has not completed.
    pub fn redaction_cleanup_pending(&self) -> bool {
        self.meta_value(REDACTION_CLEANUP_KEY).is_some()
    }

    /// Drop the signature and doc of every node and contribution record of `path` (their text
    /// cannot be re-derived from masked content). Returns rows rewritten.
    fn drop_node_text(&mut self, path: &str) -> Result<usize> {
        let mut n = 0;
        for (table, key) in [("nodes", "symbol"), ("node_files", "rowid")] {
            let rows: Vec<(i64, String)> = {
                let mut q = self
                    .conn
                    .prepare(&format!("SELECT {key}, data FROM {table} WHERE file=?1"))
                    .map_err(st)?;
                q.query_map(params![path], |row| Ok((row.get(0)?, row.get(1)?)))
                    .map_err(st)?
                    .collect::<std::result::Result<_, _>>()
                    .map_err(st)?
            };
            for (id, data) in rows {
                let Ok(mut node) = serde_json::from_str::<Node>(&data) else {
                    continue;
                };
                if node.signature.is_none() && node.doc.is_none() {
                    continue;
                }
                node.signature = None;
                node.doc = None;
                let json = serde_json::to_string(&node)?;
                self.conn
                    .execute(
                        &format!("UPDATE {table} SET data=?2 WHERE {key}=?1"),
                        params![id, json],
                    )
                    .map_err(st)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// Decompressed text of one content blob, `None` when absent or not UTF-8.
    fn raw_content(&self, sha: &str) -> Result<Option<String>> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT blob FROM content WHERE git_sha=?1",
                params![sha],
                |row| row.get(0),
            )
            .optional()
            .map_err(st)?;
        Ok(blob
            .and_then(|b| zstd::decode_all(&b[..]).ok())
            .and_then(|b| String::from_utf8(b).ok()))
    }

    /// Store `text` as a content blob keyed by its blob sha; returns the sha.
    fn put_raw_content(&mut self, text: &str) -> Result<String> {
        let sha = git_blob_sha(text);
        let compressed = zstd::encode_all(text.as_bytes(), 3)
            .map_err(|e| Error::Storage(format!("zstd encode: {e}")))?;
        self.conn
            .execute(
                "INSERT OR IGNORE INTO content(git_sha, blob) VALUES(?1, ?2)",
                params![sha, compressed],
            )
            .map_err(st)?;
        Ok(sha)
    }

    /// Rewrite the nodes (and contribution records) of `path` for the masked text: a signature
    /// that is the slice of the original text at the node's start gets the same slice of the
    /// masked text; one that cannot be located is dropped when the file had masks (the next
    /// index re-derives it). Returns the number of rows rewritten.
    fn migrate_file_nodes(&mut self, path: &str, orig: &str, red: &str) -> Result<usize> {
        let mut n = 0;
        for (table, key) in [("nodes", "symbol"), ("node_files", "rowid")] {
            let rows: Vec<(i64, String)> = {
                let mut q = self
                    .conn
                    .prepare(&format!("SELECT {key}, data FROM {table} WHERE file=?1"))
                    .map_err(st)?;
                q.query_map(params![path], |row| Ok((row.get(0)?, row.get(1)?)))
                    .map_err(st)?
                    .collect::<std::result::Result<_, _>>()
                    .map_err(st)?
            };
            for (id, data) in rows {
                let Ok(mut node) = serde_json::from_str::<Node>(&data) else {
                    continue;
                };
                let mut changed = false;
                if let Some(sig) = node.signature.clone() {
                    let start = node.location.span.start_byte as usize;
                    let end = start + sig.len();
                    let located = orig.get(start..end) == Some(sig.as_str());
                    let new_sig = match (located, red.get(start..end)) {
                        (true, Some(masked)) => Some(masked.to_string()),
                        _ if red == orig => Some(sig.clone()),
                        _ => None,
                    };
                    if new_sig.as_deref() != Some(sig.as_str()) {
                        node.signature = new_sig;
                        changed = true;
                    }
                }
                if let Some(s) = wicked_estate_core::redact::scrub_node(&node) {
                    node = s;
                    changed = true;
                }
                if changed {
                    let json = serde_json::to_string(&node)?;
                    self.conn
                        .execute(
                            &format!("UPDATE {table} SET data=?2 WHERE {key}=?1"),
                            params![id, json],
                        )
                        .map_err(st)?;
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    /// Apply `f` to every value of `table.col`, writing back the rows it changed.
    fn scrub_column(
        &mut self,
        table: &str,
        col: &str,
        f: &dyn Fn(&str) -> std::borrow::Cow<'_, str>,
    ) -> Result<usize> {
        // Columns added by later schema versions may be absent from an old file.
        let has_col = self
            .conn
            .query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?1"),
                params![col],
                |r| r.get::<_, i64>(0),
            )
            .map_err(st)?
            > 0;
        if !has_col {
            return Ok(0);
        }
        let rows: Vec<(i64, String)> = {
            let mut q = self
                .conn
                .prepare(&format!(
                    "SELECT rowid, {col} FROM {table} WHERE {col} IS NOT NULL"
                ))
                .map_err(st)?;
            q.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(st)?
                .collect::<std::result::Result<_, _>>()
                .map_err(st)?
        };
        let mut n = 0;
        for (rowid, v) in rows {
            let std::borrow::Cow::Owned(new) = f(&v) else {
                continue;
            };
            let update = format!("UPDATE {table} SET {col}=?2 WHERE rowid=?1");
            match self.conn.execute(&update, params![rowid, new]) {
                Ok(_) => {}
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    if table == "symbols" {
                        // Two ids that differ only inside a masked credential. This one is
                        // dropped with every row that references it (never `OR REPLACE`, which
                        // would orphan them, and never a suffix that serialized copies of the id
                        // would not carry). Every file is re-extracted on the next index, which
                        // mints the one masked id a fresh index of this text has.
                        for sql in [
                            "DELETE FROM nodes WHERE symbol=?1",
                            "DELETE FROM node_files WHERE symbol=?1",
                            "DELETE FROM edges WHERE source=?1 OR target=?1",
                            "DELETE FROM edge_base WHERE source=?1 OR target=?1",
                            "DELETE FROM edge_supports WHERE source=?1 OR target=?1",
                            "DELETE FROM edge_files WHERE source=?1 OR target=?1",
                            "DELETE FROM unresolved_refs WHERE from_sym=?1",
                            "DELETE FROM annotations WHERE node_sym=?1",
                            "DELETE FROM symbols WHERE sid=?1",
                        ] {
                            self.conn.execute(sql, params![rowid]).map_err(st)?;
                        }
                    } else {
                        // The scrubbed twin of this row already exists, so this row is a duplicate
                        // that only differs by the credential: drop it.
                        self.conn
                            .execute(
                                &format!("DELETE FROM {table} WHERE rowid=?1"),
                                params![rowid],
                            )
                            .map_err(st)?;
                    }
                }
                Err(e) => return Err(st(e)),
            }
            n += 1;
        }
        Ok(n)
    }

    /// TRUNCATE-checkpoint the WAL — a strict subset of [`compact`](Self::compact) step (6):
    /// flush committed frames into the main database file and truncate the `-wal` file to zero
    /// bytes, with none of compact's pruning or `VACUUM`. Cheap enough to run on an idle tick,
    /// which is exactly where the single-writer actor calls it (WALs must not outgrow their DBs).
    ///
    /// Two-phase, never blocking:
    /// 1. `PASSIVE` — copies every frame that precedes the oldest live reader mark; by
    ///    definition it never invokes the busy handler, so it always makes progress without
    ///    waiting on anyone.
    /// 2. `TRUNCATE` — completes only when no reader still rides the WAL. The connection's
    ///    `busy_timeout` is temporarily zeroed (and restored before returning) so a concurrent
    ///    [`open_readonly`](Self::open_readonly) holder makes this return `busy: true`
    ///    immediately — the checkpoint defers to a later call — instead of stalling the caller
    ///    for up to the 30s write timeout.
    ///
    /// Like `compact`, this is an **inherent** method (an operational/DBA-style operation), not
    /// part of the `GraphWrite` contract. Readers opened via `open_readonly` are unaffected: a
    /// completed truncate is invisible to them (SQLite re-reads the emptied log transparently;
    /// the 256MB `mmap_size` remap is handled internally).
    pub fn checkpoint_truncate(&mut self) -> Result<WalCheckpointStats> {
        // Remember the caller's busy timeout so it can be restored on every path below.
        let prev_timeout: i64 = self
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .map_err(st)?;
        let outcome = self
            .conn
            .execute_batch("PRAGMA busy_timeout=0;")
            .and_then(|()| {
                // (1) PASSIVE: move what can move without waiting. Its stats are superseded by
                // the TRUNCATE row below, which reports the final WAL state.
                self.conn
                    .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
            })
            .and_then(|()| {
                // (2) TRUNCATE: with the busy handler disabled, a live reader yields a
                // `busy=1` row right away rather than an error or a stall.
                self.conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    })
            });
        // Restore the timeout BEFORE surfacing the checkpoint outcome, so an error can never
        // leave the writer connection with busy-waiting disabled.
        self.conn
            .execute_batch(&format!("PRAGMA busy_timeout={prev_timeout};"))
            .map_err(st)?;
        let (busy, log_frames, checkpointed_frames) = outcome.map_err(st)?;
        // The busy column's documented domain is exactly {0, 1} (0 = the checkpoint ran to
        // completion, 1 = a blocking checkpoint could not complete — SQLITE_BUSY equivalent).
        // The `-1` sentinel applies ONLY to the frame-count columns (a non-WAL database reports
        // `0, -1, -1`: sqlite3_wal_checkpoint_v2 is a harmless SQLITE_OK no-op there), and real
        // checkpoint failures (I/O, misuse) surface as statement ERRORS from the pragma — already
        // propagated as `Err` above — never as row values. Decode `busy` as exactly `== 1` so the
        // domain is explicit in code, not just in the docs; `non_wal_checkpoint_pragma_contract`
        // pins the sentinel shape empirically.
        Ok(WalCheckpointStats {
            busy: busy == 1,
            log_frames,
            checkpointed_frames,
        })
    }

    /// Reclaim free pages accumulated by incremental-vacuum mode back to the OS.
    ///
    /// `PRAGMA auto_vacuum=INCREMENTAL` tracks freed pages in a freelist but does not
    /// automatically return them to the filesystem — you must call `PRAGMA incremental_vacuum`
    /// to do so.  This method runs that PRAGMA with no page limit, reclaiming everything
    /// currently in the freelist.
    ///
    /// If the database was opened with `auto_vacuum=NONE` (mode 0, e.g. an existing DB that
    /// predates the INCREMENTAL setting), the PRAGMA is a documented no-op — no error is
    /// returned in that case.
    pub fn incremental_vacuum(&mut self) -> Result<()> {
        self.conn
            .execute_batch("PRAGMA incremental_vacuum;")
            .map_err(st)
    }

    /// Every parked `Imports` row whose written specifier is relative (`./` / `../`, possibly
    /// quoted) — one kind-scoped SQL pass, relative-spec check in Rust (the quote variants make
    /// a SQL prefix predicate noisy for no gain). Backs the trait method of the same name on
    /// `GraphStoreMutExt` (the indexer's back-fill candidate fetch, wicked-estate#141).
    /// Every parked `imports` reference under `file_prefix`: `(file, raw_name)`. The project
    /// linker's input (X1); backs the `GraphStoreMutExt` method of the same name.
    pub fn parked_import_refs(&self, file_prefix: &str) -> Result<Vec<(String, String)>> {
        let kind_json = serde_json::to_string(&EdgeKind::Imports)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT file, raw_name FROM unresolved_refs \
                 WHERE kind=?1 AND substr(file, 1, ?3) = ?2 ORDER BY file, raw_name",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(
                params![kind_json, file_prefix, file_prefix.len() as i64],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .map_err(st)?;
        rows.collect::<std::result::Result<_, _>>().map_err(st)
    }

    pub fn parked_relative_import_refs(&self) -> Result<Vec<UnresolvedRef>> {
        use wicked_estate_core::{Location, Span};
        // Same on-disk encoding upsert_unresolved_refs writes (serde JSON string, quotes kept).
        let kind_json = serde_json::to_string(&EdgeKind::Imports)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.sym, u.raw_name, u.kind, u.file, u.line, u.start_byte, u.end_byte \
                 FROM unresolved_refs u \
                 JOIN symbols s ON s.sid = u.from_sym \
                 WHERE u.kind=?1",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![kind_json], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            let (from_sym, raw_name, kind_json, file, line, start_byte, end_byte) =
                row.map_err(st)?;
            if !crate::is_relative_import_spec(&raw_name) {
                continue;
            }
            let kind = serde_json::from_str(&kind_json)?;
            // Same reconstruction as unresolved_refs_for_name: persisted site columns only.
            let location = Location::new(
                file,
                Span {
                    start_line: line as u32,
                    start_byte: start_byte as u32,
                    end_byte: end_byte as u32,
                    start_col: 0,
                    end_line: 0,
                    end_col: 0,
                },
            );
            out.push(UnresolvedRef {
                from: SymbolId(from_sym),
                raw_name,
                kind,
                location,
                hints: Default::default(),
            });
        }
        Ok(out)
    }

    /// Delete unresolved rows by persisted site identity (all 7 columns
    /// `upsert_unresolved_refs` writes). A never-interned `from` symbol matches nothing.
    /// Returns rows deleted (a duplicated site loses all its rows). Backs the trait method of
    /// the same name on `GraphStoreMutExt`.
    pub fn delete_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> Result<usize> {
        let mut deleted = 0usize;
        let mut sid_stmt = self
            .conn
            .prepare_cached("SELECT sid FROM symbols WHERE sym=?1")
            .map_err(st)?;
        let mut del_stmt = self
            .conn
            .prepare_cached(
                "DELETE FROM unresolved_refs \
                 WHERE from_sym=?1 AND raw_name=?2 AND kind=?3 AND file=?4 \
                   AND line=?5 AND start_byte=?6 AND end_byte=?7",
            )
            .map_err(st)?;
        for r in refs {
            let sid: Option<i64> = sid_stmt
                .query_row(params![r.from.0], |row| row.get(0))
                .optional()
                .map_err(st)?;
            let Some(sid) = sid else { continue };
            let kind = serde_json::to_string(&r.kind)?;
            deleted += del_stmt
                .execute(params![
                    sid,
                    r.raw_name,
                    kind,
                    r.location.file,
                    r.location.span.start_line as i64,
                    r.location.span.start_byte as i64,
                    r.location.span.end_byte as i64,
                ])
                .map_err(st)?;
        }
        Ok(deleted)
    }

    /// Reachable set from `start` in one direction, via a bounded recursive CTE → {sym: min depth}.
    ///
    /// The CTE traverses edges by INTEGER sid (fast integer comparisons); the start sid is looked
    /// up from the `symbols` table.  Results are resolved back to string SymbolIds by joining
    /// `symbols` at the final SELECT boundary.
    fn cte_reach(
        &self,
        start: &SymbolId,
        dir: Direction,
        spec: &TraversalSpec,
    ) -> Result<(BTreeMap<String, u32>, bool)> {
        // Look up the start symbol's sid.  If not interned yet, nothing can be reachable.
        let start_sid: Option<i64> = self
            .conn
            .query_row(
                "SELECT sid FROM symbols WHERE sym=?1",
                params![start.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        let start_sid = match start_sid {
            Some(s) => s,
            None => return Ok((BTreeMap::new(), false)),
        };

        // (column matched against the frontier, column we advance to)
        let (match_col, advance_col) = match dir {
            Direction::Dependents => ("target", "source"),
            Direction::Dependencies => ("source", "target"),
            Direction::Both => unreachable!("Both handled in traverse()"),
        };
        let kind_filter = if spec.edge_kinds.is_empty() {
            String::new()
        } else {
            let list = spec
                .edge_kinds
                .iter()
                .map(|k| {
                    let s = serde_json::to_string(k).unwrap_or_default();
                    format!("'{}'", s.replace('\'', "''"))
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("AND e.kind IN ({list})")
        };
        // The CTE walks INTEGER sid columns in edges (fast).  The final SELECT resolves
        // sid → sym by joining the symbols table.
        // column names are fixed literals (never user input) → safe to interpolate.
        //
        // The second leg of the compound SELECT is the DEPTH-HORIZON existence probe
        // (wicked-estate#190). `frontier` is the set of nodes whose MIN depth is exactly
        // `max_depth` — precisely the nodes the bounded recursion declined to expand. If any
        // qualifying edge leaves one of them toward a node the walk never visited, the horizon cut
        // the result. `LIMIT 1` makes it an existence test, and `frontier` carries the same
        // `max_nodes` LIMIT so the probe stays bounded by the node budget. The recursion is NOT
        // widened to max_depth+1 and no extra row is returned (bounded-traversal invariant);
        // `walk` is MATERIALIZED so the recursion runs ONCE for both legs.
        let sql = format!(
            "WITH RECURSIVE walk(id, depth) AS (
                 SELECT ?1, 0
                 UNION
                 SELECT e.{advance_col}, walk.depth + 1
                   FROM edges e JOIN walk ON e.{match_col} = walk.id
                  WHERE walk.depth < ?2 AND e.confidence >= ?3 {kind_filter}
             ),
             mins(id, d) AS MATERIALIZED (
                 SELECT walk.id, MIN(walk.depth) FROM walk GROUP BY walk.id
             ),
             frontier(id) AS (SELECT mins.id FROM mins WHERE mins.d = ?2 LIMIT ?4)
             SELECT sym, d, 0 AS horizon FROM (
                 SELECT s.sym AS sym, mins.d AS d
                   FROM mins JOIN symbols s ON s.sid = mins.id
                  WHERE mins.id <> ?1
                  ORDER BY mins.d, s.sym
                  LIMIT ?5)
             UNION ALL
             SELECT '', 0, 1 FROM (
                 SELECT 1 FROM edges e JOIN frontier f ON e.{match_col} = f.id
                  WHERE e.confidence >= ?3 {kind_filter}
                    AND e.{advance_col} NOT IN (SELECT mins.id FROM mins)
                  LIMIT 1)"
        );
        let mut stmt = self.conn.prepare(&sql).map_err(st)?;
        let rows = stmt
            .query_map(
                params![
                    start_sid,
                    spec.max_depth,
                    spec.min_confidence as f64,
                    spec.max_nodes as i64,
                    // #225: the fencepost row — `max_nodes + 1` reached rows mean an overflow.
                    spec.max_nodes as i64 + 1
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as u32,
                        r.get::<_, i64>(2)? != 0,
                    ))
                },
            )
            .map_err(st)?;
        let mut out = BTreeMap::new();
        let mut depth_horizon_reached = false;
        for row in rows {
            let (sym, depth, horizon) = row.map_err(st)?;
            if horizon {
                depth_horizon_reached = true;
            } else {
                out.insert(sym, depth);
            }
        }
        Ok((out, depth_horizon_reached))
    }

    /// Multi-seed bounded reachability — the set-seeded generalization of [`cte_reach`](Self::cte_reach).
    /// Issues exactly ONE recursive CTE regardless of `start_sids.len()` (the seeds form the CTE base
    /// at depth 0), returning {sym → MIN depth from the seed set}, with ALL seeds excluded. The
    /// `start_sids` are DB-derived integers the caller already resolved → safe to inline; never user
    /// input. Empty seeds → empty map. This is what keeps `traverse_multi` query-count independent of
    /// the seed count (DEC-X2 perf gate).
    fn cte_reach_multi(
        &self,
        start_sids: &[i64],
        dir: Direction,
        spec: &TraversalSpec,
    ) -> Result<(BTreeMap<String, u32>, bool)> {
        if start_sids.is_empty() {
            return Ok((BTreeMap::new(), false));
        }
        let (match_col, advance_col) = match dir {
            Direction::Dependents => ("target", "source"),
            Direction::Dependencies => ("source", "target"),
            Direction::Both => unreachable!("Both handled in traverse_multi()"),
        };
        let kind_filter = if spec.edge_kinds.is_empty() {
            String::new()
        } else {
            let list = spec
                .edge_kinds
                .iter()
                .map(|k| {
                    let s = serde_json::to_string(k).unwrap_or_default();
                    format!("'{}'", s.replace('\'', "''"))
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("AND e.kind IN ({list})")
        };
        // Seeds (DB-derived integer sids) form the CTE base at depth 0; the recursive step is
        // identical to `cte_reach`. The final SELECT excludes ALL seeds. `seed_list` is integers we
        // just read from `symbols` (never user input) → safe to interpolate.
        let seed_list = start_sids
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(",");
        // Second leg = the depth-horizon existence probe, identical in rule to `cte_reach`'s
        // (wicked-estate#190): any qualifying edge out of a MIN-depth==max_depth node toward a
        // node the walk never visited. Seeds stay in `mins` for the probe's visited-set test (an
        // edge back to a seed is not a horizon cut) and are excluded only from the returned rows.
        let sql = format!(
            "WITH RECURSIVE walk(id, depth) AS (
                 SELECT sid, 0 FROM symbols WHERE sid IN ({seed_list})
                 UNION
                 SELECT e.{advance_col}, walk.depth + 1
                   FROM edges e JOIN walk ON e.{match_col} = walk.id
                  WHERE walk.depth < ?1 AND e.confidence >= ?2 {kind_filter}
             ),
             mins(id, d) AS MATERIALIZED (
                 SELECT walk.id, MIN(walk.depth) FROM walk GROUP BY walk.id
             ),
             frontier(id) AS (SELECT mins.id FROM mins WHERE mins.d = ?1 LIMIT ?3)
             SELECT sym, d, 0 AS horizon FROM (
                 SELECT s.sym AS sym, mins.d AS d
                   FROM mins JOIN symbols s ON s.sid = mins.id
                  WHERE mins.id NOT IN ({seed_list})
                  ORDER BY mins.d, s.sym
                  LIMIT ?4)
             UNION ALL
             SELECT '', 0, 1 FROM (
                 SELECT 1 FROM edges e JOIN frontier f ON e.{match_col} = f.id
                  WHERE e.confidence >= ?2 {kind_filter}
                    AND e.{advance_col} NOT IN (SELECT mins.id FROM mins)
                  LIMIT 1)"
        );
        let mut stmt = self.conn.prepare(&sql).map_err(st)?;
        let rows = stmt
            .query_map(
                params![
                    spec.max_depth,
                    spec.min_confidence as f64,
                    spec.max_nodes as i64,
                    // #225: the fencepost row.
                    spec.max_nodes as i64 + 1
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as u32,
                        r.get::<_, i64>(2)? != 0,
                    ))
                },
            )
            .map_err(st)?;
        let mut out = BTreeMap::new();
        let mut depth_horizon_reached = false;
        for row in rows {
            let (sym, depth, horizon) = row.map_err(st)?;
            if horizon {
                depth_horizon_reached = true;
            } else {
                out.insert(sym, depth);
            }
        }
        Ok((out, depth_horizon_reached))
    }
}

/// The name-prefix lookup statement (#358, #577). `bounded` = the prefix has a successor (`?2` is
/// the exclusive upper bound, `?3` the limit); otherwise the range is open above (`?2` the limit),
/// which only the empty prefix and a prefix of U+10FFFF characters produce. Two statements, not
/// one with `?2 IS NULL OR …`: SQLite cannot use a bound inside an OR as an index constraint, so
/// that form searched from the lower bound to the end of the index.
fn name_prefix_sql(bounded: bool) -> &'static str {
    if bounded {
        "SELECT n.data FROM nodes n JOIN symbols s ON s.sid = n.symbol \
         WHERE lower(n.name) >= ?1 AND lower(n.name) < ?2 \
         ORDER BY lower(n.name), n.name, s.sym LIMIT ?3"
    } else {
        "SELECT n.data FROM nodes n JOIN symbols s ON s.sid = n.symbol \
         WHERE lower(n.name) >= ?1 \
         ORDER BY lower(n.name), n.name, s.sym LIMIT ?2"
    }
}

/// The smallest string greater than every string that starts with `p` — `p` with its last
/// incrementable code point incremented (surrogates skipped) — or `None` when no such string
/// exists. The exclusive upper bound of an indexed prefix range (#358).
pub(crate) fn prefix_successor(p: &str) -> Option<String> {
    let mut chars: Vec<char> = p.chars().collect();
    while let Some(c) = chars.pop() {
        let mut next = c as u32 + 1;
        if (0xD800..=0xDFFF).contains(&next) {
            next = 0xE000;
        }
        if let Some(n) = char::from_u32(next) {
            chars.push(n);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

/// A public edge key in SQLite's on-disk form: interned `(source sid, target sid, kind JSON)`.
type SidKey = (i64, i64, String);

/// Keep the `max_nodes` nearest reached nodes — by depth, then symbol, so the cut is deterministic
/// and never drops a near node for a far one (#225) — and report whether anything was dropped.
/// The reach CTEs fetch `max_nodes + 1` rows per leg, so a surplus is a real overflow, never a
/// complete walk of exactly `max_nodes` nodes; a `Both` merge can hold up to twice that.
fn cap_by_depth(depths: BTreeMap<String, u32>, max_nodes: usize) -> (BTreeMap<String, u32>, bool) {
    if depths.len() <= max_nodes {
        return (depths, false);
    }
    let mut pairs: Vec<(String, u32)> = depths.into_iter().collect();
    pairs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    pairs.truncate(max_nodes);
    (pairs.into_iter().collect(), true)
}

/// TS-S2A support-plane helpers (contract: `wicked_estate_core::support`). Every helper runs on
/// `self.conn` and therefore inside whatever transaction/savepoint the caller holds.
impl SqliteStore {
    /// The sid of an already-interned symbol, without interning it (reads must not write).
    fn lookup_sid(&self, sym: &str) -> Result<Option<i64>> {
        self.conn
            .query_row("SELECT sid FROM symbols WHERE sym=?1", params![sym], |r| {
                r.get(0)
            })
            .optional()
            .map_err(st)
    }

    /// Whether the support tables exist. Always true after [`Self::open`]/[`Self::in_memory`]
    /// (SCHEMA creates them); false only for a pre-TS-S2A file opened via
    /// [`Self::open_readonly`], which must read as "no support", not fail.
    fn support_tables_present(&self) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master \
                 WHERE type='table' AND name='edge_supports')",
                [],
                |r| r.get(0),
            )
            .map_err(st)
    }

    /// True when any support row exists — the gate that keeps every pre-TS-S2A write path on its
    /// original fast path while the support plane is unused.
    fn any_support(&self) -> Result<bool> {
        self.conn
            .query_row("SELECT EXISTS(SELECT 1 FROM edge_supports)", [], |r| {
                r.get(0)
            })
            .map_err(st)
    }

    fn key_supported(&self, key: &SidKey) -> Result<bool> {
        self.conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM edge_supports \
                 WHERE source=?1 AND target=?2 AND kind=?3)",
            )
            .map_err(st)?
            .query_row(params![key.0, key.1, key.2], |r| r.get(0))
            .map_err(st)
    }

    /// The kept-aside base contribution: the parsed edge and its stored JSON text, so a restore
    /// writes back the exact bytes (a row from an older serializer is not re-serialized).
    fn edge_base_of(&self, key: &SidKey) -> Result<Option<(Edge, String)>> {
        let data: Option<String> = self
            .conn
            .prepare_cached("SELECT data FROM edge_base WHERE source=?1 AND target=?2 AND kind=?3")
            .map_err(st)?
            .query_row(params![key.0, key.1, key.2], |r| r.get(0))
            .optional()
            .map_err(st)?;
        data.map(|d| Ok((serde_json::from_str(&d)?, d))).transpose()
    }

    fn set_edge_base(&self, key: &SidKey, edge: &Edge) -> Result<()> {
        let file = edge
            .location
            .as_ref()
            .map(|l| l.file.as_str())
            .unwrap_or("");
        self.conn
            .prepare_cached(
                "INSERT INTO edge_base(source,target,kind,file,data) VALUES(?1,?2,?3,?4,?5) \
                 ON CONFLICT(source,target,kind) DO UPDATE SET file=excluded.file, data=excluded.data",
            )
            .map_err(st)?
            .execute(params![key.0, key.1, key.2, file, serde_json::to_string(edge)?])
            .map_err(st)?;
        Ok(())
    }

    /// Write (or delete) the public `edges` row for `key` unconditionally — a projection is
    /// authoritative, so the base plane's `>=` rule does not apply to it. `file` is the row's
    /// owning file (see [`Self::reproject`]), `data` its exact JSON.
    fn set_public_edge(&self, key: &SidKey, row: Option<(&Edge, &str, &str)>) -> Result<()> {
        match row {
            Some((e, data, file)) => {
                self.conn
                    .prepare_cached(
                        "INSERT INTO edges(source,target,kind,confidence,file,data,evidence_count) \
                         VALUES(?1,?2,?3,?4,?5,?6,?7) \
                         ON CONFLICT(source,target,kind) DO UPDATE SET \
                           confidence=excluded.confidence, file=excluded.file, data=excluded.data, \
                           evidence_count=excluded.evidence_count",
                    )
                    .map_err(st)?
                    .execute(params![
                        key.0,
                        key.1,
                        key.2,
                        e.confidence.get() as f64,
                        file,
                        data,
                        e.evidence_count as i64
                    ])
                    .map_err(st)?;
            }
            None => {
                self.conn
                    .prepare_cached("DELETE FROM edges WHERE source=?1 AND target=?2 AND kind=?3")
                    .map_err(st)?
                    .execute(params![key.0, key.1, key.2])
                    .map_err(st)?;
            }
        }
        Ok(())
    }

    /// Recompute `key`'s public edge from its base contribution and every owner's facts. With no
    /// support left, the base contribution becomes the plain public edge again (its exact bytes).
    ///
    /// A projected row's `edges.file` is its base contribution's file, or `''` without one — NOT
    /// the representative's location. Support is producer-owned: it must not make `remove_file`
    /// of a fact's site delete the row, nor count as a surviving importer in the shared-Import
    /// keep (which would pin an Import node to a file nothing will ever remove again).
    fn reproject(&self, key: &SidKey) -> Result<()> {
        let facts: Vec<Edge> = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT data FROM edge_supports WHERE source=?1 AND target=?2 AND kind=?3 \
                     ORDER BY producer, snapshot, fact_id",
                )
                .map_err(st)?;
            let rows = stmt
                .query_map(params![key.0, key.1, key.2], |r| r.get::<_, String>(0))
                .map_err(st)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(serde_json::from_str(&row.map_err(st)?)?);
            }
            out
        };
        let base = self.edge_base_of(key)?;
        let base_file = |b: &Edge| {
            b.location
                .as_ref()
                .map(|l| l.file.clone())
                .unwrap_or_default()
        };
        if facts.is_empty() {
            self.conn
                .prepare_cached("DELETE FROM edge_base WHERE source=?1 AND target=?2 AND kind=?3")
                .map_err(st)?
                .execute(params![key.0, key.1, key.2])
                .map_err(st)?;
            return match &base {
                Some((b, raw)) => self.set_public_edge(key, Some((b, raw, &base_file(b)))),
                None => self.set_public_edge(key, None),
            };
        }
        let refs: Vec<&Edge> = facts.iter().collect();
        let file = base.as_ref().map(|(b, _)| base_file(b)).unwrap_or_default();
        match project_edge(base.as_ref().map(|(b, _)| b), &refs) {
            Some(p) => self.set_public_edge(key, Some((&p, &serde_json::to_string(&p)?, &file))),
            None => self.set_public_edge(key, None),
        }
    }

    /// Keys of public `edges` rows matching `predicate` (unaliased columns; `?1` bound to `arg`)
    /// that have support. Captured BEFORE an edge-deleting step, so the heal re-projects exactly
    /// the supported rows that step removes — not a whole-table scan.
    fn supported_edge_keys(&self, predicate: &str, arg: Option<&str>) -> Result<BTreeSet<SidKey>> {
        let sql = format!(
            "SELECT source, target, kind FROM edges WHERE ({predicate}) AND EXISTS ( \
               SELECT 1 FROM edge_supports s WHERE s.source = edges.source \
                 AND s.target = edges.target AND s.kind = edges.kind)"
        );
        let mut stmt = self.conn.prepare(&sql).map_err(st)?;
        let map = |r: &rusqlite::Row<'_>| -> rusqlite::Result<SidKey> {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        };
        let rows = match arg {
            Some(a) => stmt.query_map(params![a], map),
            None => stmt.query_map([], map),
        }
        .map_err(st)?;
        rows.collect::<rusqlite::Result<_>>().map_err(st)
    }

    /// Delete the `edge_base` rows matching `predicate` (the same unaliased predicate the caller
    /// applies to `edges`, `?1` bound to `arg`) and return their keys.
    fn retire_edge_base(&self, predicate: &str, arg: Option<&str>) -> Result<BTreeSet<SidKey>> {
        let select = format!("SELECT source, target, kind FROM edge_base WHERE {predicate}");
        let mut keys = BTreeSet::new();
        {
            let mut stmt = self.conn.prepare(&select).map_err(st)?;
            let map = |r: &rusqlite::Row<'_>| -> rusqlite::Result<SidKey> {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            };
            let rows = match arg {
                Some(a) => stmt.query_map(params![a], map),
                None => stmt.query_map([], map),
            }
            .map_err(st)?;
            for row in rows {
                keys.insert(row.map_err(st)?);
            }
        }
        if !keys.is_empty() {
            let delete = format!("DELETE FROM edge_base WHERE {predicate}");
            match arg {
                Some(a) => self.conn.execute(&delete, params![a]),
                None => self.conn.execute(&delete, []),
            }
            .map_err(st)?;
        }
        Ok(keys)
    }

    /// The support-plane half of an edge-deleting step (`remove_file`, `prune_dangling_edges`),
    /// run BEFORE its edge DELETE with the same predicate: retire matching base contributions and
    /// capture the supported rows about to be deleted. `None` when no support exists anywhere —
    /// the step then runs exactly its pre-TS-S2A queries.
    fn support_pre_delete(
        &self,
        predicate: &str,
        arg: Option<&str>,
    ) -> Result<Option<(BTreeSet<SidKey>, BTreeSet<SidKey>)>> {
        if !self.any_support()? {
            return Ok(None);
        }
        let deleted = self.supported_edge_keys(predicate, arg)?;
        let retired = self.retire_edge_base(predicate, arg)?;
        Ok(Some((deleted, retired)))
    }

    /// The other half, AFTER the DELETE: re-project the captured keys. Returns how many deleted
    /// supported rows came back (all of them — support is producer-owned).
    fn support_post_delete(
        &self,
        captured: Option<(BTreeSet<SidKey>, BTreeSet<SidKey>)>,
    ) -> Result<usize> {
        let Some((deleted, retired)) = captured else {
            return Ok(0);
        };
        let restored = deleted.len();
        for key in deleted.union(&retired) {
            self.reproject(key)?;
        }
        Ok(restored)
    }

    fn sid_key(&self, key: &EdgeKey) -> Result<SidKey> {
        Ok((self.intern(&key.0)?, self.intern(&key.1)?, key.2.clone()))
    }

    /// The body of [`GraphWrite::replace_edge_supports`], run inside its savepoint.
    fn replace_edge_supports_inner(
        &self,
        owner: &SupportOwner,
        generation: u64,
        incoming: Vec<wicked_estate_core::support::SupportFact>,
    ) -> Result<SupportReplacement> {
        let stored_generation: Option<i64> = self
            .conn
            .query_row(
                "SELECT generation FROM support_owners WHERE producer=?1 AND snapshot=?2",
                params![owner.producer, owner.snapshot],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        let stored: StoredFacts = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT a.sym, b.sym, s.kind, s.fact_id, s.data FROM edge_supports s \
                     JOIN symbols a ON a.sid = s.source JOIN symbols b ON b.sid = s.target \
                     WHERE s.producer=?1 AND s.snapshot=?2",
                )
                .map_err(st)?;
            let rows = stmt
                .query_map(params![owner.producer, owner.snapshot], |r| {
                    Ok((
                        (
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ),
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .map_err(st)?;
            let mut out = StoredFacts::new();
            for row in rows {
                let (key, fact_id, data) = row.map_err(st)?;
                let fact: Edge = serde_json::from_str(&data)?;
                out.insert((key, fact_id), fact_key(&fact));
            }
            out
        };
        let plan = plan_replacement(
            owner,
            generation,
            stored_generation.map(|g| g as u64),
            &stored,
            incoming,
        )?;
        if plan.report.replayed {
            return Ok(plan.report);
        }
        let mut touched: Vec<SidKey> = Vec::with_capacity(plan.touched.len());
        for key in &plan.touched {
            let sk = self.sid_key(key)?;
            // First support on this key: the base plane's edge becomes its base contribution.
            if !self.key_supported(&sk)? {
                self.conn
                    .prepare_cached(
                        "DELETE FROM edge_base WHERE source=?1 AND target=?2 AND kind=?3",
                    )
                    .map_err(st)?
                    .execute(params![sk.0, sk.1, sk.2])
                    .map_err(st)?;
                self.conn
                    .prepare_cached(
                        "INSERT INTO edge_base(source,target,kind,file,data) \
                         SELECT source,target,kind,file,data FROM edges \
                         WHERE source=?1 AND target=?2 AND kind=?3",
                    )
                    .map_err(st)?
                    .execute(params![sk.0, sk.1, sk.2])
                    .map_err(st)?;
            }
            touched.push(sk);
        }
        for (key, fact_id) in &plan.delete {
            let sk = self.sid_key(key)?;
            self.conn
                .prepare_cached(
                    "DELETE FROM edge_supports WHERE producer=?1 AND snapshot=?2 \
                     AND source=?3 AND target=?4 AND kind=?5 AND fact_id=?6",
                )
                .map_err(st)?
                .execute(params![
                    owner.producer,
                    owner.snapshot,
                    sk.0,
                    sk.1,
                    sk.2,
                    fact_id
                ])
                .map_err(st)?;
        }
        for fact in &plan.insert {
            let sk = self.sid_key(&fact.key)?;
            self.conn
                .prepare_cached(
                    "INSERT INTO edge_supports(producer,snapshot,source,target,kind,fact_id,data) \
                     VALUES(?1,?2,?3,?4,?5,?6,?7)",
                )
                .map_err(st)?
                .execute(params![
                    owner.producer,
                    owner.snapshot,
                    sk.0,
                    sk.1,
                    sk.2,
                    fact.fact_id,
                    serde_json::to_string(&fact.edge)?
                ])
                .map_err(st)?;
        }
        self.conn
            .execute(
                "INSERT INTO support_owners(producer,snapshot,generation) VALUES(?1,?2,?3) \
                 ON CONFLICT(producer,snapshot) DO UPDATE SET generation=excluded.generation",
                params![owner.producer, owner.snapshot, generation as i64],
            )
            .map_err(st)?;
        for key in &touched {
            self.reproject(key)?;
        }
        Ok(plan.report)
    }
}

impl GraphWrite for SqliteStore {
    /// (#358) The trait's miss log, replacing the former inherent method. A read-only connection
    /// (`open_readonly`, the MCP read-only mode) writes nothing: the miss is still reported to
    /// the caller, only the log entry is skipped.
    fn record_search_miss(
        &mut self,
        query: &str,
        searched_at: i64,
        session_id: Option<&str>,
    ) -> Result<()> {
        let query = &*wicked_estate_core::redact::scrub(query);
        if self
            .conn
            .is_readonly(rusqlite::DatabaseName::Main)
            .unwrap_or(true)
        {
            return Ok(());
        }
        self.conn
            .execute(
                "INSERT INTO search_misses(query, searched_at, session_id) VALUES(?1, ?2, ?3)",
                params![query, searched_at, session_id],
            )
            .map_err(st)?;
        Ok(())
    }

    /// IMMEDIATE takes the write lock before any read to prevent stale WAL snapshots (#532).
    fn begin_batch(&mut self) -> Result<()> {
        if !self.in_batch {
            self.conn.execute_batch("BEGIN IMMEDIATE").map_err(st)?;
            self.in_batch = true;
            // #589: a batch that begins on a verified FTS state restamps at its commit.
            self.fts_batch_verified = fts_stamped(&self.conn).unwrap_or(false);
            self.fts_owed = false;
        }
        Ok(())
    }

    fn commit_batch(&mut self) -> Result<()> {
        if self.in_batch {
            // #589: this build's own writes keep the rows keyed, so a batch that began verified
            // (under its write lock) leaves a verified state. One that wrote nodes without their
            // FTS rows (an index run, its bulk FTS rebuild after) checks every row first. Best
            // effort: a stamp not written sends the next open to the full row check.
            if self.fts_batch_verified
                && (!self.fts_owed || fts_rowid_migrated(&self.conn).unwrap_or(false))
            {
                let _ = stamp_fts(&self.conn);
            }
            self.conn.execute_batch("COMMIT").map_err(st)?;
            self.in_batch = false;
        }
        Ok(())
    }

    fn upsert_nodes(&mut self, nodes: &[Node]) -> Result<()> {
        // FTS path: the shared seam writes the node rows, keeps `nodes_fts` in sync, and runs the
        // epoch bump (M8/DoD-XA4). Identical to `upsert_nodes_no_fts` except `with_fts=true`.
        self.upsert_nodes_inner(nodes, true)?;
        // Emit write batch size histogram (best-effort).
        if !nodes.is_empty() {
            let sink = wicked_estate_observe::init_sink_from_env();
            let resource = wicked_estate_core::observability::Resource::service(
                "wicked_estate_store",
                env!("CARGO_PKG_VERSION"),
            );
            let scope =
                wicked_estate_core::observability::InstrumentationScope::new("wicked_estate.store");
            use wicked_estate_core::observability::*;
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let metric = Metric {
                name: "wicked_estate.store.write_batch_size".to_string(),
                description: "Nodes per upsert_nodes call".to_string(),
                unit: "1".to_string(),
                data: MetricData::Histogram {
                    data_points: vec![HistogramDataPoint {
                        attributes: vec![],
                        start_time_unix_nano: t,
                        time_unix_nano: t,
                        count: 1,
                        sum: nodes.len() as f64,
                        bucket_counts: vec![1],
                        explicit_bounds: vec![],
                    }],
                    temporality: AggregationTemporality::Delta,
                },
            };
            if let Err(e) = sink.export_metrics(&resource, &scope, &[metric]) {
                eprintln!("telemetry: {e}");
            }
        }
        Ok(())
    }

    fn upsert_edges(&mut self, edges: &[Edge]) -> Result<()> {
        let edges =
            &*wicked_estate_core::redact::scrub_all(edges, wicked_estate_core::redact::scrub_edge);
        // Intern all source/target symbol strings first, before prepare_cached borrows conn.
        let sids: Vec<(i64, i64)> = edges
            .iter()
            .map(|e| {
                let src = self.intern(&e.source.0)?;
                let tgt = self.intern(&e.target.0)?;
                Ok((src, tgt))
            })
            .collect::<Result<_>>()?;
        // On a (source,target,kind) collision, keep the higher-confidence edge (W3.4) — UNLESS the
        // incoming edge carries MORE evidence. evidence_count is a monotonic audit counter: growth
        // means strictly newer information (brain's confirm AND contradict both bump it), so a
        // tuned signal whose confidence legitimately dropped (a contradicted link) still lands
        // instead of being silently discarded by the higher-confidence-wins rule. Structural
        // extractors leave evidence_count at 0, so the W3.4 merge behavior for code edges is
        // unchanged. evidence_count is a first-class Edge field (brain consolidation); it
        // round-trips via the `data` JSON like every other field, and is ALSO written to the
        // promoted `evidence_count` column in lockstep so SQL audit queries never drift from the
        // authoritative value.
        let mut stmt = self
            .conn
            .prepare_cached(
                "INSERT INTO edges(source,target,kind,confidence,file,data,evidence_count) VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(source,target,kind) DO UPDATE SET
                   confidence=excluded.confidence, file=excluded.file, data=excluded.data,
                   evidence_count=excluded.evidence_count
                 WHERE excluded.confidence >= edges.confidence
                    OR excluded.evidence_count > edges.evidence_count",
            )
            .map_err(st)?;
        // #543 edge contributions: when a second file asserts a key, record the row's contribution
        // (its file and data) and this one; a key already recorded records this file's latest.
        // The current contribution is the kept-aside base one for a supported key (TS-S2A), else
        // the public row (a supported key's public row is a projection, never a file's own).
        let mut record_owner = self
            .conn
            .prepare_cached(
                "INSERT OR IGNORE INTO edge_files(source,target,kind,file,data) \
                 SELECT source,target,kind,file,data FROM edge_base \
                 WHERE source=?1 AND target=?2 AND kind=?3 AND file NOT IN ('', ?4) \
                 UNION ALL \
                 SELECT source,target,kind,file,data FROM edges \
                 WHERE source=?1 AND target=?2 AND kind=?3 AND file NOT IN ('', ?4) \
                   AND NOT EXISTS(SELECT 1 FROM edge_supports \
                                  WHERE source=?1 AND target=?2 AND kind=?3)",
            )
            .map_err(st)?;
        let mut record_mine = self
            .conn
            .prepare_cached(
                "INSERT OR REPLACE INTO edge_files(source,target,kind,file,data) \
                 SELECT ?1,?2,?3,?4,?5 WHERE EXISTS( \
                   SELECT 1 FROM edge_files WHERE source=?1 AND target=?2 AND kind=?3)",
            )
            .map_err(st)?;
        // TS-S2A: while no support exists anywhere this is the original single-statement path.
        let supported = self.any_support()?;
        for (e, (src_sid, tgt_sid)) in edges.iter().zip(sids.iter()) {
            let kind = serde_json::to_string(&e.kind)?;
            let data = serde_json::to_string(e)?;
            // Use the location file when present; empty string when None (e.g. synthetic edges).
            // After Fix A (wicked-estate-extract), Contains edges always carry a location, so this is always
            // populated for tree-sitter-produced edges.
            let file = e.location.as_ref().map(|l| l.file.as_str()).unwrap_or("");
            if !file.is_empty() {
                record_owner
                    .execute(params![src_sid, tgt_sid, kind, file])
                    .map_err(st)?;
                record_mine
                    .execute(params![src_sid, tgt_sid, kind, file, data])
                    .map_err(st)?;
            }
            if supported {
                let key: SidKey = (*src_sid, *tgt_sid, kind.clone());
                if self.key_supported(&key)? {
                    // The base rule applies to the kept-aside base contribution; the public row
                    // is re-projected — a base write never erases support.
                    let wins = self
                        .edge_base_of(&key)?
                        .is_none_or(|(existing, _)| base_upsert_wins(&existing, e));
                    if wins {
                        self.set_edge_base(&key, e)?;
                        self.reproject(&key)?;
                    }
                    continue;
                }
            }
            stmt.execute(params![
                src_sid,
                tgt_sid,
                kind,
                e.confidence.get() as f64,
                file,
                data,
                e.evidence_count as i64
            ])
            .map_err(st)?;
        }
        Ok(())
    }

    fn upsert_unresolved_refs(&mut self, refs: &[UnresolvedRef]) -> Result<()> {
        let refs =
            &*wicked_estate_core::redact::scrub_all(refs, wicked_estate_core::redact::scrub_ref);
        // Intern all from_sym strings first, before prepare_cached borrows conn.
        // Persist COVERAGE + exact-site fidelity: from_sym, raw_name, kind, file, line,
        // start_byte, end_byte (admissibility F-B — byte-exact site identity). Hints and the
        // remaining span fields (cols, end_line) are intentionally NOT persisted (the in-memory
        // resolve pass owns those). Still a deliberate ~8× disk reduction vs the old `data` blob.
        let from_sids: Vec<i64> = refs
            .iter()
            .map(|r| self.intern(&r.from.0))
            .collect::<Result<_>>()?;
        let mut stmt = self
            .conn
            .prepare_cached(
                "INSERT INTO unresolved_refs(from_sym, raw_name, kind, file, line, start_byte, end_byte) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(st)?;
        for (r, from_sid) in refs.iter().zip(from_sids.iter()) {
            let kind = serde_json::to_string(&r.kind)?;
            let file = &r.location.file;
            let line = r.location.span.start_line as i64;
            let start_byte = r.location.span.start_byte as i64;
            let end_byte = r.location.span.end_byte as i64;
            stmt.execute(params![
                from_sid, r.raw_name, kind, file, line, start_byte, end_byte
            ])
            .map_err(st)?;
        }
        Ok(())
    }

    fn remove_file(&mut self, file: &str) -> Result<()> {
        // Step 1: read the file's CURRENT git_sha (the version being superseded; NULL → "").
        let current_git_sha: String = {
            let v: Option<Option<String>> = self
                .conn
                .query_row(
                    "SELECT git_sha FROM files WHERE path=?1",
                    params![file],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(st)?;
            v.flatten().unwrap_or_default()
        };

        // Step 1a: multi-file contribution retirement + survivor re-home (M4 / Option A —
        // wicked-estate#152, generalizing the Step-1b Import keep/re-home to EVERY node kind).
        //
        // remove_file deletes this file's CONTRIBUTIONS, not blindly its nodes. A node whose
        // (symbol, file) contribution is removed but that still has contributions from OTHER files
        // (a `.h` member prototype whose `.cpp` out-of-line definition still exists, or vice
        // versa) is RE-HOMED to the preferred surviving contribution (`is_def DESC, file ASC` —
        // definition first, deterministic tiebreak): every projected column (name, kind, language,
        // file, scope) AND the data JSON move together, so the node reads exactly as if only the
        // surviving file had been indexed. Only a node whose LAST contribution is being removed
        // falls through to the Step-4 delete. The re-home runs BEFORE the archive/FTS/edge steps
        // below, so every `nodes.file = ?1` sub-select in them excludes kept nodes — their
        // out-of-file edges, FTS rows, and embeddings survive (skip-not-reinsert, the Import D5
        // rule). Symbols whose contribution here was NOT the primary need no re-home: the `nodes`
        // row already equals a surviving preferred contribution (the derived-primary invariant).
        struct KeptContribution {
            sid: i64,
            node: Node,
            data: String,
        }
        let contrib_kept: Vec<KeptContribution> = {
            let mut kept = Vec::new();
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT n.symbol, \
                            (SELECT nf.data FROM node_files nf \
                              WHERE nf.symbol = n.symbol AND nf.file != ?1 \
                              ORDER BY nf.is_def DESC, nf.file ASC LIMIT 1) \
                     FROM nodes n \
                     WHERE n.file = ?1",
                )
                .map_err(st)?;
            let rows = stmt
                .query_map(params![file], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .map_err(st)?;
            for row in rows {
                let (sid, survivor) = row.map_err(st)?;
                let Some(data) = survivor else { continue };
                let node: Node = serde_json::from_str(&data)?;
                kept.push(KeptContribution { sid, node, data });
            }
            kept
        };
        self.conn
            .execute("DELETE FROM node_files WHERE file=?1", params![file])
            .map_err(st)?;
        for k in &contrib_kept {
            let kind = serde_json::to_string(&k.node.kind)?;
            self.conn
                .execute(
                    "UPDATE nodes SET name=?2, kind=?3, language=?4, file=?5, data=?6, scope=?7 \
                     WHERE symbol=?1",
                    params![
                        k.sid,
                        k.node.name,
                        kind,
                        k.node.language.0,
                        k.node.location.file,
                        k.data,
                        k.node.scope.as_path()
                    ],
                )
                .map_err(st)?;
            // Refresh the FTS shadow to the new primary. A multi-file re-home replaces the node's
            // record WHOLESALE, and a `.h` prototype and its `.cpp` definition carry DIFFERENT
            // signatures/docs, so the `nodes_fts` row keyed by this symbol is now stale — it holds
            // the removed contribution's tokens. Leaving it (the skip-not-reinsert Import D5 rule,
            // Step 1b) is only safe for Import nodes, which are name-stable and signature-less;
            // here it would make BM25 search MATCH tokens the surviving record no longer contains
            // (and miss tokens it newly does). The re-homed node is NOT re-touched by Step 3 (its
            // `nodes.file` is now the survivor's, excluded from the `file = ?1` sweep), so this
            // DELETE+INSERT is the only refresh and yields exactly one row. Embeddings (opt-in,
            // symbol-keyed) are deliberately left to the next `--embeddings` pass — refreshing a
            // vector needs the embedder, which remove_file has no handle to (same as Step 1b).
            let sym: String = self
                .conn
                .query_row(
                    "SELECT sym FROM symbols WHERE sid=?1",
                    params![k.sid],
                    |r| r.get(0),
                )
                .map_err(st)?;
            self.conn
                .execute("DELETE FROM nodes_fts WHERE rowid=?1", params![k.sid])
                .map_err(st)?;
            self.conn
                .execute(
                    "INSERT INTO nodes_fts(rowid, symbol, name, signature, doc) \
                     VALUES(?1, ?2, ?3, ?4, ?5)",
                    params![
                        k.sid,
                        sym,
                        k.node.name,
                        k.node.signature.as_deref().unwrap_or(""),
                        k.node.doc.as_deref().unwrap_or(""),
                    ],
                )
                .map_err(st)?;
        }

        // Step 1b: shared-Import keep + re-home (incr-integrity lane, D1/D2/D4).
        //
        // A `NodeKind::Import` node is keyed by the module SPECIFIER, not a path, so every file
        // importing the same spec shares ONE node row whose `file` column belongs to whichever
        // importer wrote it last. Deleting it here would strand every OTHER importer's
        // File→Import edge (dangling until silently pruned — permanent honest-accounting loss).
        //
        // A node located in `file` is KEPT when it is an Import node AND at least one SURVIVOR
        // edge still targets it. The ONE survivor predicate (computed once per call, reused for
        // the Step-3 FTS/embeddings skip, the Step-4 node keep, and the re-home target):
        //
        //   survivor := target = sid AND file NOT IN ('', ?1)
        //               AND source NOT IN (SELECT symbol FROM nodes WHERE file = ?1)
        //
        // `''` is excluded because `edges.file` defaults to `''` (schema.sql) and `''` sorts
        // before every real path — admitting it into MIN(file) would re-home the node to a path
        // no remove_file call ever matches (permanent orphan). Edges whose source lives in the
        // removed file are excluded because the Step-4 edge DELETE kills them in this same call.
        // Both exclusions are exactly the rows Step 4 removes, so evaluating the predicate here
        // (pre-delete) equals evaluating it post-delete.
        //
        // A kept node is RE-HOMED to the deterministic MIN(file) over its survivor edges (both
        // the `nodes.file` column AND `location` inside the `data` JSON — readers deserialize
        // `data`, the delete/keep checks match the column; either half alone re-creates the
        // island/exclusion traps). Re-homing makes the keep self-terminating: when the last
        // importer is removed the node is homed there, no survivor exists, the normal delete
        // fires — no orphan GC pass needed.
        struct KeptImport {
            sid: i64,
            new_file: String,
            new_data: String,
        }
        let import_kind = serde_json::to_string(&NodeKind::Import)?;
        let kept: Vec<KeptImport> = {
            let mut candidates: Vec<(i64, String, Option<String>)> = Vec::new();
            {
                // #543: an edge another file still asserts (a live key's contribution, which the
                // removal below re-asserts) is a survivor too.
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT n.symbol, n.data, \
                                (SELECT MIN(e.file) FROM edges e \
                                  WHERE e.target = n.symbol \
                                    AND e.file NOT IN ('', ?1) \
                                    AND e.source NOT IN \
                                        (SELECT symbol FROM nodes WHERE file = ?1)), \
                                (SELECT MIN(ef.file) FROM edge_files ef \
                                  WHERE ef.target = n.symbol \
                                    AND ef.file NOT IN ('', ?1) \
                                    AND ef.source NOT IN \
                                        (SELECT symbol FROM nodes WHERE file = ?1) \
                                    AND EXISTS(SELECT 1 FROM edges e2 \
                                        WHERE e2.source = ef.source AND e2.target = ef.target \
                                          AND e2.kind = ef.kind)) \
                         FROM nodes n \
                         WHERE n.file = ?1 AND n.kind = ?2",
                    )
                    .map_err(st)?;
                let rows = stmt
                    .query_map(params![file, import_kind], |r| {
                        let edge_home = r.get::<_, Option<String>>(2)?;
                        let contrib_home = r.get::<_, Option<String>>(3)?;
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            edge_home.into_iter().chain(contrib_home).min(),
                        ))
                    })
                    .map_err(st)?;
                for row in rows {
                    candidates.push(row.map_err(st)?);
                }
            }
            let mut kept = Vec::new();
            for (sid, data, new_home) in candidates {
                let Some(new_file) = new_home else { continue };
                // The survivor edge at MIN(file) supplies the new location (file + span); if its
                // data JSON carries no location (schema-legal), fall back to a zero span.
                let mut edge_json: Option<String> = None;
                for table in ["edges", "edge_files"] {
                    if edge_json.is_none() {
                        edge_json = self
                            .conn
                            .query_row(
                                &format!(
                                    "SELECT e.data FROM {table} e \
                                     WHERE e.target = ?1 AND e.file = ?2 \
                                       AND e.source NOT IN \
                                           (SELECT symbol FROM nodes WHERE file = ?3) \
                                     ORDER BY e.kind, e.source LIMIT 1"
                                ),
                                params![sid, new_file, file],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(st)?;
                    }
                }
                let new_loc = edge_json
                    .and_then(|j| serde_json::from_str::<Edge>(&j).ok())
                    .and_then(|e| e.location)
                    .unwrap_or_else(|| {
                        wicked_estate_core::Location::new(
                            new_file.clone(),
                            wicked_estate_core::Span::ZERO,
                        )
                    });
                let mut node: Node = serde_json::from_str(&data)?;
                node.location = new_loc;
                kept.push(KeptImport {
                    sid,
                    new_file,
                    new_data: serde_json::to_string(&node)?,
                });
            }
            kept
        };
        let kept_sids: HashSet<i64> = kept.iter().map(|k| k.sid).collect();

        // Step 2: if history is enabled, archive the current edges for this file into edge_history
        // BEFORE deleting them. Each edge is stored with the file's current git_sha.
        //
        // Match edges by EITHER:
        //   (a) edges.file = this file (edge carries an explicit location)
        //   (b) edge.source IN nodes of this file (edge created without explicit location;
        //       e.g. synthetic or resolver-produced edges that don't carry a span)
        // This ensures all edges logically owned by a file are archived, not just the subset
        // that happened to carry an explicit location when produced.
        if self.history_enabled {
            let edges_to_archive: Vec<String> = {
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT data FROM edges \
                         WHERE file=?1 \
                            OR source IN (SELECT symbol FROM nodes WHERE file=?1)",
                    )
                    .map_err(st)?;
                let rows = stmt
                    .query_map(params![file], |r| r.get::<_, String>(0))
                    .map_err(st)?;
                let mut v = Vec::new();
                for row in rows {
                    v.push(row.map_err(st)?);
                }
                v
            };
            if !edges_to_archive.is_empty() {
                let mut ins = self
                    .conn
                    .prepare_cached(
                        "INSERT INTO edge_history(git_sha, file, edge_json) VALUES(?1, ?2, ?3)",
                    )
                    .map_err(st)?;
                for edge_json in &edges_to_archive {
                    ins.execute(params![current_git_sha, file, edge_json])
                        .map_err(st)?;
                }
            }
        }

        // Step 3: delete FTS rows and embeddings for nodes that belong to this file.
        // FTS rows are keyed by `rowid = sid` (#420): one rowid lookup per node, never a scan of
        // the whole FTS table (which would make a re-extract O(nodes x every co-located repo's
        // FTS rows)). Embeddings are keyed by the string symbol (`embeddings.symbol` TEXT PK).
        // KEPT Import nodes are skipped (D5): a kept node must keep its FTS/embedding rows or it
        // survives the graph but vanishes from search. Skip-not-reinsert — re-inserting would
        // duplicate the FTS row when the owner is edited-and-still-imports (the incremental path
        // re-upserts via upsert_nodes_skip_fts + bulk rebuild keyed by CURRENT nodes.file).
        let syms: Vec<(i64, String)> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT n.symbol, s.sym FROM nodes n \
                     JOIN symbols s ON s.sid = n.symbol \
                     WHERE n.file=?1",
                )
                .map_err(st)?;
            let rows = stmt
                .query_map(params![file], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(st)?;
            let mut v = Vec::new();
            for row in rows {
                let (sid, sym) = row.map_err(st)?;
                if !kept_sids.contains(&sid) {
                    v.push((sid, sym));
                }
            }
            v
        };
        {
            let mut fts_del = self
                .conn
                .prepare_cached("DELETE FROM nodes_fts WHERE rowid=?1")
                .map_err(st)?;
            let mut emb_del = self
                .conn
                .prepare_cached("DELETE FROM embeddings WHERE symbol=?1")
                .map_err(st)?;
            for (sid, sym) in &syms {
                fts_del.execute(params![sid]).map_err(st)?;
                emb_del.execute(params![sym]).map_err(st)?;
            }
        }

        // Step 4: delete nodes, edges, unresolved_refs, and the files row.
        // NOTE: do NOT delete from `content` here — content is content-addressed and may be
        // shared across versions; orphans are reclaimed by compact().
        // Delete edges using the same matching logic as Step 2 (location file OR source node
        // in this file) so that edges without an explicit location are also removed.
        // IMPORTANT: delete edges BEFORE nodes so the subquery on nodes is still valid.
        // #543: the other files' contributions to every key this file asserted together with
        // them, re-asserted after the deletes below so the edge stays, owned by one of them. The
        // file's key groups are dropped (the re-assertion records them again when two or more
        // files remain), and so is every group whose source lives in this file (the edge goes
        // with its source). Only a key that still has an edges row is re-asserted, so a pruned or
        // erased edge never returns. Same point and predicate as the edges DELETE below.
        let survivors: Vec<Edge> = {
            let mut q = self
                .conn
                .prepare(
                    "SELECT ef.data FROM edge_files ef \
                     WHERE ef.file != ?1 \
                       AND (ef.source, ef.target, ef.kind) IN \
                           (SELECT source, target, kind FROM edge_files WHERE file = ?1) \
                       AND ef.source NOT IN (SELECT symbol FROM nodes WHERE file = ?1) \
                       AND EXISTS(SELECT 1 FROM edges e WHERE e.source = ef.source \
                                  AND e.target = ef.target AND e.kind = ef.kind) \
                     ORDER BY ef.source, ef.target, ef.kind, ef.file",
                )
                .map_err(st)?;
            let rows = q
                .query_map(params![file], |r| r.get::<_, String>(0))
                .map_err(st)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(serde_json::from_str::<Edge>(&row.map_err(st)?)?);
            }
            out
        };
        self.conn
            .execute(
                "DELETE FROM edge_files \
                 WHERE (source, target, kind) IN \
                       (SELECT source, target, kind FROM edge_files WHERE file = ?1) \
                    OR source IN (SELECT symbol FROM nodes WHERE file = ?1)",
                params![file],
            )
            .map_err(st)?;
        // TS-S2A: retire supported keys' base contributions by exactly the edge predicate, and
        // capture the supported rows this DELETE removes (healed below).
        let support = self.support_pre_delete(
            "file=?1 OR source IN (SELECT symbol FROM nodes WHERE file=?1)",
            Some(file),
        )?;
        self.conn
            .execute(
                "DELETE FROM edges \
                 WHERE file=?1 \
                    OR source IN (SELECT symbol FROM nodes WHERE file=?1)",
                params![file],
            )
            .map_err(st)?;
        // Re-home KEPT Import nodes BEFORE the node delete: once `nodes.file` moves to the
        // survivor's path, the plain by-file DELETE below no longer matches them. Both
        // representations move together (column for the delete/keep checks, data JSON for
        // every reader).
        for k in &kept {
            self.conn
                .execute(
                    "UPDATE nodes SET file=?2, data=?3 WHERE symbol=?1",
                    params![k.sid, k.new_file, k.new_data],
                )
                .map_err(st)?;
        }
        self.conn
            .execute("DELETE FROM nodes WHERE file=?1", params![file])
            .map_err(st)?;
        self.conn
            .execute("DELETE FROM unresolved_refs WHERE file=?1", params![file])
            .map_err(st)?;
        self.conn
            .execute("DELETE FROM file_call_refs WHERE path=?1", params![file])
            .map_err(st)?;
        self.conn
            .execute("DELETE FROM files WHERE path=?1", params![file])
            .map_err(st)?;
        // Support is producer-owned: re-project every supported edge the deletes removed.
        self.support_post_delete(support)?;
        // #543: the other asserting files still assert their edges.
        self.upsert_edges(&survivors)?;
        Ok(())
    }

    fn set_file_digest(&mut self, file: &str, digest: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO files(path, digest) VALUES(?1, ?2)
                 ON CONFLICT(path) DO UPDATE SET digest=excluded.digest",
                params![file, digest],
            )
            .map_err(st)?;
        Ok(())
    }

    fn set_file_call_refs(&mut self, file: &str, refs_json: &str) -> Result<()> {
        let refs_json = &*wicked_estate_core::redact::scrub(refs_json);
        self.conn
            .execute(
                "INSERT INTO file_call_refs(path, refs) VALUES(?1, ?2)
                 ON CONFLICT(path) DO UPDATE SET refs=excluded.refs",
                params![file, refs_json],
            )
            .map_err(st)?;
        Ok(())
    }

    fn set_file_content(&mut self, file: &str, text: &str) -> Result<()> {
        // Secret backstop (#405). The indexer already stores format-redacted text; this catches
        // every other caller. The key is the blob sha of the text STORED, so a masked file's key
        // is not its git blob id.
        let text = &*wicked_estate_core::redact::scrub(text);
        // Compute the git blob SHA for this content version.
        let sha = git_blob_sha(text);
        // Compress at level 3 (fast, ~4× ratio for source code).
        let compressed = zstd::encode_all(text.as_bytes(), 3)
            .map_err(|e| Error::Storage(format!("zstd encode: {e}")))?;
        // INSERT OR IGNORE: identical content in different files shares one content row (dedup).
        self.conn
            .execute(
                "INSERT OR IGNORE INTO content(git_sha, blob) VALUES(?1, ?2)",
                params![sha, compressed],
            )
            .map_err(st)?;
        // Upsert the files row, recording both digest (kept for incremental) and git_sha.
        self.conn
            .execute(
                "INSERT INTO files(path, digest, git_sha) VALUES(?1, '', ?2)
                 ON CONFLICT(path) DO UPDATE SET git_sha=excluded.git_sha",
                params![file, sha],
            )
            .map_err(st)?;
        Ok(())
    }

    fn prune_dangling_edges(&mut self) -> Result<usize> {
        // TS-S2A: a dangling supported key loses its base contribution (same predicate) but not
        // its support; it is re-projected below and not counted as pruned.
        let support = self.support_pre_delete(
            "source NOT IN (SELECT symbol FROM nodes) OR target NOT IN (SELECT symbol FROM nodes)",
            None,
        )?;
        // Delete edges whose source or target is not present in the nodes table.
        // A single SQL DELETE with OR is correct and faster than two passes.
        let n = self
            .conn
            .execute(
                "DELETE FROM edges \
                 WHERE source NOT IN (SELECT symbol FROM nodes) \
                    OR target NOT IN (SELECT symbol FROM nodes)",
                [],
            )
            .map_err(st)?;
        // #543: a pruned edge's contributions go with it (before the support heal re-projects a
        // supported key's public row, which would otherwise keep them).
        self.conn
            .execute(
                "DELETE FROM edge_files WHERE NOT EXISTS(SELECT 1 FROM edges e \
                   WHERE e.source = edge_files.source AND e.target = edge_files.target \
                     AND e.kind = edge_files.kind)",
                [],
            )
            .map_err(st)?;
        let restored = self.support_post_delete(support)?;
        Ok(n.saturating_sub(restored))
    }

    fn set_repo_info(&mut self, info: &RepoInfo) -> Result<()> {
        // Persist as individual meta keys — stays generic, no schema change.
        self.meta_set("repo_commit", info.commit.as_deref().unwrap_or(""))?;
        self.meta_set("repo_branch", info.branch.as_deref().unwrap_or(""))?;
        self.meta_set("repo_remote", info.remote.as_deref().unwrap_or(""))?;
        self.meta_set("repo_dirty", if info.dirty { "1" } else { "0" })?;
        Ok(())
    }

    fn log_change(&mut self, op: ChangeOp, target: &str) -> Result<()> {
        let op_str = match op {
            ChangeOp::Upsert => "upsert",
            ChangeOp::Remove => "remove",
        };
        self.conn
            .execute(
                "INSERT INTO changes(op, target) VALUES(?1, ?2)",
                params![op_str, target],
            )
            .map_err(st)?;
        Ok(())
    }

    fn set_node_semantics(
        &mut self,
        symbol: &SymbolId,
        description: Option<&str>,
        requirement: Option<&str>,
        validation: Option<&wicked_estate_core::ValidationClaim>,
    ) -> Result<()> {
        let description = wicked_estate_core::redact::scrub_opt(description);
        let requirement = wicked_estate_core::redact::scrub_opt(requirement);
        let (description, requirement) = (description.as_deref(), requirement.as_deref());
        // No fields to set → no-op (nothing to write).
        if description.is_none() && requirement.is_none() && validation.is_none() {
            return Ok(());
        }
        // Look up the sid without interning: if not present, the symbol is not a node.
        let sid: Option<i64> = self
            .conn
            .query_row(
                "SELECT sid FROM symbols WHERE sym=?1",
                params![symbol.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        let sid = match sid {
            Some(s) => s,
            None => return Ok(()), // symbol never interned → cannot be a node
        };

        // Issue one UPDATE per provided field.  Column names are compile-time literals.
        // Each UPDATE affects 0 rows when the sid has no node row — that is the defined no-op.
        if let Some(d) = description {
            self.conn
                .execute(
                    "UPDATE nodes SET description=?2 WHERE symbol=?1",
                    params![sid, d],
                )
                .map_err(st)?;
        }
        if let Some(r) = requirement {
            self.conn
                .execute(
                    "UPDATE nodes SET requirement=?2 WHERE symbol=?1",
                    params![sid, r],
                )
                .map_err(st)?;
        }
        if let Some(claim) = validation {
            // Flag, author and time move as ONE write. Splitting them would let a crash leave a
            // validated row with no author — exactly the unattributable state the type prevents.
            let flag: i64 = claim.validated as i64;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            self.conn
                .execute(
                    "UPDATE nodes SET requirement_validated=?2, requirement_validated_by=?3, \
                     requirement_validated_at=?4 WHERE symbol=?1",
                    params![sid, flag, claim.by, now],
                )
                .map_err(st)?;
        }
        Ok(())
    }

    fn can_restore_node_semantics(&self) -> bool {
        true
    }

    fn restore_node_semantics(
        &mut self,
        symbol: &SymbolId,
        semantics: &NodeSemantics,
    ) -> Result<()> {
        // All five columns in one write: the claim's own validator and time kept as they were (not
        // re-stamped), while description/requirement pass through the same redaction backstop
        // `set_node_semantics` uses (#438). No-op when the symbol is not a node (UPDATE matches no
        // row).
        let description = wicked_estate_core::redact::scrub_opt(semantics.description.as_deref());
        let requirement = wicked_estate_core::redact::scrub_opt(semantics.requirement.as_deref());
        // One cached statement: the indexer calls this once per saved symbol (#462).
        self.conn
            .prepare_cached(
                "UPDATE nodes SET description=?2, requirement=?3, requirement_validated=?4, \
                 requirement_validated_by=?5, requirement_validated_at=?6 \
                 WHERE symbol=(SELECT sid FROM symbols WHERE sym=?1)",
            )
            .map_err(st)?
            .execute(params![
                symbol.0,
                description.as_deref(),
                requirement.as_deref(),
                semantics.requirement_validated as i64,
                semantics.requirement_validated_by,
                semantics.requirement_validated_at
            ])
            .map_err(st)?;
        Ok(())
    }

    fn annotate(&mut self, symbol: &SymbolId, mut annotation: Annotation) -> Result<()> {
        wicked_estate_core::redact::scrub_annotation(&mut annotation);
        // Look up the sid WITHOUT interning: an un-interned symbol is not a node → no-op.
        let sid: Option<i64> = self
            .conn
            .query_row(
                "SELECT sid FROM symbols WHERE sym = ?1",
                params![symbol.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        let sid = match sid {
            Some(s) => s,
            None => return Ok(()),
        };
        // Bare INSERT (NOT upsert): an entity may carry many annotations, including duplicate
        // (type, key). When ts is unset (0) let the column DEFAULT (strftime) stamp it.
        if annotation.ts == 0 {
            self.conn
                .execute(
                    "INSERT INTO annotations(node_sym, key, value, confidence, provenance, author, type, source_type, extraction_method, last_verified)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        sid,
                        annotation.key,
                        annotation.value,
                        annotation.confidence,
                        annotation.provenance,
                        annotation.author,
                        annotation.r#type,
                        annotation.source_type,
                        annotation.extraction_method,
                        annotation.last_verified,
                    ],
                )
                .map_err(st)?;
        } else {
            self.conn
                .execute(
                    "INSERT INTO annotations(node_sym, key, value, confidence, provenance, author, ts, type, source_type, extraction_method, last_verified)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        sid,
                        annotation.key,
                        annotation.value,
                        annotation.confidence,
                        annotation.provenance,
                        annotation.author,
                        annotation.ts,
                        annotation.r#type,
                        annotation.source_type,
                        annotation.extraction_method,
                        annotation.last_verified,
                    ],
                )
                .map_err(st)?;
        }
        Ok(())
    }

    fn delete_annotations(
        &mut self,
        symbol: &SymbolId,
        ty: Option<&str>,
        key: &str,
    ) -> Result<usize> {
        let sid: Option<i64> = self
            .conn
            .query_row(
                "SELECT sid FROM symbols WHERE sym = ?1",
                params![symbol.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        let sid = match sid {
            Some(s) => s,
            None => return Ok(0),
        };
        // ?2 IS NULL → key-only (all types); otherwise scope to (type = ?2, key = ?3).
        // `type` is matched as an opaque string — no per-type branching (rules-as-DATA).
        let n = self
            .conn
            .execute(
                "DELETE FROM annotations \
                 WHERE node_sym = ?1 AND key = ?3 AND (?2 IS NULL OR type = ?2)",
                params![sid, ty, key],
            )
            .map_err(st)?;
        Ok(n)
    }

    fn replace_edge_supports(
        &mut self,
        owner: &SupportOwner,
        generation: u64,
        facts: &[SupportFact],
    ) -> Result<SupportReplacement> {
        let facts = wicked_estate_core::support::scrub_facts(facts)?;
        let incoming = normalize_facts(&facts)?;
        // A standalone SAVEPOINT is deferred: take the write lock before its reads (#532).
        // Inside a batch, keep the savepoint without committing the caller's transaction.
        let own_transaction = self.conn.is_autocommit();
        if own_transaction {
            self.conn.execute_batch("BEGIN IMMEDIATE").map_err(st)?;
        }
        let result = (|| {
            self.conn
                .execute_batch("SAVEPOINT ts_s2a_replace")
                .map_err(st)?;
            let report = self.replace_edge_supports_inner(owner, generation, incoming)?;
            self.conn
                .execute_batch("RELEASE ts_s2a_replace")
                .map_err(st)?;
            if own_transaction {
                self.conn.execute_batch("COMMIT").map_err(st)?;
            }
            Ok(report)
        })();
        match result {
            Ok(report) => Ok(report),
            Err(e) => {
                // SQLite can abort the whole transaction on its own (SQLITE_FULL, IOERR, NOMEM):
                // the savepoint is then gone, so its rollback fails. Report the ORIGINAL error
                // either way, and stop claiming an open batch over a transaction that is dead.
                let rollback = if own_transaction {
                    "ROLLBACK"
                } else {
                    "ROLLBACK TO ts_s2a_replace; RELEASE ts_s2a_replace"
                };
                if let Err(rollback) = self.conn.execute_batch(rollback) {
                    if self.conn.is_autocommit() {
                        self.in_batch = false;
                    }
                    return Err(Error::Storage(format!(
                        "{e}; the engine also aborted the enclosing transaction ({rollback})"
                    )));
                }
                Err(e)
            }
        }
    }
}

impl GraphRead for SqliteStore {
    fn capabilities(&self) -> StoreCapabilities {
        StoreCapabilities {
            full_text_search: true,      // W5.1: FTS5 BM25 via nodes_fts
            vector_search: true,         // W5.2: brute-force cosine via embeddings table
            server_side_traversal: true, // WITH RECURSIVE CTE
            transactional_batch: true,
            shared_writers: false, // single file/connection; an external DB sets this true
        }
    }

    fn get_node(&self, id: &SymbolId) -> Result<Option<Node>> {
        // #405: decide the guard before the row is read (see `serve_node_as`).
        let pending = self.redaction_pending();
        // Resolve string → sid; if not interned, the node cannot exist.
        let sid: Option<i64> = self
            .conn
            .query_row("SELECT sid FROM symbols WHERE sym=?1", params![id.0], |r| {
                r.get(0)
            })
            .optional()
            .map_err(st)?;
        let sid = match sid {
            Some(s) => s,
            None => return Ok(None),
        };
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM nodes WHERE symbol=?1",
                params![sid],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        match json {
            Some(j) => Ok(Some(self.serve_node_as(serde_json::from_str(&j)?, pending))),
            None => Ok(None),
        }
    }

    /// (#358) An INDEXED range over `lower(name)` (`idx_nodes_name_folded`). SQLite's built-in
    /// `lower()` folds ASCII only — exactly `query::name_has_prefix`. The exclusive upper bound is
    /// the prefix's lexicographic successor (UTF-8 byte order = code-point order); appending
    /// U+10FFFF instead would drop `a\u{10FFFF}b` for prefix `a`. Each bound shape has its own
    /// statement ([`name_prefix_sql`]), so the index search stops at the upper bound (#577).
    fn find_symbols_by_name_prefix(&self, prefix: &str, limit: Option<usize>) -> Result<Vec<Node>> {
        let lo = prefix.to_ascii_lowercase();
        let hi = prefix_successor(&lo);
        let sql_limit: i64 = limit.map_or(-1, |l| l as i64);
        let mut stmt = self
            .conn
            .prepare_cached(name_prefix_sql(hi.is_some()))
            .map_err(st)?;
        let data = |r: &rusqlite::Row<'_>| r.get::<_, String>(0);
        let rows = match &hi {
            Some(hi) => stmt.query_map(params![lo, hi, sql_limit], data),
            None => stmt.query_map(params![lo, sql_limit], data),
        }
        .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            let n = self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?);
            if wicked_estate_core::query::name_has_prefix(&n.name, prefix) {
                out.push(n);
            }
        }
        // Same order on every store, whatever SQLite's collation did with ties.
        out.sort_by(wicked_estate_core::query::name_prefix_order);
        Ok(out)
    }

    fn find_symbols(&self, query: &SymbolQuery) -> Result<Vec<Node>> {
        // W5.1: when `text` is set, use FTS5 BM25 ranking to retrieve candidates in relevance
        // order, then apply the remaining filters (kinds / language / exact_name) + limit in Rust.
        // When `text` is None, keep the original indexed-name or full-scan path.
        let mut nodes: Vec<Node> = if let Some(text) = &query.text {
            // Escape the user term so arbitrary input cannot inject FTS5 syntax.
            // Strategy: quote the whole term as a phrase by replacing interior double-quotes with
            // two double-quotes, then wrapping in double-quotes.  This is the only syntax-safe
            // approach for user-supplied strings in FTS5.
            let escaped = fts5_quote(text);
            // Join back to `nodes` via the symbols table:
            //   nodes_fts.symbol (TEXT) → symbols.sym → symbols.sid → nodes.symbol (INTEGER).
            // ordered by BM25 (lower is better).
            let sql = "SELECT n.data \
                       FROM nodes_fts f \
                       JOIN symbols s ON s.sym = f.symbol \
                       JOIN nodes n ON n.symbol = s.sid \
                       WHERE nodes_fts MATCH ?1 \
                       ORDER BY bm25(nodes_fts)";
            let mut stmt = self.conn.prepare(sql).map_err(st)?;
            let rows = stmt
                .query_map(params![escaped], |r| r.get::<_, String>(0))
                .map_err(st)?;
            let mut v = Vec::new();
            for row in rows {
                v.push(self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?));
            }
            v
        } else if let Some(name) = &query.exact_name {
            let mut stmt = self
                .conn
                .prepare("SELECT data FROM nodes WHERE name=?1 ORDER BY symbol")
                .map_err(st)?;
            let rows = stmt
                .query_map(params![name], |r| r.get::<_, String>(0))
                .map_err(st)?;
            let mut v = Vec::new();
            for row in rows {
                v.push(self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?));
            }
            v
        } else if !query.kinds.is_empty() {
            // INDEXED by-kind retrieval: push `kinds` into SQL so `idx_nodes_kind` is used
            // (O(matches), NOT an O(table) full scan). `nodes.kind` stores the serialized NodeKind,
            // so bind each kind in that same form (matches storage + the inherent `nodes_by_kind`).
            // The Rust `retain` below remains as a correctness backstop.
            let mut kind_strs: Vec<String> = Vec::with_capacity(query.kinds.len());
            for k in &query.kinds {
                kind_strs.push(serde_json::to_string(k)?);
            }
            let placeholders = vec!["?"; kind_strs.len()].join(",");
            let sql =
                format!("SELECT data FROM nodes WHERE kind IN ({placeholders}) ORDER BY symbol");
            let mut stmt = self.conn.prepare(&sql).map_err(st)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(kind_strs.iter()), |r| {
                    r.get::<_, String>(0)
                })
                .map_err(st)?;
            let mut v = Vec::new();
            for row in rows {
                v.push(self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?));
            }
            v
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT data FROM nodes ORDER BY symbol")
                .map_err(st)?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(st)?;
            let mut v = Vec::new();
            for row in rows {
                v.push(self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?));
            }
            v
        };

        // Apply remaining filters in Rust (BM25 order preserved because retain is stable).
        // Scope is filtered HERE, before the `limit` truncate below, so a scoped query never leaks
        // another scope's rows into (or out of) the top-k (multi-tenant isolation).
        nodes.retain(|n| {
            if let Some(prefix) = &query.scope_prefix {
                if !n.scope.path_in_prefix(prefix) {
                    return false;
                }
            }
            if !query.kinds.is_empty() && !query.kinds.contains(&n.kind) {
                return false;
            }
            if let Some(lang) = &query.language {
                if &n.language != lang {
                    return false;
                }
            }
            // When text was the driver, skip the old substring check — BM25 already ranked them.
            // When text is None but exact_name is also None (full scan), no text filter to apply.
            if query.text.is_none() {
                if let Some(name) = &query.exact_name {
                    if &n.name != name {
                        return false;
                    }
                }
            }
            true
        });
        if let Some(limit) = query.limit {
            nodes.truncate(limit);
        }
        Ok(nodes)
    }

    /// #177: `COUNT` with the `exact_name` / `kinds` / `language` predicates pushed into SQL and no
    /// `Node` materialised (only the `scope` column is read, for the segment-aware `scope_prefix`
    /// test). A `text` query keeps the BM25 path through the trait default.
    fn count_symbols(&self, query: &SymbolQuery) -> Result<usize> {
        if query.text.is_some() {
            let mut q = query.clone();
            q.limit = None;
            return Ok(self.find_symbols(&q)?.len());
        }
        let mut sql = String::from("SELECT scope FROM nodes WHERE 1=1");
        let mut binds: Vec<String> = Vec::new();
        if let Some(name) = &query.exact_name {
            binds.push(name.clone());
            sql.push_str(&format!(" AND name=?{}", binds.len()));
        }
        if !query.kinds.is_empty() {
            let mut ph = Vec::with_capacity(query.kinds.len());
            for k in &query.kinds {
                binds.push(serde_json::to_string(k)?);
                ph.push(format!("?{}", binds.len()));
            }
            sql.push_str(&format!(" AND kind IN ({})", ph.join(",")));
        }
        if let Some(lang) = &query.language {
            binds.push(lang.0.clone());
            sql.push_str(&format!(" AND language=?{}", binds.len()));
        }
        let mut stmt = self.conn.prepare(&sql).map_err(st)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                r.get::<_, String>(0)
            })
            .map_err(st)?;
        let mut n = 0usize;
        for row in rows {
            let scope = row.map_err(st)?;
            if query
                .scope_prefix
                .as_deref()
                .is_none_or(|p| wicked_estate_core::scope::path_in_prefix(&scope, p))
            {
                n += 1;
            }
        }
        Ok(n)
    }

    fn neighbors(&self, id: &SymbolId, dir: Direction) -> Result<Vec<Edge>> {
        // Resolve string → sid; if not interned, no edges can exist for this symbol.
        let sid: Option<i64> = self
            .conn
            .query_row("SELECT sid FROM symbols WHERE sym=?1", params![id.0], |r| {
                r.get(0)
            })
            .optional()
            .map_err(st)?;
        let sid = match sid {
            Some(s) => s,
            None => return Ok(Vec::new()),
        };
        let sql = match dir {
            Direction::Dependents => "SELECT data FROM edges WHERE target=?1",
            Direction::Dependencies => "SELECT data FROM edges WHERE source=?1",
            Direction::Both => "SELECT data FROM edges WHERE source=?1 OR target=?1",
        };
        let mut stmt = self.conn.prepare(sql).map_err(st)?;
        let rows = stmt
            .query_map(params![sid], |r| r.get::<_, String>(0))
            .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(self.serve_edge(serde_json::from_str::<Edge>(&row.map_err(st)?)?));
        }
        Ok(out)
    }

    fn traverse(&self, start: &SymbolId, spec: &TraversalSpec) -> Result<Subgraph> {
        // One read snapshot for the whole walk (reachability, then its nodes and edges): a
        // writer committing between those statements (an index then a relink) would otherwise
        // pair old reachability with new rows. Only outside a caller's own batch.
        if self.conn.is_autocommit() {
            self.conn.execute_batch("BEGIN DEFERRED").map_err(st)?;
            let r = self.traverse_inner(start, spec);
            let _ = self.conn.execute_batch("COMMIT");
            return r;
        }
        self.traverse_inner(start, spec)
    }

    fn traverse_multi(&self, starts: &[SymbolId], spec: &TraversalSpec) -> Result<Subgraph> {
        // Resolve all seed sids in ONE query (an uninterned seed contributes nothing).
        let mut seed_sids: Vec<i64> = Vec::new();
        if !starts.is_empty() {
            let placeholders = vec!["?"; starts.len()].join(",");
            let sql = format!("SELECT sid FROM symbols WHERE sym IN ({placeholders})");
            let mut stmt = self.conn.prepare(&sql).map_err(st)?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(starts.iter().map(|s| s.0.as_str())),
                    |r| r.get::<_, i64>(0),
                )
                .map_err(st)?;
            for row in rows {
                seed_sids.push(row.map_err(st)?);
            }
        }

        // Reachable depths from the seed SET — ONE recursive CTE per direction (≤2), independent of
        // the seed count; all seeds excluded. Mirrors `traverse`'s `Both` merge (min depth).
        let (depths, depth_horizon) = match spec.direction {
            Direction::Both => {
                let (mut a, h1) = self.cte_reach_multi(&seed_sids, Direction::Dependents, spec)?;
                let (b, h2) = self.cte_reach_multi(&seed_sids, Direction::Dependencies, spec)?;
                for (k, v) in b {
                    a.entry(k).and_modify(|e| *e = (*e).min(v)).or_insert(v);
                }
                (a, h1 || h2)
            }
            d => self.cte_reach_multi(&seed_sids, d, spec)?,
        };
        // #225: each leg fetches `max_nodes + 1` rows (fencepost), so exactly `max_nodes` reachable
        // nodes is a complete walk and only a surplus row means the cap cut it.
        let (depths, node_cap) = cap_by_depth(depths, spec.max_nodes);

        // Nodes: each live seed + each reached node (dedup by symbol).
        let mut nodes = Vec::new();
        let mut node_seen = HashSet::new();
        for s in starts {
            if let Some(n) = self.get_node(s)? {
                if node_seen.insert(n.symbol.clone()) {
                    nodes.push(n);
                }
            }
        }
        for id in depths.keys() {
            if let Some(n) = self.get_node(&SymbolId(id.clone()))? {
                if node_seen.insert(n.symbol.clone()) {
                    nodes.push(n);
                }
            }
        }

        // Induced edges: neighbors of (seeds + reached) in the traversal direction (dedup).
        let mut edges = Vec::new();
        let mut seen = HashSet::new();
        let mut anchors: Vec<SymbolId> = starts.to_vec();
        anchors.extend(depths.keys().map(|k| SymbolId(k.clone())));
        for a in &anchors {
            for e in self.neighbors(a, spec.direction)? {
                // The walk's own admission rule (#361): an edge of a kind the spec did not ask
                // for, or below its confidence floor, is not part of the answer even when both
                // ends were reached over admitted edges.
                if !spec.admits(&e) {
                    continue;
                }
                if seen.insert(e.dedup_key()) {
                    edges.push(e);
                }
            }
        }

        Ok(self.serve_subgraph(
            Subgraph {
                nodes,
                edges,
                depths,
                ..Default::default()
            }
            .with_caps(node_cap, depth_horizon),
        ))
    }

    fn all_nodes(&self) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare("SELECT data FROM nodes").map_err(st)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?));
        }
        Ok(out)
    }

    fn all_edges(&self) -> Result<Vec<Edge>> {
        let mut stmt = self.conn.prepare("SELECT data FROM edges").map_err(st)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(self.serve_edge(serde_json::from_str::<Edge>(&row.map_err(st)?)?));
        }
        Ok(out)
    }

    fn unresolved_refs_for_name(&self, name: &str) -> Result<Vec<UnresolvedRef>> {
        use wicked_estate_core::{Location, Span};
        // from_sym is now INTEGER (sid); join symbols to resolve it back to the string sym.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.sym, u.raw_name, u.kind, u.file, u.line, u.start_byte, u.end_byte \
                 FROM unresolved_refs u \
                 JOIN symbols s ON s.sid = u.from_sym \
                 WHERE u.raw_name=?1",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            let (from_sym, raw_name, kind_json, file, line, start_byte, end_byte) =
                row.map_err(st)?;
            let kind = serde_json::from_str(&kind_json)?;
            // start_byte/end_byte read from their columns (admissibility F-B); the remaining
            // span fields are not persisted and reconstruct as 0.
            let location = Location::new(
                file,
                Span {
                    start_line: line as u32,
                    start_byte: start_byte as u32,
                    end_byte: end_byte as u32,
                    start_col: 0,
                    end_line: 0,
                    end_col: 0,
                },
            );
            out.push(UnresolvedRef {
                from: SymbolId(from_sym),
                raw_name,
                kind,
                location,
                hints: Default::default(),
            });
        }
        Ok(out)
    }

    fn count_unresolved_refs_from(&self, from: &[SymbolId]) -> Result<Option<u64>> {
        let from: BTreeSet<&str> = from.iter().map(|id| id.as_str()).collect();
        let from: Vec<&str> = from.into_iter().collect();
        let mut total = 0_u64;
        for chunk in from.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT COUNT(*) FROM unresolved_refs u JOIN symbols s ON s.sid = u.from_sym \
                 WHERE s.sym IN ({placeholders})"
            );
            let count: i64 = self
                .conn
                .prepare_cached(&sql)
                .map_err(st)?
                .query_row(rusqlite::params_from_iter(chunk.iter()), |r| r.get(0))
                .map_err(st)?;
            total += count as u64;
        }
        Ok(Some(total))
    }

    fn indexed_files(&self) -> Result<Vec<String>> {
        // Delegates to the inherent method of the same name, which the incremental CLI already
        // calls directly; the trait method exists so `index_path` — which sees a `dyn` store — can
        // reach the same rows (FINDING-067).
        SqliteStore::indexed_files(self)
    }

    fn file_digest(&self, file: &str) -> Result<Option<String>> {
        let digest: Option<String> = self
            .conn
            .query_row(
                "SELECT digest FROM files WHERE path=?1",
                params![file],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        Ok(digest)
    }

    fn file_git_sha(&self, file: &str) -> Result<Option<String>> {
        let sha: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT git_sha FROM files WHERE path=?1",
                params![file],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(st)?;
        Ok(sha.flatten())
    }

    fn repo_info(&self) -> Result<Option<RepoInfo>> {
        // If any of the repo_* meta keys are missing we treat it as "never set".
        let commit = self.meta_get("repo_commit")?;
        match commit {
            None => Ok(None),
            Some(c) => {
                let branch = self.meta_get("repo_branch")?;
                let remote = self.meta_get("repo_remote")?;
                let dirty = self.meta_get("repo_dirty")?.is_some_and(|v| v == "1");
                Ok(Some(RepoInfo {
                    commit: if c.is_empty() { None } else { Some(c) },
                    branch: branch.filter(|s| !s.is_empty()),
                    remote: remote.filter(|s| !s.is_empty()),
                    dirty,
                }))
            }
        }
    }

    fn changes_since(&self, cursor: u64) -> Result<Vec<Change>> {
        // Cap per-call: 10_000 rows. Callers loop until they receive fewer than 10_000 rows.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT seq, op, target FROM changes \
                 WHERE seq > ?1 ORDER BY seq ASC LIMIT 10000",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![cursor as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, op_str, target) = row.map_err(st)?;
            let op = match op_str.as_str() {
                "remove" => ChangeOp::Remove,
                _ => ChangeOp::Upsert,
            };
            out.push(Change {
                seq: seq as u64,
                op,
                target,
            });
        }
        Ok(out)
    }

    fn edge_history(&self, file: &str) -> Result<Vec<HistoricalEdge>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT archived_seq, git_sha, edge_json FROM edge_history \
                 WHERE file=?1 ORDER BY archived_seq DESC",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![file], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            let (archived_seq, git_sha, edge_json) = row.map_err(st)?;
            let edge: Edge = serde_json::from_str(&edge_json)?;
            out.push(HistoricalEdge {
                git_sha,
                archived_seq: archived_seq as u64,
                edge: self.serve_edge(edge),
            });
        }
        Ok(out)
    }

    fn file_call_refs(&self, file: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT refs FROM file_call_refs WHERE path=?1",
                params![file],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(st)
    }

    fn file_content(&self, file: &str) -> Result<Option<String>> {
        // #405 serve-time guard: an unmigrated store's text may hold secret values.
        if self.redaction_pending() {
            return Ok(None);
        }
        // Resolve via the content-addressed join: files.git_sha → content.blob.
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT c.blob FROM files f \
                 JOIN content c ON c.git_sha = f.git_sha \
                 WHERE f.path=?1",
                params![file],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map_err(st)?;
        match blob {
            None => Ok(None),
            Some(b) => {
                let bytes = zstd::decode_all(&b[..])
                    .map_err(|e| Error::Storage(format!("zstd decode: {e}")))?;
                let text = String::from_utf8(bytes)
                    .map_err(|e| Error::Storage(format!("content utf8: {e}")))?;
                Ok(Some(text))
            }
        }
    }

    fn symbol_source(&self, node: &Node) -> Result<Option<String>> {
        let span = node.location.span;
        if span.start_byte == 0 && span.end_byte == 0 {
            return Ok(None);
        }
        let text = match self.file_content(&node.location.file)? {
            Some(t) => t,
            None => return Ok(None),
        };
        let start = span.start_byte as usize;
        let end = span.end_byte as usize;
        if start > end || end > text.len() {
            return Ok(None);
        }
        // tree-sitter byte offsets are always on valid UTF-8 character boundaries.
        // We still guard with is_char_boundary to surface any unexpected violation as
        // None rather than a panic.
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return Ok(None);
        }
        Ok(Some(text[start..end].to_string()))
    }

    fn node_semantics(&self, symbol: &SymbolId) -> Result<Option<NodeSemantics>> {
        // Look up sid without creating an intern row (SELECT-only, no INSERT).
        let sid: Option<i64> = self
            .conn
            .query_row(
                "SELECT sid FROM symbols WHERE sym=?1",
                params![symbol.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        let sid = match sid {
            Some(s) => s,
            None => return Ok(None), // symbol never seen → no node, no semantics
        };
        // Only return Some when at least one semantic column has been written.
        // `description IS NOT NULL OR requirement IS NOT NULL OR requirement_validated != 0`
        // distinguishes "never annotated" (all defaults) from "annotated to empty string/false".
        #[allow(clippy::type_complexity)]
        let row: Option<(
            Option<String>,
            Option<String>,
            i64,
            Option<String>,
            Option<i64>,
        )> = self
            .conn
            .query_row(
                "SELECT description, requirement, requirement_validated, \
                        requirement_validated_by, requirement_validated_at \
                 FROM nodes \
                 WHERE symbol=?1 \
                   AND (description IS NOT NULL \
                        OR requirement IS NOT NULL \
                        OR requirement_validated != 0 \
                        OR requirement_validated_by IS NOT NULL \
                        OR requirement_validated_at IS NOT NULL)",
                params![sid],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(st)?;
        match row {
            None => Ok(None), // node row exists but no semantic annotation has been set
            Some((description, requirement, validated_int, by, at)) => Ok(Some(NodeSemantics {
                description: description.map(|d| self.serve_text(d)),
                requirement: requirement.map(|r| self.serve_text(r)),
                requirement_validated: validated_int != 0,
                // NULL on a row written before authorship existed: a claim nobody signed. Surfaced
                // rather than defaulted to a plausible-looking actor.
                requirement_validated_by: by,
                requirement_validated_at: at,
            })),
        }
    }

    fn semantics_in_files(&self, files: &[&str]) -> Result<Vec<(String, SymbolId, NodeSemantics)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.sym, n.description, n.requirement, n.requirement_validated, \
                        n.requirement_validated_by, n.requirement_validated_at \
                 FROM nodes n JOIN symbols s ON s.sid = n.symbol \
                 WHERE n.file = ?1 \
                   AND (n.description IS NOT NULL OR n.requirement IS NOT NULL \
                        OR n.requirement_validated != 0 \
                        OR n.requirement_validated_by IS NOT NULL \
                        OR n.requirement_validated_at IS NOT NULL)",
            )
            .map_err(st)?;
        let mut out = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for file in files {
            if !seen.insert(*file) {
                continue;
            }
            let rows = stmt
                .query_map(params![file], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        NodeSemantics {
                            description: r.get(1)?,
                            requirement: r.get(2)?,
                            requirement_validated: r.get::<_, i64>(3)? != 0,
                            requirement_validated_by: r.get(4)?,
                            requirement_validated_at: r.get(5)?,
                        },
                    ))
                })
                .map_err(st)?;
            for row in rows {
                let (sym, sem) = row.map_err(st)?;
                out.push(((*file).to_string(), SymbolId(sym), sem));
            }
        }
        Ok(out)
    }

    fn find_by_requirement(&self, requirement: &str) -> Result<Vec<Node>> {
        // SELECT node data for every node whose `requirement` column matches.
        // Join symbols to ensure the node's string SymbolId is reconstructed correctly via `data`.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT n.data FROM nodes n \
                 WHERE n.requirement=?1 \
                 ORDER BY n.symbol",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![requirement], |r| r.get::<_, String>(0))
            .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?));
        }
        Ok(out)
    }

    fn annotations(&self, symbol: &SymbolId) -> Result<Vec<Annotation>> {
        // #405: annotations of an unmigrated store pass the token-shape scrub when served.
        let pending = self.redaction_pending();
        let sid: Option<i64> = self
            .conn
            .query_row(
                "SELECT sid FROM symbols WHERE sym = ?1",
                params![symbol.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        let sid = match sid {
            Some(s) => s,
            None => return Ok(vec![]),
        };
        // Order by ts then id so identical-ts rows have a stable, insertion order.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT key, value, confidence, provenance, author, ts, type, source_type, extraction_method, last_verified
                 FROM annotations WHERE node_sym = ?1 ORDER BY ts ASC, id ASC",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![sid], |r| {
                Ok(Annotation {
                    key: r.get(0)?,
                    value: r.get(1)?,
                    confidence: r.get(2)?,
                    provenance: r.get(3)?,
                    author: r.get(4)?,
                    ts: r.get(5)?,
                    r#type: r.get(6)?,
                    source_type: r.get(7)?,
                    extraction_method: r.get(8)?,
                    last_verified: r.get(9)?,
                })
            })
            .map_err(st)?
            .filter_map(|r| r.ok())
            .map(|mut a: Annotation| {
                if pending {
                    wicked_estate_core::redact::scrub_annotation(&mut a);
                }
                a
            })
            .collect();
        Ok(rows)
    }

    fn annotations_by_type(&self, ty: &str) -> Result<Vec<(SymbolId, Annotation)>> {
        // Join annotations → symbols to resolve node_sym (sid) back to the string SymbolId.
        // idx_annotations_type backs the WHERE; ordered by symbol then ts for determinism.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.sym, a.key, a.value, a.confidence, a.provenance, a.author, a.ts, a.type, a.source_type, a.extraction_method, a.last_verified
                 FROM annotations a
                 JOIN symbols s ON s.sid = a.node_sym
                 WHERE a.type = ?1
                 ORDER BY s.sym ASC, a.ts ASC, a.id ASC",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![ty], |r| {
                Ok((
                    SymbolId(r.get::<_, String>(0)?),
                    Annotation {
                        key: r.get(1)?,
                        value: r.get(2)?,
                        confidence: r.get(3)?,
                        provenance: r.get(4)?,
                        author: r.get(5)?,
                        ts: r.get(6)?,
                        r#type: r.get(7)?,
                        source_type: r.get(8)?,
                        extraction_method: r.get(9)?,
                        last_verified: r.get(10)?,
                    },
                ))
            })
            .map_err(st)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(self.serve_pairs(rows))
    }

    fn annotations_stale_since(&self, cutoff: i64) -> Result<Vec<(SymbolId, Annotation)>> {
        // Freshness read: every annotation last verified STRICTLY BEFORE `cutoff`. Never-verified
        // rows (last_verified = 0) fall out for any positive cutoff. idx_annotations_last_verified
        // backs the range scan; ordered by symbol then ts, parallel to annotations_by_type.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.sym, a.key, a.value, a.confidence, a.provenance, a.author, a.ts, a.type, a.source_type, a.extraction_method, a.last_verified
                 FROM annotations a
                 JOIN symbols s ON s.sid = a.node_sym
                 WHERE a.last_verified < ?1
                 ORDER BY s.sym ASC, a.ts ASC, a.id ASC",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![cutoff], |r| {
                Ok((
                    SymbolId(r.get::<_, String>(0)?),
                    Annotation {
                        key: r.get(1)?,
                        value: r.get(2)?,
                        confidence: r.get(3)?,
                        provenance: r.get(4)?,
                        author: r.get(5)?,
                        ts: r.get(6)?,
                        r#type: r.get(7)?,
                        source_type: r.get(8)?,
                        extraction_method: r.get(9)?,
                        last_verified: r.get(10)?,
                    },
                ))
            })
            .map_err(st)?
            .filter_map(|r| r.ok())
            .collect();
        Ok(self.serve_pairs(rows))
    }

    fn symbol_epoch(&self, id: &SymbolId) -> Result<Option<u64>> {
        // The JOIN on nodes makes "live node exists" and "the symbol's gen" one atomic read: a row is
        // returned ONLY when the sid has both an interned `symbols` row AND a live `nodes` row. No
        // live node (never indexed / edge-endpoint-only / removed-not-readded) → no row → None.
        let epoch: Option<i64> = self
            .conn
            .query_row(
                "SELECT s.gen FROM symbols s JOIN nodes n ON n.symbol = s.sid WHERE s.sym = ?1",
                params![id.0],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        Ok(epoch.map(|g| g as u64))
    }

    fn edge_supports(
        &self,
        source: &SymbolId,
        target: &SymbolId,
        kind: &EdgeKind,
    ) -> Result<Vec<EdgeSupport>> {
        if !self.support_tables_present()? {
            return Ok(Vec::new());
        }
        let (Some(src), Some(tgt)) = (self.lookup_sid(&source.0)?, self.lookup_sid(&target.0)?)
        else {
            return Ok(Vec::new());
        };
        let kind = serde_json::to_string(kind)?;
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT s.producer, s.snapshot, o.generation, s.fact_id, s.data \
                 FROM edge_supports s JOIN support_owners o \
                   ON o.producer = s.producer AND o.snapshot = s.snapshot \
                 WHERE s.source=?1 AND s.target=?2 AND s.kind=?3 \
                 ORDER BY s.producer, s.snapshot, s.fact_id",
            )
            .map_err(st)?;
        let rows = stmt
            .query_map(params![src, tgt, kind], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            let (producer, snapshot, generation, fact_id, data) = row.map_err(st)?;
            out.push(EdgeSupport::new(
                SupportOwner::new(producer, snapshot)?,
                generation as u64,
                fact_id,
                self.serve_edge(serde_json::from_str(&data)?),
            ));
        }
        Ok(out)
    }

    fn support_generation(&self, owner: &SupportOwner) -> Result<Option<u64>> {
        if !self.support_tables_present()? {
            return Ok(None);
        }
        let generation: Option<i64> = self
            .conn
            .query_row(
                "SELECT generation FROM support_owners WHERE producer=?1 AND snapshot=?2",
                params![owner.producer, owner.snapshot],
                |r| r.get(0),
            )
            .optional()
            .map_err(st)?;
        Ok(generation.map(|g| g as u64))
    }

    fn support_owners(&self) -> Result<Vec<SupportOwnerState>> {
        if !self.support_tables_present()? {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT producer, snapshot, generation FROM support_owners ORDER BY producer, snapshot")
            .map_err(st)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(st)?;
        let mut out = Vec::new();
        for row in rows {
            let (producer, snapshot, generation) = row.map_err(st)?;
            out.push(SupportOwnerState::new(
                SupportOwner::new(producer, snapshot)?,
                generation as u64,
            ));
        }
        Ok(out)
    }

    fn stats(&self) -> Result<GraphStats> {
        let node_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
            .map_err(st)?;
        let edge_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM edges", [], |r| r.get(0))
            .map_err(st)?;
        let file_kind = serde_json::to_string(&NodeKind::File)?;
        let file_count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE kind=?1",
                params![file_kind],
                |r| r.get(0),
            )
            .map_err(st)?;
        let unresolved_ref_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM unresolved_refs", [], |r| r.get(0))
            .map_err(st)?;

        let mut nodes_by_kind = BTreeMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT kind, COUNT(*) FROM nodes GROUP BY kind")
                .map_err(st)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
                })
                .map_err(st)?;
            for row in rows {
                let (k, c) = row.map_err(st)?;
                nodes_by_kind.insert(k, c);
            }
        }
        let mut edges_by_kind = BTreeMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT kind, COUNT(*) FROM edges GROUP BY kind")
                .map_err(st)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
                })
                .map_err(st)?;
            for row in rows {
                let (k, c) = row.map_err(st)?;
                edges_by_kind.insert(k, c);
            }
        }

        let page_count: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .map_err(st)?;
        let page_size: i64 = self
            .conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .map_err(st)?;
        let db_size_bytes = (page_count * page_size) as u64;

        Ok(GraphStats {
            node_count: node_count as u64,
            edge_count: edge_count as u64,
            file_count: file_count as u64,
            unresolved_ref_count: unresolved_ref_count as u64,
            nodes_by_kind,
            edges_by_kind,
            db_size_bytes,
        })
    }
}

impl SymbolIndex for SqliteStore {
    fn by_name(&self, name: &str) -> Vec<Node> {
        let query = SymbolQuery {
            exact_name: Some(name.to_string()),
            ..Default::default()
        };
        self.find_symbols(&query).unwrap_or_default()
    }
    fn get(&self, id: &SymbolId) -> Option<Node> {
        self.get_node(id).ok().flatten()
    }
    fn all_nodes(&self) -> wicked_estate_core::Result<Vec<Node>> {
        GraphRead::all_nodes(self)
    }
}

// ── graph helper queries ─────────────────────────────────────────────────────

impl SqliteStore {
    /// Returns all non-file nodes that have no in-edges (no callers/importers) — i.e. entrypoints.
    pub fn entrypoint_nodes(&self) -> Result<Vec<Node>> {
        let file_kind = serde_json::to_string(&NodeKind::File)?;
        let calls_kind = serde_json::to_string(&EdgeKind::Calls)?;
        let imports_kind = serde_json::to_string(&EdgeKind::Imports)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT n.data FROM nodes n \
                 WHERE n.kind != ?1 \
                   AND NOT EXISTS (SELECT 1 FROM edges e \
                                   WHERE e.target = n.symbol \
                                     AND e.kind IN (?2, ?3))",
            )
            .map_err(st)?;
        let mut out = Vec::new();
        let rows = stmt
            .query_map(params![file_kind, calls_kind, imports_kind], |r| {
                r.get::<_, String>(0)
            })
            .map_err(st)?;
        for row in rows {
            let node = self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?);
            // TS-S1: a synthetic value-flow slot has NO `Calls`/`Imports` edge in either
            // direction by construction, so it matches every one of these three shape queries —
            // 100% of them. `dead-code` on a TypeScript repo became mostly synthetic locals.
            // These answer questions about code structure; the predicate is the one in
            // `wicked_estate_core::flow`, filtered after deserialization so there is no
            // backend-specific JSON predicate to keep in sync.
            if is_structural_symbol(&node) {
                out.push(node);
            }
        }
        Ok(out)
    }

    /// Returns all non-file nodes that have no out-edges (call nothing / import nothing) — i.e. leaves.
    pub fn leaf_nodes(&self) -> Result<Vec<Node>> {
        let file_kind = serde_json::to_string(&NodeKind::File)?;
        let calls_kind = serde_json::to_string(&EdgeKind::Calls)?;
        let imports_kind = serde_json::to_string(&EdgeKind::Imports)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT n.data FROM nodes n \
                 WHERE n.kind != ?1 \
                   AND NOT EXISTS (SELECT 1 FROM edges e \
                                   WHERE e.source = n.symbol \
                                     AND e.kind IN (?2, ?3))",
            )
            .map_err(st)?;
        let mut out = Vec::new();
        let rows = stmt
            .query_map(params![file_kind, calls_kind, imports_kind], |r| {
                r.get::<_, String>(0)
            })
            .map_err(st)?;
        for row in rows {
            let node = self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?);
            // TS-S1: a synthetic value-flow slot has NO `Calls`/`Imports` edge in either
            // direction by construction, so it matches every one of these three shape queries —
            // 100% of them. `dead-code` on a TypeScript repo became mostly synthetic locals.
            // These answer questions about code structure; the predicate is the one in
            // `wicked_estate_core::flow`, filtered after deserialization so there is no
            // backend-specific JSON predicate to keep in sync.
            if is_structural_symbol(&node) {
                out.push(node);
            }
        }
        Ok(out)
    }

    /// Returns all non-file nodes with no in-edges AND no out-edges — dead code candidates.
    pub fn isolated_nodes(&self) -> Result<Vec<Node>> {
        let file_kind = serde_json::to_string(&NodeKind::File)?;
        let calls_kind = serde_json::to_string(&EdgeKind::Calls)?;
        let imports_kind = serde_json::to_string(&EdgeKind::Imports)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT n.data FROM nodes n \
                 WHERE n.kind != ?1 \
                   AND NOT EXISTS (SELECT 1 FROM edges e \
                                   WHERE e.target = n.symbol \
                                     AND e.kind IN (?2, ?3)) \
                   AND NOT EXISTS (SELECT 1 FROM edges e \
                                   WHERE e.source = n.symbol \
                                     AND e.kind IN (?2, ?3))",
            )
            .map_err(st)?;
        let mut out = Vec::new();
        let rows = stmt
            .query_map(params![file_kind, calls_kind, imports_kind], |r| {
                r.get::<_, String>(0)
            })
            .map_err(st)?;
        for row in rows {
            let node = self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?);
            // TS-S1: a synthetic value-flow slot has NO `Calls`/`Imports` edge in either
            // direction by construction, so it matches every one of these three shape queries —
            // 100% of them. `dead-code` on a TypeScript repo became mostly synthetic locals.
            // These answer questions about code structure; the predicate is the one in
            // `wicked_estate_core::flow`, filtered after deserialization so there is no
            // backend-specific JSON predicate to keep in sync.
            if is_structural_symbol(&node) {
                out.push(node);
            }
        }
        Ok(out)
    }

    /// Returns all non-file nodes whose serialized kind matches `kind`.
    /// Pass `""` or `"all"` to return all non-file nodes.
    pub fn nodes_by_kind(&self, kind: &str) -> Result<Vec<Node>> {
        let all = kind.is_empty() || kind.eq_ignore_ascii_case("all");
        let file_kind = serde_json::to_string(&NodeKind::File)?;
        if all {
            let mut stmt = self
                .conn
                .prepare("SELECT data FROM nodes WHERE kind != ?1")
                .map_err(st)?;
            let mut out = Vec::new();
            let rows = stmt
                .query_map(params![file_kind], |r| r.get::<_, String>(0))
                .map_err(st)?;
            for row in rows {
                out.push(self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?));
            }
            Ok(out)
        } else {
            let kind_json = format!("\"{}\"", kind.to_lowercase());
            let mut stmt = self
                .conn
                .prepare("SELECT data FROM nodes WHERE kind = ?1")
                .map_err(st)?;
            let mut out = Vec::new();
            let rows = stmt
                .query_map(params![kind_json], |r| r.get::<_, String>(0))
                .map_err(st)?;
            for row in rows {
                out.push(self.serve_node(serde_json::from_str::<Node>(&row.map_err(st)?)?));
            }
            Ok(out)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests — W5.2 vector storage (SqliteStore)
// ─────────────────────────────────────────────────────────────────────────────

impl SqliteStore {
    /// The walk itself; [`GraphRead::traverse`] runs it inside one read snapshot.
    fn traverse_inner(&self, start: &SymbolId, spec: &TraversalSpec) -> Result<Subgraph> {
        // `Both` ORs the two directions' horizon flags: a cut in EITHER direction makes the
        // merged subgraph incomplete.
        let (depths, depth_horizon) = match spec.direction {
            Direction::Both => {
                let (mut a, h1) = self.cte_reach(start, Direction::Dependents, spec)?;
                let (b, h2) = self.cte_reach(start, Direction::Dependencies, spec)?;
                for (k, v) in b {
                    a.entry(k).and_modify(|e| *e = (*e).min(v)).or_insert(v);
                }
                (a, h1 || h2)
            }
            d => self.cte_reach(start, d, spec)?,
        };
        // #225: each leg fetches `max_nodes + 1` rows (fencepost), so exactly `max_nodes` reachable
        // nodes is a complete walk and only a surplus row means the cap cut it.
        let (depths, node_cap) = cap_by_depth(depths, spec.max_nodes);

        let mut nodes = Vec::new();
        if let Some(n) = self.get_node(start)? {
            nodes.push(n);
        }
        for id in depths.keys() {
            if let Some(n) = self.get_node(&SymbolId(id.clone()))? {
                nodes.push(n);
            }
        }

        // Induced edges: neighbors of start + reached nodes in the traversal direction.
        let mut edges = Vec::new();
        let mut seen = HashSet::new();
        let mut anchors: Vec<SymbolId> = vec![start.clone()];
        anchors.extend(depths.keys().map(|k| SymbolId(k.clone())));
        for a in &anchors {
            for e in self.neighbors(a, spec.direction)? {
                // The walk's own admission rule (#361): an edge of a kind the spec did not ask
                // for, or below its confidence floor, is not part of the answer even when both
                // ends were reached over admitted edges.
                if !spec.admits(&e) {
                    continue;
                }
                if seen.insert(e.dedup_key()) {
                    edges.push(e);
                }
            }
        }

        Ok(self.serve_subgraph(
            Subgraph {
                nodes,
                edges,
                depths,
                ..Default::default()
            }
            .with_caps(node_cap, depth_horizon),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wicked_estate_core::ValidationClaim;

    fn sym(s: &str) -> SymbolId {
        SymbolId(s.to_string())
    }

    fn unit_vec(dim: usize, i: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        v[i] = 1.0;
        v
    }

    fn open() -> SqliteStore {
        SqliteStore::in_memory().expect("in-memory store")
    }

    /// Build a minimal on-disk node for the WAL-checkpoint tests below.
    fn wal_test_node(name: &str) -> Node {
        use wicked_estate_core::{Language, Location, Span};
        Node::new(
            sym(name),
            NodeKind::Function,
            name,
            Language::new("rust"),
            Location::new(format!("wal_test/{name}.rs"), Span::ZERO),
        )
    }

    /// WAL checkpointing (perf #5): a TRUNCATE checkpoint must empty the `-wal` file, reads must
    /// survive it (the 256MB `mmap_size` remap is SQLite-internal), the WAL must restart cleanly
    /// for later writes, and the method must leave the connection's pragmas as it found them.
    #[test]
    fn checkpoint_truncate_empties_wal_and_reads_survive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ckpt.db");
        let wal = dir.path().join("ckpt.db-wal");

        let mut store = SqliteStore::open(&path).expect("open store");
        // open() must arm the autocheckpoint backstop (512 pages ≈ 2MB).
        let auto: i64 = store
            .conn
            .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
            .expect("read wal_autocheckpoint");
        assert_eq!(auto, 512, "open() must set the wal_autocheckpoint backstop");

        let nodes: Vec<Node> = (0..64)
            .map(|i| wal_test_node(&format!("wal_n{i}")))
            .collect();
        store.upsert_nodes(&nodes).expect("seed nodes");
        let wal_before = std::fs::metadata(&wal)
            .expect("wal exists after writes")
            .len();
        assert!(wal_before > 0, "writes must land in the WAL first");

        let stats = store.checkpoint_truncate().expect("checkpoint");
        assert!(!stats.busy, "no concurrent reader ⇒ the truncate completes");
        assert!(stats.log_frames >= 0, "WAL-mode db reports its frame count");
        assert_eq!(
            stats.checkpointed_frames, stats.log_frames,
            "every frame must reach the main db file"
        );
        assert_eq!(
            std::fs::metadata(&wal).expect("wal file kept").len(),
            0,
            "TRUNCATE must leave a zero-byte -wal"
        );
        // The method restores the busy timeout it found (open() sets 30s).
        let timeout: i64 = store
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .expect("read busy_timeout");
        assert_eq!(
            timeout, 30000,
            "busy_timeout must be restored after the checkpoint"
        );

        // Reads survive the truncate…
        for i in 0..64 {
            assert!(
                store
                    .get_node(&sym(&format!("wal_n{i}")))
                    .expect("read after truncate")
                    .is_some(),
                "node wal_n{i} must survive a TRUNCATE checkpoint"
            );
        }
        // …and the WAL restarts cleanly for later writes.
        store
            .upsert_nodes(&[wal_test_node("wal_after")])
            .expect("write after truncate");
        assert!(
            store
                .get_node(&sym("wal_after"))
                .expect("read post-truncate write")
                .is_some()
        );
    }

    /// WAL checkpointing (perf #5): pin SQLite's `wal_checkpoint` row contract that the
    /// `checkpoint_truncate` decode relies on — on a NON-WAL database the pragma is a harmless
    /// no-op reporting `busy=0` with the `-1` frame sentinels (the `-1` never appears in the
    /// busy column; its domain is exactly {0,1}, and real failures surface as statement errors,
    /// not row values). This is what makes `busy == 1` the complete busy decode.
    #[test]
    fn non_wal_checkpoint_pragma_contract() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rollback.db");
        let conn = Connection::open(&path).expect("raw open");
        // Explicitly a rollback-journal (non-WAL) database.
        conn.execute_batch(
            "PRAGMA journal_mode=DELETE; CREATE TABLE t(x); INSERT INTO t VALUES (1);",
        )
        .expect("seed non-WAL db");
        let (busy, log, ckpt): (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .expect("checkpoint on a non-WAL db is a no-op, not an error");
        assert_eq!(busy, 0, "non-WAL is SQLITE_OK — busy must be 0, never -1");
        assert_eq!(log, -1, "the -1 sentinel lives in the log column");
        assert_eq!(ckpt, -1, "…and the checkpointed column");
        // Matches the no-op Default exactly, so both sources of the struct agree.
        assert_eq!(
            WalCheckpointStats {
                busy: busy == 1,
                log_frames: log,
                checkpointed_frames: ckpt
            },
            WalCheckpointStats::default()
        );
    }

    /// WAL checkpointing (perf #5): the `Default` no-op result (what non-WAL backends return)
    /// must carry the documented `-1` "no WAL here" sentinels — NOT derived zeros, which would be
    /// indistinguishable from a real, fully-checkpointed WAL with 0 frames.
    #[test]
    fn default_stats_carry_the_no_wal_sentinels() {
        let stats = WalCheckpointStats::default();
        assert!(!stats.busy);
        assert_eq!(
            stats.log_frames, -1,
            "the no-op default must use the -1 sentinel, not 0 (an empty WAL)"
        );
        assert_eq!(stats.checkpointed_frames, -1);
        // And it must differ from a REAL empty-WAL checkpoint (0 frames), which is exactly what
        // a fresh WAL-mode store reports after a completed truncate.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = SqliteStore::open(dir.path().join("fresh.db")).expect("open store");
        let real = store.checkpoint_truncate().expect("checkpoint");
        assert!(
            real.log_frames >= 0,
            "a WAL-mode db reports real frame counts"
        );
        assert_ne!(
            real, stats,
            "a live WAL result must be distinguishable from the non-WAL no-op"
        );
    }

    /// WAL checkpointing (perf #5), the blast-radius contract: a concurrent read-only holder
    /// (the gate-hook subprocess shape — `open_readonly` rides the WAL) makes TRUNCATE return
    /// `busy: true` and defer. It must never error, never block on the 30s busy timeout, and
    /// never disturb the reader's snapshot; once the reader is gone the next call completes.
    #[test]
    fn checkpoint_truncate_defers_busy_while_a_reader_rides_the_wal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("busy.db");
        let wal = dir.path().join("busy.db-wal");

        let mut store = SqliteStore::open(&path).expect("open store");
        store
            .upsert_nodes(&[wal_test_node("busy_n0"), wal_test_node("busy_n1")])
            .expect("seed nodes");

        // A read-only connection with a PINNED snapshot (deferred txn + first read), exactly what
        // a gate-hook subprocess holds mid-recall. Its read mark sits in the WAL.
        let reader = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("readonly conn");
        reader.execute_batch("BEGIN;").expect("begin read txn");
        let seen_at_begin: i64 = reader
            .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
            .expect("pin the read snapshot");
        assert_eq!(seen_at_begin, 2);

        // New frames PAST the reader's mark ⇒ neither backfill nor restart can complete.
        store
            .upsert_nodes(&[wal_test_node("busy_n2")])
            .expect("write past the reader mark");

        let deferred = store
            .checkpoint_truncate()
            .expect("busy is a result, not an error");
        assert!(
            deferred.busy,
            "a live reader in the WAL must defer the truncate (busy=1), not block or fail"
        );
        assert!(
            std::fs::metadata(&wal).expect("wal exists").len() > 0,
            "a deferred truncate leaves the WAL in place"
        );
        // The reader's snapshot is untouched by the attempt.
        let seen_after: i64 = reader
            .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
            .expect("reader survives the checkpoint attempt");
        assert_eq!(seen_after, seen_at_begin, "snapshot isolation must hold");

        // Reader gone ⇒ the deferred checkpoint completes on the next call.
        reader.execute_batch("COMMIT;").expect("end read txn");
        drop(reader);
        let done = store
            .checkpoint_truncate()
            .expect("checkpoint after reader");
        assert!(!done.busy, "no reader left ⇒ the truncate completes");
        assert_eq!(std::fs::metadata(&wal).expect("wal file kept").len(), 0);
        for name in ["busy_n0", "busy_n1", "busy_n2"] {
            assert!(
                store
                    .get_node(&sym(name))
                    .expect("read after truncate")
                    .is_some(),
                "node {name} must survive the deferred-then-completed checkpoint"
            );
        }
    }

    /// Migration-on-open (wicked-estate#152): a database created BEFORE the `node_files`
    /// contribution table existed — simulated faithfully by dropping the table from a
    /// current-schema DB (every other table at current shape, `nodes` populated) — must, on the
    /// next open, (a) regain the table via SCHEMA, (b) get one seeded contribution per existing
    /// node with `is_def` derived from the stored JSON's `metadata.is_declaration`, and (c) have
    /// those seeded rows participate fully in the survivor logic. The seed is single-shot
    /// (emptiness-gated), so a later open never duplicates or resurrects contributions.
    #[test]
    fn redaction_migration_drops_a_symbol_that_collides_after_scrubbing() {
        // Review x0-r2/r3: two symbol ids that differ only inside a token-shaped literal scrub to
        // the same string. No row is orphaned and no copy of an id is left inconsistent: one
        // identity survives (masked), the other is dropped with everything referencing it.
        let mut s = SqliteStore::in_memory().unwrap();
        let a = format!("route synthetic /r/ghp_{}:", "A".repeat(36));
        let b = format!("route synthetic /r/ghp_{}:", "B".repeat(36));
        let na = Node::new(
            wicked_estate_core::SymbolId(a.clone()),
            wicked_estate_core::NodeKind::Other("route".into()),
            "a",
            wicked_estate_core::Language::new("java"),
            wicked_estate_core::Location::new("x.java", wicked_estate_core::Span::ZERO),
        );
        let nb = Node::new(
            wicked_estate_core::SymbolId(b.clone()),
            wicked_estate_core::NodeKind::Other("route".into()),
            "b",
            wicked_estate_core::Language::new("java"),
            wicked_estate_core::Location::new("x.java", wicked_estate_core::Span::ZERO),
        );
        // Insert raw (the write backstop would mask them): symbols, nodes and an edge each.
        s.conn
            .execute("INSERT INTO symbols(sym) VALUES(?1), (?2)", params![a, b])
            .unwrap();
        for (sid, n) in [(1i64, &na), (2i64, &nb)] {
            s.conn
                .execute(
                    "INSERT INTO nodes(symbol,name,kind,language,file,data,scope) VALUES(?1,?2,'route','java','x.java',?3,'')",
                    params![sid, n.name, serde_json::to_string(n).unwrap()],
                )
                .unwrap();
        }
        s.conn
            .execute(
                "INSERT INTO edges(source,target,kind,confidence,file,data) VALUES(2,1,'\"calls\"',1.0,'x.java','{}')",
                [],
            )
            .unwrap();
        s.conn
            .execute("INSERT INTO files(path, digest) VALUES('x.java', 'd')", [])
            .unwrap();
        s.conn
            .execute("DELETE FROM meta WHERE k='redaction_epoch'", [])
            .unwrap();
        s.migrate_redaction(&|_, t| t.to_string(), "test").unwrap();
        let syms: Vec<(i64, String)> = s
            .conn
            .prepare("SELECT sid, sym FROM symbols")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(syms.len(), 1, "one masked identity survives: {syms:?}");
        assert!(
            !syms[0].1.contains("ghp_AAAA") && !syms[0].1.contains("ghp_BBBB"),
            "{syms:?}"
        );
        let orphans: i64 = s
            .conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM nodes WHERE symbol NOT IN (SELECT sid FROM symbols)) \
                      + (SELECT COUNT(*) FROM edges WHERE source NOT IN (SELECT sid FROM symbols) \
                                                        OR target NOT IN (SELECT sid FROM symbols))",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0, "no node or edge references a dropped identity");
        let json: String = s
            .conn
            .query_row("SELECT data FROM nodes", [], |r| r.get(0))
            .unwrap();
        let n: Node = serde_json::from_str(&json).unwrap();
        assert_eq!(
            n.symbol.0, syms[0].1,
            "the serialized id equals the interned id"
        );
    }

    #[test]
    fn sqlite_pre_contribution_db_migrates_on_open() {
        use wicked_estate_core::{Language, Location, Span};
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.db");
        let mknode = |name: &str, file: &str, decl: bool| {
            let n = Node::new(
                sym(name),
                NodeKind::Function,
                name,
                Language::new("cpp"),
                Location::new(file, Span::ZERO),
            );
            if decl { n.as_declaration() } else { n }
        };
        // (1) Create a current DB with two nodes, then strip the contribution table.
        {
            let mut store = SqliteStore::open(&path).expect("create db");
            store
                .upsert_nodes(&[
                    mknode("legacy_decl", "legacy/a.h", true),
                    mknode("legacy_def", "legacy/b.cpp", false),
                ])
                .expect("seed nodes");
        }
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch("DROP TABLE node_files")
                .expect("strip node_files (pre-#152 fixture)");
        }
        // (2) Re-open: SCHEMA re-creates the table; the emptiness-gated migration seeds one
        // contribution per node.
        {
            let mut store = SqliteStore::open(&path).expect("migrating open");
            let (rows, decl_is_def, def_is_def): (i64, i64, i64) = store
                .conn
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM node_files), \
                            (SELECT nf.is_def FROM node_files nf \
                              JOIN symbols s ON s.sid = nf.symbol WHERE s.sym='legacy_decl'), \
                            (SELECT nf.is_def FROM node_files nf \
                              JOIN symbols s ON s.sid = nf.symbol WHERE s.sym='legacy_def')",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .expect("inspect seeded contributions");
            assert_eq!(rows, 2, "one seeded contribution per pre-existing node");
            assert_eq!(
                decl_is_def, 0,
                "seed must derive is_def from the stored metadata.is_declaration"
            );
            assert_eq!(
                def_is_def, 1,
                "an unmarked legacy record seeds as a definition"
            );

            // (3) Seeded rows participate in the survivor logic: add a definition contribution
            // for the declaration-only symbol; the definition takes the primary; removing it
            // re-homes the node onto the SEEDED contribution instead of deleting it.
            store
                .upsert_nodes(&[mknode("legacy_decl", "legacy/a.cpp", false)])
                .expect("add def contribution");
            let got = store
                .get_node(&sym("legacy_decl"))
                .expect("get")
                .expect("node");
            assert_eq!(
                got.location.file, "legacy/a.cpp",
                "the definition contribution takes the primary over the seeded declaration"
            );
            store.remove_file("legacy/a.cpp").expect("remove def file");
            let got = store.get_node(&sym("legacy_decl")).expect("get").expect(
                "node must survive re-homed to the SEEDED contribution — the migration's point",
            );
            assert_eq!(got.location.file, "legacy/a.h");
            // A single-contribution legacy node still deletes normally.
            store.remove_file("legacy/b.cpp").expect("remove b");
            assert!(store.get_node(&sym("legacy_def")).expect("get").is_none());
        }
        // (4) Idempotence: a third open must NOT re-seed (node_files is non-empty).
        {
            let store = SqliteStore::open(&path).expect("re-open");
            let rows: i64 = store
                .conn
                .query_row("SELECT COUNT(*) FROM node_files", [], |r| r.get(0))
                .expect("count");
            assert_eq!(
                rows, 1,
                "re-open must not duplicate or resurrect contributions"
            );
        }
    }

    /// FTS shadow coherence after a multi-file re-home (wicked-estate#152). SQLite is the only
    /// backend with a `nodes_fts` BM25 shadow — Mem/Postgres search `nodes` directly — so this is
    /// a SQLite-only pin. When `remove_file` re-homes a multi-file symbol to a surviving
    /// contribution whose record carries DIFFERENT signature/doc tokens (a `.cpp` definition body
    /// vs its `.h` prototype), the shadow must be refreshed to the new primary, not left holding
    /// the removed contribution's tokens: leaving it makes BM25 MATCH tokens the surviving record
    /// no longer contains (false positive) and miss tokens it newly does (false negative).
    #[test]
    fn sqlite_multi_file_rehome_refreshes_fts() {
        use wicked_estate_core::{Language, Location, Span};
        let mut store = open();
        let mk = |file: &str, sig: &str, doc: &str| {
            let mut n = Node::new(
                sym("ts-cpp . . . foo/Foo#reset()."),
                NodeKind::Function,
                "reset",
                Language::new("cpp"),
                Location::new(file, Span::ZERO),
            );
            n.signature = Some(sig.to_string());
            n.doc = Some(doc.to_string());
            n
        };
        // Two definition contributions, same id, two files. Primary = MIN(file) = "foo.cpp".
        store
            .upsert_nodes(&[mk("foo.cpp", "void Foo::reset() { impltoken; }", "impldoc")])
            .expect("upsert cpp");
        store
            .upsert_nodes(&[mk("foo.h", "void reset();", "prototoken")])
            .expect("upsert h");
        let text = |store: &SqliteStore, t: &str| -> usize {
            store
                .find_symbols(&wicked_estate_core::SymbolQuery {
                    text: Some(t.to_string()),
                    ..Default::default()
                })
                .expect("find_symbols")
                .len()
        };
        assert_eq!(
            store
                .get_node(&sym("ts-cpp . . . foo/Foo#reset()."))
                .unwrap()
                .unwrap()
                .location
                .file,
            "foo.cpp"
        );
        assert_eq!(
            text(&store, "impltoken"),
            1,
            "primary body token searchable pre-removal"
        );

        // Remove the primary. The node re-homes to the "foo.h" contribution; its BM25 tokens must
        // follow. Pre-fix, the shadow kept "foo.cpp"'s tokens (Step-3 skips a re-homed node).
        store.remove_file("foo.cpp").expect("remove cpp");
        assert_eq!(
            store
                .get_node(&sym("ts-cpp . . . foo/Foo#reset()."))
                .unwrap()
                .unwrap()
                .location
                .file,
            "foo.h",
            "node re-homed to the surviving contribution"
        );
        assert_eq!(
            text(&store, "impltoken"),
            0,
            "FALSE POSITIVE: BM25 still matches the removed contribution's body token"
        );
        assert_eq!(
            text(&store, "prototoken"),
            1,
            "FALSE NEGATIVE: BM25 misses the surviving (re-homed) record's own token"
        );
        // Exactly one shadow row for the symbol — no duplicate, no island.
        let fts_rows: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM nodes_fts WHERE symbol='ts-cpp . . . foo/Foo#reset().'",
                [],
                |r| r.get(0),
            )
            .expect("count fts");
        assert_eq!(fts_rows, 1, "exactly one FTS row after re-home");
    }

    // --- traverse_multi perf gate (DEC-X2): the multi-seed CTE must issue a recursive-CTE count
    //     INDEPENDENT of the seed count. A per-seed fold would scale linearly; equality conformance
    //     alone can't catch a regression to the fold, but this can. Counted via SQLite's trace hook
    //     (the ACTUAL SQL issued — ungameable by the impl's own accounting). ----------------------
    thread_local! {
        static RECURSIVE_CTE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    fn count_recursive_cte(sql: &str) {
        // Only the reachability CTE — not the sid lookup / get_node / neighbors queries.
        if sql.contains("WITH RECURSIVE walk") {
            RECURSIVE_CTE_COUNT.with(|c| c.set(c.get() + 1));
        }
    }
    fn recursive_cte_count_for(n_seeds: usize) -> usize {
        use wicked_estate_core::{Language, Location, ResolutionTier, Span};
        let node = |name: &str| {
            Node::new(
                sym(name),
                NodeKind::Function,
                name,
                Language::new("rust"),
                Location::new("src/lib.rs", Span::ZERO),
            )
        };
        let calls = |a: &str, b: &str| {
            Edge::new(
                sym(a),
                sym(b),
                EdgeKind::Calls,
                ResolutionTier::Scip,
                "perf",
            )
        };
        let mut nodes = vec![node("hub"), node("leaf")];
        let mut edges = vec![calls("hub", "leaf")];
        let mut seeds = Vec::new();
        for i in 0..n_seeds {
            let name = format!("seed_{i}");
            nodes.push(node(&name));
            edges.push(calls(&name, "hub"));
            seeds.push(sym(&name));
        }
        let mut store = open();
        store.begin_batch().unwrap();
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();

        let mut spec = TraversalSpec::blast_radius(8);
        spec.direction = Direction::Dependencies;
        spec.max_depth = 8;
        spec.max_nodes = 1000;
        spec.min_confidence = 0.0;
        spec.edge_kinds = vec![];

        store.conn.trace(Some(count_recursive_cte));
        RECURSIVE_CTE_COUNT.with(|c| c.set(0));
        let _ = store.traverse_multi(&seeds, &spec).expect("traverse_multi");
        store.conn.trace(None);
        RECURSIVE_CTE_COUNT.with(|c| c.get())
    }

    /// #225: exactly `max_nodes` reachable nodes is a COMPLETE walk (the CTE fetches one surplus
    /// row as the fencepost), one more is a node-cap cut that keeps the NEAREST nodes, and the
    /// multi-seed walk agrees.
    #[test]
    fn sqlite_node_cap_is_a_fencepost_not_an_exact_count_225() {
        use wicked_estate_core::{Language, Location, ResolutionTier, Span};
        let node = |name: &str| {
            Node::new(
                sym(name),
                NodeKind::Function,
                name,
                Language::new("rust"),
                Location::new("src/lib.rs", Span::ZERO),
            )
        };
        let calls = |a: &str, b: &str| {
            Edge::new(sym(a), sym(b), EdgeKind::Calls, ResolutionTier::Scip, "t")
        };
        // `t` has callers c1..c6; only c6 has a caller (`far`, depth 2).
        let mut nodes = vec![node("t"), node("far")];
        let mut edges = vec![calls("far", "c6")];
        for i in 1..=6 {
            let c = format!("c{i}");
            nodes.push(node(&c));
            edges.push(calls(&c, "t"));
        }
        let mut store = open();
        store.begin_batch().unwrap();
        store.upsert_nodes(&nodes).unwrap();
        store.upsert_edges(&edges).unwrap();
        store.commit_batch().unwrap();
        let spec = |depth: u32, max_nodes: usize| TraversalSpec {
            max_depth: depth,
            max_nodes,
            ..TraversalSpec::blast_radius(depth)
        };

        // depth 1: exactly 6 reachable, max_nodes 6 → complete (the depth horizon still bites:
        // `far` lies beyond it).
        let sub = store.traverse(&sym("t"), &spec(1, 6)).unwrap();
        assert_eq!(sub.depths.len(), 6);
        assert!(
            !sub.node_cap_reached,
            "exactly max_nodes is complete: {sub:?}"
        );
        assert!(sub.depth_horizon_reached && sub.truncation_invariant_holds());
        let multi = store.traverse_multi(&[sym("t")], &spec(1, 6)).unwrap();
        assert!(!multi.node_cap_reached, "{multi:?}");

        // depth 2: 7 reachable, max_nodes 6 → capped, and the far node is the one dropped.
        let sub = store.traverse(&sym("t"), &spec(2, 6)).unwrap();
        assert!(sub.node_cap_reached && sub.truncated, "{sub:?}");
        assert_eq!(sub.depths.len(), 6);
        assert!(
            !sub.depths.contains_key("far"),
            "the cut keeps the nearest nodes: {sub:?}"
        );
        let multi = store.traverse_multi(&[sym("t")], &spec(2, 6)).unwrap();
        assert_eq!(multi.depths, sub.depths);
        assert!(multi.node_cap_reached);

        // depth 2, max_nodes 7 → the whole graph, complete.
        let sub = store.traverse(&sym("t"), &spec(2, 7)).unwrap();
        assert_eq!(sub.depths.len(), 7);
        assert!(!sub.truncated, "{sub:?}");
    }

    #[test]
    fn sqlite_traverse_multi_query_count_independent_of_seed_count() {
        let c2 = recursive_cte_count_for(2);
        let c16 = recursive_cte_count_for(16);
        assert_eq!(
            c2, c16,
            "recursive-CTE count must be INDEPENDENT of seed count (2 seeds → {c2}, 16 seeds → {c16}); \
             a per-seed fold would scale linearly with the seed count"
        );
        assert!(
            (1..=3).contains(&c16),
            "SqliteStore::traverse_multi must issue 1..=3 recursive CTEs for ANY seed count \
             (DEC-X2: one per direction; Dependencies = 1) — got {c16}"
        );
    }

    #[test]
    fn sqlite_rebuild_fts_chunks_beyond_sqlite_param_limit() {
        // Regression: a monorepo with >32766 changed files (eliza has 33k+) must not blow SQLite's
        // bound-parameter limit (SQLITE_MAX_VARIABLE_NUMBER = 32766). `rebuild_fts_for_files` chunks
        // the file list. We pass 40_000 synthetic names (no matching nodes — the statements touch 0
        // rows but must still bind+execute across multiple chunks without error).
        let mut store = open();
        let names: Vec<String> = (0..40_000).map(|i| format!("src/f{i}.rs")).collect();
        let files: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        store
            .rebuild_fts_for_files(&files)
            .expect("rebuild_fts_for_files must chunk under the SQLite parameter limit");
    }

    // -- round-trip ---------------------------------------------------------------

    #[test]
    fn sqlite_set_get_embedding_roundtrip() {
        let mut store = open();
        let id = sym("foo");
        let vec = vec![0.1_f32, 0.2, 0.3];
        store.set_embedding(&id, &vec).unwrap();
        let got = store.embedding(&id).unwrap().expect("should be present");
        assert_eq!(got.len(), 3);
        for (a, b) in got.iter().zip(vec.iter()) {
            assert!((a - b).abs() < 1e-5, "f32 round-trip through le bytes");
        }
    }

    #[test]
    fn sqlite_embedding_absent_returns_none() {
        let store = open();
        assert!(store.embedding(&sym("nope")).unwrap().is_none());
    }

    #[test]
    fn sqlite_set_embedding_empty_vec_returns_error() {
        let mut store = open();
        assert!(store.set_embedding(&sym("bad"), &[]).is_err());
    }

    #[test]
    fn sqlite_set_embedding_replaces_existing() {
        let mut store = open();
        let id = sym("x");
        store.set_embedding(&id, &[1.0, 0.0]).unwrap();
        store.set_embedding(&id, &[0.0, 1.0]).unwrap(); // replace
        let got = store.embedding(&id).unwrap().unwrap();
        assert!((got[0] - 0.0).abs() < 1e-5);
        assert!((got[1] - 1.0).abs() < 1e-5);
    }

    // -- nearest ------------------------------------------------------------------

    #[test]
    fn sqlite_nearest_returns_closest_first() {
        let mut store = open();
        store.set_embedding(&sym("a"), &unit_vec(4, 0)).unwrap();
        store.set_embedding(&sym("b"), &unit_vec(4, 1)).unwrap();
        store.set_embedding(&sym("c"), &unit_vec(4, 2)).unwrap();

        // Query close to "a".
        let q = vec![0.9_f32, 0.1, 0.0, 0.0];
        let results = store.nearest(&q, 3).unwrap();

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0, sym("a"), "a should be nearest");
        assert!(results[0].1 >= results[1].1);
        assert!(results[1].1 >= results[2].1);
    }

    #[test]
    fn sqlite_nearest_exact_match_scores_one() {
        let mut store = open();
        let v = unit_vec(3, 0);
        store.set_embedding(&sym("x"), &v).unwrap();
        let results = store.nearest(&v, 1).unwrap();
        assert_eq!(results.len(), 1);
        assert!(
            (results[0].1 - 1.0).abs() < 1e-5,
            "cosine of identical vectors = 1"
        );
    }

    #[test]
    fn sqlite_nearest_k_larger_than_store_returns_all() {
        let mut store = open();
        store.set_embedding(&sym("p"), &unit_vec(2, 0)).unwrap();
        store.set_embedding(&sym("q"), &unit_vec(2, 1)).unwrap();
        let results = store.nearest(&[1.0, 0.0], 100).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn sqlite_nearest_dim_mismatch_skipped() {
        let mut store = open();
        store.set_embedding(&sym("dim2"), &[1.0_f32, 0.0]).unwrap();
        let results = store.nearest(&[1.0_f32, 0.0, 0.0], 5).unwrap();
        assert!(results.is_empty(), "dim-mismatch entries silently skipped");
    }

    #[test]
    fn sqlite_nearest_deterministic_ordering() {
        let mut store = open();
        let v = unit_vec(2, 0);
        store.set_embedding(&sym("z"), &v).unwrap();
        store.set_embedding(&sym("a"), &v).unwrap();
        let r1 = store.nearest(&v, 2).unwrap();
        let r2 = store.nearest(&v, 2).unwrap();
        let ids1: Vec<_> = r1.iter().map(|(id, _)| id.0.clone()).collect();
        let ids2: Vec<_> = r2.iter().map(|(id, _)| id.0.clone()).collect();
        assert_eq!(ids1, ids2, "identical calls must return identical order");
        assert_eq!(ids1[0], "a"); // tie broken by lex order
        assert_eq!(ids1[1], "z");
    }

    #[test]
    fn sqlite_capabilities_vector_search_true() {
        let store = open();
        assert!(store.capabilities().vector_search);
    }

    // ── Fix A: remove_file clears content + embeddings ───────────────────────

    fn make_node(symbol: &str, file: &str) -> wicked_estate_core::Node {
        wicked_estate_core::Node::new(
            SymbolId(symbol.to_string()),
            wicked_estate_core::NodeKind::Function,
            symbol,
            wicked_estate_core::Language::new("rust"),
            wicked_estate_core::Location::new(file, wicked_estate_core::Span::ZERO),
        )
    }

    /// #577: a name-prefix lookup reads the prefix's rows, not the rest of the name index. Its
    /// upper bound sat inside `?2 IS NULL OR …`, which SQLite cannot use as an index constraint,
    /// so a prefix near the start of the index walked every name after it. The cost of finding
    /// the one `alpha` must not grow with 10x the names that sort after it.
    #[test]
    fn a_name_prefix_lookup_does_not_walk_the_names_after_the_prefix_577() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use wicked_estate_core::GraphRead;
        fn ops_for(after: usize) -> u64 {
            let mut store = open();
            let mut nodes: Vec<Node> = (0..after)
                .map(|i| make_node(&format!("zeta{i}"), &format!("z/{}.rs", i / 100)))
                .collect();
            nodes.push(make_node("Alpha", "a.rs"));
            store.upsert_nodes_no_fts(&nodes).unwrap();
            let ops = Arc::new(AtomicU64::new(0));
            let counter = Arc::clone(&ops);
            store.conn.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let hits = store.find_symbols_by_name_prefix("alp", None).unwrap();
            store.conn.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(hits.len(), 1, "{hits:?}");
            ops.load(Ordering::Relaxed)
        }
        let small = ops_for(1_000);
        let large = ops_for(10_000);
        assert!(
            large < small * 2,
            "a prefix lookup cost {large} op-ticks with 10k names after it vs {small} with 1k: \
             it walks the name index past the prefix (#577)"
        );
    }

    /// #577: both statements search `idx_nodes_name_folded`; the bounded one with both bounds as
    /// index constraints, the open one (no successor exists) with the lower bound only.
    #[test]
    fn the_name_prefix_statements_search_the_folded_index_by_their_bounds_577() {
        let store = open();
        let plan = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = store
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            stmt.query_map(args, |r| r.get::<_, String>(3))
                .unwrap()
                .map(|row| row.unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let bounded = plan(name_prefix_sql(true), &[&"alp", &"alq", &10]);
        assert!(
            bounded.contains("USING INDEX idx_nodes_name_folded (<expr>>? AND <expr><?)"),
            "{bounded}"
        );
        let open_above = plan(name_prefix_sql(false), &[&"", &10]);
        assert!(
            open_above.contains("USING INDEX idx_nodes_name_folded (<expr>>?)"),
            "{open_above}"
        );
        assert_eq!(prefix_successor("alp").as_deref(), Some("alq"));
        assert_eq!(prefix_successor(""), None);
    }

    #[test]
    fn sqlite_remove_file_clears_content_row() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fn_a", "src/a.rs")])
            .unwrap();
        store.set_file_content("src/a.rs", "fn fn_a() {}").unwrap();

        // Verify content was stored.
        assert!(store.file_content("src/a.rs").unwrap().is_some());

        // Remove the file — the files row (and thus the join-path to content) is gone,
        // so file_content returns None even though the content row itself is still in the
        // content table (it becomes an orphan, reclaimed by compact).
        store.remove_file("src/a.rs").unwrap();
        assert!(
            store.file_content("src/a.rs").unwrap().is_none(),
            "file_content must return None when the files row is removed"
        );
    }

    #[test]
    fn sqlite_remove_file_clears_embeddings() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        let id = sym("fn_b");
        store
            .upsert_nodes(&[make_node("fn_b", "src/b.rs")])
            .unwrap();
        store.set_embedding(&id, &[1.0_f32, 0.0]).unwrap();

        assert!(store.embedding(&id).unwrap().is_some());

        store.remove_file("src/b.rs").unwrap();
        assert!(
            store.embedding(&id).unwrap().is_none(),
            "embedding row must be deleted when the owning file is removed"
        );
    }

    // ── prune_dangling_edges ─────────────────────────────────────────────────

    #[test]
    fn sqlite_prune_dangling_edges_removes_orphans_keeps_valid() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = open();

        let a = sym("a");
        let b = sym("b");
        let ghost = sym("ghost");

        // Insert two nodes and a valid edge a→b.
        store
            .upsert_nodes(&[make_node("a", "src/lib.rs"), make_node("b", "src/lib.rs")])
            .unwrap();
        let valid_edge = Edge::new(
            a.clone(),
            b.clone(),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        // A dangling edge: a → ghost (ghost never inserted as a node).
        let dangling_edge = Edge::new(
            a.clone(),
            ghost.clone(),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[valid_edge, dangling_edge]).unwrap();
        assert_eq!(store.all_edges().unwrap().len(), 2);

        let pruned = store.prune_dangling_edges().unwrap();
        assert_eq!(pruned, 1, "one dangling edge must be removed");

        let remaining = store.all_edges().unwrap();
        assert_eq!(remaining.len(), 1, "only the valid edge remains");
        assert_eq!(remaining[0].source, a);
        assert_eq!(remaining[0].target, b);
    }

    // ── compact ──────────────────────────────────────────────────────────────

    #[test]
    fn sqlite_compact_prunes_stale_cache_and_reports_stats() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();

        // Insert a node so the store is non-empty.
        store
            .upsert_nodes(&[make_node("fn_c", "src/c.rs")])
            .unwrap();
        store.set_file_content("src/c.rs", "fn fn_c() {}").unwrap();

        // Put a cache entry at version 0, then bump so it becomes stale.
        store.cache_put("old_key", "old_val").unwrap();
        store.bump_version().unwrap();
        // Put a fresh cache entry at the new version.
        store.cache_put("new_key", "new_val").unwrap();

        let stats = store.compact().unwrap();
        // The stale entry at version 0 must be pruned.
        assert_eq!(
            stats.stale_cache_rows, 1,
            "one stale cache row must be pruned"
        );
        // No dangling edges, orphan embeddings, orphan content, or history rows in this fixture.
        assert_eq!(stats.dangling_edges, 0);
        assert_eq!(stats.orphan_embeddings, 0);
        assert_eq!(stats.orphan_content, 0);
        assert_eq!(stats.history_rows_pruned, 0);

        // Fresh cache entry must still be readable.
        assert_eq!(
            store.cache_get("new_key").unwrap(),
            Some("new_val".to_string())
        );
    }

    #[test]
    fn sqlite_compact_prunes_orphan_embeddings_and_content() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = open();

        let a = sym("a");
        let ghost = sym("ghost");

        store.upsert_nodes(&[make_node("a", "src/a.rs")]).unwrap();
        store.set_file_content("src/a.rs", "fn a() {}").unwrap();
        // Content for a file with no node (orphan): we manually insert a content row.
        // We cannot use set_file_content("src/orphan.rs", ...) because that now also creates a
        // files row, which prevents it from being treated as orphan content.
        // Instead insert directly into content table with a sha that no files row references.
        // The payload must be a valid zstd blob so the schema constraint (BLOB NOT NULL) holds.
        let orphan_blob = zstd::encode_all("// dead file".as_bytes(), 3).unwrap();
        store
            .conn
            .execute(
                "INSERT OR IGNORE INTO content(git_sha, blob) VALUES('deadbeef', ?1)",
                rusqlite::params![orphan_blob],
            )
            .unwrap();
        // Embedding for a → valid. Embedding for ghost → orphan.
        store.set_embedding(&a, &[1.0_f32, 0.0]).unwrap();
        store.set_embedding(&ghost, &[0.0_f32, 1.0]).unwrap();
        // Dangling edge.
        let dangling = Edge::new(
            a.clone(),
            ghost.clone(),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[dangling]).unwrap();

        let stats = store.compact().unwrap();
        assert_eq!(stats.dangling_edges, 1, "dangling edge must be pruned");
        assert_eq!(stats.orphan_embeddings, 1, "ghost embedding must be pruned");
        assert_eq!(stats.orphan_content, 1, "orphan content row must be pruned");

        // Valid embedding and content must survive.
        assert!(store.embedding(&a).unwrap().is_some());
        assert!(store.file_content("src/a.rs").unwrap().is_some());
    }

    // ── Wave 7: git_blob_sha ─────────────────────────────────────────────────

    #[test]
    fn sqlite_git_blob_sha_matches_known_value() {
        // `echo -n hello | git hash-object --stdin` = b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0
        assert_eq!(
            git_blob_sha("hello"),
            "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
        );
    }

    // ── Wave 7: content-addressed set_file_content / file_git_sha ──────────

    #[test]
    fn sqlite_file_git_sha_after_set_file_content() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store.set_file_content("src/hello.rs", "hello").unwrap();
        let sha = store
            .file_git_sha("src/hello.rs")
            .unwrap()
            .expect("sha must be set");
        assert_eq!(sha, "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0");
    }

    #[test]
    fn sqlite_content_dedup_identical_text() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        // Two files with identical content must share one content row.
        store.set_file_content("a.rs", "fn x() {}").unwrap();
        store.set_file_content("b.rs", "fn x() {}").unwrap();
        let sha_a = store.file_git_sha("a.rs").unwrap().unwrap();
        let sha_b = store.file_git_sha("b.rs").unwrap().unwrap();
        assert_eq!(sha_a, sha_b, "identical content → same git_sha");
        // Only one row in the content table.
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM content", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 1,
            "identical content deduplicates to one content row"
        );
        // Both files readable.
        assert_eq!(
            store.file_content("a.rs").unwrap(),
            Some("fn x() {}".to_string())
        );
        assert_eq!(
            store.file_content("b.rs").unwrap(),
            Some("fn x() {}".to_string())
        );
    }

    #[test]
    fn sqlite_file_content_via_git_sha_join() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .set_file_content("src/lib.rs", "fn hello() {}")
            .unwrap();
        let got = store.file_content("src/lib.rs").unwrap();
        assert_eq!(got, Some("fn hello() {}".to_string()));
    }

    // ── Wave 7.1: changes_since ─────────────────────────────────────────────

    #[test]
    fn sqlite_changes_since_order_and_resume() {
        use wicked_estate_core::{ChangeOp, GraphWrite};
        let mut store = open();
        store.log_change(ChangeOp::Upsert, "a.rs").unwrap();
        store.log_change(ChangeOp::Upsert, "b.rs").unwrap();
        store.log_change(ChangeOp::Remove, "c.rs").unwrap();

        // From cursor=0: all three in seq order.
        let all = store.changes_since(0).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].target, "a.rs");
        assert_eq!(all[1].target, "b.rs");
        assert_eq!(all[2].target, "c.rs");
        assert_eq!(all[2].op, ChangeOp::Remove);

        // Resume: from cursor of the second entry, get only the third.
        let after = store.changes_since(all[1].seq).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].target, "c.rs");
    }

    /// `--force` on one repo of a co-located graph must invalidate only that repo's digests.
    /// Clearing them all makes every OTHER repo re-extract its whole tree on its next run — work
    /// nobody asked for and nobody can see was triggered.
    ///
    /// `_` is a legal label character, and it was ALSO LIKE's single-character wildcard back when
    /// this matched with LIKE — `--repo a_b --force` then also cleared `axb/`. The match is now an
    /// exact `substr(path, 1, n) = prefix`, so `_` is a literal and this case can no longer arise;
    /// the assertions stay as the regression pin against anything reintroducing pattern matching.
    #[test]
    fn clearing_digests_is_scoped_to_one_repo_prefix() {
        let mut store = open();
        for p in ["a_b/x.rs", "axb/x.rs", "ab/x.rs", "a_b/deep/y.rs"] {
            store.set_file_digest(p, "d0").unwrap();
        }
        store.clear_file_digests_under(Some("a_b/")).unwrap();

        fn digest(s: &SqliteStore, p: &str) -> String {
            s.file_digest(p).unwrap().unwrap()
        }
        assert_eq!(
            digest(&store, "a_b/x.rs"),
            "",
            "the named repo must be invalidated"
        );
        assert_eq!(digest(&store, "a_b/deep/y.rs"), "", "…all the way down");
        assert_eq!(
            digest(&store, "axb/x.rs"),
            "d0",
            "`_` was treated as a LIKE wildcard and swept a different repo"
        );
        assert_eq!(
            digest(&store, "ab/x.rs"),
            "d0",
            "a shorter label is not a prefix"
        );

        // None is the single-repo behaviour: everything.
        store.clear_file_digests_under(None).unwrap();
        assert_eq!(digest(&store, "axb/x.rs"), "");
    }

    /// Two DIFFERENT repos may carry labels that differ only by CASE — the collision guard
    /// allows it, because they genuinely are different repos. SQLite's `LIKE` is
    /// case-INSENSITIVE for ASCII, so scoping with it made `--force --repo alpha` also clear
    /// `Alpha/`, silently re-extracting the other repo's whole tree (Copilot on #117).
    ///
    /// Reproduced before the fix: clearing `alpha/` left BOTH paths empty.
    #[test]
    fn clearing_digests_is_case_sensitive_across_repo_labels() {
        let mut store = open();
        for p in ["alpha/src/a.ts", "Alpha/src/a.ts", "ALPHA/src/a.ts"] {
            store.set_file_digest(p, "d0").unwrap();
        }
        store.clear_file_digests_under(Some("alpha/")).unwrap();

        fn digest(s: &SqliteStore, p: &str) -> String {
            s.file_digest(p).unwrap().unwrap()
        }
        assert_eq!(
            digest(&store, "alpha/src/a.ts"),
            "",
            "the named repo must be invalidated"
        );
        assert_eq!(
            digest(&store, "Alpha/src/a.ts"),
            "d0",
            "a case-variant label is a DIFFERENT repo and must be untouched"
        );
        assert_eq!(
            digest(&store, "ALPHA/src/a.ts"),
            "d0",
            "…including an all-caps variant"
        );
    }

    // ── Wave 7: repo_info round-trip ─────────────────────────────────────────

    #[test]
    fn sqlite_repo_info_roundtrip() {
        use wicked_estate_core::{GraphWrite, RepoInfo};
        let mut store = open();

        // Before any set_repo_info, returns None.
        assert!(store.repo_info().unwrap().is_none());

        let info = RepoInfo {
            commit: Some("abc123".to_string()),
            branch: Some("main".to_string()),
            remote: Some("https://github.com/example/repo".to_string()),
            dirty: true,
        };
        store.set_repo_info(&info).unwrap();
        let got = store.repo_info().unwrap().expect("must be Some after set");
        assert_eq!(got.commit, Some("abc123".to_string()));
        assert_eq!(got.branch, Some("main".to_string()));
        assert_eq!(
            got.remote,
            Some("https://github.com/example/repo".to_string())
        );
        assert!(got.dirty);
    }

    // ── Wave 7: edge_history archival ────────────────────────────────────────

    #[test]
    fn sqlite_edge_history_archived_on_remove_file() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = open();
        // history must be ON to assert archival behaviour (default is now OFF).
        store.set_history_enabled(true).unwrap();

        // Set file content (establishes git_sha v1).
        let v1_text = "fn foo() {}";
        store.set_file_content("src/foo.rs", v1_text).unwrap();
        let v1_sha = store.file_git_sha("src/foo.rs").unwrap().unwrap();

        // Upsert a node and an edge for that file.
        store
            .upsert_nodes(&[make_node("foo", "src/foo.rs")])
            .unwrap();
        store
            .upsert_nodes(&[make_node("bar", "src/bar.rs")])
            .unwrap();
        let e = Edge::new(
            sym("foo"),
            sym("bar"),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[e]).unwrap();

        // Remove the file — the edge must be archived into edge_history.
        store.remove_file("src/foo.rs").unwrap();

        let history = store.edge_history("src/foo.rs").unwrap();
        assert_eq!(history.len(), 1, "one superseded edge must be in history");
        assert_eq!(
            history[0].git_sha, v1_sha,
            "archived edge must carry the prior git_sha"
        );
        assert_eq!(history[0].edge.source, sym("foo"));
    }

    // ── Wave 7: edge_history retention prune ─────────────────────────────────

    #[test]
    fn sqlite_compact_prunes_edge_history_beyond_retention() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = open();
        // history must be ON to populate edge_history via remove_file.
        store.set_history_enabled(true).unwrap();

        // Simulate 25 versions of src/ver.rs by cycling: set content, upsert node+edge,
        // remove_file (archives the edge), repeat.
        store
            .upsert_nodes(&[make_node("target", "src/other.rs")])
            .unwrap();
        for i in 0..25_u32 {
            let text = format!("fn ver_{i}() {{}}");
            store.set_file_content("src/ver.rs", &text).unwrap();
            store
                .upsert_nodes(&[make_node("ver_fn", "src/ver.rs")])
                .unwrap();
            let e = Edge::new(
                sym("ver_fn"),
                sym("target"),
                EdgeKind::Calls,
                ResolutionTier::Parsed,
                "test",
            );
            store.upsert_edges(&[e]).unwrap();
            store.remove_file("src/ver.rs").unwrap();
        }

        let before_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM edge_history WHERE file='src/ver.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(before_count, 25, "all 25 versions archived");

        let stats = store.compact().unwrap();
        assert_eq!(
            stats.history_rows_pruned, 5,
            "25 - 20 = 5 older rows must be pruned"
        );

        let after_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM edge_history WHERE file='src/ver.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after_count, 20, "exactly 20 newest rows must remain");
    }

    // ── Wave 7: content retained while referenced by edge_history ───────────

    #[test]
    fn sqlite_orphan_content_retained_while_in_edge_history() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = open();
        // history must be ON so remove_file archives the edge and records the sha.
        store.set_history_enabled(true).unwrap();

        let v1_text = "fn v1() {}";
        store.set_file_content("src/h.rs", v1_text).unwrap();
        let sha = store.file_git_sha("src/h.rs").unwrap().unwrap();

        store
            .upsert_nodes(&[make_node("h_fn", "src/h.rs")])
            .unwrap();
        store
            .upsert_nodes(&[make_node("other", "src/o.rs")])
            .unwrap();
        let e = Edge::new(
            sym("h_fn"),
            sym("other"),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[e]).unwrap();

        // Remove the file — files row gone, edge archived with sha, content row becomes orphan
        // from the files perspective, but edge_history references it.
        store.remove_file("src/h.rs").unwrap();

        // Compact must NOT prune the content row since edge_history still references its sha.
        let stats = store.compact().unwrap();
        assert_eq!(
            stats.orphan_content, 0,
            "content still referenced by edge_history must survive compact"
        );

        let still_there: Option<Vec<u8>> = store
            .conn
            .query_row(
                "SELECT blob FROM content WHERE git_sha=?1",
                params![sha],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
            .unwrap();
        assert!(still_there.is_some(), "content row must survive");
    }

    // ── W11 slim: unresolved_refs typed columns round-trip ───────────────────

    #[test]
    fn sqlite_unresolved_refs_roundtrip_typed_columns() {
        use wicked_estate_core::{EdgeKind, GraphWrite, Location, Span, UnresolvedRef};
        let mut store = open();

        let from = sym("a");
        let r = UnresolvedRef::new(
            from.clone(),
            "foo_func",
            EdgeKind::Calls,
            Location::new(
                "src/lib.rs",
                Span {
                    start_line: 42,
                    start_byte: 1234,
                    end_byte: 1242,
                    ..Span::ZERO
                },
            ),
        );
        store.upsert_unresolved_refs(&[r]).unwrap();

        let found = store.unresolved_refs_for_name("foo_func").unwrap();
        assert_eq!(found.len(), 1, "one ref must be returned");
        assert_eq!(found[0].from, from, "from_sym round-trips correctly");
        assert_eq!(found[0].raw_name, "foo_func");
        assert_eq!(found[0].kind, EdgeKind::Calls);
        assert_eq!(found[0].location.file, "src/lib.rs");
        assert_eq!(found[0].location.span.start_line, 42);
        // Admissibility F-B: byte-exact site identity round-trips through the typed columns.
        assert_eq!(found[0].location.span.start_byte, 1234);
        assert_eq!(found[0].location.span.end_byte, 1242);

        let stats = store.stats().unwrap();
        assert_eq!(
            stats.unresolved_ref_count, 1,
            "stats count matches inserted row"
        );
    }

    #[test]
    fn sqlite_unresolved_refs_count_only_no_data_column() {
        // Verify the table schema has no `data` column (the old fat-blob column).
        // If the column existed, a SELECT of it would succeed; expecting an error proves it's gone.
        use wicked_estate_core::{EdgeKind, GraphWrite, Location, Span, UnresolvedRef};
        let mut store = open();
        let r = UnresolvedRef::new(
            sym("b"),
            "bar",
            EdgeKind::Imports,
            Location::new("src/b.rs", Span::ZERO),
        );
        store.upsert_unresolved_refs(&[r]).unwrap();

        let result = store
            .conn
            .query_row("SELECT data FROM unresolved_refs LIMIT 1", [], |r| {
                r.get::<_, String>(0)
            });
        assert!(
            result.is_err(),
            "data column must not exist in the new schema"
        );
    }

    #[test]
    fn sqlite_legacy_unresolved_refs_gains_byte_columns() {
        // Admissibility F-B back-compat proof (the conformance suite can't express it — it
        // always opens through SCHEMA): a DB created by an OLDER build has an unresolved_refs
        // table WITHOUT start_byte/end_byte. `CREATE TABLE IF NOT EXISTS` never reshapes it, so
        // without the migration the widened 7-column INSERT hard-fails at the first index. The
        // idempotent migration must add both columns with DEFAULT 0 (the Span::ZERO sentinel),
        // backfilling pre-existing rows with NO data rewrite.
        let conn = Connection::open_in_memory().expect("in-memory conn");
        // A current-shape annotations table so the (unconditional-on-absence) annotation ALTERs
        // in migrate_schema no-op — this test isolates the unresolved_refs migration.
        conn.execute_batch(
            "CREATE TABLE annotations (
               id                INTEGER PRIMARY KEY AUTOINCREMENT,
               node_sym          INTEGER NOT NULL,
               key               TEXT NOT NULL,
               value             TEXT NOT NULL,
               confidence        REAL    NOT NULL DEFAULT 1.0,
               provenance        TEXT    NOT NULL DEFAULT '',
               author            TEXT    NOT NULL DEFAULT '',
               ts                INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
               type              TEXT    NOT NULL DEFAULT 'note',
               source_type       TEXT    NOT NULL DEFAULT 'unspecified',
               extraction_method TEXT    NOT NULL DEFAULT 'manual',
               last_verified     INTEGER NOT NULL DEFAULT 0
             );",
        )
        .expect("create current-shape annotations table");
        // Recreate the OLD unresolved_refs schema exactly (five columns, no byte spans).
        conn.execute_batch(
            "CREATE TABLE unresolved_refs (
               id       INTEGER PRIMARY KEY,
               from_sym INTEGER NOT NULL,
               raw_name TEXT NOT NULL,
               kind     TEXT NOT NULL,
               file     TEXT NOT NULL DEFAULT '',
               line     INTEGER NOT NULL DEFAULT 0
             );",
        )
        .expect("create legacy unresolved_refs table");
        conn.execute(
            "INSERT INTO unresolved_refs(from_sym, raw_name, kind, file, line) \
             VALUES (1, 'legacy_ghost', '\"calls\"', 'src/old.rs', 9)",
            [],
        )
        .expect("insert legacy row");

        // Precondition: the byte columns do not exist.
        {
            let mut stmt = conn.prepare("PRAGMA table_info(unresolved_refs)").unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            assert!(
                !cols.iter().any(|c| c == "start_byte") && !cols.iter().any(|c| c == "end_byte"),
                "precondition: legacy table must lack the byte columns"
            );
        }

        migrate_schema(&conn).expect("migration must add the byte columns");

        // The legacy row backfills to the span-zero sentinel (unknown site) on read.
        let (raw, sb, eb): (String, i64, i64) = conn
            .query_row(
                "SELECT raw_name, start_byte, end_byte FROM unresolved_refs \
                 WHERE raw_name='legacy_ghost'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("legacy row must be readable after migration");
        assert_eq!(raw, "legacy_ghost");
        assert_eq!(sb, 0, "pre-existing row backfills start_byte=0");
        assert_eq!(eb, 0, "pre-existing row backfills end_byte=0");

        // The widened 7-column INSERT the write path uses now succeeds on the migrated table.
        conn.execute(
            "INSERT INTO unresolved_refs(from_sym, raw_name, kind, file, line, start_byte, end_byte) \
             VALUES (1, 'new_ghost', '\"calls\"', 'src/new.rs', 3, 57, 63)",
            [],
        )
        .expect("widened insert must succeed after migration");

        // Idempotent: a second run is a no-op.
        migrate_schema(&conn).expect("second migration run must be a no-op");
    }

    // ── W11 slim: content zstd compress/decompress round-trip ────────────────

    #[test]
    fn sqlite_content_zstd_roundtrip() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        let src = "fn x() { let y = 1; y }";
        store.set_file_content("src/x.rs", src).unwrap();
        let got = store.file_content("src/x.rs").unwrap();
        assert_eq!(
            got.as_deref(),
            Some(src),
            "decompressed content must equal original"
        );
    }

    #[test]
    fn sqlite_content_zstd_dedup_same_sha() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        let src = "fn x() {}";
        store.set_file_content("a.rs", src).unwrap();
        store.set_file_content("b.rs", src).unwrap();
        let sha_a = store.file_git_sha("a.rs").unwrap().unwrap();
        let sha_b = store.file_git_sha("b.rs").unwrap().unwrap();
        assert_eq!(sha_a, sha_b, "identical content must share one git_sha");
        // Only one blob row.
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM content", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 1,
            "identical content deduplicates to one content row"
        );
        // Both readable.
        assert_eq!(store.file_content("a.rs").unwrap().as_deref(), Some(src));
        assert_eq!(store.file_content("b.rs").unwrap().as_deref(), Some(src));
    }

    // ── Symbol-string interning: round-trip correctness ──────────────────────
    //
    // Interning is a pure storage-representation change: integer sids are stored
    // in nodes/edges/unresolved_refs, but all public API entry-points (get_node,
    // neighbors, traverse, unresolved_refs_for_name) must return the ORIGINAL
    // string SymbolId unchanged.  This test is the falsifier for that invariant.
    //
    // Footprint note: a real 154 MB store with N distinct symbols stores each
    // symbol string ONCE in the `symbols` table (≈N * avg_sym_len bytes) instead
    // of K occurrences across nodes + edges + unresolved_refs rows.  For a typical
    // repo (avg sym len ≈ 40 chars, K ≈ 5 occurrences per symbol) interning saves
    // ≈ (K-1)/K * 80% of sym-column bytes (80% because only index columns shrink;
    // the JSON `data` blob still carries the string for deserialization).
    //
    // The symbols table itself: N rows * (8-byte sid + avg_sym_len TEXT) — usually
    // well under 10 MB for a 100k-symbol repo, while the per-row INTEGER columns
    // save 4-8× on edge/unresolved_refs tables that dominate row count.

    #[test]
    fn sqlite_interning_roundtrip_preserves_symbol_strings() {
        use wicked_estate_core::{EdgeKind, Location, ResolutionTier, Span};

        let mut store = open();

        let sym_a = SymbolId("my::module::FunctionA".to_string());
        let sym_b = SymbolId("my::module::FunctionB".to_string());

        // Upsert node A and node B.
        store
            .upsert_nodes(&[
                make_node(&sym_a.0, "src/a.rs"),
                make_node(&sym_b.0, "src/b.rs"),
            ])
            .unwrap();

        // Upsert edge A → B.
        let edge = Edge::new(
            sym_a.clone(),
            sym_b.clone(),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[edge]).unwrap();

        // Upsert an unresolved ref from A.
        let uref = UnresolvedRef::new(
            sym_a.clone(),
            "SomeExternalFunc",
            EdgeKind::Calls,
            Location::new(
                "src/a.rs",
                Span {
                    start_line: 7,
                    ..Span::ZERO
                },
            ),
        );
        store.upsert_unresolved_refs(&[uref]).unwrap();

        // --- get_node must return the exact string SymbolId ---
        let node_a = store
            .get_node(&sym_a)
            .unwrap()
            .expect("node A must be found");
        assert_eq!(node_a.symbol, sym_a, "get_node: SymbolId round-trips");

        // --- neighbors (Dependents) must return edge with correct string SymbolIds ---
        let deps = store.neighbors(&sym_b, Direction::Dependents).unwrap();
        assert_eq!(deps.len(), 1, "one dependent edge expected");
        assert_eq!(deps[0].source, sym_a, "neighbors: edge.source round-trips");
        assert_eq!(deps[0].target, sym_b, "neighbors: edge.target round-trips");

        // --- traverse blast-radius from sym_b: sym_a should be in the Dependents subgraph ---
        let spec = TraversalSpec {
            direction: Direction::Dependents,
            max_depth: 3,
            max_nodes: 100,
            min_confidence: 0.0,
            edge_kinds: vec![],
        };
        let sg = store.traverse(&sym_b, &spec).unwrap();
        let found_sym: Vec<_> = sg.nodes.iter().map(|n| n.symbol.0.as_str()).collect();
        assert!(
            found_sym.contains(&sym_a.0.as_str()),
            "traverse: sym_a must appear in blast-radius of sym_b; got {:?}",
            found_sym
        );
        // depths map keys must be string SymbolIds, not numeric strings.
        for key in sg.depths.keys() {
            assert!(
                !key.chars().all(|c| c.is_ascii_digit()),
                "traverse: depths key must be a string SymbolId, got numeric {:?}",
                key
            );
        }

        // --- unresolved_refs_for_name must return correct from SymbolId ---
        let refs = store.unresolved_refs_for_name("SomeExternalFunc").unwrap();
        assert_eq!(refs.len(), 1, "one unresolved ref expected");
        assert_eq!(
            refs[0].from, sym_a,
            "unresolved_refs_for_name: from SymbolId round-trips"
        );

        // --- verify the symbols table actually has exactly 2 rows (dedup) ---
        let sym_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            sym_count, 2,
            "symbols table must have exactly 2 rows (A and B)"
        );

        // --- verify nodes.symbol stores INTEGER, not TEXT ---
        // If interning works, nodes.symbol holds a small integer; fetching it as i64 must succeed
        // and produce a positive value.
        let node_sym_int: i64 = store
            .conn
            .query_row(
                "SELECT n.symbol FROM nodes n \
                 JOIN symbols s ON s.sid = n.symbol \
                 WHERE s.sym = ?1",
                rusqlite::params![sym_a.0],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            node_sym_int > 0,
            "nodes.symbol must be a positive integer sid"
        );
    }

    // ── Semantic linking (SqliteStore) ───────────────────────────────────────

    #[test]
    fn sqlite_node_semantics_absent_before_annotation() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fn_a", "src/a.rs")])
            .unwrap();
        let got = store.node_semantics(&sym("fn_a")).unwrap();
        assert!(
            got.is_none(),
            "node_semantics must be None before any annotation is written"
        );
    }

    #[test]
    fn sqlite_node_semantics_full_roundtrip() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fn_b", "src/b.rs")])
            .unwrap();
        store
            .set_node_semantics(
                &sym("fn_b"),
                Some("does the thing"),
                Some("REQ-42"),
                Some(&ValidationClaim::new(true, "test-actor").unwrap()),
            )
            .unwrap();
        let got = store
            .node_semantics(&sym("fn_b"))
            .unwrap()
            .expect("must be Some after full write");
        assert_eq!(got.description, Some("does the thing".to_string()));
        assert_eq!(got.requirement, Some("REQ-42".to_string()));
        assert!(got.requirement_validated);
    }

    #[test]
    fn sqlite_node_semantics_partial_update_preserves_untouched_fields() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fn_c", "src/c.rs")])
            .unwrap();
        // Full write first.
        store
            .set_node_semantics(
                &sym("fn_c"),
                Some("original"),
                Some("REQ-7"),
                Some(&ValidationClaim::new(true, "test-actor").unwrap()),
            )
            .unwrap();
        // Partial: change only description.
        store
            .set_node_semantics(&sym("fn_c"), Some("updated"), None, None)
            .unwrap();
        let got = store
            .node_semantics(&sym("fn_c"))
            .unwrap()
            .expect("must still be Some");
        assert_eq!(
            got.description,
            Some("updated".to_string()),
            "description updated"
        );
        assert_eq!(
            got.requirement,
            Some("REQ-7".to_string()),
            "requirement unchanged"
        );
        assert!(got.requirement_validated, "validated flag unchanged");
    }

    #[test]
    fn sqlite_find_by_requirement_returns_annotated_nodes() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fn_x", "src/x.rs"), make_node("fn_y", "src/y.rs")])
            .unwrap();
        store
            .set_node_semantics(
                &sym("fn_x"),
                Some("desc x"),
                Some("REQ-99"),
                Some(&ValidationClaim::new(false, "test-actor").unwrap()),
            )
            .unwrap();
        store
            .set_node_semantics(
                &sym("fn_y"),
                Some("desc y"),
                Some("REQ-other"),
                Some(&ValidationClaim::new(false, "test-actor").unwrap()),
            )
            .unwrap();
        let found = store.find_by_requirement("REQ-99").unwrap();
        assert_eq!(found.len(), 1, "exactly one node matches REQ-99");
        assert_eq!(found[0].symbol, sym("fn_x"));
    }

    #[test]
    fn sqlite_set_node_semantics_absent_symbol_noop() {
        let mut store = open();
        // Symbol was never upserted — should not error.
        store
            .set_node_semantics(
                &sym("ghost"),
                Some("desc"),
                Some("REQ-1"),
                Some(&ValidationClaim::new(false, "test-actor").unwrap()),
            )
            .unwrap();
        assert!(
            store.node_semantics(&sym("ghost")).unwrap().is_none(),
            "absent symbol must remain without semantics"
        );
    }

    #[test]
    fn sqlite_set_node_semantics_all_none_noop() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fn_d", "src/d.rs")])
            .unwrap();
        // All-None call must be a no-op and must not error.
        store
            .set_node_semantics(&sym("fn_d"), None, None, None)
            .unwrap();
        assert!(
            store.node_semantics(&sym("fn_d")).unwrap().is_none(),
            "all-None call must leave semantics as None"
        );
    }

    // ── node_fingerprint ────────────────────────────────────────────────────

    #[test]
    fn sqlite_node_fingerprint_returns_some_for_indexed_symbol() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fp_fn", "src/fp.rs")])
            .unwrap();
        let fp = store
            .node_fingerprint(&sym("fp_fn"))
            .unwrap()
            .expect("fingerprint must be Some for an indexed symbol");
        assert_eq!(fp.len(), 16, "fingerprint must be a 16-char hex string");
        assert!(
            fp.chars().all(|c| c.is_ascii_hexdigit()),
            "fingerprint must contain only hex digits"
        );
    }

    #[test]
    fn sqlite_node_fingerprint_returns_none_for_unknown() {
        let store = open();
        let fp = store.node_fingerprint(&sym("does_not_exist")).unwrap();
        assert!(
            fp.is_none(),
            "fingerprint must be None for an unknown symbol"
        );
    }

    #[test]
    fn sqlite_node_fingerprint_is_deterministic() {
        use wicked_estate_core::GraphWrite;
        let mut store = open();
        store
            .upsert_nodes(&[make_node("det_fn", "src/det.rs")])
            .unwrap();
        let fp1 = store.node_fingerprint(&sym("det_fn")).unwrap().unwrap();
        let fp2 = store.node_fingerprint(&sym("det_fn")).unwrap().unwrap();
        assert_eq!(fp1, fp2, "identical calls must return the same fingerprint");
    }

    // ── Annotation store ─────────────────────────────────────────────────────

    #[test]
    fn sqlite_annotation_roundtrip() {
        // Default-typed write/read/delete via the TRAIT seam (the retired `annotate_node` /
        // `get_annotations` / `delete_annotation` shims no longer exist). A `note`-typed
        // annotation round-trips its confidence/provenance/author, then deletes (ty=None → any).
        use wicked_estate_core::{GraphRead, GraphWrite};
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fn_ann", "src/ann.rs")])
            .unwrap();

        let id = sym("fn_ann");
        store
            .annotate(
                &id,
                Annotation::note("test-key", "test-val")
                    .with_confidence(0.9)
                    .with_provenance("ci")
                    .with_author("agent"),
            )
            .unwrap();

        let anns = store.annotations(&id).unwrap();
        assert_eq!(anns.len(), 1, "one annotation expected");
        assert_eq!(anns[0].key, "test-key");
        assert_eq!(anns[0].value, "test-val");
        assert_eq!(anns[0].r#type, "note", "default type is note");
        assert!((anns[0].confidence - 0.9).abs() < 1e-9);
        assert_eq!(anns[0].provenance, "ci");
        assert_eq!(anns[0].author, "agent");

        // ty=None → delete every row for the key regardless of type.
        let deleted = store.delete_annotations(&id, None, "test-key").unwrap();
        assert_eq!(deleted, 1, "one row deleted");

        let after = store.annotations(&id).unwrap();
        assert!(after.is_empty(), "annotation must be gone after delete");
    }

    #[test]
    fn sqlite_typed_annotation_roundtrip_and_filter() {
        use wicked_estate_core::{AnnotationClass, GraphRead, GraphWrite, classify};
        let mut store = open();
        store
            .upsert_nodes(&[
                make_node("fn_a", "src/ann.rs"),
                make_node("fn_b", "src/ann.rs"),
            ])
            .unwrap();

        store
            .annotate(
                &sym("fn_a"),
                Annotation::new("assumption", "k", "v").with_author("alice"),
            )
            .unwrap();
        store
            .annotate(&sym("fn_b"), Annotation::new("adr-ref", "k", "custom"))
            .unwrap();

        let a = store.annotations(&sym("fn_a")).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].r#type, "assumption", "type must round-trip via SQLite");
        assert_eq!(a[0].author, "alice");

        // Type filter via the index path.
        let assumptions = store.annotations_by_type("assumption").unwrap();
        assert_eq!(assumptions.len(), 1);
        assert_eq!(assumptions[0].0, sym("fn_a"));

        let custom = store.annotations_by_type("adr-ref").unwrap();
        assert_eq!(custom.len(), 1, "custom type queryable identically");
        assert_eq!(
            classify(&custom[0].1.r#type),
            AnnotationClass::Custom,
            "unknown type classifies as Custom"
        );
    }

    #[test]
    fn sqlite_legacy_untyped_row_backfills_to_note() {
        // The genuine back-compat proof the conformance suite can't express (it always writes a
        // typed annotation): a DB created by an OLDER build has an `annotations` table WITHOUT the
        // `type` column. The idempotent migration must add it with DEFAULT 'note', so the
        // pre-existing untyped row reads back as type='note' with NO data rewrite.
        let conn = Connection::open_in_memory().expect("in-memory conn");
        // Recreate the OLD annotations schema exactly (no `type` column).
        conn.execute_batch(
            "CREATE TABLE annotations (
               id         INTEGER PRIMARY KEY AUTOINCREMENT,
               node_sym   INTEGER NOT NULL,
               key        TEXT NOT NULL,
               value      TEXT NOT NULL,
               confidence REAL    NOT NULL DEFAULT 1.0,
               provenance TEXT    NOT NULL DEFAULT '',
               author     TEXT    NOT NULL DEFAULT '',
               ts         INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
             );",
        )
        .expect("create legacy annotations table");
        // Insert an untyped legacy row.
        conn.execute(
            "INSERT INTO annotations(node_sym, key, value) VALUES (1, 'legacy-key', 'legacy-val')",
            [],
        )
        .expect("insert legacy row");

        // Pre-migration: the `type` column does not exist.
        {
            let mut stmt = conn.prepare("PRAGMA table_info(annotations)").unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            assert!(
                !cols.iter().any(|c| c == "type"),
                "precondition: legacy table must lack the type column"
            );
        }

        // Run the idempotent migration.
        migrate_schema(&conn).expect("migration must add the type column");

        // The legacy row now reads back with type='note' (backfilled by the column DEFAULT).
        let (key, ty): (String, String) = conn
            .query_row(
                "SELECT key, type FROM annotations WHERE key='legacy-key'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("legacy row must be readable after migration");
        assert_eq!(key, "legacy-key");
        assert_eq!(ty, "note", "untyped legacy row must backfill to 'note'");

        // Migration is idempotent: a second run is a no-op (must not error).
        migrate_schema(&conn).expect("second migration run must be a no-op");
    }

    #[test]
    fn sqlite_evidence_envelope_columns_backfill_on_old_db() {
        // A DB created by a build that had `type` but PREDATES the evidence envelope: its
        // annotations table lacks source_type / extraction_method / last_verified. The idempotent
        // migration must add all three with their struct-matching DEFAULTs and backfill the
        // pre-existing row on read — NO data rewrite. Mirrors the `type`-column backfill proof.
        let conn = Connection::open_in_memory().expect("in-memory conn");
        conn.execute_batch(
            "CREATE TABLE annotations (
               id         INTEGER PRIMARY KEY AUTOINCREMENT,
               node_sym   INTEGER NOT NULL,
               key        TEXT NOT NULL,
               value      TEXT NOT NULL,
               confidence REAL    NOT NULL DEFAULT 1.0,
               provenance TEXT    NOT NULL DEFAULT '',
               author     TEXT    NOT NULL DEFAULT '',
               ts         INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
               type       TEXT    NOT NULL DEFAULT 'note'
             );",
        )
        .expect("create pre-envelope annotations table");
        conn.execute(
            "INSERT INTO annotations(node_sym, key, value, type) VALUES (1, 'k', 'v', 'observation')",
            [],
        )
        .expect("insert pre-envelope row");

        // Precondition: none of the evidence-envelope columns exist yet.
        {
            let mut stmt = conn.prepare("PRAGMA table_info(annotations)").unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            for c in ["source_type", "extraction_method", "last_verified"] {
                assert!(
                    !cols.iter().any(|x| x == c),
                    "precondition: pre-envelope table must lack '{c}'"
                );
            }
        }

        migrate_schema(&conn).expect("migration must add the evidence-envelope columns");

        // The pre-existing row backfills to the struct-matching defaults.
        let (st_, em, lv): (String, String, i64) = conn
            .query_row(
                "SELECT source_type, extraction_method, last_verified FROM annotations WHERE key='k'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("row readable after migration");
        assert_eq!(st_, "unspecified", "source_type backfills to 'unspecified'");
        assert_eq!(em, "manual", "extraction_method backfills to 'manual'");
        assert_eq!(lv, 0, "last_verified backfills to 0 (never verified)");

        // Idempotent: a second run is a no-op.
        migrate_schema(&conn).expect("second migration run must be a no-op");
    }

    #[test]
    fn sqlite_evidence_envelope_roundtrip_and_stale_since() {
        // Full store round-trip persisting + reading the evidence-envelope fields, plus the
        // freshness read. Distinct from the conformance suite — proves the SQLite columns + the
        // last_verified range scan directly.
        use wicked_estate_core::{GraphRead, GraphWrite};
        let mut store = open();
        store
            .upsert_nodes(&[make_node("fn_ev", "src/ev.rs")])
            .unwrap();
        let id = sym("fn_ev");

        // Fully-specified envelope (recently verified).
        store
            .annotate(
                &id,
                Annotation::new("observation", "tls", "requires TLS 1.3")
                    .with_source_type("static-analysis")
                    .with_extraction_method("scip-rust@0.3")
                    .with_last_verified(1_000),
            )
            .unwrap();
        // Stale (verified long ago).
        store
            .annotate(
                &id,
                Annotation::new("observation", "legacy-fact", "checked ages ago")
                    .with_source_type("code")
                    .with_last_verified(100),
            )
            .unwrap();
        // Defaulted envelope (never verified) — proves the column DEFAULTs land for a write that
        // never set the builders.
        store.annotate(&id, Annotation::note("plain", "v")).unwrap();

        let rows = store.annotations(&id).unwrap();
        assert_eq!(rows.len(), 3, "three rows on fn_ev");
        let tls = rows.iter().find(|a| a.key == "tls").unwrap();
        assert_eq!(
            tls.source_type, "static-analysis",
            "source_type round-trips"
        );
        assert_eq!(
            tls.extraction_method, "scip-rust@0.3",
            "extraction_method round-trips"
        );
        assert_eq!(tls.last_verified, 1_000, "last_verified round-trips");
        let plain = rows.iter().find(|a| a.key == "plain").unwrap();
        assert_eq!(plain.source_type, "unspecified", "default source_type");
        assert_eq!(
            plain.extraction_method, "manual",
            "default extraction_method"
        );
        assert_eq!(plain.last_verified, 0, "default last_verified");

        // Freshness read: cutoff 500 → stale (100) + never-verified (0), NOT fresh (1000).
        let stale = store.annotations_stale_since(500).unwrap();
        let stale_keys: std::collections::HashSet<&str> =
            stale.iter().map(|(_, a)| a.key.as_str()).collect();
        assert!(stale_keys.contains("legacy-fact"), "stale row returned");
        assert!(stale_keys.contains("plain"), "never-verified row returned");
        assert!(!stale_keys.contains("tls"), "fresh row excluded");
        // Strict `<`: cutoff exactly at last_verified does not include the row.
        let at_1000 = store.annotations_stale_since(1_000).unwrap();
        assert!(
            !at_1000.iter().any(|(_, a)| a.key == "tls"),
            "verified exactly at cutoff is NOT stale (strict <)"
        );
    }

    // ── graph helper queries ─────────────────────────────────────────────────

    #[test]
    fn sqlite_entrypoint_nodes_no_in_edges() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = open();
        store
            .upsert_nodes(&[make_node("a", "src/a.rs"), make_node("b", "src/b.rs")])
            .unwrap();
        let e = Edge::new(
            sym("a"),
            sym("b"),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[e]).unwrap();

        let entries = store.entrypoint_nodes().unwrap();
        let names: Vec<&str> = entries.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"a"), "a has no in-edges → entrypoint");
        assert!(
            !names.contains(&"b"),
            "b has in-edge from a → not entrypoint"
        );
    }

    #[test]
    fn sqlite_leaf_nodes_no_out_edges() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = open();
        store
            .upsert_nodes(&[make_node("a", "src/a.rs"), make_node("b", "src/b.rs")])
            .unwrap();
        let e = Edge::new(
            sym("a"),
            sym("b"),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[e]).unwrap();

        let leaves = store.leaf_nodes().unwrap();
        let names: Vec<&str> = leaves.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"b"), "b has no out-edges → leaf");
        assert!(!names.contains(&"a"), "a has out-edge to b → not leaf");
    }

    #[test]
    fn sqlite_isolated_nodes_no_edges_at_all() {
        use wicked_estate_core::{Edge, EdgeKind, GraphWrite, ResolutionTier};
        let mut store = open();
        store
            .upsert_nodes(&[
                make_node("a", "src/a.rs"),
                make_node("b", "src/b.rs"),
                make_node("c", "src/c.rs"),
            ])
            .unwrap();
        let e = Edge::new(
            sym("a"),
            sym("b"),
            EdgeKind::Calls,
            ResolutionTier::Parsed,
            "test",
        );
        store.upsert_edges(&[e]).unwrap();

        let isolated = store.isolated_nodes().unwrap();
        let names: Vec<&str> = isolated.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"c"), "c has no edges → isolated");
        assert!(!names.contains(&"a"), "a has out-edge → not isolated");
        assert!(!names.contains(&"b"), "b has in-edge → not isolated");
    }

    #[test]
    fn sqlite_nodes_by_kind_filters_correctly() {
        use wicked_estate_core::{GraphWrite, Language, Location, NodeKind, Span};
        let mut store = open();
        let fn_node = wicked_estate_core::Node::new(
            sym("fn_x"),
            NodeKind::Function,
            "fn_x",
            Language::new("rust"),
            Location::new("src/x.rs", Span::ZERO),
        );
        let struct_node = wicked_estate_core::Node::new(
            sym("Struct_y"),
            NodeKind::Struct,
            "Struct_y",
            Language::new("rust"),
            Location::new("src/y.rs", Span::ZERO),
        );
        store.upsert_nodes(&[fn_node, struct_node]).unwrap();

        let fns = store.nodes_by_kind("function").unwrap();
        let fn_names: Vec<&str> = fns.iter().map(|n| n.name.as_str()).collect();
        assert!(fn_names.contains(&"fn_x"), "function node must appear");
        assert!(!fn_names.contains(&"Struct_y"), "struct must not appear");

        let all = store.nodes_by_kind("all").unwrap();
        assert_eq!(all.len(), 2, "kind='all' returns both non-file nodes");

        let none = store.nodes_by_kind("").unwrap();
        assert_eq!(none.len(), 2, "kind='' also returns all non-file nodes");
    }

    fn unique_test_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static CTR: AtomicU64 = AtomicU64::new(0);
        let n = CTR.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("we-{tag}-{}-{n}", std::process::id()))
    }

    #[test]
    fn open_readonly_reads_data_without_writing() {
        use wicked_estate_core::{GraphWrite, Language, Location, Span};
        let dir = unique_test_dir("ro");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.db");

        // Write a node via the RW opener.
        let mut rw = SqliteStore::open(&db).expect("rw open");
        let node = Node::new(
            SymbolId("sym_ro".to_string()),
            NodeKind::Function,
            "ro_fn",
            Language::new("rust"),
            Location::new("src/lib.rs", Span::ZERO),
        );
        rw.upsert_nodes(&[node]).expect("upsert");
        drop(rw);

        // Open read-only: must see the written node, must not run DDL.
        let ro = SqliteStore::open_readonly(&db).expect("readonly open");
        let node = ro
            .get_node(&SymbolId("sym_ro".to_string()))
            .expect("get_node")
            .expect("node must be present");
        assert_eq!(
            node.name, "ro_fn",
            "readonly store must read the written node"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_readonly_rejects_missing_file() {
        let path = unique_test_dir("ro-nonexistent").join("ghost.db");
        assert!(
            SqliteStore::open_readonly(&path).is_err(),
            "open_readonly on a non-existent file must error"
        );
    }

    /// wicked-estate#491 (codex): the immutable pre-check looks for the `-wal` beside the RESOLVED
    /// graph. Reached through a symlink, a graph whose file is stale but whose committed migration
    /// is still in the target's `-wal` (a writer has it open) is current, and is served.
    #[cfg(unix)]
    #[test]
    fn a_current_graph_reached_through_a_link_is_not_refused_by_the_immutable_precheck() {
        let dir = unique_test_dir("ro-alias");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.db");
        drop(SqliteStore::open(&real).unwrap());
        Connection::open(&real)
            .unwrap()
            .execute_batch("DROP TABLE search_misses;")
            .unwrap();
        // A second connection stays open, so the writer's migration stays in real.db-wal.
        let holder = Connection::open(&real).unwrap();
        holder
            .execute_batch("PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        let _: i64 = holder
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        drop(SqliteStore::open(&real).unwrap());
        let wal = dir.join("real.db-wal");
        assert!(wal.exists(), "the migration is still in the WAL");
        let alias = dir.join("alias.db");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert!(
            SqliteStore::open_readonly_current(&alias).is_ok(),
            "a current graph must not be refused through its link"
        );
        drop(holder);
    }

    /// #500: an older WAL graph with an EMPTY `-wal` and no `-shm` is refused through the
    /// immutable check, and no `-shm` appears. Fails on main: that layout went to the ordinary
    /// open, which created the `-shm`. A CURRENT graph whose `-wal` holds frames and has no `-shm`
    /// (copied without its disposable index) is still served, its WAL commit read.
    #[cfg(unix)]
    #[test]
    fn an_older_graph_with_an_empty_wal_and_no_shm_is_refused_without_creating_one() {
        let dir = unique_test_dir("ro-wal-no-shm");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("g.db");
        drop(SqliteStore::open(&db).unwrap());
        Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TABLE search_misses;")
            .unwrap();
        assert_eq!(std::fs::read(&db).unwrap()[18], 2, "a WAL graph");
        let (wal, shm) = (dir.join("g.db-wal"), dir.join("g.db-shm"));
        assert!(!wal.exists() && !shm.exists());
        std::fs::write(&wal, b"").unwrap();
        let err = SqliteStore::open_readonly_current(&db)
            .err()
            .expect("an older graph is refused");
        assert!(err.to_string().contains("search_misses"), "{err}");
        assert!(!shm.exists(), "refusing it created a -shm");

        // A current graph with frames in its -wal and no -shm: copy one whose last commit is
        // still in its WAL. It is served, and the commit in the WAL is what it reads.
        let src = dir.join("src.db");
        drop(SqliteStore::open(&src).unwrap());
        let holder = Connection::open(&src).unwrap();
        holder
            .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version=7;")
            .unwrap();
        let copy = dir.join("copy.db");
        std::fs::copy(&src, &copy).unwrap();
        std::fs::copy(dir.join("src.db-wal"), dir.join("copy.db-wal")).unwrap();
        drop(holder);
        assert!(std::fs::metadata(dir.join("copy.db-wal")).unwrap().len() > 0);
        let store = SqliteStore::open_readonly_current(&copy).expect("a current graph is served");
        let v: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 7, "the WAL commit is read");
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wicked-estate#507 (merge check): the sweep of stale private check directories removes only
    /// a directory holding estate's marker, and only the files a check writes; an unrelated
    /// directory with the same prefix, and a stray file in a marked one, are left alone.
    #[cfg(unix)]
    #[test]
    fn the_private_check_sweep_removes_only_marked_directories_and_their_known_files() {
        let tmp = unique_test_dir("rocheck-sweep");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let age = |d: &std::path::Path| {
            std::fs::File::open(d)
                .unwrap()
                .set_modified(hour_ago)
                .unwrap();
        };
        let unrelated = tmp.join(format!("{PRIVATE_CHECK_PREFIX}unrelated"));
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(unrelated.join("keep.txt"), b"keep").unwrap();
        age(&unrelated);
        let marked = tmp.join(format!("{PRIVATE_CHECK_PREFIX}1-1"));
        std::fs::create_dir_all(&marked).unwrap();
        std::fs::write(marked.join(PRIVATE_CHECK_MARKER), b"").unwrap();
        std::fs::write(marked.join("g.db"), b"copy").unwrap();
        age(&marked);
        let stray = tmp.join(format!("{PRIVATE_CHECK_PREFIX}2-2"));
        std::fs::create_dir_all(&stray).unwrap();
        std::fs::write(stray.join(PRIVATE_CHECK_MARKER), b"").unwrap();
        std::fs::write(stray.join("g.db"), b"copy").unwrap();
        std::fs::write(stray.join("other.txt"), b"not ours").unwrap();
        age(&stray);
        sweep_private_checks(&tmp);
        assert_eq!(std::fs::read(unrelated.join("keep.txt")).unwrap(), b"keep");
        assert!(!marked.exists(), "a stale marked directory is removed");
        assert!(
            stray.join("other.txt").exists(),
            "a file the check did not write is kept"
        );
        assert!(!stray.join("g.db").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// wicked-estate#506: an older graph whose last commit is still in its `-wal` (frames) and
    /// that has no `-shm` is refused, and the refusal leaves the directory exactly as it was: no
    /// `-shm` created, the database and its `-wal` byte for byte the same.
    #[cfg(unix)]
    #[test]
    fn an_older_graph_with_a_framed_wal_and_no_shm_is_refused_leaving_the_directory_unchanged() {
        let dir = unique_test_dir("ro-framed-wal-no-shm");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.db");
        drop(SqliteStore::open(&src).unwrap());
        let holder = Connection::open(&src).unwrap();
        holder
            .execute_batch("PRAGMA wal_autocheckpoint=0; DROP TABLE search_misses;")
            .unwrap();
        let old = dir.join("old");
        std::fs::create_dir_all(&old).unwrap();
        let db = old.join("g.db");
        std::fs::copy(&src, &db).unwrap();
        std::fs::copy(dir.join("src.db-wal"), old.join("g.db-wal")).unwrap();
        drop(holder);
        let listing = |d: &std::path::Path| {
            let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        std::fs::read(e.path()).unwrap(),
                    )
                })
                .collect();
            v.sort();
            v
        };
        let before = listing(&old);
        assert_eq!(before.len(), 2, "the database and its -wal only");
        assert!(std::fs::metadata(old.join("g.db-wal")).unwrap().len() > 0);
        let err = SqliteStore::open_readonly_current(&db)
            .err()
            .expect("an older graph is refused");
        assert!(err.to_string().contains("search_misses"), "{err}");
        assert!(!old.join("g.db-shm").exists(), "refusing it created a -shm");
        assert!(listing(&old) == before, "refusing it changed the directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wicked-estate#508: an older graph whose ONLY difference is an FTS row not keyed by its sid
    /// (no object or column missing; it awaits the #420 rebuild) and whose commit is still in its
    /// `-wal` with no `-shm` is refused on the private copy, and the refusal leaves the directory
    /// unchanged. Fails on #507's head: the copy's check had no evidence to name, so the ordinary
    /// open ran and created the `-shm` before refusing.
    #[cfg(unix)]
    #[test]
    fn a_graph_awaiting_only_the_fts_rebuild_is_refused_leaving_the_directory_unchanged() {
        let dir = unique_test_dir("ro-framed-wal-fts-marker");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.db");
        drop(SqliteStore::open(&src).unwrap());
        let holder = Connection::open(&src).unwrap();
        holder
            .execute_batch(&format!(
                "PRAGMA wal_autocheckpoint=0; DELETE FROM meta WHERE k='{FTS_ROWID_KEY}'; \
                 INSERT INTO nodes_fts(symbol, name, signature, doc) \
                   VALUES('legacy', 'legacy', '', '');"
            ))
            .unwrap();
        let old = dir.join("old");
        std::fs::create_dir_all(&old).unwrap();
        let db = old.join("g.db");
        std::fs::copy(&src, &db).unwrap();
        std::fs::copy(dir.join("src.db-wal"), old.join("g.db-wal")).unwrap();
        drop(holder);
        assert!(std::fs::metadata(old.join("g.db-wal")).unwrap().len() > 0);
        let listing = |d: &std::path::Path| {
            let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        std::fs::read(e.path()).unwrap(),
                    )
                })
                .collect();
            v.sort();
            v
        };
        let before = listing(&old);
        assert_eq!(before.len(), 2, "the database and its -wal only");
        let err = SqliteStore::open_readonly_current(&db)
            .err()
            .expect("a graph awaiting the FTS migration is refused");
        assert!(err.to_string().contains("predates this build"), "{err}");
        assert!(!old.join("g.db-shm").exists(), "refusing it created a -shm");
        assert!(listing(&old) == before, "refusing it changed the directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wicked-estate#601: each writer-only name is an object a fresh graph has, so a rename in
    /// the schema cannot leave the exemption naming nothing while the renamed object refuses.
    #[test]
    fn a_refusal_names_the_writer_its_own_snapshot_saw_601() {
        // #601 round 1 (codex): a writer that repairs the graph between the failed check and the
        // refusal's diagnostics must not be named as the build that lacks what was missing.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("g.db");
        drop(SqliteStore::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "UPDATE meta SET v = '0.0.1' WHERE k = 'writer_version'; \
                 DROP TABLE search_misses;",
            )
            .unwrap();
        let ro = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let repair = path.clone();
        TEST_AFTER_REFUSED_CHECK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                drop(SqliteStore::open(&repair).unwrap());
            }))
        });
        let err = check_current(&ro).err().map(|e| e.to_string());
        TEST_AFTER_REFUSED_CHECK.with(|hook| *hook.borrow_mut() = None);
        let err = err.expect("the graph lacked search_misses when checked");
        assert!(err.contains("search_misses"), "{err}");
        assert!(
            err.contains("last opened for writing by wicked-estate-store 0.0.1;"),
            "the writer its snapshot recorded, not the one that repaired it since: {err}"
        );
        assert!(ro.is_autocommit(), "the check's read transaction is over");
        drop(ro);
        let fixed = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert!(check_current(&fixed).is_ok(), "the repaired graph passes");
    }

    #[test]
    fn a_refusal_quotes_a_recorded_version_of_at_most_64_bytes_601() {
        // #601 round 1 (codex): the recorded value is bounded in SQL, before it is read into the
        // reader; 64 version-shaped bytes are quoted, 65 or a large value are not.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("g.db");
        drop(SqliteStore::open(&path).unwrap());
        let refusal = |value: &str| -> String {
            let c = Connection::open(&path).unwrap();
            c.execute(
                "UPDATE meta SET v = ?1 WHERE k = 'writer_version'",
                params![value],
            )
            .unwrap();
            c.execute_batch("DROP TABLE IF EXISTS search_misses;")
                .unwrap();
            drop(c);
            let ro = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            check_current(&ro).unwrap_err().to_string()
        };
        let at_limit = format!("1.{}", "0".repeat(62));
        assert_eq!(at_limit.len(), 64);
        let err = refusal(&at_limit);
        assert!(
            err.contains(&format!("wicked-estate-store {at_limit};")),
            "{err}"
        );
        let not_a_version = "a build whose recorded version is not a version";
        let over = format!("1.{}", "0".repeat(63));
        let err = refusal(&over);
        assert!(err.contains(not_a_version) && !err.contains(&over), "{err}");
        let large = "1".repeat(1 << 20);
        let err = refusal(&large);
        assert!(err.contains(not_a_version) && err.len() < 1024, "{err}");
    }

    #[test]
    fn writer_only_objects_are_schema_objects_601() {
        let fresh = SqliteStore::in_memory().unwrap();
        for name in WRITER_ONLY_OBJECTS {
            let n: i64 = fresh
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name = ?1",
                    params![name],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{name}");
        }
    }

    /// wicked-crew#1497: a graph this build wrote (empty or not) passes the read-only currency
    /// check without a byte written; one missing a schema object or column is refused, untouched.
    #[test]
    fn open_readonly_current_accepts_a_current_graph_and_refuses_a_stale_one() {
        use wicked_estate_core::{GraphWrite, Language, Location, Span};
        let dir = unique_test_dir("ro-current");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.db");
        drop(SqliteStore::open(&empty).unwrap());
        let full = dir.join("full.db");
        {
            let mut s = SqliteStore::open(&full).unwrap();
            s.upsert_nodes(&[Node::new(
                SymbolId("sym_cur".to_string()),
                NodeKind::Function,
                "cur_fn",
                Language::new("rust"),
                Location::new("src/lib.rs", Span::ZERO),
            )])
            .unwrap();
        }
        for db in [&empty, &full] {
            let before = std::fs::read(db).unwrap();
            assert!(SqliteStore::open_readonly_current(db).is_ok(), "{db:?}");
            assert!(std::fs::read(db).unwrap() == before, "{db:?} was written");
        }
        // A missing column (an older build's annotations table) and a missing table.
        let stale = dir.join("stale.db");
        std::fs::copy(&full, &stale).unwrap();
        {
            let c = Connection::open(&stale).unwrap();
            c.execute_batch("DROP INDEX IF EXISTS idx_annotations_last_verified; ALTER TABLE annotations DROP COLUMN last_verified;").unwrap();
        }
        let before = std::fs::read(&stale).unwrap();
        let err = SqliteStore::open_readonly_current(&stale)
            .err()
            .expect("stale column refused");
        // The refusal names the missing column (wicked-estate#491).
        assert!(
            err.to_string().contains("annotations.last_verified")
                && err.to_string().contains("predates this build"),
            "{err}"
        );
        assert!(std::fs::read(&stale).unwrap() == before);
        let no_table = dir.join("no-table.db");
        std::fs::copy(&full, &no_table).unwrap();
        Connection::open(&no_table)
            .unwrap()
            .execute_batch("DROP TABLE search_misses;")
            .unwrap();
        let err = SqliteStore::open_readonly_current(&no_table)
            .err()
            .expect("missing table refused");
        assert!(err.to_string().contains("search_misses"), "{err}");
    }

    // ── Brain-consolidation signal destinations ──────────────────────────────────────────────────

    #[test]
    fn edges_evidence_count_promoted_column_and_data_agree() {
        // Signal `links.evidence_count`: upsert an edge carrying evidence_count and prove BOTH the
        // authoritative field (persisted in data JSON — the fidelity guarantee) AND the promoted
        // queryable column carry the value. Code edges (no evidence_count) stay at the DEFAULT 0.
        use wicked_estate_core::ResolutionTier;
        let mut store = open();
        let related = Edge::new(
            sym("a"),
            sym("b"),
            EdgeKind::Other("governs".into()),
            ResolutionTier::Heuristic,
            "test",
        )
        .with_evidence_count(5);
        let plain_call = Edge::new(
            sym("c"),
            sym("d"),
            EdgeKind::Calls,
            ResolutionTier::Scip,
            "test",
        );
        store.upsert_edges(&[related, plain_call]).unwrap();

        // `kind` is stored as serialized JSON — compute the exact stored text via serde so the test
        // is robust to the enum's wire encoding rather than hardcoding it.
        let gov_kind = serde_json::to_string(&EdgeKind::Other("governs".into())).unwrap();
        let call_kind = serde_json::to_string(&EdgeKind::Calls).unwrap();

        // Promoted column reflects the Edge.evidence_count field for the confirmed relation…
        let col: i64 = store
            .conn
            .query_row(
                "SELECT evidence_count FROM edges WHERE kind = ?1",
                params![gov_kind],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            col, 5,
            "promoted column mirrors the Edge.evidence_count field"
        );
        // …and the authoritative value round-trips through data JSON (lossless persistence).
        let data: String = store
            .conn
            .query_row(
                "SELECT data FROM edges WHERE kind = ?1",
                params![gov_kind],
                |r| r.get(0),
            )
            .unwrap();
        let back: Edge = serde_json::from_str(&data).unwrap();
        assert_eq!(back.evidence_count, 5, "data JSON preserves evidence_count");
        // A code edge that never set it defaults to 0 — existing behavior unchanged.
        let code_ec: i64 = store
            .conn
            .query_row(
                "SELECT evidence_count FROM edges WHERE kind = ?1",
                params![call_kind],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(code_ec, 0, "an edge with no evidence_count backfills to 0");
    }

    // ── TS-S2A support plane: SQLite-specific failure, erasure and migration pins ─────────────

    fn ts_flow(byte: u32, tier: wicked_estate_core::ResolutionTier, by: &str) -> Edge {
        use wicked_estate_core::flow::{FlowEvidence, FlowFact, FlowSemantics};
        use wicked_estate_core::{Location, Span};
        let mut e = Edge::new(
            sym("ts:c"),
            sym("ts:a"),
            wicked_estate_core::edge_tags::other(wicked_estate_core::edge_tags::FLOWS_TO),
            tier,
            by,
        )
        .with_location(Location::new(
            "web.ts",
            Span {
                start_byte: byte,
                end_byte: byte + 1,
                ..Span::ZERO
            },
        ));
        FlowFact::new(
            FlowSemantics::ValuePreserving,
            FlowEvidence::Syntax,
            "assignment",
            "typescript",
        )
        .apply(&mut e);
        e
    }

    /// Every public edge row (sids, kind, data), the key's support rows, the owner's generation.
    type TsState = (
        Vec<(i64, i64, String, String)>,
        Vec<EdgeSupport>,
        Option<u64>,
    );

    fn ts_replace(
        store: &mut SqliteStore,
        owner: &SupportOwner,
        generation: u64,
        edges: &[Edge],
    ) -> Result<SupportReplacement> {
        let facts = edges
            .iter()
            .map(|e| SupportFact::from_edge(e.clone()))
            .collect::<Result<Vec<_>>>()?;
        store.replace_edge_supports(owner, generation, &facts)
    }

    fn ts_state(store: &SqliteStore) -> TsState {
        let mut stmt = store
            .conn
            .prepare("SELECT source, target, kind, data FROM edges ORDER BY source, target, kind")
            .unwrap();
        let edges = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let flows = wicked_estate_core::edge_tags::other(wicked_estate_core::edge_tags::FLOWS_TO);
        let owner = SupportOwner::new("scip-typescript", "web").unwrap();
        (
            edges,
            store
                .edge_supports(&sym("ts:c"), &sym("ts:a"), &flows)
                .unwrap(),
            store.support_generation(&owner).unwrap(),
        )
    }

    /// wicked-garden#1652: one snapshot for a whole export, whatever another connection commits.
    #[test]
    fn read_snapshot_does_not_see_a_write_committed_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot-1652.db");
        let mut writer = SqliteStore::open(&path).unwrap();
        writer.meta_set("probe", "before").unwrap();
        let reader = SqliteStore::open_readonly(&path).unwrap();
        let (first, second) = reader
            .read_snapshot(|s| {
                let first = s.meta_get("probe").unwrap();
                writer.meta_set("probe", "after").unwrap();
                (first, s.meta_get("probe").unwrap())
            })
            .unwrap();
        assert_eq!(
            (first.as_deref(), second.as_deref()),
            (Some("before"), Some("before"))
        );
        assert_eq!(reader.meta_get("probe").unwrap().as_deref(), Some("after"));
    }

    /// begin_batch stays usable on read-only handles after the IMMEDIATE change (#532).
    #[test]
    fn begin_batch_on_a_read_only_handle_still_reads_532() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readonly-batch-532.db");
        let node = wal_test_node("readonly_batch_532");
        let mut store = SqliteStore::open(&path).unwrap();
        store.upsert_nodes(std::slice::from_ref(&node)).unwrap();
        drop(store);

        let mut store = SqliteStore::open_readonly(&path).unwrap();
        store.begin_batch().unwrap();
        assert!(store.get_node(&node.symbol).unwrap().is_some());
        store.commit_batch().unwrap();
    }

    /// A read-first batch must serialize a concurrent writer and preserve both writes (#532).
    /// Without BEGIN IMMEDIATE, the other writer commits first and the batch hits BUSY_SNAPSHOT.
    #[test]
    fn batch_that_reads_first_waits_for_a_concurrent_writer_532() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("batch-532.db");
        let mut store = SqliteStore::open(&path).unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.busy_timeout(Duration::from_secs(30)).unwrap();
        let seed = wal_test_node("batch_seed_532");
        let added = wal_test_node("batch_added_532");
        store.upsert_nodes(std::slice::from_ref(&seed)).unwrap();

        store.begin_batch().unwrap();
        assert!(store.get_node(&seed.symbol).unwrap().is_some());
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = writer.execute("INSERT INTO symbols(sym) VALUES ('batch_writer_532')", []);
            done_tx.send(()).unwrap();
            result
        });
        started_rx.recv().unwrap();
        // Deferred BEGIN lets B commit here; IMMEDIATE keeps it waiting until A commits below.
        assert_eq!(
            done_rx.recv_timeout(Duration::from_millis(300)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        let write = store.upsert_nodes(std::slice::from_ref(&added));
        let commit = store.commit_batch();
        let other_write = writer.join().unwrap();

        assert!(write.is_ok(), "read-first batch write failed: {write:?}");
        assert!(commit.is_ok(), "batch commit failed: {commit:?}");
        assert!(
            other_write.is_ok(),
            "concurrent write failed: {other_write:?}"
        );
        assert!(store.get_node(&added.symbol).unwrap().is_some());
        let present: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM symbols WHERE sym = 'batch_writer_532')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            present,
            "the concurrent writer's committed row must survive"
        );
    }

    /// A standalone support replacement must wait before reading a concurrent writer's state.
    /// Without its own IMMEDIATE transaction, its read-first savepoint fails to upgrade (#532).
    #[test]
    fn standalone_support_replacement_waits_for_a_concurrent_writer_532() {
        use std::sync::mpsc;
        use std::time::Duration;
        use wicked_estate_core::ResolutionTier;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("support-532.db");
        let mut store = SqliteStore::open(&path).unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.busy_timeout(Duration::from_secs(30)).unwrap();
        writer
            .execute_batch(
                "BEGIN IMMEDIATE; INSERT INTO symbols(sym) VALUES ('support_writer_532')",
            )
            .unwrap();
        let owner = SupportOwner::new("scip-typescript", "web").unwrap();
        let fact = SupportFact::from_edge(ts_flow(1, ResolutionTier::Scip, "scip")).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            ready_rx.recv().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            writer.execute_batch("COMMIT")
        });

        assert!(store.conn.is_autocommit());
        ready_tx.send(()).unwrap();
        let replacement = store.replace_edge_supports(&owner, 1, std::slice::from_ref(&fact));
        let other_commit = writer.join().unwrap();
        assert!(
            replacement.is_ok(),
            "standalone support replacement failed: {replacement:?}"
        );
        assert!(
            other_commit.is_ok(),
            "concurrent commit failed: {other_commit:?}"
        );
        assert!(store.conn.is_autocommit());
        assert!(!store.in_batch);
        let (_, supports, generation) = ts_state(&store);
        assert_eq!(generation, Some(1));
        assert_eq!(supports.len(), 1);
        assert_eq!(supports[0].fact_id, fact.fact_id);
    }

    /// The conformance suite's failure cases are all rejected BEFORE any write, so they cannot
    /// prove the savepoint. This injects a storage failure MID-replacement (after the deletes and
    /// some inserts already ran) and requires the store to be byte-identical afterwards — outside
    /// a batch, and inside one whose own earlier writes must survive.
    #[test]
    fn support_replacement_rolls_back_a_mid_write_storage_failure() {
        use wicked_estate_core::ResolutionTier;
        let owner = SupportOwner::new("scip-typescript", "web").unwrap();
        for in_batch in [false, true] {
            let mut store = open();
            ts_replace(
                &mut store,
                &owner,
                1,
                &[
                    ts_flow(1, ResolutionTier::Scip, "scip"),
                    ts_flow(2, ResolutionTier::Scip, "scip"),
                ],
            )
            .unwrap();
            store
                .conn
                .execute_batch(
                    "CREATE TEMP TRIGGER poison BEFORE INSERT ON edge_supports \
                     WHEN NEW.data LIKE '%\"poison\"%' \
                     BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END;",
                )
                .unwrap();
            if in_batch {
                store.begin_batch().unwrap();
                store
                    .upsert_nodes(&[Node::new(
                        sym("ts:batch_node"),
                        NodeKind::Function,
                        "batch_node",
                        wicked_estate_core::Language::new("rust"),
                        wicked_estate_core::Location::new("b.rs", wicked_estate_core::Span::ZERO),
                    )])
                    .unwrap();
            }
            let before = ts_state(&store);
            // `{1,2}` → `{2,3,poison}`: the delete of 1 and the insert of 3 run before the poison
            // row aborts (BTreeMap order: fact 3 sorts before the poison fact's resolved_by).
            let err = ts_replace(
                &mut store,
                &owner,
                2,
                &[
                    ts_flow(2, ResolutionTier::Scip, "scip"),
                    ts_flow(3, ResolutionTier::Scip, "scip"),
                    ts_flow(4, ResolutionTier::Scip, "poison"),
                ],
            )
            .expect_err("the trigger aborts the replacement");
            assert!(
                err.to_string().contains("injected storage failure"),
                "{err}"
            );
            assert_eq!(
                ts_state(&store),
                before,
                "no half-old/half-new generation (in_batch={in_batch})"
            );
            assert_eq!(store.conn.is_autocommit(), !in_batch);
            assert_eq!(store.in_batch, in_batch);
            if in_batch {
                store.commit_batch().unwrap();
                assert!(
                    store.get_node(&sym("ts:batch_node")).unwrap().is_some(),
                    "a failed replacement must not roll back the caller's batch"
                );
            }
            store.conn.execute_batch("DROP TRIGGER poison").unwrap();
            let ok = ts_replace(
                &mut store,
                &owner,
                2,
                &[
                    ts_flow(2, ResolutionTier::Scip, "scip"),
                    ts_flow(3, ResolutionTier::Scip, "scip"),
                ],
            )
            .expect("the same generation is still free after the rollback");
            assert_eq!((ok.asserted, ok.retained, ok.retracted), (1, 1, 1));
        }
    }

    /// Erasure (`remove_nodes`) is total: support and base rows naming the symbol go with it.
    #[test]
    fn remove_nodes_erases_support_rows() {
        use wicked_estate_core::ResolutionTier;
        let mut store = open();
        let owner = SupportOwner::new("scip-typescript", "web").unwrap();
        ts_replace(
            &mut store,
            &owner,
            1,
            &[ts_flow(1, ResolutionTier::Scip, "scip")],
        )
        .unwrap();
        store.remove_nodes(&[sym("ts:a")]).unwrap();
        let (edges, rows, generation) = ts_state(&store);
        assert!(edges.is_empty() && rows.is_empty(), "{edges:?} {rows:?}");
        assert_eq!(generation, Some(1), "the owner's generation is kept");
        let left: i64 = store
            .conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM edge_supports) + (SELECT COUNT(*) FROM edge_base)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    /// Migration: a database written before TS-S2A (no support tables) opens read-only as "no
    /// support", gains the tables on a read-write open with every stored edge byte-identical, and
    /// its pre-existing flow envelope — every field, not just the new ones — survives a support
    /// round trip exactly.
    #[test]
    fn pre_support_database_migrates_with_the_public_envelope_intact() {
        use wicked_estate_core::flow::merge_flow_edges;
        use wicked_estate_core::{ResolutionTier, flow};
        let dir = unique_test_dir("ts-s2a-migrate");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("legacy.db");
        let flows = wicked_estate_core::edge_tags::other(wicked_estate_core::edge_tags::FLOWS_TO);

        // A merged two-fact edge carries the WHOLE TS-S1 envelope, flow_confidence_min included.
        let legacy = merge_flow_edges(vec![
            ts_flow(10, ResolutionTier::Parsed, "tree-sitter"),
            ts_flow(20, ResolutionTier::Heuristic, "tree-sitter-convention"),
        ])
        .remove(0);
        for key in [
            flow::FLOW_SEMANTICS_KEY,
            flow::FLOW_EVIDENCE_KEY,
            flow::FLOW_CONSTRUCTS_KEY,
            flow::FLOW_RULES_KEY,
            flow::FLOW_SUPPORT_KEY,
            flow::FLOW_CONFIDENCE_MIN_KEY,
            flow::CONSTRUCT_KEY,
        ] {
            assert!(legacy.metadata.contains_key(key), "fixture lacks {key}");
        }
        {
            let mut rw = SqliteStore::open(&db).unwrap();
            rw.upsert_edges(std::slice::from_ref(&legacy)).unwrap();
            // Strip the TS-S2A tables: this is now byte-for-byte a pre-TS-S2A database.
            rw.conn
                .execute_batch(
                    "DROP TABLE support_owners; DROP TABLE edge_supports; DROP TABLE edge_base;",
                )
                .unwrap();
        }
        let raw = |store: &SqliteStore| -> String {
            store
                .conn
                .query_row("SELECT data FROM edges", [], |r| r.get(0))
                .unwrap()
        };
        let original = {
            let ro = SqliteStore::open_readonly(&db).unwrap();
            assert!(
                ro.edge_supports(&sym("ts:c"), &sym("ts:a"), &flows)
                    .unwrap()
                    .is_empty()
            );
            let owner = SupportOwner::new("scip-typescript", "web").unwrap();
            assert_eq!(ro.support_generation(&owner).unwrap(), None);
            raw(&ro)
        };
        assert_eq!(serde_json::from_str::<Edge>(&original).unwrap(), legacy);

        let mut rw = SqliteStore::open(&db).unwrap();
        assert_eq!(
            raw(&rw),
            original,
            "opening migrates without rewriting a stored edge"
        );
        let public = |s: &SqliteStore| {
            s.neighbors(&sym("ts:c"), Direction::Dependencies)
                .unwrap()
                .into_iter()
                .find(|e| e.kind == flows)
                .unwrap()
        };
        assert_eq!(
            public(&rw),
            legacy,
            "every pre-existing field reads back unchanged"
        );

        let owner = SupportOwner::new("scip-typescript", "web").unwrap();
        let scip = ts_flow(30, ResolutionTier::Scip, "scip-typescript");
        ts_replace(&mut rw, &owner, 1, std::slice::from_ref(&scip)).unwrap();
        let supported = public(&rw);
        assert_eq!(
            supported,
            merge_flow_edges(vec![legacy.clone(), scip]).remove(0)
        );
        for key in legacy.metadata.keys() {
            assert!(
                supported.metadata.contains_key(key),
                "projection dropped {key}"
            );
        }
        ts_replace(&mut rw, &owner, 2, &[]).unwrap();
        assert_eq!(
            raw(&rw),
            original,
            "retracting the last support restores the stored bytes"
        );
        drop(rw);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_adds_evidence_count_to_legacy_edges() {
        // A DB whose `edges` predates the column must gain it (DEFAULT 0 backfilling every row) on
        // the idempotent migration — existing edges keep working. Mirrors the annotations-envelope
        // migration test. `annotations` is created at current shape so its migrations are no-ops.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE annotations (
               id INTEGER PRIMARY KEY AUTOINCREMENT, node_sym INTEGER NOT NULL, key TEXT NOT NULL,
               value TEXT NOT NULL, confidence REAL NOT NULL DEFAULT 1.0,
               provenance TEXT NOT NULL DEFAULT '', author TEXT NOT NULL DEFAULT '',
               ts INTEGER NOT NULL DEFAULT 0, type TEXT NOT NULL DEFAULT 'note',
               source_type TEXT NOT NULL DEFAULT 'unspecified',
               extraction_method TEXT NOT NULL DEFAULT 'manual',
               last_verified INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE edges (
               source INTEGER NOT NULL, target INTEGER NOT NULL, kind TEXT NOT NULL,
               confidence REAL NOT NULL, file TEXT NOT NULL DEFAULT '', data TEXT NOT NULL,
               PRIMARY KEY (source, target, kind)
             );
             INSERT INTO edges(source,target,kind,confidence,file,data)
               VALUES (1, 2, '\"calls\"', 1.0, '', '{}');",
        )
        .expect("create legacy edges fixture");

        {
            let mut s = conn.prepare("PRAGMA table_info(edges)").unwrap();
            let cols: Vec<String> = s
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            assert!(
                !cols.iter().any(|c| c == "evidence_count"),
                "precondition: legacy edges lacks evidence_count"
            );
        }

        migrate_schema(&conn).expect("migration must add evidence_count");
        let ec: i64 = conn
            .query_row("SELECT evidence_count FROM edges", [], |r| r.get(0))
            .expect("column readable after migration");
        assert_eq!(ec, 0, "pre-existing edge backfills to 0");

        migrate_schema(&conn).expect("second migration run must be a no-op");
    }

    #[test]
    fn access_log_record_import_and_stats() {
        // Signal `access_log`: record + bulk-import telemetry, then aggregate it the way the brain's
        // ranking boost does — total accesses and DISTINCT-session diversity per item.
        let mut store = open();
        store.record_access("k1", "sess-a", 1000).unwrap();
        let n = store
            .import_access_log(&[
                AccessRecord {
                    item_id: "k1".into(),
                    session_id: "sess-a".into(),
                    accessed_at: 2000,
                },
                AccessRecord {
                    item_id: "k1".into(),
                    session_id: "sess-b".into(),
                    accessed_at: 3000,
                },
                AccessRecord {
                    item_id: "k2".into(),
                    session_id: "sess-a".into(),
                    accessed_at: 4000,
                },
            ])
            .unwrap();
        assert_eq!(n, 3, "import returns rows written");

        let (count, sessions) = store.access_stats("k1").unwrap();
        assert_eq!(count, 3, "k1: 1 recorded + 2 imported");
        assert_eq!(sessions, 2, "k1 seen from 2 distinct sessions");
        assert_eq!(
            store.access_stats("nope").unwrap(),
            (0, 0),
            "a never-accessed item aggregates to zero"
        );
    }

    #[test]
    fn search_misses_record_import_and_read() {
        // Signal `search_misses`: record + bulk-import misses, then read them most-recent-first with
        // the inclusive `since` bound — the synonym-suggestion input.
        let mut store = open();
        store
            .record_search_miss("old query", 1000, Some("sess"))
            .unwrap();
        store
            .import_search_misses(&[
                SearchMissRecord {
                    query: "middle".into(),
                    searched_at: 2000,
                    session_id: None,
                },
                SearchMissRecord {
                    query: "newest".into(),
                    searched_at: 3000,
                    session_id: Some("s2".into()),
                },
            ])
            .unwrap();

        let all = store.search_misses(10, None).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].query, "newest", "most-recent first");
        assert_eq!(all[2].query, "old query");
        assert_eq!(all[1].session_id, None, "nullable session_id round-trips");

        let recent = store.search_misses(10, Some(2000)).unwrap();
        assert_eq!(
            recent.len(),
            2,
            "since=2000 (inclusive) excludes the ts=1000 miss"
        );
        assert!(recent.iter().all(|m| m.searched_at >= 2000));
    }

    /// #358: `record_search_miss` is the `GraphWrite` trait method, and a read-only open writes
    /// nothing and does not fail — the miss is reported to the caller either way.
    #[test]
    fn record_search_miss_is_a_trait_write_and_read_only_opens_skip_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("graph.db");
        {
            let mut rw = SqliteStore::open(&db).expect("open");
            GraphWrite::record_search_miss(&mut rw, "orderservice.create", 42, None).unwrap();
        }
        let mut ro = SqliteStore::open_readonly(&db).expect("readonly open");
        GraphWrite::record_search_miss(&mut ro, "skipped", 43, Some("s")).unwrap();
        let rows = ro.search_misses(10, None).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].query, "orderservice.create");
        assert_eq!(rows[0].session_id, None);
    }

    // ── Shared-Import remove_file: sqlite-leg assertions (incr-integrity lane, D5) ──────────

    /// The kind filter in remove_file binds the serde form of `NodeKind::Import` directly, so it
    /// cannot drift — this test pins the quote-including shape of that value (§11 quote-leak
    /// scar: the stored TEXT is `"import"` WITH the JSON quotes, matched in raw SQL as
    /// `'"import"'`).
    #[test]
    fn import_kind_serde_form_is_quoted_snake_case() {
        assert_eq!(
            serde_json::to_string(&NodeKind::Import).unwrap(),
            "\"import\"",
            "NodeKind::Import must serialize to the quote-including literal the kind column stores"
        );
    }

    fn shared_import_fixture(store: &mut SqliteStore) {
        use wicked_estate_core::{EdgeKind, Language, Location, ResolutionTier, Span};
        let file_node = |name: &str, path: &str| {
            Node::new(
                sym(name),
                NodeKind::File,
                name,
                Language::new("rust"),
                Location::new(path, Span::ZERO),
            )
        };
        let import_node = |name: &str, home: &str| {
            Node::new(
                sym(name),
                NodeKind::Import,
                name,
                Language::new("rust"),
                Location::new(home, Span::ZERO),
            )
        };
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
        store.begin_batch().unwrap();
        store
            .upsert_nodes(&[
                file_node("fa", "imp/a.rs"),
                file_node("fo", "imp/o.rs"),
                import_node("shared_spec", "imp/o.rs"), // owner: imp/o.rs
            ])
            .unwrap();
        store
            .upsert_edges(&[
                imports("fa", "shared_spec", "imp/a.rs"),
                imports("fo", "shared_spec", "imp/o.rs"),
            ])
            .unwrap();
        store.commit_batch().unwrap();
    }

    fn fts_rows_for(store: &SqliteStore, sym_str: &str) -> i64 {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM nodes_fts WHERE symbol=?1",
                params![sym_str],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// D5: a KEPT Import node keeps its FTS row and its embedding; the removed owner's own
    /// (non-kept) nodes lose both.
    #[test]
    fn remove_owner_keeps_fts_and_embedding_for_kept_import_node() {
        let mut store = open();
        shared_import_fixture(&mut store);
        store
            .set_embedding(&sym("shared_spec"), &unit_vec(4, 0))
            .unwrap();
        store.set_embedding(&sym("fo"), &unit_vec(4, 1)).unwrap();

        store.remove_file("imp/o.rs").unwrap();

        // Kept node: graph row re-homed, FTS row intact, embedding intact.
        let kept = store.get_node(&sym("shared_spec")).unwrap().unwrap();
        assert_eq!(kept.location.file, "imp/a.rs", "re-homed to the survivor");
        assert_eq!(
            fts_rows_for(&store, "shared_spec"),
            1,
            "the kept Import node keeps exactly one nodes_fts row"
        );
        assert!(
            store.embedding(&sym("shared_spec")).unwrap().is_some(),
            "the kept Import node keeps its embedding row"
        );
        // Non-kept nodes of the removed file: FTS + embedding rows gone.
        assert_eq!(
            fts_rows_for(&store, "fo"),
            0,
            "the removed owner File node loses its FTS row"
        );
        assert!(
            store.embedding(&sym("fo")).unwrap().is_none(),
            "the removed owner File node loses its embedding row"
        );
    }

    /// D5 skip-not-reinsert: the incremental owner-EDIT path (remove_file + skip-FTS re-upsert +
    /// bulk FTS rebuild keyed by CURRENT nodes.file) must end with EXACTLY ONE nodes_fts row for
    /// the still-imported spec — a delete-then-reinsert implementation of the keep would leave 2.
    #[test]
    fn owner_edited_still_imports_leaves_exactly_one_fts_row() {
        use wicked_estate_core::{Language, Location, Span};
        let mut store = open();
        shared_import_fixture(&mut store);
        assert_eq!(fts_rows_for(&store, "shared_spec"), 1, "baseline");

        // Incremental owner edit: remove, then re-extract with the import still present.
        store.begin_batch().unwrap();
        store.remove_file("imp/o.rs").unwrap();
        store
            .upsert_nodes_no_fts(&[
                Node::new(
                    sym("fo"),
                    NodeKind::File,
                    "fo",
                    Language::new("rust"),
                    Location::new("imp/o.rs", Span::ZERO),
                ),
                Node::new(
                    sym("shared_spec"),
                    NodeKind::Import,
                    "shared_spec",
                    Language::new("rust"),
                    Location::new("imp/o.rs", Span::ZERO),
                ),
            ])
            .unwrap();
        store.rebuild_fts_for_files(&["imp/o.rs"]).unwrap();
        store.commit_batch().unwrap();

        assert_eq!(
            fts_rows_for(&store, "shared_spec"),
            1,
            "exactly one FTS row after the owner-edited-still-imports cycle (2 = the keep \
             re-inserted instead of skipping; 0 = the keep dropped search visibility)"
        );
        assert_eq!(fts_rows_for(&store, "fo"), 1, "owner File node rebuilt");
    }

    /// `data_version` moves when ANOTHER connection commits to the file, never for this
    /// connection's own writes (the knowledge plane's read-again check, DES-PM-001 §3.4).
    #[test]
    fn data_version_moves_on_another_connections_commit() {
        use wicked_estate_core::{Language, Location, Span};
        let node = |name: &str| {
            Node::new(
                sym(name),
                NodeKind::Function,
                name,
                Language::new("rust"),
                Location::new("src/lib.rs", Span::ZERO),
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.db");
        let mut a = SqliteStore::open(path.to_str().unwrap()).unwrap();
        let mut b = SqliteStore::open(path.to_str().unwrap()).unwrap();
        let v0 = a.data_version().unwrap();
        a.upsert_nodes(&[node("own")]).unwrap();
        assert_eq!(a.data_version().unwrap(), v0, "its own write");
        b.upsert_nodes(&[node("other")]).unwrap();
        assert_ne!(a.data_version().unwrap(), v0, "another connection's commit");
    }

    /// `rollback_batch` discards every write since `begin_batch` (nodes and their FTS rows), so a
    /// later `commit_batch` cannot commit half of a logical unit; it is a no-op outside a batch.
    #[test]
    fn rollback_batch_discards_the_open_batch() {
        use wicked_estate_core::{Language, Location, Span};
        let node = |name: &str| {
            Node::new(
                sym(name),
                NodeKind::Function,
                name,
                Language::new("rust"),
                Location::new("src/lib.rs", Span::ZERO),
            )
        };
        let mut store = open();
        store.upsert_nodes(&[node("kept")]).unwrap();
        store.rollback_batch().unwrap(); // no batch open: a no-op

        store.begin_batch().unwrap();
        store.upsert_nodes(&[node("discarded")]).unwrap();
        store.rollback_batch().unwrap();
        store.begin_batch().unwrap();
        store.upsert_nodes(&[node("later")]).unwrap();
        store.commit_batch().unwrap();

        assert!(store.get_node(&sym("kept")).unwrap().is_some());
        assert!(store.get_node(&sym("later")).unwrap().is_some());
        assert!(
            store.get_node(&sym("discarded")).unwrap().is_none(),
            "a rolled-back write must not be committed by a later batch"
        );
        let fts = store
            .find_symbols(&SymbolQuery {
                text: Some("discarded".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(fts.is_empty(), "the rolled-back FTS row is gone too");
    }

    // ── #420: nodes_fts keyed by rowid = sid ─────────────────────────────────

    /// A node in `file` whose doc carries a searchable token.
    fn fts_node(name: &str, file: &str) -> Node {
        let mut n = make_node(name, file);
        n.doc = Some(format!("doc{name}"));
        n
    }

    /// The #420 invariant: exactly one FTS row per node, keyed by the node's sid, carrying the
    /// node's string symbol. Any drift (an orphan row, a missing row, a duplicate, a row whose
    /// rowid is not its sid) fails it.
    fn assert_fts_keyed_by_sid(store: &SqliteStore) {
        let q = |sql: &str| -> i64 { store.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        let nodes = q("SELECT COUNT(*) FROM nodes");
        let fts = q("SELECT COUNT(*) FROM nodes_fts");
        let keyed = q("SELECT COUNT(*) FROM nodes_fts f \
                       JOIN nodes n ON n.symbol = f.rowid \
                       JOIN symbols s ON s.sid = n.symbol AND s.sym = f.symbol");
        assert_eq!(fts, nodes, "one FTS row per node");
        assert_eq!(keyed, nodes, "every FTS row is keyed by its node's sid");
    }

    fn fts_hits(store: &SqliteStore, text: &str) -> Vec<String> {
        let q = SymbolQuery {
            text: Some(text.to_string()),
            ..Default::default()
        };
        let mut v: Vec<String> = store
            .find_symbols(&q)
            .unwrap()
            .into_iter()
            .map(|n| n.symbol.0)
            .collect();
        v.sort();
        v
    }

    /// Every FTS write path keeps the invariant: per-node upsert, skip-FTS + bulk rebuild,
    /// remove_file, a multi-file re-home, erasure, and the redaction rebuild (#405).
    #[test]
    fn fts_rows_stay_keyed_by_sid_across_every_write_path_420() {
        let mut store = open();
        // Per-node FTS path.
        store
            .upsert_nodes(&[fts_node("a1", "a.rs"), fts_node("a2", "a.rs")])
            .unwrap();
        assert_fts_keyed_by_sid(&store);
        // Re-upserting the same nodes replaces their rows (no duplicate).
        store.upsert_nodes(&[fts_node("a1", "a.rs")]).unwrap();
        assert_fts_keyed_by_sid(&store);
        // Skip-FTS + bulk rebuild (the index hot path), including a re-extract of a.rs.
        store.begin_batch().unwrap();
        store.remove_file("a.rs").unwrap();
        store
            .upsert_nodes_no_fts(&[
                fts_node("a1", "a.rs"),
                fts_node("b1", "b.rs"),
                fts_node("b2", "b.rs"),
            ])
            .unwrap();
        store.rebuild_fts_for_files(&["a.rs", "b.rs"]).unwrap();
        store.commit_batch().unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "doca2"), Vec::<String>::new());
        assert_eq!(fts_hits(&store, "docb2"), vec!["b2".to_string()]);
        // Multi-file re-home: a declaration in m.h and the definition in m.cpp; removing m.cpp
        // re-homes the node onto m.h and refreshes its FTS row in place.
        let mut decl = fts_node("m", "m.h").as_declaration();
        decl.doc = Some("protodoc".into());
        let mut def = fts_node("m", "m.cpp");
        def.doc = Some("impldoc".into());
        store.upsert_nodes(&[decl, def]).unwrap();
        assert_eq!(fts_hits(&store, "impldoc"), vec!["m".to_string()]);
        store.remove_file("m.cpp").unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "impldoc"), Vec::<String>::new());
        assert_eq!(fts_hits(&store, "protodoc"), vec!["m".to_string()]);
        // Erasure.
        store.remove_nodes(&[sym("b1")]).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "docb1"), Vec::<String>::new());
        // Redaction rebuild keeps the key and the marker.
        store.migrate_redaction(&|_, t| t.to_string(), "t").unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "docb2"), vec!["b2".to_string()]);
        assert!(
            fts_rowid_migrated(&store.conn).unwrap(),
            "every row keyed by its sid after the redaction rebuild"
        );
        assert_eq!(
            store.meta_value(FTS_ROWID_KEY).as_deref(),
            Some(FTS_ROWID_SID),
            "the rebuild still writes the marker older readers check"
        );
    }

    /// A store written before #420 (FTS rows with automatic rowids, plus a duplicate row from old
    /// drift, no guard trigger, no marker) is rebuilt once on the first writer open: keyed by sid,
    /// duplicate gone, search unchanged. The live sids have a gap (an edge-only symbol between the
    /// two nodes), so automatic rowids cannot pass for sids. A read-only open never migrates (and
    /// still answers); a second open is a no-op.
    #[test]
    fn legacy_fts_rowids_migrate_once_on_writer_open_420() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        {
            let mut store = SqliteStore::open(&path).unwrap();
            store.upsert_nodes(&[fts_node("l1", "l.rs")]).unwrap();
            store.intern("gap_edge_only").unwrap();
            store.upsert_nodes(&[fts_node("l2", "l.rs")]).unwrap();
        }
        {
            // Rewrite the FTS table the way a pre-#420 build left it.
            let conn = Connection::open(&path).unwrap();
            let sid_l2: i64 = conn
                .query_row("SELECT sid FROM symbols WHERE sym='l2'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(sid_l2, 3, "fixture: the live sids are 1 and 3");
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS nodes_fts_rowid_guard; \
                 DELETE FROM meta WHERE k = 'fts_rowid'; \
                 DROP TABLE nodes_fts; \
                 CREATE VIRTUAL TABLE nodes_fts USING fts5(symbol UNINDEXED, name, signature, doc); \
                 INSERT INTO nodes_fts(symbol, name, signature, doc) \
                   SELECT s.sym, n.name, '', 'doc' || n.name \
                   FROM nodes n JOIN symbols s ON s.sid = n.symbol ORDER BY n.symbol; \
                 INSERT INTO nodes_fts(symbol, name, signature, doc) VALUES('l1','l1','','docl1');",
            )
            .unwrap();
            let rowid_l2: i64 = conn
                .query_row("SELECT rowid FROM nodes_fts WHERE symbol='l2'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_ne!(rowid_l2, sid_l2, "fixture: legacy rowids are not sids");
        }
        {
            let ro = SqliteStore::open_readonly(&path).unwrap();
            assert_eq!(
                ro.meta_value(FTS_ROWID_KEY),
                None,
                "read-only open never migrates"
            );
            assert_eq!(fts_hits(&ro, "docl2"), vec!["l2".to_string()]);
        }
        {
            let mut store = SqliteStore::open(&path).unwrap();
            assert_fts_keyed_by_sid(&store);
            assert_eq!(fts_hits(&store, "docl1"), vec!["l1".to_string()]);
            assert_eq!(
                store.meta_value(FTS_ROWID_KEY).as_deref(),
                Some(FTS_ROWID_SID)
            );
            // Sid-keyed maintenance after the migration finds the migrated rows.
            store.remove_nodes(&[sym("l2")]).unwrap();
            assert_fts_keyed_by_sid(&store);
            assert_eq!(fts_hits(&store, "docl2"), Vec::<String>::new());
            // Plant a change only a rebuild would pick up: a second open must not rebuild.
            store
                .conn
                .execute(
                    "UPDATE nodes SET name = 'renamed' WHERE symbol = \
                     (SELECT sid FROM symbols WHERE sym = 'l1')",
                    [],
                )
                .unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        let fts_name: String = store
            .conn
            .query_row("SELECT name FROM nodes_fts WHERE symbol = 'l1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fts_name, "l1", "second open did not rebuild");
    }

    /// An OLDER binary writing a migrated store (delete by symbol text, insert with an automatic
    /// rowid) breaks the sid key for that row. The next writer open sees the row (#570: no trigger
    /// is needed) and rebuilds, and an erasure afterwards leaves no row holding the text.
    #[test]
    fn older_writer_after_migration_is_healed_on_next_open_420() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.db");
        {
            let mut store = SqliteStore::open(&path).unwrap();
            store.intern("gap_edge_only").unwrap();
            store
                .upsert_nodes(&[fts_node("a", "a.rs"), fts_node("b", "b.rs")])
                .unwrap();
        }
        {
            // What a pre-#420 binary's per-node FTS upsert of `a` does.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DELETE FROM nodes_fts WHERE symbol = 'a'; \
                 INSERT INTO nodes_fts(symbol, name, signature, doc) \
                   VALUES('a', 'a', '', 'oldbinarytoken');",
            )
            .unwrap();
            assert!(
                !fts_rowid_migrated(&conn).unwrap(),
                "the old writer's row is not keyed by its sid"
            );
        }
        let mut store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert!(fts_rowid_migrated(&store.conn).unwrap(), "rebuilt");
        store.upsert_nodes(&[fts_node("a", "a.rs")]).unwrap();
        assert_fts_keyed_by_sid(&store);
        store.remove_nodes(&[sym("a")]).unwrap();
        let left: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM nodes_fts WHERE symbol = 'a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "no FTS row of the erased node survives");
        assert_eq!(fts_hits(&store, "oldbinarytoken"), Vec::<String>::new());
    }

    /// Open `path` the way `node:sqlite` and `better-sqlite3` do by default: with
    /// `SQLITE_DBCONFIG_DEFENSIVE` on (#570), and count its nodes.
    fn defensive_node_count(path: &std::path::Path) -> rusqlite::Result<i64> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        conn.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
    }

    /// The FTS hits a defensive client gets for `token` (`node:sqlite`'s default open, #570).
    fn defensive_fts_hits(path: &std::path::Path, token: &str) -> rusqlite::Result<Vec<String>> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        let mut stmt =
            conn.prepare("SELECT symbol FROM nodes_fts WHERE nodes_fts MATCH ?1 ORDER BY 1")?;
        stmt.query_map([token], |r| r.get(0))?.collect()
    }

    /// #570: a store this build writes reads in a defensive SQLite client (`nodes` and an FTS
    /// MATCH) at every stage, each checked BEFORE another writer open could repair it: right
    /// after fresh writes, after the #420 rebuild of a planted legacy row, after the redaction
    /// rebuild, and after a reopen. On 0.35.x every rebuild installed a trigger on the shadow
    /// table `nodes_fts_content`, and a defensive client failed its first statement with
    /// "malformed database schema".
    #[test]
    fn a_defensive_client_reads_a_store_this_build_wrote_570() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("defensive.db");
        let mut store = SqliteStore::open(&path).unwrap();
        store
            .upsert_nodes(&[fts_node("d1", "d.rs"), fts_node("d2", "d.rs")])
            .unwrap();
        assert_eq!(defensive_node_count(&path).unwrap(), 2, "fresh writes");
        assert_eq!(defensive_fts_hits(&path, "docd2").unwrap(), vec!["d2"]);
        // A legacy row (an older writer's automatic rowid), healed by the next writer open's
        // #420 rebuild; the defensive read comes straight after that open.
        drop(store);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DELETE FROM nodes_fts WHERE symbol = 'd1'; \
                 INSERT INTO nodes_fts(symbol, name, signature, doc) \
                   VALUES('d1', 'd1', '', 'docd1');",
            )
            .unwrap();
            assert!(!fts_rowid_migrated(&conn).unwrap(), "fixture: a legacy row");
        }
        let mut store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(
            defensive_node_count(&path).unwrap(),
            2,
            "after the #420 rebuild"
        );
        assert_eq!(defensive_fts_hits(&path, "docd1").unwrap(), vec!["d1"]);
        store.migrate_redaction(&|_, t| t.to_string(), "t").unwrap();
        assert_eq!(
            defensive_node_count(&path).unwrap(),
            2,
            "after the redaction rebuild"
        );
        assert_eq!(defensive_fts_hits(&path, "docd2").unwrap(), vec!["d2"]);
        drop(store);
        drop(SqliteStore::open(&path).unwrap());
        assert_eq!(defensive_node_count(&path).unwrap(), 2, "after a reopen");
    }

    /// #570 review: the row check also covers completeness. A populated store whose FTS table is
    /// missing (a store written before FTS existed: the writer's SCHEMA re-creates it empty) or
    /// partial is refused by the read-only currency check and rebuilt by the next writer open; the
    /// old marker gate did the same.
    #[test]
    fn a_populated_store_with_a_missing_or_partial_fts_table_is_rebuilt_570() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-fts.db");
        {
            let mut store = SqliteStore::open(&path).unwrap();
            store
                .upsert_nodes(&[fts_node("e1", "e.rs"), fts_node("e2", "e.rs")])
                .unwrap();
        }
        for plant in [
            "DROP TABLE nodes_fts",
            "DELETE FROM nodes_fts WHERE symbol = 'e2'",
        ] {
            {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(plant).unwrap();
            }
            if plant.starts_with("DELETE") {
                let err = SqliteStore::open_readonly_current(&path)
                    .err()
                    .expect("a partial FTS table awaits a writer's rebuild");
                assert!(err.to_string().contains("predates this build"), "{err}");
            }
            let store = SqliteStore::open(&path).unwrap();
            assert_fts_keyed_by_sid(&store);
            assert_eq!(fts_hits(&store, "doce2"), vec!["e2".to_string()], "{plant}");
            drop(store);
            assert!(SqliteStore::open_readonly_current(&path).is_ok(), "{plant}");
        }
    }

    /// #570: a store a 0.35.x build wrote carries the shadow-table guard trigger, which a defensive
    /// client refuses. The first writer open of this build drops it, keeps the rows keyed by sid,
    /// and the store reads in defensive mode from then on.
    #[test]
    fn a_writer_open_drops_the_legacy_shadow_table_trigger_570() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-guard.db");
        {
            let mut store = SqliteStore::open(&path).unwrap();
            store.upsert_nodes(&[fts_node("g1", "g.rs")]).unwrap();
            // The exact trigger 0.35.10 installed (sqlite.rs FTS_ROWID_GUARD_DDL at 950919c).
            store
                .conn
                .execute_batch(
                    "CREATE TRIGGER IF NOT EXISTS nodes_fts_rowid_guard \
                     AFTER INSERT ON nodes_fts_content \
                     WHEN NEW.id IS NOT (SELECT sid FROM symbols WHERE sym = NEW.c0) \
                     BEGIN DELETE FROM meta WHERE k = 'fts_rowid'; END",
                )
                .unwrap();
        }
        let err = defensive_node_count(&path).expect_err("0.35.x store fails defensive open");
        assert!(err.to_string().contains("shadow"), "{err}");
        {
            let store = SqliteStore::open(&path).unwrap();
            assert_fts_keyed_by_sid(&store);
            assert!(
                !store
                    .conn
                    .prepare(
                        "SELECT 1 FROM sqlite_master WHERE type='trigger' \
                     AND name='nodes_fts_rowid_guard'"
                    )
                    .unwrap()
                    .exists([])
                    .unwrap()
            );
        }
        assert_eq!(defensive_node_count(&path).unwrap(), 1);
    }

    /// The regression gate for #420: the VM cost of re-extracting one file (remove_file +
    /// per-node FTS upsert + erasure of a few ids) must not grow with the number of FTS rows OTHER
    /// repos hold in the same database. With per-symbol FTS deletes every delete scanned the whole
    /// table, so 10x the co-located rows cost ~10x the ops; keyed by rowid it stays flat.
    #[test]
    fn fts_maintenance_cost_is_independent_of_colocated_rows_420() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        fn ops_for(colocated: usize) -> u64 {
            let mut store = open();
            let other: Vec<Node> = (0..colocated)
                .map(|i| fts_node(&format!("o{i}"), &format!("other/{}.rs", i / 100)))
                .collect();
            let files: Vec<String> = (0..colocated.div_ceil(100))
                .map(|f| format!("other/{f}.rs"))
                .collect();
            store.begin_batch().unwrap();
            store.upsert_nodes_no_fts(&other).unwrap();
            store
                .rebuild_fts_for_files(&files.iter().map(String::as_str).collect::<Vec<_>>())
                .unwrap();
            let mine: Vec<Node> = (0..50)
                .map(|i| fts_node(&format!("m{i}"), "mine.rs"))
                .collect();
            store.upsert_nodes(&mine).unwrap();
            store.commit_batch().unwrap();

            let ops = Arc::new(AtomicU64::new(0));
            let counter = Arc::clone(&ops);
            store.conn.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            store.begin_batch().unwrap();
            store.remove_file("mine.rs").unwrap();
            store.upsert_nodes(&mine).unwrap();
            store
                .remove_nodes(&(0..10).map(|i| sym(&format!("m{i}"))).collect::<Vec<_>>())
                .unwrap();
            store.commit_batch().unwrap();
            store.conn.progress_handler(0, None::<fn() -> bool>);
            assert_fts_keyed_by_sid(&store);
            ops.load(Ordering::Relaxed)
        }
        let small = ops_for(1_000);
        let large = ops_for(10_000);
        assert!(
            large < small * 2,
            "re-extracting one file cost {large} op-ticks next to 10k co-located FTS rows vs \
             {small} next to 1k: FTS maintenance scales with other repos' rows (#420)"
        );
    }

    // ── #589: the open-time FTS check is O(log n) on a verified store ────────

    /// VM op-ticks `f` costs on `conn` (`Connection::progress_handler`, as the #420 gate counts).
    fn op_ticks(conn: &Connection, f: impl FnOnce(&Connection)) -> u64 {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        let ops = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&ops);
        conn.progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        f(conn);
        conn.progress_handler(0, None::<fn() -> bool>);
        ops.load(Ordering::Relaxed)
    }

    /// #589: on a store this build verified and then wrote in a batched session (an index run's
    /// shape: skip-FTS nodes plus the bulk FTS rebuild, then a re-extract of one file), the FTS
    /// check a writer open runs and the read-only currency check each cost the same at 10k nodes
    /// as at 1k. The full row check (#571) reads every FTS row: 10x the rows, ~10x the ops.
    #[test]
    fn a_verified_stores_open_time_fts_check_does_not_grow_with_its_rows_589() {
        fn costs(nodes: usize) -> (u64, u64) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("flat.db");
            {
                let mut store = SqliteStore::open(&path).unwrap();
                let all: Vec<Node> = (0..nodes)
                    .map(|i| fts_node(&format!("n{i}"), &format!("f/{}.rs", i / 100)))
                    .collect();
                let files: Vec<String> = (0..nodes.div_ceil(100))
                    .map(|f| format!("f/{f}.rs"))
                    .collect();
                store.begin_batch().unwrap();
                store.upsert_nodes_no_fts(&all).unwrap();
                store
                    .rebuild_fts_for_files(&files.iter().map(String::as_str).collect::<Vec<_>>())
                    .unwrap();
                store.commit_batch().unwrap();
                store.begin_batch().unwrap();
                store.remove_file("f/0.rs").unwrap();
                store.upsert_nodes(&all[..100]).unwrap();
                store.commit_batch().unwrap();
            }
            let writer = Connection::open(&path).unwrap();
            let w = op_ticks(&writer, |c| migrate_fts_rowids(c).unwrap());
            drop(writer);
            let ro = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let r = op_ticks(&ro, |c| check_current(c).unwrap());
            (w, r)
        }
        let (w1, r1) = costs(1_000);
        let (w10, r10) = costs(10_000);
        assert!(
            w10 < w1 * 2,
            "the writer open's FTS check cost {w10} op-ticks at 10k nodes vs {w1} at 1k (#589)"
        );
        assert!(
            r10 < r1 * 2,
            "the read-only currency check cost {r10} op-ticks at 10k nodes vs {r1} at 1k (#589)"
        );
    }

    /// The `(rowid, symbol)` of every FTS row, by rowid.
    fn fts_rows(conn: &Connection) -> Vec<(i64, String)> {
        let mut stmt = conn
            .prepare("SELECT rowid, symbol FROM nodes_fts ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// A verified store with nodes `a` (sid 1) and `c` (sid 5) in f.rs and `b` (sid 3) in g.rs:
    /// sids 2 and 4 are edge-only symbols, so automatic rowids cannot pass for sids.
    fn verified_abc(path: &std::path::Path) {
        {
            let mut store = SqliteStore::open(path).unwrap();
            store.upsert_nodes(&[fts_node("a", "f.rs")]).unwrap();
            store.intern("gap1").unwrap();
            store.upsert_nodes(&[fts_node("b", "g.rs")]).unwrap();
            store.intern("gap2").unwrap();
            store.upsert_nodes(&[fts_node("c", "f.rs")]).unwrap();
        }
        // A writer open of this build checks the rows (and may record that it did).
        let store = SqliteStore::open(path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(
            fts_rows(&store.conn),
            vec![(1, "a".into()), (3, "b".into()), (5, "c".into())],
            "fixture: sids 1, 3 and 5"
        );
    }

    /// #589, the counterexample that sank the top-rowid fingerprint: an OLDER binary re-indexes
    /// f.rs (its FTS rows deleted by symbol text, re-inserted with automatic rowids), which puts
    /// the top node back on its own sid and `a` on a gap: rows (3,b) (4,a) (5,c). The highest
    /// rowid, its symbol and the row count all match the verified store. The read-only check
    /// refuses it (without reaching a write), the next writer open rebuilds, and an erasure of
    /// `a` afterwards leaves none of its text searchable.
    #[test]
    fn an_older_writers_reindex_that_restores_the_top_row_is_still_rebuilt_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("older-reindex.db");
        verified_abc(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DELETE FROM nodes_fts WHERE symbol IN ('a', 'c'); \
                 INSERT INTO nodes_fts(symbol, name, signature, doc) \
                   VALUES('a', 'a', '', 'oldbinarytoken'); \
                 INSERT INTO nodes_fts(symbol, name, signature, doc) VALUES('c', 'c', '', 'docc');",
            )
            .unwrap();
            assert_eq!(
                fts_rows(&conn),
                vec![(3, "b".into()), (4, "a".into()), (5, "c".into())],
                "fixture: the older writer's rows"
            );
        }
        let err = SqliteStore::open_readonly_current(&path)
            .err()
            .expect("rows not keyed by sid await a writer's rebuild");
        assert!(err.to_string().contains("predates this build"), "{err}");
        assert!(
            err.to_string().contains("not all keyed"),
            "the read-only check says why, never a failed write: {err}"
        );
        let mut store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        store.remove_nodes(&[sym("a")]).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "oldbinarytoken"), Vec::<String>::new());
        assert_eq!(fts_hits(&store, "doca"), Vec::<String>::new());
        drop(store);
        assert!(SqliteStore::open_readonly_current(&path).is_ok());
    }

    /// #589: an older binary deleting a non-top FTS row (the top row, the count of nodes and the
    /// highest sid unchanged) is caught on the next open and rebuilt.
    #[test]
    fn an_older_writers_delete_of_a_lower_fts_row_is_still_rebuilt_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("older-delete.db");
        verified_abc(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("DELETE FROM nodes_fts WHERE symbol = 'a'")
                .unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "doca"), vec!["a".to_string()]);
    }

    /// #589: nodes this build wrote without their FTS rows (the skip-FTS path) and committed
    /// before the bulk FTS rebuild ran (a run cut short) are not taken as verified by the next
    /// open: it rebuilds them into search.
    #[test]
    fn skip_fts_nodes_committed_without_their_rebuild_are_rebuilt_on_the_next_open_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skip-fts.db");
        verified_abc(&path);
        {
            let mut store = SqliteStore::open(&path).unwrap();
            store.begin_batch().unwrap();
            store.upsert_nodes_no_fts(&[fts_node("d", "h.rs")]).unwrap();
            store.commit_batch().unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "docd"), vec!["d".to_string()]);
    }

    /// #589: an older binary's write between the full row check and the stamp. The stamp is only
    /// ever written for a state that was checked: here the state changed under the check, so the
    /// write lock's re-check sees the older writer's row and rebuilds before stamping.
    #[test]
    fn an_older_write_between_the_check_and_the_stamp_is_checked_again_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("between.db");
        verified_abc(&path);
        {
            // This build's own autocommit write: its node write deletes the stamp, so the next
            // open runs the full check.
            let mut store = SqliteStore::open(&path).unwrap();
            store.upsert_nodes(&[fts_node("b", "g.rs")]).unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        assert!(!fts_stamped(&conn).unwrap(), "fixture: the stamp is gone");
        let nonce = mark_fts_pending(&conn).unwrap();
        let seen = fts_check_snapshot(&conn).unwrap();
        assert!(seen.keyed, "fixture: the rows are keyed when checked");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "DELETE FROM nodes_fts WHERE symbol = 'a'; \
                 INSERT INTO nodes_fts(symbol, name, signature, doc) \
                   VALUES('a', 'a', '', 'oldbinarytoken');",
            )
            .unwrap();
        }
        settle_fts(&conn, &nonce, &seen).unwrap();
        assert!(
            fts_rowid_migrated(&conn).unwrap(),
            "rebuilt, not stamped as checked"
        );
        assert!(fts_stamped(&conn).unwrap(), "stamped at the rebuilt state");
        drop(conn);
        let store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "oldbinarytoken"), Vec::<String>::new());
        assert_eq!(fts_hits(&store, "doca"), vec!["a".to_string()]);
    }

    /// #589 (review r1): a node written without its FTS row between the full row check and the
    /// stamp (another writer's skip-FTS write, its bulk rebuild not run) leaves the FTS state as it
    /// was, but its node write deletes the check's nonce: the write lock's re-check sees the
    /// missing row and rebuilds before stamping.
    #[test]
    fn a_node_written_between_the_check_and_the_stamp_is_checked_again_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-between.db");
        verified_abc(&path);
        let mut other = SqliteStore::open(&path).unwrap();
        other.upsert_nodes(&[fts_node("b", "g.rs")]).unwrap();
        let conn = Connection::open(&path).unwrap();
        let nonce = mark_fts_pending(&conn).unwrap();
        let seen = fts_check_snapshot(&conn).unwrap();
        assert!(seen.keyed, "fixture: the rows are keyed when checked");
        let state = fts_fingerprint(&conn).unwrap();
        other.upsert_nodes_no_fts(&[fts_node("d", "h.rs")]).unwrap();
        drop(other);
        assert_eq!(
            fts_fingerprint(&conn).unwrap(),
            state,
            "fixture: the FTS state did not move"
        );
        settle_fts(&conn, &nonce, &seen).unwrap();
        assert!(
            fts_rowid_migrated(&conn).unwrap(),
            "rebuilt before the stamp"
        );
        drop(conn);
        let store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "docd"), vec!["d".to_string()]);
    }

    /// #589 (review r1): a node committed without its FTS row outside a batch (a crash between
    /// the two writes, or the skip-FTS path cut short) deletes the stamp in its own transaction:
    /// the next open runs the full check and rebuilds it into search.
    #[test]
    fn a_node_committed_alone_deletes_the_stamp_with_it_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-alone.db");
        verified_abc(&path);
        {
            let mut store = SqliteStore::open(&path).unwrap();
            store.upsert_nodes_no_fts(&[fts_node("d", "h.rs")]).unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            fts_stamp(&conn).unwrap(),
            None,
            "the node write took the stamp"
        );
        drop(conn);
        let store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "docd"), vec!["d".to_string()]);
    }

    /// #589 (review r1): a keyed rebuild by a build between #420 and #571 drops and re-creates
    /// `nodes_fts`, which resets FTS5's write counter. A pre-#420 writer's re-index of `a` after it
    /// (a delete by symbol text and an insert on an automatic rowid, each its own autocommit)
    /// brings both FTS5 records back to the stamped bytes with `a` off its sid. The re-created
    /// table moved the schema version, so the stamp no longer holds: the read-only check refuses
    /// the store and the next writer open rebuilds it.
    #[test]
    fn a_rebuild_that_resets_the_fts_counter_ends_the_stamp_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reset.db");
        verified_abc(&path);
        let records = |c: &Connection| {
            let state = fts_fingerprint(c).unwrap().expect("both FTS5 records");
            state.rsplit_once('.').unwrap().0.to_string()
        };
        let conn = Connection::open(&path).unwrap();
        assert!(fts_stamped(&conn).unwrap(), "fixture: verified");
        let stamped = records(&conn);
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        rebuild_fts_all(&conn).unwrap();
        conn.execute_batch("COMMIT").unwrap();
        conn.execute_batch(
            "DELETE FROM nodes_fts WHERE symbol = 'a'; \
             INSERT INTO nodes_fts(symbol, name, signature, doc) VALUES('a', 'a', '', 'doca');",
        )
        .unwrap();
        assert_eq!(
            records(&conn),
            stamped,
            "fixture: FTS5's records replay the stamped bytes"
        );
        assert!(
            !fts_rowid_migrated(&conn).unwrap(),
            "fixture: `a` is off its sid"
        );
        assert!(
            fts_stamp(&conn).unwrap().is_some(),
            "fixture: the meta row is kept"
        );
        assert!(
            !fts_stamped(&conn).unwrap(),
            "a re-created table is not the one verified"
        );
        drop(conn);
        let err = SqliteStore::open_readonly_current(&path)
            .err()
            .expect("the read-only check refuses rows off their sids");
        assert!(err.to_string().contains("not all keyed"), "{err}");
        let store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
    }

    /// #589 (review r1): a batch that wrote nodes without their FTS rows and rebuilt only some of
    /// their files checks every row at its commit: rows still missing leave the store unverified,
    /// and the next open rebuilds them into search.
    #[test]
    fn a_partial_bulk_rebuild_leaves_the_store_unverified_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.db");
        verified_abc(&path);
        {
            let mut store = SqliteStore::open(&path).unwrap();
            store.begin_batch().unwrap();
            store
                .upsert_nodes_no_fts(&[fts_node("d", "h.rs"), fts_node("e", "i.rs")])
                .unwrap();
            store.rebuild_fts_for_files(&["h.rs"]).unwrap();
            store.commit_batch().unwrap();
            assert!(!fts_stamped(&store.conn).unwrap(), "e has no FTS row yet");
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_fts_keyed_by_sid(&store);
        assert_eq!(fts_hits(&store, "doce"), vec!["e".to_string()]);
        assert!(fts_stamped(&store.conn).unwrap());
    }

    /// #589: a batch on a read-only handle (#532) leaves the stamp as it was: its commit writes
    /// nothing, and the store stays verified.
    #[test]
    fn a_read_only_batch_writes_no_stamp_589() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ro-batch.db");
        verified_abc(&path);
        let before = fts_stamp(&Connection::open(&path).unwrap()).unwrap();
        assert!(
            before.is_some(),
            "fixture: verified_abc's open stamped the store"
        );
        let mut ro = SqliteStore::open_readonly(&path).unwrap();
        ro.begin_batch().unwrap();
        assert_eq!(fts_hits(&ro, "docb"), vec!["b".to_string()]);
        ro.commit_batch().unwrap();
        drop(ro);
        let conn = Connection::open(&path).unwrap();
        assert_eq!(fts_stamp(&conn).unwrap(), before);
        assert!(fts_stamped(&conn).unwrap());
    }
}
