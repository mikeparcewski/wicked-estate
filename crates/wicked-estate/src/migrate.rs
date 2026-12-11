//! `wicked-estate migrate <memory|knowledge|xedge> --from <local store> --to-env` (D1/D2): copy one
//! of a user's local stores into the team Postgres with zero loss.
//!
//! - The target is the team store `WICKED_STORE_URL` names: a `postgres://` URL with `?schema=`,
//!   opened as any writable team store is (its schema brought up by `bring_up`). It is shown by
//!   its scheme and schema only, never the URL. The command is dispatched before the store
//!   resolves, so neither `--db` nor `WICKED_ESTATE_DB` applies.
//! - The source is opened read-only and never written. A store holding code-graph rows is refused
//!   (code graphs are re-indexed), and so is one holding text written before secret redaction.
//! - memory and knowledge: every node (all kinds, the `ksource` manifests and the `kapply`
//!   approval journals included), edge, embedding and symbol epoch, and the epoch of every id the
//!   source deleted, read in one source snapshot and written in ONE transaction that holds the
//!   store's writer lock (`begin_serialized_write`). xedge: every plain and typed row, inserted in
//!   one transaction that fails if any of them appeared since the plan. memory's `.memext` index
//!   is not copied: a store many hosts share keeps none.
//! - Conflict rule: an id the target already holds with identical content is skipped and counted.
//!   An id with different content (a node's symbol epoch included), or a node id the target held
//!   before and deleted, is a conflict: the run writes nothing and lists the ids, never content,
//!   unless `--on-conflict skip`, which keeps the target's version of each and copies none of a
//!   skipped node's edges or embedding. So a re-run copies nothing, and merging several
//!   engineers' stores is one run per store into the same target.
//! - It reads the target back and compares each section's per-kind counts and a sha256 of the
//!   source's rows with the target's same rows: memory and knowledge inside the transaction,
//!   before the commit (a mismatch rolls back), xedge after it. A mismatch exits 3.
//! - `--dry-run` reports the same counts and conflicts and writes nothing: the target opens
//!   read-only, and an absent schema (or one with no tables yet) counts as empty.
//!
//! Exit codes: 0 copied and verified (or nothing to copy), 2 conflicts (nothing written), 3 the
//! read-back does not match. A refusal is an error (1).

use crate::cli_flags;

/// The usage lines, shared by `migrate --help` and the full usage text.
pub fn print_usage() {
    println!(
        "  wicked-estate migrate <memory|knowledge|xedge> --from <local store file> --to-env [--dry-run] [--on-conflict fail|skip] [--json]"
    );
    println!(
        "    copy one local store into the team Postgres WICKED_STORE_URL names (postgres://…?schema=<name>); the source is only read"
    );
    println!(
        "    an id already there with the same content is skipped; different content fails the run, writing nothing (--on-conflict skip keeps the target's)"
    );
    println!(
        "    exit 0 copied and verified, 2 conflicts (nothing written), 3 read-back mismatch; migrate memory before knowledge (docs/team-runtime.md)"
    );
}

/// A command-line parse error, unless it would echo a URL (`--to-env "$WICKED_STORE_URL"` puts
/// one there, password and all): then a fixed message instead.
pub fn parse_error(msg: String) -> anyhow::Error {
    if msg.contains("://") {
        anyhow::anyhow!(
            "migrate: the arguments do not parse, and the error would show a URL, so it is not \
             printed. The target comes only from WICKED_STORE_URL; --to-env takes no value. See \
             `wicked-estate migrate --help`"
        )
    } else {
        anyhow::anyhow!(msg)
    }
}

/// The target is the team store `WICKED_STORE_URL` names, and only `--to-env` says so: a URL
/// exported for another tool is never written to by accident.
fn require_to_env(args: &cli_flags::Args) -> anyhow::Result<()> {
    if !args.switch("to-env") {
        anyhow::bail!(
            "migrate writes into the team store WICKED_STORE_URL names; pass --to-env to say so"
        );
    }
    Ok(())
}

#[cfg(not(feature = "postgres"))]
pub fn run(args: &cli_flags::Args) -> anyhow::Result<i32> {
    require_to_env(args)?;
    anyhow::bail!(
        "migrate writes to a team Postgres: it needs a wicked-estate built with the postgres \
         feature (the release binaries are)"
    )
}

#[cfg(feature = "postgres")]
pub fn run(args: &cli_flags::Args) -> anyhow::Result<i32> {
    require_to_env(args)?;
    imp::run(args)
}

#[cfg(feature = "postgres")]
mod imp {
    use std::collections::{BTreeMap, BTreeSet};

    use anyhow::{Context, Result, anyhow, bail};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    use wicked_estate_core::redact::{TEXT_REDACTION_EPOCH, TEXT_REDACTION_EPOCH_KEY};
    use wicked_estate_core::{Edge, GraphRead, GraphStats, GraphWrite, Node, SymbolId};
    use wicked_estate_overlay::{PgXedgeStore, TypedXEdge, XEdge, XedgeRead, XedgeReader};
    use wicked_estate_store::postgres::schema_has_tables;
    use wicked_estate_store::{
        GraphStoreMutExt, PgSchema, PostgresStore, SqliteStore, display_spec, scrub_spec,
        split_pg_spec,
    };

    use crate::cli_flags;

    /// The node kinds only the memory engine writes (`wicked-estate-memory-core`:
    /// `MEMORY_NODE_KIND`, `RETIRED_MEMORY_NODE_KIND`, `PROPOSAL_NODE_KIND`).
    const MEMORY_KINDS: &[&str] = &["memory", "memory_retired", "proposal"];
    /// The node kinds only the knowledge engine writes (`KClass::as_kind`, `SOURCE_MANIFEST_KIND`,
    /// `APPLY_JOURNAL_KIND`).
    const KNOWLEDGE_KINDS: &[&str] = &[
        "kdoc", "ksection", "kchunk", "kconcept", "ksource", "kapply",
    ];
    /// The store kinds a team schema name carries under the D-2 rule (`PgSchema::for_store`).
    const SCHEMA_KINDS: &[&str] = &["graph", "memory", "knowledge", "xedge"];

    /// One row to copy: the kind it is counted under, and its content in canonical form.
    struct Item {
        kind: String,
        content: String,
    }

    /// One store's rows of one section, by key.
    type Side = BTreeMap<String, Item>;

    /// What a section of the run found and did.
    #[derive(Default)]
    struct Section {
        source: usize,
        new: Vec<String>,
        identical: usize,
        conflicts: Vec<(String, &'static str)>,
        copied: usize,
        by_kind: BTreeMap<String, (usize, usize)>,
        hash: Option<(String, String)>,
    }

    impl Section {
        /// `skipped`: the run went ahead past its conflicts (`--on-conflict skip`).
        fn json(&self, skipped: bool) -> Value {
            let by_kind: BTreeMap<&str, Value> = self
                .by_kind
                .iter()
                .map(|(k, (s, t))| (k.as_str(), json!({"source": s, "target": t})))
                .collect();
            json!({
                "source": self.source,
                "to_copy": self.new.len(),
                "copied": self.copied,
                "identical": self.identical,
                "conflicts": self.conflicts.len(),
                "conflicts_skipped": if skipped { self.conflicts.len() } else { 0 },
                "by_kind": by_kind,
                "hash": self.hash.as_ref().map(|(s, t)| json!({"source": s, "target": t})),
            })
        }

        fn verified(&self) -> bool {
            self.hash.as_ref().is_some_and(|(s, t)| s == t)
                && self.by_kind.values().all(|(s, t)| s == t)
        }
    }

    /// The JSON text of `v` with every object's keys in order, so equal content is equal text
    /// whatever order a store kept the keys in.
    fn canonical(v: &Value) -> String {
        fn write(v: &Value, out: &mut String) {
            match v {
                Value::Object(m) => {
                    out.push('{');
                    let keys: BTreeSet<&String> = m.keys().collect();
                    for (i, k) in keys.into_iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push_str(&Value::String(k.clone()).to_string());
                        out.push(':');
                        write(&m[k], out);
                    }
                    out.push('}');
                }
                Value::Array(a) => {
                    out.push('[');
                    for (i, x) in a.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        write(x, out);
                    }
                    out.push(']');
                }
                other => out.push_str(&other.to_string()),
            }
        }
        let mut out = String::new();
        write(v, &mut out);
        out
    }

    /// A node or edge kind as stats names it: the name inside `Other`, else the snake_case variant.
    fn kind_label<T: serde::Serialize>(kind: &T) -> String {
        match serde_json::to_value(kind) {
            Ok(Value::String(s)) => s,
            Ok(Value::Object(m)) => m
                .values()
                .next()
                .and_then(Value::as_str)
                .map_or_else(|| canonical(&Value::Object(m.clone())), str::to_string),
            Ok(other) => other.to_string(),
            Err(_) => "unknown".into(),
        }
    }

    fn vector_hex(v: &[f32]) -> String {
        v.iter()
            .flat_map(|f| f.to_le_bytes())
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Compare the source's rows with the target's: new, identical, or a conflict.
    fn plan(src: &Side, tgt: &Side, held_before: &BTreeSet<String>) -> Section {
        let mut s = Section {
            source: src.len(),
            ..Section::default()
        };
        for (key, item) in src {
            match tgt.get(key) {
                Some(t) if t.content == item.content => s.identical += 1,
                Some(_) => s.conflicts.push((key.clone(), "different content")),
                None if held_before.contains(key) => s
                    .conflicts
                    .push((key.clone(), "id held before in the target")),
                None => s.new.push(key.clone()),
            }
        }
        s
    }

    /// Read back: for every source row the run did not skip as a conflict, the target must hold
    /// the same content. Sets the per-kind counts and both hashes.
    fn verify(s: &mut Section, src: &Side, tgt: &Side) {
        let skipped: BTreeSet<&String> = s.conflicts.iter().map(|(k, _)| k).collect();
        let (mut hs, mut ht) = (Sha256::new(), Sha256::new());
        s.by_kind.clear();
        for (key, item) in src.iter().filter(|(k, _)| !skipped.contains(k)) {
            let entry = s.by_kind.entry(item.kind.clone()).or_default();
            entry.0 += 1;
            hs.update(key.as_bytes());
            hs.update(b"\0");
            hs.update(item.content.as_bytes());
            hs.update(b"\n");
            ht.update(key.as_bytes());
            ht.update(b"\0");
            match tgt.get(key) {
                Some(t) => {
                    if t.kind == item.kind && t.content == item.content {
                        entry.1 += 1;
                    }
                    ht.update(t.content.as_bytes());
                }
                None => ht.update(b"\x01missing"),
            }
            ht.update(b"\n");
        }
        s.hash = Some((
            format!("{:x}", hs.finalize()),
            format!("{:x}", ht.finalize()),
        ));
    }

    struct Target {
        /// How the target is shown: its scheme and schema, never the URL.
        shown: String,
        url: String,
        schema: PgSchema,
        /// The whole spec, to scrub from any error text.
        spec: String,
    }

    impl Target {
        fn from_env() -> Result<Self> {
            let spec = std::env::var("WICKED_STORE_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "migrate --to-env copies into the team store WICKED_STORE_URL names \
                         (postgres://…?schema=<name>), and it is not set"
                    )
                })?;
            if !matches!(
                wicked_estate_store::StoreBackend::parse(&spec),
                wicked_estate_store::StoreBackend::Postgres { .. }
            ) {
                bail!(
                    "migrate copies into a team Postgres store; WICKED_STORE_URL is {}, not a \
                     postgres:// URL",
                    display_spec(&spec)
                );
            }
            let (url, schema) = split_pg_spec(&spec).map_err(|e| anyhow!(e.to_string()))?;
            Ok(Self {
                shown: format!("{} schema {}", display_spec(&spec), schema.name()),
                url,
                schema,
                spec,
            })
        }

        fn err(&self, e: impl std::fmt::Display) -> anyhow::Error {
            anyhow!("{}: {}", self.shown, scrub_spec(&e.to_string(), &self.spec))
        }

        /// Refuse a schema named, under the naming rule, for another store kind.
        fn check_named_for(&self, store: &str) -> Result<()> {
            let name = self.schema.name();
            for kind in SCHEMA_KINDS {
                let base = format!("estate_{kind}");
                let named = name == base || name.starts_with(&format!("{base}__"));
                if named && *kind == "graph" {
                    bail!(
                        "schema {name} is a code graph's: code graphs are re-indexed into the \
                         team store (`wicked-estate index`), never migrated"
                    );
                }
                if named && *kind != store {
                    bail!(
                        "schema {name} is named for the {kind} store, and this run copies a \
                         {store} store; point WICKED_STORE_URL at the {store} store's schema \
                         (estate_{store}, or estate_{store}__<repo>_<hash>)"
                    );
                }
            }
            Ok(())
        }
    }

    /// The source file: an existing local file, never a URL or `:memory:`.
    fn source_path(from: &str) -> Result<String> {
        if from == ":memory:" || from.contains("://") {
            bail!(
                "--from takes a local store file (memory.db, knowledge.db or xedge.db), not {}",
                display_spec(from)
            );
        }
        let meta = std::fs::metadata(from)
            .with_context(|| format!("--from {}: no such store file", display_spec(from)))?;
        if !meta.is_file() || meta.len() == 0 {
            bail!("--from {}: not a store file", display_spec(from));
        }
        Ok(from.to_string())
    }

    /// Kinds of `kinds` (by name) that belong to the other engine's domain.
    fn foreign_kinds(store: &str, kinds: &BTreeMap<String, u64>) -> Vec<String> {
        let other: &[&str] = if store == "memory" {
            KNOWLEDGE_KINDS
        } else {
            MEMORY_KINDS
        };
        kinds
            .iter()
            .filter(|(k, n)| **n > 0 && other.contains(&k.as_str()))
            .map(|(k, n)| format!("{k} ({n})"))
            .collect()
    }

    /// Nodes, edges, embeddings of a domain store, plus each node's kind (for the guards).
    struct Domain {
        nodes: Side,
        edges: Side,
        vectors: Side,
        node_kinds: BTreeMap<String, u64>,
    }

    fn node_item(node: &Node, epoch: u64) -> Result<Item> {
        let mut v = serde_json::to_value(node)?;
        // The symbol epoch is part of a node's identity across stores: cross-edges are stamped
        // with it, so a node at another epoch is different content.
        v["__symbol_epoch"] = json!(epoch);
        Ok(Item {
            kind: kind_label(&node.kind),
            content: canonical(&v),
        })
    }

    /// An edge's identity: its endpoints and its whole serialized kind (a built-in kind and an
    /// `Other` of the same name are different edges; `kind_label` would merge them).
    fn edge_key(e: &Edge) -> Result<String> {
        Ok(canonical(&json!([
            e.source.0,
            e.target.0,
            serde_json::to_value(&e.kind)?
        ])))
    }

    fn edge_item(e: &Edge) -> Result<Item> {
        Ok(Item {
            kind: kind_label(&e.kind),
            content: canonical(&serde_json::to_value(e)?),
        })
    }

    fn vector_items(vectors: &[(SymbolId, Vec<f32>)]) -> Side {
        vectors
            .iter()
            .map(|(id, v)| {
                (
                    id.0.clone(),
                    Item {
                        kind: format!("dim {}", v.len()),
                        content: vector_hex(v),
                    },
                )
            })
            .collect()
    }

    /// The source's rows, all read in one snapshot, so what is planned is what is copied even
    /// while a local server keeps writing the file.
    struct SourceRows {
        nodes: Vec<Node>,
        edges: Vec<Edge>,
        vectors: Vec<(SymbolId, Vec<f32>)>,
        gens: HashMap<String, u64>,
        deleted: Vec<(SymbolId, u64)>,
        stats: GraphStats,
        text_epoch: Option<String>,
        embedding_rows: u64,
    }

    fn read_source(src: &SqliteStore) -> Result<SourceRows> {
        src.read_snapshot(|s| -> Result<SourceRows> {
            let nodes = s.all_nodes()?;
            let mut gens = HashMap::with_capacity(nodes.len());
            for n in &nodes {
                gens.insert(n.symbol.0.clone(), s.symbol_epoch(&n.symbol)?.unwrap_or(0));
            }
            Ok(SourceRows {
                edges: s.all_edges()?,
                vectors: s.all_embeddings()?,
                deleted: s.deleted_symbol_gens()?,
                stats: s.stats()?,
                text_epoch: s.meta_get(TEXT_REDACTION_EPOCH_KEY)?,
                embedding_rows: s.embedding_rows()?,
                nodes,
                gens,
            })
        })?
    }

    fn source_domain(r: &SourceRows) -> Result<Domain> {
        let mut nodes = Side::new();
        let mut node_kinds = BTreeMap::new();
        for n in &r.nodes {
            *node_kinds.entry(kind_label(&n.kind)).or_insert(0) += 1;
            let epoch = r.gens.get(&n.symbol.0).copied().unwrap_or(0);
            nodes.insert(n.symbol.0.clone(), node_item(n, epoch)?);
        }
        let mut edges = Side::new();
        for e in &r.edges {
            edges.insert(edge_key(e)?, edge_item(e)?);
        }
        Ok(Domain {
            nodes,
            edges,
            vectors: vector_items(&r.vectors),
            node_kinds,
        })
    }

    /// A store's `symbol_gen` rows by id: `(gen, had_node)`.
    type Gens = HashMap<SymbolId, (u64, bool)>;

    /// The target's rows, and the `symbol_gen` row `(gen, had_node)` of each of `ids` that has one.
    fn read_target(t: &PostgresStore, ids: &[SymbolId]) -> Result<(Domain, Gens)> {
        let gens = t.symbol_gens(ids)?;
        let mut nodes = Side::new();
        let mut node_kinds = BTreeMap::new();
        for n in t.all_nodes()? {
            *node_kinds.entry(kind_label(&n.kind)).or_insert(0) += 1;
            let epoch = gens.get(&n.symbol).map_or(0, |g| g.0);
            nodes.insert(n.symbol.0.clone(), node_item(&n, epoch)?);
        }
        let mut edges = Side::new();
        for e in t.all_edges()? {
            edges.insert(edge_key(&e)?, edge_item(&e)?);
        }
        Ok((
            Domain {
                nodes,
                edges,
                vectors: vector_items(&t.all_embeddings()?),
                node_kinds,
            },
            gens,
        ))
    }

    /// The ids the target held before and deleted: a `symbol_gen` row with `had_node` and no live
    /// node. Copying a node under one would revive cross-edges stamped for the old node.
    fn held_before(tgt: &Domain, gens: &Gens) -> BTreeSet<String> {
        gens.iter()
            .filter(|(id, (_, had))| *had && !tgt.nodes.contains_key(&id.0))
            .map(|(id, _)| id.0.clone())
            .collect()
    }

    const DELETED: &str = "deleted id";

    /// The ids the source deleted, by epoch, but not one the target holds a live node under: that
    /// node is the target's, and its epoch is kept.
    fn deleted_source(deleted: &[(SymbolId, u64)], tgt: &Domain) -> Side {
        deleted
            .iter()
            .filter(|(id, _)| !tgt.nodes.contains_key(&id.0))
            .map(|(id, g)| {
                let item = Item {
                    kind: DELETED.into(),
                    content: g.to_string(),
                };
                (id.0.clone(), item)
            })
            .collect()
    }

    /// Of `src`'s deleted ids, those the target already marks deleted at that epoch or a later
    /// one (as the source's content, so they plan and verify as identical). The rest are copied:
    /// the target's epoch is raised to the source's, never lowered.
    fn deleted_target(src: &Side, tgt: &Domain, gens: &Gens) -> Side {
        src.iter()
            .filter(|(id, item)| {
                !tgt.nodes.contains_key(*id)
                    && gens.get(&SymbolId((*id).clone())).is_some_and(|(g, had)| {
                        *had && item.content.parse::<u64>().is_ok_and(|s| *g >= s)
                    })
            })
            .map(|(id, item)| {
                let item = Item {
                    kind: DELETED.into(),
                    content: item.content.clone(),
                };
                (id.clone(), item)
            })
            .collect()
    }

    /// A skipped node's edges and embedding belong to the source's node, not the target's: each
    /// such row the plan would copy becomes a conflict of its own section.
    fn hold_dependents(s: &mut Section, keys: &BTreeSet<String>) {
        let (held, new): (Vec<String>, Vec<String>) = std::mem::take(&mut s.new)
            .into_iter()
            .partition(|k| keys.contains(k));
        s.new = new;
        s.conflicts
            .extend(held.into_iter().map(|k| (k, "its node is a conflict")));
    }

    fn text_epoch_current(meta: Option<String>) -> bool {
        use wicked_estate_core::redact::TEXT_REDACTION_EPOCH;
        meta.and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|e| e >= TEXT_REDACTION_EPOCH)
    }

    struct Opts<'a> {
        store: &'a str,
        from: String,
        dry_run: bool,
        skip: bool,
        json: bool,
    }

    pub fn run(args: &cli_flags::Args) -> Result<i32> {
        let opts = Opts {
            store: args.required(0),
            from: source_path(args.given("from"))?,
            dry_run: args.switch("dry-run"),
            skip: args.str("on-conflict") == Some("skip"),
            json: args.switch("json"),
        };
        let target = Target::from_env()?;
        target.check_named_for(opts.store)?;
        if opts.store == "xedge" {
            run_xedge(&opts, &target)
        } else {
            run_domain(&opts, &target)
        }
    }

    fn run_domain(o: &Opts, target: &Target) -> Result<i32> {
        let shown_from = display_spec(&o.from);
        let src = SqliteStore::open_readonly_current(&o.from)
            .map_err(|e| anyhow!("--from {shown_from}: {e}"))?;
        let rows = read_source(&src)?;
        drop(src);
        if rows.stats.file_count > 0 || rows.stats.unresolved_ref_count > 0 {
            bail!(
                "--from {shown_from} holds code-graph rows ({} files, {} unresolved references): \
                 code graphs are re-indexed into the team store (`wicked-estate index`), never \
                 migrated",
                rows.stats.file_count,
                rows.stats.unresolved_ref_count
            );
        }
        if !rows.nodes.is_empty() && !text_epoch_current(rows.text_epoch.clone()) {
            bail!(
                "REDACTION-PENDING: --from {shown_from} holds text written before secret \
                 redaction; run `wicked-estate redact-store --db {shown_from}` first"
            );
        }
        if rows.embedding_rows != rows.vectors.len() as u64 {
            bail!(
                "--from {shown_from} has {} embedding row(s) that do not decode (stored length \
                 and dimension disagree); copying would drop them silently. Run `wicked-estate \
                 compact --db {shown_from}` or re-embed, then migrate",
                rows.embedding_rows - rows.vectors.len() as u64
            );
        }
        let source = source_domain(&rows)?;
        let foreign = foreign_kinds(o.store, &source.node_kinds);
        if !foreign.is_empty() {
            bail!(
                "--from {shown_from} holds nodes of another store's kinds ({}); is it the {} store?",
                foreign.join(", "),
                o.store
            );
        }
        let ids: Vec<SymbolId> = rows
            .nodes
            .iter()
            .map(|n| n.symbol.clone())
            .chain(rows.deleted.iter().map(|(id, _)| id.clone()))
            .collect();

        let mut store = if o.dry_run {
            if schema_has_tables(&target.url, &target.schema).map_err(|e| target.err(e))? {
                Some(
                    PostgresStore::open_readonly(&target.url, &target.schema)
                        .map_err(|e| target.err(e))?,
                )
            } else {
                None
            }
        } else {
            let mut s =
                PostgresStore::open(&target.url, &target.schema).map_err(|e| target.err(e))?;
            s.begin_serialized_write(o.store)
                .map_err(|e| target.err(e))?;
            Some(s)
        };

        // Everything from here to the commit runs in the writer's transaction; any failure, and
        // a read-back that does not match, rolls it back, so a failed run writes nothing.
        let outcome = (|| -> Result<([Section; 4], Vec<String>, i32)> {
            let empty = Domain {
                nodes: Side::new(),
                edges: Side::new(),
                vectors: Side::new(),
                node_kinds: BTreeMap::new(),
            };
            let (tgt, gens) = match &store {
                Some(s) => read_target(s, &ids).map_err(|e| target.err(e))?,
                None => (empty, HashMap::new()),
            };
            let foreign = foreign_kinds(o.store, &tgt.node_kinds);
            if !foreign.is_empty() {
                bail!(
                    "{} holds nodes of another store's kinds ({}); it is not a {} store",
                    target.shown,
                    foreign.join(", "),
                    o.store
                );
            }
            let target_had_nodes = !tgt.nodes.is_empty();
            if let Some(s) = &store {
                let ts = s.stats().map_err(|e| target.err(e))?;
                if ts.file_count > 0 || ts.unresolved_ref_count > 0 {
                    bail!(
                        "{} holds a code graph ({} files, {} unresolved references); point \
                         WICKED_STORE_URL at the {} store's schema",
                        target.shown,
                        ts.file_count,
                        ts.unresolved_ref_count,
                        o.store
                    );
                }
                if target_had_nodes
                    && !text_epoch_current(
                        s.meta_get(TEXT_REDACTION_EPOCH_KEY)
                            .map_err(|e| target.err(e))?,
                    )
                {
                    bail!(
                        "REDACTION-PENDING: {} holds text written before secret redaction; it \
                         must be cleaned before more is copied into it",
                        target.shown
                    );
                }
            }
            let none = BTreeSet::new();
            let deleted = deleted_source(&rows.deleted, &tgt);
            let mut sections = [
                plan(&source.nodes, &tgt.nodes, &held_before(&tgt, &gens)),
                plan(&source.edges, &tgt.edges, &none),
                plan(&source.vectors, &tgt.vectors, &none),
                plan(&deleted, &deleted_target(&deleted, &tgt, &gens), &none),
            ];
            let held_nodes: BTreeSet<String> = sections[0]
                .conflicts
                .iter()
                .map(|(k, _)| k.clone())
                .collect();
            if !held_nodes.is_empty() {
                let mut held_edges = BTreeSet::new();
                for e in &rows.edges {
                    if held_nodes.contains(&e.source.0) || held_nodes.contains(&e.target.0) {
                        held_edges.insert(edge_key(e)?);
                    }
                }
                hold_dependents(&mut sections[1], &held_edges);
                hold_dependents(&mut sections[2], &held_nodes);
            }
            let mut notes = Vec::new();
            let journals = source.node_kinds.get("kapply").copied().unwrap_or(0);
            if journals > 0 {
                notes.push(format!(
                    "{journals} knowledge approval(s) in flight (kapply journals) are copied as \
                     they are: the team MCP server's start-up sweep completes each approved one \
                     and rolls back the rest, reading the proposals from the team memory store, \
                     so migrate memory before knowledge"
                ));
            }
            let revived = rows.deleted.len() - deleted.len();
            if revived > 0 {
                notes.push(format!(
                    "{revived} id(s) the source deleted are live in the target: the target's \
                     node and its epoch are kept"
                ));
            }
            let conflicts: usize = sections.iter().map(|s| s.conflicts.len()).sum();
            if o.dry_run || (conflicts > 0 && !o.skip) {
                let code = if conflicts > 0 && !o.skip { 2 } else { 0 };
                return Ok((sections, notes, code));
            }
            let Some(s) = store.as_mut() else {
                unreachable!("a real run opened the target")
            };
            // The writes, from the rows the plan read, in the open transaction.
            let new = |i: usize, key: &str| {
                sections[i]
                    .new
                    .binary_search_by(|k| k.as_str().cmp(key))
                    .is_ok()
            };
            let nodes: Vec<Node> = rows
                .nodes
                .iter()
                .filter(|n| new(0, &n.symbol.0))
                .cloned()
                .collect();
            let mut edges = Vec::new();
            for e in &rows.edges {
                if new(1, &edge_key(e)?) {
                    edges.push(e.clone());
                }
            }
            let vectors: Vec<&(SymbolId, Vec<f32>)> = rows
                .vectors
                .iter()
                .filter(|(id, _)| new(2, &id.0))
                .collect();
            let epochs: Vec<(SymbolId, u64)> = nodes
                .iter()
                .map(|n| {
                    let g = rows.gens.get(&n.symbol.0).copied().unwrap_or(0);
                    (n.symbol.clone(), g)
                })
                .chain(rows.deleted.iter().filter(|(id, _)| new(3, &id.0)).cloned())
                .collect();
            let write = |s: &mut PostgresStore| -> wicked_estate_core::Result<()> {
                // Insert only, in chunks: a row another writer (knowledge `relate` and `write`
                // take no writer lock) added since the plan fails the run instead of being
                // replaced, and the lock is held for a few statements per chunk, not per row.
                s.insert_new_nodes(&nodes)?;
                s.set_symbol_gens(&epochs)?;
                s.insert_new_edges(&edges)?;
                s.insert_new_embeddings(&vectors)?;
                if !target_had_nodes && !nodes.is_empty() {
                    // Every node now in the store came from a source written under the current
                    // policy (checked above), so the store is too.
                    s.meta_put(TEXT_REDACTION_EPOCH_KEY, &TEXT_REDACTION_EPOCH.to_string())?;
                }
                Ok(())
            };
            write(s).map_err(|e| target.err(e))?;
            let copied = [
                nodes.len(),
                edges.len(),
                vectors.len(),
                epochs.len() - nodes.len(),
            ];
            // Read back inside the transaction (its reads ride it), before the commit: a writer
            // that changed a planned row since the plan shows here, and the run rolls back.
            let (after, after_gens) = read_target(s, &ids).map_err(|e| target.err(e))?;
            verify(&mut sections[0], &source.nodes, &after.nodes);
            verify(&mut sections[1], &source.edges, &after.edges);
            verify(&mut sections[2], &source.vectors, &after.vectors);
            verify(
                &mut sections[3],
                &deleted,
                &deleted_target(&deleted, &after, &after_gens),
            );
            if !sections.iter().all(Section::verified) {
                return Ok((sections, notes, 3));
            }
            s.commit_batch().map_err(|e| target.err(e))?;
            for (section, n) in sections.iter_mut().zip(copied) {
                section.copied = n;
            }
            Ok((sections, notes, 0))
        })();
        let (sections, notes, code) = match outcome {
            Ok(done) => done,
            Err(e) => {
                if let (Some(s), false) = (store.as_mut(), o.dry_run) {
                    let _ = s.rollback_batch();
                }
                return Err(e);
            }
        };
        if code != 0 && !o.dry_run {
            if let Some(s) = store.as_mut() {
                s.rollback_batch().map_err(|e| target.err(e))?;
            }
        }
        report(
            o,
            target,
            &[
                ("nodes", &sections[0]),
                ("edges", &sections[1]),
                ("embeddings", &sections[2]),
                ("deleted_ids", &sections[3]),
            ],
            &notes,
            code,
        );
        Ok(code)
    }

    fn plain_key(e: &XEdge) -> String {
        canonical(&json!([
            e.source.engine,
            e.source.stable_id,
            e.source.epoch,
            e.target.engine,
            e.target.stable_id,
            e.target.epoch,
            e.rel
        ]))
    }

    fn typed_key(e: &TypedXEdge) -> String {
        canonical(&json!([
            e.source.engine,
            e.source.stable_id,
            e.target.engine,
            e.target.stable_id,
            e.rel,
            e.owner
        ]))
    }

    fn plain_side(rows: &[XEdge]) -> Side {
        rows.iter()
            .map(|e| {
                (
                    plain_key(e),
                    Item {
                        kind: e.rel.clone(),
                        content: canonical(&json!([e.confidence, e.provenance])),
                    },
                )
            })
            .collect()
    }

    fn typed_side(rows: &[TypedXEdge]) -> Side {
        rows.iter()
            .map(|e| {
                (
                    typed_key(e),
                    Item {
                        kind: e.rel.clone(),
                        content: canonical(&json!([
                            e.source.epoch,
                            e.target.epoch,
                            e.confidence,
                            e.meta
                        ])),
                    },
                )
            })
            .collect()
    }

    fn run_xedge(o: &Opts, target: &Target) -> Result<i32> {
        let shown_from = display_spec(&o.from);
        let src = XedgeReader::open_read_only(&o.from)
            .map_err(|e| anyhow!("--from {shown_from}: {e}"))?;
        // Both tables from one read snapshot: a local writer's commit is in both or in neither.
        let (plain, typed) = src.read_snapshot(|r| (r.all_edges(), r.all_typed()))?;
        let plain = plain.map_err(|e| {
            anyhow!("--from {shown_from} is not an xedge store (no readable xedges table): {e}")
        })?;
        let typed = typed?;
        let (src_plain, src_typed) = (plain_side(&plain), typed_side(&typed));

        let store = if o.dry_run {
            None
        } else {
            Some(PgXedgeStore::open(&target.url, &target.schema).map_err(|e| target.err(e))?)
        };
        let reader: Option<std::sync::Arc<dyn XedgeRead>> = match &store {
            Some(s) => Some(wicked_estate_overlay::XedgeWrite::reader(s)),
            None if schema_has_tables(&target.url, &target.schema)
                .map_err(|e| target.err(e))? =>
            {
                let r = PgXedgeStore::open_readonly(&target.url, &target.schema)
                    .map_err(|e| target.err(e))?;
                Some(wicked_estate_overlay::XedgeWrite::reader(&r))
            }
            None => None,
        };
        let read = |r: &Option<std::sync::Arc<dyn XedgeRead>>| -> Result<(Side, Side)> {
            Ok(match r {
                Some(r) => (
                    plain_side(&r.all_edges().map_err(|e| target.err(e))?),
                    typed_side(&r.all_typed().map_err(|e| target.err(e))?),
                ),
                None => (Side::new(), Side::new()),
            })
        };
        let (tgt_plain, tgt_typed) = read(&reader)?;
        let none = BTreeSet::new();
        let mut sections = [
            plan(&src_plain, &tgt_plain, &none),
            plan(&src_typed, &tgt_typed, &none),
        ];
        let mut notes = Vec::new();
        let stale_code = plain
            .iter()
            .filter(|e| {
                (e.source.engine == "estate" && e.source.epoch > 0)
                    || (e.target.engine == "estate" && e.target.epoch > 0)
            })
            .count()
            + typed
                .iter()
                .filter(|e| {
                    (e.source.engine == "estate" && e.source.epoch > 0)
                        || (e.target.engine == "estate" && e.target.epoch > 0)
                })
                .count();
        if stale_code > 0 {
            notes.push(format!(
                "{stale_code} row(s) point at a code symbol at epoch > 0: the team code graph is \
                 re-indexed, every symbol starting at epoch 0, so those links read as stale until \
                 they are written again"
            ));
        }
        let conflicts: usize = sections.iter().map(|s| s.conflicts.len()).sum();
        let mut code = if conflicts > 0 && !o.skip { 2 } else { 0 };
        if let (Some(s), 0) = (&store, code) {
            let new_plain: Vec<XEdge> = plain
                .iter()
                .filter(|e| sections[0].new.binary_search(&plain_key(e)).is_ok())
                .cloned()
                .collect();
            let new_typed: Vec<TypedXEdge> = typed
                .iter()
                .filter(|e| sections[1].new.binary_search(&typed_key(e)).is_ok())
                .cloned()
                .collect();
            s.put_all(&new_plain, &new_typed)
                .map_err(|e| target.err(e))?;
            sections[0].copied = new_plain.len();
            sections[1].copied = new_typed.len();
            let (after_plain, after_typed) = read(&reader)?;
            verify(&mut sections[0], &src_plain, &after_plain);
            verify(&mut sections[1], &src_typed, &after_typed);
            if !sections.iter().all(Section::verified) {
                code = 3;
            }
        }
        report(
            o,
            target,
            &[("xedges", &sections[0]), ("typed_xedges", &sections[1])],
            &notes,
            code,
        );
        Ok(code)
    }

    fn report(
        o: &Opts,
        target: &Target,
        sections: &[(&str, &Section)],
        notes: &[String],
        code: i32,
    ) {
        let conflicts: Vec<Value> = sections
            .iter()
            .flat_map(|(name, s)| {
                s.conflicts
                    .iter()
                    .map(move |(id, why)| json!({"section": name, "id": id, "reason": why}))
            })
            .collect();
        let skipped = o.skip && !o.dry_run && code != 2;
        let verified = if o.dry_run || code == 2 {
            Value::Null
        } else {
            json!(code == 0)
        };
        if o.json {
            let mut doc = json!({
                "store": o.store,
                "from": display_spec(&o.from),
                "target": target.shown,
                "dry_run": o.dry_run,
                "on_conflict": if o.skip { "skip" } else { "fail" },
                "conflicts": conflicts,
                "notes": notes,
                "verified": verified,
            });
            for (name, s) in sections {
                doc[*name] = s.json(skipped);
            }
            println!("{doc}");
            return;
        }
        let mode = if o.dry_run {
            " (dry run: nothing written)"
        } else {
            ""
        };
        println!(
            "migrate {}: {} -> {}{mode}",
            o.store,
            display_spec(&o.from),
            target.shown
        );
        for (name, s) in sections {
            let skipped = if skipped { s.conflicts.len() } else { 0 };
            println!(
                "  {name:<13} source {:>7}  to copy {:>7}  copied {:>7}  identical {:>7}  conflicts {:>5}  conflicts skipped {:>5}",
                s.source,
                s.new.len(),
                s.copied,
                s.identical,
                s.conflicts.len(),
                skipped
            );
            for (kind, (sn, tn)) in &s.by_kind {
                let mark = if sn == tn { "" } else { "  MISMATCH" };
                println!("    {kind:<24} source {sn:>7}  target {tn:>7}{mark}");
            }
            if let Some((hs, ht)) = &s.hash {
                let mark = if hs == ht { "match" } else { "MISMATCH" };
                println!("    sha256 source {hs} target {ht} {mark}");
            }
        }
        for c in &conflicts {
            println!(
                "  conflict {} {} ({})",
                c["section"].as_str().unwrap_or_default(),
                c["id"].as_str().unwrap_or_default(),
                c["reason"].as_str().unwrap_or_default()
            );
        }
        for n in notes {
            println!("  note: {n}");
        }
        match code {
            2 => eprintln!(
                "migrate: {} conflict(s): nothing was written. Each id above conflicts with the \
                 target (its reason says how: different content, an id the target deleted before, \
                 or a row of a conflicting node); --on-conflict skip keeps the target's rows and \
                 copies the rest",
                conflicts.len()
            ),
            3 if o.store == "xedge" => eprintln!(
                "migrate: the read-back does not match the source (see MISMATCH above); the \
                 rows were inserted and another writer changed them since, so re-run it to see \
                 what differs"
            ),
            3 => eprintln!(
                "migrate: the read-back inside the transaction does not match the source (see \
                 MISMATCH above); it was rolled back and nothing was written. Another writer may \
                 have changed the target meanwhile: re-run it"
            ),
            _ if o.dry_run => {}
            _ => println!("  verified: every copied kind's count and content hash match"),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use wicked_estate_core::{EdgeKind, ResolutionTier};

        #[test]
        fn a_built_in_edge_kind_and_an_other_of_its_name_are_different_edges() {
            let edge = |kind| {
                Edge::new(
                    SymbolId("a".into()),
                    SymbolId("b".into()),
                    kind,
                    ResolutionTier::Parsed,
                    "test",
                )
            };
            let (built_in, other) = (
                edge(EdgeKind::Contains),
                edge(EdgeKind::Other("contains".into())),
            );
            // One label for counts, two identities for the copy.
            assert_eq!(kind_label(&built_in.kind), kind_label(&other.kind));
            assert_ne!(edge_key(&built_in).unwrap(), edge_key(&other).unwrap());
        }
    }
}
