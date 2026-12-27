# Add a language to Estate

For a built-in tree-sitter language, register the format, add its query,
wire the grammar into the reader table and exercise representative files.
The table lives in the extraction crate. The graph traits can stay unchanged
when the existing node and edge types describe your language.

For an independently built grammar, see [runtime plugins](../PLUGIN.md)
and the [nginx example](../examples/plugins/nginx/README.md).
Review any native library before loading it. A runtime override can also
replace a built-in query or grammar.

## The four steps

### Step 1 — Add a row to `languages.toml`

`crates/wicked-estate-extract/languages.toml` is the language manifest. It is embedded at compile time
(`include_str!`) and is the source of truth for the generated capability matrix
(`docs/language-coverage-matrix.md`).

Use a unique `[[language]]` row. The parser requires `name`, `grammar` and `tier`.
The `ext` and `caps` lists default to empty and `family` is optional. The example
below follows the existing Kotlin row. Use it as a model and avoid duplicating it.

```toml
[[language]]
name = "kotlin"
ext = ["kt", "kts"]
grammar = "tree-sitter-kotlin-ng"
tier = "structural"
caps = ["symbols", "calls", "imports", "extends"]
```

The [manifest parser](../crates/wicked-estate-extract/src/lib.rs#L146-L194) defines the available tiers.

| Tier | Meaning |
|------|---------|
| `document` | Config/markup — symbols only (YAML, JSON, HTML, HCL, …). |
| `detected` | Grammar registered, captures pending. |
| `tags` | Symbol definitions only (no call/import edges). |
| `structural` | Symbols + calls + imports from tree-sitter (+ heritage if the grammar expresses it). |
| `precise` | Structural extraction with precise cross-file resolution. Confirm the resolver actually supplies those references. |

Choose `caps` from `symbols`, `calls`, `imports`, `extends`, `implements` and
`framework`. The matrix reports these declarations. Check the query before
claiming a capability.

The [parity test](../crates/wicked-estate-extract/src/lib.rs#L240-L247) requires
at least 73 rows. It can miss an unwired reader or the loss of one row in a larger
manifest. Check dispatch with a representative file.

### Step 2 — Write `crates/wicked-estate-extract/src/queries/<name>.scm`

Use the [Kotlin query](../crates/wicked-estate-extract/src/queries/kotlin.scm)
to see how parse-tree nodes become symbols and references.

| Capture | Produces |
|---------|----------|
| `@code_<kind>.def` | Definition anchor (the whole node). Paired with `.name`. |
| `@code_<kind>.name` | The identifier child of a definition. Paired with `.def`. |
| `@code_<kind>.arrow` | Arrow-function variant anchor (JS/TS). Paired with `.name`. |
| `@call.function` | Direct function-call name → `EdgeKind::Calls`. |
| `@call.method` | Method-call name → `EdgeKind::Calls`. |
| `@import` | Import statement node (raw text used if no `.source`). |
| `@import.source` | The path string inside an import → used as the module name. |
| `@code_extends.def` + `@code_extends.target` | Class hierarchy → `EdgeKind::Extends`. |
| `@code_implements.def` + `@code_implements.target` | Interface impl → `EdgeKind::Implements`. |

**`<kind>` values** the extractor recognises: `function`, `method`, `class`, `struct`, `enum`,
`trait`, `interface`, `module`, `namespace`, `constructor`, `constant`, `variable`, `field`,
`property`, `type_alias`, `type`, `enum_member`, `macro`. Any other string becomes
`NodeKind::Other(string)`.

**Minimal example — `kotlin.scm`:**

```scheme
(class_declaration name: (identifier) @code_class.name) @code_class.def
(function_declaration name: (identifier) @code_function.name) @code_function.def
(call_expression (identifier) @call.function (value_arguments)) @call
(import (qualified_identifier) @import.source) @import
```

This excerpt selects four patterns. The full file also covers methods, heritage,
properties and simple imports. A malformed built-in query can leave a reader
unavailable. [Check query compilation](../crates/wicked-estate-extract/src/treesitter.rs#L1412-L1436)
and test actual extraction.

### Step 3 — Add the grammar crate and a `LANG_TABLE` entry

**3a. Add the grammar crate to `Cargo.toml`**

In `crates/wicked-estate-extract/Cargo.toml`, add a dependency on the grammar crate:

```toml
tree-sitter-kotlin-ng = "1.1"
```

**3b. Add a language fn in `treesitter.rs`**

```rust
fn lang_kotlin() -> tree_sitter::Language {
    tree_sitter_kotlin_ng::LANGUAGE.into()
}
```

**3c. Add the embedded query constant**

At the top of `treesitter.rs`, alongside the other `include_str!` constants:

```rust
const KOTLIN_QUERY: &str = include_str!("queries/kotlin.scm");
```

**3d. Add the `LANG_TABLE` entry**

In the `static LANG_TABLE: &[LangEntry]` array:

```rust
LangEntry {
    name: "kotlin",
    ext: &["kt", "kts"],
    make_language: lang_kotlin,
    query_src: KOTLIN_QUERY,
},
```

Match the [dispatch table](../crates/wicked-estate-extract/src/treesitter.rs#L870-L875)
to the manifest. The built-in reader uses `LangEntry.ext` to select a grammar
at runtime. A row in the manifest alone cannot route a file.

### Step 4 — Add a characterization test

Use a test in `crates/wicked-estate-extract/tests/`. For example, a `kotlin.rs`
integration test can require both extensions to find the same function.

```rust
use wicked_estate_core::{Extractor, Language, SourceFile};
use wicked_estate_extract::treesitter::extractor_for_extension;

#[test]
fn kotlin_extensions_find_add() {
    for ext in ["kt", "kts"] {
        let reader = extractor_for_extension(ext).expect("Kotlin reader");
        let file = SourceFile {
            path: format!("Example.{ext}"),
            language: Language("kotlin".to_string()),
            text: "fun add(a: Int, b: Int): Int = a + b".to_string(),
        };
        let output = reader.extract(&file).expect("extract Kotlin");
        assert!(output.nodes.iter().any(|node| node.name == "add"));
    }
}
```

If you saved the example as `kotlin.rs`, run `cargo test -p wicked-estate-extract --test kotlin`
from the workspace root. For a new language, add a call or import and check
that its reference is present too. The existing
[shared integration test](../crates/wicked-estate-extract/tests/language_integration.rs#L440-L472)
can skip unsupported extensions, so include an explicit reader assertion.

## Check grammar compatibility

The [extraction crate](../crates/wicked-estate-extract/Cargo.toml#L21)
uses tree-sitter 0.25. The [runtime plugin loader](../crates/wicked-estate-extract/src/plugin.rs#L60-L61)
accepts grammar ABIs 13 through 15. Check the crate’s API as well as the ABI.
Kotlin uses `LANGUAGE.into()`. Other grammars expose a `language()` function.
After upgrading a grammar, check field names against its node definitions and
re-run the extraction test. A compatible grammar can still change the parse tree.

## Regenerate the coverage matrix

After adding the language, regenerate the docs matrix:

```bash
python3 scripts/gen-coverage-matrix.py
```

This reads `languages.toml` and greps `LANG_TABLE` in `treesitter.rs`, cross-references them,
and writes `docs/language-coverage-matrix.md`. The `--check` flag exits 1 if the file is stale
(useful in CI):

```bash
python3 scripts/gen-coverage-matrix.py --check
```

---

## Checklist

```
[ ] Row added to crates/wicked-estate-extract/languages.toml (name, ext, grammar, tier, caps)
[ ] crates/wicked-estate-extract/src/queries/<name>.scm written with @code_*/call/import captures
[ ] Grammar crate added to crates/wicked-estate-extract/Cargo.toml (compatible API and ABI)
[ ] lang_<name>() fn added in treesitter.rs
[ ] <NAME>_QUERY constant added in treesitter.rs (include_str!)
[ ] LANG_TABLE entry added in treesitter.rs
[ ] Smoke / characterization test added
[ ] cargo build --workspace  → 0 warnings
[ ] cargo test --workspace   → covers_language_parity passes + new smoke test passes
[ ] cargo clippy --workspace --all-targets -- -D warnings  → clean
[ ] python3 scripts/gen-coverage-matrix.py  → docs/language-coverage-matrix.md regenerated
```

---

## References

- `crates/wicked-estate-extract/languages.toml` — the manifest
- `crates/wicked-estate-extract/src/treesitter.rs` — `LANG_TABLE`, existing language fns, `IaCExtractor`
- `crates/wicked-estate-extract/src/lib.rs` — `registry()`, `covers_language_parity` test
- `docs/language-coverage-matrix.md` — generated matrix (do not edit by hand)
- `scripts/gen-coverage-matrix.py` — matrix generator
- [Extractor SDK](extractor-sdk.md) for capture families and extra relationship rules
- [Design notes](DESIGN-NOTES.md) for the rationale behind data-driven rules
