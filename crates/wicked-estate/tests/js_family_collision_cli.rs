// SPDX-License-Identifier: MIT
//! #707: same-stem JavaScript files must retain their own definitions and value slots.
//! The real CLI writes the graph. Readback pins literal identities, file ownership
//! and edges, including the per-symbol case that a filename-only winner gets wrong.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use wicked_estate_core::{
    Annotation, EdgeKind, GraphRead, GraphWrite, NodeKind, SymbolId, edge_tags,
};
use wicked_estate_store::SqliteStore;

struct Fixture {
    scratch: tempfile::TempDir,
    input: PathBuf,
    home: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let input = scratch.path().join("input");
        let home = scratch.path().join("home");
        fs::create_dir(&input).unwrap();
        for name in [
            "tmp",
            "config",
            "cache",
            "appdata",
            "localappdata",
            "wicked",
        ] {
            fs::create_dir_all(home.join(name)).unwrap();
        }
        for (name, text) in files {
            let path = input.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let db = scratch.path().join("graph.db");
        Self {
            scratch,
            input,
            home,
            db,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wicked-estate"));
        command.env_clear();
        for (key, value) in std::env::vars_os() {
            if matches!(
                key.to_string_lossy().to_ascii_uppercase().as_str(),
                "SYSTEMROOT" | "WINDIR" | "COMSPEC" | "PATHEXT" | "SYSTEMDRIVE"
            ) {
                command.env(key, value);
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            command.env(
                "PATH",
                std::env::join_paths(std::env::split_paths(&path).filter(|p| p.is_absolute()))
                    .expect("absolute PATH"),
            );
        }
        let output = command
            .current_dir(&self.input)
            .args(args)
            .arg("--db")
            .arg(&self.db)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("APPDATA", self.home.join("appdata"))
            .env("LOCALAPPDATA", self.home.join("localappdata"))
            .env("TMPDIR", self.home.join("tmp"))
            .env("TMP", self.home.join("tmp"))
            .env("TEMP", self.home.join("tmp"))
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("WICKED_HOME", self.home.join("wicked"))
            .env("GIT_CEILING_DIRECTORIES", self.scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NoDefaultCurrentDirectoryInExePath", "1")
            .env(
                "WICKED_ESTATE_EMIT_PROGRAM",
                self.scratch.path().join("missing-bus-emitter"),
            )
            .env(
                "WICKED_ESTATE_EMIT_DEADLETTER",
                self.scratch.path().join("emit.ndjson"),
            )
            .output()
            .expect("spawn wicked-estate");
        assert!(
            output.status.success(),
            "{args:?}: status={}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn index(&self) {
        self.run(&["index", "."]);
    }

    fn functions(&self) -> BTreeMap<(String, String), String> {
        let output = self.run(&["nodes", "--json"]);
        let rows: Vec<Value> = serde_json::from_slice(&output.stdout).expect("nodes JSON array");
        let mut functions = BTreeMap::new();
        for row in rows.iter().filter(|row| row["kind"] == "Function") {
            let key = (
                row["file"].as_str().unwrap().to_string(),
                row["name"].as_str().unwrap().to_string(),
            );
            assert!(
                functions
                    .insert(key.clone(), row["symbol_id"].as_str().unwrap().to_string())
                    .is_none(),
                "unexpected duplicate definition for {key:?}: {rows:?}"
            );
        }
        functions
    }

    fn assert_functions(&self, expected: &[(&str, &str, &str)]) {
        let expected: BTreeMap<_, _> = expected
            .iter()
            .map(|&(file, name, id)| ((file.to_string(), name.to_string()), id.to_string()))
            .collect();
        assert_eq!(self.functions(), expected);
    }

    fn store(&self) -> SqliteStore {
        SqliteStore::open_readonly(self.db.to_str().unwrap()).expect("CLI-created graph")
    }
}

#[test]
fn four_same_stem_javascript_files_keep_definitions_and_owned_slots_707() {
    let fixture = Fixture::new(&[
        (
            "src/limits.cjs",
            "export function approvalLimit(cjsAmount) { return cjsAmount; }\n",
        ),
        (
            "src/limits.js",
            "export function approvalLimit(jsAmount) { return jsAmount; }\n",
        ),
        (
            "src/limits.jsx",
            "export function approvalLimit(jsxAmount) { return jsxAmount; }\n",
        ),
        (
            "src/limits.mjs",
            "export function approvalLimit(mjsAmount) { return mjsAmount; }\n",
        ),
    ]);
    fixture.index();
    let functions = fixture.functions();
    assert_eq!(
        functions.len(),
        4,
        "all four source definitions must remain visible, not one shared projection: {functions:?}"
    );
    let expected = [
        (
            "src/limits.cjs",
            "ts-javascript . . . src/limits/approvalLimit().",
            "cjsAmount",
        ),
        (
            "src/limits.js",
            "ts-javascript-collision-v1 . . . src/limits.js/approvalLimit().",
            "jsAmount",
        ),
        (
            "src/limits.jsx",
            "ts-javascript-collision-v1 . . . src/limits.jsx/approvalLimit().",
            "jsxAmount",
        ),
        (
            "src/limits.mjs",
            "ts-javascript-collision-v1 . . . src/limits.mjs/approvalLimit().",
            "mjsAmount",
        ),
    ];
    let store = fixture.store();
    let nodes = store.all_nodes().unwrap();
    let edges = store.all_edges().unwrap();
    for (file, id, parameter) in expected {
        assert_eq!(
            functions[&(file.to_string(), "approvalLimit".to_string())],
            id
        );
        let definition = store.get_node(&SymbolId::from(id)).unwrap().unwrap();
        assert_eq!(definition.location.file, file);
        assert!(definition.signature.as_deref().unwrap().contains(parameter));
        let file_node = nodes
            .iter()
            .find(|n| n.kind == NodeKind::File && n.location.file == file)
            .unwrap();
        assert_eq!(file_node.symbol.as_str(), format!("file . {file}:"));
        assert!(edges.iter().any(|edge| edge.kind == EdgeKind::Contains
            && edge.source == file_node.symbol
            && edge.target.as_str() == id));
        let parameter_id = format!("value synthetic {id}:param:{parameter}:");
        let return_id = format!("value synthetic {id}:return:value:");
        for slot in [&parameter_id, &return_id] {
            let node = store
                .get_node(&SymbolId::from(slot.as_str()))
                .unwrap()
                .expect("owner's value slot");
            assert_eq!(
                node.location.file, file,
                "slot {slot} must stay in its source file"
            );
        }
        assert!(
            edges
                .iter()
                .any(|edge| edge.kind == edge_tags::other(edge_tags::FLOWS_TO)
                    && edge.source.as_str() == return_id
                    && edge.target.as_str() == parameter_id),
            "{return_id} must depend on its own {parameter_id}, not another file's slot"
        );
    }
    drop(store);
    fixture.index();
    assert_eq!(
        fixture.functions(),
        functions,
        "unchanged rerun preserves every identity"
    );
}

#[test]
fn same_stem_representatives_are_chosen_per_symbol_not_per_filename_707() {
    let fixture = Fixture::new(&[
        (
            "src/limits.cjs",
            "export function A() { return 1; }\nexport function C() { return 3; }\n",
        ),
        (
            "src/limits.js",
            "export function B() { return 2; }\nexport function C() { return 4; }\n",
        ),
        ("src/limits.mjs", "export function B() { return 5; }\n"),
    ]);
    fixture.index();
    fixture.assert_functions(&[
        ("src/limits.cjs", "A", "ts-javascript . . . src/limits/A()."),
        ("src/limits.cjs", "C", "ts-javascript . . . src/limits/C()."),
        ("src/limits.js", "B", "ts-javascript . . . src/limits/B()."),
        (
            "src/limits.js",
            "C",
            "ts-javascript-collision-v1 . . . src/limits.js/C().",
        ),
        (
            "src/limits.mjs",
            "B",
            "ts-javascript-collision-v1 . . . src/limits.mjs/B().",
        ),
    ]);
}

#[test]
fn distinct_symbols_directories_singletons_and_typescript_keep_literal_ids_707() {
    let fixture = Fixture::new(&[
        ("src/limits.cjs", "export function A() {}\n"),
        ("src/limits.js", "export function B() {}\n"),
        ("src/limits.mjs", "export function C() {}\n"),
        ("other/limits.js", "export function B() {}\n"),
        ("src/limits.js.cjs", "export function B() {}\n"),
        ("src/limits.ts", "export function B(): void {}\n"),
    ]);
    fixture.index();
    fixture.assert_functions(&[
        ("src/limits.cjs", "A", "ts-javascript . . . src/limits/A()."),
        ("src/limits.js", "B", "ts-javascript . . . src/limits/B()."),
        ("src/limits.mjs", "C", "ts-javascript . . . src/limits/C()."),
        (
            "other/limits.js",
            "B",
            "ts-javascript . . . other/limits/B().",
        ),
        (
            "src/limits.js.cjs",
            "B",
            "ts-javascript . . . src/limits.js/B().",
        ),
        ("src/limits.ts", "B", "ts-typescript . . . src/limits/B()."),
    ]);
}

#[test]
fn edits_and_deletions_reconsider_unchanged_siblings_707() {
    let fixture = Fixture::new(&[
        ("src/limits.cjs", "function A() { return 1; }\n"),
        ("src/limits.js", "function A() { return 2; }\n"),
    ]);
    fixture.index();
    let both = [
        ("src/limits.cjs", "A", "ts-javascript . . . src/limits/A()."),
        (
            "src/limits.js",
            "A",
            "ts-javascript-collision-v1 . . . src/limits.js/A().",
        ),
    ];
    fixture.assert_functions(&both);
    fs::remove_file(fixture.input.join("src/limits.js")).unwrap();
    fixture.index();
    fixture.assert_functions(&both[..1]);
    fs::write(
        fixture.input.join("src/limits.js"),
        "function A() { return 2; }\n",
    )
    .unwrap();
    fixture.index();
    fixture.assert_functions(&both);

    fs::write(
        fixture.input.join("src/limits.js"),
        "function B() { return 3; }\n",
    )
    .unwrap();
    fixture.index();
    fixture.assert_functions(&[
        ("src/limits.cjs", "A", "ts-javascript . . . src/limits/A()."),
        ("src/limits.js", "B", "ts-javascript . . . src/limits/B()."),
    ]);
    // js is unchanged: changing cjs must still remap js's now-colliding B.
    fs::write(
        fixture.input.join("src/limits.cjs"),
        "function B() { return 4; }\n",
    )
    .unwrap();
    fixture.index();
    fixture.assert_functions(&[
        ("src/limits.cjs", "B", "ts-javascript . . . src/limits/B()."),
        (
            "src/limits.js",
            "B",
            "ts-javascript-collision-v1 . . . src/limits.js/B().",
        ),
    ]);
    fs::remove_file(fixture.input.join("src/limits.cjs")).unwrap();
    fixture.index();
    fixture.assert_functions(&[("src/limits.js", "B", "ts-javascript . . . src/limits/B().")]);
    let store = fixture.store();
    assert!(
        store
            .get_node(&SymbolId::from(
                "ts-javascript-collision-v1 . . . src/limits.js/B()."
            ))
            .unwrap()
            .is_none()
    );
}

#[test]
fn deleting_representative_keeps_claims_on_the_surviving_collision_definition_707() {
    let original = "function approvalLimit(jsAmount) { return jsAmount; }\n";
    let fixture = Fixture::new(&[
        (
            "src/limits.cjs",
            "function approvalLimit(cjsAmount) { return cjsAmount; }\n",
        ),
        ("src/limits.js", original),
    ]);
    fixture.index();
    let bare = "ts-javascript . . . src/limits/approvalLimit().";
    let loser = "ts-javascript-collision-v1 . . . src/limits.js/approvalLimit().";
    fixture.assert_functions(&[
        ("src/limits.cjs", "approvalLimit", bare),
        ("src/limits.js", "approvalLimit", loser),
    ]);
    fixture.run(&[
        "semantics",
        bare,
        "--requirement",
        "REQ-BARE",
        "--description",
        "bare description",
        "--validated",
        "true",
        "--validated-by",
        "reviewer",
    ]);
    fixture.run(&[
        "semantics",
        loser,
        "--requirement",
        "REQ-COLLISION",
        "--description",
        "collision description",
        "--validated",
        "true",
        "--validated-by",
        "reviewer",
    ]);
    let typed_text = "typed content stays on the surviving definition";
    {
        let mut store = SqliteStore::open(&fixture.db).unwrap();
        store
            .annotate(
                &SymbolId::from(loser),
                Annotation::new("requirement", "survivor", typed_text),
            )
            .unwrap();
    }
    let (collision_fields, typed) = {
        let store = fixture.store();
        (
            store.node_semantics(&SymbolId::from(loser)).unwrap(),
            store.annotations(&SymbolId::from(loser)).unwrap(),
        )
    };
    let assert_survivor = |source: &str| {
        let store = fixture.store();
        let node = store
            .get_node(&SymbolId::from(loser))
            .unwrap()
            .expect("the annotated identity must still name its surviving definition");
        assert_eq!(node.location.file, "src/limits.js");
        assert_eq!(node.kind, NodeKind::Function);
        assert_eq!(
            store.node_semantics(&SymbolId::from(loser)).unwrap(),
            collision_fields
        );
        assert_eq!(store.annotations(&SymbolId::from(loser)).unwrap(), typed);
        assert_eq!(
            store.file_content("src/limits.js").unwrap().as_deref(),
            Some(source),
            "protected identity must not freeze later source edits"
        );
    };
    fs::remove_file(fixture.input.join("src/limits.cjs")).unwrap();
    let output = fixture.run(&["index", "."]);
    fixture.assert_functions(&[("src/limits.js", "approvalLimit", loser)]);
    assert_survivor(original);
    {
        let store = fixture.store();
        assert!(store.get_node(&SymbolId::from(bare)).unwrap().is_none());
        assert!(
            store
                .node_semantics(&SymbolId::from(bare))
                .unwrap()
                .is_none()
        );
        assert!(
            store.annotations(&SymbolId::from(bare)).unwrap().is_empty(),
            "survivor annotations must not move to the deleted definition's identity"
        );
    }
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("SEMANTICS-DROPPED:"), "{stderr}");
    assert!(
        stderr.contains(bare) && stderr.contains("REQ-BARE") && stderr.contains("bare description"),
        "{stderr}"
    );
    assert!(!stderr.contains("REQ-COLLISION"), "{stderr}");
    assert!(!stderr.contains("JS-ID-HANDOFF"), "{stderr}");
    assert!(!stderr.contains("JS-ID-PRESERVATION-CONFLICT"), "{stderr}");
    assert!(
        !stderr.contains(typed_text),
        "typed annotation content must not be printed"
    );

    // A healthy singleton must keep the identity after family retry metadata is gone.
    let changed = "function approvalLimit(jsAmount) { return jsAmount + 1; }\n";
    fs::write(fixture.input.join("src/limits.js"), changed).unwrap();
    let output = fixture.run(&["index", "."]);
    fixture.assert_functions(&[("src/limits.js", "approvalLimit", loser)]);
    assert_survivor(changed);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("JS-ID-HANDOFF"), "{stderr}");
    assert!(!stderr.contains("JS-ID-PRESERVATION-CONFLICT"), "{stderr}");

    fs::write(
        fixture.input.join("src/limits.cjs"),
        "function approvalLimit(cjsAmount) { return cjsAmount; }\n",
    )
    .unwrap();
    let output = fixture.run(&["index", "."]);
    fixture.assert_functions(&[
        ("src/limits.cjs", "approvalLimit", bare),
        ("src/limits.js", "approvalLimit", loser),
    ]);
    assert_survivor(changed);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("JS-ID-HANDOFF"), "{stderr}");
    assert!(!stderr.contains("JS-ID-PRESERVATION-CONFLICT"), "{stderr}");
}

#[test]
fn held_singleton_retry_keeps_the_hint_only_typed_slot_attached_and_advances_707() {
    let source = "function approvalLimit(x) { const unused = helper(x); }\n";
    let fixture = Fixture::new(&[
        (
            "limits.cjs",
            "function approvalLimit(other) { return other; }\n",
        ),
        ("limits.js", source),
        ("helper.js", "function helper(x) { return x; }\n"),
    ]);
    fixture.index();
    let old = SymbolId::from(
        "value synthetic ts-javascript-collision-v1 . . . limits.js/approvalLimit().:local:unused:",
    );
    let typed_text = "retain this hint-only annotation";
    {
        let mut store = SqliteStore::open(&fixture.db).unwrap();
        assert!(
            store.get_node(&old).unwrap().is_some(),
            "the real resolver minted this slot"
        );
        store
            .annotate(
                &old,
                Annotation::new("requirement", "hint-survivor", typed_text),
            )
            .unwrap();
    }
    let typed = fixture.store().annotations(&old).unwrap();
    fs::remove_file(fixture.input.join("limits.cjs")).unwrap();
    fs::write(
        fixture.input.join("limits.js"),
        format!("{source}//{}\n", "x".repeat(50_001)),
    )
    .unwrap();
    for _ in 0..2 {
        let output = fixture.run(&["index", "."]);
        assert!(String::from_utf8_lossy(&output.stderr).contains("JS-ID-PRESERVATION-CONFLICT"));
        assert!(fixture.store().get_node(&old).unwrap().is_some());
    }
    // The second healthy edit must work even after the successful retry cleared its hold.
    for fresh in ["firstHealthyEdit", "secondHealthyEdit"] {
        let changed = format!("{source}function {fresh}() {{ return 7; }}\n");
        fs::write(fixture.input.join("limits.js"), &changed).unwrap();
        let output = fixture.run(&["index", "."]);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stderr.contains("JS-ID-HANDOFF"), "{stderr}");
        assert!(!stderr.contains("JS-ID-PRESERVATION-CONFLICT"), "{stderr}");
        assert!(!stderr.contains(typed_text), "{stderr}");
        let store = fixture.store();
        let slot = store
            .get_node(&old)
            .unwrap()
            .expect("the typed hint-only slot remains an active node");
        assert_eq!(slot.location.file, "limits.js");
        assert_eq!(store.annotations(&old).unwrap(), typed);
        let owner = SymbolId::from("ts-javascript-collision-v1 . . . limits.js/approvalLimit().");
        let function = store
            .get_node(&owner)
            .unwrap()
            .expect("retaining an orphan slot without its owner is not preservation");
        assert_eq!(function.location.file, "limits.js");
        assert_eq!(function.kind, NodeKind::Function);
        assert!(
            store
                .get_node(&SymbolId::from(
                    "value synthetic ts-javascript . . . limits/approvalLimit().:local:unused:"
                ))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.file_content("limits.js").unwrap().as_deref(),
            Some(changed.as_str()),
            "a protected slot must not hold every later edit"
        );
        assert!(
            store
                .get_node(&SymbolId::from(format!(
                    "ts-javascript . . . limits/{fresh}()."
                )))
                .unwrap()
                .is_some(),
            "the healthy edit must contribute its new definition"
        );
    }
}

#[test]
fn a_disappeared_mjs_definition_reattaches_its_collision_claims_after_cli_reopen_707() {
    let cjs = "function A(cjsAmount) { return cjsAmount; }\n";
    let initial = "function A(mjsAmount) { const answer = helper(mjsAmount); return answer; }\n";
    let fixture = Fixture::new(&[
        ("limits.cjs", cjs),
        ("limits.mjs", initial),
        ("helper.js", "function helper(value) { return value; }\n"),
    ]);
    fixture.index();
    let bare = "ts-javascript . . . limits/A().";
    let collision = "ts-javascript-collision-v1 . . . limits.mjs/A().";
    fixture.assert_functions(&[
        ("limits.cjs", "A", bare),
        ("limits.mjs", "A", collision),
        (
            "helper.js",
            "helper",
            "ts-javascript . . . helper/helper().",
        ),
    ]);
    fixture.run(&[
        "annotate",
        "--symbol",
        collision,
        "--type",
        "requirement",
        "--key",
        "esm-owner",
        "--value",
        "this claim belongs to the mjs definition",
    ]);
    let annotations = {
        let store = fixture.store();
        let annotations = store.annotations(&SymbolId::from(collision)).unwrap();
        assert_eq!(annotations.len(), 1);
        annotations
    };

    // A branch switch can remove the definition without removing its source file.
    let absent = "function Temporary() { return 3; }\n";
    fs::write(fixture.input.join("limits.mjs"), absent).unwrap();
    fixture.index();
    {
        let store = fixture.store();
        assert!(
            store
                .get_node(&SymbolId::from(collision))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.annotations(&SymbolId::from(collision)).unwrap(),
            annotations
        );
        assert_eq!(
            store.file_content("limits.mjs").unwrap().as_deref(),
            Some(absent)
        );
    }

    let returned =
        "function A(mjsAmount) { const answer = helper(mjsAmount); return answer + 1; }\n";
    fs::write(fixture.input.join("limits.mjs"), returned).unwrap();
    // Each Fixture::run starts a new CLI process against the same on-disk database.
    let output = fixture.run(&["index", "."]);
    let actual = fixture.functions();
    assert_eq!(
        actual
            .get(&("limits.mjs".to_string(), "A".to_string()))
            .map(String::as_str),
        Some(collision),
        "the returning same-file definition must not be omitted by its own orphan claim"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("JS-ID-PRESERVATION-RECOVERY"), "{stderr}");
    assert!(!stderr.contains("JS-ID-PRESERVATION-CONFLICT"), "{stderr}");
    assert!(!stderr.contains("JS-ID-HANDOFF"), "{stderr}");
    let assert_attached = || {
        fixture.assert_functions(&[
            ("limits.cjs", "A", bare),
            ("limits.mjs", "A", collision),
            (
                "helper.js",
                "helper",
                "ts-javascript . . . helper/helper().",
            ),
        ]);
        let store = fixture.store();
        assert_eq!(
            store
                .get_node(&SymbolId::from(collision))
                .unwrap()
                .unwrap()
                .location
                .file,
            "limits.mjs"
        );
        assert_eq!(
            store.annotations(&SymbolId::from(collision)).unwrap(),
            annotations
        );
        assert_eq!(
            store
                .get_node(&SymbolId::from(bare))
                .unwrap()
                .unwrap()
                .location
                .file,
            "limits.cjs"
        );
        assert!(store.annotations(&SymbolId::from(bare)).unwrap().is_empty());
        assert_eq!(
            store.file_content("limits.mjs").unwrap().as_deref(),
            Some(returned)
        );
        let refs = store.file_call_refs("limits.mjs").unwrap().unwrap();
        assert!(
            refs.contains(collision),
            "the persisted caller must use its collision owner: {refs}"
        );
        assert!(
            !refs.contains(bare),
            "the persisted caller must not inherit cjs's identity: {refs}"
        );
    };
    assert_attached();
    let previous_refs = fixture.store().file_call_refs("limits.mjs").unwrap();

    // Replaying persisted caller facts after a callee edit must keep the reattached identity.
    let helper = "function helper(value) { return 0; }\n";
    fs::write(fixture.input.join("helper.js"), helper).unwrap();
    let output = fixture.run(&["index", "."]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("JS-ID-PRESERVATION-RECOVERY"), "{stderr}");
    assert_attached();
    {
        let store = fixture.store();
        assert_eq!(store.file_call_refs("limits.mjs").unwrap(), previous_refs);
        assert_eq!(
            store.file_content("helper.js").unwrap().as_deref(),
            Some(helper)
        );
    }
    let output = fixture.run(&["index", ".", "--force"]);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("JS-ID-PRESERVATION-RECOVERY"));
    assert_attached();
}

#[test]
fn two_orphan_id_claims_reattach_only_to_the_same_file_collision_definition_707() {
    let fixture = Fixture::new(&[
        (
            "limits.cjs",
            "function A(cjsAmount) { return cjsAmount; }\n",
        ),
        ("limits.js", "function A(jsAmount) { return jsAmount; }\n"),
        ("other.js", "function helper(x) { return x; }\n"),
    ]);
    fixture.index();
    let bare = "ts-javascript . . . limits/A().";
    let collision = "ts-javascript-collision-v1 . . . limits.js/A().";
    fixture.assert_functions(&[
        ("limits.cjs", "A", bare),
        ("limits.js", "A", collision),
        ("other.js", "helper", "ts-javascript . . . other/helper()."),
    ]);
    for (id, key, value) in [
        (bare, "orphan-cjs", "the prior cjs definition claim"),
        (collision, "orphan-js", "the prior js definition claim"),
    ] {
        fixture.run(&[
            "annotate",
            "--symbol",
            id,
            "--type",
            "requirement",
            "--key",
            key,
            "--value",
            value,
        ]);
    }
    let saved: Vec<_> = {
        let store = fixture.store();
        [bare, collision]
            .iter()
            .map(|id| {
                let annotations = store.annotations(&SymbolId::from(*id)).unwrap();
                assert_eq!(annotations.len(), 1);
                annotations
            })
            .collect()
    };
    fs::remove_file(fixture.input.join("limits.cjs")).unwrap();
    fs::remove_file(fixture.input.join("limits.js")).unwrap();
    fixture.index();
    {
        let store = fixture.store();
        for (position, id) in [bare, collision].iter().enumerate() {
            assert!(store.get_node(&SymbolId::from(*id)).unwrap().is_none());
            assert_eq!(
                store.annotations(&SymbolId::from(*id)).unwrap(),
                saved[position]
            );
        }
        assert!(store.file_content("limits.cjs").unwrap().is_none());
        assert!(store.file_content("limits.js").unwrap().is_none());
    }
    let bare_owned_prefixes: Vec<_> = [
        "value synthetic ",
        "route-param synthetic ",
        "angular-input synthetic ",
    ]
    .iter()
    .map(|prefix| format!("{prefix}{bare}:"))
    .collect();
    let belongs_to_bare = |id: &str| {
        id == bare
            || bare_owned_prefixes
                .iter()
                .any(|prefix| id.starts_with(prefix))
    };
    let cjs = "function B(other) { return other; }\n";
    fs::write(fixture.input.join("limits.cjs"), cjs).unwrap();
    for fresh in ["FreshFirst", "FreshSecond"] {
        let js = format!(
            "function A(jsAmount) {{ const hidden = helper(jsAmount); return hidden; }}\n\
             function {fresh}() {{ return 2; }}\n"
        );
        fs::write(fixture.input.join("limits.js"), &js).unwrap();
        let output = fixture.run(&["index", "."]);
        let actual = fixture.functions();
        assert_eq!(
            actual
                .get(&("limits.js".to_string(), "A".to_string()))
                .map(String::as_str),
            Some(collision),
            "the orphan-js claim may reattach to its own file collision identity"
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stderr.contains("JS-ID-PRESERVATION-RECOVERY"), "{stderr}");
        assert!(!stderr.contains("JS-ID-PRESERVATION-CONFLICT"), "{stderr}");
        assert!(!stderr.contains("JS-ID-HANDOFF"), "{stderr}");
        assert!(
            !stderr.contains("the prior cjs definition claim"),
            "{stderr}"
        );
        assert!(
            !stderr.contains("the prior js definition claim"),
            "{stderr}"
        );
        let fresh_id = format!("ts-javascript . . . limits/{fresh}().");
        fixture.assert_functions(&[
            ("limits.cjs", "B", "ts-javascript . . . limits/B()."),
            ("limits.js", "A", collision),
            ("limits.js", fresh, fresh_id.as_str()),
            ("other.js", "helper", "ts-javascript . . . other/helper()."),
        ]);
        let store = fixture.store();
        assert_eq!(
            store.file_content("limits.js").unwrap().as_deref(),
            Some(js.as_str())
        );
        assert_eq!(
            store.file_content("limits.cjs").unwrap().as_deref(),
            Some(cjs)
        );
        assert_eq!(
            store
                .get_node(&SymbolId::from(collision))
                .unwrap()
                .unwrap()
                .location
                .file,
            "limits.js"
        );
        assert!(store.get_node(&SymbolId::from(bare)).unwrap().is_none());
        assert_eq!(
            store.annotations(&SymbolId::from(collision)).unwrap(),
            saved[1]
        );
        assert_eq!(store.annotations(&SymbolId::from(bare)).unwrap(), saved[0]);
        for suffix in ["param:jsAmount:", "local:hidden:", "return:value:"] {
            let slot = SymbolId::from(format!("value synthetic {collision}:{suffix}"));
            assert_eq!(
                store.get_node(&slot).unwrap().unwrap().location.file,
                "limits.js"
            );
        }
        assert!(
            store
                .all_nodes()
                .unwrap()
                .iter()
                .all(|node| !belongs_to_bare(node.symbol.as_str()))
        );
        assert!(store.all_edges().unwrap().iter().all(|edge| {
            !belongs_to_bare(edge.source.as_str()) && !belongs_to_bare(edge.target.as_str())
        }));
        let calls = store.file_call_refs("limits.js").unwrap().unwrap();
        assert!(
            calls.contains(collision) && !calls.contains(bare),
            "{calls}"
        );
        for node in store
            .all_nodes()
            .unwrap()
            .into_iter()
            .filter(|node| node.symbol.as_str() != collision)
        {
            assert!(
                store.annotations(&node.symbol).unwrap().is_empty(),
                "no cross-file claim transfer"
            );
        }
    }
    let output = fixture.run(&["index", ".", "--force"]);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("JS-ID-PRESERVATION-RECOVERY"));
    let store = fixture.store();
    assert_eq!(
        store.annotations(&SymbolId::from(collision)).unwrap(),
        saved[1]
    );
    assert_eq!(
        store
            .get_node(&SymbolId::from(collision))
            .unwrap()
            .unwrap()
            .location
            .file,
        "limits.js"
    );
    assert_eq!(store.annotations(&SymbolId::from(bare)).unwrap(), saved[0]);
    assert!(store.get_node(&SymbolId::from(bare)).unwrap().is_none());
}
