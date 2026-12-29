# Import Angular template bindings into Estate

Use the Angular compiler to connect a template binding to a class member in an
indexed project. The adapter writes a `SemanticEvidence` v1 file. A separate Estate
command imports it into an existing graph.

## Try the included project

Use a complete source checkout. Install the Estate CLI and choose a Node version
accepted by the locked Angular packages, such as Node 24.15 or a later 24.x.
Run these commands from `adapters/angular-evidence` in a POSIX shell.

```sh
npm ci
scratch="$(mktemp -d)" || exit 1
root="$PWD/fixtures/bindings"
wicked-estate index "$root" --db "$scratch/graph.db"
node extract.mjs --project "$root/tsconfig.json" --root "$root" --snapshot fixtures/bindings --out "$scratch/bindings.json"
wicked-estate evidence "$scratch/bindings.json" --root "$root" --db "$scratch/graph.db" --json
```

Inspect the envelope’s `documents` and unresolved entries. Look for the
`angular-compiler-adapter` producer. The extractor sends statistics to stderr.
Without `--out` it writes the envelope on stdout. Stop on an error and use only
a newly generated envelope for import.

To compare the supplied fixtures with freshly generated compiler output, use
`npm run fixtures:check`. The Rust [binding tests](../../crates/wicked-estate/tests/angular_bindings.rs)
show how the engine resolves field slots.

## Use your project

- Give the extractor your actual `tsconfig.json`. Set `--root` to the directory
  you indexed and use the same root during import. If the graph uses labelled
  repositories, include `--repo` with the existing label on the import.
- The adapter pins Angular 22.2.2 and checks major version 22 for both the
  compiler and the project’s `@angular/core`. An unreadable, malformed or
  unsupported version gives exit 2. Other errors give exit 1.
- Paths in the envelope are relative to the root. Columns use UTF-16. Estate
  consults the source for conversion to byte positions. Keep the source revision
  consistent through indexing, extraction and import.

The adapter handles template inputs, outputs and template events. A binding
can remain unresolved. Host bindings, host listeners and an `EventEmitter.emit`
inside component code fall outside the example. See the
[engine contract](../../docs/ENGINE-CONTRACT.md) for the evidence format.
