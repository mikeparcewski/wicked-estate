//! Real-store refusal and recovery controls for explicit relative call imports (#711).
//! Fixtures begin with index_path and the actual SQLite writer before mutating one stored record.

use rusqlite::{Connection, OptionalExtension, params};
use std::path::PathBuf;
use wicked_estate_core::{
    Edge, EdgeKind, Error, GraphRead, GraphWrite, NodeKind, Provenance, SymbolId, UnresolvedRef,
};
use wicked_estate_store::SqliteStore;

const MAIN: &str = "import { pick } from './lib/target.js';\nexport function useScoped(input) { const out = pick(input); return out; }\n";

type ParkedSite = (String, String, String, String, u32, u32, u32);

fn parked_site(reference: &UnresolvedRef) -> ParkedSite {
    (
        reference.from.0.clone(),
        reference.raw_name.clone(),
        serde_json::to_string(&reference.kind).unwrap(),
        reference.location.file.clone(),
        reference.location.span.start_line,
        reference.location.span.start_byte,
        reference.location.span.end_byte,
    )
}

struct RefusalFixture {
    // Close the store before dropping the temporary directories, including on Windows.
    store: SqliteStore,
    root: tempfile::TempDir,
    _state: tempfile::TempDir,
    db: PathBuf,
    caller: SymbolId,
    recorded_json: String,
    recorded: Vec<UnresolvedRef>,
    original: UnresolvedRef,
    source: String,
}

impl RefusalFixture {
    fn new() -> Self {
        Self::with_source(MAIN)
    }

    fn with_source(source: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("index.db");
        std::fs::write(root.path().join("main.js"), source).unwrap();
        let mut store = SqliteStore::open(&db).unwrap();
        wicked_estate::index_path(&mut store, root.path()).unwrap();
        let caller = store
            .all_nodes()
            .unwrap()
            .into_iter()
            .find(|node| {
                node.kind == NodeKind::Function
                    && node.location.file == "main.js"
                    && node.name == "useScoped"
            })
            .expect("the real extractor emits the caller")
            .symbol;
        let parked: Vec<_> = store
            .unresolved_refs_for_name("pick")
            .unwrap()
            .into_iter()
            .filter(|reference| reference.kind == EdgeKind::Calls && reference.from == caller)
            .collect();
        assert_eq!(parked.len(), 1, "the initial call really parks");
        let original = parked.into_iter().next().unwrap();
        assert!(original.hints.is_empty());
        let recorded_json = store.file_call_refs("main.js").unwrap().unwrap();
        let recorded: Vec<UnresolvedRef> = serde_json::from_str(&recorded_json).unwrap();
        let matching: Vec<_> = recorded
            .iter()
            .filter(|reference| parked_site(reference) == parked_site(&original))
            .collect();
        assert_eq!(matching.len(), 1, "the actual writer records one full site");
        assert_eq!(matching[0].hints["imports"]["pick"], "./lib/target.js");
        assert!(matching[0].hints.contains_key("value_flow"));
        let fixture = Self {
            store,
            root,
            _state: state,
            db,
            caller,
            recorded_json,
            recorded,
            original,
            source: source.to_string(),
        };
        assert!(fixture.calls().is_empty());
        fixture
    }

    fn connection(&self) -> Connection {
        let connection = Connection::open(&self.db).unwrap();
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        connection
    }

    fn add_unrelated_targets(&self) {
        for (file, increment) in [("other.js", 1), ("second.js", 2)] {
            std::fs::write(
                self.root.path().join(file),
                format!("export function pick(value) {{ return value + {increment}; }}\n"),
            )
            .unwrap();
        }
    }

    fn add_targets(&self) {
        std::fs::create_dir(self.root.path().join("lib")).unwrap();
        std::fs::write(
            self.root.path().join("lib/target.js"),
            "export function pick(value) { return value; }\n",
        )
        .unwrap();
        // Two equally ranked native candidates keep the old resolver from binding;
        // read-error failures therefore cannot be attributed only to later flow reads.
        self.add_unrelated_targets();
    }

    fn calls(&self) -> Vec<Edge> {
        self.store
            .all_edges()
            .unwrap()
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Calls && edge.source == self.caller)
            .collect()
    }

    fn parked_rowid(&self) -> Option<i64> {
        let connection = self.connection();
        let (from, raw_name, kind, file, line, start_byte, end_byte) = parked_site(&self.original);
        connection
            .query_row(
                "SELECT u.rowid FROM unresolved_refs u JOIN symbols s ON s.sid=u.from_sym
                 WHERE s.sym=?1 AND u.raw_name=?2 AND u.kind=?3 AND u.file=?4
                 AND u.line=?5 AND u.start_byte=?6 AND u.end_byte=?7",
                params![from, raw_name, kind, file, line, start_byte, end_byte],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    fn assert_original_still_parked(&self, rowid: i64) {
        let remaining: Vec<_> = self
            .store
            .unresolved_refs_for_name("pick")
            .unwrap()
            .into_iter()
            .filter(|reference| reference.kind == EdgeKind::Calls && reference.from == self.caller)
            .map(|reference| parked_site(&reference))
            .collect();
        assert_eq!(remaining, vec![parked_site(&self.original)]);
        assert_eq!(self.parked_rowid(), Some(rowid), "no bound-row deletion");
        assert!(
            self.calls().is_empty(),
            "no guessed Calls edge may be committed"
        );
        assert_eq!(
            std::fs::read_to_string(self.root.path().join("main.js")).unwrap(),
            self.source
        );
    }

    fn force_rebuild_and_assert_target(&mut self) {
        self.store.clear_file_digests().unwrap();
        wicked_estate::index_path(&mut self.store, self.root.path()).unwrap();
        let calls = self.calls();
        assert_eq!(
            calls.len(),
            1,
            "force rebuild must recover, not leave the call parked forever"
        );
        let expected: Vec<_> = self
            .store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|node| {
                node.location.file == "lib/target.js"
                    && node.name == "pick"
                    && node.kind == NodeKind::Function
            })
            .collect();
        assert_eq!(expected.len(), 1);
        assert_eq!(calls[0].target, expected[0].symbol);
        let target = self.store.get_node(&calls[0].target).unwrap().unwrap();
        assert_eq!(target.location.file, "lib/target.js");
        assert_eq!(target.name, "pick");
        assert_eq!(target.kind, NodeKind::Function);
        assert_eq!(calls[0].resolved_by, "import-map-resolver");
        assert_eq!(calls[0].provenance, Provenance::ImportMap);
        assert_eq!(calls[0].confidence.get(), 0.63);
        assert_eq!(
            calls[0]
                .metadata
                .get("via")
                .and_then(|value| value.as_str()),
            Some("import-map")
        );
        let site = calls[0].location.as_ref().unwrap();
        assert_eq!(site.file, self.original.location.file);
        assert_eq!(site.span.start_line, self.original.location.span.start_line);
        assert_eq!(site.span.start_byte, self.original.location.span.start_byte);
        assert_eq!(site.span.end_byte, self.original.location.span.end_byte);
        assert!(self.parked_rowid().is_none());
        let rebuilt: Vec<UnresolvedRef> =
            serde_json::from_str(&self.store.file_call_refs("main.js").unwrap().unwrap()).unwrap();
        let matching: Vec<_> = rebuilt
            .iter()
            .filter(|reference| parked_site(reference) == parked_site(&self.original))
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "real extraction reconstructs one valid recorded site"
        );
        assert_eq!(matching[0].hints["imports"]["pick"], "./lib/target.js");
        assert_eq!(
            std::fs::read_to_string(self.root.path().join("main.js")).unwrap(),
            self.source
        );
    }
}

#[test]
fn ambiguous_recorded_import_site_stays_parked_until_force_rebuild_711() {
    let mut fixture = RefusalFixture::new();
    let rowid = fixture.parked_rowid().unwrap();
    let original_digest = fixture.store.file_digest("main.js").unwrap();
    let mut duplicated = fixture.recorded.clone();
    let duplicate = duplicated
        .iter()
        .find(|reference| parked_site(reference) == parked_site(&fixture.original))
        .unwrap()
        .clone();
    // Duplicate the actual writer object, preserving its exact physical site and import scope.
    // Picking either occurrence is forbidden by the bridge's unique-site requirement.
    duplicated.push(duplicate);
    fixture
        .store
        .set_file_call_refs("main.js", &serde_json::to_string(&duplicated).unwrap())
        .unwrap();
    fixture.add_targets();
    wicked_estate::index_path(&mut fixture.store, fixture.root.path()).unwrap();
    fixture.assert_original_still_parked(rowid);
    assert_eq!(
        fixture.store.file_digest("main.js").unwrap(),
        original_digest
    );
    let observed: Vec<UnresolvedRef> =
        serde_json::from_str(&fixture.store.file_call_refs("main.js").unwrap().unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(observed).unwrap(),
        serde_json::to_value(duplicated).unwrap(),
        "backfill did not hide ambiguity by re-extracting or rewriting the stored record"
    );
    fixture.force_rebuild_and_assert_target();
}

#[test]
fn recorded_import_context_storage_error_propagates_without_guessing_a_call_711() {
    let mut fixture = RefusalFixture::new();
    let rowid = fixture.parked_rowid().unwrap();
    {
        let connection = fixture.connection();
        assert_eq!(
            connection
                .execute(
                    "UPDATE file_call_refs SET refs=CAST(refs AS BLOB) WHERE path=?1",
                    ["main.js"],
                )
                .unwrap(),
            1
        );
        let (storage_class, bytes): (String, Vec<u8>) = connection
            .query_row(
                "SELECT typeof(refs), refs FROM file_call_refs WHERE path=?1",
                ["main.js"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(storage_class, "blob");
        assert_eq!(
            bytes.as_slice(),
            fixture.recorded_json.as_bytes(),
            "only the actual row's storage class changed; no fabricated reference payload"
        );
    }
    let read_error = fixture.store.file_call_refs("main.js").unwrap_err();
    assert!(
        matches!(&read_error, Error::Storage(_)),
        "expected the real typed SQLite read failure: {read_error}"
    );
    let message = read_error.to_string();
    fixture.add_targets();
    let error = wicked_estate::index_path(&mut fixture.store, fixture.root.path())
        .expect_err("a storage read failure cannot fall through to guessed name resolution");
    assert_eq!(
        error.to_string(),
        message,
        "the actual storage error propagates"
    );
    fixture.assert_original_still_parked(rowid);
    // The read-error abort may leave already committed target extraction; the contract under
    // test is no guessed caller edge or bound-row deletion, not an all-index transaction.
    fixture.force_rebuild_and_assert_target();
}

#[test]
fn stored_source_read_error_propagates_before_a_parked_import_can_be_guessed_711() {
    let mut fixture = RefusalFixture::new();
    let rowid = fixture.parked_rowid().unwrap();
    // A readable record with the real matching site removed forces source recovery.
    let subset: Vec<_> = fixture
        .recorded
        .iter()
        .filter(|r| parked_site(r) != parked_site(&fixture.original))
        .cloned()
        .collect();
    fixture
        .store
        .set_file_call_refs("main.js", &serde_json::to_string(&subset).unwrap())
        .unwrap();
    let original_blob: Vec<u8> = {
        let connection = fixture.connection();
        let blob = connection
            .query_row(
                "SELECT c.blob FROM content c JOIN files f ON f.git_sha=c.git_sha WHERE f.path=?1",
                ["main.js"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(connection.execute(
            "UPDATE content SET blob=CAST(blob AS TEXT) WHERE git_sha=(SELECT git_sha FROM files WHERE path=?1)",
            ["main.js"],
        ).unwrap(), 1);
        blob
    };
    // The real content-addressed zstd BLOB has the wrong storage class; no invented graph data.
    let read_error = fixture.store.file_content("main.js").unwrap_err();
    assert!(matches!(&read_error, Error::Storage(_)));
    fixture.add_targets();
    let error = wicked_estate::index_path(&mut fixture.store, fixture.root.path())
        .expect_err("source storage errors must propagate from import-context recovery");
    assert_eq!(error.to_string(), read_error.to_string());
    fixture.assert_original_still_parked(rowid);
    {
        let connection = fixture.connection();
        assert_eq!(connection.execute(
            "UPDATE content SET blob=?1 WHERE git_sha=(SELECT git_sha FROM files WHERE path=?2)",
            params![original_blob, "main.js"],
        ).unwrap(), 1);
    }
    assert_eq!(
        fixture.store.file_content("main.js").unwrap().as_deref(),
        Some(MAIN)
    );
    fixture.force_rebuild_and_assert_target();
}

#[test]
fn a_nonempty_recorded_subset_missing_this_site_recovers_its_explicit_import_scope_711() {
    let source = format!(
        "{MAIN}export function otherCall(input) {{ const value = different(input); return value; }}\n"
    );
    let mut fixture = RefusalFixture::with_source(&source);
    let rowid = fixture.parked_rowid().unwrap();
    let digest = fixture.store.file_digest("main.js").unwrap();
    let subset: Vec<_> = fixture
        .recorded
        .iter()
        .filter(|r| parked_site(r) != parked_site(&fixture.original))
        .cloned()
        .collect();
    assert!(
        !subset.is_empty(),
        "another real value-flow call remains recorded"
    );
    assert!(subset.iter().all(|r| r.raw_name == "different"));
    fixture
        .store
        .set_file_call_refs("main.js", &serde_json::to_string(&subset).unwrap())
        .unwrap();
    // One unrelated definition is enough to expose accidental name-only fallback.
    std::fs::write(
        fixture.root.path().join("other.js"),
        "export function pick(value) { return value; }\n",
    )
    .unwrap();
    wicked_estate::index_path(&mut fixture.store, fixture.root.path()).unwrap();
    fixture.assert_original_still_parked(rowid);
    assert_eq!(fixture.store.file_digest("main.js").unwrap(), digest);
    let observed: Vec<UnresolvedRef> =
        serde_json::from_str(&fixture.store.file_call_refs("main.js").unwrap().unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(observed).unwrap(),
        serde_json::to_value(subset).unwrap()
    );
    fixture.add_targets();
    fixture.force_rebuild_and_assert_target();
}

#[test]
fn mismatched_recorded_file_name_or_span_does_not_supply_the_parked_calls_scope_711() {
    for mismatch in ["file", "name", "span"] {
        let mut fixture = RefusalFixture::new();
        let rowid = fixture.parked_rowid().unwrap();
        let mut records = fixture.recorded.clone();
        let reference = records
            .iter_mut()
            .find(|r| parked_site(r) == parked_site(&fixture.original))
            .unwrap();
        // Transform an actual writer record into a different site with a tempting wrong scope.
        reference.hints.get_mut("imports").unwrap()["pick"] = serde_json::json!("./other.js");
        match mismatch {
            "file" => reference.location.file = "elsewhere.js".into(),
            "name" => reference.raw_name = "notPick".into(),
            "span" => reference.location.span.start_byte += 1,
            _ => unreachable!(),
        }
        fixture
            .store
            .set_file_call_refs("main.js", &serde_json::to_string(&records).unwrap())
            .unwrap();
        std::fs::write(
            fixture.root.path().join("other.js"),
            "export function pick(value) { return value; }\n",
        )
        .unwrap();
        wicked_estate::index_path(&mut fixture.store, fixture.root.path()).unwrap();
        fixture.assert_original_still_parked(rowid);
        let observed: Vec<UnresolvedRef> =
            serde_json::from_str(&fixture.store.file_call_refs("main.js").unwrap().unwrap())
                .unwrap();
        assert_eq!(
            serde_json::to_value(observed).unwrap(),
            serde_json::to_value(records).unwrap()
        );
        fixture.add_targets();
        fixture.force_rebuild_and_assert_target();
    }
}

#[test]
fn conflicting_recorded_import_scopes_keep_the_exact_row_until_a_real_rebuild_711() {
    let mut fixture = RefusalFixture::new();
    let rowid = fixture.parked_rowid().unwrap();
    let mut records = fixture.recorded.clone();
    let mut conflict = records
        .iter()
        .find(|r| parked_site(r) == parked_site(&fixture.original))
        .unwrap()
        .clone();
    conflict.hints.get_mut("imports").unwrap()["pick"] = serde_json::json!("./other.js");
    records.push(conflict);
    fixture
        .store
        .set_file_call_refs("main.js", &serde_json::to_string(&records).unwrap())
        .unwrap();
    fixture.add_targets();
    wicked_estate::index_path(&mut fixture.store, fixture.root.path()).unwrap();
    fixture.assert_original_still_parked(rowid);
    let observed: Vec<UnresolvedRef> =
        serde_json::from_str(&fixture.store.file_call_refs("main.js").unwrap().unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(observed).unwrap(),
        serde_json::to_value(records).unwrap()
    );
    fixture.force_rebuild_and_assert_target();
}

#[test]
fn recognized_recorded_scope_without_stored_source_keeps_the_exact_parked_row_711() {
    let mut fixture = RefusalFixture::new();
    let rowid = fixture.parked_rowid().unwrap();
    {
        let connection = fixture.connection();
        assert_eq!(
            connection
                .execute(
                    "DELETE FROM content WHERE git_sha=(SELECT git_sha FROM files WHERE path=?1)",
                    ["main.js"],
                )
                .unwrap(),
            1
        );
    }
    assert!(fixture.store.file_content("main.js").unwrap().is_none());
    assert_eq!(
        fixture.store.file_call_refs("main.js").unwrap().as_deref(),
        Some(fixture.recorded_json.as_str())
    );
    fixture.add_targets();
    wicked_estate::index_path(&mut fixture.store, fixture.root.path()).unwrap();
    fixture.assert_original_still_parked(rowid);
    fixture.force_rebuild_and_assert_target();
}

#[test]
fn recognized_recorded_scope_conflicting_with_current_stored_source_stays_parked_711() {
    let mut fixture = RefusalFixture::new();
    let rowid = fixture.parked_rowid().unwrap();
    let contradictory = MAIN.replace("./lib/target.js", "./alt/target.js");
    assert_eq!(
        contradictory.len(),
        MAIN.len(),
        "the physical call site does not move"
    );
    fixture
        .store
        .set_file_content("main.js", &contradictory)
        .unwrap();
    assert_eq!(
        fixture.store.file_call_refs("main.js").unwrap().as_deref(),
        Some(fixture.recorded_json.as_str())
    );
    fixture.add_targets();
    wicked_estate::index_path(&mut fixture.store, fixture.root.path()).unwrap();
    fixture.assert_original_still_parked(rowid);
    fixture.force_rebuild_and_assert_target();
}
