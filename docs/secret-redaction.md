# Secret redaction

`wicked-estate index` stores the text of the files it indexes, so that retrieval can return real
code, and it builds node signatures and a full-text index from that text. Before 0.33.0, a secret
value in a committed file (a compose `environment` password, a Helm `values.yaml` password, a
Kubernetes `Secret`, a string literal in code) was stored in all three places
([estate#405](https://github.com/mikeparcewski/wicked-estate/issues/405)). From 0.33.0,
Estate applies masking rules to recognized values. **Keep the index as private as the source.**
An unfamiliar credential format, an unexpected field name or a value in a comment can escape detection.

## What is stored

The [source redactor](../crates/wicked-estate-extract/src/redact.rs#L404) applies different
rules by format. The indexing path uses the filtered text for stored source, node signatures,
full-text search and unresolved-reference names. Masking keeps the same byte
length and line breaks (`password: REDACTEDREDA`), so spans and line numbers stay valid.

| What | Rule |
|---|---|
| Config formats: JSON, YAML, TOML, HCL/`.tf`/`.tfvars`, INI, Dockerfile | **Default-deny.** A value is kept only when it is a boolean or null, a reference (`${VAR}`, `{{ .Values.x }}`, `secretKeyRef`), or a trusted field of a known schema (compose `image`/`ports`/service names; Kubernetes names, labels, selectors, ports, images, Ingress rules; `package.json`, `package-lock.json`, `tsconfig.json`, `Cargo.toml` and `pyproject.toml` fields the cross-repo linker reads). Every other value is masked. |
| Env-style values (compose `environment`, k8s `env`, ConfigMap `data`, Dockerfile `ENV`/`ARG`) | Masked unless the key ends in `_URL`, `_URI`, `_ENDPOINT`, `_BASE_PATH`, `_HOST`, `_ADDR`, `_ADDRESS`, `_SERVICE` or `_PORT`. Then a URL keeps its scheme and port. Its host is kept when it is a service named in the same file, an IP address or a registrable domain (left-most labels beyond the registrable domain are masked unless known). Each path segment is kept only when it is a base-path word (`api`, `v1`, `graphql`, ...). Userinfo, query and fragment are always masked. Topic and queue values are masked. |
| A key that names a secret (`password`, `token`, `apiKey`, `client_secret`, ...) | Its value is masked, even in a trusted field. |
| Kubernetes `Secret` `data`/`stringData`, `SealedSecret` `encryptedData`, `secrets*.yaml` | Every value masked; keys kept. |
| Code with a built-in grammar | A string literal is masked when it has a known token shape or a long random-looking run, or when the AST binds it to a secret-named variable, property, parameter, callee or env lookup (`const password = "..."`, `{ apiKey: "..." }`, `client.setPassword("...")`, `process.env.TOKEN \|\| "..."`). Binary operators not listed as binding operators are transparent: both literals in `const password = "abc" + "def"` inherit `password`, while `const value = settings.password + "abc"` inherits `value`. Binding discovery skips comment and type subtrees, including annotations or comments longer than 200 bytes. Module specifiers are never masked. |
| Vue, Svelte and HTML `<script>` blocks | Script bodies use the code rules above. An absent `lang` defaults to JavaScript; explicit tags use `embedded.toml` (`ts` selects TypeScript, including typed bindings in `<script setup lang="ts">`). An unknown language gets the secret-named literal-assignment check. Template text, template expressions and HTML attributes receive only the whole-file token-shape and URL-credential checks. |
| A file type with no redaction rule (grammar-less mainframe formats such as JCL, runtime plugin grammars, files only a drop-in rule reads) | Token shapes (below) plus the value of every `name=value` / `name: value` whose name names a secret (`PASSWORD=...`). Not default-deny. |
| Every file, including comments and prose | Known token shapes (AWS, GitHub, GitLab, Slack, Stripe, Google, OpenAI/Anthropic-style keys, npm tokens, JWTs, private-key blocks) and URL credentials (`scheme://user:pass@`) are masked. |
| Credential files | Never indexed, even when committed: `.env`, `.env.*` (except `.env.example`, `.env.sample`, `.env.template`), `*.env`, `.npmrc`, `.pypirc`, `.netrc`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.keystore`, `*.jks`. Also `id_*`, `kubeconfig*` and `credentials*`, except source code: a file whose extension is a listed programming language (`code_ext` in the rules file: Python, JavaScript/TypeScript, Java, Kotlin, Go, Rust, Ruby, PHP, C#, Swift, Scala, Dart, Vue, Svelte) and has no config, prose or key suffix before it (`.yaml`, `.conf`, `.pem`, ...) (`credentials_store.py`, `id_utils.ts`, `credentials.service.ts`) is indexed, and its string literals are redacted like any code. Every other file under these names stays excluded: `id_rsa`, `id_ed25519.pub`, `credentials`, `credentials.json`/`.yaml`/`.toml`/`.ini`/`.tfvars`, `kubeconfig.yaml`, `credentials.yaml.py`, and languages not listed (C/C++ `credentials.h`, `credentials.sh`). When a file an older build indexed matches these rules, the next `index` removes it and prints a `SECRET-EXCLUDED:` line naming it. |

Every store write also passes a backstop that masks known token shapes and URL credentials in
every free-text column (node signatures, docs and metadata, edge and support metadata,
unresolved-reference names, annotations, semantic notes, telemetry imports, `tfstate` ids, meta
values). This covers text that never passes the extractor.

Memory captures, knowledge writes and ingested documents, source manifests, and proposal
payloads also mask known token shapes, URL credentials, private-key blocks, and secret-named
assignments in free text (`DB_PASSWORD=...`, `password: "..."`, `token := ...`,
`Authorization: Bearer ...` / `Basic ...`). Names, signatures, docs and every metadata string
are covered before storage and before embedding. JSON string values are masked; keys stay.
This policy uses no entropy heuristic: ordinary prose and commit hashes stay. A colon requires
whitespace or a quote, so `session:abc123`, `auth:x` and URLs stay, but `auth: done` is masked.

Reads are confined to the repository root: a symlink, `..` path or absolute path that resolves
outside it is never read (drop-in rule files, semantic-evidence documents and the source walk).

The rules are data: `crates/wicked-estate-extract/secret-rules.toml`.

## Existing stores

A store written before 0.33.0 still holds the old text. It is cleaned:

- **automatically** by the first write command that opens it (`index`, `watch`, `scip`,
  `evidence`, `tfstate`, `import-telemetry`, `annotate`, `semantics`, `compact`), before that
  command writes anything; or
- **explicitly**, now: `wicked-estate redact-store --db <path>`.

A store counts as a code graph when it records an indexed root or holds any indexed file, so a
graph written before `indexed_root` existed is cleaned too. Memory and knowledge stores hold
neither. Their existing text is cleaned **explicitly** with
`wicked-estate redact-store --db <path-to-memory.db-or-knowledge.db>` (any other `wicked-estate`
write command pointed at that file cleans it first, too). Opening a nonempty old memory or
knowledge store from the MCP server prints one `REDACTION-PENDING:` line with the command;
opening it does not migrate it. Reads mask text unconditionally, including stores that have not been cleaned.
The explicit text migration rewrites node names and metadata (including contribution copies),
runs the token-shape column scrub, rebuilds FTS, and records a separate text-policy epoch. It
then truncates the WAL and runs `VACUUM`, with the same pending-cleanup retry as code stores.
Stored vectors are not re-embedded.

For code graphs, the migration re-redacts every stored file text (current and archived versions), re-keys and
deletes the old blobs, re-slices node signatures from the masked text, scrubs every other
free-text column, drops the query cache, rebuilds and optimizes the full-text index, marks every
file for re-extraction, and records the policy version. It then checkpoints the WAL with TRUNCATE
and runs `VACUUM`, so freed pages that held old text do not stay in the database file. It reports
counts only. Identity strings are scrubbed the same way (a token-shaped value that became part of
a symbol id or name is masked in every copy), and a node whose file text was never stored loses
its signature and doc (the next index re-derives them). If a reader is attached, the WAL may not
truncate: the store records that its cleanup is pending, the report says so, and running
`redact-store` again when the store is idle finishes the job.

**Until a SQLite code graph is cleaned, estate does not serve its text.** Reads withhold stored source text,
signatures and docs and bypass the query cache. CLI read commands print a `REDACTION-PENDING:`
line naming the command that cleans the store.

Backups and copies of a database file made before the migration are outside estate's reach.
Delete them, or run `redact-store` on each one.

## What is not covered (the residuals)

These are stated in every answer that returns stored source text (a `PRIVACY:` diagnostic, or the
`privacy` field of `source --json`):

1. **A secret under an innocent name in code.** `const t = "..."` with a short or low-entropy
   value is not detected. For source text the guarantee is "no *detected* secret", not "no
   secret". Not storing code text at all is the only full fix.
2. **A secret placed inside a hostname or repository owner.** Registrable domains, known service
   hostnames and repository identities (`host/owner/repo`) are kept as public identifiers. A
   credential deliberately shaped as one is indistinguishable from an address unless it has a
   known token shape.
3. **The length of a masked value is visible**, because masking keeps the same length.
4. **Free text in memory and knowledge** masks token shapes and secret-named assignments on
   capture and read ([estate#406](https://github.com/mikeparcewski/wicked-estate/issues/406)).
   A secret under an innocent name in prose is not detected. Clean existing `memory.db` and
   `knowledge.db` files explicitly with `wicked-estate redact-store --db <path>`; backups made
   before cleaning remain outside estate's reach.
5. **Non-SQLite backends.** The released binaries include Postgres; `cargo install wicked-estate`
   does not unless given `--features postgres`. It gets the write
   backstop and redacted text from the indexer, but has no migration and no masking on read: the
   MCP server and the CLI's graph read commands refuse a Postgres store written before 0.33.0
   (its redaction epoch is older than the build's), it must be re-created to be clean, and
   `redact-store` on one fails with that message instead of reporting it clean. Not refused:
   `context`, `clusters` and `drift`, which print symbol or resource names and locations only
   (a secret inside an identifier is the only exposure, as on SQLite, whose reads withhold text,
   signatures and docs but not names); `semantic` and `correspond` open a SQLite store only.
6. **File types with no redaction rule** get token shapes and secret-named `name=value` values
   masked, not default-deny (see the table above).
7. **Drop-in extra-edge rules** (`.wicked-estate-extractors/*.toml`) read their target files as
   committed: a rule is a user-declared identity extractor, so what it captures is stored as
   node names and ids (known token shapes still masked). Do not point a rule at a value you would
   not want stored.
