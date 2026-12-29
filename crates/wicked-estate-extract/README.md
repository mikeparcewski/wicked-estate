# wicked-estate-extract

Turn source files into symbols, local edges and references that a resolver
can connect. The language manifest, wired grammars and per-language
capabilities describe different things. Check the
[coverage matrix](https://github.com/mikeparcewski/wicked-estate/blob/main/docs/language-coverage-matrix.md)
before relying on a particular relationship.

## Read one file

This example uses only a synthetic Rust string. Applications handling real
repositories should use the full indexing path or apply their own file
selection and redaction policy before retaining source.

```rust
use wicked_estate_core::{Extraction, Extractor, Result, SourceFile};
use wicked_estate_extract::treesitter::extractor_for_extension;

fn read_example() -> Result<Extraction> {
    let reader = extractor_for_extension("rs").expect("Rust grammar");
    let language = reader.languages().into_iter().next().expect("language");
    reader.extract(&SourceFile {
        path: "src/example.rs".into(),
        language,
        text: "fn price() {}\nfn receipt() { price() }".into(),
    })
}
```

Inspect `nodes`, `local_edges` and `refs`. An unsupported extension can
return `None`. A file classified as minified or too large can produce an
empty extraction. A grammar match alone does not prove every call resolved.

## Inspect a directory

From the Estate workspace root, use the bundled `behaviour_scan` example
on a small directory of source files you can inspect.

```sh
cargo run -p wicked-estate-extract --example behaviour_scan -- ./my-source
```

It prints JSON lines for definitions with recorded behavior. Inspect stderr
for skipped files. Exit 2 indicates reported skips. This example bypasses
the full graph indexing pipeline.

## Other readers

- `JclExtractor`, `HlasmExtractor` and `RacfExtractor` handle selected
  mainframe formats. `IaCExtractor` and `TfstateCollector` address
  infrastructure definitions and a supplied Terraform snapshot.
- Rule readers cover formats including ODM, CLIPS and policy files.
  `xml-rules` enables selected XML readers. `excel-rules` enables Excel
  decision tables. `ExtraEdgeExtractor` handles additional edge rules.
- `cloud-aws`, `cloud-azure`, `cloud-gcp` and `cloud-all` gate cloud collectors.
  A source index alone cannot establish live cloud state.
- For another grammar, compare the [language guide](https://github.com/mikeparcewski/wicked-estate/blob/main/docs/add-lang.md)
  with [runtime plugins](https://github.com/mikeparcewski/wicked-estate/blob/main/PLUGIN.md).
  Treat a native grammar plugin as executable code.

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
