# Extend Estate’s extractors

Choose a built-in reader for a source format or a TOML rule for an additional
relationship in existing files. For a native grammar loaded at runtime, see
[the plugin guide](../PLUGIN.md). For a Rust example using a registered reader,
see [the extraction crate](../crates/wicked-estate-extract/README.md).

## Part 1 — Adding a Language

A built-in grammar needs an extraction query and a reader table entry.
The language manifest describes the format. Verify a real source file reaches
the registered reader and emits the expected symbols.

Follow [Add a language](add-lang.md) for a complete Kotlin registration example.

### The three data artefacts

| Artefact | Location | Role |
|----------|----------|------|
| `[[language]]` row | `crates/wicked-estate-extract/languages.toml` | Source of truth for the capability matrix generator. `name`, `ext`, `grammar`, `tier`, `caps` fields. |
| `<name>.scm` | `crates/wicked-estate-extract/src/queries/<name>.scm` | Tree-sitter query that maps parse-tree nodes to wicked-estate captures. |
| `LangEntry` | `static LANG_TABLE` in `crates/wicked-estate-extract/src/treesitter.rs` | Wires the grammar crate + compiled query into the runtime dispatch table. Also holds the `ext` field used for extension-to-extractor routing. |

The [manifest](../crates/wicked-estate-extract/languages.toml) has 115 rows.
The built-in [tree-sitter table](../crates/wicked-estate-extract/src/treesitter.rs#L641)
has 104 entries. A format can have a dedicated reader outside this table.
Use the [coverage matrix](language-coverage-matrix.md) to locate candidates,
then verify actual extension dispatch and symbols.
The [parity test](../crates/wicked-estate-extract/src/lib.rs#L240-L247)
checks a lower bound of 73 rows.

### Grammar compatibility

The [extraction crate](../crates/wicked-estate-extract/Cargo.toml#L21)
uses tree-sitter 0.25. The [runtime loader](../crates/wicked-estate-extract/src/plugin.rs#L60-L61)
allows grammar ABIs 13 through 15. Choose a matching grammar crate, check
its Rust API, then compile its query against the actual parse-tree node names.
The table includes both `tree-sitter-*` and `arborium-*` grammars. When
upgrading one, recheck the query and manifest as well as the constructor.

### The `.scm` capture convention

Read a query as a mapping from syntax to graph facts. For example,
the [Kotlin query](../crates/wicked-estate-extract/src/queries/kotlin.scm)
pairs `@code_function.def` on a declaration with `@code_function.name`
on its identifier.

| Capture | Produces |
|---------|----------|
| `@code_<kind>.def` | Definition anchor (the whole node span). Must be paired with `.name`. |
| `@code_<kind>.name` | The identifier child of a definition. Paired with `.def`. |
| `@code_<kind>.arrow` | Arrow-function variant anchor (JS/TS). Paired with `.name`. |
| `@call.function` | Direct function-call name → `EdgeKind::Calls`. |
| `@call.method` | Method-call name → `EdgeKind::Calls`. |
| `@import` | Import statement node (raw text used if no `.source`). |
| `@import.source` | The path string inside an import → used as the module name. |
| `@module.binding` | A top-level declaration-name position. The canonical emitted definition for that binding receives `module_binding: true`; overlapping variable/callable captures do not create two eligible targets. |
| `@binding.import.grammar` | Declares grammar-owned import associations; built-in queries bypass the legacy statement-text association writer. |
| `@binding.import.statement`, `.specifier`, `.source`, `.default`, `.namespace`, `.local`, `.original` | Join the module and local/exported binding from one query match. Statement/specifier type-only tokens and malformed associations are refused. |
| `@export.default.anchor`, `.local`, `.value`, `.type`, `.commonjs` | Preserve each default designation, its supported local identifier or unknown value, and type-only/CommonJS status. Local identifiers enter File `default_export`; imported identifiers become explicit `js_reexports` routes. |
| `@code_extends.def` + `@code_extends.target` | Heritage → `EdgeKind::Extends`. |
| `@code_implements.def` + `@code_implements.target` | Interface impl → `EdgeKind::Implements`. |

Default facts are evidence, not a name-search hint. `default_export` preserves designation
multiplicity: a supported local is a string and an unsupported designation is `null`. The
resolver requires exactly one valid local or explicit default-forwarding designation, and a
local target must carry the positive canonical `module_binding` marker. Do not deduplicate
conflicting default declarations or omit unknown ones. `default_imports` holds module strings
for incremental invalidation; embedded extraction moves dependency strings onto the owning
region marker, without copying File export identities. These fields contain no SymbolIds.
Old/custom query sets retain the legacy import helper, but need the new capture families to
provide this default-export evidence; the default guarantees apply to the built-in query data.

**`<kind>` values** the extractor recognises (becomes `NodeKind`): `function`, `method`,
`class`, `struct`, `enum`, `trait`, `interface`, `module`, `namespace`, `constructor`,
`constant`, `variable`, `field`, `property`, `type_alias`, `type`, `enum_member`, `macro`.
Any other string becomes `NodeKind::Other(string)`.

### Verify the reader

Use the [extension test example](add-lang.md#step-4--add-a-characterization-test)
to require both `kt` and `kts` to produce the `add` symbol. Check the
actual references for each additional capability you declare. The
[shared integration check](../crates/wicked-estate-extract/tests/language_integration.rs#L440-L472)
skips a snippet if dispatch returns no reader.

### Quick checklist

```
[ ] [[language]] row in crates/wicked-estate-extract/languages.toml
[ ] crates/wicked-estate-extract/src/queries/<name>.scm  (captures per convention above)
[ ] Grammar crate in crates/wicked-estate-extract/Cargo.toml  (compatible API and ABI)
[ ] lang_<name>() fn in treesitter.rs
[ ] <NAME>_QUERY constant (include_str!)
[ ] LangEntry in LANG_TABLE
[ ] Smoke test passing
[ ] cargo build --workspace  0 warnings
[ ] cargo test --workspace   covers_language_parity passes
[ ] cargo clippy --workspace --all-targets -- -D warnings  clean
```

---

## Part 2 — ExtraEdgeExtractor: Non-Code Domain Edges

`crates/wicked-estate-extract/src/extra_edge.rs` provides a config-driven extractor for injecting
**domain-specific relationships** into the graph without touching any core crate.

Use cases:

- **Event-bus** — mark every `bus.emit("topic.name")` and `bus.subscribe("topic.name")` call so
  the graph knows which files produce and consume each topic. Blast-radius then crosses the bus.
- **Command→agent dispatch** — a CLI `dispatch("agent-name", ...)` pattern: inject edges from
  the dispatcher to the synthetic agent node.
- **Framework hooks** — `registerHook("before_save", handler)`: inject edges from the handler
  file to a synthetic hook node so blast-radius knows what fires when `before_save` triggers.
- **Capability edges** — any pattern where one file "claims" a capability or "depends on" a
  named feature that isn't a code symbol.

### How it works

Place TOML files directly in `.wicked-estate-extractors/` at the indexed
root. [The loader](../crates/wicked-estate/src/lib.rs#L2227-L2275)
considers files with the `toml` extension that resolve inside the repository.
It skips unreadable files with a diagnostic. A parse or compilation error in the
combined set disables extra rules for that run. Read `EXTRA-EDGE` diagnostics
before interpreting an empty result.

- [The matching walk](../crates/wicked-estate/src/lib.rs#L2284-L2302)
  can include hidden paths that match a rule. Ignore and build-directory
  filters still apply.
- A change in the digest of the loaded files triggers re-extraction. Reindex
  after editing rules and verify both added and removed relationships.
- A missing file target or missing synthetic source can cause a dangling edge
  to be pruned. Check that both endpoints exist in the indexed graph.

Each `[[rule]]` block specifies:

| Field | Required | Meaning |
|-------|----------|---------|
| `name` | yes | Human name; also used as the default `node_scheme` and as `Provenance::Extractor(name)`. |
| `file_glob` | yes | Glob filter — `*` within a segment, `**` across separators. |
| `pattern` | yes | Regex applied over the file text. Named captures become template variables. |
| `[rule.emit_node]` | optional | Injects a synthetic node per match. |
| `[rule.emit_edge]` | optional | Injects an edge from the file node to the synthetic target. |

**`[rule.emit_node]` fields:**

| Field | Required | Meaning |
|-------|----------|---------|
| `id_template` | yes | Template with `{capture_name}` placeholders. Expands to the synthetic node's stable ID. |
| `label_capture` | yes | Which capture is the human-readable label. |
| `kind` | no | `"synthetic"` (default) or `"other:<tag>"`. |
| `node_scheme` | no | Scheme for `Symbol::Synthetic { scheme, id }`. **Set the same value in every rule that should converge on the same node** (e.g. emit + consume rules for the same topic). Defaults to `rule.name`. |

**`[rule.emit_edge]` fields:**

| Field | Required | Meaning |
|-------|----------|---------|
| `kind` | yes | `"other:<tag>"` or a built-in kind by its snake_case name (`"calls"`, `"defines"`, `"has_type"`, …). A case variant of a built-in (`"Calls"`) fails the load naming the rule. |
| `target_id_template` | yes | Must expand to the same value as `emit_node.id_template` so both rules hit the same `SymbolId`. With `target_kind = "file"` it is the repo-relative path of the target file instead. |
| `target_node_scheme` | no | Must match `emit_node.node_scheme`. Defaults to `rule.name`. Ignored when `target_kind = "file"`. |
| `target_kind` | no | `"synthetic"` (default) or `"file"`. With `"file"`, the edge lands on the **literal file node** at the expanded path — if that file is not in the graph the edge is pruned as dangling (file-existence guard). |
| `source_id_template` | no | When set, the edge STARTS at the synthetic node `Symbol::Synthetic { scheme: source_node_scheme, id: expanded }` instead of the matched file's node. The synthetic source must be emitted by this or a sibling rule's `emit_node`, or the edge is pruned. |
| `source_node_scheme` | no | Scheme for the synthetic source. Defaults to `rule.name`. Only read when `source_id_template` is set. |

### Event-bus example

The canonical use case — producer and consumer calls land on the **same** synthetic topic node
because both rules share `node_scheme = "event-bus-topic"`. Blast-radius on a topic then reaches
both producers and consumers.

```toml
# .wicked-estate-extractors/event-bus.toml

[[rule]]
name      = "event-bus-emit"
file_glob = "**/*.js"
pattern   = "emit\\([\"'](?P<topic>[\\w.]+)"

[rule.emit_node]
id_template   = "topic:{topic}"
label_capture = "topic"
kind          = "synthetic"
node_scheme   = "event-bus-topic"   # same scheme across emit + consume

[rule.emit_edge]
kind               = "other:emits"
target_id_template = "topic:{topic}"
target_node_scheme = "event-bus-topic"

[[rule]]
name      = "event-bus-consume"
file_glob = "**/*.js"
pattern   = "subscribe\\([\"'](?P<topic>[\\w.]+)"

[rule.emit_node]
id_template   = "topic:{topic}"
label_capture = "topic"
kind          = "synthetic"
node_scheme   = "event-bus-topic"   # same scheme → same SymbolId as the emit rule

[rule.emit_edge]
kind               = "other:consumes"
target_id_template = "topic:{topic}"
target_node_scheme = "event-bus-topic"
```

After indexing, use `wicked-estate blast-radius orders.created` to inspect
matching files. These expressions recognize a narrow spelling of calls in
JavaScript text. They can miss computed names or different spacing and can
match comments. Check the source before treating a match as a real event.

### Catalog → file example (source/target overrides)

A JSON catalog wires names to files by *convention* (no symbol reference). Two rules over the
same catalog: rule 1 emits a synthetic node per catalog key (+ a `contains` edge from the catalog
file); rule 2 emits an edge FROM that synthetic node TO the **literal file node** the convention
names. This example assumes four spaces before the JSON key and a playbook under
`skills/archetype/refs/`. Adapt both conventions to your own project.

```toml
# .wicked-estate-extractors/archetype.toml

[[rule]]
name      = "archetype-declare"
file_glob = ".claude-plugin/archetypes.json"
pattern   = '(?m)^ {4}"(?P<name>[a-z][a-z0-9_-]*)":\s*\{'

[rule.emit_node]
id_template   = "archetype:{name}"
label_capture = "name"
kind          = "other:archetype"
node_scheme   = "archetype"

[rule.emit_edge]
kind               = "contains"
target_id_template = "archetype:{name}"
target_node_scheme = "archetype"

[[rule]]
name      = "archetype-playbook"
file_glob = ".claude-plugin/archetypes.json"
pattern   = '(?m)^ {4}"(?P<name>[a-z][a-z0-9_-]*)":\s*\{'

[rule.emit_edge]
kind               = "references"
source_id_template = "archetype:{name}"   # start at rule 1's synthetic node
source_node_scheme = "archetype"
target_kind        = "file"               # land on the LITERAL playbook file node
target_id_template = "skills/archetype/refs/{name}.md"
```

`blast-radius skills/archetype/refs/triage.md` now surfaces `archetype:triage` and, transitively,
the catalog. A catalog key whose playbook file is missing keeps its archetype node (queryable as
"declared but playbook-less") but the file edge is pruned — never fabricated.

### Stable synthetic IDs

Synthetic node IDs are:
```
Symbol::Synthetic { scheme: node_scheme, id: expanded_id_template }
```

Because the ID is derived from the **captured value** (e.g. the topic name) and not from file
path or line number, two files that emit/consume the same topic produce the same `SymbolId`.
This is how the graph connects producers to consumers through a shared topic node. The
`node_scheme` field is the convergence key: set it identically in every rule that should
contribute to the same logical node pool.

### Running ExtraEdgeExtractor

Save the [event rules](#event-bus-example) in the location shown above.
In a Rust program with `wicked-estate-core` and `wicked-estate-extract`
available, run this example from the directory containing the rule folder.

```rust
use wicked_estate_core::{Language, SourceFile, Symbol};
use wicked_estate_extract::ExtraEdgeExtractor;

fn main() -> Result<(), String> {
    let rules = std::fs::read_to_string(".wicked-estate-extractors/event-bus.toml")
        .map_err(|err| err.to_string())?;
    let reader = ExtraEdgeExtractor::from_toml(&rules)?;
    let mut file = SourceFile {
        path: "src/orders.js".into(),
        language: Language::new("javascript"),
        text: r#"bus.emit("orders.created", payload);"#.into(),
    };
    let result = reader.extract_extra(&file);
    assert_eq!(result.nodes.len(), 1);
    assert_eq!(result.edges.len(), 1);
    assert_eq!(result.nodes[0].name, "orders.created");
    assert_eq!(result.edges[0].source, Symbol::file("src/orders.js").id());
    assert_eq!(result.edges[0].target, result.nodes[0].symbol);

    file.path = "src/orders.py".into();
    assert!(reader.extract_extra(&file).edges.is_empty());
    Ok(())
}
```

This program exercises the [reader](../crates/wicked-estate-extract/src/extra_edge.rs#L292-L352)
without writing a graph. [The inline tests](../crates/wicked-estate-extract/src/extra_edge.rs#L655-L699)
check the same file-to-topic direction and a nonmatching extension.
The returned [extra facts](../crates/wicked-estate-extract/src/extra_edge.rs#L405-L413)
include nodes, edges and unresolved references. If your program owns persistence,
also handle file identity, updates, deletions and missing endpoints. Estate’s
indexing path manages that lifecycle for the CLI.

## References

- `crates/wicked-estate-extract/src/extra_edge.rs` — `ExtraEdgeExtractor` source + inline doc
- `crates/wicked-estate-extract/src/treesitter.rs` — `LANG_TABLE`, `LangEntry`, language fns
- `crates/wicked-estate-extract/languages.toml` — language manifest (115 rows; 104 wired as of this writing)
- `docs/add-lang.md` — language checklist and grammar compatibility
- `docs/language-coverage-matrix.md` — auto-generated matrix
- [Design notes](DESIGN-NOTES.md) for the rationale behind data-driven rules

### Plain-default compatibility evidence

The optional boolean `UnresolvedRef.hints.plain_default_import` distinguishes a proven plain
default import binding from a named-default specifier after both use the same default-alias
encoding. Built-in grammar captures emit only `true`, only for a valid unshadowed direct binding
call. Named-default specifiers, type-only/duplicate bindings, local aliases and member calls do
not receive it. Generic reference serialization retains the boolean; it is not a symbol ID or
a new store column. Older/custom queries and parked references without this syntax evidence
must not infer it from the alias string. Fresh extraction supplies it when applicable.

The resolver uses the flag only for the initial-hop opaque-default compatibility described in
ENGINE-CONTRACT.md. It does not alter ordinary named imports or authorize fallback through
default-forwarding paths. The shared complete-designation validation remains mandatory.
