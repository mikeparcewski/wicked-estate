# GitHub Copilot instructions

The repo rules are in [`AGENTS.md`](../AGENTS.md); the shared working agreement is
[wicked-pact](https://github.com/mikeparcewski/wicked-pact/blob/main/agreement/PACT.md). This file
holds only what a code review should flag in this repo:

- An `Edge` built without `{confidence, provenance, resolved_by}`, or a heuristic edge presented as
  a fact (`AGENTS.md`, "Universal Don'ts").
- A node keyed by content hash or line number instead of a stable symbol id (ADR-002).
- A `traverse` without `max_depth` + `max_nodes`, or one statement per node instead of a
  `WITH RECURSIVE` / real traversal.
- Per-language logic written in Rust (`match lang { ... }`) where a `.scm` query file, TSG rule or
  config row would do ("Rules as DATA").
- A new `#[allow(...)]` or `#[ignore]`, or a skipped or deleted test.
- A migration that leaves the old path in place (`AGENTS.md` §8), or a new crate/module with no
  consumer and no conformance or bench test (§5).
- A type the spine already has (`AGENTS.md`, "Don't rebuild — reuse the spine") rebuilt elsewhere.
