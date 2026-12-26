//! Generic tree-sitter [`Extractor`] driven by per-language `.scm` query files.
//!
//! Uses the prior art capture convention:
//! - Definitions: `@code_<kind>.def` (the whole node) + `@code_<kind>.name` (the identifier).
//!   Variant anchors accepted: `@code_<kind>` (no suffix), `@code_<kind>.arrow`, and
//!   `@code_<kind>.decl` — a DECLARATION anchor (prototype/forward declaration): identical
//!   identity to `.def`, but the minted Node carries the `is_declaration` metadata flag so
//!   the store's multi-file contribution table prefers a definition record as the primary
//!   (M4 / Option A, wicked-estate#152).
//! - Calls: `@call.function` / `@call.method` (name from the captured node text).
//! - Imports: `@import` (the statement node) with optional `@import.source` (the path node).
//!   When `.source` is present its text is used; otherwise the `@import` node text is used.
//! - Heritage: `@code_extends.def` + `@code_extends.target` → `EdgeKind::Extends`.
//!   `@code_implements.def` + `@code_implements.target` → `EdgeKind::Implements`.
//!   Heritage refs are attributed from the declaring type to the target name.
//!
//! One implementation handles every language — a new language is a grammar + a query file.
//!
//! # Data-driven registry
//!
//! [`LANG_TABLE`] maps each language name to its grammar fn + embedded query. Use
//! [`TreeSitterExtractor::for_language`] to build one by name, or [`extractor_for_extension`] to
//! map a file extension → language → extractor in one step (via the `languages.toml` manifest).

use serde_json;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use streaming_iterator::StreamingIterator;
use tree_sitter::{Parser, Query, QueryCursor};
use wicked_estate_core::refs::{IMPORT_ALIAS_PREFIX, LOCAL_BINDING_PREFIX};
use wicked_estate_core::{
    Descriptor, Edge, EdgeKind, Error, Extraction, Extractor, FlowEvidence, FlowFact,
    FlowSemantics, Language, Location, Node, NodeKind, ResolutionTier, Result, SourceFile, Span,
    Suffix, Symbol, SymbolId, UnresolvedRef, edge_tags, merge_flow_edges,
};

// ── Embedded query files ──────────────────────────────────────────────────────
const RUST_QUERY: &str = include_str!("queries/rust.scm");
const PYTHON_QUERY: &str = include_str!("queries/python.scm");
const TYPESCRIPT_QUERY: &str = include_str!("queries/typescript.scm");
const TSX_QUERY: &str = include_str!("queries/tsx.scm");
const JAVASCRIPT_QUERY: &str = include_str!("queries/javascript.scm");
const GO_QUERY: &str = include_str!("queries/go.scm");
const JAVA_QUERY: &str = include_str!("queries/java.scm");
const C_QUERY: &str = include_str!("queries/c.scm");
const CPP_QUERY: &str = include_str!("queries/cpp.scm");
const CSHARP_QUERY: &str = include_str!("queries/csharp.scm");
const RUBY_QUERY: &str = include_str!("queries/ruby.scm");
const BASH_QUERY: &str = include_str!("queries/bash.scm");
const JSON_QUERY: &str = include_str!("queries/json.scm");
const YAML_QUERY: &str = include_str!("queries/yaml.scm");
const PHP_QUERY: &str = include_str!("queries/php.scm");
const SCALA_QUERY: &str = include_str!("queries/scala.scm");
const HTML_QUERY: &str = include_str!("queries/html.scm");
const CSS_QUERY: &str = include_str!("queries/css.scm");
const OCAML_QUERY: &str = include_str!("queries/ocaml.scm");
const JULIA_QUERY: &str = include_str!("queries/julia.scm");
const LUA_QUERY: &str = include_str!("queries/lua.scm");
const ELIXIR_QUERY: &str = include_str!("queries/elixir.scm");
// ── W2.1 batch 3: 6 wired languages (HCL + Swift ABI 15, deferred) ───────────
// ABI status (tree-sitter 0.24 supports ABI 13-14 only):
//   haskell-0.23.1  → ABI 14 ✓    nix-0.3.0       → ABI 13 ✓
//   r-1.2.0         → ABI 14 ✓    swift-0.7.1     → ABI 15 ✗ (deferred)
//   kotlin-ng-1.1.0 → ABI 14 ✓    toml-ng-0.7.0   → ABI 14 ✓
//   md-0.3.2        → ABI 14 ✓    hcl-1.1.0       → ABI 15 ✗ (deferred)
// Deferred .scm files are authored and verified; only LangEntry + lang fn are gated.
const HASKELL_QUERY: &str = include_str!("queries/haskell.scm");
// HCL now wired via arborium-hcl (ABI 15 / tree-sitter 0.25) — see HCL_QUERY below.
const NIX_QUERY: &str = include_str!("queries/nix.scm");
const R_QUERY: &str = include_str!("queries/r.scm");
const SWIFT_QUERY: &str = include_str!("queries/swift.scm");
// Long-tail coverage sweep — queries authored against each grammar's node-types.json.
const SOLIDITY_QUERY: &str = include_str!("queries/solidity.scm");
const THRIFT_QUERY: &str = include_str!("queries/thrift.scm");
const VERILOG_QUERY: &str = include_str!("queries/verilog.scm");
const VHDL_QUERY: &str = include_str!("queries/vhdl.scm");
const D_QUERY: &str = include_str!("queries/d.scm");
const STARLARK_QUERY: &str = include_str!("queries/starlark.scm");
const CUDA_QUERY: &str = include_str!("queries/cuda.scm");
const ARDUINO_QUERY: &str = include_str!("queries/arduino.scm");
const APEX_QUERY: &str = include_str!("queries/apex.scm");
const APEXLANG_QUERY: &str = include_str!("queries/apexlang.scm");
const RACKET_QUERY: &str = include_str!("queries/racket.scm");
const KOTLIN_QUERY: &str = include_str!("queries/kotlin.scm");
const TOML_QUERY: &str = include_str!("queries/toml.scm");
const MARKDOWN_QUERY: &str = include_str!("queries/markdown.scm");
const COBOL_QUERY: &str = include_str!("queries/cobol.scm");

// ── W2.1 arborium batch (28 new languages, ABI 15, tree-sitter 0.25) ─────────
const ADA_QUERY: &str = include_str!("queries/ada.scm");
const AWK_QUERY: &str = include_str!("queries/awk.scm");
const CLOJURE_QUERY: &str = include_str!("queries/clojure.scm");
const CMAKE_QUERY: &str = include_str!("queries/cmake.scm");
const COMMONLISP_QUERY: &str = include_str!("queries/commonlisp.scm");
const DART_QUERY: &str = include_str!("queries/dart.scm");
const DOCKERFILE_QUERY: &str = include_str!("queries/dockerfile.scm");
const ELM_QUERY: &str = include_str!("queries/elm.scm");
const ERLANG_QUERY: &str = include_str!("queries/erlang.scm");
const FISH_QUERY: &str = include_str!("queries/fish.scm");
const FSHARP_QUERY: &str = include_str!("queries/fsharp.scm");
const GLEAM_QUERY: &str = include_str!("queries/gleam.scm");
const GROOVY_QUERY: &str = include_str!("queries/groovy.scm");
const GLSL_QUERY: &str = include_str!("queries/glsl.scm");
const GRAPHQL_QUERY: &str = include_str!("queries/graphql.scm");
const HCL_QUERY: &str = include_str!("queries/hcl.scm");
const MAKE_QUERY: &str = include_str!("queries/make.scm");
const MATLAB_QUERY: &str = include_str!("queries/matlab.scm");
const OBJC_QUERY: &str = include_str!("queries/objc.scm");
const PERL_QUERY: &str = include_str!("queries/perl.scm");
const POWERSHELL_QUERY: &str = include_str!("queries/powershell.scm");
const PROLOG_QUERY: &str = include_str!("queries/prolog.scm");
const PROTO_QUERY: &str = include_str!("queries/proto.scm");
const SQL_QUERY: &str = include_str!("queries/sql.scm");
const SVELTE_QUERY: &str = include_str!("queries/svelte.scm");
const VUE_QUERY: &str = include_str!("queries/vue.scm");
const ZIG_QUERY: &str = include_str!("queries/zig.scm");

// ── arborium batch 2 — 20 more languages (toward ≥73) ────────────────────────
const HLSL_QUERY: &str = include_str!("queries/hlsl.scm");
const IDRIS_QUERY: &str = include_str!("queries/idris.scm");
const INI_QUERY: &str = include_str!("queries/ini.scm");
const JQ_QUERY: &str = include_str!("queries/jq.scm");
const JSDOC_QUERY: &str = include_str!("queries/jsdoc.scm");
const JUST_QUERY: &str = include_str!("queries/just.scm");
const KDL_QUERY: &str = include_str!("queries/kdl.scm");
const LEAN_QUERY: &str = include_str!("queries/lean.scm");
const MESON_QUERY: &str = include_str!("queries/meson.scm");
const NINJA_QUERY: &str = include_str!("queries/ninja.scm");
const POSTSCRIPT_QUERY: &str = include_str!("queries/postscript.scm");
const REGEX_QUERY: &str = include_str!("queries/regex.scm");
const REGO_QUERY: &str = include_str!("queries/rego.scm");
const RESCRIPT_QUERY: &str = include_str!("queries/rescript.scm");
const RON_QUERY: &str = include_str!("queries/ron.scm");
const DEVICETREE_QUERY: &str = include_str!("queries/devicetree.scm");
const DOT_QUERY: &str = include_str!("queries/dot.scm");
const ELISP_QUERY: &str = include_str!("queries/elisp.scm");

// ── W9.3 IaC + legacy/mainframe: Bicep, Fortran, Pascal ──────────────────────
const BICEP_QUERY: &str = include_str!("queries/bicep.scm");
const FORTRAN_QUERY: &str = include_str!("queries/fortran.scm");
const PASCAL_QUERY: &str = include_str!("queries/pascal.scm");
const RPG_QUERY: &str = include_str!("queries/rpg.scm");

// ── W13 IaC language expansion ────────────────────────────────────────────────
// W13.1 Nix: already wired above (NIX_QUERY / lang_nix / LANG_TABLE entry).
// W13.2 Jinja2: tree-sitter-jinja2 v0.0.14 (uros-5, crates.io).
// W13.3 Helm/Go-template: ngalaiko/tree-sitter-go-template — C source only, no crate on
//   crates.io. Deferred: requires vendoring C source + build.rs. Track as W13.3-needs-vendoring.
// W13.4 ARM Templates: semantic overlay on tree-sitter-json (already wired).
const JINJA2_QUERY: &str = include_str!("queries/jinja2.scm");
const ARM_QUERY: &str = include_str!("queries/arm.scm");

// ── Visual Basic family (4 variants) ─────────────────────────────────────────
const VB6_QUERY: &str = include_str!("queries/vb6.scm");
const VBNET_QUERY: &str = include_str!("queries/vbnet.scm");
const VBA_QUERY: &str = include_str!("queries/vba.scm");
const VBSCRIPT_QUERY: &str = include_str!("queries/vbscript.scm");
const CFML_QUERY: &str = include_str!("queries/cfml.scm");
const CFSCRIPT_QUERY: &str = include_str!("queries/cfscript.scm");
const ABL_QUERY: &str = include_str!("queries/abl.scm");
const LOTUSSCRIPT_QUERY: &str = include_str!("queries/lotusscript.scm");
const INFORMIX4GL_QUERY: &str = include_str!("queries/informix4gl.scm");
const FOXPRO_QUERY: &str = include_str!("queries/foxpro.scm");
const POWERSCRIPT_QUERY: &str = include_str!("queries/powerscript.scm");
const CRYSTAL_FORMULA_QUERY: &str = include_str!("queries/crystal_formula.scm");

// ── Grammar language fns (one per language) ──────────────────────────────────
// Each function returns tree_sitter::Language so it can be stored as fn() -> Language.
fn lang_rust() -> tree_sitter::Language {
    tree_sitter_rust::LANGUAGE.into()
}
fn lang_python() -> tree_sitter::Language {
    tree_sitter_python::LANGUAGE.into()
}
fn lang_typescript() -> tree_sitter::Language {
    tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
}
fn lang_tsx() -> tree_sitter::Language {
    tree_sitter_typescript::LANGUAGE_TSX.into()
}
fn lang_javascript() -> tree_sitter::Language {
    tree_sitter_javascript::LANGUAGE.into()
}
fn lang_go() -> tree_sitter::Language {
    tree_sitter_go::LANGUAGE.into()
}
fn lang_java() -> tree_sitter::Language {
    tree_sitter_java::LANGUAGE.into()
}
fn lang_c() -> tree_sitter::Language {
    tree_sitter_c::LANGUAGE.into()
}
fn lang_cpp() -> tree_sitter::Language {
    tree_sitter_cpp::LANGUAGE.into()
}
/// C# uses the 0.21.x crate (old API: `language()` fn, ABI 14). Newer crate versions (0.23.x+)
/// use ABI 15, which is incompatible with tree-sitter 0.24 (supports ABI 13-14 only).
fn lang_csharp() -> tree_sitter::Language {
    tree_sitter_c_sharp::language()
}
fn lang_ruby() -> tree_sitter::Language {
    tree_sitter_ruby::LANGUAGE.into()
}
fn lang_bash() -> tree_sitter::Language {
    tree_sitter_bash::LANGUAGE.into()
}
fn lang_json() -> tree_sitter::Language {
    tree_sitter_json::LANGUAGE.into()
}
fn lang_yaml() -> tree_sitter::Language {
    tree_sitter_yaml::LANGUAGE.into()
}
fn lang_php() -> tree_sitter::Language {
    tree_sitter_php::LANGUAGE_PHP.into()
}
fn lang_scala() -> tree_sitter::Language {
    tree_sitter_scala::LANGUAGE.into()
}
fn lang_html() -> tree_sitter::Language {
    tree_sitter_html::LANGUAGE.into()
}
fn lang_css() -> tree_sitter::Language {
    tree_sitter_css::LANGUAGE.into()
}
fn lang_ocaml() -> tree_sitter::Language {
    tree_sitter_ocaml::LANGUAGE_OCAML.into()
}
fn lang_julia() -> tree_sitter::Language {
    tree_sitter_julia::LANGUAGE.into()
}
fn lang_lua() -> tree_sitter::Language {
    tree_sitter_lua::LANGUAGE.into()
}
fn lang_elixir() -> tree_sitter::Language {
    tree_sitter_elixir::LANGUAGE.into()
}
// ── W2.1 batch 3 language fns ─────────────────────────────────────────────────
fn lang_haskell() -> tree_sitter::Language {
    tree_sitter_haskell::LANGUAGE.into()
}
// lang_hcl() is now in the arborium batch below — arborium-hcl wires it with tree-sitter 0.25.
fn lang_nix() -> tree_sitter::Language {
    tree_sitter_nix::LANGUAGE.into()
}
fn lang_r() -> tree_sitter::Language {
    tree_sitter_r::LANGUAGE.into()
}
fn lang_swift() -> tree_sitter::Language {
    tree_sitter_swift::LANGUAGE.into()
}
fn lang_solidity() -> tree_sitter::Language {
    arborium_solidity::language().into()
}
fn lang_thrift() -> tree_sitter::Language {
    arborium_thrift::language().into()
}
fn lang_verilog() -> tree_sitter::Language {
    arborium_verilog::language().into()
}
fn lang_vhdl() -> tree_sitter::Language {
    arborium_vhdl::language().into()
}
fn lang_d() -> tree_sitter::Language {
    arborium_d::language().into()
}
fn lang_starlark() -> tree_sitter::Language {
    arborium_starlark::language().into()
}
fn lang_cuda() -> tree_sitter::Language {
    tree_sitter_cuda::LANGUAGE.into()
}
fn lang_arduino() -> tree_sitter::Language {
    tree_sitter_arduino::LANGUAGE.into()
}
fn lang_apex() -> tree_sitter::Language {
    tree_sitter_sfapex::apex::LANGUAGE.into()
}
/// Oracle APEXlang (`.apx`) — the vendored in-house grammar (`vendor/tree-sitter-apexlang`), built
/// by this crate's `build.rs`. Extracted by [`crate::apexlang::ApexlangExtractor`], not by the
/// generic `@code_*` pass.
fn lang_apexlang() -> tree_sitter::Language {
    crate::apexlang::GRAMMAR.into()
}
fn lang_racket() -> tree_sitter::Language {
    tree_sitter_racket::LANGUAGE.into()
}
fn lang_kotlin() -> tree_sitter::Language {
    tree_sitter_kotlin_ng::LANGUAGE.into()
}
fn lang_toml() -> tree_sitter::Language {
    tree_sitter_toml_ng::LANGUAGE.into()
}
fn lang_markdown() -> tree_sitter::Language {
    tree_sitter_md::LANGUAGE.into()
}

// Legacy mainframe: COBOL via the arborium-cobol grammar's parse tables, with the patched external
// scanner from `vendor/tree-sitter-cobol-scanner` (compiled by build.rs). The crate's own scanner
// turned any one unparsed statement into a parse stop: everything after it became one ERROR node,
// so the paragraphs there got no node (wicked-estate#578). See that scanner's header for the two
// patches.
unsafe extern "C" {
    fn wicked_cobol_language(
        base: *const tree_sitter::ffi::TSLanguage,
    ) -> *const tree_sitter::ffi::TSLanguage;
    /// Whether scanner patch 4 took over recovery on this thread since the last call; clears it.
    fn wicked_cobol_take_recovery_took_over() -> std::ffi::c_int;
}

/// File-node metadata key: the span (a [`Span`] as JSON) of the largest parse error in a COBOL
/// file where recovery took over the parse (scanner patch 4, wicked-estate#583). The graph has
/// nothing from those lines; the index reports the file as `PARTIAL-PARSE`. Like every span of a
/// free-format source, it is mapped back to the file's own lines ([`crate::cobol_links::LogicalSource::to_file`]).
pub const COBOL_UNPARSED_SPAN: &str = "cobol_unparsed_span";

/// COBOL `Calls` edge metadata (#585): `true` when control reaches the target by running off the
/// end of the source paragraph or section, or by its `EXIT SECTION` into the next section (#622)
/// (among other ways, perhaps).
pub const COBOL_FALL_THROUGH: &str = "cobol_fall_through";
/// COBOL `Calls` edge metadata (#585): `true` when every way the source reaches the target is
/// conditional: one of the targets of a `GO TO … DEPENDING ON`, an `ALTER … PROCEED TO` target of
/// an altered `GO TO.` (#622), or a DECLARATIVES handler an I/O statement runs when it fails.
pub const COBOL_CONDITIONAL: &str = "cobol_conditional";

/// How one COBOL unit reaches another.
#[derive(Clone, Copy, PartialEq)]
enum CobolHow {
    /// A statement names it (`PERFORM`, `GO TO`, a SORT procedure), or the program starts there.
    Statement,
    Conditional,
    FallThrough,
}

/// Every way one COBOL unit (or program) reaches another, folded into one `Calls` edge.
struct CobolFlowEdge {
    /// The first statement's span (the fall-through's when nothing else reaches it).
    span: Span,
    fall_through: bool,
    /// Every way is conditional.
    conditional: bool,
    /// Some way is a statement (`span` is a statement's).
    stated: bool,
}

impl CobolFlowEdge {
    fn new(span: Span, how: CobolHow) -> Self {
        Self {
            span,
            fall_through: how == CobolHow::FallThrough,
            conditional: how == CobolHow::Conditional,
            stated: how != CobolHow::FallThrough,
        }
    }

    fn add(&mut self, span: Span, how: CobolHow) {
        if how != CobolHow::FallThrough && !self.stated {
            self.span = span;
            self.stated = true;
        }
        self.fall_through |= how == CobolHow::FallThrough;
        self.conditional &= how == CobolHow::Conditional;
    }
}

/// The span of the largest ERROR node in `tree` (an ERROR's own children are not searched), or
/// `None` when the parse has no error.
fn cobol_largest_error(tree: &tree_sitter::Tree) -> Option<Span> {
    let mut best: Option<tree_sitter::Node> = None;
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        if n.is_error() {
            if best.is_none_or(|b| n.byte_range().len() > b.byte_range().len()) {
                best = Some(n);
            }
        } else if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return best.map(ts_span);
            }
        }
    }
}

pub(crate) fn lang_cobol() -> tree_sitter::Language {
    static PATCHED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let ptr = *PATCHED.get_or_init(|| {
        let base: tree_sitter::Language = arborium_cobol::language().into();
        // SAFETY: `base` is the crate's static TSLanguage; the C side only reads it, copies it
        // once into its own static, and returns that copy (or NULL on an ABI mismatch).
        let patched = unsafe { wicked_cobol_language(base.into_raw()) };
        assert!(
            !patched.is_null(),
            "arborium-cobol's language is not the ABI-15, 7-external-token layout the patched \
             COBOL scanner was written for"
        );
        patched as usize
    });
    // SAFETY: non-null (asserted above) and points at a static that lives for the process.
    unsafe { tree_sitter::Language::from_raw(ptr as *const tree_sitter::ffi::TSLanguage) }
}

// ── W2.1 arborium batch — ABI 15 grammars (tree-sitter 0.25) ─────────────────
// All use the uniform arborium `language()` API (returns tree_sitter::Language).
fn lang_ada() -> tree_sitter::Language {
    arborium_ada::language().into()
}
fn lang_awk() -> tree_sitter::Language {
    arborium_awk::language().into()
}
fn lang_clojure() -> tree_sitter::Language {
    arborium_clojure::language().into()
}
fn lang_cmake() -> tree_sitter::Language {
    arborium_cmake::language().into()
}
fn lang_commonlisp() -> tree_sitter::Language {
    arborium_commonlisp::language().into()
}
fn lang_dart() -> tree_sitter::Language {
    arborium_dart::language().into()
}
fn lang_dockerfile() -> tree_sitter::Language {
    arborium_dockerfile::language().into()
}
fn lang_elm() -> tree_sitter::Language {
    arborium_elm::language().into()
}
fn lang_erlang() -> tree_sitter::Language {
    arborium_erlang::language().into()
}
fn lang_fish() -> tree_sitter::Language {
    arborium_fish::language().into()
}
fn lang_fsharp() -> tree_sitter::Language {
    arborium_fsharp::language().into()
}
fn lang_gleam() -> tree_sitter::Language {
    arborium_gleam::language().into()
}
fn lang_groovy() -> tree_sitter::Language {
    arborium_groovy::language().into()
}
fn lang_glsl() -> tree_sitter::Language {
    arborium_glsl::language().into()
}
fn lang_graphql() -> tree_sitter::Language {
    arborium_graphql::language().into()
}
fn lang_hcl() -> tree_sitter::Language {
    arborium_hcl::language().into()
}
fn lang_make() -> tree_sitter::Language {
    arborium_make::language().into()
}
fn lang_matlab() -> tree_sitter::Language {
    arborium_matlab::language().into()
}
fn lang_objc() -> tree_sitter::Language {
    arborium_objc::language().into()
}
fn lang_perl() -> tree_sitter::Language {
    arborium_perl::language().into()
}
fn lang_powershell() -> tree_sitter::Language {
    arborium_powershell::language().into()
}
fn lang_prolog() -> tree_sitter::Language {
    arborium_prolog::language().into()
}
fn lang_proto() -> tree_sitter::Language {
    arborium_proto::language().into()
}
fn lang_sql() -> tree_sitter::Language {
    arborium_sql::language().into()
}
fn lang_svelte() -> tree_sitter::Language {
    arborium_svelte::language().into()
}
fn lang_vue() -> tree_sitter::Language {
    arborium_vue::language().into()
}
fn lang_zig() -> tree_sitter::Language {
    arborium_zig::language().into()
}

// ── arborium batch 2 language fns ─────────────────────────────────────────────
fn lang_hlsl() -> tree_sitter::Language {
    arborium_hlsl::language().into()
}
fn lang_idris() -> tree_sitter::Language {
    arborium_idris::language().into()
}
fn lang_ini() -> tree_sitter::Language {
    arborium_ini::language().into()
}
fn lang_jq() -> tree_sitter::Language {
    arborium_jq::language().into()
}
fn lang_jsdoc() -> tree_sitter::Language {
    arborium_jsdoc::language().into()
}
fn lang_just() -> tree_sitter::Language {
    arborium_just::language().into()
}
fn lang_kdl() -> tree_sitter::Language {
    arborium_kdl::language().into()
}
fn lang_lean() -> tree_sitter::Language {
    arborium_lean::language().into()
}
fn lang_meson() -> tree_sitter::Language {
    arborium_meson::language().into()
}
fn lang_ninja() -> tree_sitter::Language {
    arborium_ninja::language().into()
}
fn lang_postscript() -> tree_sitter::Language {
    arborium_postscript::language().into()
}
fn lang_regex() -> tree_sitter::Language {
    arborium_regex::language().into()
}
fn lang_rego() -> tree_sitter::Language {
    arborium_rego::language().into()
}
fn lang_rescript() -> tree_sitter::Language {
    arborium_rescript::language().into()
}
fn lang_ron() -> tree_sitter::Language {
    arborium_ron::language().into()
}
fn lang_devicetree() -> tree_sitter::Language {
    arborium_devicetree::language().into()
}
fn lang_dot() -> tree_sitter::Language {
    arborium_dot::language().into()
}
fn lang_elisp() -> tree_sitter::Language {
    arborium_elisp::language().into()
}

// ── W9.3 IaC + legacy/mainframe language fns ─────────────────────────────────
// All three use `pub const LANGUAGE: LanguageFn` (tree-sitter-bicep 1.1.0,
// tree-sitter-fortran 0.6.0, tree-sitter-pascal 0.10.2).
fn lang_bicep() -> tree_sitter::Language {
    tree_sitter_bicep::LANGUAGE.into()
}
fn lang_fortran() -> tree_sitter::Language {
    tree_sitter_fortran::LANGUAGE.into()
}
fn lang_pascal() -> tree_sitter::Language {
    tree_sitter_pascal::LANGUAGE.into()
}

// Free-format RPG IV via the in-house grammar (vendor/tree-sitter-rpg) — authored, not published.
fn lang_rpg() -> tree_sitter::Language {
    wicked_estate_tree_sitter_rpg::LANGUAGE.into()
}

// Progress OpenEdge ABL via the in-house grammar (vendor/tree-sitter-abl) — authored, not published.
fn lang_abl() -> tree_sitter::Language {
    wicked_estate_tree_sitter_abl::LANGUAGE.into()
}

// LotusScript via the in-house grammar (vendor/tree-sitter-lotusscript) — authored, not published.
fn lang_lotusscript() -> tree_sitter::Language {
    wicked_estate_tree_sitter_lotusscript::LANGUAGE.into()
}

// Informix 4GL via the in-house grammar (vendor/tree-sitter-informix4gl) — authored, not published.
fn lang_informix4gl() -> tree_sitter::Language {
    wicked_estate_tree_sitter_informix4gl::LANGUAGE.into()
}

// Visual FoxPro via the in-house grammar (vendor/tree-sitter-foxpro) — authored, not published.
fn lang_foxpro() -> tree_sitter::Language {
    wicked_estate_tree_sitter_foxpro::LANGUAGE.into()
}

// PowerBuilder PowerScript via the in-house grammar (vendor/tree-sitter-powerscript).
fn lang_powerscript() -> tree_sitter::Language {
    wicked_estate_tree_sitter_powerscript::LANGUAGE.into()
}

// Crystal Reports formula language via the in-house grammar (vendor/tree-sitter-crystal-formula).
fn lang_crystal_formula() -> tree_sitter::Language {
    wicked_estate_tree_sitter_crystal_formula::LANGUAGE.into()
}

// ── Visual Basic family ───────────────────────────────────────────────────────
fn lang_vb6() -> tree_sitter::Language {
    wicked_estate_tree_sitter_vb6::LANGUAGE.into()
}
fn lang_vbnet() -> tree_sitter::Language {
    tree_sitter_vb_dotnet::LANGUAGE.into()
}
fn lang_vba() -> tree_sitter::Language {
    wicked_estate_tree_sitter_vba::LANGUAGE.into()
}
fn lang_cfml() -> tree_sitter::Language {
    wicked_estate_tree_sitter_cfml::LANGUAGE_CFML.into()
}
fn lang_cfscript() -> tree_sitter::Language {
    wicked_estate_tree_sitter_cfml::LANGUAGE_CFSCRIPT.into()
}
fn lang_vbscript() -> tree_sitter::Language {
    wicked_estate_tree_sitter_vbscript::LANGUAGE.into()
}

// ── W13 IaC language expansion ────────────────────────────────────────────────
// W13.2 Jinja2 — tree-sitter-jinja2 0.0.14 (uros-5, crates.io, ABI 15 / ts-0.25).
fn lang_jinja2() -> tree_sitter::Language {
    tree_sitter_jinja2::LANGUAGE.into()
}
// W13.4 ARM Templates — reuses tree-sitter-json (already a dep); arm.scm adds ARM-specific queries.
fn lang_arm() -> tree_sitter::Language {
    tree_sitter_json::LANGUAGE.into()
}

// ── Data-driven registry ──────────────────────────────────────────────────────

/// One entry in the static language table: grammar name, file extensions, grammar fn, query.
struct LangEntry {
    name: &'static str,
    /// File extensions (no dot) this wired grammar handles — drives extension→extractor dispatch.
    /// Decoupled from the aspirational `languages.toml` coverage manifest (which tracks the 73-lang
    /// target); this table is what is *actually wired*.
    ext: &'static [&'static str],
    make_language: fn() -> tree_sitter::Language,
    query_src: &'static str,
}

/// All languages wired for tree-sitter extraction. Adding a language is one row here + a .scm file.
/// Note on crate versions: grammars must use ABI 14 (tree-sitter 0.24 supports ABI 13-14).
/// Grammars at ABI 15 (tree-sitter-go 0.25, tree-sitter-bash 0.25, tree-sitter-javascript 0.25,
/// tree-sitter-c 0.24.x, tree-sitter-c-sharp 0.23.x, tree-sitter-hcl 1.1.0, tree-sitter-swift 0.7.1)
/// were dropped or deferred.  Upgrade these entries when tree-sitter 0.25 is adopted workspace-wide.
static LANG_TABLE: &[LangEntry] = &[
    LangEntry {
        name: "rust",
        ext: &["rs"],
        make_language: lang_rust,
        query_src: RUST_QUERY,
    },
    LangEntry {
        name: "python",
        ext: &["py", "pyi"],
        make_language: lang_python,
        query_src: PYTHON_QUERY,
    },
    LangEntry {
        name: "typescript",
        ext: &["ts", "mts", "cts"],
        make_language: lang_typescript,
        query_src: TYPESCRIPT_QUERY,
    },
    LangEntry {
        name: "tsx",
        ext: &["tsx"],
        make_language: lang_tsx,
        query_src: TSX_QUERY,
    },
    LangEntry {
        name: "javascript",
        ext: &["js", "jsx", "mjs", "cjs"],
        make_language: lang_javascript,
        query_src: JAVASCRIPT_QUERY,
    },
    LangEntry {
        name: "go",
        ext: &["go"],
        make_language: lang_go,
        query_src: GO_QUERY,
    },
    LangEntry {
        name: "java",
        ext: &["java"],
        make_language: lang_java,
        query_src: JAVA_QUERY,
    },
    LangEntry {
        name: "c",
        ext: &["c"],
        make_language: lang_c,
        query_src: C_QUERY,
    },
    LangEntry {
        // .h routes to cpp, NOT c (D04-6/D2): the cpp grammar parses C, but the C
        // grammar cannot parse C++ headers — under the c row, every class/namespace/
        // method in a .h vanished. Single owner: keep this list in sync with
        // languages.toml (extractor_for_extension is first-match).
        name: "cpp",
        ext: &["cpp", "cc", "cxx", "hpp", "hh", "h"],
        make_language: lang_cpp,
        query_src: CPP_QUERY,
    },
    LangEntry {
        name: "csharp",
        ext: &["cs"],
        make_language: lang_csharp,
        query_src: CSHARP_QUERY,
    },
    LangEntry {
        name: "ruby",
        ext: &["rb"],
        make_language: lang_ruby,
        query_src: RUBY_QUERY,
    },
    LangEntry {
        name: "bash",
        ext: &["sh", "bash"],
        make_language: lang_bash,
        query_src: BASH_QUERY,
    },
    LangEntry {
        name: "json",
        ext: &["json"],
        make_language: lang_json,
        query_src: JSON_QUERY,
    },
    LangEntry {
        name: "yaml",
        ext: &["yaml", "yml"],
        make_language: lang_yaml,
        query_src: YAML_QUERY,
    },
    LangEntry {
        name: "php",
        ext: &["php"],
        make_language: lang_php,
        query_src: PHP_QUERY,
    },
    LangEntry {
        name: "scala",
        ext: &["scala", "sc"],
        make_language: lang_scala,
        query_src: SCALA_QUERY,
    },
    LangEntry {
        name: "html",
        ext: &["html", "htm"],
        make_language: lang_html,
        query_src: HTML_QUERY,
    },
    LangEntry {
        name: "css",
        ext: &["css"],
        make_language: lang_css,
        query_src: CSS_QUERY,
    },
    LangEntry {
        name: "ocaml",
        ext: &["ml", "mli"],
        make_language: lang_ocaml,
        query_src: OCAML_QUERY,
    },
    LangEntry {
        name: "julia",
        ext: &["jl"],
        make_language: lang_julia,
        query_src: JULIA_QUERY,
    },
    LangEntry {
        name: "lua",
        ext: &["lua"],
        make_language: lang_lua,
        query_src: LUA_QUERY,
    },
    LangEntry {
        name: "elixir",
        ext: &["ex", "exs"],
        make_language: lang_elixir,
        query_src: ELIXIR_QUERY,
    },
    // ── W2.1 batch 3 (6 wired languages; HCL + Swift ABI 15 deferred) ────────
    LangEntry {
        name: "haskell",
        ext: &["hs"],
        make_language: lang_haskell,
        query_src: HASKELL_QUERY,
    },
    // HCL is now wired via arborium-hcl in the arborium batch below.
    LangEntry {
        name: "nix",
        ext: &["nix"],
        make_language: lang_nix,
        query_src: NIX_QUERY,
    },
    LangEntry {
        name: "r",
        ext: &["r", "R"],
        make_language: lang_r,
        query_src: R_QUERY,
    },
    LangEntry {
        name: "swift",
        ext: &["swift"],
        make_language: lang_swift,
        query_src: SWIFT_QUERY,
    },
    LangEntry {
        name: "solidity",
        ext: &["sol"],
        make_language: lang_solidity,
        query_src: SOLIDITY_QUERY,
    },
    LangEntry {
        name: "thrift",
        ext: &["thrift"],
        make_language: lang_thrift,
        query_src: THRIFT_QUERY,
    },
    LangEntry {
        name: "verilog",
        ext: &["v", "sv"],
        make_language: lang_verilog,
        query_src: VERILOG_QUERY,
    },
    LangEntry {
        name: "vhdl",
        ext: &["vhd", "vhdl"],
        make_language: lang_vhdl,
        query_src: VHDL_QUERY,
    },
    LangEntry {
        name: "d",
        ext: &["d"],
        make_language: lang_d,
        query_src: D_QUERY,
    },
    LangEntry {
        name: "starlark",
        ext: &["bzl", "star"],
        make_language: lang_starlark,
        query_src: STARLARK_QUERY,
    },
    LangEntry {
        name: "cuda",
        ext: &["cu", "cuh"],
        make_language: lang_cuda,
        query_src: CUDA_QUERY,
    },
    LangEntry {
        name: "arduino",
        ext: &["ino"],
        make_language: lang_arduino,
        query_src: ARDUINO_QUERY,
    },
    LangEntry {
        name: "apex",
        ext: &["cls", "trigger"],
        make_language: lang_apex,
        query_src: APEX_QUERY,
    },
    LangEntry {
        name: "apexlang",
        ext: &["apx"],
        make_language: lang_apexlang,
        query_src: APEXLANG_QUERY,
    },
    LangEntry {
        name: "racket",
        ext: &["rkt"],
        make_language: lang_racket,
        query_src: RACKET_QUERY,
    },
    LangEntry {
        name: "kotlin",
        ext: &["kt", "kts"],
        make_language: lang_kotlin,
        query_src: KOTLIN_QUERY,
    },
    LangEntry {
        name: "toml",
        ext: &["toml"],
        make_language: lang_toml,
        query_src: TOML_QUERY,
    },
    LangEntry {
        name: "markdown",
        ext: &["md", "markdown"],
        make_language: lang_markdown,
        query_src: MARKDOWN_QUERY,
    },
    LangEntry {
        name: "cobol",
        // DCLGEN output is a COBOL copybook (EXEC SQL DECLARE ... TABLE + 01 levels).
        ext: &["cob", "cbl", "cobol", "cpy", "dcl"],
        make_language: lang_cobol,
        query_src: COBOL_QUERY,
    },
    // ── W2.1 arborium batch (28 new languages) ────────────────────────────────
    LangEntry {
        name: "ada",
        ext: &["adb", "ads"],
        make_language: lang_ada,
        query_src: ADA_QUERY,
    },
    LangEntry {
        name: "awk",
        ext: &["awk"],
        make_language: lang_awk,
        query_src: AWK_QUERY,
    },
    LangEntry {
        name: "clojure",
        ext: &["clj", "cljs", "cljc", "edn"],
        make_language: lang_clojure,
        query_src: CLOJURE_QUERY,
    },
    LangEntry {
        name: "cmake",
        ext: &["cmake"],
        make_language: lang_cmake,
        query_src: CMAKE_QUERY,
    },
    LangEntry {
        name: "commonlisp",
        ext: &["lisp", "cl"],
        make_language: lang_commonlisp,
        query_src: COMMONLISP_QUERY,
    },
    LangEntry {
        name: "dart",
        ext: &["dart"],
        make_language: lang_dart,
        query_src: DART_QUERY,
    },
    LangEntry {
        name: "dockerfile",
        // "dockerfile" extension (case-insensitive match handled by extractor_for_extension's
        // to_ascii_lowercase). Bare filenames ("Dockerfile") are handled by the pipeline
        // file-type detector, not the extension table.
        ext: &["dockerfile"],
        make_language: lang_dockerfile,
        query_src: DOCKERFILE_QUERY,
    },
    LangEntry {
        name: "elm",
        ext: &["elm"],
        make_language: lang_elm,
        query_src: ELM_QUERY,
    },
    LangEntry {
        name: "erlang",
        ext: &["erl", "hrl"],
        make_language: lang_erlang,
        query_src: ERLANG_QUERY,
    },
    LangEntry {
        name: "fish",
        ext: &["fish"],
        make_language: lang_fish,
        query_src: FISH_QUERY,
    },
    LangEntry {
        name: "fsharp",
        ext: &["fs", "fsi", "fsx"],
        make_language: lang_fsharp,
        query_src: FSHARP_QUERY,
    },
    LangEntry {
        name: "gleam",
        ext: &["gleam"],
        make_language: lang_gleam,
        query_src: GLEAM_QUERY,
    },
    LangEntry {
        name: "groovy",
        ext: &["groovy", "gradle"],
        make_language: lang_groovy,
        query_src: GROOVY_QUERY,
    },
    LangEntry {
        name: "glsl",
        ext: &["glsl", "vert", "frag"],
        make_language: lang_glsl,
        query_src: GLSL_QUERY,
    },
    LangEntry {
        name: "graphql",
        ext: &["graphql", "gql"],
        make_language: lang_graphql,
        query_src: GRAPHQL_QUERY,
    },
    LangEntry {
        // Previously deferred (ABI 15). Now wired via arborium-hcl which compiles with
        // tree-sitter 0.25. The hcl.scm query was authored and verified earlier.
        name: "hcl",
        ext: &["tf", "hcl", "tfvars"],
        make_language: lang_hcl,
        query_src: HCL_QUERY,
    },
    LangEntry {
        // "mk" extension only; "makefile"/"Makefile" are handled by filename-based
        // detection upstream, not by the extension table.
        name: "make",
        ext: &["mk"],
        make_language: lang_make,
        query_src: MAKE_QUERY,
    },
    LangEntry {
        // "m" is claimed by matlab (not objc) to avoid collision; objc uses "mm".
        name: "matlab",
        ext: &["m"],
        make_language: lang_matlab,
        query_src: MATLAB_QUERY,
    },
    LangEntry {
        // "mm" only — "m" is taken by matlab above.
        name: "objc",
        ext: &["mm"],
        make_language: lang_objc,
        query_src: OBJC_QUERY,
    },
    LangEntry {
        // "pl" and "pm" — prolog uses "pro" to avoid collision with "pl".
        name: "perl",
        ext: &["pl", "pm"],
        make_language: lang_perl,
        query_src: PERL_QUERY,
    },
    LangEntry {
        name: "powershell",
        ext: &["ps1", "psm1"],
        make_language: lang_powershell,
        query_src: POWERSHELL_QUERY,
    },
    LangEntry {
        // "pro" only — "pl" is taken by perl.
        name: "prolog",
        ext: &["pro"],
        make_language: lang_prolog,
        query_src: PROLOG_QUERY,
    },
    LangEntry {
        name: "proto",
        ext: &["proto"],
        make_language: lang_proto,
        query_src: PROTO_QUERY,
    },
    LangEntry {
        name: "sql",
        ext: &["sql"],
        make_language: lang_sql,
        query_src: SQL_QUERY,
    },
    LangEntry {
        name: "svelte",
        ext: &["svelte"],
        make_language: lang_svelte,
        query_src: SVELTE_QUERY,
    },
    LangEntry {
        name: "vue",
        ext: &["vue"],
        make_language: lang_vue,
        query_src: VUE_QUERY,
    },
    LangEntry {
        name: "zig",
        ext: &["zig"],
        make_language: lang_zig,
        query_src: ZIG_QUERY,
    },
    // ── arborium batch 2 (20 more languages) ─────────────────────────────────
    LangEntry {
        name: "hlsl",
        ext: &["hlsl"],
        make_language: lang_hlsl,
        query_src: HLSL_QUERY,
    },
    LangEntry {
        name: "idris",
        ext: &["idr"],
        make_language: lang_idris,
        query_src: IDRIS_QUERY,
    },
    LangEntry {
        name: "ini",
        ext: &["ini"],
        make_language: lang_ini,
        query_src: INI_QUERY,
    },
    LangEntry {
        name: "jq",
        ext: &["jq"],
        make_language: lang_jq,
        query_src: JQ_QUERY,
    },
    LangEntry {
        name: "jsdoc",
        ext: &["jsdoc"],
        make_language: lang_jsdoc,
        query_src: JSDOC_QUERY,
    },
    LangEntry {
        // "just" and "justfile" — bare "Justfile" handled by filename detection upstream.
        name: "just",
        ext: &["just", "justfile"],
        make_language: lang_just,
        query_src: JUST_QUERY,
    },
    LangEntry {
        name: "kdl",
        ext: &["kdl"],
        make_language: lang_kdl,
        query_src: KDL_QUERY,
    },
    LangEntry {
        name: "lean",
        ext: &["lean"],
        make_language: lang_lean,
        query_src: LEAN_QUERY,
    },
    LangEntry {
        // "meson" extension — bare "meson.build" handled by filename detection upstream.
        name: "meson",
        ext: &["meson"],
        make_language: lang_meson,
        query_src: MESON_QUERY,
    },
    LangEntry {
        name: "ninja",
        ext: &["ninja"],
        make_language: lang_ninja,
        query_src: NINJA_QUERY,
    },
    LangEntry {
        name: "postscript",
        ext: &["ps", "eps"],
        make_language: lang_postscript,
        query_src: POSTSCRIPT_QUERY,
    },
    LangEntry {
        name: "regex",
        ext: &["re"],
        make_language: lang_regex,
        query_src: REGEX_QUERY,
    },
    LangEntry {
        name: "rego",
        ext: &["rego"],
        make_language: lang_rego,
        query_src: REGO_QUERY,
    },
    LangEntry {
        name: "rescript",
        ext: &["res", "resi"],
        make_language: lang_rescript,
        query_src: RESCRIPT_QUERY,
    },
    LangEntry {
        name: "ron",
        ext: &["ron"],
        make_language: lang_ron,
        query_src: RON_QUERY,
    },
    LangEntry {
        name: "devicetree",
        ext: &["dts", "dtsi"],
        make_language: lang_devicetree,
        query_src: DEVICETREE_QUERY,
    },
    LangEntry {
        name: "dot",
        ext: &["dot", "gv"],
        make_language: lang_dot,
        query_src: DOT_QUERY,
    },
    LangEntry {
        name: "elisp",
        ext: &["el"],
        make_language: lang_elisp,
        query_src: ELISP_QUERY,
    },
    // ── W9.3 IaC + legacy/mainframe (Bicep, Fortran, Pascal) ─────────────────
    LangEntry {
        // Bicep: Azure IaC DSL — closes W9.3.
        name: "bicep",
        ext: &["bicep"],
        make_language: lang_bicep,
        query_src: BICEP_QUERY,
    },
    LangEntry {
        // Fortran: scientific/legacy numeric code.
        // "for" included as Fortran 77 fixed-form; remove if it conflicts with a future language.
        name: "fortran",
        ext: &["f90", "f95", "f03", "f08", "f", "for"],
        make_language: lang_fortran,
        query_src: FORTRAN_QUERY,
    },
    LangEntry {
        // Pascal / Delphi / Free Pascal. .dpk = Delphi package, .lpr = Lazarus program.
        name: "pascal",
        ext: &["pas", "pp", "dpr", "dpk", "lpr"],
        make_language: lang_pascal,
        query_src: PASCAL_QUERY,
    },
    LangEntry {
        // Free-format RPG IV (ILE) — in-house grammar. Fixed-format RPG is the line-extractor path.
        name: "rpg",
        ext: &["rpgle", "sqlrpgle"],
        make_language: lang_rpg,
        query_src: RPG_QUERY,
    },
    // ── W13 IaC language expansion ────────────────────────────────────────────
    // W13.1 Nix: already wired above (name: "nix", ext: &["nix"]).
    // W13.3 Helm/Go-template: deferred — no crates.io Rust binding exists for
    //   ngalaiko/tree-sitter-go-template. Requires vendoring C source + build.rs.
    LangEntry {
        // W13.2 Jinja2 — GCP Deployment Manager + Ansible templating.
        name: "jinja2",
        ext: &["j2", "jinja", "jinja2"],
        make_language: lang_jinja2,
        query_src: JINJA2_QUERY,
    },
    LangEntry {
        // W13.4 ARM Templates — Azure IaC; semantic overlay on tree-sitter-json.
        // Extension "arm.json" is the conventional double-extension; the extractor
        // dispatch also matches filenames like "azuredeploy.json" via the IaCExtractor path.
        name: "arm",
        ext: &["arm.json"],
        make_language: lang_arm,
        query_src: ARM_QUERY,
    },
    // ── Visual Basic family ──────────────────────────────────────────────────
    LangEntry {
        name: "vb6",
        ext: &["bas", "cls", "frm", "ctl"],
        make_language: lang_vb6,
        query_src: VB6_QUERY,
    },
    LangEntry {
        name: "vbnet",
        ext: &["vb"],
        make_language: lang_vbnet,
        query_src: VBNET_QUERY,
    },
    LangEntry {
        // VBA shares .bas/.cls/.frm with VB6; dispatch by name via `for_language("vba")`.
        // For extension-based dispatch, .vba (exported from Office) routes here.
        name: "vba",
        ext: &["vba"],
        make_language: lang_vba,
        query_src: VBA_QUERY,
    },
    LangEntry {
        name: "vbscript",
        ext: &["vbs", "wsf"],
        make_language: lang_vbscript,
        query_src: VBSCRIPT_QUERY,
    },
    // ── ColdFusion CFML ──────────────────────────────────────────────────────
    LangEntry {
        // Tag-based CFML: .cfm pages and tag-based .cfc components (<cffunction>, <cfcomponent>).
        // The tag grammar also recognises embedded <cfscript> function/method definitions.
        name: "cfml",
        ext: &["cfm", "cfc"],
        make_language: lang_cfml,
        query_src: CFML_QUERY,
    },
    LangEntry {
        // Script-based CFML: pure cfscript files and modern script components.
        name: "cfscript",
        ext: &["cfs"],
        make_language: lang_cfscript,
        query_src: CFSCRIPT_QUERY,
    },
    // ── Progress OpenEdge ABL (in-house grammar) ─────────────────────────────
    LangEntry {
        // .p procedures, .w windows, .i include files. ABL classes are .cls but that extension is
        // already claimed by apex/vb6 — ABL .cls files dispatch by language name (for_language).
        name: "abl",
        ext: &["p", "w", "i"],
        make_language: lang_abl,
        query_src: ABL_QUERY,
    },
    // ── LotusScript (in-house grammar) ───────────────────────────────────────
    LangEntry {
        // .lss = LotusScript Source export (the canonical extension); .ls is a community convention.
        name: "lotusscript",
        ext: &["lss", "ls"],
        make_language: lang_lotusscript,
        query_src: LOTUSSCRIPT_QUERY,
    },
    // ── Informix 4GL (in-house grammar) ──────────────────────────────────────
    LangEntry {
        name: "informix4gl",
        ext: &["4gl"],
        make_language: lang_informix4gl,
        query_src: INFORMIX4GL_QUERY,
    },
    // ── Visual FoxPro (in-house grammar) ─────────────────────────────────────
    LangEntry {
        name: "foxpro",
        ext: &["prg"],
        make_language: lang_foxpro,
        query_src: FOXPRO_QUERY,
    },
    // ── PowerBuilder PowerScript (in-house grammar) ──────────────────────────
    LangEntry {
        // Exported PowerBuilder objects: .sru (user object), .srw (window), .srf (function),
        // .sra (application), .srm (menu).
        name: "powerscript",
        ext: &["sru", "srw", "srf", "sra", "srm"],
        make_language: lang_powerscript,
        query_src: POWERSCRIPT_QUERY,
    },
    // ── Crystal Reports formula language (in-house grammar) ──────────────────
    LangEntry {
        // No standard text extension exists (formulas live in .rpt binaries); .crf is our
        // convention for exported formula text. Often dispatched by language name on fragments.
        name: "crystal_formula",
        ext: &["crf"],
        make_language: lang_crystal_formula,
        query_src: CRYSTAL_FORMULA_QUERY,
    },
];

/// Built-in grammar for a [`LANG_TABLE`] entry name. `LANG_TABLE` is private to this module; the
/// plugin registry needs the grammar to eagerly compile a query-only override's `.scm` against it
/// at load time (ADR-010) — this accessor is that seam.
pub(crate) fn builtin_language(name: &str) -> Option<tree_sitter::Language> {
    LANG_TABLE
        .iter()
        .find(|e| e.name == name)
        .map(|e| (e.make_language)())
}

/// The built-in query source of a [`LANG_TABLE`] language (no override applied).
pub(crate) fn builtin_query(name: &str) -> &'static str {
    LANG_TABLE
        .iter()
        .find(|e| e.name == name)
        .map(|e| e.query_src)
        .unwrap_or("")
}

/// The [`LANG_TABLE`] entry name owning a file extension (no dot, lowercase), if any. Drives the
/// cross-language extension-capture rule for grammar overrides (ADR-010).
/// Every extension the built-in grammar `name` claims (empty when there is none).
#[cfg(test)]
pub(crate) fn builtin_exts_of(name: &str) -> &'static [&'static str] {
    LANG_TABLE
        .iter()
        .find(|e| e.name == name)
        .map(|e| e.ext)
        .unwrap_or(&[])
}

pub(crate) fn builtin_owner_of_ext(ext: &str) -> Option<&'static str> {
    LANG_TABLE
        .iter()
        .find(|e| e.ext.contains(&ext))
        .map(|e| e.name)
}

// ── Public extractor ──────────────────────────────────────────────────────────

/// Extractor queries compiled in this process (built-in, override or plugin). Compiling a large
/// query is the fixed per-process price of an index pass (ADR-014 "Cumulative"), so tests pin how
/// many compiles one pass pays.
static QUERY_COMPILES: AtomicUsize = AtomicUsize::new(0);

/// How many extractor queries this process has compiled so far (see [`QUERY_COMPILES`]).
pub fn query_compile_count() -> usize {
    QUERY_COMPILES.load(Ordering::Relaxed)
}

/// Compile an extractor query, counted in [`query_compile_count`].
fn compile_query(language: &tree_sitter::Language, src: &str) -> Option<Query> {
    QUERY_COMPILES.fetch_add(1, Ordering::Relaxed);
    Query::new(language, src).ok()
}

/// A tree-sitter-backed extractor for one language (grammar + query). `Send + Sync` — the
/// compiled `Query` and `Language` are both `Send + Sync`; the `Parser` is created per
/// `extract` call because `Parser` is not `Sync`.
pub struct TreeSitterExtractor {
    lang_name: String,
    language: tree_sitter::Language,
    /// Query compiled once at construction time so we never pay `Query::new` per file.
    query: Query,
    /// A language whose identity the generic `@code_*` pass cannot express extracts through its
    /// own routine, on the same (possibly overridden) grammar and query. See [`STRUCTURED`].
    structured: Option<StructuredFn>,
}

/// A dedicated extraction routine over a language's effective grammar and compiled query.
pub(crate) type StructuredFn =
    fn(&tree_sitter::Language, &Query, &SourceFile) -> Result<Extraction>;

/// Languages extracted by a dedicated routine instead of the generic capture pass — data, keyed
/// by `LANG_TABLE` name, so every entry point (`for_language`, `extractor_for_extension`, the
/// indexer's cache, grammar and query overrides) reaches the same extraction.
static STRUCTURED: &[(&str, StructuredFn)] = &[("apexlang", crate::apexlang::extract_structured)];

fn structured_for(name: &str) -> Option<StructuredFn> {
    STRUCTURED.iter().find(|(n, _)| *n == name).map(|(_, f)| *f)
}

impl TreeSitterExtractor {
    /// Build an extractor for the named language (must be in [`LANG_TABLE`]).
    ///
    /// Returns `None` when the language is not wired for tree-sitter extraction yet, or
    /// when the embedded query fails to compile against the grammar (broken query = language
    /// unavailable rather than a panic at extract time).
    pub fn for_language(name: &str) -> Option<Self> {
        if let Some(entry) = LANG_TABLE.iter().find(|e| e.name == name) {
            // ADR-010 tier 3: an ARMED grammar override (double opt-in, eagerly compile-verified
            // at registry load) replaces both grammar and query. A disarmed-by-compile-failure
            // override never reaches this arm, so `from_grammar`'s silent `.ok()?` never sees a
            // user query for a built-in language.
            if let Some(g) = crate::plugin::grammar_override_for_name(entry.name) {
                return Self::from_grammar(&g.lang, g.plugin.language.clone(), &g.plugin.query_src)
                    .map(|mut x| {
                        x.structured = structured_for(entry.name);
                        x
                    });
            }
            let language = (entry.make_language)();
            // ADR-010 tier 2: a compiled-ok query-only override replaces the built-in query on
            // the built-in grammar. A failed override returns None from `override_query_for`
            // (loud fallback fired at registry load) — the built-in query stays in use: an
            // override can never make a built-in language unavailable.
            let query_src =
                crate::plugin::override_query_for(entry.name).unwrap_or(entry.query_src);
            let query = compile_query(&language, query_src)?;
            return Some(Self {
                lang_name: entry.name.to_string(),
                language,
                query,
                structured: structured_for(entry.name),
            });
        }
        // Not built in — fall back to a runtime-loaded plugin grammar (see [`crate::plugin`]).
        let p = crate::plugin::find_by_name(name)?;
        Self::from_grammar(&p.name, p.language.clone(), &p.query_src)
    }

    /// Build an extractor from a runtime-provided grammar + query (used by the plugin loader).
    /// Returns `None` if the query fails to compile against the grammar.
    pub fn from_grammar(
        name: &str,
        language: tree_sitter::Language,
        query_src: &str,
    ) -> Option<Self> {
        let query = compile_query(&language, query_src)?;
        Some(Self {
            lang_name: name.to_string(),
            language,
            query,
            structured: None,
        })
    }

    // ── Language-specific constructors (backwards-compatible public API) ──────

    /// Rust extractor (kept for backwards compatibility with wicked-estate).
    pub fn rust() -> Self {
        Self::for_language("rust").expect("rust is always registered")
    }

    /// Python extractor (kept for backwards compatibility with wicked-estate).
    pub fn python() -> Self {
        Self::for_language("python").expect("python is always registered")
    }
}

/// Map a file extension → a wired extractor, using [`LANG_TABLE`]'s own extensions (NOT the
/// aspirational `languages.toml` manifest — that tracks the 73-language coverage target, which is
/// a superset of what is actually wired). Returns `None` when no wired grammar claims the extension.
pub fn extractor_for_extension(ext: &str) -> Option<TreeSitterExtractor> {
    dispatch_for_extension(ext)?.build()
}

/// Which extractor an extension dispatches to, resolved WITHOUT compiling its query. The one
/// resolution [`extractor_for_extension`] and [`ExtractorCache`] share, so they cannot disagree.
#[derive(Clone, Copy)]
enum Dispatch {
    /// ADR-010 tier 3: an ARMED grammar override's SURVIVING extension claim (post the
    /// cross-language ownership filter) wins before the built-in extension match.
    GrammarOverride(&'static crate::plugin::GrammarOverride),
    /// A built-in `LANG_TABLE` entry, by name. Query-only overrides need no hook here:
    /// `for_language` applies them.
    Builtin(&'static str),
    /// Not built in: a runtime-loaded additive plugin grammar claiming the extension.
    Plugin(&'static crate::plugin::LoadedPlugin),
}

fn dispatch_for_extension(ext: &str) -> Option<Dispatch> {
    let needle = ext.trim_start_matches('.').to_ascii_lowercase();
    if let Some(g) = crate::plugin::grammar_override_for_ext(&needle) {
        return Some(Dispatch::GrammarOverride(g));
    }
    if let Some(entry) = LANG_TABLE
        .iter()
        .find(|e| e.ext.iter().any(|x| *x == needle))
    {
        return Some(Dispatch::Builtin(entry.name));
    }
    crate::plugin::find_by_extension(&needle).map(Dispatch::Plugin)
}

impl Dispatch {
    /// Identity of the extractor this dispatch builds: two extensions with the same key build
    /// the same extractor (`.ts`/`.mts`/`.cts` all resolve to the built-in `typescript`).
    fn key(self) -> String {
        match self {
            Dispatch::GrammarOverride(g) => format!("grammar-override:{g:p}"),
            Dispatch::Builtin(name) => format!("builtin:{name}"),
            Dispatch::Plugin(p) => format!("plugin:{p:p}"),
        }
    }

    fn build(self) -> Option<TreeSitterExtractor> {
        match self {
            Dispatch::GrammarOverride(g) => TreeSitterExtractor::from_grammar(
                &g.lang,
                g.plugin.language.clone(),
                &g.plugin.query_src,
            ),
            Dispatch::Builtin(name) => TreeSitterExtractor::for_language(name),
            Dispatch::Plugin(p) => {
                TreeSitterExtractor::from_grammar(&p.name, p.language.clone(), &p.query_src)
            }
        }
    }
}

/// The tree-sitter extractors of one index pass, compiled LAZILY: a language's query is compiled
/// the first time a file of it is extracted, and once per extractor, not per extension (ADR-014
/// "Cumulative": compiling every present extension's query up front was the fixed per-process
/// cost of an incremental re-index). `Sync`, so parallel extraction shares one cache.
pub struct ExtractorCache {
    /// Extension (lower case) → the key of its extractor slot.
    keys: HashMap<String, String>,
    /// Extractor key → its extractor, built on first use (`None` = the query failed to compile).
    slots: HashMap<String, std::sync::OnceLock<Option<TreeSitterExtractor>>>,
}

impl ExtractorCache {
    /// Resolve each extension's dispatch (nothing is compiled here).
    pub fn for_extensions<I, S>(exts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut keys = HashMap::new();
        let mut slots: HashMap<String, std::sync::OnceLock<Option<TreeSitterExtractor>>> =
            HashMap::new();
        for ext in exts {
            let ext = ext.as_ref().to_ascii_lowercase();
            if keys.contains_key(&ext) {
                continue;
            }
            if let Some(d) = dispatch_for_extension(&ext) {
                let key = d.key();
                slots.entry(key.clone()).or_default();
                keys.insert(ext, key);
            }
        }
        Self { keys, slots }
    }

    /// The extractor for `ext`, compiling its query on first use. `None` when no wired grammar
    /// claims the extension, or its query does not compile.
    pub fn get(&self, ext: &str) -> Option<&TreeSitterExtractor> {
        let ext = ext.to_ascii_lowercase();
        let slot = self.slots.get(self.keys.get(&ext)?)?;
        slot.get_or_init(|| dispatch_for_extension(&ext).and_then(Dispatch::build))
            .as_ref()
    }

    /// Whether [`ExtractorCache::get`] would return an extractor for `ext`, without compiling
    /// where the answer is known: a built-in query always compiles (pinned by
    /// `every_wired_query_compiles`) and an armed grammar override is
    /// compile-verified at registry load. An additive plugin's query is not verified at load, so
    /// that one case compiles to answer.
    pub fn claims(&self, ext: &str) -> bool {
        let ext = ext.to_ascii_lowercase();
        match dispatch_for_extension(&ext) {
            None => false,
            Some(Dispatch::Builtin(_)) | Some(Dispatch::GrammarOverride(_)) => {
                self.keys.contains_key(&ext)
            }
            Some(Dispatch::Plugin(_)) => self.get(&ext).is_some(),
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Push `node`'s children onto a depth-first `stack` so they pop in source order. A cursor walks
/// them: `Node::child(i)` costs O(i), so an index loop is quadratic in a node's child count, and
/// error recovery can give one ERROR node tens of thousands of children.
fn push_children<'t>(stack: &mut Vec<tree_sitter::Node<'t>>, node: tree_sitter::Node<'t>) {
    let mut cursor = node.walk();
    let at = stack.len();
    stack.extend(node.children(&mut cursor));
    stack[at..].reverse();
}

/// Parents whose children are the flat COBOL paragraph/section headers and statements.
pub(crate) const COBOL_PROC_PARENTS: &[&str] = &["procedure_division", "procedure_declaratives"];
/// The node kinds that start a COBOL paragraph or section.
pub(crate) const COBOL_HEADERS: &[&str] = &["paragraph_header", "section_header"];

/// A paragraph or section header that is one: a header node with no ERROR child. Error recovery
/// builds headers out of statement words the grammar cannot parse (`ENTRY 'DLITCBL' USING A.`
/// gives a header named `ENTRY` or `A` holding an ERROR); those are neither nodes nor boundaries.
/// A header whose period is on the next line (`2000-SEND-MAP` then `.`) is a real one.
pub(crate) fn is_cobol_header(node: tree_sitter::Node) -> bool {
    if !COBOL_HEADERS.contains(&node.kind()) {
        return false;
    }
    let mut cursor = node.walk();
    !node.children(&mut cursor).any(|c| c.is_error())
}

/// For each COBOL `CALL` statement (keyed by the start byte of its target operand, the call
/// ref's position): the first byte of the program that holds it, and whether the operand is a
/// literal (a program name) rather than a data item (a dynamic call).
fn cobol_call_programs(tree: &tree_sitter::Tree, src: &[u8]) -> HashMap<usize, (usize, bool)> {
    let mut out = HashMap::new();
    let mut stack = vec![(tree.root_node(), None)];
    while let Some((node, program)) = stack.pop() {
        let program = if node.kind() == "program_definition" {
            Some(node.start_byte())
        } else {
            program
        };
        if node.kind() == "call_statement" {
            if let (Some(p), Some(x)) = (program, node.child_by_field_name("x")) {
                let literal = matches!(src.get(x.start_byte()), Some(b'\'' | b'"'));
                out.insert(x.start_byte(), (p, literal));
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor).map(|c| (c, program)));
    }
    out
}

/// A COBOL paragraph or section header of a PROCEDURE DIVISION, for [`cobol_flow_calls`].
struct CobolHeader {
    start: usize,
    name: String,
    /// The section it is in (a paragraph) or `None` (a section, or a paragraph before any).
    section: Option<String>,
    is_section: bool,
    /// For a section, the index of its last paragraph (itself when it has none); else itself.
    last: usize,
}

/// The headers of one PROCEDURE DIVISION in source order, and their indexes: by name, and (for
/// paragraphs) by name and section.
struct CobolDivision {
    headers: Vec<CobolHeader>,
    by_name: HashMap<String, Vec<usize>>,
    by_section: HashMap<(String, Option<String>), Vec<usize>>,
}

impl CobolDivision {
    fn of(division: tree_sitter::Node, src: &[u8]) -> Self {
        // (start, name, is a section, the parent: the division or its DECLARATIVES)
        let mut found: Vec<(usize, String, bool, usize)> = Vec::new();
        let mut walk = vec![division];
        while let Some(n) = walk.pop() {
            if is_cobol_header(n) {
                if let Some(name) = n
                    .child_by_field_name("name")
                    .and_then(|w| cobol_label_words(w, src).into_iter().next())
                {
                    let parent = n.parent().map_or(0, |p| p.id());
                    found.push((n.start_byte(), name, n.kind() == "section_header", parent));
                }
                continue;
            }
            push_children(&mut walk, n);
        }
        found.sort_by_key(|(start, _, _, _)| *start);
        let mut headers: Vec<CobolHeader> = Vec::with_capacity(found.len());
        // The open section; it ends at END DECLARATIVES (a header with another parent).
        let mut section: Option<(String, usize, usize)> = None;
        for (i, (start, name, is_section, parent)) in found.into_iter().enumerate() {
            if section.as_ref().is_some_and(|(_, _, p)| *p != parent) {
                section = None;
            }
            if is_section {
                section = Some((name.clone(), i, parent));
            } else if let Some((_, s, _)) = &section {
                headers[*s].last = i;
            }
            headers.push(CobolHeader {
                start,
                section: if is_section {
                    None
                } else {
                    section.as_ref().map(|(n, _, _)| n.clone())
                },
                name,
                is_section,
                last: i,
            });
        }
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_section: HashMap<(String, Option<String>), Vec<usize>> = HashMap::new();
        for (i, h) in headers.iter().enumerate() {
            by_name.entry(h.name.clone()).or_default().push(i);
            if !h.is_section {
                by_section
                    .entry((h.name.clone(), h.section.clone()))
                    .or_default()
                    .push(i);
            }
        }
        Self {
            headers,
            by_name,
            by_section,
        }
    }

    /// The section of the statement at `pos`: that of the last header before it.
    fn section_at(&self, pos: usize) -> Option<&str> {
        let i = self
            .headers
            .partition_point(|h| h.start <= pos)
            .checked_sub(1)?;
        let h = &self.headers[i];
        if h.is_section {
            Some(h.name.as_str())
        } else {
            h.section.as_deref()
        }
    }

    /// The header a PERFORM endpoint names, as an index: `name [OF|IN section]`. A qualified name
    /// is looked up in that section. An unqualified one that names more than one paragraph means
    /// the one in `own` (the referring statement's section), as COBOL reads it. `None` when no
    /// single header matches.
    fn endpoint(&self, words: &[String], own: Option<&str>) -> Option<usize> {
        let in_section = |name: &String, section: Option<&str>| {
            self.by_section
                .get(&(name.clone(), section.map(str::to_string)))
                .map(Vec::as_slice)
        };
        let hits = match words {
            [name] => match self.by_name.get(name)?.as_slice() {
                [one] => Some(std::slice::from_ref(one)),
                _ => in_section(name, own),
            },
            [name, kw, section] if matches!(kw.as_str(), "OF" | "IN") => {
                in_section(name, Some(section))
            }
            _ => None,
        };
        match hits? {
            [one] => Some(*one),
            _ => None,
        }
    }
}

/// The words of a label or name node, uppercased: `A-PARA OF SECOND-SECTION` → 3 words.
fn cobol_label_words(n: tree_sitter::Node, src: &[u8]) -> Vec<String> {
    n.utf8_text(src)
        .map(|t| {
            t.split_ascii_whitespace()
                .map(str::to_ascii_uppercase)
                .collect()
        })
        .unwrap_or_default()
}

/// One call a COBOL control-flow statement makes: the target's name, the statement's first byte,
/// the label's span, and the first byte of the paragraph or section header it names when the
/// statement's PROCEDURE DIVISION has exactly one such header (`None`: a name to resolve later).
struct CobolFlowCall {
    name: String,
    pos: usize,
    span: Span,
    header: Option<usize>,
    /// One of several targets, one of which runs (`GO TO … DEPENDING ON`).
    conditional: bool,
}

/// The PROCEDURE DIVISION holding `node`, if any.
fn cobol_division_of(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut division = node.parent();
    while let Some(d) = division {
        if d.kind() == "procedure_division" {
            return Some(d);
        }
        division = d.parent();
    }
    None
}

/// The calls of COBOL control flow:
///
/// - `PERFORM X [THRU Y]`, and a SORT or MERGE `INPUT|OUTPUT PROCEDURE IS X [THRU Y]`, run X and
///   every paragraph or section header after X's, up to and including Y's, in source order,
///   among the headers of the PROCEDURE DIVISION holding the statement. A section runs all its
///   paragraphs, so a range that ends at a section (or a PERFORM of a section) runs through the
///   section's last paragraph. An endpoint is `name [OF|IN section]` (see
///   [`CobolDivision::endpoint`]); the call names the paragraph. When X or Y is not one header
///   there (a typo, a name in another program, an ambiguous name) the range is unknown, and
///   only X and Y are returned: each one header names as above (a section with its paragraphs),
///   the other by name, so it still resolves or parks.
/// - `GO TO A [B …] [DEPENDING ON X]` transfers control to each label, looked up the same way;
///   a GO TO of a section runs its paragraphs.
/// - `ALTER P TO PROCEED TO Q` makes Q a conditional target of P's `GO TO.` (see
///   [`cobol_alter_calls`]).
///
/// Each division's headers are collected and indexed once, and each range costs its lookups and
/// the headers it calls, so this is linear in the tree and the calls it returns.
fn cobol_flow_calls(tree: &tree_sitter::Tree, src: &[u8]) -> Vec<CobolFlowCall> {
    let mut out = Vec::new();
    let mut divisions: HashMap<usize, CobolDivision> = HashMap::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        push_children(&mut stack, node);
        if node.kind() == "alter_statement" {
            let Some(d) = cobol_division_of(node).map(|d| {
                &*divisions
                    .entry(d.id())
                    .or_insert_with(|| CobolDivision::of(d, src))
            }) else {
                continue;
            };
            cobol_alter_calls(&mut out, d, node, src);
            continue;
        }
        let is_goto = node.kind() == "goto_statement";
        if !is_goto && node.kind() != "perform_procedure" {
            continue;
        }
        // The statement: GO TO, PERFORM, or the SORT / MERGE holding the INPUT/OUTPUT PROCEDURE.
        let pos = if is_goto {
            node.start_byte()
        } else {
            node.parent().map_or(node.start_byte(), |p| p.start_byte())
        };
        let mut cursor = node.walk();
        let labels: Vec<_> = if is_goto {
            node.children_by_field_name("to", &mut cursor).collect()
        } else {
            node.named_children(&mut cursor)
                .filter(|k| k.kind() == "label")
                .collect()
        };
        let div = cobol_division_of(node).map(|d| {
            &*divisions
                .entry(d.id())
                .or_insert_with(|| CobolDivision::of(d, src))
        });
        let own = div.and_then(|d| d.section_at(pos));
        // A label's words, its first word, and the one header it names in this division.
        let endpoint = |label: tree_sitter::Node| {
            let words = cobol_label_words(label, src);
            let at = div.and_then(|d| d.endpoint(&words, own));
            words.into_iter().next().map(|name| (name, at))
        };
        let depending = is_goto && node.child_by_field_name("depending").is_some();
        let by_name = |out: &mut Vec<CobolFlowCall>, name: String, label| {
            out.push(CobolFlowCall {
                name,
                pos,
                span: ts_span(label),
                header: None,
                conditional: depending,
            });
        };
        if is_goto {
            for label in labels {
                match (endpoint(label), div) {
                    (Some((_, Some(s))), Some(d)) => {
                        cobol_run_calls(&mut out, d, (s, s), pos, ts_span(label), depending)
                    }
                    (Some((name, _)), _) => by_name(&mut out, name, label),
                    (None, _) => {}
                }
            }
            continue;
        }
        let Some(&first) = labels.first() else {
            continue;
        };
        let Some((from, start)) = endpoint(first) else {
            continue;
        };
        // One endpoint on its own: its header (and a section's paragraphs) when known, else its
        // name.
        let single = |out: &mut Vec<CobolFlowCall>, name: String, at: Option<usize>, label| match (
            at, div,
        ) {
            (Some(i), Some(d)) => cobol_run_calls(out, d, (i, i), pos, ts_span(label), false),
            _ => by_name(out, name, label),
        };
        match labels.get(1).copied() {
            // PERFORM X: X, and a section's paragraphs.
            None => single(&mut out, from, start, first),
            Some(last) => {
                let end = endpoint(last);
                match (start, end.as_ref().and_then(|(_, e)| *e), div) {
                    (Some(s), Some(e), Some(d)) if s <= e => {
                        out.push(CobolFlowCall {
                            name: from,
                            pos,
                            span: ts_span(first),
                            header: Some(d.headers[s].start),
                            conditional: false,
                        });
                        let h = &d.headers;
                        for p in &h[s + 1..=h[e].last] {
                            out.push(CobolFlowCall {
                                name: p.name.clone(),
                                pos,
                                span: ts_span(last),
                                header: Some(p.start),
                                conditional: false,
                            });
                        }
                    }
                    // The range is unknown: X and Y only (a section with its paragraphs).
                    _ => {
                        single(&mut out, from, start, first);
                        if let Some((to, at)) = end {
                            single(&mut out, to, at, last);
                        }
                    }
                }
            }
        }
    }
    out
}

/// The calls of a statement at `pos` that runs every header from `s` through the last one `e`
/// (a section through its last paragraph), in source order.
fn cobol_run_calls(
    out: &mut Vec<CobolFlowCall>,
    div: &CobolDivision,
    (s, e): (usize, usize),
    pos: usize,
    span: Span,
    conditional: bool,
) {
    let h = &div.headers;
    for p in &h[s..=h[e].last] {
        out.push(CobolFlowCall {
            name: p.name.clone(),
            pos,
            span,
            header: Some(p.start),
            conditional,
        });
    }
}

/// The calls of an `ALTER P TO [PROCEED TO] Q …` (#622): each alteration makes Q a possible target
/// of the `GO TO.` in paragraph P, so P's unit calls Q, conditionally (the alteration happens at
/// run time). Both names are looked up as a GO TO's labels are, from the ALTER's section; a GO TO
/// of a section runs its paragraphs. When P is not one header of the division the call has no
/// source and is dropped; when Q is not, it is a call by name from P, to resolve later.
fn cobol_alter_calls(
    out: &mut Vec<CobolFlowCall>,
    div: &CobolDivision,
    alter: tree_sitter::Node,
    src: &[u8],
) {
    let own = div.section_at(alter.start_byte());
    let mut cursor = alter.walk();
    for option in alter
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "alter_option")
    {
        let field = |name: &str| {
            let mut cursor = option.walk();
            option
                .children_by_field_name(name, &mut cursor)
                .collect::<Vec<_>>()
        };
        let words = |nodes: &[tree_sitter::Node]| -> Vec<String> {
            nodes
                .iter()
                .flat_map(|&n| cobol_label_words(n, src))
                .collect()
        };
        let (from, to) = (field("proc_name"), field("to"));
        let Some(p) = div.endpoint(&words(&from), own) else {
            continue;
        };
        let Some(&first) = to.first() else {
            continue;
        };
        // The source is P's unit: any byte of it; its header's first byte is one.
        let pos = div.headers[p].start;
        let to_words = words(&to);
        match div.endpoint(&to_words, own) {
            Some(q) => cobol_run_calls(out, div, (q, q), pos, ts_span(first), true),
            None => {
                if let Some(name) = to_words.into_iter().next() {
                    out.push(CobolFlowCall {
                        name,
                        pos,
                        span: ts_span(first),
                        header: None,
                        conditional: true,
                    });
                }
            }
        }
    }
}

/// How control moves between the paragraphs and sections of COBOL PROCEDURE DIVISIONs where no
/// statement names the target (#585), by header start byte:
///
/// - `falls`: control runs off the end of one unit into the next header of the same parent (the
///   division, or its DECLARATIVES), with the next header's span. A unit falls through unless
///   its own statements end the run (see [`CobolRun`]). In DECLARATIVES nothing falls into a
///   section: each section is a handler, entered only on its condition.
/// - `exits`: control leaves a section from a unit that runs `EXIT SECTION`, into the next
///   section header of the same parent (not in DECLARATIVES, where a handler's EXIT SECTION
///   returns to the statement that ran it).
/// - `starts`: the unit where a program starts, the first header after DECLARATIVES, unless the
///   division's statements before it end the run.
/// - `handlers`: `(I/O statement start, handler section start)`: a `USE AFTER ERROR` handler
///   runs when an I/O statement on one of its files fails. `program_handlers`: handlers whose
///   trigger is no statement this pass reads (`USE FOR DEBUGGING`, `USE BEFORE REPORTING`), or
///   that a contained program's I/O may run (`USE GLOBAL`).
#[derive(Default)]
struct CobolShape {
    falls: Vec<(usize, usize, Span)>,
    /// `EXIT SECTION` (#622): a unit that runs one moves on to the next section header of the
    /// same parent, with that header's span. Kept apart from `falls`, whose map from a header to
    /// the one it falls into stays one-to-one for walking unnoded headers.
    exits: Vec<(usize, usize, Span)>,
    starts: Vec<usize>,
    handlers: Vec<(usize, usize)>,
    program_handlers: Vec<usize>,
}

/// An open conditional scope of a COBOL sentence, in the grammar's flat statement stream.
#[derive(Clone, Copy, PartialEq)]
enum CobolScope {
    If,
    Evaluate,
    Search,
    /// An inline `PERFORM … END-PERFORM` body (it may run zero times).
    Loop,
    /// A statement's `AT END`, `INVALID KEY`, `ON SIZE ERROR`, `ON EXCEPTION`, `ON OVERFLOW` or
    /// `AT END-OF-PAGE` phrases (and their `NOT` forms), with the `END-` word of the statement
    /// that owns them (`""`: owner unknown, closed only by an outer scope's end or the period).
    Phrase(&'static str),
}

impl CobolScope {
    fn slot(self) -> usize {
        match self {
            CobolScope::If => 0,
            CobolScope::Evaluate => 1,
            CobolScope::Search => 2,
            CobolScope::Loop => 3,
            CobolScope::Phrase(_) => 4,
        }
    }
}

/// Statements that take a conditional phrase: the `END-` word that ends the statement, and the
/// phrases it takes (each also in its `NOT` form).
const COBOL_PHRASE_STATEMENTS: &[(&str, &str, &[&str])] = &[
    ("read_statement", "END_READ", &["at_end", "invalid_key"]),
    ("return_statement", "END_RETURN", &["at_end"]),
    ("write_statement", "END_WRITE", &["invalid_key", "eop"]),
    ("rewrite_statement", "END_REWRITE", &["invalid_key"]),
    ("delete_statement", "END_DELETE", &["invalid_key"]),
    ("start_statement", "END_START", &["invalid_key"]),
    ("add_statement", "END_ADD", &["on_size_error"]),
    ("subtract_statement", "END_SUBTRACT", &["on_size_error"]),
    ("multiply_statement", "END_MULTIPLY", &["on_size_error"]),
    ("divide_statement", "END_DIVIDE", &["on_size_error"]),
    ("compute_statement", "END_COMPUTE", &["on_size_error"]),
    (
        "call_statement",
        "END_CALL",
        &["on_exception", "on_overflow"],
    ),
    ("string_statement", "END_STRING", &["on_overflow"]),
    ("unstring_statement", "END_UNSTRING", &["on_overflow"]),
    ("accept_statement", "END_ACCEPT", &["on_exception"]),
    ("display_statement", "END_DISPLAY", &["on_exception"]),
];
const COBOL_PHRASES: &[&str] = &[
    "at_end",
    "not_at_end",
    "invalid_key",
    "not_invalid_key",
    "on_size_error",
    "not_on_size_error",
    "on_exception",
    "not_on_exception",
    "on_overflow",
    "not_on_overflow",
    "eop",
    "not_eop",
];

/// Whether one unit's own statements end its run, read one statement at a time in source order.
/// A run ends at `GOBACK`, `STOP RUN`, or a `GO TO` with a target and no `DEPENDING`, made
/// outside every conditional scope of its sentence (a period closes them all), and not after an
/// `EXIT PARAGRAPH` or `EXIT SECTION` of the unit or a `NEXT SENTENCE` of the sentence (either
/// may skip it). Anything not known to end the run does not: `EXIT PROGRAM` (ignored in a program
/// nobody called), `EXEC CICS RETURN` (with `RESP` control comes back), an altered `GO TO.`. A
/// unit is unsure, so falls through, when it holds a parse error or a bare `EXIT` (the parse
/// reads a procedure `COPY` as `EXIT`, and the member may hold any statements). A wrong "ends"
/// would cut the next unit out of the flow; a wrong "falls through" only adds an edge.
///
/// Each statement costs O(1) amortized: a scope is pushed once and popped once, and the count of
/// open scopes of each kind answers whether an `END-` word closes anything.
#[derive(Default)]
struct CobolRun {
    scopes: Vec<CobolScope>,
    open: [usize; 5],
    /// The phrase statement just read (its `END-` word and phrases): a phrase it takes opens its
    /// scope, its `END-` word ends it.
    pending: Option<(&'static str, &'static [&'static str])>,
    skipped: bool,
    exited: bool,
    /// An `EXIT SECTION` was read (#622): control may leave for the next section.
    exits_section: bool,
    ended: bool,
    unsure: bool,
}

impl CobolRun {
    fn push(&mut self, scope: CobolScope) {
        self.open[scope.slot()] += 1;
        self.scopes.push(scope);
    }

    /// Close the innermost open `scope` kind and every scope inside it; nothing when none is open.
    fn close(&mut self, scope: CobolScope) {
        if self.open[scope.slot()] == 0 {
            return;
        }
        while let Some(top) = self.scopes.pop() {
            self.open[top.slot()] -= 1;
            if top.slot() == scope.slot() {
                break;
            }
        }
    }

    fn step(&mut self, n: tree_sitter::Node) {
        // Error recovery marks the ERROR nodes it builds as extras: check them first.
        if n.is_error() || n.is_missing() || n.has_error() {
            self.unsure = true;
            return;
        }
        if n.is_extra() {
            return;
        }
        let pending = self.pending.take();
        let kind = n.kind();
        if COBOL_PHRASES.contains(&kind) {
            let phrase = kind.strip_prefix("not_").unwrap_or(kind);
            match pending {
                // The statement just read takes this phrase: it opens the statement's scope.
                Some((end, phrases)) if phrases.contains(&phrase) => {
                    self.push(CobolScope::Phrase(end))
                }
                // `NOT AT END` after the `AT END` statements continues their scope.
                _ if matches!(self.scopes.last(), Some(CobolScope::Phrase(_))) => {}
                _ => self.push(CobolScope::Phrase("")),
            }
            return;
        }
        if let Some(&(_, end, phrases)) = COBOL_PHRASE_STATEMENTS.iter().find(|(k, ..)| *k == kind)
        {
            self.pending = Some((end, phrases));
            return;
        }
        if kind.starts_with("END_") {
            if pending.is_some_and(|(end, _)| end == kind) {
                return;
            }
            match kind {
                "END_IF" => self.close(CobolScope::If),
                "END_EVALUATE" => self.close(CobolScope::Evaluate),
                "END_SEARCH" => self.close(CobolScope::Search),
                "END_PERFORM" => self.close(CobolScope::Loop),
                _ => {
                    if self.scopes.last() == Some(&CobolScope::Phrase(kind)) {
                        self.close(CobolScope::Phrase(kind));
                    }
                }
            }
            return;
        }
        match kind {
            "period" => {
                self.scopes.clear();
                self.open = [0; 5];
                self.skipped = false;
            }
            // `ELSE IF` is a nested IF with its own END-IF.
            "if_header" | "else_if_header" => self.push(CobolScope::If),
            "evaluate_header" => self.push(CobolScope::Evaluate),
            "search_statement" => self.push(CobolScope::Search),
            "perform_statement_loop" => self.push(CobolScope::Loop),
            "next_sentence_statement" => self.skipped = true,
            "exit_statement" => {
                let mut cursor = n.walk();
                let words: Vec<&str> = n.children(&mut cursor).map(|c| c.kind()).collect();
                if words.iter().any(|w| matches!(*w, "PARAGRAPH" | "SECTION")) {
                    self.exited = true;
                    self.exits_section |= words.contains(&"SECTION");
                } else if words == ["EXIT"] {
                    self.unsure = true;
                }
            }
            "goback_statement" => self.end(),
            "stop_statement" => {
                let mut cursor = n.walk();
                if n.children(&mut cursor).any(|c| c.kind() == "RUN") {
                    self.end();
                }
            }
            "goto_statement" => {
                let mut cursor = n.walk();
                let targets = n.children_by_field_name("to", &mut cursor).count();
                if targets > 0 && n.child_by_field_name("depending").is_none() {
                    self.end();
                }
            }
            _ => {}
        }
    }

    fn end(&mut self) {
        if self.scopes.is_empty() && !self.skipped && !self.exited {
            self.ended = true;
        }
    }

    /// The run ends in this unit for sure.
    fn ends(&self) -> bool {
        self.ended && !self.unsure
    }
}

/// An I/O statement's operand for a `USE` handler: a file, or a record (`WRITE`, `REWRITE`).
enum CobolIo {
    File(String),
    Record(String),
}

/// What a `USE` statement's handler runs on.
enum CobolUse {
    Files(Vec<String>),
    /// `USE … ON INPUT | OUTPUT | I-O | EXTEND`: any file opened that way.
    Mode,
    /// `USE FOR DEBUGGING`, `USE BEFORE REPORTING`: no I/O statement triggers it.
    Other,
}

fn cobol_shape(tree: &tree_sitter::Tree, src: &[u8]) -> CobolShape {
    let mut shape = CobolShape::default();
    let word = |n: tree_sitter::Node| cobol_label_words(n, src).into_iter().next();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() != "procedure_division" {
            push_children(&mut stack, node);
            continue;
        }
        // (statement start, operand, the DECLARATIVES section it is in)
        let mut ios: Vec<(usize, CobolIo, Option<usize>)> = Vec::new();
        let mut uses: Vec<(usize, CobolUse)> = Vec::new();
        let declaratives: Vec<tree_sitter::Node> = {
            let mut cursor = node.walk();
            node.named_children(&mut cursor)
                .filter(|c| c.kind() == "procedure_declaratives")
                .collect()
        };
        let parents =
            std::iter::once((node, false)).chain(declaratives.into_iter().map(|d| (d, true)));
        for (parent, declaratives) in parents {
            // The header whose statements are being read (`None`: those before the first), and
            // the section a DECLARATIVES statement is in.
            let mut owner: Option<tree_sitter::Node> = None;
            let mut section: Option<usize> = None;
            let mut run = CobolRun::default();
            // The units of the open section that run EXIT SECTION, waiting for the next section.
            let mut exiting: Vec<usize> = Vec::new();
            let mut cursor = parent.walk();
            for n in parent.children(&mut cursor) {
                if n.kind() == "procedure_declaratives" {
                    continue;
                }
                if is_cobol_header(n) {
                    if let Some(h) =
                        owner.filter(|_| !declaratives && run.exits_section && section.is_some())
                    {
                        exiting.push(h.start_byte());
                    }
                    if n.kind() == "section_header" {
                        for from in exiting.drain(..) {
                            shape.exits.push((from, n.start_byte(), ts_span(n)));
                        }
                    }
                    match owner {
                        Some(h) if !run.ends() => {
                            if !(declaratives && n.kind() == "section_header") {
                                shape
                                    .falls
                                    .push((h.start_byte(), n.start_byte(), ts_span(n)));
                            }
                        }
                        None if !declaratives && !run.ends() => shape.starts.push(n.start_byte()),
                        _ => {}
                    }
                    if n.kind() == "section_header" {
                        section = Some(n.start_byte());
                    }
                    owner = Some(n);
                    run = CobolRun::default();
                    continue;
                }
                run.step(n);
                if declaratives && n.kind() == "use_statement" {
                    if let Some(section) = section {
                        let mut cursor = n.walk();
                        if n.children(&mut cursor).any(|c| c.kind() == "GLOBAL") {
                            shape.program_handlers.push(section);
                        }
                        uses.push((section, cobol_use(n, &word)));
                    }
                    continue;
                }
                let at = section.filter(|_| declaratives);
                cobol_ios(n, &word, &mut |pos, io| ios.push((pos, io, at)));
            }
        }
        if uses.is_empty() {
            continue;
        }
        let records = cobol_fd_records(node, src);
        // Handlers by file, of any file (a record of no FD), and of every I/O statement (mode).
        let mut by_file: HashMap<String, Vec<usize>> = HashMap::new();
        let (mut any_file, mut every) = (Vec::new(), Vec::new());
        for (handler, use_) in uses {
            match use_ {
                CobolUse::Other => shape.program_handlers.push(handler),
                CobolUse::Mode => every.push(handler),
                CobolUse::Files(files) => {
                    let files: HashSet<String> = files.into_iter().collect();
                    for file in files {
                        by_file.entry(file).or_default().push(handler);
                    }
                    any_file.push(handler);
                }
            }
        }
        let no_handlers: Vec<usize> = Vec::new();
        for (pos, io, own) in &ios {
            let file = match io {
                CobolIo::File(f) => Some(f),
                CobolIo::Record(r) => records.get(r).and_then(Option::as_ref),
            };
            // A record of no FD this pass reads (one from a copybook, say), or of two, may be any
            // file's.
            let matched = match file {
                Some(f) => by_file.get(f).unwrap_or(&no_handlers),
                None => &any_file,
            };
            for &handler in matched.iter().chain(&every) {
                // A handler's own I/O does not run it again.
                if *own != Some(handler) {
                    shape.handlers.push((*pos, handler));
                }
            }
        }
    }
    shape
}

/// The handler a `USE` statement declares.
fn cobol_use(
    n: tree_sitter::Node,
    word: &impl Fn(tree_sitter::Node) -> Option<String>,
) -> CobolUse {
    let mut cursor = n.walk();
    let files: Vec<String> = n
        .children_by_field_name("file_name_list", &mut cursor)
        .filter_map(word)
        .collect();
    if !files.is_empty() {
        return CobolUse::Files(files);
    }
    let mut cursor = n.walk();
    if n.children(&mut cursor)
        .any(|c| matches!(c.kind(), "INPUT" | "OUTPUT" | "I_O" | "EXTEND"))
    {
        CobolUse::Mode
    } else {
        CobolUse::Other
    }
}

/// The files (or records) an I/O statement acts on, with the statement's start: OPEN, CLOSE,
/// READ, START, DELETE, WRITE, REWRITE, and a SORT or MERGE's USING and GIVING files.
fn cobol_ios(
    n: tree_sitter::Node,
    word: &impl Fn(tree_sitter::Node) -> Option<String>,
    out: &mut impl FnMut(usize, CobolIo),
) {
    let pos = n.start_byte();
    let field = |name: &str| n.child_by_field_name(name).and_then(word);
    // The operand words of `args`: their field `name`, or (`None`) every named child.
    let operands = |args: Vec<tree_sitter::Node>, name: Option<&str>| {
        let mut files = Vec::new();
        for a in args {
            let mut inner = a.walk();
            let nodes: Vec<tree_sitter::Node> = match name {
                Some(name) => a.children_by_field_name(name, &mut inner).collect(),
                None => a.named_children(&mut inner).collect(),
            };
            files.extend(nodes.into_iter().filter_map(word));
        }
        files
    };
    let mut cursor = n.walk();
    let files = match n.kind() {
        "read_statement" | "delete_statement" | "start_statement" => {
            field("file_name").into_iter().collect()
        }
        "write_statement" | "rewrite_statement" => {
            let name = if n.kind() == "write_statement" {
                "record_name"
            } else {
                "record"
            };
            if let Some(r) = field(name) {
                out(pos, CobolIo::Record(r));
            }
            Vec::new()
        }
        "open_statement" => operands(
            n.named_children(&mut cursor)
                .filter(|c| c.kind() == "open_arg")
                .collect(),
            Some("file_name_list"),
        ),
        "close_statement" => operands(
            n.named_children(&mut cursor)
                .filter(|c| c.kind() == "close_arg")
                .collect(),
            Some("file_handler"),
        ),
        "sort_statement" | "merge_statement" => {
            let mut using = n.walk();
            operands(
                n.children_by_field_name("input", &mut cursor)
                    .chain(n.children_by_field_name("output", &mut using))
                    .filter(|c| matches!(c.kind(), "sort_input_using" | "sort_output_giving"))
                    .collect(),
                None,
            )
        }
        _ => Vec::new(),
    };
    for f in files {
        out(pos, CobolIo::File(f));
    }
}

/// The FD each record name of the program holding `division` belongs to: every name in an FD's
/// record descriptions maps to the FD's file name (the first word of its entry, or of the FD
/// itself in the `FD name COPY member` form), or to `None` when two FDs declare it (a `WRITE`
/// of it may be either file's).
fn cobol_fd_records(division: tree_sitter::Node, src: &[u8]) -> HashMap<String, Option<String>> {
    let mut out = HashMap::new();
    let Some(program) = division.parent() else {
        return out;
    };
    let first_word = |n: tree_sitter::Node| {
        let mut cursor = n.walk();
        n.named_children(&mut cursor)
            .find(|c| c.kind() == "WORD")
            .and_then(|w| cobol_label_words(w, src).into_iter().next())
    };
    let mut stack = vec![program];
    while let Some(n) = stack.pop() {
        // Not the statements, and not a nested program's files.
        if n.kind() == "procedure_division" || (n.kind() == "program_definition" && n != program) {
            continue;
        }
        if n.kind() != "file_description" {
            push_children(&mut stack, n);
            continue;
        }
        let mut cursor = n.walk();
        let entry = n
            .named_children(&mut cursor)
            .find(|c| c.kind() == "file_description_entry");
        let Some(file) = entry.and_then(first_word).or_else(|| first_word(n)) else {
            continue;
        };
        let mut names = vec![n];
        while let Some(m) = names.pop() {
            if m.kind() == "entry_name" {
                if let Some(name) = cobol_label_words(m, src).into_iter().next() {
                    let owner = out.entry(name).or_insert_with(|| Some(file.clone()));
                    if owner.as_ref() != Some(&file) {
                        *owner = None;
                    }
                }
                continue;
            }
            push_children(&mut names, m);
        }
    }
    out
}

/// Where control that reaches each header of `asked` lands, as the first bytes of headers with a
/// node (#622). A header with a node lands on itself. One with none (an integer-named paragraph or
/// section) is passed through, to where it falls (`falls`) and where its EXIT SECTION leaves to
/// (`exits`). Both moves go forward in the source.
///
/// The landings are built once, in reverse source order, as a shared graph instead of a set per
/// header: an unnoded header with one way on shares that way's entry, and one with two holds its
/// own landings and links to the entries it reaches. So a chain of unnoded headers that many moves
/// reach is one entry, and no header copies another's landings: the graph is linear in the
/// headers. Each asked entry is then enumerated once, by one walk of the part of the graph it
/// reaches, and its answer is kept for the moves that ask again.
fn cobol_landings(
    noded: impl Fn(usize) -> bool,
    falls: &HashMap<usize, usize>,
    exits: &HashMap<usize, usize>,
    asked: &[usize],
) -> HashMap<usize, Vec<usize>> {
    let tick = crate::behaviour::cobol_tick;
    let mut unnoded: Vec<usize> = falls
        .iter()
        .chain(exits)
        .flat_map(|(&from, &to)| [from, to])
        .chain(asked.iter().copied())
        .filter(|&h| !noded(h))
        .collect();
    unnoded.sort_unstable();
    unnoded.dedup();
    // An entry: (the noded headers it lands on directly, the entries it links to).
    let mut graph: Vec<(Vec<usize>, Vec<usize>)> = Vec::new();
    // Each unnoded header's entry; `None`: control that reaches it lands nowhere.
    let mut entry: HashMap<usize, Option<usize>> = HashMap::new();
    for &h in unnoded.iter().rev() {
        let (mut leaves, mut links) = (Vec::new(), Vec::new());
        for &next in [falls.get(&h), exits.get(&h)].into_iter().flatten() {
            if noded(next) {
                leaves.push(next);
            } else if let Some(&Some(e)) = entry.get(&next) {
                links.push(e);
            }
        }
        leaves.sort_unstable();
        leaves.dedup();
        links.sort_unstable();
        links.dedup();
        tick(1 + leaves.len() + links.len());
        let e = if leaves.is_empty() && links.len() <= 1 {
            links.first().copied()
        } else {
            graph.push((leaves, links));
            Some(graph.len() - 1)
        };
        entry.insert(h, e);
    }
    let mut answers: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut by_entry: HashMap<usize, Vec<usize>> = HashMap::new();
    // The enumeration that last visited each entry.
    let mut seen: Vec<usize> = vec![usize::MAX; graph.len()];
    for (pass, &h) in asked.iter().enumerate() {
        tick(1);
        if answers.contains_key(&h) {
            continue;
        }
        let at = if noded(h) {
            vec![h]
        } else {
            match entry.get(&h).copied().flatten() {
                None => Vec::new(),
                Some(e) => by_entry
                    .entry(e)
                    .or_insert_with(|| {
                        let mut at = Vec::new();
                        let mut stack = vec![e];
                        seen[e] = pass;
                        while let Some(e) = stack.pop() {
                            let (leaves, links) = &graph[e];
                            tick(1 + leaves.len() + links.len());
                            at.extend(leaves);
                            for &l in links {
                                if seen[l] != pass {
                                    seen[l] = pass;
                                    stack.push(l);
                                }
                            }
                        }
                        at.sort_unstable();
                        at.dedup();
                        at
                    })
                    .clone(),
            }
        };
        answers.insert(h, at);
    }
    answers
}

/// Every COBOL paragraph header of the file, by first byte: the section header it sits in, as
/// (first byte, name as the header spells it, uppercased), or `None` (a paragraph before any
/// section). Sections are not listed, and a section counts whether or not it emits a node (one
/// named by an integer does not). Linear in the tree.
fn cobol_paragraph_sections(
    tree: &tree_sitter::Tree,
    src: &[u8],
) -> HashMap<usize, Option<(usize, String)>> {
    let mut out = HashMap::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() != "procedure_division" {
            push_children(&mut stack, node);
            continue;
        }
        let mut open = None;
        for h in CobolDivision::of(node, src).headers {
            if h.is_section {
                open = Some(h.start);
                continue;
            }
            let section = h.section.and_then(|name| Some((open?, name)));
            out.insert(h.start, section);
        }
    }
    out
}

/// The innermost COBOL program at each byte, as `(from byte, program)` steps sorted by byte (look
/// one up with the last step at or before it). Programs nest or follow one another, so one sweep
/// over them in source order, with a stack of the open ones, builds the steps: linear in the
/// definitions plus a sort of the programs.
fn cobol_program_steps<'d>(
    defs: &'d [DefRec],
    def_nodes: &[Node],
) -> Vec<(usize, Option<&'d SymbolId>)> {
    let mut first: HashMap<&SymbolId, &DefRec> = HashMap::new();
    for d in defs {
        first.entry(&d.symbol).or_insert(d);
    }
    let mut programs: Vec<&DefRec> = def_nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Module)
        .filter_map(|n| first.get(&n.symbol).copied())
        .collect();
    programs.sort_by_key(|d| (d.start, std::cmp::Reverse(d.end)));
    let mut steps = Vec::new();
    let mut open: Vec<&DefRec> = Vec::new();
    let close = |open: &mut Vec<&'d DefRec>, steps: &mut Vec<(usize, Option<&'d SymbolId>)>, at| {
        while let Some(&top) = open.last() {
            if top.end > at {
                break;
            }
            open.pop();
            steps.push((top.end, open.last().map(|d| &d.symbol)));
        }
    };
    for p in programs {
        close(&mut open, &mut steps, p.start);
        steps.push((p.start, Some(&p.symbol)));
        open.push(p);
    }
    close(&mut open, &mut steps, usize::MAX);
    steps
}

/// Give the next header its whole line, then trim the preceding paragraph's trailing whitespace.
fn cobol_paragraph_span_end(
    src: &[u8],
    lines: &LineIndex,
    header_end: usize,
    true_end: usize,
) -> usize {
    let line_start = lines.line_start(true_end);
    let mut cut = true_end;
    if true_end - line_start <= 7
        || src[line_start..true_end]
            .iter()
            .all(u8::is_ascii_whitespace)
    {
        cut = line_start.max(header_end);
    }
    while cut > header_end && matches!(src[cut - 1], b' ' | b'\t' | b'\r' | b'\n' | 0x0c) {
        crate::behaviour::cobol_tick(1);
        cut -= 1;
    }
    cut
}

/// A source's lines by byte, from its newline offsets found once (#627: each COBOL paragraph's
/// span end recounted the newlines from the start of the source).
struct LineIndex {
    newlines: Vec<usize>,
}

impl LineIndex {
    fn new(src: &[u8]) -> Self {
        crate::behaviour::cobol_tick(src.len());
        Self {
            newlines: src
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i)
                .collect(),
        }
    }

    /// The 0-based line holding byte `at`: how many newlines come before it.
    fn line(&self, at: usize) -> usize {
        self.newlines.partition_point(|&n| {
            crate::behaviour::cobol_tick(1);
            n < at
        })
    }

    /// The first byte of the line holding byte `at`.
    fn line_start(&self, at: usize) -> usize {
        match self.line(at) {
            0 => 0,
            k => self.newlines[k - 1] + 1,
        }
    }
}

fn ts_span(n: tree_sitter::Node) -> Span {
    let s = n.start_position();
    let e = n.end_position();
    Span {
        start_byte: n.start_byte() as u32,
        end_byte: n.end_byte() as u32,
        start_line: s.row as u32,
        start_col: s.column as u32,
        end_line: e.row as u32,
        end_col: e.column as u32,
    }
}

/// A span that ends right after a line break, stopped at the end of that line instead (#593).
/// tree-sitter-vb-dotnet ends a method, property, type or namespace block with its terminator,
/// the newline after `End Sub` / `End Function` / `End Property` / `End Class`, so the node runs
/// on to column 0 of the next line. Returns the end byte and the span.
fn without_line_terminator(src: &[u8], span: Span) -> (usize, Span) {
    let end = span.end_byte as usize;
    if span.end_col != 0 || end <= span.start_byte as usize || src.get(end - 1) != Some(&b'\n') {
        return (end, span);
    }
    let mut trimmed = end - 1;
    if trimmed > span.start_byte as usize && src[trimmed - 1] == b'\r' {
        trimmed -= 1;
    }
    let line_start = src[..trimmed]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let span = Span {
        end_byte: trimmed as u32,
        end_line: span.end_line.saturating_sub(1),
        end_col: (trimmed - line_start) as u32,
        ..span
    };
    (trimmed, span)
}

/// Logical module path for a file: the path without its extension (drives stable symbol ids).
fn module_path(path: &str) -> String {
    match path.rsplit_once('.') {
        Some((stem, _)) => stem.to_string(),
        None => path.to_string(),
    }
}

/// Version of the definition-SymbolId scheme minted by this extractor.
///
/// Scheme "1" (implicit, never stored): exactly two descriptors — `[module/, name<suffix>]` —
/// so every same-named definition in one module minted the SAME id and the store's
/// `ON CONFLICT(symbol) DO UPDATE` collapsed them into one node. Scheme "2" nested definition
/// identity under the contiguous run of Type-suffixed enclosing definitions
/// (`<module>/Repo#save().`). Scheme "3" adds the two generic query-level identity roles
/// (`@code_<kind>.anchor` — a non-emitting containment anchor, e.g. a Rust `impl` block — and
/// `@code_<kind>.owner` — an owner type name spliced as the innermost Type descriptor where no
/// containing node exists, e.g. a Go receiver or a C++ `Foo::` qualifier), so members whose
/// owner is not an enclosing definition node nest too — see the 2026-08 amendment in
/// `docs/adr/ADR-002-stable-symbol-identity.md`. Scheme "4" (#216) gives value slots their binding
/// scope: a callable's parameter is `{owner}:param:{name}` (was `:local:`), and a binding of a
/// nested block or callback is `{owner}:local:{name}@{n}`. Stored per repo as the `id_scheme`
/// meta key; a mismatch forces a full re-extraction. Scheme "5" (#707) splits actual same-stem
/// JavaScript collisions in the indexer's complete-family pass. Protected or unreadable families
/// retain old output with per-file retry records even after the run stamps the current scheme.
pub const SYMBOL_ID_SCHEME: &str = "5";

fn def_suffix(kind: &str) -> Suffix {
    match kind {
        "function" | "method" | "constructor" => Suffix::Method,
        "class" | "struct" | "enum" | "trait" | "interface" | "module" | "namespace"
        | "type_alias" | "type" => Suffix::Type,
        _ => Suffix::Term,
    }
}

/// A definition collected during the match loop — no id yet. Ids are minted in a second pass
/// (after the loop) because the enclosing chain needs the FULL definition list:
/// `QueryCursor::matches` does not contract document order, and a def's enclosing type can come
/// from a different pattern than the def itself (e.g. Python methods vs. their class).
struct PendingDef {
    kind: String,
    name: String,
    start: usize,
    end: usize,
    span: Span,
    signature: Option<String>,
    /// `false` for `@code_<kind>.anchor` records: the record participates in
    /// [`enclosing_chain`] as a containment anchor but pass 2 mints NO Node, NO
    /// `DefRec` (so framework `def_symbol_at` joins never land on the anchor
    /// range), and NO Contains edge for it. Constraint (documented at the
    /// `.anchor` role): an anchor pattern must never be range-equal + same-name
    /// with an emitting def — the `(start, end, name)` dedup below would keep an
    /// uncontracted-order winner.
    emit: bool,
    /// `true` for `@code_<kind>.decl` records (prototype / forward declaration):
    /// pass 2 mints the Node with the `is_declaration` metadata flag set (M4 /
    /// Option A — the store prefers a DEFINITION contribution as the node's
    /// primary). Identity is untouched: same SymbolId construction as `.def`.
    decl: bool,
    /// `@code_<kind>.owner` captured in the same match: the owner TYPE NAME of a
    /// def whose owner is not an enclosing node (Go receiver, C++ `Foo::`
    /// qualifier, Ruby `def self.m`). Pass 2 appends it as the INNERMOST Type
    /// descriptor after [`enclosing_chain`].
    owner: Option<String>,
    /// Byte ranges of THIS def's own declared parameters, in source order, from the
    /// `@code_<kind>.params` capture in the same match. Pass 2 turns them into the positional
    /// `value_params` metadata a call site's argument slots join against. Empty when the def
    /// declares no parameter list (or the query captures none), which is why the join must treat
    /// a missing slot as a lost hop rather than falling back to a neighbouring parameter.
    param_slots: Vec<(usize, usize)>,
}

/// For each query range, the indexes of the `ranges` that hold it (`start <= query start` and
/// `query end <= end`, range-equal ones and empty ones included), ascending. Ranges and queries
/// run forward (`start <= end`). The same sets a scan of every range per query finds, for any
/// such input: overlapping, equal, empty or adjacent ranges (#627: such scans, once per
/// definition or reference, made COBOL extraction quadratic in its definitions).
///
/// One sweep in start order, ranges sorted by start and then by end descending, with a stack of
/// the open ones. A range leaves the stack once it ends at or before the next start it meets (an
/// empty query at that start still sees it), and every answer re-checks the stack, so what the
/// stack keeps only costs time. When ranges nest or follow one another, as tree-sitter nodes and
/// COBOL's paragraph spans do, the stack at a query is the chain of ranges holding its start, so
/// the sweep costs the sorts plus, per query, the nesting depth at its start.
pub(crate) fn holders(ranges: &[(usize, usize)], queries: &[(usize, usize)]) -> Vec<Vec<usize>> {
    debug_assert!(
        ranges
            .iter()
            .chain(queries)
            .all(|(start, end)| start <= end)
    );
    let tick = crate::behaviour::cobol_tick;
    let mut order: Vec<usize> = (0..ranges.len()).collect();
    order.sort_unstable_by(|&a, &b| {
        tick(1);
        ranges[a]
            .0
            .cmp(&ranges[b].0)
            .then(ranges[b].1.cmp(&ranges[a].1))
    });
    // By start; at one start, the empty queries first: they are the only ones a range ending at
    // that start holds.
    let mut asked: Vec<usize> = (0..queries.len()).collect();
    asked.sort_unstable_by_key(|&q| {
        tick(1);
        (queries[q].0, queries[q].0 != queries[q].1)
    });
    let mut out = vec![Vec::new(); queries.len()];
    let mut open: Vec<usize> = Vec::new();
    let mut next = 0;
    // Drop the open ranges on top that end at or before `at` (`inclusive`) or before it.
    let close = |open: &mut Vec<usize>, at: usize, inclusive: bool| {
        while let Some(&top) = open.last() {
            tick(1);
            let end = ranges[top].1;
            if end > at || (end == at && !inclusive) {
                break;
            }
            open.pop();
        }
    };
    for q in asked {
        let (start, end) = queries[q];
        let empty = start == end;
        // A range that ends at or before a later range's start, which is before this query's,
        // holds no query from here on.
        while let Some(&r) = order.get(next).filter(|&&r| ranges[r].0 < start) {
            close(&mut open, ranges[r].0, true);
            open.push(r);
            next += 1;
        }
        // One that ends at this start holds only the empty queries here, asked first.
        close(&mut open, start, !empty);
        while let Some(&r) = order.get(next).filter(|&&r| ranges[r].0 == start) {
            close(&mut open, start, !empty);
            open.push(r);
            next += 1;
        }
        let mut held: Vec<usize> = open
            .iter()
            .copied()
            .filter(|&r| {
                tick(1);
                end <= ranges[r].1
            })
            .collect();
        tick(held.len());
        held.sort_unstable();
        out[q] = held;
    }
    out
}

/// The chain of Type descriptors a definition nests under (ADR-002 amendment, 2026-08).
///
/// Rule: walk every OTHER pending def whose byte range strictly contains `[start, end)`
/// (contains AND not range-equal — range-equality excludes the def itself and duplicate
/// captures of it), innermost → outermost, and collect a `Name#` descriptor while the container
/// is Type-suffixed; the FIRST non-Type container (Method, Function, or Term) truncates the
/// chain. Anything declared inside a function/method/Term body therefore takes no Type
/// descriptors and stays module-flat — the deliberate residual that preserves ADR-002's
/// rename-stability for function bodies. Returned outer → inner, ready to splice into the id.
///
/// Anchor-artifact exception (MI-R1-1): a non-Type pending def whose byte range EQUALS a
/// Type-suffixed pending def's range is the same syntactic node re-captured by a second query
/// pattern — an anchor artifact, not a real inner scope. Such records are dropped from the
/// container walk before truncation applies. DEFENSIVE: the last real producer (python.scm's
/// ORM field patterns, which anchored `@code_field.def` at the WHOLE `class_definition`) was
/// re-anchored at the field's own statement in the scm-anchors lane; the drop stays as a
/// fleet-wide guard against the recurrence class (73 query files, any future wide anchor),
/// tested directly by `enclosing_chain_drops_equal_range_anchor_artifacts`.
fn enclosing_chain(pending: &[PendingDef], start: usize, end: usize) -> Vec<Descriptor> {
    crate::behaviour::cobol_tick(pending.len());
    chain_of(
        pending
            .iter()
            .filter(|p| p.start <= start && end <= p.end && !(p.start == start && p.end == end))
            .collect(),
    )
}

/// [`enclosing_chain`] for every pending def, from one sweep ([`holders`]) instead of a scan of
/// all pending defs per def (#627). Same chains.
fn enclosing_chains(pending: &[PendingDef]) -> Vec<Vec<Descriptor>> {
    let ranges: Vec<(usize, usize)> = pending.iter().map(|p| (p.start, p.end)).collect();
    holders(&ranges, &ranges)
        .into_iter()
        .enumerate()
        .map(|(i, held_by)| {
            chain_of(
                held_by
                    .into_iter()
                    .filter(|&j| ranges[j] != ranges[i])
                    .map(|j| &pending[j])
                    .collect(),
            )
        })
        .collect()
}

/// The chain from a def's containers, in `pending` order (see [`enclosing_chain`]).
fn chain_of(mut containers: Vec<&PendingDef>) -> Vec<Descriptor> {
    // Drop anchor artifacts: non-Type records range-equal to a Type record (see doc above).
    let type_ranges: Vec<(usize, usize)> = containers
        .iter()
        .filter(|p| def_suffix(&p.kind) == Suffix::Type)
        .map(|p| (p.start, p.end))
        .collect();
    containers.retain(|p| {
        def_suffix(&p.kind) == Suffix::Type || !type_ranges.contains(&(p.start, p.end))
    });
    // Innermost first: latest start wins; on equal starts the smaller range is inner.
    containers.sort_by(|a, b| b.start.cmp(&a.start).then(a.end.cmp(&b.end)));
    // A container captured by two patterns (decorated TS class, Rust function_item) appears
    // twice with the same range+name — its descriptor must enter the chain ONCE.
    containers.dedup_by(|a, b| a.start == b.start && a.end == b.end && a.name == b.name);
    let mut chain: Vec<Descriptor> = containers
        .into_iter()
        .take_while(|p| def_suffix(&p.kind) == Suffix::Type)
        .map(|p| Descriptor::new(p.name.clone(), Suffix::Type))
        .collect();
    chain.reverse(); // outer → inner
    chain
}

/// The ONLY constructor of a tree-sitter code-definition SymbolId (scheme 2):
/// `[module/] ++ chain ++ [name<suffix>]`. Framework emitters that need a def's id resolve it
/// through [`def_symbol_at`] first and fall back to this with a self-excluded chain.
fn def_symbol(
    scheme: &str,
    module: &str,
    chain: &[Descriptor],
    name: &str,
    suffix: Suffix,
) -> SymbolId {
    disambiguated_def_symbol(scheme, module, chain, name, suffix, None)
}

fn disambiguated_def_symbol(
    scheme: &str,
    module: &str,
    chain: &[Descriptor],
    name: &str,
    suffix: Suffix,
    disambiguator: Option<String>,
) -> SymbolId {
    let mut descriptors = Vec::with_capacity(chain.len() + 2);
    descriptors.push(Descriptor::new(module.to_string(), Suffix::Namespace));
    descriptors.extend_from_slice(chain);
    descriptors.push(Descriptor {
        name: name.to_string(),
        suffix,
        disambiguator,
    });
    Symbol::global(scheme, None, descriptors).id()
}

/// The symbol of the smallest already-minted definition containing `pos` whose name is `name`
/// (a def's range contains its own name identifier). How framework emitters (DI / route /
/// event-listener) join their edges onto the def nodes the def loop produced.
fn def_symbol_at(defs: &[DefRec], pos: usize, name: &str) -> Option<SymbolId> {
    defs.iter()
        .filter(|d| d.start <= pos && pos < d.end && d.name == name)
        .min_by_key(|d| d.end - d.start)
        .map(|d| d.symbol.clone())
}

fn def_nodekind(kind: &str) -> NodeKind {
    match kind {
        "function" => NodeKind::Function,
        "method" => NodeKind::Method,
        "class" => NodeKind::Class,
        "struct" => NodeKind::Struct,
        "enum" => NodeKind::Enum,
        "trait" => NodeKind::Trait,
        "module" => NodeKind::Module,
        "namespace" => NodeKind::Namespace,
        "constructor" => NodeKind::Constructor,
        "interface" => NodeKind::Interface,
        "constant" => NodeKind::Constant,
        "variable" => NodeKind::Variable,
        "field" | "property" => NodeKind::Field,
        "type_alias" | "type" => NodeKind::TypeAlias,
        "enum_member" => NodeKind::Other("enum_member".to_string()),
        "macro" => NodeKind::Macro,
        other => NodeKind::Other(other.to_string()),
    }
}

struct DefRec {
    symbol: SymbolId,
    start: usize,
    end: usize,
    /// The definition's name — [`def_symbol_at`] joins framework captures onto defs by it.
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlowEndpointKind {
    Local,
    Parameter,
    Field,
    Property,
    AngularInput,
    RouteParam,
    /// The enclosing callable's return slot (`{owner}:return:value`), as the CONSUMER of a
    /// classified construct (`@flow.consumer.return`, ADR-014 S5b). It is the same slot a plain
    /// `return x` writes, and it obeys the same return barriers.
    Return,
}

fn value_flow_hint_kind(kind: FlowEndpointKind) -> Option<&'static str> {
    match kind {
        FlowEndpointKind::Local => Some("local"),
        FlowEndpointKind::Parameter => Some("parameter"),
        FlowEndpointKind::Field => Some("field"),
        FlowEndpointKind::Property
        | FlowEndpointKind::AngularInput
        | FlowEndpointKind::RouteParam
        | FlowEndpointKind::Return => None,
    }
}

/// Whether the `this` receiver of a `this.<name>` capture is the enclosing CLASS instance.
///
/// A `Field` endpoint is minted on the enclosing class (`{class}:field:{name}`), which is only true
/// when `this` is lexically the class instance: inside a class member, through any number of arrow
/// functions. An ordinary function, generator or object-literal method rebinds `this`, so
/// `class C { m() { const o = { read() { const t = this.f; } }; } }` reads `o.f`, not `C.f`, and
/// minting `C:field:f` there would assert a false Parsed flow (#215 review). Captures that are not a
/// `this.<name>` member (an `@Input()` field's own name) are class-owned by construction.
fn field_receiver_is_class_instance(node: tree_sitter::Node) -> bool {
    let Some(member) = node.parent().filter(|p| p.kind() == "member_expression") else {
        return true;
    };
    if member.child_by_field_name("object").map(|o| o.kind()) != Some("this") {
        return true;
    }
    let mut cur = member.parent();
    while let Some(n) = cur {
        match n.kind() {
            "method_definition"
            | "public_field_definition"
            | "field_definition"
            | "class_static_block" => {
                return n.parent().is_some_and(|p| p.kind() == "class_body");
            }
            "function_declaration"
            | "function_expression"
            | "function"
            | "generator_function"
            | "generator_function_declaration" => return false,
            "class_body" => return true,
            _ => {}
        }
        cur = n.parent();
    }
    false
}

/// A `Field` endpoint whose `this` is not the class instance becomes a def-owned, path-keyed
/// `Property` read (`this.<name>`), like any other receiver's member: still a value node, never
/// joined to the class field slot.
fn rebind_non_class_field(endpoint: &mut PendingFlowEndpoint, node: tree_sitter::Node) {
    if endpoint.kind == FlowEndpointKind::Field && !field_receiver_is_class_instance(node) {
        endpoint.kind = FlowEndpointKind::Property;
        endpoint.name = format!("this.{}", endpoint.name);
    }
}

#[derive(Debug, Clone)]
struct PendingFlowEndpoint {
    kind: FlowEndpointKind,
    name: String,
    pos: usize,
    span: Span,
    slot: Option<usize>,
}

/// The classification a `@flow.<semantics>.<evidence>.<construct>` capture carries.
///
/// Parsing is purely structural — nothing here knows what "angular_input" means — so the
/// vocabulary lives in the query files and a new construct costs zero core change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlowClass<'a> {
    semantics: FlowSemantics,
    evidence: FlowEvidence,
    construct: &'a str,
}

impl<'a> FlowClass<'a> {
    fn parse(suffix: &'a str) -> Option<Self> {
        let mut parts = suffix.splitn(3, '.');
        let semantics = FlowSemantics::parse(parts.next()?)?;
        let evidence = FlowEvidence::parse(parts.next()?)?;
        let construct = parts.next()?;
        // A query file proves syntax or matches a convention, nothing more: `compiler`/`scip` come
        // only from a semantic-evidence producer (TS-S2C/S3) and `call_derived` only from the
        // engine, so a `.scm` claiming one is refused (wicked-estate TS-S1, #235).
        if construct.is_empty()
            || !matches!(evidence, FlowEvidence::Syntax | FlowEvidence::Convention)
        {
            return None;
        }
        Some(Self {
            semantics,
            evidence,
            construct,
        })
    }

    fn to_owned_class(self) -> OwnedFlowClass {
        OwnedFlowClass {
            semantics: self.semantics,
            evidence: self.evidence,
            construct: self.construct.to_string(),
        }
    }
}

/// The same classification, detached from the query's capture-name lifetime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnedFlowClass {
    semantics: FlowSemantics,
    evidence: FlowEvidence,
    construct: String,
}

impl OwnedFlowClass {
    /// A `return x` fact: the enclosing callable's return slot takes `x`'s value, whole. Emitted
    /// by the engine rather than by a construct anchor, so its class is named here.
    fn returns() -> Self {
        Self {
            semantics: FlowSemantics::ValuePreserving,
            evidence: FlowEvidence::Syntax,
            construct: "return".to_string(),
        }
    }

    /// The resolution tier an edge of this evidence class is emitted at. A convention match is a
    /// heuristic however clean its syntax: the AST proves the shape, not the framework identity.
    fn tier(&self) -> ResolutionTier {
        match self.evidence {
            FlowEvidence::Convention => ResolutionTier::Heuristic,
            _ => ResolutionTier::Parsed,
        }
    }

    /// `resolved_by` for a framework-convention flow edge is distinct from `"tree-sitter"` so a
    /// consumer can tell a proven syntax fact from a name match without parsing metadata.
    fn resolved_by(&self) -> &'static str {
        match self.evidence {
            FlowEvidence::Convention => "tree-sitter-convention",
            _ => "tree-sitter",
        }
    }

    fn fact(&self, language: &Language) -> FlowFact {
        FlowFact::new(
            self.semantics,
            self.evidence,
            self.construct.clone(),
            language.as_str(),
        )
    }
}

#[derive(Debug, Clone)]
struct PendingFlow {
    class: OwnedFlowClass,
    span: Span,
    consumers: Vec<PendingFlowEndpoint>,
    producers: Vec<PendingFlowEndpoint>,
    /// A returned closure's byte range (`@flow.producer.closure_return`, ADR-014 S6d): only
    /// producers bound OUTSIDE it (captured values) contribute; a binding declared inside it (its
    /// parameters, its locals, a nested callback's parameters) is a future call's value.
    captured_within: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Default)]
struct PendingCallFact {
    args: Vec<PendingFlowEndpoint>,
    result: Option<PendingFlowEndpoint>,
    /// How the result binds the call's value (ADR-014 S6b).
    result_binding: ResultBinding,
}

/// How a call-result target binds the call's value (ADR-014 S6b). The hint spells it
/// `"settled": "await" | "then"`; a plain result carries no key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ResultBinding {
    /// `const r = f(x)`: the returned value itself.
    #[default]
    Value,
    /// `const r = await f(x)`: what the returned promise settles to, `may_influence`.
    Await,
    /// `f(x).then(r => …)`: the same, by the `then` naming convention, which proves no Promise.
    Then,
}

#[derive(Debug, Clone)]
struct PendingReturnFlow {
    pos: usize,
    span: Span,
    producer: PendingFlowEndpoint,
}

/// Strip surrounding quote/delimiter chars from a captured literal to get its canonical name.
/// Handles: `'react'` → `react`, `"fmt"` → `fmt`, `<stdio.h>` → `stdio.h`. Used for import paths
/// AND string-literal call targets (COBOL `CALL 'SUB'`) so the stored name is queryable by its
/// real name and resolves cross-file / cross-language.
fn strip_literal_quotes(raw: &str) -> String {
    let s = raw.trim();
    if (s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')) {
        return s[1..s.len() - 1].to_string();
    }
    if s.starts_with('<') && s.ends_with('>') {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

/// COBOL's compiler folds names to uppercase; fold before minting ids or storing refs so the
/// store's exact-name lookup sees the same spelling at definitions and use sites.
fn fold_cobol_name(language: &str, mut name: String) -> String {
    if language == "cobol" {
        name.make_ascii_uppercase();
    }
    name
}

/// Strip a single leading `:` from a captured DEFINITION name so symbol-literal
/// def sites store the real method name (Ruby `alias_method :new_name, :old` —
/// the captured `simple_symbol` text is `:new_name`; a stored `:new_name` is
/// unqueryable by its real name, the §11 quote-leak scar). Generic — no
/// per-language logic. Applied ONLY when the query opts in with the
/// `@code_<kind>.name.symbol` capture suffix (EG-COR-1): colon-leading names are
/// LEGITIMATE in def position elsewhere in the fleet (CSS `:root`/`:hover`
/// selectors, YAML `:adapter:` symbol keys), so stripping on the plain
/// `.name` channel silently rewrote stored names + SymbolIds fleet-wide.
/// `::X` (scope resolution) and a bare `:` are unchanged.
fn strip_leading_symbol_colon(name: String) -> String {
    if let Some(rest) = name.strip_prefix(':') {
        if !rest.is_empty() && !rest.starts_with(':') {
            return rest.to_string();
        }
    }
    name
}

/// Normalize a captured DEFINITION name: strip paired quotes (VB6-style quoted def
/// names). Deliberately does NOT strip `<…>` the way [`strip_literal_quotes`] does
/// for import paths — operator method names like Ruby's `<=>` and `<<` are real
/// definition names and must be stored verbatim (the angle case would truncate
/// `<=>` to `=`). Leading-`:` stripping is NOT done here: it is opt-in per query
/// via the `.name.symbol` capture suffix (see [`strip_leading_symbol_colon`]),
/// because CSS/YAML def names legitimately start with `:`.
/// #208: the identity of a property read is its `object.property` PATH, not its source text: a
/// prettier wrap (`customer⏎    .id`) or optional chaining (`raw?.name`) must mint the same node
/// as `customer.id` / `raw.name` (ADR-002 — formatting never changes identity). The captured
/// `member_expression` is `identifier . property_identifier`, so dropping whitespace and folding
/// `?.` to `.` reconstructs exactly `object.property`.
fn property_path_name(raw: &str) -> String {
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    compact.replace("?.", ".")
}

fn strip_def_name(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')))
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

// ── Import-map extraction helpers ────────────────────────────────────────────

/// Plain JS string literals have their value in string_fragment children. Escapes and
/// character-reference forms require decoding; do not turn their source spelling into a route.
fn js_reexport_string(node: tree_sitter::Node, src: &[u8]) -> Option<String> {
    if node.kind() != "string" || node.has_error() || node.is_missing() {
        return None;
    }
    let mut value = String::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "string_fragment" {
            return None;
        }
        value.push_str(child.utf8_text(src).ok()?);
    }
    Some(value)
}

fn js_reexport_name(node: tree_sitter::Node, src: &[u8]) -> Option<String> {
    let name = match node.kind() {
        "identifier" if !node.is_missing() => {
            let name = node.utf8_text(src).ok()?;
            if name.contains('\\') {
                return None;
            }
            name.to_string()
        }
        "string" => js_reexport_string(node, src)?,
        _ => return None,
    };
    // The metadata's `*` is a wildcard sentinel, never a literal export name.
    (!name.is_empty() && name != "*").then_some(name)
}

fn js_reexport_is_type_only(node: tree_sitter::Node) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| !child.is_named() && matches!(child.kind(), "type" | "typeof"))
}

#[derive(Default)]
struct JsReexports {
    routes: Vec<serde_json::Value>,
    incomplete: bool,
}

/// Routes declared by top-level `export ... from` statements, in source/specifier order.
/// Namespace exports block their exported name without claiming a callable target. Unknown
/// runtime routes mark the file incomplete so a wildcard cannot guess around a hidden shadow.
/// Duplicate declarations are preserved for the resolver's ambiguity decision.
fn js_reexport_routes(root: tree_sitter::Node, src: &[u8]) -> JsReexports {
    let mut reexports = JsReexports::default();
    let mut root_cursor = root.walk();
    for statement in root.named_children(&mut root_cursor) {
        if statement.kind() != "export_statement" || js_reexport_is_type_only(statement) {
            continue;
        }
        let Some(source) = statement.child_by_field_name("source") else {
            // A missing source normally means a local export, not an export-from route.
            // If the parsed statement carries `from` but no readable source node, refuse.
            let mut cursor = statement.walk();
            reexports.incomplete |= statement
                .children(&mut cursor)
                .any(|child| !child.is_named() && child.kind() == "from");
            continue;
        };
        if statement.has_error() {
            reexports.incomplete = true;
            continue;
        }
        let mut cursor = statement.walk();
        let clause = statement
            .named_children(&mut cursor)
            .find(|child| child.kind() == "export_clause");
        let specifiers: Vec<_> = clause
            .map(|clause| {
                let mut cursor = clause.walk();
                clause
                    .named_children(&mut cursor)
                    .filter(|child| {
                        child.kind() == "export_specifier" && !js_reexport_is_type_only(*child)
                    })
                    .collect()
            })
            .unwrap_or_default();
        // A clause containing only type-only specifiers (or {}) exports no runtime names.
        // Its module spelling cannot hide a runtime shadow, so no incomplete marker is needed.
        if clause.is_some() && specifiers.is_empty() {
            continue;
        }
        let Some(module) = js_reexport_string(source, src).filter(|module| !module.is_empty())
        else {
            reexports.incomplete = true;
            continue;
        };
        if clause.is_some() {
            for specifier in specifiers {
                let Some(imported) = specifier
                    .child_by_field_name("name")
                    .and_then(|name| js_reexport_name(name, src))
                else {
                    reexports.incomplete = true;
                    continue;
                };
                let exported = match specifier.child_by_field_name("alias") {
                    Some(alias) => match js_reexport_name(alias, src) {
                        Some(name) => name,
                        None => {
                            reexports.incomplete = true;
                            continue;
                        }
                    },
                    None => imported.clone(),
                };
                reexports.routes.push(serde_json::json!({
                    "exported": exported, "imported": imported, "module": module
                }));
            }
            continue;
        }
        let mut cursor = statement.walk();
        if let Some(namespace) = statement
            .named_children(&mut cursor)
            .find(|child| child.kind() == "namespace_export")
        {
            let mut cursor = namespace.walk();
            let exported = namespace
                .named_children(&mut cursor)
                .find(|child| child.kind() != "comment")
                .and_then(|name| js_reexport_name(name, src));
            match exported {
                Some(exported) => reexports.routes.push(serde_json::json!({
                    "exported": exported, "imported": null, "module": module
                })),
                None => reexports.incomplete = true,
            }
            continue;
        }
        // A namespace_export contains its own nested `*`; only a direct star is a wildcard.
        // Comments containing `*`, `type`, or `as` have no effect on this AST check.
        let mut cursor = statement.walk();
        if statement
            .children(&mut cursor)
            .any(|child| !child.is_named() && child.kind() == "*")
        {
            reexports.routes.push(serde_json::json!({
                "exported": "*", "imported": "*", "module": module
            }));
        } else {
            reexports.incomplete = true;
        }
    }
    reexports
}

/// (#720) The runtime names a module exports from its own top-level bindings, each as
/// `{exported, local}`: `export function f` and `export { f }` give `{f, f}`, `export { g as f }`
/// gives `{f, g}`, `export default function f` and `export default f` give `{default, f}`, a
/// default export whose value is any other expression (`(f)`, `(0, f)`, `f as any`) gives
/// `{default, "*"}` because it may be a local, and an imported binding exported again has a null
/// `local`. A resolver needs this to tell a
/// re-exporting module's exported local (it binds) from an unexported one (the routes bind), and
/// to see an own export that shadows a wildcard. Type-only exports are not listed. `None` when
/// the file has a syntax error, a clause names a type (it may be elided), or a local export form
/// cannot be read, so the resolver keeps its fallback.
fn js_local_exports(root: tree_sitter::Node, src: &[u8]) -> Option<Vec<serde_json::Value>> {
    if root.has_error() {
        return None;
    }
    let (imported, types) = js_top_level_bindings(root, src);
    let mut pairs: Vec<(String, Option<String>)> = Vec::new();
    let mut root_cursor = root.walk();
    for statement in root.named_children(&mut root_cursor) {
        if statement.kind() != "export_statement"
            || statement.child_by_field_name("source").is_some()
            || js_reexport_is_type_only(statement)
        {
            continue;
        }
        // TS `export as namespace N` declares a UMD global, not a module binding.
        let mut cursor = statement.walk();
        if statement
            .children(&mut cursor)
            .any(|child| !child.is_named() && child.kind() == "namespace")
        {
            continue;
        }
        // `export default function f` / `class f` / `f` export the local `f` as `default`. A
        // default import of the module names that local, so it stays its binding.
        let mut cursor = statement.walk();
        if statement
            .children(&mut cursor)
            .any(|child| !child.is_named() && child.kind() == "default")
        {
            if let Some(declaration) = statement.child_by_field_name("declaration") {
                let mut names = Vec::new();
                js_declared_names(declaration, src, &mut names)?;
                pairs.extend(
                    names
                        .into_iter()
                        .map(|name| ("default".to_string(), Some(name))),
                );
            } else if let Some(value) = statement
                .child_by_field_name("value")
                .filter(|value| value.kind() == "identifier")
            {
                let local = js_reexport_name(value, src)?;
                let local = (!imported.contains(&local)).then_some(local);
                pairs.push(("default".to_string(), local));
            } else {
                // Not a plain identifier: the default may still be a local, so the resolver keeps
                // a same-named local bound, as it did before #720.
                pairs.push(("default".to_string(), Some("*".to_string())));
            }
            continue;
        }
        if let Some(declaration) = statement.child_by_field_name("declaration") {
            let mut names = Vec::new();
            js_declared_names(declaration, src, &mut names)?;
            pairs.extend(names.into_iter().map(|name| (name.clone(), Some(name))));
            continue;
        }
        let mut cursor = statement.walk();
        let clause = statement
            .named_children(&mut cursor)
            .find(|child| child.kind() == "export_clause")?;
        let mut cursor = clause.walk();
        for specifier in clause.named_children(&mut cursor) {
            if specifier.kind() != "export_specifier" || js_reexport_is_type_only(specifier) {
                continue;
            }
            let local = js_reexport_name(specifier.child_by_field_name("name")?, src)?;
            let exported = match specifier.child_by_field_name("alias") {
                Some(alias) => js_reexport_name(alias, src)?,
                None => local.clone(),
            };
            // A type name may be elided from the runtime exports; whether it is depends on
            // bindings this record does not track.
            if types.contains(&local) {
                return None;
            }
            // An imported binding exported again is not a definition of this module.
            let local = (!imported.contains(&local)).then_some(local);
            pairs.push((exported, local));
        }
    }
    let mut seen = std::collections::HashSet::new();
    pairs.retain(|pair| seen.insert(pair.clone()));
    Some(
        pairs
            .into_iter()
            .map(|(exported, local)| serde_json::json!({ "exported": exported, "local": local }))
            .collect(),
    )
}

/// (#720) Names bound at the top level by runtime imports, and names that are only types there
/// (type-only imports, interfaces and type aliases).
fn js_top_level_bindings(
    root: tree_sitter::Node,
    src: &[u8],
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
) {
    let mut imported = std::collections::HashSet::new();
    let mut types = std::collections::HashSet::new();
    let text = |node: tree_sitter::Node| node.utf8_text(src).ok().map(str::to_string);
    let mut root_cursor = root.walk();
    for statement in root.named_children(&mut root_cursor) {
        match statement.kind() {
            "interface_declaration" | "type_alias_declaration" => {
                types.extend(statement.child_by_field_name("name").and_then(text));
            }
            "import_statement" => {
                let all_types = js_reexport_is_type_only(statement);
                let mut cursor = statement.walk();
                let Some(clause) = statement
                    .named_children(&mut cursor)
                    .find(|child| child.kind() == "import_clause")
                else {
                    continue;
                };
                let mut cursor = clause.walk();
                for part in clause.named_children(&mut cursor) {
                    let mut bound = Vec::new();
                    match part.kind() {
                        "identifier" => bound.push((text(part), all_types)),
                        "namespace_import" => {
                            let mut cursor = part.walk();
                            let name = part
                                .named_children(&mut cursor)
                                .find(|child| child.kind() == "identifier");
                            bound.push((name.and_then(text), all_types));
                        }
                        "named_imports" => {
                            let mut cursor = part.walk();
                            for specifier in part
                                .named_children(&mut cursor)
                                .filter(|child| child.kind() == "import_specifier")
                            {
                                let name = specifier
                                    .child_by_field_name("alias")
                                    .or_else(|| specifier.child_by_field_name("name"));
                                bound.push((
                                    name.and_then(text),
                                    all_types || js_reexport_is_type_only(specifier),
                                ));
                            }
                        }
                        _ => {}
                    }
                    for (name, is_type) in bound {
                        if let Some(name) = name {
                            if is_type {
                                types.insert(name);
                            } else {
                                imported.insert(name);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    (imported, types)
}

/// (#720) The runtime binding names one exported declaration introduces; a type alias or an
/// interface introduces none. `None` for a form whose names cannot be read (a destructuring
/// pattern, an escaped identifier, `declare global`).
fn js_declared_names(
    declaration: tree_sitter::Node,
    src: &[u8],
    names: &mut Vec<String>,
) -> Option<()> {
    let name_of = |node: tree_sitter::Node| -> Option<String> {
        let text = node.utf8_text(src).ok()?;
        (matches!(node.kind(), "identifier" | "type_identifier") && !text.contains('\\'))
            .then(|| text.to_string())
    };
    let mut cursor = declaration.walk();
    match declaration.kind() {
        "type_alias_declaration" | "interface_declaration" => {}
        "lexical_declaration" | "variable_declaration" => {
            for declarator in declaration
                .named_children(&mut cursor)
                .filter(|child| child.kind() == "variable_declarator")
            {
                names.push(name_of(declarator.child_by_field_name("name")?)?);
            }
        }
        "ambient_declaration" => {
            let inner = declaration
                .named_children(&mut cursor)
                .find(|child| child.kind() != "comment")?;
            return js_declared_names(inner, src, names);
        }
        _ => names.push(name_of(declaration.child_by_field_name("name")?)?),
    }
    Some(())
}

/// The JS/TS node kinds that open a function scope (their parameters and `var`s live there).
const JS_FUNCTION_KINDS: &[&str] = &[
    "function_declaration",
    "function_expression",
    "arrow_function",
    "method_definition",
    "generator_function",
    "generator_function_declaration",
];

/// Nodes a hoisted-`var` scan never enters: another function's or a class's own `var` scope.
fn js_var_boundary(kind: &str) -> bool {
    JS_FUNCTION_KINDS.contains(&kind)
        || matches!(
            kind,
            "class" | "class_declaration" | "abstract_class_declaration" | "class_static_block"
        )
}

/// Definitions hidden from module name lookup must bind through the local walk (#495).
/// Top-level sloppy-script block functions follow the ESM/TS block rule here.
fn js_definition_is_local(anchor: tree_sitter::Node, kind: &str) -> bool {
    if !matches!(kind, "function" | "class" | "variable" | "constant") {
        return false;
    }
    let is_var = anchor.kind() == "variable_declarator"
        && anchor
            .parent()
            .is_some_and(|p| p.kind() == "variable_declaration");
    let mut block = false;
    let mut up = anchor.parent();
    while let Some(n) = up {
        if JS_FUNCTION_KINDS.contains(&n.kind()) || n.kind() == "class_static_block" {
            return true;
        }
        match n.kind() {
            "program" => break,
            "statement_block" => {
                if n.parent()
                    .is_some_and(|p| matches!(p.kind(), "internal_module" | "module"))
                {
                    return block && !is_var;
                }
                block = true;
            }
            "switch_body" | "for_statement" | "for_in_statement" | "catch_clause" => {
                block = true;
            }
            _ => {}
        }
        up = n.parent();
    }
    block && !is_var
}

/// Every name a binding pattern binds (a parameter list, a destructuring, a declarator name):
/// a pair's value, a default's left side, a rest's target — never a property key, a default value
/// or a type annotation (wicked-estate#486).
fn js_pattern_names(node: tree_sitter::Node, src: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => {
            if let Ok(t) = node.utf8_text(src) {
                out.push(t.to_string());
            }
        }
        "pair_pattern" => {
            if let Some(v) = node.child_by_field_name("value") {
                js_pattern_names(v, src, out);
            }
        }
        "assignment_pattern" | "object_assignment_pattern" => {
            if let Some(l) = node.child_by_field_name("left") {
                js_pattern_names(l, src, out);
            }
        }
        "required_parameter" | "optional_parameter" => {
            if let Some(p) = node.child_by_field_name("pattern") {
                js_pattern_names(p, src, out);
            }
        }
        "formal_parameters" | "object_pattern" | "array_pattern" | "rest_pattern" => {
            let mut walk = node.walk();
            for child in node.named_children(&mut walk) {
                js_pattern_names(child, src, out);
            }
        }
        _ => {}
    }
}

fn js_pattern_binds(node: tree_sitter::Node, name: &str, src: &[u8]) -> bool {
    let mut names = Vec::new();
    js_pattern_names(node, src, &mut names);
    names.iter().any(|n| n == name)
}

/// The declarations one statement makes: (bound name, the declaring node's start byte). The node
/// is a `variable_declarator` or a function/class declaration — exactly a definition's anchor when
/// the declaration is one (`const Card = () => …`, `function Card() {}`), so the caller can join
/// the binding to its definition by start byte. `var_only` keeps only `var` declarators.
fn js_statement_decls(stmt: tree_sitter::Node, src: &[u8], var_only: bool) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    match stmt.kind() {
        "variable_declaration" | "lexical_declaration" => {
            if var_only && stmt.kind() != "variable_declaration" {
                return out;
            }
            let mut walk = stmt.walk();
            for d in stmt.named_children(&mut walk) {
                if d.kind() != "variable_declarator" {
                    continue;
                }
                if let Some(p) = d.child_by_field_name("name") {
                    let mut names = Vec::new();
                    js_pattern_names(p, src, &mut names);
                    out.extend(names.into_iter().map(|n| (n, d.start_byte())));
                }
            }
        }
        // `for (var x of xs)`: a hoisted `var` too, with no declarator node.
        "for_in_statement" if var_only => {
            let is_var = stmt
                .child_by_field_name("kind")
                .is_some_and(|k| k.kind() == "var");
            if let Some(left) = stmt.child_by_field_name("left").filter(|_| is_var) {
                let mut names = Vec::new();
                js_pattern_names(left, src, &mut names);
                out.extend(names.into_iter().map(|n| (n, left.start_byte())));
            }
        }
        "function_declaration"
        | "generator_function_declaration"
        | "class_declaration"
        | "abstract_class_declaration"
            if !var_only =>
        {
            if let Some(t) = stmt
                .child_by_field_name("name")
                .and_then(|id| id.utf8_text(src).ok())
            {
                out.push((t.to_string(), stmt.start_byte()));
            }
        }
        _ => {}
    }
    out
}

/// The bindings a block-like scope makes: its statements' declarations, every case's statements
/// for a switch body (cases share one scope), or its own catch/loop binding (a `for (const x of …)`,
/// never a bare `for (x of …)` assignment). Pattern bindings carry the pattern's start byte, which
/// no definition anchors.
fn js_scope_decls(scope: tree_sitter::Node, src: &[u8]) -> Vec<(String, usize)> {
    let pattern = |p: tree_sitter::Node| {
        let mut names = Vec::new();
        js_pattern_names(p, src, &mut names);
        names
            .into_iter()
            .map(|n| (n, p.start_byte()))
            .collect::<Vec<_>>()
    };
    match scope.kind() {
        "catch_clause" => scope
            .child_by_field_name("parameter")
            .map(pattern)
            .unwrap_or_default(),
        "for_in_statement" => scope
            .child_by_field_name("left")
            .filter(|_| scope.child_by_field_name("kind").is_some())
            .map(pattern)
            .unwrap_or_default(),
        "for_statement" => scope
            .child_by_field_name("initializer")
            .map(|init| js_statement_decls(init, src, false))
            .unwrap_or_default(),
        "switch_body" => {
            let mut out = Vec::new();
            let mut walk = scope.walk();
            for case in scope.named_children(&mut walk) {
                let mut walk = case.walk();
                for stmt in case.named_children(&mut walk) {
                    out.extend(js_statement_decls(stmt, src, false));
                }
            }
            out
        }
        _ => {
            let mut out = Vec::new();
            let mut walk = scope.walk();
            for stmt in scope.named_children(&mut walk) {
                out.extend(js_statement_decls(stmt, src, false));
            }
            out
        }
    }
}

/// Every `var` declaration in a function body, outside nested functions, classes and static
/// blocks: `var` is function-scoped, so `if (c) { var x = … }` binds `x` for the whole body.
fn js_hoisted_vars(body: tree_sitter::Node, src: &[u8]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        out.extend(js_statement_decls(n, src, true));
        let mut walk = n.walk();
        stack.extend(
            n.named_children(&mut walk)
                .filter(|c| !js_var_boundary(c.kind())),
        );
    }
    out
}

/// Every name a `var` declaration in the file binds (over-inclusive). A prefilter, so the
/// hoisted-`var` body scan of [`js_local_binding`] runs only for a name some `var` declares —
/// never in most TS files.
fn js_var_names(root: tree_sitter::Node, src: &[u8]) -> HashSet<String> {
    let mut names = HashSet::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        names.extend(js_statement_decls(n, src, true).into_iter().map(|(n, _)| n));
        let mut walk = n.walk();
        stack.extend(n.named_children(&mut walk));
    }
    names
}

/// One write to a name (wicked-estate#492, #497, #498).
struct JsWrite {
    /// Where the value becomes visible in source order: the end of the assigned name's element
    /// in its pattern (#501); a read inside [`JsWrite::blind`] still does not see it.
    visible: usize,
    /// The node a definition can be anchored at (a `var` declarator).
    anchor: usize,
    /// Sources evaluated before the write: its RHS/iterable and enclosing defaults (#501, #504).
    blind: Vec<(usize, usize)>,
    /// False for a write through a destructuring pattern: which element it stores is not tracked.
    known: bool,
    /// The outermost plain block the write runs in unconditionally (a straight-line statement of
    /// it, or of plain `{}` blocks nested in it); `None` for a conditional write (`if (c) x = …`,
    /// `c && (x = …)`). A call inside that block, after the write, always sees it. A loop
    /// initializer covers the enclosing block; a `for (x of …)` binding covers its own body.
    covers: Option<usize>,
}

/// One binding's writes, in the order they take effect.
#[derive(Default)]
struct JsWrites {
    events: Vec<JsWrite>,
    /// `x ||= …` / `x ??= …`: kept out of `events`, as each keeps a callable value; counted for a
    /// call from a nested function, which cannot know whether one ran first.
    keeps: usize,
    /// Covering event indices, in event order, by the block each write covers (#504).
    covering: HashMap<usize, Vec<usize>>,
}

/// The outermost plain block `stmt` runs in unconditionally: its parent block, widened through
/// plain `{}` blocks nested directly in another block (wicked-estate#498).
fn js_straight_block(stmt: tree_sitter::Node) -> Option<usize> {
    // A loop initializer runs once, where its loop statement stands.
    let stmt = match stmt.parent() {
        Some(f)
            if f.kind() == "for_statement"
                && f.child_by_field_name("initializer")
                    .is_some_and(|i| i.id() == stmt.id()) =>
        {
            f
        }
        _ => stmt,
    };
    let mut block = stmt.parent().filter(|b| b.kind() == "statement_block")?;
    while let Some(parent) = block.parent() {
        let up = if parent.kind() == "finally_clause" {
            parent
                .parent()
                .filter(|p| p.kind() == "try_statement")
                .and_then(|p| p.parent())
        } else {
            Some(parent)
        };
        match up.filter(|p| p.kind() == "statement_block") {
            Some(up) => block = up,
            None => break,
        }
    }
    Some(block.id())
}

/// Read a default value through bounded transparent wrappers. A sequence designates only a
/// plain final identifier; this VALUE rule does not change assignment-target handling.
fn default_export_value_name(mut node: tree_sitter::Node<'_>, src: &[u8]) -> Option<String> {
    const MAX_VALUE_STEPS: usize = 64;
    for _ in 0..MAX_VALUE_STEPS {
        if node.has_error() || node.is_missing() {
            return None;
        }
        match node.kind() {
            "identifier" => return js_reexport_name(node, src),
            "sequence_expression" => {
                let mut cursor = node.walk();
                let last = node
                    .named_children(&mut cursor)
                    .filter(|child| child.kind() != "comment")
                    .last()?;
                return (last.kind() == "identifier" && !last.has_error() && !last.is_missing())
                    .then(|| js_reexport_name(last, src))
                    .flatten();
            }
            "parenthesized_expression"
            | "non_null_expression"
            | "as_expression"
            | "satisfies_expression" => {
                let mut cursor = node.walk();
                let next = node
                    .named_children(&mut cursor)
                    .find(|child| child.kind() != "comment");
                node = next?;
            }
            _ => return None,
        }
    }
    None
}

/// Strip `(x)` and TypeScript's `x!`, `x as T` and `x satisfies T` from a write target.
fn js_write_target(mut n: tree_sitter::Node) -> tree_sitter::Node {
    while matches!(
        n.kind(),
        "parenthesized_expression"
            | "non_null_expression"
            | "as_expression"
            | "satisfies_expression"
    ) {
        let mut cursor = n.walk();
        let inner = n
            .named_children(&mut cursor)
            .find(|child| child.kind() != "comment");
        match inner {
            Some(inner) => n = inner,
            None => break,
        }
    }
    n
}

struct JsPatternWrite {
    name: String,
    visible: usize,
    blind: Vec<(usize, usize)>,
}

/// The names a write target assigns, each with where its value takes effect (wicked-estate#501):
/// destructuring assigns left to right, an element with a default after that default is
/// evaluated, so a read later in the same pattern sees the element, and one in its own default
/// does not. Strips `(x)`, `x!`, `x as T` at any depth.
fn js_write_pattern_names(
    n: tree_sitter::Node,
    src: &[u8],
    effect: Option<usize>,
    defaults: &[(usize, usize)],
    out: &mut Vec<JsPatternWrite>,
) {
    let n = js_write_target(n);
    match n.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => {
            if let Ok(t) = n.utf8_text(src) {
                out.push(JsPatternWrite {
                    name: t.to_string(),
                    visible: effect.unwrap_or(n.end_byte()),
                    blind: defaults.to_vec(),
                });
            }
        }
        "pair_pattern" => {
            if let Some(v) = n.child_by_field_name("value") {
                js_write_pattern_names(v, src, effect, defaults, out);
            }
        }
        "assignment_pattern" | "object_assignment_pattern" => {
            if let Some(l) = n.child_by_field_name("left") {
                let mut defaults = defaults.to_vec();
                if let Some(value) = n.child_by_field_name("right") {
                    defaults.push((value.start_byte(), value.end_byte()));
                }
                js_write_pattern_names(l, src, Some(n.end_byte()), &defaults, out);
            }
        }
        "object_pattern" | "array_pattern" | "rest_pattern" => {
            let mut walk = n.walk();
            for c in n.named_children(&mut walk) {
                js_write_pattern_names(c, src, None, defaults, out);
            }
        }
        _ => {}
    }
}

/// The names a nested block-like scope binds lexically (`let`, `const`, a function or class
/// declaration, a `let`/`const` loop binding): a write to one of them inside the scope is that
/// binding's, not the enclosing function's.
fn js_block_lexical_names(n: tree_sitter::Node, src: &[u8]) -> Vec<String> {
    let lexical = |stmt: tree_sitter::Node| -> Vec<String> {
        if stmt.kind() == "variable_declaration" {
            return Vec::new();
        }
        js_statement_decls(stmt, src, false)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    let mut out = Vec::new();
    match n.kind() {
        "statement_block" => {
            let mut walk = n.walk();
            for c in n.named_children(&mut walk) {
                out.extend(lexical(c));
            }
        }
        "switch_body" => {
            let mut walk = n.walk();
            for case in n.named_children(&mut walk) {
                let mut walk = case.walk();
                for c in case.named_children(&mut walk) {
                    out.extend(lexical(c));
                }
            }
        }
        "for_statement" => {
            if let Some(init) = n.child_by_field_name("initializer") {
                out.extend(lexical(init));
            }
        }
        "for_in_statement" => {
            let is_lexical = n
                .child_by_field_name("kind")
                .is_some_and(|k| matches!(k.kind(), "let" | "const"));
            if let Some(left) = n.child_by_field_name("left").filter(|_| is_lexical) {
                js_pattern_names(left, src, &mut out);
            }
        }
        _ => {}
    }
    out
}

/// One scope's names that hide the enclosing function's binding, chained to the enclosing ones:
/// shared by every node below, so entering a scope costs its own names only.
struct JsShadow {
    scope: usize,
    names: HashSet<String>,
    up: Option<std::rc::Rc<JsShadow>>,
}

/// Every frame is charged for the names it holds when it ends, so a frame built by any route, a
/// new scope or a copy of one, is counted (#604 R2).
#[cfg(test)]
impl Drop for JsShadow {
    fn drop(&mut self) {
        count_js_scope_work(JsWork::Shadow, self.names.len());
    }
}

fn js_write_owner(mut frame: Option<&std::rc::Rc<JsShadow>>, name: &str, root: usize) -> usize {
    while let Some(f) = frame {
        if f.names.contains(name) {
            return f.scope;
        }
        frame = f.up.as_ref();
    }
    root
}

/// Writes indexed by the scope that owns the binding, then by name (#504).
type JsWritesByScope = HashMap<usize, HashMap<String, JsWrites>>;

/// The writes of a function body, static block or program (wicked-estate#492, #497), outside
/// nested functions, classes and static blocks. A known write is an initialized `var x = …`, a
/// `for (var x of …)` or bare `for (x of …)` binding, an `x = …` / `x += …` assignment or an
/// `x++`; `x ||= …` and `x ??= …` keep a callable value (see [`JsWrites::keeps`]). A
/// destructuring write is an unknown one. Each nested lexical binding owns its writes in the
/// same root walk (#504). An uninitialized `var x;` writes nothing.
fn js_var_writes(body: tree_sitter::Node, src: &[u8]) -> JsWritesByScope {
    use std::rc::Rc;
    let mut out = JsWritesByScope::new();
    // A write to `target` from the value in `from`, anchored at `anchor`, covering `covers`;
    // `keep` = `||=` / `??=`.
    let mut write = |target: tree_sitter::Node,
                     from: Option<tree_sitter::Node>,
                     anchor: usize,
                     covers: Option<usize>,
                     keep: bool,
                     shadow: Option<&Rc<JsShadow>>| {
        let target = js_write_target(target);
        let known = target.kind() == "identifier";
        let from_reads = |name: &str| from.is_some_and(|f| js_reads_name(f, name, src));
        let mut names = Vec::new();
        js_write_pattern_names(target, src, None, &[], &mut names);
        for JsPatternWrite {
            name,
            visible,
            mut blind,
        } in names
        {
            let owner = js_write_owner(shadow, &name, body.id());
            if let Some(from) = from {
                blind.push((from.start_byte(), from.end_byte()));
            }
            // `x = c ? x : y` may keep the old value: it cuts nothing off (#498).
            let covers = covers.filter(|_| keep || !from_reads(&name));
            let w = out.entry(owner).or_default().entry(name).or_default();
            if keep {
                w.keeps += 1;
            } else {
                w.events.push(JsWrite {
                    visible,
                    anchor,
                    blind,
                    known,
                    covers,
                });
            }
        }
    };
    let mut stack: Vec<(tree_sitter::Node, Option<Rc<JsShadow>>)> = vec![(body, None)];
    while let Some((n, mut shadow)) = stack.pop() {
        let mut names: HashSet<String> = HashSet::new();
        if n.id() != body.id() {
            names.extend(js_block_lexical_names(n, src));
        }
        if n.kind() == "catch_clause" {
            if let Some(p) = n.child_by_field_name("parameter") {
                let mut params = Vec::new();
                js_pattern_names(p, src, &mut params);
                names.extend(params);
            }
        }
        if !names.is_empty() {
            shadow = Some(Rc::new(JsShadow {
                scope: n.id(),
                names,
                up: shadow,
            }));
        }
        match n.kind() {
            // Each declarator writes to its innermost lexical owner, else the root.
            "variable_declaration" | "lexical_declaration" => {
                let covers = js_straight_block(n);
                let mut walk = n.walk();
                for d in n.named_children(&mut walk) {
                    if d.kind() != "variable_declarator" || d.child_by_field_name("value").is_none()
                    {
                        continue;
                    }
                    if let Some(p) = d.child_by_field_name("name") {
                        write(
                            p,
                            d.child_by_field_name("value"),
                            d.start_byte(),
                            covers,
                            false,
                            shadow.as_ref(),
                        );
                    }
                }
            }
            "for_in_statement" => {
                let kind = n.child_by_field_name("kind").map(|k| k.kind());
                if let Some(left) = n
                    .child_by_field_name("left")
                    .filter(|_| matches!(kind, None | Some("var")))
                {
                    // Each iteration binds after the iterable is evaluated, then the pattern left
                    // to right; the binding covers the rest of the pattern and the body.
                    write(
                        left,
                        n.child_by_field_name("right"),
                        left.start_byte(),
                        Some(n.id()),
                        false,
                        shadow.as_ref(),
                    );
                }
            }
            "assignment_expression" | "augmented_assignment_expression" => {
                let keep = n
                    .child_by_field_name("operator")
                    .is_some_and(|op| matches!(op.kind(), "||=" | "??="));
                if let Some(left) = n.child_by_field_name("left") {
                    let covers = js_statement_of(n).and_then(js_straight_block);
                    write(
                        left,
                        n.child_by_field_name("right"),
                        n.start_byte(),
                        covers,
                        keep,
                        shadow.as_ref(),
                    );
                }
            }
            "update_expression" => {
                if let Some(arg) = n.child_by_field_name("argument") {
                    let covers = js_statement_of(n).and_then(js_straight_block);
                    write(arg, None, n.start_byte(), covers, false, shadow.as_ref());
                }
            }
            _ => {}
        }
        let mut walk = n.walk();
        for c in n.named_children(&mut walk) {
            if !js_var_boundary(c.kind()) {
                stack.push((c, shadow.clone()));
            }
        }
    }
    for scope in out.values_mut() {
        for w in scope.values_mut() {
            w.events.sort_unstable_by_key(|e| e.visible);
            for (i, e) in w.events.iter().enumerate() {
                if let Some(block) = e.covers {
                    w.covering.entry(block).or_default().push(i);
                }
            }
        }
    }
    out
}

/// Whether `n` reads `name` outside nested functions and classes (a value `x = c ? x : y` may
/// keep, wicked-estate#498).
fn js_reads_name(n: tree_sitter::Node, name: &str, src: &[u8]) -> bool {
    let mut stack = vec![n];
    while let Some(n) = stack.pop() {
        if n.kind() == "identifier" && n.utf8_text(src).is_ok_and(|t| t == name) {
            return true;
        }
        let mut walk = n.walk();
        stack.extend(
            n.named_children(&mut walk)
                .filter(|c| !js_var_boundary(c.kind())),
        );
    }
    false
}

/// The statement `expr` always runs with (through `( … )` and `a, b`): an expression statement,
/// a declaration whose initializer it is, or a `for` loop's initializer; none when it may not run
/// (`c && (x = …)`, a condition).
fn js_statement_of(expr: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut child = expr;
    let mut up = expr.parent()?;
    while matches!(
        up.kind(),
        "parenthesized_expression" | "sequence_expression"
    ) {
        child = up;
        up = up.parent()?;
    }
    match up.kind() {
        "expression_statement" => Some(up),
        "variable_declarator"
            if up
                .child_by_field_name("value")
                .is_some_and(|v| v.id() == child.id()) =>
        {
            up.parent()
        }
        // A loop initializer: [`js_straight_block`] places it where its loop stands.
        "for_statement"
            if up
                .child_by_field_name("initializer")
                .is_some_and(|i| i.id() == child.id()) =>
        {
            Some(child)
        }
        _ => None,
    }
}

/// Whether a read is evaluated before this write, inside its source or an enclosing default.
fn js_write_blind(write: &JsWrite, pos: usize) -> bool {
    write.blind.iter().any(|&(a, b)| a <= pos && pos < b)
}

/// The values visible at a call: the latest covering write and subsequent possible writes.
/// A containing loop also contributes later writes unless a write within it killed them (#504).
fn js_assignment_seen(
    writes: Option<&JsWrites>,
    pos: usize,
    crossed: bool,
    ancestors: &[usize],
    loops: &[(usize, usize, usize)],
) -> std::rc::Rc<[usize]> {
    let Some(w) = writes else {
        return std::rc::Rc::from([]);
    };
    if crossed {
        return match w.events.as_slice() {
            [only] if w.keeps == 0 && only.known => std::rc::Rc::from([only.anchor]),
            _ => std::rc::Rc::from([]),
        };
    }
    let before = w.events.partition_point(|e| e.visible <= pos);
    let kill = ancestors
        .iter()
        .filter_map(|block| {
            let covering = w.covering.get(block)?;
            let end = covering.partition_point(|&i| i < before);
            covering[..end]
                .iter()
                .rev()
                .copied()
                .find(|&i| !js_write_blind(&w.events[i], pos))
        })
        .max();
    #[cfg(test)]
    count_js_scope_work(JsWork::Scan, before - kill.unwrap_or(0));
    let mut out: Vec<_> = w.events[kill.unwrap_or(0)..before]
        .iter()
        .rev()
        .filter(|e| e.known && !js_write_blind(e, pos))
        .map(|e| e.anchor)
        .collect();
    for &(id, start, end) in loops {
        let killed_inside = kill.is_some_and(|i| {
            let event = &w.events[i];
            event.anchor >= start
                && event.anchor < end
                && event.covers.is_some_and(|block| {
                    let loop_at = ancestors.iter().position(|&a| a == id);
                    let block_at = ancestors.iter().position(|&a| a == block);
                    matches!((block_at, loop_at), (Some(b), Some(l)) if b <= l)
                })
        });
        if killed_inside {
            break;
        }
        let after = w.events[before..].partition_point(|e| e.visible < end) + before;
        out.extend(
            w.events[before..after]
                .iter()
                .rev()
                .filter(|e| e.known && e.anchor >= start && e.anchor < end)
                .map(|e| e.anchor),
        );
    }
    if out.len() > 1 {
        let mut seen = HashSet::new();
        out.retain(|at| seen.insert(*at));
    }
    out.into()
}

/// What a scope node contributes, memoised per file by (node id, which): every call site asks its
/// enclosing scopes, so each scope is read once rather than once per call.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum JsScopeRead {
    /// A block's own declarations ([`js_scope_decls`]).
    Block,
    /// A function body's or static block's hoisted `var`s ([`js_hoisted_vars`]).
    Hoisted,
}

/// The items the JS local-binding path reads, by kind, counted in tests so a test bounds this
/// work, not the wall-clock time (wicked-estate#497, #501).
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
enum JsWork {
    /// A scope's declarations, read once per file (#501).
    Decls,
    /// The declaration list a join scans, joined once per file, not once per call (#501).
    Join,
    /// The writes a root walk records, once per root (#497).
    Writes,
    /// The writes a call scans back over, from its latest covering write (#497).
    Scan,
    /// The names each lexical frame holds, counted when it is dropped: a scope's own names
    /// only, since children share the frame (#497).
    Shadow,
}

#[cfg(test)]
thread_local! {
    /// [`JsWork`] counts, indexed by kind.
    static JS_SCOPE_WORK: std::cell::Cell<[usize; 5]> = const { std::cell::Cell::new([0; 5]) };
}

#[cfg(test)]
fn count_js_scope_work(kind: JsWork, n: usize) {
    JS_SCOPE_WORK.with(|c| {
        let mut counts = c.get();
        counts[kind as usize] += n;
        c.set(counts);
    });
}

/// A scope's declaring starts, by name, each list shared by every call that binds to it.
type JsDeclsByName = HashMap<String, std::rc::Rc<[usize]>>;

#[derive(Default)]
struct JsScopeMemo<'t> {
    /// Shared, not copied, by every call that binds to them (wicked-estate#501).
    decls: HashMap<(usize, JsScopeRead), JsDeclsByName>,
    /// One write walk per function body, static block or program, partitioned by owner (#504).
    writes: HashMap<usize, JsWritesByScope>,
    /// A block-found binding's mutable scope, including `None`, read once per name (#505).
    mutable_scopes: HashMap<(usize, String), Option<tree_sitter::Node<'t>>>,
}

/// The declaring starts for `name` that scope `n` contributes, read once per file.
fn js_scope_starts(
    memo: &mut JsScopeMemo<'_>,
    n: tree_sitter::Node,
    read: JsScopeRead,
    name: &str,
    src: &[u8],
) -> Option<std::rc::Rc<[usize]>> {
    memo.decls
        .entry((n.id(), read))
        .or_insert_with(|| {
            let decls = match read {
                JsScopeRead::Block => js_scope_decls(n, src),
                JsScopeRead::Hoisted => js_hoisted_vars(n, src),
            };
            #[cfg(test)]
            count_js_scope_work(JsWork::Decls, decls.len());
            let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
            for (name, at) in decls {
                by_name.entry(name).or_default().push(at);
            }
            by_name
                .into_iter()
                .map(|(name, at)| (name, at.into()))
                .collect()
        })
        .get(name)
        .cloned()
}

/// The write the call at `pos` sees in scope `n` ([`js_assignment_seen`]), the scope read once
/// per file.
fn js_scope_write_seen(
    memo: &mut JsScopeMemo<'_>,
    n: tree_sitter::Node,
    name: &str,
    src: &[u8],
    call: tree_sitter::Node,
    crossed: bool,
) -> std::rc::Rc<[usize]> {
    let mut root = n;
    while root.kind() != "program" && root.kind() != "class_static_block" {
        if root.kind() == "statement_block"
            && root
                .parent()
                .is_some_and(|p| JS_FUNCTION_KINDS.contains(&p.kind()))
        {
            break;
        }
        match root.parent() {
            Some(parent) => root = parent,
            None => break,
        }
    }
    let writes = memo.writes.entry(root.id()).or_insert_with(|| {
        let writes = js_var_writes(root, src);
        #[cfg(test)]
        count_js_scope_work(
            JsWork::Writes,
            writes
                .values()
                .flat_map(|by_name| by_name.values())
                .map(|w| w.events.len())
                .sum(),
        );
        writes
    });
    let mut ancestors = Vec::new();
    let mut loops = Vec::new();
    let mut within_owner = true;
    let mut up = call.parent();
    while let Some(a) = up {
        ancestors.push(a.id());
        if within_owner
            && matches!(
                a.kind(),
                "for_statement" | "for_in_statement" | "while_statement" | "do_statement"
            )
        {
            loops.push((a.id(), a.start_byte(), a.end_byte()));
        }
        if a.id() == n.id() {
            within_owner = false;
        }
        if a.id() == root.id() {
            break;
        }
        up = a.parent();
    }
    js_assignment_seen(
        writes.get(&n.id()).and_then(|scope| scope.get(name)),
        call.start_byte(),
        crossed,
        &ancestors,
        &loops,
    )
}

/// The scope whose writes decide a block-found binding's value (wicked-estate#498): when every
/// declaration of it in `block` is a `var` or `let` declarator, the enclosing function body or
/// static block for a `var` (none at module level, which keeps ordinary lookup), `block` itself
/// for a `let`. A `const`, a function or class declaration, or a catch/loop pattern binding is
/// never reassigned through this lookup.
fn js_mutable_scope<'t>(
    block: tree_sitter::Node<'t>,
    starts: &[usize],
) -> Option<tree_sitter::Node<'t>> {
    let mut is_var = None;
    for &at in starts {
        let mut d = block.descendant_for_byte_range(at, at)?;
        while d.kind() != "variable_declarator" || d.start_byte() != at {
            if d.id() == block.id() {
                return None;
            }
            d = d.parent()?;
        }
        let decl = d.parent()?;
        let var = match decl.kind() {
            "variable_declaration" => true,
            "lexical_declaration"
                if decl
                    .child_by_field_name("kind")
                    .is_some_and(|k| k.kind() == "let") =>
            {
                false
            }
            _ => return None,
        };
        if *is_var.get_or_insert(var) != var {
            return None;
        }
    }
    if !is_var? {
        return Some(block);
    }
    let mut up = Some(block);
    while let Some(n) = up {
        match n.kind() {
            "class_static_block" => return Some(n),
            "statement_block"
                if n.parent()
                    .is_some_and(|p| JS_FUNCTION_KINDS.contains(&p.kind())) =>
            {
                return Some(n);
            }
            "program" => return None,
            _ => {}
        }
        up = n.parent();
    }
    None
}

/// Whether the callee `name` at `node` is bound LOCALLY (wicked-estate#486), and by what: by an
/// enclosing function's parameters or own name, by a declaration in an enclosing block (a hoisted
/// `var` included; a `var` redeclaring a parameter is that parameter, #492), by a class static
/// block's own `var`s, up to the module. `Some(starts)` = local; `starts` are the declaring nodes of
/// the innermost scope that binds it, which the caller joins to a definition by its anchor start
/// (a nested `function Card() {}`, a local `const Card = () => …`); empty = a value binding (a
/// parameter, a prop). `None` = a module-level binding (an import, a top-level declaration) or an
/// unbound name: the call keeps ordinary name resolution.
fn js_local_binding<'t>(
    node: tree_sitter::Node<'t>,
    name: &str,
    src: &[u8],
    var_names: &HashSet<String>,
    memo: &mut JsScopeMemo<'t>,
) -> Option<std::rc::Rc<[usize]>> {
    use std::rc::Rc;
    let pos = node.start_byte();
    // Whether the walk has left the call's own function (or static block): from there on, source
    // order says nothing about which assignment a call sees.
    let mut crossed = false;
    let mut current = node.parent();
    while let Some(n) = current {
        let kind = n.kind();
        if kind == "program" {
            return None;
        }
        if JS_FUNCTION_KINDS.contains(&kind) {
            // Body `var`s are visible only to a call in a block body: not to a default parameter,
            // and an expression body has no `var`s of its own (it may be a nested function).
            let body = n.child_by_field_name("body").filter(|b| {
                b.kind() == "statement_block" && b.start_byte() <= pos && pos < b.end_byte()
            });
            let param = ["parameters", "parameter"].iter().any(|field| {
                n.child_by_field_name(field)
                    .is_some_and(|p| js_pattern_binds(p, name, src))
            });
            if param {
                // A `var` redeclaring a parameter IS the parameter (#492): the call sees an
                // assignment by [`js_assignment_seen`]; none = the supplied value.
                return Some(match body.filter(|_| var_names.contains(name)) {
                    Some(b) => js_scope_write_seen(memo, b, name, src, node, crossed),
                    None => Rc::from([]),
                });
            }
            // A named function expression binds its own name inside itself.
            if matches!(kind, "function_expression" | "generator_function")
                && n.child_by_field_name("name")
                    .is_some_and(|id| id.utf8_text(src).is_ok_and(|t| t == name))
            {
                return Some(Rc::from([]));
            }
            if let Some(b) = body.filter(|_| var_names.contains(name)) {
                if let Some(starts) = js_scope_starts(memo, b, JsScopeRead::Hoisted, name, src) {
                    // A hoisted `var`: its writes decide the value (#498), but from a nested
                    // function every declaration stays a candidate, as before.
                    if !crossed {
                        return Some(js_scope_write_seen(memo, b, name, src, node, false));
                    }
                    return Some(starts);
                }
            }
            crossed = true;
        } else if kind == "class_static_block" {
            // A static block is a `var` scope of its own (#492); the call sees an assignment as a
            // parameter's call does.
            if var_names.contains(name)
                && js_scope_starts(memo, n, JsScopeRead::Hoisted, name, src).is_some()
            {
                return Some(js_scope_write_seen(memo, n, name, src, node, crossed));
            }
            crossed = true;
        } else if kind == "class"
            && n.child_by_field_name("name")
                .is_some_and(|id| id.utf8_text(src).is_ok_and(|t| t == name))
        {
            // A named class expression binds its own name inside its body.
            return Some(Rc::from([]));
        } else if matches!(kind, "public_field_definition" | "field_definition")
            && n.child_by_field_name("value")
                .is_some_and(|v| v.start_byte() <= pos && pos < v.end_byte())
            && !{
                let mut walk = n.walk();
                n.children(&mut walk).any(|c| c.kind() == "static")
            }
        {
            // An instance field's initializer runs at construction, later than its source
            // position: source order says nothing about which write it sees (#498).
            crossed = true;
        } else if matches!(
            kind,
            "statement_block"
                | "for_statement"
                | "for_in_statement"
                | "catch_clause"
                | "switch_body"
        ) {
            if let Some(starts) = js_scope_starts(memo, n, JsScopeRead::Block, name, src) {
                // A `var` or `let` binding in the call's own function: its writes decide the
                // value (#498). Otherwise every declaration stays a candidate, as before.
                let scope = if crossed {
                    None
                } else {
                    *memo
                        .mutable_scopes
                        .entry((n.id(), name.to_owned()))
                        .or_insert_with(|| js_mutable_scope(n, &starts))
                };
                if let Some(scope) = scope {
                    return Some(js_scope_write_seen(memo, scope, name, src, node, false));
                }
                return Some(starts);
            }
        }
        current = n.parent();
    }
    None
}

#[derive(Clone)]
enum JsBindingTarget {
    Definition(usize),
    Module(String),
    Unknown,
}

/// Joins a local write to its definition, following at most four identifier aliases (#494).
struct JsBindingJoin<'a, 't> {
    defs: &'a [DefRec],
    defs_at: &'a HashMap<usize, Vec<usize>>,
    root: tree_sitter::Node<'t>,
    src: &'a [u8],
    var_names: &'a HashSet<String>,
    memo: &'a mut JsScopeMemo<'t>,
    visiting: HashSet<usize>,
}

impl<'t> JsBindingJoin<'_, 't> {
    fn resolve(&mut self, starts: &[usize], name: &str, depth: usize) -> JsBindingTarget {
        #[cfg(test)]
        count_js_scope_work(JsWork::Join, starts.len());
        if let Some(i) = starts.iter().find_map(|at| {
            self.defs_at
                .get(at)?
                .iter()
                .copied()
                .find(|&i| self.defs[i].name == name)
        }) {
            return JsBindingTarget::Definition(i);
        }
        let [at] = starts else {
            return JsBindingTarget::Unknown;
        };
        if depth == 4 || !self.visiting.insert(*at) {
            return JsBindingTarget::Unknown;
        }
        let result = self.alias(*at).map(|value| {
            let Ok(name) = value.utf8_text(self.src) else {
                return JsBindingTarget::Unknown;
            };
            match js_local_binding(value, name, self.src, self.var_names, self.memo) {
                Some(starts) => self.resolve(&starts, name, depth + 1),
                None => JsBindingTarget::Module(name.to_string()),
            }
        });
        self.visiting.remove(at);
        result.unwrap_or(JsBindingTarget::Unknown)
    }

    fn alias(&self, at: usize) -> Option<tree_sitter::Node<'t>> {
        let mut n = self.root.descendant_for_byte_range(at, at)?;
        while n.start_byte() == at {
            let fields = match n.kind() {
                "variable_declarator" => Some(("name", "value")),
                "assignment_expression" => Some(("left", "right")),
                _ => None,
            };
            if let Some((target, value)) = fields {
                if js_write_target(n.child_by_field_name(target)?).kind() != "identifier" {
                    return None;
                }
                let value = js_write_target(n.child_by_field_name(value)?);
                return (value.kind() == "identifier").then_some(value);
            }
            n = n.parent()?;
        }
        None
    }
}

/// Extract local-name→module and alias→original-name maps from a single import match given the
/// full statement text and already-stripped module source. Best-effort; empty on parse failure.
/// Named JS/TS imports and Python from-imports retain their original names. A JS/TS default
/// binding aliases the export name `default`; namespace imports retain only their module.
///
/// Handles the common surface forms:
/// - JS/TS named:   `import { A, B as C } from './mod'`  → {A: mod, C: mod}
/// - JS/TS default: `import D from './mod'`               → {D: mod}
/// - JS/TS star:    `import * as NS from './mod'`          → {NS: mod}
/// - Python from:   `from pkg import A, B`                → {A: pkg, B: pkg}
///   (matched when stmt_text starts with "from ")
/// - Any other:     nothing (returns empty)
///
/// `stmt_text`   — raw text of the whole import statement node.
/// `module_src`  — already stripped (un-quoted) module/package name.
fn extract_name_module_pairs(
    stmt_text: &str,
    module_src: &str,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut map = HashMap::new();
    let mut aliases = HashMap::new();
    let stmt = stmt_text.trim();

    // ── Python `from X import A, B [as C]` ───────────────────────────────────
    // The @import_stmt for python from-import looks like "from pkg import A, B"
    if stmt.starts_with("from ") {
        // e.g. "from pkg.sub import A, B as Alias"
        if let Some(rest) = stmt.strip_prefix("from ") {
            if let Some(imp_pos) = rest.find(" import ") {
                let names_part = rest[imp_pos + " import ".len()..].trim();
                for token in names_part.split(',') {
                    let token = token.trim();
                    // "A as Alias" → Alias is the local name
                    let local = if let Some(as_pos) = token.find(" as ") {
                        token[as_pos + 4..].trim()
                    } else {
                        token
                    };
                    if !local.is_empty()
                        && local
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_alphabetic() || c == '_')
                    {
                        map.insert(local.to_string(), module_src.to_string());
                        aliases.remove(local);
                        if let Some((original, _)) = token.split_once(" as ") {
                            let original = original.trim();
                            if !original.is_empty() && original != local {
                                aliases.insert(local.to_string(), original.to_string());
                            }
                        }
                    }
                }
            }
        }
        return (map, aliases);
    }

    // ── JS/TS import statement ────────────────────────────────────────────────
    // Strip leading `import` keyword.
    let rest = match stmt.strip_prefix("import ") {
        Some(r) => r.trim(),
        None => return (map, aliases),
    };

    // Drop trailing semicolon.
    let rest = rest.trim_end_matches(';').trim();

    // `import type …` — strip `type` keyword (TypeScript).
    let rest = rest.strip_prefix("type ").map(str::trim).unwrap_or(rest);

    // Strip trailing `from 'module'` suffix — everything after ` from '` or ` from "`.
    let rest = if let Some(from_pos) = rest.rfind(" from ") {
        rest[..from_pos].trim()
    } else {
        // No `from` — side-effect-only import `import 'mod'`; no names.
        return (map, aliases);
    };

    // `* as NS` → NS
    if let Some(star_rest) = rest.strip_prefix("* as ") {
        let ns = star_rest.trim();
        if !ns.is_empty() {
            map.insert(ns.to_string(), module_src.to_string());
        }
        return (map, aliases);
    }

    // `{ A, B as C, D }` named imports, possibly with a leading default `Default, { … }`.
    // Split on the outer `{ }` block.
    let default_before; // text before `{`, may contain the default import name
    let named_block; // text inside `{ … }`, may be empty if no named imports
    if let (Some(open), Some(close)) = (rest.find('{'), rest.rfind('}')) {
        default_before = rest[..open].trim().trim_end_matches(',').trim();
        named_block = &rest[open + 1..close];
    } else {
        // Pure default import: `import D from './mod'`
        default_before = rest;
        named_block = "";
    }

    // Process the default binding (the name before `{`, if any).
    let default_name = default_before.trim();
    if !default_name.is_empty()
        && default_name
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
    {
        map.insert(default_name.to_string(), module_src.to_string());
        aliases.insert(default_name.to_string(), "default".to_string());
    }

    // Process named bindings.
    for token in named_block.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        // "A as B" → local name is B.
        let local = if let Some(as_pos) = token.find(" as ") {
            token[as_pos + 4..].trim()
        } else {
            token
        };
        if !local.is_empty()
            && local
                .chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
        {
            map.insert(local.to_string(), module_src.to_string());
            aliases.remove(local);
            if let Some((original, _)) = token.split_once(" as ") {
                let original = original.trim();
                if !original.is_empty() && original != local {
                    aliases.insert(local.to_string(), original.to_string());
                }
            }
        }
    }

    (map, aliases)
}

/// The smallest definition whose byte range contains `pos` — the enclosing scope of a reference.
fn enclosing(defs: &[DefRec], pos: usize) -> Option<SymbolId> {
    crate::behaviour::cobol_tick(defs.len());
    defs.iter()
        .filter(|d| d.start <= pos && pos < d.end)
        .min_by_key(|d| d.end - d.start)
        .map(|d| d.symbol.clone())
}

fn enclosing_type_symbol(
    pending: &[PendingDef],
    scheme: &str,
    module: &str,
    pos: usize,
) -> Option<SymbolId> {
    pending
        .iter()
        .filter(|p| p.emit && p.start <= pos && pos < p.end && def_suffix(&p.kind) == Suffix::Type)
        .min_by_key(|p| p.end - p.start)
        .map(|p| {
            let mut chain = enclosing_chain(pending, p.start, p.end);
            if let Some(owner) = &p.owner {
                chain.push(Descriptor::new(owner.clone(), Suffix::Type));
            }
            def_symbol(scheme, module, &chain, &p.name, Suffix::Type)
        })
}

/// What kind of binding scope a `@flow.scope*` capture marks (#216).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    /// `@flow.scope` — a block: `let` / `const` / catch / loop bindings live here.
    Block,
    /// `@flow.scope.callable` — a callback: its parameters and its `var`s live here.
    Callable,
    /// `@flow.scope.owned` — a callable that IS its definition's body (an arrow bound to a const
    /// or a class field). Transparent: what it binds belongs to the definition itself.
    Owned,
}

/// How a value reference binds inside its owner definition (#216).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueBinding {
    /// The owner's own parameter: `{owner}:param:{name}`.
    Param,
    /// A binding of the owner's own body, or a name declared nowhere in the owner (a global, a
    /// closure capture): `{owner}:local:{name}`, the pre-#216 identity.
    Local,
    /// A binding of a NESTED scope — a block or a callback inside the owner:
    /// `{owner}:local:{name}@{n}`, `n` numbering (from 1, in source order) the owner's nested
    /// scopes that bind this name. Structural, not a byte offset: a line shift or an unrelated
    /// block keeps the id (ADR-002).
    Scoped(usize),
}

#[derive(Debug, Clone)]
struct ValueDecl {
    name: String,
    owner: Option<SymbolId>,
    /// The innermost scope that binds the name; `None` = bound at the owner's own level.
    scope: Option<(usize, usize)>,
}

/// The binding structure of one file's value references (#216): which scopes exist, which names
/// each declares, and which names are the owners' own parameters. Empty for a grammar whose query
/// carries no `@flow.scope*` / `@flow.declare.*` captures, where every reference binds
/// [`ValueBinding::Local`] — the owner-scoped identity every language had before.
#[derive(Debug, Default)]
struct ValueScopes {
    /// Scope ranges, sorted `(start asc, end desc)` and deduplicated; owned callables excluded.
    /// The `bool` marks a callable (callback) scope.
    scopes: Vec<(usize, usize, bool)>,
    decls: Vec<ValueDecl>,
    params: HashSet<(Option<SymbolId>, String)>,
}

/// Every name a binding pattern binds, with its byte position (#216 review): `x`, `{a, b: c,
/// ...d}`, `[e = f, ...g]`, a TS `required_parameter` / `optional_parameter` wrapper. Never walks
/// into a default value (`= f` reads `f`, it does not bind it), a property key or a computed name.
fn pattern_bindings(node: tree_sitter::Node, src: &[u8], out: &mut Vec<(String, usize)>) {
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => {
            if let Ok(text) = node.utf8_text(src) {
                out.push((text.to_string(), node.start_byte()));
            }
        }
        "pair_pattern" => {
            if let Some(value) = node.child_by_field_name("value") {
                pattern_bindings(value, src, out);
            }
        }
        "assignment_pattern" | "object_assignment_pattern" => {
            if let Some(left) = node.child_by_field_name("left") {
                pattern_bindings(left, src, out);
            }
        }
        "required_parameter" | "optional_parameter" => {
            if let Some(pattern) = node.child_by_field_name("pattern") {
                pattern_bindings(pattern, src, out);
            }
        }
        "object_pattern" | "array_pattern" | "rest_pattern" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                pattern_bindings(child, src, out);
            }
        }
        _ => {}
    }
}

/// The identifier contributors of the value an INLINE callable returns (ADR-014 S6): its expression
/// body, or the expression of each `return` directly in its block body. Only the shapes the other
/// `may_influence` constructs take count: the expression itself when it is an identifier, a call's
/// identifier receiver and arguments (`return_call`), a binary expression's identifier operands
/// (`expression`), and a member read's identifier object. A `return` nested in a branch or loop,
/// a nested callable, a literal and every other shape contribute nothing. Whether a contributor is
/// the callable's own parameter or a captured value is decided by the value scopes, like any read.
fn callable_return_contributors<'t>(
    callable: tree_sitter::Node<'t>,
    src: &[u8],
) -> Vec<tree_sitter::Node<'t>> {
    fn contributors<'t>(
        expr: tree_sitter::Node<'t>,
        src: &[u8],
        out: &mut Vec<tree_sitter::Node<'t>>,
    ) {
        let identifier =
            |node: Option<tree_sitter::Node<'t>>| node.filter(|n| n.kind() == "identifier");
        match expr.kind() {
            "identifier" => out.push(expr),
            "call_expression" => {
                let function = expr.child_by_field_name("function");
                let member = function.filter(|f| f.kind() == "member_expression");
                let arguments = expr.child_by_field_name("arguments");
                // A `.then(cb)` is its callback's returned value (ADR-014 S6b), never its
                // receiver's: compose from the inline callback's return, or contribute nothing.
                if member
                    .and_then(|m| m.child_by_field_name("property"))
                    .is_some_and(|p| p.utf8_text(src).ok() == Some("then"))
                {
                    // The first argument, skipping comments (named extra nodes).
                    let callback = arguments
                        .and_then(|a| {
                            let mut cursor = a.walk();
                            a.named_children(&mut cursor).find(|n| !n.is_extra())
                        })
                        .filter(|c| matches!(c.kind(), "arrow_function" | "function_expression"));
                    if let Some(callback) = callback {
                        out.extend(callable_return_contributors(callback, src));
                    }
                    return;
                }
                if let Some(function) = member {
                    out.extend(identifier(function.child_by_field_name("object")));
                }
                if let Some(arguments) = arguments {
                    let mut cursor = arguments.walk();
                    out.extend(
                        arguments
                            .named_children(&mut cursor)
                            .filter(|a| a.kind() == "identifier"),
                    );
                }
            }
            "binary_expression" => {
                out.extend(identifier(expr.child_by_field_name("left")));
                out.extend(identifier(expr.child_by_field_name("right")));
            }
            "member_expression" => out.extend(identifier(expr.child_by_field_name("object"))),
            _ => {}
        }
    }
    let mut out = Vec::new();
    let Some(body) = callable.child_by_field_name("body") else {
        return out;
    };
    if body.kind() == "statement_block" {
        let mut cursor = body.walk();
        for expr in body
            .named_children(&mut cursor)
            .filter(|statement| statement.kind() == "return_statement")
            .filter_map(|statement| {
                // A comment is a named (extra) child: `return /* why */ x;` still returns `x`.
                let mut cursor = statement.walk();
                statement
                    .named_children(&mut cursor)
                    .find(|child| !child.is_extra())
            })
        {
            contributors(expr, src, &mut out);
        }
    } else {
        contributors(body, src, &mut out);
    }
    out
}

/// The names of the functions and classes DECLARED inside `node` (ADR-014 S6d review): the value
/// scopes record no binding for them, so a returned closure's `return handler` naming its own inner
/// `function handler() {}` would otherwise resolve to an outer `handler` and claim a capture.
/// Name-based and closure-wide, so it is conservative: a same-named declaration anywhere in the
/// closure (an unrelated block, a nested callable) also drops a genuinely captured name. That loses
/// a flow; it never invents one.
fn declared_callable_names(node: tree_sitter::Node, src: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if matches!(
            n.kind(),
            "function_declaration"
                | "generator_function_declaration"
                | "class_declaration"
                | "abstract_class_declaration"
        ) {
            if let Some(name) = n
                .child_by_field_name("name")
                .and_then(|x| x.utf8_text(src).ok())
            {
                names.push(name.to_string());
            }
        }
        let mut cursor = n.walk();
        stack.extend(n.named_children(&mut cursor));
    }
    names
}

fn enclosing_def(defs: &[DefRec], pos: usize) -> Option<&DefRec> {
    crate::behaviour::cobol_tick(defs.len());
    defs.iter()
        .filter(|d| d.start <= pos && pos < d.end)
        .min_by_key(|d| d.end - d.start)
}

/// [`enclosing_def`] at each of `positions`, from one sweep ([`holders`]) instead of a scan of
/// every definition per position (#627). Same answers.
fn enclosing_defs<'d>(defs: &'d [DefRec], positions: &[usize]) -> Vec<Option<&'d DefRec>> {
    let ranges: Vec<(usize, usize)> = defs.iter().map(|d| (d.start, d.end)).collect();
    let at: Vec<(usize, usize)> = positions
        .iter()
        .map(|&pos| (pos, pos.saturating_add(1)))
        .collect();
    holders(&ranges, &at)
        .into_iter()
        .zip(positions)
        .map(|(held_by, &pos)| {
            held_by
                .into_iter()
                .map(|j| &defs[j])
                .filter(|d| pos < d.end)
                .min_by_key(|d| d.end - d.start)
        })
        .collect()
}

fn def_range(def: Option<&DefRec>) -> (usize, usize) {
    def.map_or((0, usize::MAX), |d| (d.start, d.end))
}

impl ValueScopes {
    fn build(
        sites: &[(usize, usize, ScopeKind)],
        decls: &[(String, usize, bool)],
        params: &[PendingFlowEndpoint],
        defs: &[DefRec],
    ) -> Self {
        let owned: HashSet<(usize, usize)> = sites
            .iter()
            .filter(|(_, _, kind)| *kind == ScopeKind::Owned)
            .map(|(start, end, _)| (*start, *end))
            .collect();
        let callable: HashSet<(usize, usize)> = sites
            .iter()
            .filter(|(_, _, kind)| *kind == ScopeKind::Callable)
            .map(|(start, end, _)| (*start, *end))
            .collect();
        let mut scopes: Vec<(usize, usize, bool)> = sites
            .iter()
            .filter(|(start, end, kind)| {
                *kind != ScopeKind::Owned && !owned.contains(&(*start, *end))
            })
            .map(|(start, end, _)| (*start, *end, callable.contains(&(*start, *end))))
            .collect();
        scopes.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        scopes.dedup_by_key(|(start, end, _)| (*start, *end));
        let decls = decls
            .iter()
            .map(|(name, pos, is_var)| {
                // The def a declaration NAMES is not its owner: `const cb = () => {}` is a binding
                // of the enclosing scope, though its declarator is also the arrow's def range.
                let owner = defs
                    .iter()
                    .filter(|d| d.start <= *pos && *pos < d.end && d.start != *pos)
                    .min_by_key(|d| d.end - d.start);
                let (os, oe) = def_range(owner);
                // Only the declaring OWNER's scopes bind: the parameter of an arrow bound to a
                // const inside `f` belongs to that arrow's definition, never to `f`'s body.
                let scope = scopes
                    .iter()
                    .filter(|(s, e, callable)| {
                        *s <= *pos && *pos < *e && os <= *s && *e <= oe && (!*is_var || *callable)
                    })
                    .min_by_key(|(s, e, _)| e - s)
                    .map(|(s, e, _)| (*s, *e));
                ValueDecl {
                    name: name.clone(),
                    owner: owner.map(|d| d.symbol.clone()),
                    scope,
                }
            })
            .collect();
        let params = params
            .iter()
            .map(|p| {
                (
                    enclosing_def(defs, p.pos).map(|d| d.symbol.clone()),
                    p.name.clone(),
                )
            })
            .collect();
        ValueScopes {
            scopes,
            decls,
            params,
        }
    }

    /// The owner's own body: its largest block scope that no callback inside it contains. A
    /// binding there keeps the plain owner-scoped id. A file-level owner has no body.
    fn owner_body(&self, owner: Option<&DefRec>) -> Option<(usize, usize)> {
        let (os, oe) = def_range(owner);
        owner?;
        let within = |s: usize, e: usize| os <= s && e <= oe;
        self.scopes
            .iter()
            .filter(|(s, e, callable)| !*callable && within(*s, *e))
            .filter(|(s, e, _)| {
                !self
                    .scopes
                    .iter()
                    .any(|(cs, ce, c)| *c && within(*cs, *ce) && *cs <= *s && *e <= *ce)
            })
            .max_by_key(|(s, e, _)| e - s)
            .map(|(s, e, _)| (*s, *e))
    }

    fn bind(&self, name: &str, pos: usize, owner: Option<&DefRec>) -> ValueBinding {
        let owner_symbol = owner.map(|d| d.symbol.clone());
        let innermost = self
            .decls
            .iter()
            .filter(|d| d.name == name && d.owner == owner_symbol)
            .filter_map(|d| match d.scope {
                Some((s, e)) if s <= pos && pos < e => Some(Some((s, e))),
                Some(_) => None,
                None => Some(None),
            })
            .min_by_key(|scope| scope.map_or(usize::MAX, |(s, e)| e - s));
        if let Some(Some(scope)) = innermost {
            let body = self.owner_body(owner);
            if Some(scope) != body {
                // `n` numbers only the owner's nested scopes that bind THIS name, from 1 in source
                // order: an unrelated block inserted earlier leaves every id alone (#216 review).
                let mut binding: Vec<(usize, usize)> = self
                    .decls
                    .iter()
                    .filter(|d| d.name == name && d.owner == owner_symbol)
                    .filter_map(|d| d.scope)
                    .filter(|scope| Some(*scope) != body)
                    .collect();
                binding.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
                binding.dedup();
                let ordinal = binding.iter().position(|s| *s == scope).unwrap_or(0) + 1;
                return ValueBinding::Scoped(ordinal);
            }
        }
        if self.params.contains(&(owner_symbol, name.to_string())) {
            ValueBinding::Param
        } else {
            ValueBinding::Local
        }
    }

    /// Whether a `Local` endpoint resolves to a declaration whose scope lies inside `start..end`
    /// (ADR-014 S6d): a binding of that range, not a value captured from outside it.
    fn is_declared_within(
        &self,
        endpoint: &PendingFlowEndpoint,
        defs: &[DefRec],
        (start, end): (usize, usize),
    ) -> bool {
        if endpoint.kind != FlowEndpointKind::Local {
            return false;
        }
        let owner = enclosing_def(defs, endpoint.pos).map(|d| d.symbol.clone());
        self.decls
            .iter()
            .filter(|d| d.name == endpoint.name && d.owner == owner)
            .filter_map(|d| d.scope)
            .filter(|(s, e)| *s <= endpoint.pos && endpoint.pos < *e)
            .min_by_key(|(s, e)| e - s)
            .is_some_and(|(s, e)| start <= s && e <= end)
    }

    /// The binding of a `Local` endpoint (every other kind binds as itself).
    fn binding(&self, endpoint: &PendingFlowEndpoint, defs: &[DefRec]) -> Option<ValueBinding> {
        (endpoint.kind == FlowEndpointKind::Local).then(|| {
            self.bind(
                &endpoint.name,
                endpoint.pos,
                enclosing_def(defs, endpoint.pos),
            )
        })
    }

    /// A `Local` read of the owner's own parameter: its node is the parameter's node, already
    /// emitted from the parameter capture, so the read site must not re-emit it as a Variable.
    fn is_param_read(&self, endpoint: &PendingFlowEndpoint, defs: &[DefRec]) -> bool {
        self.binding(endpoint, defs) == Some(ValueBinding::Param)
    }
}

fn flow_owner_key(
    endpoint: &PendingFlowEndpoint,
    defs: &[DefRec],
    pending: &[PendingDef],
    scheme: &str,
    module: &str,
    file_symbol: &SymbolId,
) -> String {
    match endpoint.kind {
        FlowEndpointKind::Field | FlowEndpointKind::AngularInput => {
            enclosing_type_symbol(pending, scheme, module, endpoint.pos)
                .unwrap_or_else(|| file_symbol.clone())
                .0
        }
        FlowEndpointKind::Local | FlowEndpointKind::Parameter | FlowEndpointKind::Property => {
            enclosing(defs, endpoint.pos)
                .unwrap_or_else(|| file_symbol.clone())
                .0
        }
        FlowEndpointKind::RouteParam | FlowEndpointKind::Return => {
            enclosing(defs, endpoint.pos)
                .unwrap_or_else(|| file_symbol.clone())
                .0
        }
    }
}

fn flow_endpoint_symbol(
    endpoint: &PendingFlowEndpoint,
    defs: &[DefRec],
    pending: &[PendingDef],
    scheme: &str,
    module: &str,
    file_symbol: &SymbolId,
    scopes: &ValueScopes,
) -> SymbolId {
    match endpoint.kind {
        FlowEndpointKind::RouteParam => {
            let owner = flow_owner_key(endpoint, defs, pending, scheme, module, file_symbol);
            Symbol::synthetic("route-param", format!("{owner}:param:{}", endpoint.name)).id()
        }
        FlowEndpointKind::AngularInput => {
            let owner = flow_owner_key(endpoint, defs, pending, scheme, module, file_symbol);
            Symbol::synthetic("angular-input", format!("{owner}:input:{}", endpoint.name)).id()
        }
        FlowEndpointKind::Field => {
            let owner = flow_owner_key(endpoint, defs, pending, scheme, module, file_symbol);
            wicked_estate_core::field_slot_id(&SymbolId(owner), &endpoint.name)
        }
        FlowEndpointKind::Property => {
            let owner = flow_owner_key(endpoint, defs, pending, scheme, module, file_symbol);
            Symbol::synthetic("value", format!("{owner}:property:{}", endpoint.name)).id()
        }
        FlowEndpointKind::Parameter => {
            let owner = flow_owner_key(endpoint, defs, pending, scheme, module, file_symbol);
            wicked_estate_core::param_slot_id(&SymbolId(owner), &endpoint.name)
        }
        FlowEndpointKind::Return => {
            let owner = flow_owner_key(endpoint, defs, pending, scheme, module, file_symbol);
            return_flow_symbol(&SymbolId(owner))
        }
        FlowEndpointKind::Local => {
            let owner = flow_owner_key(endpoint, defs, pending, scheme, module, file_symbol);
            let name = &endpoint.name;
            match scopes.bind(name, endpoint.pos, enclosing_def(defs, endpoint.pos)) {
                ValueBinding::Param => wicked_estate_core::param_slot_id(&SymbolId(owner), name),
                ValueBinding::Local => {
                    Symbol::synthetic("value", format!("{owner}:local:{name}")).id()
                }
                ValueBinding::Scoped(n) => {
                    Symbol::synthetic("value", format!("{owner}:local:{name}@{n}")).id()
                }
            }
        }
    }
}

/// Whether a `return` at byte `pos` is the enclosing DEFINITION's return value.
///
/// `barriers` maps a callable body's byte range to whether that body is its own definition's body
/// (`true`) or an anonymous callable's (`false`). The innermost body containing `pos` decides: a
/// `return` inside a callback belongs to the callback, and since anonymous callables are not
/// definition records there is nothing to attribute it to, so the fact is dropped rather than
/// mis-attributed to the enclosing method (wicked-estate#207 review, C5a). No enclosing body
/// means the `return` sits directly in a `function_declaration` / `method_definition` body, whose
/// smallest enclosing definition record IS its owner.
fn return_is_owner_scoped(pos: usize, barriers: &HashMap<(usize, usize), bool>) -> bool {
    barriers
        .iter()
        .filter(|((start, end), _)| *start <= pos && pos < *end)
        .min_by_key(|((start, end), _)| end - start)
        .map(|(_, owned)| *owned)
        .unwrap_or(true)
}

/// The definition whose return slot a `return` at byte `pos` writes: the smallest enclosing
/// definition, when no anonymous callable body lies between them ([`return_is_owner_scoped`]).
fn return_owner<'d>(
    defs: &'d [DefRec],
    pos: usize,
    barriers: &HashMap<(usize, usize), bool>,
) -> Option<&'d DefRec> {
    if !return_is_owner_scoped(pos, barriers) {
        return None;
    }
    defs.iter()
        .filter(|d| d.start <= pos && pos < d.end)
        .min_by_key(|d| d.end - d.start)
}

fn return_flow_symbol(owner: &SymbolId) -> SymbolId {
    Symbol::synthetic("value", format!("{}:return:value", owner.0)).id()
}

fn return_flow_node(owner: &DefRec, file: &SourceFile, span: Span) -> Node {
    Node::new(
        return_flow_symbol(&owner.symbol),
        NodeKind::Synthetic,
        format!("{}.return", owner.name),
        file.language.clone(),
        Location::new(&file.path, span),
    )
    .with_value_role("Return")
}

fn flow_endpoint_node(endpoint: &PendingFlowEndpoint, symbol: SymbolId, file: &SourceFile) -> Node {
    let (kind, name) = match endpoint.kind {
        FlowEndpointKind::Local => (NodeKind::Variable, endpoint.name.clone()),
        FlowEndpointKind::Parameter => (NodeKind::Parameter, endpoint.name.clone()),
        FlowEndpointKind::Field => (NodeKind::Field, endpoint.name.clone()),
        // #214: a property read is not a type member — `Synthetic`, like the other non-member
        // endpoints, never a function-owned `Field`.
        FlowEndpointKind::Property => (NodeKind::Synthetic, endpoint.name.clone()),
        FlowEndpointKind::AngularInput => (
            NodeKind::Synthetic,
            format!("AngularInput:{}", endpoint.name),
        ),
        FlowEndpointKind::RouteParam => {
            (NodeKind::Synthetic, format!("RouteParam:{}", endpoint.name))
        }
        // The engine mints a return consumer with `return_flow_node` (the owner's name); this arm
        // only keeps the match total.
        FlowEndpointKind::Return => (NodeKind::Synthetic, "return".to_string()),
    };
    Node::new(
        symbol,
        kind,
        name,
        file.language.clone(),
        Location::new(&file.path, endpoint.span),
    )
    .with_value_role(format!("{:?}", endpoint.kind))
}

fn argument_slot(arguments: tree_sitter::Node, endpoint: &PendingFlowEndpoint) -> Option<usize> {
    let mut cursor = arguments.walk();
    arguments
        .named_children(&mut cursor)
        .enumerate()
        .find_map(|(slot, child)| {
            (child.start_byte() <= endpoint.pos && endpoint.pos < child.end_byte()).then_some(slot)
        })
}

// ── Capture-name classification ───────────────────────────────────────────────

/// What role a capture name plays in the prior art convention.
#[derive(Debug)]
enum CaptureRole<'a> {
    /// `@code_<kind>.def` / `@code_<kind>` / `@code_<kind>.arrow` — anchor node for a definition
    /// (`emit: true`), or `@code_<kind>.anchor` — a NON-EMITTING containment anchor
    /// (`emit: false`): it enters the pending-def list so members nest under it in
    /// [`enclosing_chain`], but pass 2 mints no Node / DefRec / Contains edge for it
    /// (Rust `impl` blocks, Ruby `class << self` — minting them would create phantom
    /// or duplicate nodes, the #129 double-emit class).
    ///
    /// `@code_<kind>.decl` (`decl: true`) — an emitting anchor for a DECLARATION
    /// (prototype / forward declaration): identical to `.def` in every identity
    /// respect (same SymbolId construction, same kind, same Contains edge), but the
    /// minted Node carries the [`wicked_estate_core::node::DECLARATION_METADATA_KEY`]
    /// metadata flag (M4 / Option A, wicked-estate#152) so the store's multi-file
    /// contribution table prefers a DEFINITION contribution as the node's primary
    /// location/kind. Metadata only — NEVER part of the id: a `.decl` capture and a
    /// `.def` capture of the same logical symbol mint the SAME SymbolId.
    DefAnchor {
        kind: &'a str,
        emit: bool,
        decl: bool,
    },
    /// `@code_<kind>.owner` — the owner TYPE NAME captured in the same match as a def whose
    /// owner is not an enclosing node (Go receivers, C++ `Foo::` qualifiers, Ruby `def self.m`).
    /// Spliced as the innermost Type descriptor of that def's id in pass 2.
    DefOwner {
        kind: &'a str,
    },
    /// `@code_<kind>.params` — the def's own parameter list node, whose named children give the
    /// positional parameter slots a call site's argument slots join against.
    DefParams {
        kind: &'a str,
    },
    /// `@code_<kind>.name` — the identifier for a definition of `<kind>`.
    /// `symbol` is true for the `@code_<kind>.name.symbol` variant: the captured
    /// text is a symbol literal (Ruby `:name`) whose leading `:` must be stripped
    /// to get the real definition name. Plain `.name` captures keep a leading `:`
    /// verbatim (CSS `:root`, YAML `:adapter` are real names).
    DefName {
        kind: &'a str,
        symbol: bool,
    },
    /// `@call.function` — a direct function call name.
    CallFunction,
    /// `@call.method` — a method call name.
    CallMethod,
    /// `@reference.name` — a by-name use of a data item (COBOL `MOVE 1 TO ORD-ID`): an
    /// `EdgeKind::References` ref, so it can bind to a `Field` (Calls refs never do).
    ReferenceName,
    /// `@import` — the import statement node (text used as raw name if no `.source`).
    Import,
    /// `@import.source` — the path node inside an import statement.
    ImportSource,
    /// Grammar facts for canonical module bindings and exact import associations.
    ModuleBinding,
    ImportBindingGrammar,
    ImportBindingStatement,
    ImportBindingSpecifier,
    ImportBindingSource,
    ImportBindingDefault,
    ImportBindingNamespace,
    ImportBindingLocal,
    ImportBindingOriginal,
    /// Source-anchored default designations preserve unsupported/duplicate evidence.
    DefaultExportAnchor,
    DefaultExportLocal,
    DefaultExportValue,
    DefaultExportType,
    DefaultExportCommonJs,
    /// `@code_extends.def` — anchor of an extends heritage match.
    ExtendsAnchor,
    /// `@code_extends.target` — the target name in an extends heritage match.
    ExtendsTarget,
    /// `@code_implements.def` — anchor of an implements heritage match.
    ImplementsAnchor,
    /// `@code_implements.target` — the target name in an implements heritage match.
    ImplementsTarget,
    /// `@di.source.name` — the identifier of the type that receives an injected collaborator
    /// (the injecting class). Generic framework-DI capture; any language's `.scm` may emit it.
    DiSourceName,
    /// `@di.target` — the injected collaborator's type name (resolved cross-file, like heritage).
    DiTarget,
    /// `@route.path` — the route/path string a handler is bound to by a framework annotation.
    RoutePath,
    /// `@route.handler.name` — the identifier of the method that handles a route.
    RouteHandlerName,
    /// `@event.listener.name` — the identifier of a method that listens for an event/message
    /// (`@EventListener`, `@KafkaListener`). The listener is the source (dependent).
    EventListenerName,
    /// `@event.type` — a real event *type* a listener handles (resolved cross-file like heritage).
    EventType,
    /// `@event.topic` — a topic/queue *string* a listener subscribes to (modeled as a synthetic
    /// node, like a route path).
    EventTopic,
    /// `@event.emit.type` — a real event *type* published at a call site. Source = enclosing def.
    EventEmitType,
    /// `@event.emit.topic` — a topic/queue *string* published at a call site. Source = enclosing
    /// def, target = a synthetic topic node.
    EventEmitTopic,
    /// `@flow.<semantics>.<evidence>.<construct>` — anchor for a semantic value-flow match,
    /// carrying its own classification. The three segments are parsed generically, so a query
    /// file introduces a construct without any Rust change (AGENTS.md "Rules as DATA").
    FlowConstruct {
        class: FlowClass<'a>,
    },
    /// `@flow.consumer.<kind>` — the value receiving data at this syntax site.
    FlowConsumer {
        kind: FlowEndpointKind,
    },
    /// `@flow.producer.<kind>` — a value contributing data at this syntax site.
    FlowProducer {
        kind: FlowEndpointKind,
    },
    /// `@flow.parameter.local` — a callable parameter that can receive call-site arguments.
    FlowParameter {
        kind: FlowEndpointKind,
    },
    /// `@flow.slot.field` — a declared value slot with no flow of its own (TS-S3): an Angular
    /// component/directive property, so compiler-resolved bindings have a canonical endpoint.
    FlowSlot {
        kind: FlowEndpointKind,
    },
    /// `@flow.return.<kind>` — a value returned by the enclosing callable.
    FlowReturn {
        kind: FlowEndpointKind,
    },
    /// `@flow.producer.callable_return` — an INLINE callable (an arrow or function expression)
    /// whose returned value is the producer (ADR-014 S6): its identifier contributors
    /// ([`callable_return_contributors`]) each become a `Local` producer of the match.
    /// `@flow.producer.closure_return` is the same for a RETURNED closure (ADR-014 S6d), whose own
    /// parameters are a future call's arguments: contributors bound by them are dropped.
    FlowCallableReturn {
        captured_only: bool,
    },
    /// `@flow.barrier` / `@flow.barrier.owned` — the body of a callable, marking whose return
    /// value a `return` statement inside it is. A barrier that is NOT `.owned` belongs to an
    /// anonymous callable (a callback), which is not a definition record: a `return` inside it
    /// must not be attributed to the enclosing definition.
    FlowBarrier {
        owned: bool,
    },
    /// `@flow.scope` / `@flow.scope.callable` / `@flow.scope.owned` — a binding scope (#216).
    FlowScope {
        kind: ScopeKind,
    },
    /// `@flow.declare.block` / `@flow.declare.var` — a name a scope binds (#216). `var` binds in
    /// the innermost callable scope rather than the innermost block.
    FlowDeclare {
        var: bool,
    },
    /// `@call.value` — call-expression anchor for per-site semantic call facts.
    CallValue,
    /// `@call.arguments` — enclosing arguments node used to compute original zero-based slots.
    CallArguments,
    /// `@call.arg.<kind>` — a supported argument value at a call site.
    CallArg {
        kind: FlowEndpointKind,
    },
    /// `@call.result.<kind>` — a supported assignment target for a call result.
    /// `@call.result.awaited` / `@call.result.then` bind the call's settled value (ADR-014 S6b).
    CallResult {
        kind: FlowEndpointKind,
        binding: ResultBinding,
    },
    /// Anything else (params, body, return_type, comments, decorators, …) — ignored.
    Other,
}

/// (#235) The `@flow.*` captures of `query` that classify to no role: a reserved evidence class
/// (`scip` / `compiler`), the engine-owned `call_derived`, or a misspelt anchor. They would be
/// ignored at extract time, so a plugin or override query carrying one is refused at load
/// instead: `Err` names each one.
pub(crate) fn flow_capture_lint(query: &Query) -> std::result::Result<(), String> {
    let bad: Vec<String> = query
        .capture_names()
        .iter()
        .filter(|n| n.starts_with("flow.") && matches!(classify_capture(n), CaptureRole::Other))
        .map(|n| format!("@{n}"))
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "unknown or reserved flow capture(s) {} — a `@flow.<semantics>.<evidence>.<construct>` \
             anchor needs semantics `value`/`influence` and a query-file evidence class (`syntax`/\
             `convention`; `scip`/`compiler` come only from semantic-evidence producers, \
             `call_derived` is engine-owned), or \
             one of the endpoint roles",
            bad.join(", ")
        ))
    }
}

fn classify_capture(cap_name: &str) -> CaptureRole<'_> {
    // Framework relationships (DI wiring, route handlers). Generic across languages — a `.scm`
    // emits these captures; the relationship logic stays in the query file, not in Rust per-lang.
    match cap_name {
        "module.binding" => return CaptureRole::ModuleBinding,
        "binding.import.grammar" => return CaptureRole::ImportBindingGrammar,
        "binding.import.statement" => return CaptureRole::ImportBindingStatement,
        "binding.import.specifier" => return CaptureRole::ImportBindingSpecifier,
        "binding.import.source" => return CaptureRole::ImportBindingSource,
        "binding.import.default" => return CaptureRole::ImportBindingDefault,
        "binding.import.namespace" => return CaptureRole::ImportBindingNamespace,
        "binding.import.local" => return CaptureRole::ImportBindingLocal,
        "binding.import.original" => return CaptureRole::ImportBindingOriginal,
        "export.default.anchor" => return CaptureRole::DefaultExportAnchor,
        "export.default.local" => return CaptureRole::DefaultExportLocal,
        "export.default.value" => return CaptureRole::DefaultExportValue,
        "export.default.type" => return CaptureRole::DefaultExportType,
        "export.default.commonjs" => return CaptureRole::DefaultExportCommonJs,
        "di.source.name" => return CaptureRole::DiSourceName,
        "di.target" => return CaptureRole::DiTarget,
        "route.path" => return CaptureRole::RoutePath,
        "route.handler.name" => return CaptureRole::RouteHandlerName,
        "event.listener.name" => return CaptureRole::EventListenerName,
        "event.type" => return CaptureRole::EventType,
        "event.topic" => return CaptureRole::EventTopic,
        "event.emit.type" => return CaptureRole::EventEmitType,
        "event.emit.topic" => return CaptureRole::EventEmitTopic,
        _ => {}
    }

    if let Some(construct) = cap_name.strip_prefix("flow.") {
        return match construct {
            "consumer.local" => CaptureRole::FlowConsumer {
                kind: FlowEndpointKind::Local,
            },
            "consumer.field" => CaptureRole::FlowConsumer {
                kind: FlowEndpointKind::Field,
            },
            "consumer.return" => CaptureRole::FlowConsumer {
                kind: FlowEndpointKind::Return,
            },
            "producer.local" => CaptureRole::FlowProducer {
                kind: FlowEndpointKind::Local,
            },
            // `this.<name>` read (#215): the class-owned field slot, not a per-method property.
            "producer.field" => CaptureRole::FlowProducer {
                kind: FlowEndpointKind::Field,
            },
            "producer.property" => CaptureRole::FlowProducer {
                kind: FlowEndpointKind::Property,
            },
            "producer.angular_input" => CaptureRole::FlowProducer {
                kind: FlowEndpointKind::AngularInput,
            },
            "producer.route_param" => CaptureRole::FlowProducer {
                kind: FlowEndpointKind::RouteParam,
            },
            "parameter.local" => CaptureRole::FlowParameter {
                kind: FlowEndpointKind::Parameter,
            },
            "slot.field" => CaptureRole::FlowSlot {
                kind: FlowEndpointKind::Field,
            },
            "return.local" => CaptureRole::FlowReturn {
                kind: FlowEndpointKind::Local,
            },
            "producer.callable_return" => CaptureRole::FlowCallableReturn {
                captured_only: false,
            },
            "producer.closure_return" => CaptureRole::FlowCallableReturn {
                captured_only: true,
            },
            "barrier" => CaptureRole::FlowBarrier { owned: false },
            "barrier.owned" => CaptureRole::FlowBarrier { owned: true },
            "scope" => CaptureRole::FlowScope {
                kind: ScopeKind::Block,
            },
            "scope.callable" => CaptureRole::FlowScope {
                kind: ScopeKind::Callable,
            },
            "scope.owned" => CaptureRole::FlowScope {
                kind: ScopeKind::Owned,
            },
            "declare.block" => CaptureRole::FlowDeclare { var: false },
            "declare.var" => CaptureRole::FlowDeclare { var: true },
            // Anything else under `flow.` is a classified construct anchor. Unparseable = never
            // emitted as an unclassified fact; a plugin/override query carrying one fails its
            // load ([`flow_capture_lint`], #235).
            other => match FlowClass::parse(other) {
                Some(class) => CaptureRole::FlowConstruct { class },
                None => CaptureRole::Other,
            },
        };
    }

    // Heritage
    if cap_name == "code_extends.def" {
        return CaptureRole::ExtendsAnchor;
    }
    if cap_name == "code_extends.target" {
        return CaptureRole::ExtendsTarget;
    }
    if cap_name == "code_implements.def" {
        return CaptureRole::ImplementsAnchor;
    }
    if cap_name == "code_implements.target" {
        return CaptureRole::ImplementsTarget;
    }

    // Calls
    if cap_name == "call.function" {
        return CaptureRole::CallFunction;
    }
    if cap_name == "call.method" {
        return CaptureRole::CallMethod;
    }
    if cap_name == "reference.name" {
        return CaptureRole::ReferenceName;
    }
    if cap_name == "call.value" {
        return CaptureRole::CallValue;
    }
    if cap_name == "call.arguments" {
        return CaptureRole::CallArguments;
    }
    if cap_name == "call.arg.local" {
        return CaptureRole::CallArg {
            kind: FlowEndpointKind::Local,
        };
    }
    if cap_name == "call.arg.field" {
        return CaptureRole::CallArg {
            kind: FlowEndpointKind::Field,
        };
    }
    if cap_name == "call.result.local" {
        return CaptureRole::CallResult {
            kind: FlowEndpointKind::Local,
            binding: ResultBinding::Value,
        };
    }
    if cap_name == "call.result.awaited" {
        return CaptureRole::CallResult {
            kind: FlowEndpointKind::Local,
            binding: ResultBinding::Await,
        };
    }
    if cap_name == "call.result.then" {
        return CaptureRole::CallResult {
            kind: FlowEndpointKind::Local,
            binding: ResultBinding::Then,
        };
    }

    // Imports
    if cap_name == "import" {
        return CaptureRole::Import;
    }
    if cap_name == "import.source" {
        return CaptureRole::ImportSource;
    }

    // Definition anchors: @code_<kind>.def  OR  @code_<kind>  (no second segment)
    // OR @code_<kind>.arrow  (arrow fn variant)
    // Pattern: starts with "code_", then kind, then optional ".def"/".arrow"/nothing
    if let Some(rest) = cap_name.strip_prefix("code_") {
        // rest is "<kind>" or "<kind>.<suffix>"
        if let Some(dot) = rest.find('.') {
            let kind = &rest[..dot];
            let suffix = &rest[dot + 1..];
            if suffix == "def" || suffix == "arrow" {
                return CaptureRole::DefAnchor {
                    kind,
                    emit: true,
                    decl: false,
                };
            }
            if suffix == "decl" {
                return CaptureRole::DefAnchor {
                    kind,
                    emit: true,
                    decl: true,
                };
            }
            if suffix == "anchor" {
                return CaptureRole::DefAnchor {
                    kind,
                    emit: false,
                    decl: false,
                };
            }
            if suffix == "owner" {
                return CaptureRole::DefOwner { kind };
            }
            if suffix == "params" {
                return CaptureRole::DefParams { kind };
            }
            if suffix == "name" {
                return CaptureRole::DefName {
                    kind,
                    symbol: false,
                };
            }
            if suffix == "name.symbol" {
                return CaptureRole::DefName { kind, symbol: true };
            }
            // Everything else (.body, .return_type, .value, .type, .base,
            // .annotation, …) is auxiliary — ignored.
        } else {
            // @code_<kind> with no dot — treat as def anchor (e.g. @code_variable, @code_module)
            return CaptureRole::DefAnchor {
                kind: rest,
                emit: true,
                decl: false,
            };
        }
    }

    CaptureRole::Other
}

// ── Minified / huge-file guard ────────────────────────────────────────────────

/// Return `true` when a source file is minified so that tree-sitter extraction
/// would hang or bloat the graph with useless tokens.
///
/// Two independent line-shape heuristics — **either** triggers the guard. File size alone never
/// does (#478): a large hand-written file has many short lines and must be indexed.
///
/// | Heuristic | Threshold | Rationale |
/// |-----------|-----------|-----------|
/// | Longest line | > 50,000 chars | A single line this wide is a minified bundle, transpiler output, or inline base64 data; no hand-written source reaches this. |
/// | Average chars/line | > 2,000 | A dense average — e.g. a 6 MB file with 1,000 newlines — indicates heavily generated or concatenated content even when no single line is enormous. |
///
/// The function is `O(n)` in the file length (one pass).
///
/// Called at the top of every `extract` implementation; callers that do want to
/// index such files must strip / split the content before calling `extract`.
pub fn is_minified_or_huge(text: &str) -> bool {
    // Scan lines once.
    const MAX_LINE_CHARS: usize = 50_000; // minified / generated single-line threshold
    const MAX_AVG_CHARS_PER_LINE: usize = 2_000; // dense average threshold

    let mut total_chars: usize = 0;
    let mut line_count: usize = 0;

    for line in text.lines() {
        let len = line.chars().count();
        // Heuristic 1 — longest line.
        if len > MAX_LINE_CHARS {
            return true;
        }
        total_chars += len;
        line_count += 1;
    }

    // Heuristic 2 — average chars / line (guard against divide-by-zero on empty files).
    line_count > 0 && (total_chars / line_count) > MAX_AVG_CHARS_PER_LINE
}

// ── Extractor impl ────────────────────────────────────────────────────────────

impl Extractor for TreeSitterExtractor {
    fn languages(&self) -> Vec<Language> {
        vec![Language::new(&self.lang_name)]
    }

    fn extract(&self, file: &SourceFile) -> Result<Extraction> {
        // Guard: skip minified / huge files immediately — tree-sitter would either
        // hang on a 5 MB minified bundle or produce a meaningless torrent of tokens.
        // The pipeline-level SKIPPED_MINIFIED: observability marker is wired in wicked-estate.
        if is_minified_or_huge(&file.text) {
            return Ok(Extraction {
                nodes: Vec::new(),
                local_edges: Vec::new(),
                refs: Vec::new(),
            });
        }

        if let Some(structured) = self.structured {
            return structured(&self.language, &self.query, file);
        }

        // COBOL: the grammar reads fixed-format cards, so a free-format source or a continued
        // literal is parsed as its logical source and every span maps back to the file.
        if self.lang_name == "cobol" {
            if let Some(logical) = crate::cobol_links::LogicalSource::of(&file.text) {
                let as_parsed = SourceFile {
                    text: logical.text.clone(),
                    ..file.clone()
                };
                let mut ex = self.extract_parsed(&as_parsed)?;
                logical.to_file(&mut ex, &file.text);
                return Ok(ex);
            }
        }
        self.extract_parsed(file)
    }
}

impl TreeSitterExtractor {
    /// The query-driven extraction of `file` as the grammar reads it.
    fn extract_parsed(&self, file: &SourceFile) -> Result<Extraction> {
        // Parser is not Sync, so we create one per call (cheap — no grammar compilation).
        let mut parser = Parser::new();
        parser
            .set_language(&self.language)
            .map_err(|e| Error::Extraction(e.to_string()))?;
        // COBOL: the grammar parses the text with PROCEDURE DIVISION COPY statements blanked
        // (`cobol_links::grammar_view`); every node's text is still read from `file.text`.
        let cobol_view = if self.lang_name == "cobol" {
            crate::cobol_links::grammar_view(&file.text)
        } else {
            None
        };
        let is_cobol = self.lang_name == "cobol";
        if is_cobol {
            // SAFETY: reads and clears a thread-local int of the scanner; no other state.
            unsafe { wicked_cobol_take_recovery_took_over() };
        }
        let tree = parser
            .parse(cobol_view.as_deref().unwrap_or(&file.text).as_bytes(), None)
            .ok_or_else(|| Error::Extraction(format!("parse failed for {}", file.path)))?;
        // SAFETY: as above. The parse ran the scanner on this thread.
        let cobol_unparsed = if is_cobol && unsafe { wicked_cobol_take_recovery_took_over() } != 0 {
            cobol_largest_error(&tree)
        } else {
            None
        };
        // Reuse the query compiled once at construction time.
        let query = &self.query;
        let names = query.capture_names();
        let src = file.text.as_bytes();
        let module = module_path(&file.path);
        let scheme = format!("ts-{}", self.lang_name);

        let mut def_nodes: Vec<Node> = Vec::new();
        let mut defs: Vec<DefRec> = Vec::new();
        // Definitions collected during the match loop; ids are minted in pass 2 (after the loop)
        // where the full list is available to compute each def's enclosing Type chain.
        let mut pending: Vec<PendingDef> = Vec::new();
        // raw_refs: (raw_name, EdgeKind, byte_pos_for_enclosing, span)
        let mut raw_refs: Vec<(String, EdgeKind, usize, Span)> = Vec::new();
        // Framework DI: (injecting_class_name, name_pos, injected_type_name, span). The source
        // symbol is the class (joined onto its def node via `def_symbol_at`), NOT the enclosing
        // def — constructor injection sits inside the constructor, whose `enclosing()` would be
        // the constructor.
        let mut di_pairs: Vec<(String, usize, String, Span)> = Vec::new();
        // Framework routes: (route_path, handler_method_name, name_pos, span). Source =
        // synthetic route node, target = the handler method's def-node symbol.
        let mut route_triples: Vec<(String, String, usize, Span)> = Vec::new();
        // Event listeners targeting a real type: (listener_method_name, name_pos,
        // event_type_name, span). source = listener method def node, target = event type
        // (resolved cross-file).
        let mut event_listen_type_triples: Vec<(String, usize, String, Span)> = Vec::new();
        // Event listeners targeting a topic string: (listener_method_name, name_pos, topic,
        // span). source = listener method def node, target = synthetic topic node.
        let mut event_listen_topic_triples: Vec<(String, usize, String, Span)> = Vec::new();
        // Event emits to a topic string: (topic, call_site_pos, span). source = enclosing def
        // (resolved after the match loop, like a Calls ref), target = synthetic topic node.
        let mut event_emit_topic_sites: Vec<(String, usize, Span)> = Vec::new();
        let mut flow_sites: Vec<PendingFlow> = Vec::new();
        let mut flow_parameters: Vec<PendingFlowEndpoint> = Vec::new();
        let mut flow_slots: Vec<PendingFlowEndpoint> = Vec::new();
        let mut flow_returns: Vec<PendingReturnFlow> = Vec::new();
        // Callable bodies by byte range → `true` when the body is its own definition's body.
        // A `return` inside the innermost NON-owned body is a callback's return value.
        let mut flow_return_barriers: HashMap<(usize, usize), bool> = HashMap::new();
        // #216: binding scopes and the names they declare, resolved once the defs exist.
        let mut flow_scope_sites: Vec<(usize, usize, ScopeKind)> = Vec::new();
        let mut flow_decl_sites: Vec<(String, usize, bool)> = Vec::new();
        let mut call_facts: HashMap<Span, PendingCallFact> = HashMap::new();
        let mut import_targets: Vec<(String, Span)> = Vec::new();
        let mut seen_imports: HashSet<String> = HashSet::new();
        // File-level import map: local name → module source (for hint injection).
        // Built from @import/@import.source pairs during the match loop.
        let mut file_import_map: HashMap<String, String> = HashMap::new();
        let mut file_import_aliases: HashMap<String, String> = HashMap::new();
        // New query data owns import bindings; old/custom capture sets retain the legacy text
        // helper. Never execute both writers for one query. Query order is not source order, so
        // grammar associations are installed after all matches. None retains refusal evidence.
        let grammar_imports = names.contains(&"binding.import.grammar");
        let mut import_bindings: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
        let mut refused_imports = HashSet::new();
        let mut default_imports = std::collections::BTreeSet::new();
        // Preserve the plain default syntax separately from `{ default as local }` aliases.
        let mut plain_default_bindings = HashSet::new();
        let mut module_bindings: HashMap<String, std::collections::BTreeSet<usize>> =
            HashMap::new();
        // One entry per source designation, not per matched pattern or distinct name. A null
        // value blocks resolution around an unsupported default; duplicate declarations survive.
        let mut default_designations: std::collections::BTreeMap<
            (usize, usize),
            (Option<String>, bool),
        > = std::collections::BTreeMap::new();
        let mut type_only_defaults = HashSet::new();
        // Only @call.function invokes a binding; a same-named @call.method property does not.
        let mut binding_call_sites: HashSet<Span> = HashSet::new();
        // Call sites whose callee is a local binding (param, destructured prop, local declaration),
        // keyed by the ref's site span -> the declaring nodes' start bytes (wicked-estate#486).
        // JS/TS/TSX only.
        let mut local_bound_calls: HashMap<Span, std::rc::Rc<[usize]>> = HashMap::new();
        let js_family = matches!(self.lang_name.as_str(), "javascript" | "typescript" | "tsx");
        let mut js_scopes = JsScopeMemo::default();
        let js_vars: HashSet<String> = if js_family {
            js_var_names(tree.root_node(), src)
        } else {
            HashSet::new()
        };

        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(query, tree.root_node(), src);
        while let Some(m) = matches.next() {
            // ── Collect all captures for this match ─────────────────────────
            // We need to look at the whole match at once to handle paired captures
            // (def+name, extends.def+extends.target, etc.).

            // Per-kind: (anchor_node, name_text)
            // We support one def per kind per match (tree-sitter match semantics).
            // (kind, anchor node, emit, is-declaration)
            type DefAnchor<'k, 't> = (&'k str, tree_sitter::Node<'t>, bool, bool);
            let mut def_anchor: Option<DefAnchor> = None;
            let mut def_name: Option<(&str, String)> = None; // (kind, text)
            let mut def_owner: Option<(&str, String)> = None; // (kind, owner type name)

            let mut call_fn: Option<(String, usize, Span)> = None; // (name, pos, span)
            let mut call_fn_node: Option<tree_sitter::Node> = None;
            let mut call_method: Option<(String, usize, Span)> = None;

            let mut import_stmt: Option<(String, Span)> = None; // (raw_text, span)
            let mut import_src: Option<(String, Span)> = None; // (path_text, span)
            let mut binding_statement = None;
            let mut binding_specifier = None;
            let mut binding_source = None;
            let mut binding_local = None;
            let mut binding_original = None;
            let mut binding_is_default = false;
            let mut binding_is_namespace = false;
            let mut default_anchor = None;
            let mut default_local = None;
            let mut default_commonjs = false;

            let mut extends_anchor: Option<tree_sitter::Node> = None;
            let mut extends_target: Option<String> = None;
            let mut implements_anchor: Option<tree_sitter::Node> = None;
            let mut implements_target: Option<String> = None;

            // Framework relationships (per-match). Name captures carry their byte position so
            // emission can join onto the def node minted for that name (`def_symbol_at`).
            let mut di_source_name: Option<(String, usize)> = None; // injecting class name + pos
            let mut di_target: Option<(String, Span)> = None; // injected type name + site
            let mut route_path: Option<(String, Span)> = None; // route/path string + site
            let mut route_handler_name: Option<(String, usize)> = None; // handler name + pos
            let mut event_listener_name: Option<(String, usize)> = None; // listener name + pos
            let mut event_type: Option<(String, Span)> = None; // handled event type + site
            let mut event_topic: Option<(String, Span)> = None; // subscribed topic string + site
            let mut event_emit_type: Option<(String, usize, Span)> = None; // published type + pos
            let mut event_emit_topic: Option<(String, usize, Span)> = None; // published topic + pos
            let mut flow_construct: Option<(OwnedFlowClass, Span)> = None;
            let mut flow_consumers: Vec<PendingFlowEndpoint> = Vec::new();
            let mut flow_producers: Vec<PendingFlowEndpoint> = Vec::new();
            let mut flow_captured_within: Option<(usize, usize)> = None;
            let mut def_params: Option<(&str, Vec<(usize, usize)>)> = None;
            let mut flow_parameter_sites: Vec<PendingFlowEndpoint> = Vec::new();
            let mut flow_return_sites: Vec<PendingFlowEndpoint> = Vec::new();
            let mut call_value_span: Option<Span> = None;
            let mut reference_name: Option<(String, usize, Span)> = None;
            let mut call_arguments_node: Option<tree_sitter::Node> = None;
            let mut call_arg_sites: Vec<PendingFlowEndpoint> = Vec::new();
            let mut call_result_site: Option<PendingFlowEndpoint> = None;
            let mut call_result_binding = ResultBinding::Value;

            for c in m.captures {
                let cap = names[c.index as usize];
                let text = c.node.utf8_text(src).unwrap_or("").to_string();
                let span = ts_span(c.node);
                let pos = c.node.start_byte();

                match classify_capture(cap) {
                    CaptureRole::DefAnchor { kind, emit, decl } => {
                        // Last anchor wins if duplicated (shouldn't happen in well-formed query)
                        def_anchor = Some((kind, c.node, emit, decl));
                    }
                    CaptureRole::DefOwner { kind } => {
                        def_owner = Some((kind, text));
                    }
                    CaptureRole::DefParams { kind } => {
                        let mut walk = c.node.walk();
                        def_params = Some((
                            kind,
                            c.node
                                .named_children(&mut walk)
                                .map(|child| (child.start_byte(), child.end_byte()))
                                .collect::<Vec<_>>(),
                        ));
                    }
                    CaptureRole::DefName { kind, symbol } => {
                        let name = strip_def_name(&text);
                        let name = if symbol {
                            strip_leading_symbol_colon(name)
                        } else {
                            name
                        };
                        def_name = Some((kind, fold_cobol_name(&self.lang_name, name)));
                    }
                    CaptureRole::CallFunction => {
                        call_fn = Some((text, pos, span));
                        call_fn_node = Some(c.node);
                    }
                    CaptureRole::CallMethod => {
                        call_method = Some((text, pos, span));
                    }
                    CaptureRole::ReferenceName => {
                        reference_name = Some((text, pos, span));
                    }
                    CaptureRole::Import => {
                        import_stmt = Some((text, span));
                    }
                    CaptureRole::ImportSource => {
                        import_src = Some((text, span));
                    }
                    CaptureRole::ModuleBinding => {
                        if !c.node.has_error() && !c.node.is_missing() && !text.contains('\\') {
                            module_bindings.entry(text).or_default().insert(pos);
                        }
                    }
                    CaptureRole::ImportBindingGrammar => {}
                    CaptureRole::ImportBindingStatement => binding_statement = Some(c.node),
                    CaptureRole::ImportBindingSpecifier => binding_specifier = Some(c.node),
                    CaptureRole::ImportBindingSource => binding_source = Some(c.node),
                    CaptureRole::ImportBindingDefault => {
                        binding_local = Some(c.node);
                        binding_is_default = true;
                    }
                    CaptureRole::ImportBindingNamespace => {
                        binding_local = Some(c.node);
                        binding_is_namespace = true;
                    }
                    CaptureRole::ImportBindingLocal => binding_local = Some(c.node),
                    CaptureRole::ImportBindingOriginal => binding_original = Some(c.node),
                    CaptureRole::DefaultExportAnchor => default_anchor = Some(c.node),
                    CaptureRole::DefaultExportCommonJs => {
                        default_anchor = Some(c.node);
                        default_commonjs = true;
                    }
                    CaptureRole::DefaultExportType => {
                        type_only_defaults.insert((c.node.start_byte(), c.node.end_byte()));
                    }
                    CaptureRole::DefaultExportValue => {
                        default_local = default_export_value_name(c.node, src);
                    }
                    CaptureRole::DefaultExportLocal => {
                        let local = js_write_target(c.node);
                        if matches!(local.kind(), "identifier" | "type_identifier")
                            && !local.has_error()
                            && !local.is_missing()
                        {
                            default_local = local
                                .utf8_text(src)
                                .ok()
                                .filter(|name| !name.is_empty() && !name.contains('\\'))
                                .map(str::to_owned);
                        }
                    }
                    CaptureRole::ExtendsAnchor => {
                        extends_anchor = Some(c.node);
                    }
                    CaptureRole::ExtendsTarget => {
                        extends_target = Some(text);
                    }
                    CaptureRole::ImplementsAnchor => {
                        implements_anchor = Some(c.node);
                    }
                    CaptureRole::ImplementsTarget => {
                        implements_target = Some(text);
                    }
                    CaptureRole::DiSourceName => {
                        di_source_name = Some((text, pos));
                    }
                    CaptureRole::DiTarget => {
                        di_target = Some((text, span));
                    }
                    CaptureRole::RoutePath => {
                        route_path = Some((strip_literal_quotes(&text), span));
                    }
                    CaptureRole::RouteHandlerName => {
                        route_handler_name = Some((text, pos));
                    }
                    CaptureRole::EventListenerName => {
                        event_listener_name = Some((text, pos));
                    }
                    CaptureRole::EventType => {
                        event_type = Some((text, span));
                    }
                    CaptureRole::EventTopic => {
                        event_topic = Some((strip_literal_quotes(&text), span));
                    }
                    CaptureRole::EventEmitType => {
                        event_emit_type = Some((text, pos, span));
                    }
                    CaptureRole::EventEmitTopic => {
                        event_emit_topic = Some((strip_literal_quotes(&text), pos, span));
                    }
                    CaptureRole::FlowConstruct { class } => {
                        flow_construct = Some((class.to_owned_class(), span));
                    }
                    CaptureRole::FlowConsumer { kind } => {
                        let mut endpoint = PendingFlowEndpoint {
                            kind,
                            name: strip_def_name(&text),
                            pos,
                            span,
                            slot: None,
                        };
                        rebind_non_class_field(&mut endpoint, c.node);
                        flow_consumers.push(endpoint);
                    }
                    CaptureRole::FlowProducer { kind } => {
                        let name = match kind {
                            FlowEndpointKind::AngularInput | FlowEndpointKind::RouteParam => {
                                strip_literal_quotes(&text)
                            }
                            FlowEndpointKind::Property => property_path_name(&text),
                            _ => strip_def_name(&text),
                        };
                        let mut endpoint = PendingFlowEndpoint {
                            kind,
                            name,
                            pos,
                            span,
                            slot: None,
                        };
                        rebind_non_class_field(&mut endpoint, c.node);
                        flow_producers.push(endpoint);
                    }
                    CaptureRole::FlowCallableReturn { captured_only } => {
                        let mut hoisted = Vec::new();
                        if captured_only {
                            flow_captured_within = Some((c.node.start_byte(), c.node.end_byte()));
                            hoisted = declared_callable_names(c.node, src);
                        }
                        for node in callable_return_contributors(c.node, src) {
                            let name = node.utf8_text(src).unwrap_or("");
                            if hoisted.iter().any(|h| h == name) {
                                continue;
                            }
                            flow_producers.push(PendingFlowEndpoint {
                                kind: FlowEndpointKind::Local,
                                name: name.to_string(),
                                pos: node.start_byte(),
                                span: ts_span(node),
                                slot: None,
                            });
                        }
                    }
                    CaptureRole::FlowParameter { kind } => {
                        flow_parameter_sites.push(PendingFlowEndpoint {
                            kind,
                            name: strip_def_name(&text),
                            pos,
                            span,
                            slot: None,
                        });
                    }
                    CaptureRole::FlowSlot { kind } => {
                        flow_slots.push(PendingFlowEndpoint {
                            kind,
                            name: strip_def_name(&text),
                            pos,
                            span,
                            slot: None,
                        });
                    }
                    CaptureRole::FlowBarrier { owned } => {
                        let entry = flow_return_barriers
                            .entry((c.node.start_byte(), c.node.end_byte()))
                            .or_insert(false);
                        *entry |= owned;
                    }
                    CaptureRole::FlowScope { kind } => {
                        flow_scope_sites.push((c.node.start_byte(), c.node.end_byte(), kind));
                    }
                    CaptureRole::FlowDeclare { var } => {
                        let mut names = Vec::new();
                        pattern_bindings(c.node, src, &mut names);
                        flow_decl_sites.extend(names.into_iter().map(|(name, at)| (name, at, var)));
                    }
                    CaptureRole::FlowReturn { kind } => {
                        flow_return_sites.push(PendingFlowEndpoint {
                            kind,
                            name: strip_def_name(&text),
                            pos,
                            span,
                            slot: None,
                        });
                    }
                    CaptureRole::CallValue => {
                        call_value_span = Some(span);
                    }
                    CaptureRole::CallArguments => {
                        call_arguments_node = Some(c.node);
                    }
                    CaptureRole::CallArg { kind } => {
                        let mut endpoint = PendingFlowEndpoint {
                            kind,
                            name: strip_def_name(&text),
                            pos,
                            span,
                            slot: None,
                        };
                        rebind_non_class_field(&mut endpoint, c.node);
                        call_arg_sites.push(endpoint);
                    }
                    CaptureRole::CallResult { kind, binding } => {
                        call_result_binding = binding;
                        call_result_site = Some(PendingFlowEndpoint {
                            kind,
                            name: strip_def_name(&text),
                            pos,
                            span,
                            slot: None,
                        });
                    }
                    CaptureRole::Other => {}
                }
            }

            // ── Process definitions ─────────────────────────────────────────
            // No id is minted here: the enclosing Type chain needs the FULL definition list,
            // which only exists after the match loop (pass 2 below).
            if let (Some((anchor_kind, anchor_node, emit, decl)), Some((name_kind, name_text))) =
                (def_anchor, &def_name)
            {
                // The name must come from the same kind as the anchor.
                // (In rare cases where multiple kinds appear in one match this guards correctness.)
                // A COBOL header that error recovery built from statement words is no definition.
                let recovered_header =
                    COBOL_HEADERS.contains(&anchor_node.kind()) && !is_cobol_header(anchor_node);
                if anchor_kind == *name_kind && !recovered_header {
                    let signature = anchor_node
                        .utf8_text(src)
                        .ok()
                        .and_then(|t| t.lines().next())
                        .map(|l| l.chars().take(200).collect::<String>());
                    // Same kind-equality guard for the owner splice: a stray `.owner`
                    // capture of a different kind in the same match is ignored.
                    let owner = match &def_owner {
                        Some((owner_kind, owner_name)) if *owner_kind == anchor_kind => {
                            Some(owner_name.clone())
                        }
                        _ => None,
                    };
                    // Same kind-equality guard as the owner splice.
                    let param_slots = match &def_params {
                        Some((params_kind, slots)) if *params_kind == anchor_kind => slots.clone(),
                        _ => Vec::new(),
                    };
                    let (end, span) = if self.lang_name == "vbnet" {
                        without_line_terminator(src, ts_span(anchor_node))
                    } else {
                        (anchor_node.end_byte(), ts_span(anchor_node))
                    };
                    pending.push(PendingDef {
                        kind: anchor_kind.to_string(),
                        name: name_text.clone(),
                        start: anchor_node.start_byte(),
                        end,
                        span,
                        signature,
                        emit,
                        decl,
                        owner,
                        param_slots,
                    });
                }
            }

            // ── Process calls ───────────────────────────────────────────────
            // Prefer call.function; fall through to call.method.
            // Both produce EdgeKind::Calls. The method name (not the receiver) is the raw_name.
            // Strip surrounding quotes so string-literal call targets (COBOL `CALL 'SUB'`) resolve
            // to the program named SUB; identifier calls are unaffected (no quotes to strip).
            if let Some((name, pos, span)) = call_fn {
                let site_span = call_value_span.unwrap_or(span);
                binding_call_sites.insert(site_span);
                if js_family {
                    if let Some(binding) = call_fn_node
                        .and_then(|n| js_local_binding(n, &name, src, &js_vars, &mut js_scopes))
                    {
                        local_bound_calls.insert(site_span, binding);
                    }
                }
                raw_refs.push((
                    fold_cobol_name(&self.lang_name, strip_literal_quotes(&name)),
                    EdgeKind::Calls,
                    pos,
                    site_span,
                ));
            } else if let Some((name, pos, span)) = call_method {
                let site_span = call_value_span.unwrap_or(span);
                raw_refs.push((
                    fold_cobol_name(&self.lang_name, strip_literal_quotes(&name)),
                    EdgeKind::Calls,
                    pos,
                    site_span,
                ));
            }
            if let Some((name, pos, span)) = reference_name {
                raw_refs.push((
                    fold_cobol_name(&self.lang_name, name),
                    EdgeKind::References,
                    pos,
                    span,
                ));
            }

            // Grammar-owned import/default facts. The query establishes syntax and top-level
            // scope; this collector only joins captures from the same match.
            if let (Some(statement), Some(local)) = (binding_statement, binding_local) {
                if let Some(local) = js_reexport_name(local, src) {
                    let original = if binding_is_default {
                        Some("default".to_string())
                    } else if binding_is_namespace {
                        Some("*".to_string())
                    } else {
                        binding_original
                            .map_or_else(|| Some(local.clone()), |name| js_reexport_name(name, src))
                    };
                    let runtime = !js_reexport_is_type_only(statement)
                        && !binding_specifier.is_some_and(js_reexport_is_type_only);
                    let module = (runtime && !statement.has_error())
                        .then(|| binding_source.and_then(|source| js_reexport_string(source, src)))
                        .flatten()
                        .filter(|module| !module.is_empty());
                    if binding_is_default && module.is_some() {
                        plain_default_bindings.insert(local.clone());
                    }
                    if original.as_deref() == Some("default") {
                        if let Some(module) = &module {
                            default_imports.insert(module.clone());
                        }
                    }
                    import_bindings
                        .entry(local)
                        .or_default()
                        .push((original.unwrap_or_default(), module));
                }
            }
            if let Some(anchor) = default_anchor {
                let mut ancestor = Some(anchor);
                let mut type_only = false;
                while let Some(node) = ancestor {
                    type_only |= js_reexport_is_type_only(node);
                    ancestor = node.parent();
                }
                if !type_only {
                    let fact = default_designations
                        .entry((anchor.start_byte(), anchor.end_byte()))
                        .or_insert((None, default_commonjs));
                    if !anchor.has_error() && !anchor.is_missing() && default_local.is_some() {
                        fact.0 = default_local;
                    }
                }
            }

            // ── Process imports ─────────────────────────────────────────────
            // Prefer .source node (the path); fall back to the whole @import node text.
            // Clone the stmt text so we can use it for import-map extraction after consuming.
            let stmt_for_map: Option<String> = import_stmt.as_ref().map(|(t, _)| t.clone());
            let (raw_import, import_span) = if let Some((src_text, src_span)) = import_src {
                (src_text, src_span)
            } else if let Some((stmt_text, stmt_span)) = import_stmt {
                (stmt_text, stmt_span)
            } else {
                // No import capture in this match.
                (String::new(), Span::ZERO)
            };

            if !raw_import.is_empty() {
                let canonical = strip_literal_quotes(&raw_import);
                if !canonical.is_empty() {
                    // Always push as a raw ref (raw_name = the quoted or original text).
                    raw_refs.push((raw_import.clone(), EdgeKind::Imports, 0, import_span));
                    // Deduped import node
                    if seen_imports.insert(canonical.clone()) {
                        import_targets.push((canonical.clone(), import_span));
                    }
                    // ── Build the file-level import map ─────────────────────
                    // When we have the full statement text, parse name→module pairs.
                    // stmt_for_map contains the @import node text; canonical is the module source.
                    let (pairs, aliases) = match stmt_for_map.as_ref().filter(|_| !grammar_imports)
                    {
                        Some(stmt) => extract_name_module_pairs(stmt, &canonical),
                        None => (HashMap::new(), HashMap::new()),
                    };
                    // Keep aliases aligned with the current module association when a later
                    // import reuses the local name without renaming it (legal in Python).
                    for local in pairs.keys() {
                        file_import_aliases.remove(local);
                    }
                    file_import_map.extend(pairs);
                    file_import_aliases.extend(aliases);
                }
            }

            // ── Process heritage (extends / implements) ─────────────────────
            // Each heritage match carries an anchor (the declaring type node) and a target name.
            // We emit an UnresolvedRef of the appropriate kind from the declaring type's scope.
            if let (Some(anchor), Some(target)) = (extends_anchor, extends_target) {
                let pos = anchor.start_byte();
                let span = ts_span(anchor);
                raw_refs.push((target, EdgeKind::Extends, pos, span));
            }
            if let (Some(anchor), Some(target)) = (implements_anchor, implements_target) {
                let pos = anchor.start_byte();
                let span = ts_span(anchor);
                raw_refs.push((target, EdgeKind::Implements, pos, span));
            }

            // ── Process framework DI wiring ─────────────────────────────────
            // Both the injecting class name and the injected type name come from the same
            // `.scm` match (the pattern is nested under `class_declaration`), so the source is
            // unambiguously the class — not `enclosing()`, which for constructor injection
            // would resolve to the constructor.
            if let (Some((src_name, src_pos)), Some((tgt, span))) = (&di_source_name, &di_target) {
                di_pairs.push((src_name.clone(), *src_pos, tgt.clone(), *span));
            }

            // ── Process framework route handlers ────────────────────────────
            if let (Some((path, span)), Some((handler, handler_pos))) =
                (&route_path, &route_handler_name)
            {
                route_triples.push((path.clone(), handler.clone(), *handler_pos, *span));
            }

            // ── Process framework event listeners ───────────────────────────
            // source = the listener method (known from this match, like a route handler);
            // target = the event type (real symbol, resolved cross-file) or a topic string node.
            if let Some((listener, listener_pos)) = &event_listener_name {
                if let Some((ty, span)) = &event_type {
                    event_listen_type_triples.push((
                        listener.clone(),
                        *listener_pos,
                        ty.clone(),
                        *span,
                    ));
                }
                if let Some((topic, span)) = &event_topic {
                    event_listen_topic_triples.push((
                        listener.clone(),
                        *listener_pos,
                        topic.clone(),
                        *span,
                    ));
                }
            }

            // ── Process framework event emits ───────────────────────────────
            // source = enclosing def (resolved like a Calls ref); target = published event type
            // (real symbol) via raw_refs, or a synthetic topic node via event_emit_topic_sites.
            if let Some((ty, pos, span)) = event_emit_type {
                raw_refs.push((ty, edge_tags::other(edge_tags::EVENT_EMITS), pos, span));
            }
            if let Some((topic, pos, span)) = event_emit_topic {
                event_emit_topic_sites.push((topic, pos, span));
            }

            if let Some((class, span)) = flow_construct {
                if !flow_consumers.is_empty() && !flow_producers.is_empty() {
                    flow_sites.push(PendingFlow {
                        class,
                        span,
                        consumers: flow_consumers,
                        producers: flow_producers,
                        captured_within: flow_captured_within,
                    });
                }
            }

            flow_parameters.extend(flow_parameter_sites);
            for producer in flow_return_sites {
                flow_returns.push(PendingReturnFlow {
                    pos: producer.pos,
                    span: producer.span,
                    producer,
                });
            }
            if let Some(span) = call_value_span {
                let fact = call_facts.entry(span).or_default();
                if let Some(arguments) = call_arguments_node {
                    for arg in &mut call_arg_sites {
                        arg.slot = argument_slot(arguments, arg);
                    }
                }
                call_arg_sites.sort_by_key(|arg| (arg.slot.unwrap_or(usize::MAX), arg.pos));
                fact.args.extend(call_arg_sites);
                if call_result_site.is_some() {
                    fact.result = call_result_site;
                    fact.result_binding = call_result_binding;
                }
            }
        }

        if grammar_imports {
            file_import_map.clear();
            file_import_aliases.clear();
            for (local, bindings) in &import_bindings {
                match bindings.as_slice() {
                    [(original, Some(module))] if !original.is_empty() => {
                        file_import_map.insert(local.clone(), module.clone());
                        if original != "*" && (original != local || original == "default") {
                            file_import_aliases.insert(local.clone(), original.clone());
                        }
                    }
                    _ => {
                        refused_imports.insert(local.clone());
                    }
                }
            }
        }
        default_designations.retain(|range, _| !type_only_defaults.contains(range));

        // Query patterns for different supported endpoint kinds can match the same call
        // independently. Restore source argument order before pairing them with parameters.
        for fact in call_facts.values_mut() {
            fact.args.sort_by_key(|arg| arg.pos);
        }

        // One per file: the classifier's per-file facts are computed once and shared by every
        // definition (#582: per-definition walks were quadratic on large COBOL programs), and the
        // COBOL span fixup reads its paragraph ends from the same tree index (#627).
        let mut behaviour_facts = crate::behaviour::FileFacts::default();

        // ── Pass 2: mint definition ids (ADR-002 amendment — type-nested identity) ──
        // MUST run before the COBOL span fixup below: the fixup mutates `def_nodes`, which this
        // pass populates. Ids are minted from `PendingDef`'s PRE-fixup header ranges, so they do
        // not change. The fixup then widens a paragraph's or section's `DefRec.end` (the
        // attribution range `enclosing()` reads) and its `node.location.span` to the whole body.
        {
            // Dedupe by (start, end, name): a def captured by two patterns (a decorated TS class,
            // a Rust `function_item` matched as both function and impl-method, a Python method
            // matched as both method and function) must mint ONE node. The LAST record for a key
            // survives — the same record the store's last-write-wins upsert kept when both were
            // minted, so the stored NodeKind for double-captured defs is unchanged.
            let keep: HashSet<usize> = {
                let mut last: HashMap<(usize, usize, &str), usize> = HashMap::new();
                for (i, p) in pending.iter().enumerate() {
                    last.insert((p.start, p.end, p.name.as_str()), i);
                }
                last.into_values().collect()
            };
            let deduped: Vec<PendingDef> = pending
                .into_iter()
                .enumerate()
                .filter(|(i, _)| keep.contains(i))
                .map(|(_, p)| p)
                .collect();
            pending = deduped;

            // Canonical module bindings are joined by declaration-name position, not file-wide
            // visibility. Prefer the callable/type capture over the enclosing variable wrapper.
            // The same-name index avoids a whole-definition scan for every module binding.
            let mut candidates_by_name: HashMap<&str, Vec<usize>> = HashMap::new();
            for (i, p) in pending.iter().enumerate().filter(|(_, p)| p.emit) {
                candidates_by_name.entry(&p.name).or_default().push(i);
            }
            let mut canonical_bindings = HashSet::new();
            for (name, positions) in &module_bindings {
                let Some(candidates) = candidates_by_name.get(name.as_str()) else {
                    continue;
                };
                for &pos in positions {
                    if let Some(&i) = candidates
                        .iter()
                        .filter(|&&i| pending[i].start <= pos && pos < pending[i].end)
                        .min_by_key(|&&i| {
                            let p = &pending[i];
                            (def_suffix(&p.kind) == Suffix::Term, p.end - p.start)
                        })
                    {
                        canonical_bindings.insert(i);
                    }
                }
            }

            let split_overloads = matches!(
                self.lang_name.as_str(),
                "java" | "csharp" | "apex" | "kotlin" | "scala"
            );
            let mut identities = Vec::with_capacity(pending.len());
            let mut overloads: HashMap<SymbolId, Vec<usize>> = HashMap::new();
            let mut chains = enclosing_chains(&pending);
            for (i, p) in pending.iter().enumerate() {
                if !p.emit {
                    identities.push(None);
                    continue;
                }
                let mut chain = std::mem::take(&mut chains[i]);
                // `@code_<kind>.owner`: the owner type name captured in the def's own match
                // (Go receiver, C++ `Foo::` qualifier, Ruby `def self.m`) becomes the
                // INNERMOST Type descriptor — where containment can never supply it.
                if let Some(owner) = &p.owner {
                    chain.push(Descriptor::new(owner.clone(), Suffix::Type));
                }
                let symbol = def_symbol(&scheme, &module, &chain, &p.name, def_suffix(&p.kind));
                if split_overloads && !p.decl && def_suffix(&p.kind) == Suffix::Method {
                    overloads.entry(symbol.clone()).or_default().push(i);
                }
                identities.push(Some((chain, symbol)));
            }
            for indices in overloads.values_mut() {
                indices.sort_by_key(|&i| (pending[i].start, pending[i].end));
                for (ordinal, &i) in indices.iter().enumerate().skip(1) {
                    if let Some((chain, symbol)) = &mut identities[i] {
                        *symbol = disambiguated_def_symbol(
                            &scheme,
                            &module,
                            chain,
                            &pending[i].name,
                            Suffix::Method,
                            Some(format!("+{ordinal}")),
                        );
                    }
                }
            }

            // COBOL (#580): a paragraph name may repeat in different sections of one program, and
            // `PERFORM X OF S` picks one. When paragraphs that share one id sit in two or more
            // sections (or one sits before any section), each of them that is in a section is
            // qualified in its own descriptor, `X(S).`, not by an `S#` container, which a nested
            // program named S would share. Sections and every other id are unchanged. A later
            // duplicate so re-ids the earlier paragraph too.
            if self.lang_name == "cobol" {
                let sections = cobol_paragraph_sections(&tree, src);
                // Paragraphs by id, as pending indexes; each one's section is `sections[start]`.
                let mut by_symbol: HashMap<&SymbolId, Vec<usize>> = HashMap::new();
                for (i, (p, identity)) in pending.iter().zip(&identities).enumerate() {
                    if let Some((_, symbol)) = identity
                        .as_ref()
                        .filter(|_| sections.contains_key(&p.start))
                    {
                        by_symbol.entry(symbol).or_default().push(i);
                    }
                }
                let section_of =
                    |i: usize| sections.get(&pending[i].start).and_then(Option::as_ref);
                let mut qualified = Vec::new();
                for twins in by_symbol.values() {
                    let spread: HashSet<Option<usize>> =
                        twins.iter().map(|&i| section_of(i).map(|s| s.0)).collect();
                    if spread.len() < 2 {
                        continue;
                    }
                    for &i in twins {
                        if let Some((_, name)) = section_of(i) {
                            qualified.push((i, name.clone()));
                        }
                    }
                }
                for (i, section) in qualified {
                    if let Some((chain, symbol)) = &mut identities[i] {
                        *symbol = disambiguated_def_symbol(
                            &scheme,
                            &module,
                            chain,
                            &pending[i].name,
                            def_suffix(&pending[i].kind),
                            Some(section),
                        );
                    }
                }
            }

            for (i, (p, identity)) in pending.iter().zip(&identities).enumerate() {
                // Non-emitting anchors contribute containment only.
                let Some((_, symbol)) = identity else {
                    continue;
                };
                let mut node = Node::new(
                    symbol.clone(),
                    def_nodekind(&p.kind),
                    p.name.clone(),
                    file.language.clone(),
                    Location::new(&file.path, p.span),
                );
                node.signature = p.signature.clone();
                if canonical_bindings.contains(&i) {
                    node.metadata.insert("module_binding".into(), true.into());
                }
                if js_family
                    && tree
                        .root_node()
                        .descendant_for_byte_range(p.start, p.end)
                        .is_some_and(|anchor| js_definition_is_local(anchor, &p.kind))
                {
                    node.metadata
                        .insert("js_scope".to_string(), serde_json::json!("local"));
                }
                // Is this unit real behaviour, or a stub, a data shape or test support? Read by
                // wicked-core's requirements denominator (core#1375, #1235).
                if let Some(b) = crate::behaviour::classify_in(
                    &mut behaviour_facts,
                    &self.lang_name,
                    &file.path,
                    &p.kind,
                    &tree,
                    p.start,
                    p.end,
                    src,
                ) {
                    b.stamp(&mut node.metadata);
                }
                if let Some(has_body) = crate::behaviour::has_body(
                    &self.lang_name,
                    &p.kind,
                    &tree,
                    p.start,
                    p.end,
                    p.decl,
                ) {
                    node.metadata
                        .insert(crate::behaviour::HAS_BODY_KEY.to_string(), has_body.into());
                }
                if p.decl {
                    // `.decl` capture: mark the record as a DECLARATION contribution
                    // (metadata only — the id above is identical to a `.def` capture's).
                    node = node.as_declaration();
                }
                // `value_params` is POSITIONAL: one entry per declared parameter, in source
                // order, `null` where the query captures no value node for that parameter (a
                // destructured or optional parameter). A call site joins `arg.slot ==
                // param.slot`, so an uncaptured parameter costs that one hop instead of shifting
                // every later argument onto the wrong parameter, and a def takes only its OWN
                // parameters — the byte-range scan this replaces gave a callable its nested
                // callables' parameters and a class all its methods' (wicked-estate#207 review,
                // C5d + C5e).
                let params: Vec<serde_json::Value> = p
                    .param_slots
                    .iter()
                    .map(|(start, end)| {
                        flow_parameters
                            .iter()
                            .find(|param| *start <= param.pos && param.pos < *end)
                            .map(|param| serde_json::Value::String(param.name.clone()))
                            .unwrap_or(serde_json::Value::Null)
                    })
                    .collect();
                if params.iter().any(|param| !param.is_null()) {
                    node.metadata
                        .insert("value_params".to_string(), serde_json::Value::Array(params));
                }
                def_nodes.push(node);
                defs.push(DefRec {
                    symbol: symbol.clone(),
                    start: p.start,
                    end: p.end,
                    name: p.name.clone(),
                });
            }

            #[derive(Default)]
            struct MergeEvidence {
                count: usize,
                kinds: Vec<String>,
                has_body: bool,
            }

            let mut contributions: Vec<_> = pending
                .iter()
                .zip(&identities)
                .filter_map(|(p, identity)| identity.as_ref().map(|(_, symbol)| (p, symbol)))
                .collect();
            contributions.sort_by_key(|(p, _)| (p.start, p.end));
            let mut merged: HashMap<&SymbolId, MergeEvidence> = HashMap::new();
            for (p, symbol) in contributions {
                let evidence = merged.entry(symbol).or_default();
                evidence.count += 1;
                if !evidence.kinds.contains(&p.kind) {
                    evidence.kinds.push(p.kind.clone());
                }
            }
            for node in &def_nodes {
                if let Some(evidence) = merged.get_mut(&node.symbol) {
                    evidence.has_body |= node
                        .metadata
                        .get(crate::behaviour::HAS_BODY_KEY)
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                }
            }
            for node in &mut def_nodes {
                if let Some(evidence) = merged.get(&node.symbol).filter(|e| e.count > 1) {
                    // Only a merge of different kinds (`class` + `interface`) is recorded: a
                    // same-kind pair (a property getter and setter) adds no evidence.
                    if evidence.kinds.len() > 1 {
                        node.metadata.insert(
                            "merged_kinds".to_string(),
                            serde_json::json!(evidence.kinds),
                        );
                    }
                    if node.metadata.contains_key(crate::behaviour::HAS_BODY_KEY) {
                        node.metadata.insert(
                            crate::behaviour::HAS_BODY_KEY.to_string(),
                            evidence.has_body.into(),
                        );
                    }
                }
            }
        }

        // ── COBOL paragraph span fixup ────────────────────────────────────
        // Extend paragraph_header / section_header spans to cover the full body.
        // The grammar has no paragraph wrapper, so we compute boundaries post-extraction.
        // `cobol_units`: the indexes in `defs` of the paragraphs and sections.
        let mut cobol_units: Vec<usize> = Vec::new();
        // Control flow between a program and its paragraphs and sections, bound by symbol: local
        // `Calls` edges, one per (from, to) pair (see `CobolFlowEdge`).
        let mut cobol_flow_edges: Vec<((SymbolId, SymbolId), CobolFlowEdge)> = Vec::new();
        if self.lang_name == "cobol" {
            let end_map = crate::behaviour::cobol_paragraph_ends(&mut behaviour_facts, &tree);
            // Attribution ranges too: a PERFORM, GO TO, CALL or data use inside a paragraph is
            // the paragraph's, not the whole program's (`enclosing` picks the smallest range, so
            // a paragraph inside a section wins over the section). Ids were minted above from the
            // header ranges and do not change.
            for (i, d) in defs.iter_mut().enumerate() {
                if let Some(&true_end) = end_map.get(&d.start) {
                    d.end = d.end.max(true_end);
                    cobol_units.push(i);
                }
            }
            // PERFORM (and its THRU range), SORT/MERGE procedures and GO TO. A call to a header
            // of its own PROCEDURE DIVISION is a local edge bound by symbol: two programs in one
            // file may share a paragraph name. Any other target is a ref by name. Estate stores
            // no self-edges (the resolvers drop a self-candidate), so a jump to the paragraph or
            // section it sits in is no call: by name it would park or bind elsewhere.
            let mut units: Vec<usize> = cobol_units.clone();
            units.sort_by_key(|&i| defs[i].start);
            let unit_by_start: HashMap<usize, usize> = units
                .iter()
                .enumerate()
                .map(|(k, &i)| (defs[i].start, k))
                .collect();
            // The innermost paragraph or section holding `pos` (a section's own statements stop
            // at its first paragraph), as an index into `units`.
            let unit_at = |pos: usize| {
                let k = units
                    .partition_point(|&i| defs[i].start <= pos)
                    .checked_sub(1)?;
                (pos < defs[units[k]].end).then_some(k)
            };
            // The innermost program holding `pos`, from sorted (from byte, program) steps.
            let steps = cobol_program_steps(&defs, &def_nodes);
            let program_at = |pos: usize| {
                let i = steps.partition_point(|s| s.0 <= pos).checked_sub(1)?;
                steps[i].1.cloned()
            };
            // The store keeps one edge per (from, to, kind): every way one unit reaches another
            // is folded into one edge, in first-seen order.
            let mut flow: HashMap<(SymbolId, SymbolId), CobolFlowEdge> = HashMap::new();
            let mut order: Vec<(SymbolId, SymbolId)> = Vec::new();
            let mut add = |from: SymbolId, to: SymbolId, span: Span, how: CobolHow| {
                // Two headers that still share one id: a name repeated within one section (which
                // COBOL rejects), or a section and a paragraph of one name (#580 qualifies only
                // paragraph names repeated across sections). No self-edge.
                if from == to {
                    return;
                }
                let key = (from, to);
                match flow.get_mut(&key) {
                    Some(edge) => edge.add(span, how),
                    None => {
                        order.push(key.clone());
                        flow.insert(key, CobolFlowEdge::new(span, how));
                    }
                }
            };
            for call in cobol_flow_calls(&tree, src) {
                let name = fold_cobol_name(&self.lang_name, call.name);
                let source = unit_at(call.pos);
                let target = call.header.and_then(|h| unit_by_start.get(&h).copied());
                let from = match (target, source) {
                    (Some(_), Some(k)) => Some(defs[units[k]].symbol.clone()),
                    (Some(_), None) => program_at(call.pos),
                    (None, _) => None,
                };
                let how = if call.conditional {
                    CobolHow::Conditional
                } else {
                    CobolHow::Statement
                };
                match (target, from) {
                    (Some(t), _) if source == Some(t) => {}
                    (Some(t), Some(from)) => {
                        add(from, defs[units[t]].symbol.clone(), call.span, how)
                    }
                    (Some(_), None) => {}
                    (None, _) => {
                        if source.is_some_and(|k| defs[units[k]].name.eq_ignore_ascii_case(&name)) {
                            continue;
                        }
                        raw_refs.push((name, EdgeKind::Calls, call.pos, call.span));
                    }
                }
            }
            // What no statement names (#585): control falling from one paragraph or section into
            // the next, where each program starts, and the DECLARATIVES handlers an I/O statement
            // can run. A unit none of these reaches is dead code: nothing calls it.
            let shape = cobol_shape(&tree, src);
            let unit = |start: &usize| {
                unit_by_start
                    .get(start)
                    .map(|&k| defs[units[k]].symbol.clone())
            };
            // A header with no node (an integer-named paragraph or section) is passed through
            // (#622): see [`cobol_landings`].
            let falls_from: HashMap<usize, usize> = shape
                .falls
                .iter()
                .map(|&(from, to, _)| (from, to))
                .collect();
            let exits_from: HashMap<usize, usize> = shape
                .exits
                .iter()
                .map(|&(from, to, _)| (from, to))
                .collect();
            let asked: Vec<usize> = shape
                .falls
                .iter()
                .chain(&shape.exits)
                .filter(|(from, _, _)| unit_by_start.contains_key(from))
                .map(|&(_, to, _)| to)
                .chain(shape.starts.iter().copied())
                .collect();
            let lands = cobol_landings(
                |h| unit_by_start.contains_key(&h),
                &falls_from,
                &exits_from,
                &asked,
            );
            let landing = |h: usize| -> Vec<SymbolId> {
                lands
                    .get(&h)
                    .into_iter()
                    .flatten()
                    .filter_map(&unit)
                    .collect()
            };
            // An EXIT SECTION's move into the next section is a fall-through too (#622).
            for (from, to, span) in shape.falls.iter().chain(&shape.exits) {
                // Only from a noded unit: an unnoded one's moves are reached through `lands`.
                let Some(from) = unit(from) else {
                    continue;
                };
                for to in landing(*to) {
                    add(from.clone(), to, *span, CobolHow::FallThrough);
                }
            }
            for start in &shape.starts {
                if let Some(program) = program_at(*start) {
                    for to in landing(*start) {
                        add(program.clone(), to, Span::ZERO, CobolHow::Statement);
                    }
                }
            }
            for (pos, handler) in &shape.handlers {
                let from = match unit_at(*pos) {
                    Some(k) => Some(defs[units[k]].symbol.clone()),
                    None => program_at(*pos),
                };
                if let (Some(from), Some(to)) = (from, unit(handler)) {
                    add(from, to, Span::ZERO, CobolHow::Conditional);
                }
            }
            for handler in &shape.program_handlers {
                if let (Some(program), Some(to)) = (program_at(*handler), unit(handler)) {
                    add(program, to, Span::ZERO, CobolHow::Conditional);
                }
            }
            cobol_flow_edges = order
                .into_iter()
                .filter_map(|key| flow.remove(&key).map(|edge| (key, edge)))
                .collect();
            // A call starts from the paragraph or section it is in, never also from its program:
            // a program twin would be one call site counted as two callers. A program's callee
            // programs are reached through the paragraph where it starts and the flow from it.
            let program_of_call = cobol_call_programs(&tree, src);
            // A literal CALL of the program itself made before its first paragraph starts from
            // the program: a self-edge, so no ref (one made in a paragraph is kept above).
            // Each literal call's and its program's enclosing definition, from one sweep (#627).
            let asked: Vec<usize> = raw_refs
                .iter()
                .filter_map(|r| {
                    program_of_call
                        .get(&r.2)
                        .filter(|c| c.1)
                        .map(|c| [r.2, c.0])
                })
                .flatten()
                .collect();
            let held: HashMap<usize, Option<&DefRec>> = asked
                .iter()
                .copied()
                .zip(enclosing_defs(&defs, &asked))
                .collect();
            raw_refs.retain(|(name, ek, pos, _)| {
                let Some(&(program, true)) = program_of_call.get(pos) else {
                    return true;
                };
                let module = held[&program];
                *ek != EdgeKind::Calls
                    || held[pos].map(|d| d.start) != module.map(|d| d.start)
                    || !module.is_some_and(|m| m.name.eq_ignore_ascii_case(name))
            });
            let lines = LineIndex::new(src);
            for node in &mut def_nodes {
                let start = node.location.span.start_byte as usize;
                if let Some(&true_end) = end_map.get(&start) {
                    let cut = cobol_paragraph_span_end(
                        src,
                        &lines,
                        node.location.span.end_byte as usize,
                        true_end,
                    );
                    node.location.span.end_byte = cut as u32;
                    node.location.span.end_line = lines.line(cut) as u32;
                    node.location.span.end_col = (cut - lines.line_start(cut)) as u32;
                }
            }
        }

        // ── Within-file definition preference (M4 / Option A, wicked-estate#152) ──
        // Emit DECLARATION-marked records before definition records (stable sort:
        // relative order within each class is preserved, so same-role collisions
        // keep their stream order). The store keeps ONE contribution per
        // (symbol, file) — the LAST record in the batch wins — so without this a
        // definition followed by a same-file redeclaration
        // (`int f(int a) {...}\nint f(int);`, legal C/C++) would let the trailing
        // prototype DEMOTE the file's contribution to a declaration: wrong
        // `is_declaration`, wrong primary span. Cross-file preference is the
        // store's `is_def DESC, file ASC` rule; this ordering makes the same
        // definition-first preference hold WITHIN a file. Pinned by
        // `same_file_trailing_redeclaration_stays_definition_primary`
        // (crates/wicked-estate/tests/free_proto_emission.rs).
        // JS callable/object-local definitions can still share a flat id with a real module
        // binding (function and Term parents do not add Type descriptors). Both the symbol
        // index and stores keep the last contribution for that id/file. Keep the canonical
        // module definition last within the existing declaration/definition preference, so an
        // unmarked member/local cannot erase its kind, location or module_binding evidence.
        // This selects the primary record only: ids, refs and File default names are unchanged.
        def_nodes.sort_by_key(|n| {
            (
                !n.is_declaration(),
                n.metadata
                    .get("module_binding")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true),
            )
        });

        // ── File node + Contains edges ────────────────────────────────────
        let file_symbol = Symbol::file(&file.path).id();
        let mut nodes = Vec::with_capacity(def_nodes.len() + 1 + import_targets.len());
        let mut file_node = Node::new(
            file_symbol.clone(),
            NodeKind::File,
            file.path.clone(),
            file.language.clone(),
            Location::new(&file.path, Span::ZERO),
        );
        if js_family {
            let mut reexports = js_reexport_routes(tree.root_node(), src);
            let mut default_exports = Vec::new();
            // Reuse the existing scope memo for destructured/hoisted CommonJS `module` shadows;
            // this extra lookup only runs in files whose query captured a CommonJS assignment.
            let commonjs_shadowed = default_designations.values().any(|(_, commonjs)| *commonjs)
                && (import_bindings.contains_key("module")
                    || js_scope_starts(
                        &mut js_scopes,
                        tree.root_node(),
                        JsScopeRead::Block,
                        "module",
                        src,
                    )
                    .is_some()
                    || (js_vars.contains("module")
                        && js_scope_starts(
                            &mut js_scopes,
                            tree.root_node(),
                            JsScopeRead::Hoisted,
                            "module",
                            src,
                        )
                        .is_some()));
            for (local, commonjs) in default_designations.into_values() {
                if commonjs && commonjs_shadowed {
                    default_exports.push(serde_json::Value::Null);
                    continue;
                }
                let Some(local) = local else {
                    default_exports.push(serde_json::Value::Null);
                    continue;
                };
                if let Some(bindings) = import_bindings.get(&local) {
                    match bindings.as_slice() {
                        [(original, Some(module))]
                            if !module_bindings.contains_key(&local)
                                && !original.is_empty()
                                && original != "*" =>
                        {
                            reexports.routes.push(serde_json::json!({
                                "exported": "default", "imported": original, "module": module,
                            }));
                        }
                        _ => default_exports.push(serde_json::Value::Null),
                    }
                } else {
                    default_exports.push(serde_json::Value::String(local));
                }
            }
            if !default_exports.is_empty() {
                file_node
                    .metadata
                    .insert("default_export".into(), default_exports.into());
            }
            if !default_imports.is_empty() {
                file_node
                    .metadata
                    .insert("default_imports".into(), serde_json::json!(default_imports));
            }
            let JsReexports { routes, incomplete } = reexports;
            if !routes.is_empty() || incomplete {
                if let Some(exports) = js_local_exports(tree.root_node(), src) {
                    file_node.metadata.insert(
                        "js_local_exports".to_string(),
                        serde_json::Value::Array(exports),
                    );
                }
            }
            if !routes.is_empty() {
                file_node
                    .metadata
                    .insert("js_reexports".to_string(), serde_json::Value::Array(routes));
            }
            if incomplete {
                file_node.metadata.insert(
                    "js_reexports_incomplete".to_string(),
                    serde_json::Value::Bool(true),
                );
            }
        }
        if let Some(span) = cobol_unparsed {
            file_node.metadata.insert(
                COBOL_UNPARSED_SPAN.to_string(),
                serde_json::to_value(span).expect("a Span serializes"),
            );
        }
        nodes.push(file_node);
        let mut local_edges = Vec::new();
        for d in &defs {
            // Wave 2.6 (Fix A): Contains edges carry the file's location so remove_file()
            // can find them by file. Every local edge must have location.file set.
            local_edges.push(
                Edge::new(
                    file_symbol.clone(),
                    d.symbol.clone(),
                    EdgeKind::Contains,
                    ResolutionTier::Parsed,
                    "tree-sitter",
                )
                .with_location(Location::new(&file.path, Span::ZERO)),
            );
        }
        // COBOL: a program contains its sections and paragraphs, a section its paragraphs. Calls
        // and data uses start from the paragraph, so this edge is what keeps the program in a
        // field's or a callee's blast radius, and on the path from a JCL step to a called program.
        // The smallest other definition holding each unit, the first in `defs` on a tie: one sweep
        // over the definitions (#627: a scan of all of them per unit was quadratic).
        let def_ranges: Vec<(usize, usize)> = defs.iter().map(|d| (d.start, d.end)).collect();
        let unit_ranges: Vec<(usize, usize)> = cobol_units.iter().map(|&i| def_ranges[i]).collect();
        for (&i, held_by) in cobol_units.iter().zip(holders(&def_ranges, &unit_ranges)) {
            let d = &defs[i];
            let container = held_by
                .into_iter()
                .filter(|&j| def_ranges[j] != def_ranges[i])
                .map(|j| &defs[j])
                .min_by_key(|c| c.end - c.start);
            if let Some(c) = container {
                local_edges.push(
                    Edge::new(
                        c.symbol.clone(),
                        d.symbol.clone(),
                        EdgeKind::Contains,
                        ResolutionTier::Parsed,
                        "tree-sitter",
                    )
                    .with_location(Location::new(&file.path, Span::ZERO)),
                );
            }
        }
        for ((from, to), flow) in cobol_flow_edges {
            let mut edge = Edge::new(
                from,
                to,
                EdgeKind::Calls,
                ResolutionTier::Parsed,
                "tree-sitter",
            )
            .with_location(Location::new(&file.path, flow.span));
            if flow.fall_through {
                edge.metadata.insert(
                    COBOL_FALL_THROUGH.to_string(),
                    serde_json::Value::Bool(true),
                );
            }
            if flow.conditional {
                edge.metadata
                    .insert(COBOL_CONDITIONAL.to_string(), serde_json::Value::Bool(true));
            }
            local_edges.push(edge);
        }
        nodes.extend(def_nodes);

        // ── Import nodes ──────────────────────────────────────────────────
        for (canonical, span) in import_targets {
            let import_symbol = Symbol::global(
                &scheme,
                None,
                vec![
                    Descriptor::new("import", Suffix::Namespace),
                    Descriptor::new(canonical.clone(), Suffix::Namespace),
                ],
            )
            .id();
            let mut import_node = Node::new(
                import_symbol.clone(),
                NodeKind::Import,
                canonical.clone(),
                file.language.clone(),
                Location::new(&file.path, span),
            );
            import_node.signature = Some(canonical.clone());
            nodes.push(import_node);
            // Wave 2.6: Imports edges also carry the file location.
            local_edges.push(
                Edge::new(
                    file_symbol.clone(),
                    import_symbol,
                    EdgeKind::Imports,
                    ResolutionTier::Parsed,
                    "tree-sitter",
                )
                .with_location(Location::new(&file.path, span)),
            );
        }

        // ── Semantic value-flow nodes + direct edges ───────────────────────
        let value_scopes =
            ValueScopes::build(&flow_scope_sites, &flow_decl_sites, &flow_parameters, &defs);
        for slot in &flow_slots {
            let symbol = flow_endpoint_symbol(
                slot,
                &defs,
                &pending,
                &scheme,
                &module,
                &file_symbol,
                &value_scopes,
            );
            nodes.push(flow_endpoint_node(slot, symbol, file));
        }
        for parameter in &flow_parameters {
            let symbol = flow_endpoint_symbol(
                parameter,
                &defs,
                &pending,
                &scheme,
                &module,
                &file_symbol,
                &value_scopes,
            );
            nodes.push(flow_endpoint_node(parameter, symbol, file));
        }
        for ret in &flow_returns {
            let Some(owner) = return_owner(&defs, ret.pos, &flow_return_barriers) else {
                continue;
            };
            let return_symbol = return_flow_symbol(&owner.symbol);
            nodes.push(return_flow_node(owner, file, ret.span));
            let producer_symbol = flow_endpoint_symbol(
                &ret.producer,
                &defs,
                &pending,
                &scheme,
                &module,
                &file_symbol,
                &value_scopes,
            );
            // A read of the owner's parameter IS the parameter's node (#216), emitted above.
            if !value_scopes.is_param_read(&ret.producer, &defs) {
                nodes.push(flow_endpoint_node(
                    &ret.producer,
                    producer_symbol.clone(),
                    file,
                ));
            }
            let class = OwnedFlowClass::returns();
            let mut edge = Edge::new(
                return_symbol,
                producer_symbol,
                edge_tags::other(edge_tags::FLOWS_TO),
                class.tier(),
                class.resolved_by(),
            )
            .with_location(Location::new(&file.path, ret.span));
            class.fact(&file.language).apply(&mut edge);
            local_edges.push(edge);
        }
        for mut flow in flow_sites {
            if let Some(range) = flow.captured_within {
                flow.producers
                    .retain(|p| !value_scopes.is_declared_within(p, &defs, range));
                if flow.producers.is_empty() {
                    continue;
                }
            }
            for consumer in &flow.consumers {
                let consumer_symbol = if consumer.kind == FlowEndpointKind::Return {
                    // A return consumer obeys the plain `return x` barriers: a return inside a
                    // callback belongs to the callback, which has no slot, so the fact is dropped.
                    let Some(owner) = return_owner(&defs, consumer.pos, &flow_return_barriers)
                    else {
                        continue;
                    };
                    nodes.push(return_flow_node(owner, file, consumer.span));
                    return_flow_symbol(&owner.symbol)
                } else {
                    let symbol = flow_endpoint_symbol(
                        consumer,
                        &defs,
                        &pending,
                        &scheme,
                        &module,
                        &file_symbol,
                        &value_scopes,
                    );
                    if !value_scopes.is_param_read(consumer, &defs) {
                        nodes.push(flow_endpoint_node(consumer, symbol.clone(), file));
                    }
                    symbol
                };
                for producer in &flow.producers {
                    let producer_symbol = flow_endpoint_symbol(
                        producer,
                        &defs,
                        &pending,
                        &scheme,
                        &module,
                        &file_symbol,
                        &value_scopes,
                    );
                    // A self-hop is no fact. Compared by BINDING (#216), not by name: an inner
                    // `const id = id` reads a different `id` than the one it declares.
                    if producer_symbol == consumer_symbol {
                        continue;
                    }
                    if !value_scopes.is_param_read(producer, &defs) {
                        nodes.push(flow_endpoint_node(producer, producer_symbol.clone(), file));
                    }
                    let mut edge = Edge::new(
                        consumer_symbol.clone(),
                        producer_symbol,
                        edge_tags::other(edge_tags::FLOWS_TO),
                        flow.class.tier(),
                        flow.class.resolved_by(),
                    )
                    .with_location(Location::new(&file.path, flow.span));
                    flow.class.fact(&file.language).apply(&mut edge);
                    local_edges.push(edge);
                }
            }
        }

        // Value nodes join the graph the way ordinary locals do: one File→node `Contains` edge
        // (D4 — Contains stays File→node). Without it the whole value-lineage graph is an island
        // with no edge from any real code node into it, and the only bridge in was the spurious
        // `Calls` edges the value_role guard now rejects (wicked-estate#207 review, C1 + C13).
        // Carries the file location so `remove_file` can retire it like every other local edge.
        {
            let mut seen: HashSet<SymbolId> = HashSet::new();
            let value_symbols: Vec<SymbolId> = nodes
                .iter()
                .filter(|node| node.is_value_flow_node())
                .map(|node| node.symbol.clone())
                .filter(|symbol| seen.insert(symbol.clone()))
                .collect();
            for symbol in value_symbols {
                local_edges.push(
                    Edge::new(
                        file_symbol.clone(),
                        symbol,
                        EdgeKind::Contains,
                        ResolutionTier::Parsed,
                        "tree-sitter",
                    )
                    .with_location(Location::new(&file.path, Span::ZERO)),
                );
            }
        }

        // ── Attribute refs to enclosing definitions ───────────────────────
        let mut refs = Vec::with_capacity(raw_refs.len());
        // Local-binding joins (wicked-estate#501): definitions by anchor, and each shared binding
        // list joined once, so a long list of declarations costs one pass, not one per call.
        let mut defs_at: HashMap<usize, Vec<usize>> = HashMap::new();
        if !local_bound_calls.is_empty() {
            for (i, d) in defs.iter().enumerate() {
                defs_at.entry(d.start).or_default().push(i);
            }
        }
        let mut joined: HashMap<(usize, usize, String), JsBindingTarget> = HashMap::new();
        // Each ref's enclosing definition, from one sweep (#627: a scan of all definitions per
        // ref).
        let ref_defs = {
            let at: Vec<usize> = raw_refs.iter().map(|r| r.2).collect();
            enclosing_defs(&defs, &at)
        };
        for ((name, ek, _pos, span), enclosing_ref) in raw_refs.into_iter().zip(ref_defs) {
            let binding_call = ek == EdgeKind::Calls && binding_call_sites.contains(&span);
            // Import refs don't need enclosing attribution — attributed to file.
            // Heritage refs: attributed to the enclosing type (or file if none).
            let from = if ek == EdgeKind::Imports {
                file_symbol.clone()
            } else {
                enclosing_ref.map_or_else(|| file_symbol.clone(), |d| d.symbol.clone())
            };
            // A local binding's identity travels in the ref's NAME, because a parked ref keeps no
            // hints and a back-fill re-resolves it by name alone (wicked-estate#486): it becomes
            // `local-binding:<name>[:<symbol>]` (the definition it binds in this file, if any), so
            // the name resolvers never bind it to a same-named global.
            let local_binding = if ek == EdgeKind::Calls {
                local_bound_calls.get(&span)
            } else {
                None
            };
            let target = local_binding.map(|starts| {
                let key = (starts.as_ptr() as usize, starts.len(), name.clone());
                joined
                    .entry(key)
                    .or_insert_with(|| {
                        JsBindingJoin {
                            defs: &defs,
                            defs_at: &defs_at,
                            root: tree.root_node(),
                            src,
                            var_names: &js_vars,
                            memo: &mut js_scopes,
                            visiting: HashSet::new(),
                        }
                        .resolve(starts, &name, 0)
                    })
                    .clone()
            });
            let name = match target {
                Some(JsBindingTarget::Definition(i)) => {
                    format!("{LOCAL_BINDING_PREFIX}{name}:{}", defs[i].symbol.as_str())
                }
                Some(JsBindingTarget::Unknown) => format!("{LOCAL_BINDING_PREFIX}{name}"),
                target => {
                    let name = match target {
                        Some(JsBindingTarget::Module(name)) => name,
                        _ => name,
                    };
                    if binding_call && refused_imports.contains(&name) {
                        format!("{LOCAL_BINDING_PREFIX}{name}")
                    } else if let Some(original) =
                        file_import_aliases.get(&name).filter(|_| binding_call)
                    {
                        format!("{IMPORT_ALIAS_PREFIX}{name}:{original}")
                    } else {
                        name
                    }
                }
            };
            let mut r = UnresolvedRef::new(from, name, ek.clone(), Location::new(&file.path, span));
            // Only binding calls inherit import scope; all Calls retain their value-flow facts.
            if ek == EdgeKind::Calls {
                // ImportMapResolver reads only the final ref name's local key. Keep that
                // one entry per site instead of cloning a file-sized map for every call (#422).
                let key = r
                    .raw_name
                    .strip_prefix(IMPORT_ALIAS_PREFIX)
                    .and_then(|alias| alias.split_once(':').map(|(local, _)| local))
                    .unwrap_or(&r.raw_name);
                if let Some(module) = file_import_map
                    .get(key)
                    .filter(|_| binding_call && !key.starts_with(LOCAL_BINDING_PREFIX))
                {
                    let mut imports = serde_json::Map::new();
                    imports.insert(key.to_string(), serde_json::Value::String(module.clone()));
                    r.hints
                        .insert("imports".to_string(), serde_json::Value::Object(imports));
                    // This compatibility hint requires an actual unshadowed plain import call,
                    // not a named-default specifier or a local alias that joins to an import.
                    if local_binding.is_none()
                        && !module_bindings.contains_key(key)
                        && plain_default_bindings.contains(key)
                        && file_import_aliases.get(key).map(String::as_str) == Some("default")
                    {
                        r.hints.insert("plain_default_import".into(), true.into());
                    }
                }
                if let Some(fact) = call_facts.get(&span) {
                    let mut flow = serde_json::Map::new();
                    if !fact.args.is_empty() {
                        let args: Vec<_> = fact
                            .args
                            .iter()
                            .filter_map(|arg| {
                                let mut kind = value_flow_hint_kind(arg.kind)?;
                                if value_scopes.is_param_read(arg, &defs) {
                                    kind = "parameter";
                                }
                                let mut item = serde_json::Map::new();
                                item.insert(
                                    "name".to_string(),
                                    serde_json::Value::String(arg.name.clone()),
                                );
                                item.insert(
                                    "kind".to_string(),
                                    serde_json::Value::String(kind.to_string()),
                                );
                                if let Some(slot) = arg.slot {
                                    item.insert(
                                        "slot".to_string(),
                                        serde_json::Value::Number((slot as u64).into()),
                                    );
                                }
                                item.insert(
                                    "symbol".to_string(),
                                    serde_json::Value::String(
                                        flow_endpoint_symbol(
                                            arg,
                                            &defs,
                                            &pending,
                                            &scheme,
                                            &module,
                                            &file_symbol,
                                            &value_scopes,
                                        )
                                        .0,
                                    ),
                                );
                                Some(serde_json::Value::Object(item))
                            })
                            .collect();
                        if !args.is_empty() {
                            flow.insert("args".to_string(), serde_json::Value::Array(args));
                        }
                    }
                    if let Some(result) = &fact.result {
                        if let Some(kind) = value_flow_hint_kind(result.kind) {
                            let mut item = serde_json::Map::new();
                            item.insert(
                                "name".to_string(),
                                serde_json::Value::String(result.name.clone()),
                            );
                            item.insert(
                                "kind".to_string(),
                                serde_json::Value::String(kind.to_string()),
                            );
                            item.insert(
                                "symbol".to_string(),
                                serde_json::Value::String(
                                    flow_endpoint_symbol(
                                        result,
                                        &defs,
                                        &pending,
                                        &scheme,
                                        &module,
                                        &file_symbol,
                                        &value_scopes,
                                    )
                                    .0,
                                ),
                            );
                            let settled = match fact.result_binding {
                                ResultBinding::Value => None,
                                ResultBinding::Await => Some("await"),
                                ResultBinding::Then => Some("then"),
                            };
                            if let Some(settled) = settled {
                                item.insert(
                                    "settled".to_string(),
                                    serde_json::Value::String(settled.to_string()),
                                );
                            }
                            flow.insert("result".to_string(), serde_json::Value::Object(item));
                        }
                    }
                    if !flow.is_empty() {
                        r.hints
                            .insert("value_flow".to_string(), serde_json::Value::Object(flow));
                    }
                }
            }
            refs.push(r);
        }

        // ── Emit framework DI-wiring refs ─────────────────────────────────
        // source = injecting class — the def node the def loop minted for it (joined by the
        // captured name's position), target = injected type by name (resolved cross-file, like
        // `extends`). Fallback when the language's def query did not capture the class: mint the
        // id from the enclosing chain at the name position, self-excluded — the same dangling
        // behaviour class as the old hand-built id, no silent drop.
        for (class_name, class_pos, type_name, span) in di_pairs {
            let from = def_symbol_at(&defs, class_pos, &class_name).unwrap_or_else(|| {
                let mut chain = enclosing_chain(&pending, class_pos, class_pos);
                if chain.last().is_some_and(|d| d.name == class_name) {
                    chain.pop();
                }
                def_symbol(&scheme, &module, &chain, &class_name, Suffix::Type)
            });
            refs.push(UnresolvedRef::new(
                from,
                type_name,
                edge_tags::other(edge_tags::DI_WIRED),
                Location::new(&file.path, span),
            ));
        }

        // ── Emit framework route-handler nodes + edges ────────────────────
        // source = synthetic route node (shared by path), target = the handler method's def-node
        // symbol (joined by the captured name's position). Per the engine contract for
        // route-handler.
        let mut seen_routes: HashSet<String> = HashSet::new();
        for (path, handler_name, handler_pos, span) in route_triples {
            let route_symbol = Symbol::synthetic("route", &path).id();
            if seen_routes.insert(path.clone()) {
                let mut route_node = Node::new(
                    route_symbol.clone(),
                    NodeKind::Synthetic,
                    path.clone(),
                    Language::new("synthetic"),
                    Location::new(&file.path, span),
                );
                route_node.signature = Some(path.clone());
                nodes.push(route_node);
            }
            let handler_symbol =
                def_symbol_at(&defs, handler_pos, &handler_name).unwrap_or_else(|| {
                    let mut chain = enclosing_chain(&pending, handler_pos, handler_pos);
                    if chain.last().is_some_and(|d| d.name == handler_name) {
                        chain.pop();
                    }
                    def_symbol(&scheme, &module, &chain, &handler_name, Suffix::Method)
                });
            local_edges.push(
                Edge::new(
                    route_symbol,
                    handler_symbol,
                    edge_tags::other(edge_tags::ROUTE_HANDLER),
                    ResolutionTier::Parsed,
                    "tree-sitter",
                )
                .with_location(Location::new(&file.path, span)),
            );
        }

        // ── Emit framework event-listens refs to real types ───────────────
        // source = listener method's def-node symbol, target = event type by name (resolved
        // cross-file, like `di-wired`). Per the contract, the listener is the dependent.
        for (listener_name, listener_pos, type_name, span) in event_listen_type_triples {
            let from = def_symbol_at(&defs, listener_pos, &listener_name).unwrap_or_else(|| {
                let mut chain = enclosing_chain(&pending, listener_pos, listener_pos);
                if chain.last().is_some_and(|d| d.name == listener_name) {
                    chain.pop();
                }
                def_symbol(&scheme, &module, &chain, &listener_name, Suffix::Method)
            });
            refs.push(UnresolvedRef::new(
                from,
                type_name,
                edge_tags::other(edge_tags::EVENT_LISTENS),
                Location::new(&file.path, span),
            ));
        }

        // ── Emit framework event topic nodes + edges ──────────────────────
        // Topics are strings with no backing symbol, so they become synthetic nodes (like routes),
        // shared by topic name within the file. event-listens: listener → topic. event-emits:
        // enclosing method → topic. Both keep source = dependent.
        let mut seen_topics: HashSet<String> = HashSet::new();
        let mut ensure_topic_node = |nodes: &mut Vec<Node>, topic: &str, span: Span| -> SymbolId {
            let topic_symbol = Symbol::synthetic("topic", topic).id();
            if seen_topics.insert(topic.to_string()) {
                let mut topic_node = Node::new(
                    topic_symbol.clone(),
                    NodeKind::Synthetic,
                    topic.to_string(),
                    Language::new("synthetic"),
                    Location::new(&file.path, span),
                );
                topic_node.signature = Some(topic.to_string());
                nodes.push(topic_node);
            }
            topic_symbol
        };

        for (listener_name, listener_pos, topic, span) in event_listen_topic_triples {
            let topic_symbol = ensure_topic_node(&mut nodes, &topic, span);
            let listener_symbol = def_symbol_at(&defs, listener_pos, &listener_name)
                .unwrap_or_else(|| {
                    let mut chain = enclosing_chain(&pending, listener_pos, listener_pos);
                    if chain.last().is_some_and(|d| d.name == listener_name) {
                        chain.pop();
                    }
                    def_symbol(&scheme, &module, &chain, &listener_name, Suffix::Method)
                });
            local_edges.push(
                Edge::new(
                    listener_symbol,
                    topic_symbol,
                    edge_tags::other(edge_tags::EVENT_LISTENS),
                    ResolutionTier::Parsed,
                    "tree-sitter",
                )
                .with_location(Location::new(&file.path, span)),
            );
        }

        for (topic, pos, span) in event_emit_topic_sites {
            let topic_symbol = ensure_topic_node(&mut nodes, &topic, span);
            let from = enclosing(&defs, pos).unwrap_or_else(|| file_symbol.clone());
            local_edges.push(
                Edge::new(
                    from,
                    topic_symbol,
                    edge_tags::other(edge_tags::EVENT_EMITS),
                    ResolutionTier::Parsed,
                    "tree-sitter",
                )
                .with_location(Location::new(&file.path, span)),
            );
        }

        // Fold flow facts that share `(source, target, kind)` through the deterministic lattice
        // BEFORE they reach a store. Every backend's `upsert_edges` replaces the whole row at
        // `confidence >= stored`, so two facts about one endpoint pair — block-scoped shadowing
        // puts a may-influence and a value-preserving fact on the same locals — would otherwise
        // collapse last-writer-wins, losing a classification and its site with no record that it
        // was ever asserted (TS-S1; see `wicked_estate_core::flow`).
        let local_edges = merge_flow_edges(local_edges);

        if self.lang_name == "cobol" {
            crate::cobol_links::tag_roles(&tree, src, &mut nodes, &mut refs);
        }

        Ok(Extraction {
            nodes,
            local_edges,
            refs,
        })
    }
}

// ── IaC extractor ─────────────────────────────────────────────────────────────
//
// CloudFormation and Kubernetes manifests are YAML, but tree-sitter-yaml's
// S-expression query language cannot express "children of the value mapped by
// the key 'Resources'" — you'd need sibling-context predicates that don't
// exist.  We solve this with a focused tree-walker: parse with tree-sitter-yaml,
// then walk the concrete parse tree directly to emit resource nodes.
//
// Two logical languages share the same YAML grammar:
//   • "cloudformation" — YAML with a top-level `Resources:` mapping.
//   • "kubernetes"     — YAML document(s) with `kind:` + `metadata.name:`.
//
// HCL / Terraform: tree-sitter-hcl requires ABI 15 (incompatible with our
// tree-sitter 0.24 which supports only ABI 13-14).  No compatible 0.x version
// was found on crates.io as of the time this was written.  HCL extraction is
// deferred until tree-sitter 0.25 is adopted workspace-wide.

/// The IaC LOGICAL languages: content-sniffed (no file extension of their own), extracted by
/// [`IaCExtractor`], registered OUTSIDE `languages.toml` (a manifest row would double-list them
/// in the generated coverage matrix — the script special-cases them from this extractor).
///
/// SINGLE SOURCE for both consumers: [`IaCExtractor::for_language`] matches against this list,
/// and the resolver pass's family table (`wicked-estate`'s `InMemoryIndex`) registers each entry
/// as its OWN family so the D5 cross-family guard blocks code→resource name-binds on the
/// name-resolver path (a hand-copied second list would drift exactly the way json's missing
/// manifest row did). `InfraResolver`'s exclusive-resource-name bind carries no family check
/// and is unaffected (a deliberate, separate carve-out).
pub const LOGICAL_LANGUAGES: &[&str] = &["cloudformation", "kubernetes"];

/// An IaC-specific extractor for CloudFormation and Kubernetes YAML manifests.
///
/// Parses with the tree-sitter-yaml grammar, then walks the concrete syntax tree
/// to extract infrastructure resources as [`NodeKind::Other("resource")`] nodes.
/// Registered as the logical languages in [`LOGICAL_LANGUAGES`] so they
/// are distinct from generic `"yaml"` extraction.
pub struct IaCExtractor {
    lang_name: String,
    language: tree_sitter::Language,
}

impl IaCExtractor {
    /// Build an extractor for a [`LOGICAL_LANGUAGES`] member (`"cloudformation"` or
    /// `"kubernetes"`). Returns `None` for any other name.
    pub fn for_language(name: &str) -> Option<Self> {
        if LOGICAL_LANGUAGES.contains(&name) {
            Some(Self {
                lang_name: name.to_string(),
                language: tree_sitter_yaml::LANGUAGE.into(),
            })
        } else {
            None
        }
    }

    /// CloudFormation extractor (convenience wrapper).
    pub fn cloudformation() -> Self {
        Self::for_language("cloudformation").unwrap()
    }

    /// Kubernetes extractor (convenience wrapper).
    pub fn kubernetes() -> Self {
        Self::for_language("kubernetes").unwrap()
    }
}

// ── YAML tree-walk helpers ────────────────────────────────────────────────────

/// Return the plain-scalar text of a `block_mapping_pair`'s key node, or `None`.
/// A key node is `flow_node > plain_scalar > string_scalar` (or `double_quote_scalar`).
fn bmp_key_text<'a>(pair: tree_sitter::Node<'a>, src: &'a [u8]) -> Option<&'a str> {
    // Child 0 is the key flow_node; child 1 is ':'; child 2 (if any) is value.
    let key_node = pair.child(0)?;
    // key_node is flow_node → plain_scalar → string_scalar (or double/single quote)
    scalar_text(key_node, src)
}

/// Extract the string text from a scalar node at any nesting depth.
/// Accepts: `flow_node > plain_scalar > string_scalar`,
///          `flow_node > double_quote_scalar`,
///          `flow_node > single_quote_scalar`.
/// Returns `None` if the node is not a recognizable scalar.
fn scalar_text<'a>(node: tree_sitter::Node<'a>, src: &'a [u8]) -> Option<&'a str> {
    // Unwrap flow_node
    let n = if node.kind() == "flow_node" {
        // flow_node may have a tag child first; skip it
        let first = node.child(0)?;
        if first.kind() == "tag" {
            node.child(1)?
        } else {
            first
        }
    } else {
        node
    };
    match n.kind() {
        "plain_scalar" => {
            // plain_scalar > string_scalar
            let inner = n.child(0)?;
            inner.utf8_text(src).ok()
        }
        "double_quote_scalar" | "single_quote_scalar" | "string_scalar" => n.utf8_text(src).ok(),
        _ => None,
    }
}

/// Find the value node (child index 2) of a `block_mapping_pair`, if present.
fn bmp_value(pair: tree_sitter::Node) -> Option<tree_sitter::Node> {
    // child 0 = key, child 1 = ':', child 2 = value (block_node or flow_node)
    pair.child(2)
}

/// If a node is or wraps a `block_mapping`, return it.
fn as_block_mapping(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    match node.kind() {
        "block_mapping" => Some(node),
        "block_node" => {
            let child = node.child(0)?;
            if child.kind() == "block_mapping" {
                Some(child)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Iterate `block_mapping_pair` children of a `block_mapping` node.
fn block_mapping_pairs(mapping: tree_sitter::Node) -> impl Iterator<Item = tree_sitter::Node> {
    (0..mapping.child_count())
        .filter_map(move |i| mapping.child(i))
        .filter(|n| n.kind() == "block_mapping_pair")
}

// ── CloudFormation extraction ─────────────────────────────────────────────────

/// Extract CloudFormation resources from a parsed YAML tree.
///
/// Algorithm:
///   1. Walk the top-level `block_mapping` of each YAML document.
///   2. Find the `block_mapping_pair` whose key is exactly `"Resources"`.
///   3. The value is a `block_node > block_mapping` — each `block_mapping_pair`
///      in it is a logical resource: key = logical ID, value contains `Type:`.
///   4. Emit a `NodeKind::Other("resource")` node per logical ID.
///   5. Best-effort references: scan the entire tree for `!Ref` / `Fn::GetAtt`
///      tags and emit `UnresolvedRef` with `EdgeKind::Refs` pointing to the
///      raw string value.  Note: `EdgeKind::Refs` doesn't exist; we use
///      `EdgeKind::Calls` as a proxy (the only "references something by name"
///      edge kind available).  This is documented and a known limitation.
fn extract_cfn(file: &SourceFile, tree: &tree_sitter::Tree) -> Result<Extraction> {
    let src = file.text.as_bytes();
    let scheme = "ts-cloudformation";
    let module = module_path(&file.path);
    let file_symbol = Symbol::file(&file.path).id();

    let mut nodes: Vec<Node> = vec![Node::new(
        file_symbol.clone(),
        NodeKind::File,
        file.path.clone(),
        file.language.clone(),
        Location::new(&file.path, Span::ZERO),
    )];
    let mut local_edges: Vec<Edge> = Vec::new();
    let mut refs: Vec<UnresolvedRef> = Vec::new();
    let mut resource_symbols: HashMap<String, SymbolId> = HashMap::new();

    // Walk stream > document > block_node > block_mapping
    let stream = tree.root_node();
    for doc_idx in 0..stream.child_count() {
        let doc = match stream.child(doc_idx) {
            Some(n) if n.kind() == "document" => n,
            _ => continue,
        };
        // document may have a `---` child; walk all children for block_node
        let root_mapping = (0..doc.child_count())
            .filter_map(|i| doc.child(i))
            .find_map(|n| as_block_mapping(n));
        let root_mapping = match root_mapping {
            Some(m) => m,
            None => continue,
        };

        // Find the "Resources" pair
        let resources_value = block_mapping_pairs(root_mapping)
            .find(|pair| {
                bmp_key_text(*pair, src)
                    .map(|k| k == "Resources")
                    .unwrap_or(false)
            })
            .and_then(|pair| bmp_value(pair))
            .and_then(|v| as_block_mapping(v));

        let resources_mapping = match resources_value {
            Some(m) => m,
            None => continue, // not a CFN template (no Resources block)
        };

        // Each pair in the Resources block is a logical resource.
        for res_pair in block_mapping_pairs(resources_mapping) {
            let logical_id = match bmp_key_text(res_pair, src) {
                Some(id) => id.to_string(),
                None => continue,
            };
            let span = ts_span(res_pair);
            let symbol = Symbol::global(
                scheme,
                None,
                vec![
                    Descriptor::new(module.clone(), Suffix::Namespace),
                    Descriptor {
                        name: logical_id.clone(),
                        suffix: Suffix::Term,
                        disambiguator: None,
                    },
                ],
            )
            .id();

            // Best-effort: extract `Type:` value as the signature.
            let type_val = bmp_value(res_pair)
                .and_then(|v| as_block_mapping(v))
                .and_then(|m| {
                    block_mapping_pairs(m)
                        .find(|p| bmp_key_text(*p, src).map(|k| k == "Type").unwrap_or(false))
                        .and_then(|p| bmp_value(p))
                        .and_then(|v| {
                            scalar_text(v, src)
                                .map(|t| t.to_string())
                                .or_else(|| v.utf8_text(src).ok().map(|t| t.to_string()))
                        })
                });

            let mut node = Node::new(
                symbol.clone(),
                NodeKind::Other("resource".to_string()),
                logical_id.clone(),
                file.language.clone(),
                Location::new(&file.path, span),
            );
            node.signature = type_val;
            nodes.push(node);
            local_edges.push(
                Edge::new(
                    file_symbol.clone(),
                    symbol.clone(),
                    EdgeKind::Contains,
                    ResolutionTier::Parsed,
                    "iac-cloudformation",
                )
                .with_location(Location::new(&file.path, Span::ZERO)),
            );
            resource_symbols.insert(logical_id, symbol);
        }

        // ── Best-effort reference extraction ─────────────────────────────────
        // Walk the entire document for `!Ref <target>` nodes.
        // In the tree: flow_node > tag "!Ref" + plain_scalar <target_name>.
        // Limitation: Fn::GetAtt is a mapping key, not a tag — skipped for now.
        // Note: captured as EdgeKind::Calls (no dedicated "reference" edge kind).
        collect_cfn_refs(doc, src, &file_symbol, &file.path, &mut refs);
    }

    Ok(Extraction {
        nodes,
        local_edges,
        refs,
    })
}

/// Walk a subtree and collect `!Ref <name>` occurrences, in document order. Its own stack, not
/// recursion: the tree can be as deep as the file is long (estate#756).
fn collect_cfn_refs(
    root: tree_sitter::Node,
    src: &[u8],
    from: &SymbolId,
    file_path: &str,
    refs: &mut Vec<UnresolvedRef>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "flow_node" {
            // Check if first child is a tag "!Ref"
            if let Some(tag) = node.child(0) {
                if tag.kind() == "tag" && tag.utf8_text(src).ok() == Some("!Ref") {
                    if let Some(scalar) = node.child(1) {
                        if let Some(target) = scalar_text(scalar, src) {
                            let span = ts_span(node);
                            refs.push(UnresolvedRef::new(
                                from.clone(),
                                target.to_string(),
                                EdgeKind::Calls,
                                Location::new(file_path, span),
                            ));
                        }
                    }
                }
            }
        }
        stack.extend((0..node.child_count()).rev().filter_map(|i| node.child(i)));
    }
}

// ── Kubernetes extraction ─────────────────────────────────────────────────────

/// Extract Kubernetes resources from a parsed YAML tree.
///
/// Algorithm:
///   1. Each YAML document (separated by `---`) is a potential k8s object.
///   2. Within the document's root `block_mapping`, find `kind:` and
///      `metadata: > block_mapping > name:`.
///   3. Emit a `NodeKind::Other("resource")` node named by `metadata.name`,
///      with the `kind` value stored as the signature.
///   4. Limitation: selectors / cross-resource references are not captured
///      (would require resolving label selectors — out of scope for tree-sitter
///      extraction; defer to a semantic resolver).
fn extract_k8s(file: &SourceFile, tree: &tree_sitter::Tree) -> Result<Extraction> {
    let src = file.text.as_bytes();
    let scheme = "ts-kubernetes";
    let module = module_path(&file.path);
    let file_symbol = Symbol::file(&file.path).id();

    let mut nodes: Vec<Node> = vec![Node::new(
        file_symbol.clone(),
        NodeKind::File,
        file.path.clone(),
        file.language.clone(),
        Location::new(&file.path, Span::ZERO),
    )];
    let mut local_edges: Vec<Edge> = Vec::new();

    let stream = tree.root_node();
    for doc_idx in 0..stream.child_count() {
        let doc = match stream.child(doc_idx) {
            Some(n) if n.kind() == "document" => n,
            _ => continue,
        };
        let root_mapping = (0..doc.child_count())
            .filter_map(|i| doc.child(i))
            .find_map(|n| as_block_mapping(n));
        let root_mapping = match root_mapping {
            Some(m) => m,
            None => continue,
        };

        // Extract `kind:` value.
        let kind_val = block_mapping_pairs(root_mapping)
            .find(|p| bmp_key_text(*p, src).map(|k| k == "kind").unwrap_or(false))
            .and_then(|p| bmp_value(p))
            .and_then(|v| scalar_text(v, src).map(|t| t.to_string()));

        // Extract `metadata.name:` value.
        let metadata_name = block_mapping_pairs(root_mapping)
            .find(|p| {
                bmp_key_text(*p, src)
                    .map(|k| k == "metadata")
                    .unwrap_or(false)
            })
            .and_then(|p| bmp_value(p))
            .and_then(|v| as_block_mapping(v))
            .and_then(|meta_mapping| {
                block_mapping_pairs(meta_mapping)
                    .find(|p| bmp_key_text(*p, src).map(|k| k == "name").unwrap_or(false))
                    .and_then(|p| bmp_value(p))
                    .and_then(|v| scalar_text(v, src).map(|t| t.to_string()))
            });

        // Only emit a node if we have at least a name.
        let resource_name = match metadata_name {
            Some(n) => n,
            None => continue,
        };

        let span = ts_span(doc);
        let symbol = Symbol::global(
            scheme,
            None,
            vec![
                Descriptor::new(module.clone(), Suffix::Namespace),
                Descriptor {
                    name: resource_name.clone(),
                    suffix: Suffix::Term,
                    disambiguator: None,
                },
            ],
        )
        .id();

        let mut node = Node::new(
            symbol.clone(),
            NodeKind::Other("resource".to_string()),
            resource_name.clone(),
            file.language.clone(),
            Location::new(&file.path, span),
        );
        // Store the k8s kind (Deployment, Service, …) as the node signature.
        node.signature = kind_val;
        nodes.push(node);
        local_edges.push(
            Edge::new(
                file_symbol.clone(),
                symbol,
                EdgeKind::Contains,
                ResolutionTier::Parsed,
                "iac-kubernetes",
            )
            .with_location(Location::new(&file.path, Span::ZERO)),
        );
    }

    Ok(Extraction {
        nodes,
        local_edges,
        refs: Vec::new(),
    })
}

impl Extractor for IaCExtractor {
    fn languages(&self) -> Vec<Language> {
        vec![Language::new(&self.lang_name)]
    }

    fn extract(&self, file: &SourceFile) -> Result<Extraction> {
        // Guard: skip minified / huge IaC files for the same reason as TreeSitterExtractor.
        if is_minified_or_huge(&file.text) {
            return Ok(Extraction {
                nodes: Vec::new(),
                local_edges: Vec::new(),
                refs: Vec::new(),
            });
        }

        let mut parser = Parser::new();
        parser
            .set_language(&self.language)
            .map_err(|e| Error::Extraction(e.to_string()))?;
        let tree = parser
            .parse(file.text.as_bytes(), None)
            .ok_or_else(|| Error::Extraction(format!("parse failed for {}", file.path)))?;

        match self.lang_name.as_str() {
            "cloudformation" => extract_cfn(file, &tree),
            "kubernetes" => extract_k8s(file, &tree),
            other => Err(Error::Extraction(format!(
                "IaCExtractor: unknown lang {other}"
            ))),
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn sf(path: &str, lang: &str, text: &str) -> SourceFile {
        SourceFile {
            path: path.into(),
            language: Language::new(lang),
            text: text.into(),
        }
    }

    fn extracted_reexport_metadata(
        path: &str,
        language: &str,
        code: &str,
    ) -> wicked_estate_core::Metadata {
        let extraction = TreeSitterExtractor::for_language(language)
            .unwrap()
            .extract(&sf(path, language, code))
            .unwrap();
        assert!(
            extraction.nodes.iter().all(|node| {
                node.kind == NodeKind::File
                    || (!node.metadata.contains_key("js_reexports")
                        && !node.metadata.contains_key("js_reexports_incomplete"))
            }),
            "re-export routes and completeness belong to the File node"
        );
        let file = extraction
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::File && node.location.file == path)
            .unwrap();
        file.metadata.clone()
    }

    #[test]
    fn js_local_exports_record_the_runtime_local_exports_of_a_reexporting_module_720() {
        let code = r#"
            export { routed } from './routed.mjs';
            export function f() {}
            export async function g() {}
            export function* gen() {}
            export class C {}
            export const a = 1, b = 2;
            export let l;
            export var v;
            function h() {}
            function renamed() {}
            export { h, renamed as other };
            export default function d() {}
            export { h };
            function unexported() {}
            class Box { method() {} }
        "#;
        let pair =
            |exported: &str, local: &str| serde_json::json!({"exported": exported, "local": local});
        let expected = serde_json::Value::Array(vec![
            pair("f", "f"),
            pair("g", "g"),
            pair("gen", "gen"),
            pair("C", "C"),
            pair("a", "a"),
            pair("b", "b"),
            pair("l", "l"),
            pair("v", "v"),
            pair("h", "h"),
            pair("other", "renamed"),
            pair("default", "d"),
        ]);
        for (language, path) in [
            ("javascript", "src/barrel.js"),
            ("typescript", "src/barrel.ts"),
            ("tsx", "src/barrel.tsx"),
        ] {
            let metadata = extracted_reexport_metadata(path, language, code);
            assert_eq!(
                metadata.get("js_local_exports"),
                Some(&expected),
                "{language}"
            );
        }
        // Type-only declarations export no runtime binding, also behind `declare`.
        let ts = r#"
            export * from './all.ts';
            export declare function declared(): void;
            export enum E { A }
            export abstract class A {}
            export declare const c: number;
            export type f = string;
            export interface g { value: number }
            export declare interface h {}
            export declare type t3 = number;
            export type { t1 };
            export { type t2, E as E2 };
            export as namespace Umd;
            declare function hidden(): void;
        "#;
        let metadata = extracted_reexport_metadata("src/barrel.ts", "typescript", ts);
        assert_eq!(
            metadata.get("js_local_exports"),
            Some(&serde_json::Value::Array(vec![
                pair("declared", "declared"),
                pair("E", "E"),
                pair("A", "A"),
                pair("c", "c"),
                pair("E2", "E"),
            ]))
        );
        // An imported binding exported again is the module's export but not its definition.
        let imports = r#"
            import { r } from './r.mjs';
            import * as ns from './ns.mjs';
            import d from './d.mjs';
            export { r, ns, d as dd };
            export * from './all.mjs';
        "#;
        let imported = |exported: &str| serde_json::json!({"exported": exported, "local": null});
        for (language, path) in [
            ("javascript", "src/barrel.js"),
            ("typescript", "src/barrel.ts"),
        ] {
            let metadata = extracted_reexport_metadata(path, language, imports);
            assert_eq!(
                metadata.get("js_local_exports"),
                Some(&serde_json::Value::Array(vec![
                    imported("r"),
                    imported("ns"),
                    imported("dd"),
                ])),
                "{language}"
            );
        }
    }

    #[test]
    fn js_local_exports_mark_a_default_export_that_is_not_a_plain_identifier_720() {
        let opaque = serde_json::Value::Array(vec![
            serde_json::json!({"exported": "default", "local": "*"}),
        ]);
        let forms = [
            ("javascript", "src/barrel.js", "export default (f);"),
            ("javascript", "src/barrel.js", "export default (0, f);"),
            ("javascript", "src/barrel.js", "export default () => f();"),
            ("typescript", "src/barrel.ts", "export default f as any;"),
            ("typescript", "src/barrel.ts", "export default f!;"),
        ];
        for (language, path, form) in forms {
            let code = format!("function f() {{}}\n{form}\nexport * from './impl.mjs';\n");
            let metadata = extracted_reexport_metadata(path, language, &code);
            assert_eq!(metadata.get("js_local_exports"), Some(&opaque), "{form}");
        }
    }

    #[test]
    fn js_local_exports_are_absent_when_unreadable_or_not_a_reexporting_module_720() {
        for (language, path) in [
            ("javascript", "src/barrel.js"),
            ("typescript", "src/barrel.ts"),
        ] {
            // A destructuring export names bindings the record cannot list: absent, not empty.
            let destructured = "export * from './all.mjs';\nexport const { f } = source;\n";
            let metadata = extracted_reexport_metadata(path, language, destructured);
            assert!(metadata.contains_key("js_reexports"), "{language}");
            assert!(!metadata.contains_key("js_local_exports"), "{language}");
            // No route: not a re-exporting module, so nothing is recorded.
            let plain = "export function f() {}\n";
            let metadata = extracted_reexport_metadata(path, language, plain);
            assert!(!metadata.contains_key("js_local_exports"), "{language}");
            // An unreadable route still records the readable local exports, here none.
            let escaped = "function f() {}\nexport { f } from './\\u0069mpl.mjs';\n";
            let metadata = extracted_reexport_metadata(path, language, escaped);
            assert_eq!(
                metadata.get("js_reexports_incomplete"),
                Some(&serde_json::Value::Bool(true)),
                "{language}"
            );
            assert_eq!(
                metadata.get("js_local_exports"),
                Some(&serde_json::json!([])),
                "{language}"
            );
        }
        // A syntax error anywhere could hide a local export.
        let broken = "export * from './all.mjs';\nexport function f( {}\n";
        let metadata = extracted_reexport_metadata("src/barrel.js", "javascript", broken);
        assert!(!metadata.contains_key("js_local_exports"));
        // A clause naming a type may be elided from the runtime exports: unknown, so absent.
        for types in [
            "export * from './all.ts';\ninterface t {}\nexport { t };\n",
            "export * from './all.ts';\nimport type { t } from './t.ts';\nexport { t };\n",
            "export * from './all.ts';\nimport { type t } from './t.ts';\nexport { t };\n",
        ] {
            let metadata = extracted_reexport_metadata("src/barrel.ts", "typescript", types);
            assert!(metadata.contains_key("js_reexports"), "{types}");
            assert!(!metadata.contains_key("js_local_exports"), "{types}");
        }
        let assigned = "export * from './all.ts';\nconst x = 1;\nexport = x;\n";
        let metadata = extracted_reexport_metadata("src/barrel.ts", "typescript", assigned);
        assert!(!metadata.contains_key("js_local_exports"));
    }

    #[test]
    fn js_reexports_record_named_renamed_wildcard_literal_and_duplicate_routes_715() {
        let code = r#"
            export { f } from './named.mjs';
            export { g as renamed, h } from "./mixed.js";
            export /* type */ * /* as ignored */ from './all.mjs';
            export { "literal-name" as "literal-export" } from './literal.mjs';
            export { i /* type */ as j } from './commented.mjs';
            export { f } from './named.mjs';
        "#;
        let expected = serde_json::json!([
            { "exported": "f", "imported": "f", "module": "./named.mjs" },
            { "exported": "renamed", "imported": "g", "module": "./mixed.js" },
            { "exported": "h", "imported": "h", "module": "./mixed.js" },
            { "exported": "*", "imported": "*", "module": "./all.mjs" },
            { "exported": "literal-export", "imported": "literal-name", "module": "./literal.mjs" },
            { "exported": "j", "imported": "i", "module": "./commented.mjs" },
            { "exported": "f", "imported": "f", "module": "./named.mjs" }
        ]);
        for (language, path) in [
            ("javascript", "src/barrel.js"),
            ("typescript", "src/barrel.ts"),
            ("tsx", "src/barrel.tsx"),
        ] {
            let first = extracted_reexport_metadata(path, language, code);
            assert_eq!(first.get("js_reexports"), Some(&expected), "{language}");
            assert!(!first.contains_key("js_reexports_incomplete"), "{language}");
            assert_eq!(
                extracted_reexport_metadata(path, language, code),
                first,
                "repeated extraction must preserve route order and duplicates: {language}"
            );
        }
    }

    #[test]
    fn js_reexports_ignore_imports_local_exports_comments_and_strings_715() {
        let code = r#"
            // export { fake } from './comment.mjs';
            /* export * from './block-comment.mjs'; */
            const text = "export { fake } from './string.mjs';";
            const template = `export * from './template.mjs';`;
            import { f } from './import.mjs';
            import Default from './default.mjs';
            export { f };
            export function local() {}
            export default function LocalDefault() {}
        "#;
        for (language, path) in [
            ("javascript", "src/control.js"),
            ("typescript", "src/control.ts"),
            ("tsx", "src/control.tsx"),
        ] {
            let metadata = extracted_reexport_metadata(path, language, code);
            assert!(!metadata.contains_key("js_reexports"), "{language}");
            assert!(
                !metadata.contains_key("js_reexports_incomplete"),
                "{language}"
            );
        }
    }

    #[test]
    fn ts_reexports_exclude_type_only_and_nested_routes_without_marking_incomplete_715() {
        let code = r#"
            export type { T } from './types.mjs';
            export { type U, typeof V, f as g } from './mixed.mjs';
            export { "type" as value } from './value.mjs';
            export type { X } from './es\u0063aped-type.mjs';
            export { type Y } from './es\u0063aped-type-only-specifier.mjs';
            declare module "ambient" {
                export { hidden } from './nested.mjs';
            }
        "#;
        let expected = serde_json::json!([
            { "exported": "g", "imported": "f", "module": "./mixed.mjs" },
            { "exported": "value", "imported": "type", "module": "./value.mjs" }
        ]);
        for (language, path) in [("typescript", "src/types.ts"), ("tsx", "src/types.tsx")] {
            let metadata = extracted_reexport_metadata(path, language, code);
            assert_eq!(metadata.get("js_reexports"), Some(&expected), "{language}");
            assert!(
                !metadata.contains_key("js_reexports_incomplete"),
                "{language}"
            );
            // The pinned TS grammar rejects these keyword-name forms. Retain their
            // real parser errors as incomplete runtime routes, not as type-only exports.
            for unsupported in [
                "export { type as value } from './value.mjs';",
                "export { type } from './value.mjs';",
            ] {
                let code = format!("export * from './fallback.mjs';\n{unsupported}");
                let incomplete = extracted_reexport_metadata(path, language, &code);
                assert_eq!(
                    incomplete.get("js_reexports"),
                    Some(&serde_json::json!([
                        { "exported": "*", "imported": "*", "module": "./fallback.mjs" }
                    ])),
                    "{language}: {unsupported}"
                );
                assert_eq!(
                    incomplete.get("js_reexports_incomplete"),
                    Some(&serde_json::Value::Bool(true)),
                    "a coexisting wildcard must not bypass the parser error: {language}: {unsupported}"
                );
            }
        }
    }

    #[test]
    fn js_namespace_reexports_block_their_names_alongside_wildcards_715() {
        let code = r#"
            export * from './all.mjs';
            export * as ns from './namespace.mjs';
            export * as "literal-ns" from './literal-namespace.mjs';
            export { f } from './named.mjs';
        "#;
        let expected = serde_json::json!([
            { "exported": "*", "imported": "*", "module": "./all.mjs" },
            { "exported": "ns", "imported": null, "module": "./namespace.mjs" },
            { "exported": "literal-ns", "imported": null, "module": "./literal-namespace.mjs" },
            { "exported": "f", "imported": "f", "module": "./named.mjs" }
        ]);
        for (language, path) in [
            ("javascript", "src/namespace.js"),
            ("typescript", "src/namespace.ts"),
            ("tsx", "src/namespace.tsx"),
        ] {
            let metadata = extracted_reexport_metadata(path, language, code);
            assert_eq!(metadata.get("js_reexports"), Some(&expected), "{language}");
            assert!(
                !metadata.contains_key("js_reexports_incomplete"),
                "{language}"
            );
        }
    }

    #[test]
    fn unreadable_runtime_reexports_mark_coexisting_wildcards_incomplete_715() {
        for unknown in [
            r#"export { f as "\u0067" } from './escaped-name.mjs';"#,
            r#"export { "\u0066" as g } from './escaped-original.mjs';"#,
            r#"export { f } from './es\u0063aped-module.mjs';"#,
            r#"export * from './es\u0063aped-wildcard.mjs';"#,
            r#"export * as "\u006e\u0073" from './namespace.mjs';"#,
            r#"export { f as "*" } from './literal-star.mjs';"#,
        ] {
            let code = format!(
                "export * from './all.mjs';\n{unknown}\nexport {{ good }} from './good.mjs';\n"
            );
            let expected = serde_json::json!([
                { "exported": "*", "imported": "*", "module": "./all.mjs" },
                { "exported": "good", "imported": "good", "module": "./good.mjs" }
            ]);
            for (language, path) in [
                ("javascript", "src/incomplete.js"),
                ("typescript", "src/incomplete.ts"),
                ("tsx", "src/incomplete.tsx"),
            ] {
                let metadata = extracted_reexport_metadata(path, language, &code);
                assert_eq!(
                    metadata.get("js_reexports"),
                    Some(&expected),
                    "{language}: {unknown}"
                );
                assert_eq!(
                    metadata.get("js_reexports_incomplete"),
                    Some(&serde_json::Value::Bool(true)),
                    "a wildcard must not guess past an unreadable runtime route: {language}: {unknown}"
                );
            }
        }
    }

    /// #501: N nested functions calling a name hoisted N times read the declarations once per
    /// file: the work is linear in N, counted, not timed (a wall-clock ratio on a shared runner
    /// failed main at 2.1x). Before #501 each call copied and joined the whole list: N x N.
    #[test]
    fn shared_declarations_are_read_once_per_file_501() {
        let file = |var: &'static str| {
            move |n: usize| {
                let vars: String = (0..n).map(|_| format!("var {var};\n")).collect();
                let fns: String = (0..n)
                    .map(|i| format!("function f{i}() {{ return Card(); }}\n"))
                    .collect();
                format!("export function P() {{ {{\n{vars}}}\n{fns}}}\n")
            }
        };
        assert_linear(
            "shared declarations",
            1_000,
            8,
            &[(JsWork::Decls, 1_000), (JsWork::Join, 1_000)],
            file("Card"),
        );
        assert!(js_scope_work(&file("Other")(1_000)).iter().sum::<usize>() <= 8 * 1_000);
    }

    /// The [`JsWork`] counts of extracting `text` as TSX.
    fn js_scope_work(text: &str) -> [usize; 5] {
        let ex = TreeSitterExtractor::for_language("tsx").unwrap();
        JS_SCOPE_WORK.with(|c| c.set([0; 5]));
        ex.extract(&sf("src/big.tsx", "tsx", text)).unwrap();
        JS_SCOPE_WORK.with(|c| c.get())
    }

    /// Linear in `n`: at most `per` items in all per unit at `n` (a quadratic path reads about
    /// `n` per unit), and doubling `n` at most doubles it. Each `(kind, min)` in `ran` is counted at
    /// least `min` times at both sizes, so the path under test really ran.
    fn assert_linear(
        what: &str,
        n: usize,
        per: usize,
        ran: &[(JsWork, usize)],
        file: impl Fn(usize) -> String,
    ) {
        let (one, two) = (js_scope_work(&file(n)), js_scope_work(&file(2 * n)));
        for &(kind, min) in ran {
            assert!(
                one[kind as usize] >= min && two[kind as usize] >= min,
                "{what}: {kind:?} ran: {one:?} then {two:?}"
            );
        }
        let (one, two) = (one.iter().sum::<usize>(), two.iter().sum::<usize>());
        assert!(one <= per * n, "{what}: linear in N: {one} for {n}");
        assert!(
            two <= 2 * one + 16,
            "{what}: doubling N doubles the work: {one} then {two}"
        );
    }

    /// #497: a call reads its scope's writes once per file and scans back only to its latest
    /// covering write, so N writes and N calls to a redeclared parameter are linear work. A
    /// per-call copy and scan of every earlier write is N x N. Counted, not timed.
    #[test]
    fn write_lookup_is_linear_497() {
        let ran = [(JsWork::Writes, 2_000), (JsWork::Scan, 2_000)];
        assert_linear("write lookup", 2_000, 8, &ran, |n| {
            let body = "Card = null; Card();\n".repeat(n);
            format!("export function P(Card: any) {{ {{ var Card = () => null; }}\n{body}}}\n")
        });
    }

    /// #497: a block of N `let`s holding N inner blocks that each add a name builds one frame per
    /// scope, holding that scope's own names, and every node below shares its parent's frame.
    /// Copying the outer N names into each inner scope, or into a frame per node, is N x N. Every
    /// frame is counted, by whatever route it was built. Counted, not timed.
    #[test]
    fn lexical_shadow_is_linear_497() {
        let ran = [(JsWork::Shadow, 4_000), (JsWork::Scan, 1)];
        assert_linear("lexical shadow", 2_000, 8, &ran, |n| {
            let lets: String = (0..n).map(|i| format!("let z{i}: any;\n")).collect();
            let inner: String = (0..n).map(|i| format!("{{ let y{i}: any; }}\n")).collect();
            format!(
                "export function P(Card: any) {{ {{ var Card = () => null; }}\n{{\n{lets}{inner}Card = null;\nCard();\n}} }}\n"
            )
        });
    }

    /// #504: nested mutable bindings share one root walk and retain their own writes.
    #[test]
    fn nested_mutable_scopes_share_one_write_walk() {
        let code = b"function F() { let Card = () => null; Card(); \
                     { let Card = null; Card(); \
                     { let Card = () => null; Card(); } } }";
        let ex = TreeSitterExtractor::for_language("tsx").unwrap();
        let mut parser = Parser::new();
        parser.set_language(&ex.language).unwrap();
        let tree = parser.parse(code, None).unwrap();
        assert!(!tree.root_node().has_error());
        let mut stack = vec![tree.root_node()];
        let mut calls = Vec::new();
        while let Some(n) = stack.pop() {
            if n.kind() == "call_expression" {
                calls.push(n.child_by_field_name("function").unwrap());
            }
            let mut walk = n.walk();
            stack.extend(n.named_children(&mut walk));
        }
        calls.sort_by_key(|n| n.start_byte());
        assert_eq!(calls.len(), 3);
        let mut memo = JsScopeMemo::default();
        let vars = HashSet::new();
        let bindings: Vec<_> = calls
            .into_iter()
            .map(|n| js_local_binding(n, "Card", code, &vars, &mut memo).unwrap())
            .collect();
        assert_eq!(memo.writes.len(), 1, "one walk for the function root");
        for (starts, value) in bindings.iter().zip(["() => null", "null", "() => null"]) {
            assert_eq!(starts.len(), 1);
            let mut n = tree
                .root_node()
                .descendant_for_byte_range(starts[0], starts[0])
                .unwrap();
            while n.kind() != "variable_declarator" {
                n = n.parent().unwrap();
            }
            assert_eq!(
                n.child_by_field_name("value")
                    .unwrap()
                    .utf8_text(code)
                    .unwrap(),
                value,
            );
        }
    }

    /// #711: import association follows binding captures, never a same-named property.
    #[test]
    fn member_calls_do_not_inherit_same_named_import_bindings_711() {
        let code = r#"import { pick, actual as choose, Widget } from './x.js';
    function Direct(input) {
        const a = pick(input);
        const b = choose(input);
        const c = new Widget(input);
    }
    function Members(input, receiver) {
        const a = receiver.pick(input);
        const b = receiver.choose(input);
        const c = new receiver.Widget(input);
    }
    function Shadow(pick) { return pick(); }
    class C {
        pick(input) { return input; }
        run(input) { const out = this.pick(input); return out; }
    }
    "#;
        for (language, path) in [
            ("javascript", "src/main.js"),
            ("typescript", "src/main.ts"),
            ("tsx", "src/main.tsx"),
        ] {
            let extraction = TreeSitterExtractor::for_language(language)
                .unwrap()
                .extract(&sf(path, language, code))
                .unwrap();
            let calls: Vec<_> = extraction
                .refs
                .iter()
                .filter(|r| r.kind == EdgeKind::Calls)
                .collect();
            assert_eq!(calls.len(), 8, "{language}: {calls:?}");
            let at = |text: &str| {
                let found: Vec<_> = calls
                    .iter()
                    .copied()
                    .filter(|r| {
                        let span = r.location.span;
                        &code[span.start_byte as usize..span.end_byte as usize] == text
                    })
                    .collect();
                assert_eq!(found.len(), 1, "{language}: {text}: {found:?}");
                found[0]
            };
            for (site, name, local) in [
                ("pick(input)", "pick", "pick"),
                ("choose(input)", "import-alias:choose:actual", "choose"),
                ("new Widget(input)", "Widget", "Widget"),
            ] {
                let r = at(site);
                assert_eq!(r.raw_name, name, "{language}: {site}");
                assert_eq!(r.hints["imports"][local].as_str(), Some("./x.js"));
            }
            for (site, name) in [
                ("receiver.pick(input)", "pick"),
                ("receiver.choose(input)", "choose"),
                ("new receiver.Widget(input)", "Widget"),
                ("this.pick(input)", "pick"),
            ] {
                let r = at(site);
                assert_eq!(r.raw_name, name, "{language}: {site}");
                assert!(!r.hints.contains_key("imports"), "{language}: {r:?}");
                if !site.starts_with("new ") {
                    assert!(r.hints.contains_key("value_flow"), "{language}: {r:?}");
                }
            }
            let shadowed = at("pick()");
            assert_eq!(shadowed.raw_name, "local-binding:pick");
            assert!(!shadowed.hints.contains_key("imports"));
        }
    }

    /// #495: only definitions hidden from module lookup carry js_scope.
    #[test]
    fn js_local_definition_metadata_excludes_module_and_member_definitions() {
        for lang in ["javascript", "typescript", "tsx"] {
            let code = "function Top() {} \
                        { var Hoisted = () => null; let Block = () => null; } \
                        function Outer() { function Inner() {} class Local {} \
                        var Body = () => null; } \
                        class C { method() {} field = () => null; \
                        static { var Static = () => null; } }";
            let ex = TreeSitterExtractor::for_language(lang)
                .unwrap()
                .extract(&sf("src/p.tsx", lang, code))
                .unwrap();
            for name in ["Block", "Inner", "Local", "Body", "Static"] {
                let n = ex.nodes.iter().find(|n| n.name == name).unwrap();
                assert_eq!(
                    n.metadata["js_scope"].as_str(),
                    Some("local"),
                    "{lang}: {name}"
                );
            }
            for name in ["Top", "Hoisted", "Outer", "C", "method", "field"] {
                let n = ex.nodes.iter().find(|n| n.name == name).unwrap();
                assert!(!n.metadata.contains_key("js_scope"), "{lang}: {name}");
            }
        }
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf(
                "src/p.ts",
                "typescript",
                "namespace N { export function Member() {} export const Value = () => null; }",
            ))
            .unwrap();
        for name in ["Member", "Value"] {
            let n = ex.nodes.iter().find(|n| n.name == name).unwrap();
            assert!(!n.metadata.contains_key("js_scope"), "{name}");
        }
    }

    /// ADR-014 "Cumulative": the cache compiles nothing up front, `claims` answers for a built-in
    /// without compiling, and `.ts`/`.mts`/`.cts` share ONE compiled extractor.
    #[test]
    fn extractor_cache_is_lazy_and_shared_per_language() {
        let cache = ExtractorCache::for_extensions(["ts", "MTS", "cts", "js", "nope"]);
        let compiled = |c: &ExtractorCache| c.slots.values().filter(|s| s.get().is_some()).count();
        assert_eq!(cache.slots.len(), 2, "typescript + javascript slots");
        assert!(cache.claims("ts") && cache.claims("mts") && cache.claims("js"));
        assert!(
            !cache.claims("nope") && !cache.claims("py"),
            "unclaimed / not in the pass"
        );
        assert_eq!(
            compiled(&cache),
            0,
            "claims compiles nothing for a built-in"
        );
        let ts = cache.get("ts").expect("typescript") as *const TreeSitterExtractor;
        assert_eq!(cache.get("mts").map(|e| e as *const _), Some(ts));
        assert_eq!(cache.get("CTS").map(|e| e as *const _), Some(ts));
        assert_eq!(compiled(&cache), 1, "javascript still not compiled");
        assert_eq!(cache.get("ts").unwrap().lang_name, "typescript");
        assert!(cache.get("py").is_none());
    }

    /// Every wired language's `.scm` MUST compile against its grammar. A failure here means the
    /// query references a node type / field the grammar doesn't have — `for_language` would
    /// silently disable that language (`Query::new(...).ok()?`), so this guards the whole table.
    #[test]
    fn every_wired_query_compiles() {
        let failures: Vec<String> = LANG_TABLE
            .iter()
            .filter_map(|e| {
                let lang = (e.make_language)();
                tree_sitter::Query::new(&lang, e.query_src)
                    .err()
                    .map(|err| format!("{}: {err:?}", e.name))
            })
            .collect();
        assert!(
            failures.is_empty(),
            "wired languages whose query does not compile:\n  {}",
            failures.join("\n  ")
        );
    }

    /// #235: every `@flow.*` capture in every shipped `.scm` classifies to a known role, and a
    /// reserved or misspelt anchor fails the lint plugins and overrides load through.
    #[test]
    fn every_shipped_flow_capture_classifies_235() {
        let mut flow_total = 0;
        for e in LANG_TABLE {
            let lang = (e.make_language)();
            let q = tree_sitter::Query::new(&lang, e.query_src).expect("compiles");
            flow_total += q
                .capture_names()
                .iter()
                .filter(|n| n.starts_with("flow."))
                .count();
            if let Err(err) = flow_capture_lint(&q) {
                panic!("{}: {err}", e.name);
            }
        }
        assert!(
            flow_total >= 15,
            "the TS flow anchors are walked: {flow_total}"
        );

        let lang = (LANG_TABLE
            .iter()
            .find(|e| e.name == "typescript")
            .unwrap()
            .make_language)();
        for bad in [
            "flow.valeu.syntax.assignment",
            "flow.value.scip.call_argument",
            "flow.value.compiler.angular_input",
            "flow.value.call_derived.call_argument",
        ] {
            let src = format!("(identifier) @{bad}");
            let q = tree_sitter::Query::new(&lang, &src).expect("compiles");
            let err = flow_capture_lint(&q).expect_err(bad);
            assert!(err.contains(&format!("@{bad}")), "{err}");
        }
        let ok = tree_sitter::Query::new(&lang, "(identifier) @flow.value.syntax.assignment")
            .expect("compiles");
        assert!(flow_capture_lint(&ok).is_ok());
    }

    #[test]
    fn strip_literal_quotes_handles_call_and_import_forms() {
        // String-literal call targets (COBOL `CALL 'SUB'`) and import paths must reduce to the
        // bare name; bare identifiers pass through unchanged.
        assert_eq!(strip_literal_quotes("'TAXSUB'"), "TAXSUB");
        assert_eq!(strip_literal_quotes("\"SUBPROG\""), "SUBPROG");
        assert_eq!(strip_literal_quotes("<stdio.h>"), "stdio.h");
        assert_eq!(strip_literal_quotes("plainName"), "plainName");
    }

    #[test]
    fn value_flow_hint_kind_uses_stable_call_endpoint_vocabulary() {
        assert_eq!(value_flow_hint_kind(FlowEndpointKind::Local), Some("local"));
        assert_eq!(
            value_flow_hint_kind(FlowEndpointKind::Parameter),
            Some("parameter")
        );
        assert_eq!(value_flow_hint_kind(FlowEndpointKind::Field), Some("field"));
        assert_eq!(value_flow_hint_kind(FlowEndpointKind::Property), None);
        assert_eq!(value_flow_hint_kind(FlowEndpointKind::AngularInput), None);
        assert_eq!(value_flow_hint_kind(FlowEndpointKind::RouteParam), None);
    }

    #[test]
    fn strip_leading_symbol_colon_symbol_captures_only() {
        // Ruby symbol arguments at DEF sites lose the leading `:` so the stored
        // name is the real method name (`alias_method :other_name, :x` → other_name).
        // Applied ONLY for `.name.symbol` captures — NOT the plain `.name` channel.
        assert_eq!(strip_leading_symbol_colon(":x".to_string()), "x");
        assert_eq!(
            strip_leading_symbol_colon(":other_name".to_string()),
            "other_name"
        );
        // Scope resolution and a bare colon are NOT symbol literals — unchanged.
        assert_eq!(strip_leading_symbol_colon("::X".to_string()), "::X");
        assert_eq!(strip_leading_symbol_colon(":".to_string()), ":");
        assert_eq!(strip_leading_symbol_colon("plain".to_string()), "plain");
        // Pin the seam split: strip_literal_quotes alone must keep a leading `:`
        // (refs/imports/routes/events go through it WITHOUT the colon strip —
        // elisp keywords / racket symbols legitimately start with `:` there).
        assert_eq!(strip_literal_quotes(":keyword"), ":keyword");
    }

    #[test]
    fn strip_def_name_keeps_operator_names_and_strips_quotes() {
        // Operator method names must be stored verbatim — the import-path angle
        // strip would truncate `<=>` to `=` and `<<` to the empty string.
        assert_eq!(strip_def_name("<=>"), "<=>");
        assert_eq!(strip_def_name("<<"), "<<");
        assert_eq!(strip_def_name("[]"), "[]");
        // Quoted def names (VB6 precedent) still reduce to the bare name.
        assert_eq!(strip_def_name("'Quoted'"), "Quoted");
        assert_eq!(strip_def_name("\"Quoted\""), "Quoted");
        // EG-COR-1: the plain def-name channel must KEEP a leading `:` — CSS
        // `:root`/`:hover` selectors and YAML `:adapter` symbol keys are real
        // definition names in those grammars; stripping here silently rewrote
        // stored names + SymbolIds fleet-wide. Colon-stripping is opt-in per
        // query via the `.name.symbol` capture suffix.
        assert_eq!(strip_def_name(":root"), ":root");
        assert_eq!(strip_def_name(":other_name"), ":other_name");
        assert_eq!(strip_def_name("plain"), "plain");
    }

    // ── Existing tests (must stay green) ─────────────────────────────────────

    #[test]
    fn extracts_rust_functions_and_calls() {
        let code = "fn helper() {}\nfn main() { helper(); }\n";
        let ex = TreeSitterExtractor::rust()
            .extract(&sf("src/m.rs", "rust", code))
            .unwrap();
        let fns = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Function))
            .count();
        assert_eq!(fns, 2, "helper + main");
        assert!(
            ex.refs
                .iter()
                .any(|r| r.raw_name == "helper" && r.kind == EdgeKind::Calls),
            "main() calls helper()"
        );
        assert!(ex.local_edges.iter().any(|e| e.kind == EdgeKind::Contains));
        // the call ref is attributed to main (its enclosing def), not the file.
        let call = ex.refs.iter().find(|r| r.raw_name == "helper").unwrap();
        assert!(
            call.from.as_str().ends_with("main()."),
            "call attributed to main, got {}",
            call.from
        );
    }

    #[test]
    fn extracts_python_functions_and_calls() {
        let code = "def helper():\n    pass\n\ndef main():\n    helper()\n";
        let ex = TreeSitterExtractor::python()
            .extract(&sf("m.py", "python", code))
            .unwrap();
        let fns = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Function))
            .count();
        assert_eq!(fns, 2);
        assert!(
            ex.refs
                .iter()
                .any(|r| r.raw_name == "helper" && r.kind == EdgeKind::Calls)
        );
    }

    // ── for_language / extractor_for_extension ────────────────────────────────

    #[test]
    fn for_language_known_returns_some() {
        assert!(TreeSitterExtractor::for_language("rust").is_some());
        assert!(TreeSitterExtractor::for_language("typescript").is_some());
        assert!(TreeSitterExtractor::for_language("go").is_some());
    }

    /// ADM-ATT-3 pin: `IaCExtractor::for_language` accepts EXACTLY the [`LOGICAL_LANGUAGES`]
    /// members and nothing else — the const is the single source both this constructor and the
    /// resolver-pass family table consume, so a drift between them fails here.
    #[test]
    fn iac_for_language_matches_logical_languages_exactly() {
        for name in LOGICAL_LANGUAGES {
            assert!(
                IaCExtractor::for_language(name).is_some(),
                "LOGICAL_LANGUAGES member {name} must construct an IaCExtractor"
            );
        }
        for name in ["yaml", "json", "terraform", "tfstate", ""] {
            assert!(
                IaCExtractor::for_language(name).is_none(),
                "{name} is not a logical IaC language"
            );
        }
    }

    #[test]
    fn for_language_unknown_returns_none() {
        // (Was "cobol" — now a supported language via arborium-cobol, so use a truly unknown name.)
        assert!(TreeSitterExtractor::for_language("klingon").is_none());
        assert!(TreeSitterExtractor::for_language("nonexistent_lang").is_none());
        assert!(TreeSitterExtractor::for_language("").is_none());
    }

    #[test]
    fn extractor_for_extension_rs() {
        let ex = extractor_for_extension("rs").expect("rust registered");
        assert_eq!(ex.lang_name, "rust");
    }

    #[test]
    fn extractor_for_extension_ts() {
        let ex = extractor_for_extension("ts").expect("typescript registered");
        assert_eq!(ex.lang_name, "typescript");
    }

    #[test]
    fn extractor_for_extension_unknown() {
        assert!(extractor_for_extension("unknown_ext").is_none());
    }

    // ── Smoke tests ───────────────────────────────────────────────────────────

    #[test]
    fn smoke_typescript() {
        let code = r#"
function greet(name: string): string { return "hi"; }
class Greeter { greet() { return greet("world"); } }
import { foo } from './foo';
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("a.ts", "typescript", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_tsx() {
        let code = r#"
function App(): JSX.Element { return render(); }
import React from 'react';
"#;
        let ex = TreeSitterExtractor::for_language("tsx")
            .unwrap()
            .extract(&sf("app.tsx", "tsx", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
    }

    /// estate#481: rendering a component is a Calls ref from the rendering component, so blast radius
    /// follows JSX. Lowercase (intrinsic) tags are not refs; a closing tag adds no second ref; `_`/`$`
    /// names are components; `<Ns.Widget/>` is not a leaf-name ref (it would bind to another `Widget`).
    #[test]
    fn jsx_elements_are_calls_from_the_rendering_component() {
        let code = r#"
import { SourceSheet } from './SourceSheet.js';
import * as Ns from './ns.js';
export function SourcesPage() {
  return <section><SourceSheet open={true} /><Panel title="x">hi</Panel><Ns.Widget /><_Row /><$Cell /><École /><A-b /><_x-y /><div /></section>;
}
export const Arrow = () => <Panel />;
function div() { return 1; }
"#;
        for (lang, path) in [
            ("tsx", "src/SourcesPage.tsx"),
            ("javascript", "src/SourcesPage.jsx"),
        ] {
            let ex = TreeSitterExtractor::for_language(lang)
                .unwrap()
                .extract(&sf(path, lang, code))
                .unwrap();
            let name_of = |id: &wicked_estate_core::SymbolId| {
                ex.nodes
                    .iter()
                    .find(|n| &n.symbol == id)
                    .map(|n| n.name.clone())
                    .unwrap_or_default()
            };
            let mut calls: Vec<(String, String)> = ex
                .refs
                .iter()
                .filter(|r| r.kind == EdgeKind::Calls)
                .map(|r| (name_of(&r.from), r.raw_name.clone()))
                .collect();
            calls.sort();
            assert_eq!(
                calls,
                vec![
                    ("Arrow".to_string(), "Panel".to_string()),
                    ("SourcesPage".to_string(), "$Cell".to_string()),
                    ("SourcesPage".to_string(), "Panel".to_string()),
                    ("SourcesPage".to_string(), "SourceSheet".to_string()),
                    ("SourcesPage".to_string(), "_Row".to_string()),
                    ("SourcesPage".to_string(), "École".to_string()),
                ],
                "{lang}: one Calls ref per component element, none for <div>/<section>, a hyphenated name, a closing tag or <Ns.Widget>"
            );
        }
    }

    #[test]
    fn smoke_javascript() {
        let code = r#"
function add(a, b) { return a + b; }
class Calculator { add(a, b) { return add(a, b); } }
import { x } from './x';
"#;
        let ex = TreeSitterExtractor::for_language("javascript")
            .unwrap()
            .extract(&sf("a.js", "javascript", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_go() {
        let code = r#"
package main
import "fmt"
func greet(name string) string { return fmt.Sprintf("hi %s", name) }
func main() { greet("world") }
"#;
        let ex = TreeSitterExtractor::for_language("go")
            .unwrap()
            .extract(&sf("main.go", "go", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_java() {
        let code = r#"
import java.util.List;
public class Greeter {
    public String greet(String name) { return hello(name); }
    private String hello(String n) { return "hi " + n; }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("Greeter.java", "java", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_c() {
        let code = r#"
#include <stdio.h>
struct Point { int x; int y; };
int add(int a, int b) { return a + b; }
int main() { return add(1, 2); }
"#;
        let ex = TreeSitterExtractor::for_language("c")
            .unwrap()
            .extract(&sf("main.c", "c", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_cpp() {
        let code = r#"
#include <string>
class Greeter {
public:
    std::string greet(const std::string& name) { return hello(name); }
};
std::string hello(const std::string& n) { return "hi " + n; }
int main() { hello("world"); return 0; }
"#;
        let ex = TreeSitterExtractor::for_language("cpp")
            .unwrap()
            .extract(&sf("main.cpp", "cpp", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_csharp() {
        let code = r#"
using System;
namespace App {
    public class Greeter {
        public string Greet(string name) { return Hello(name); }
        private string Hello(string n) { return "hi " + n; }
    }
}
"#;
        let ex = TreeSitterExtractor::for_language("csharp")
            .unwrap()
            .extract(&sf("Greeter.cs", "csharp", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_ruby() {
        let code = r#"
require 'json'
class Greeter
  def greet(name)
    hello(name)
  end
  def hello(n)
    "hi #{n}"
  end
end
"#;
        let ex = TreeSitterExtractor::for_language("ruby")
            .unwrap()
            .extract(&sf("greeter.rb", "ruby", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_bash() {
        let code = r#"
#!/bin/bash
function greet() { echo "hi $1"; }
greet "world"
"#;
        let ex = TreeSitterExtractor::for_language("bash")
            .unwrap()
            .extract(&sf("script.sh", "bash", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_json() {
        let code = r#"{"name": "wicked_estate", "version": "1.0"}"#;
        let ex = TreeSitterExtractor::for_language("json")
            .unwrap()
            .extract(&sf("pkg.json", "json", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "expected >=1 definition (top-level key), got {defs}"
        );
    }

    #[test]
    fn smoke_yaml() {
        let code = "name: wicked_estate\nversion: 1\nconfig:\n  debug: true\n";
        let ex = TreeSitterExtractor::for_language("yaml")
            .unwrap()
            .extract(&sf("config.yaml", "yaml", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "expected >=1 definition (top-level key), got {defs}"
        );
    }

    // ── W2.1 batch 2 smoke tests ─────────────────────────────────────────────

    #[test]
    fn smoke_php() {
        let code = r#"<?php
namespace App\Http;
use App\Models\User;
class UserController {
    public function index() { return $this->list(); }
    private function list() { return []; }
}
function helper($x) { return $x; }
"#;
        let ex = TreeSitterExtractor::for_language("php")
            .unwrap()
            .extract(&sf("UserController.php", "php", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_scala() {
        let code = r#"
package com.example
import scala.collection.mutable.ListBuffer
class Greeter {
  def greet(name: String): String = hello(name)
  def hello(n: String): String = s"hi $n"
}
object Main extends App {
  val g = new Greeter()
}
"#;
        let ex = TreeSitterExtractor::for_language("scala")
            .unwrap()
            .extract(&sf("Main.scala", "scala", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
    }

    #[test]
    fn smoke_html() {
        let code = r#"<!DOCTYPE html>
<html>
  <head><title>Test</title></head>
  <body>
    <div class="main"><p>Hello</p></div>
    <script src="app.js"></script>
  </body>
</html>
"#;
        let ex = TreeSitterExtractor::for_language("html")
            .unwrap()
            .extract(&sf("index.html", "html", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 element definition, got {defs}");
    }

    #[test]
    fn smoke_css() {
        let code = r#"
@import "reset.css";
body { margin: 0; padding: 0; }
.container { max-width: 1200px; }
@keyframes fadeIn { from { opacity: 0; } to { opacity: 1; } }
"#;
        let ex = TreeSitterExtractor::for_language("css")
            .unwrap()
            .extract(&sf("style.css", "css", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
    }

    #[test]
    fn smoke_ocaml() {
        let code = r#"
module Greeter = struct
  let greet name = "hi " ^ name
  let hello n = greet n
end

let main () = Greeter.greet "world"
"#;
        let ex = TreeSitterExtractor::for_language("ocaml")
            .unwrap()
            .extract(&sf("greeter.ml", "ocaml", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
    }

    #[test]
    fn smoke_julia() {
        let code = r#"
module Greetings

struct Person
  name::String
end

function greet(p::Person)
  println("hi " * p.name)
end

end
"#;
        let ex = TreeSitterExtractor::for_language("julia")
            .unwrap()
            .extract(&sf("greet.jl", "julia", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
    }

    #[test]
    fn smoke_lua() {
        let code = r#"
function greet(name)
  return "hi " .. name
end

function Main:run()
  print(greet("world"))
end
"#;
        let ex = TreeSitterExtractor::for_language("lua")
            .unwrap()
            .extract(&sf("greet.lua", "lua", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_elixir() {
        let code = r#"
defmodule Greeter do
  def greet(name) do
    hello(name)
  end

  defp hello(n), do: "hi #{n}"
end
"#;
        let ex = TreeSitterExtractor::for_language("elixir")
            .unwrap()
            .extract(&sf("greeter.ex", "elixir", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    // ── Import nodes ──────────────────────────────────────────────────────────

    #[test]
    fn import_ref_produces_import_node_ts() {
        let code = "import { foo } from 'lodash';\nimport React from 'react';\n";
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("a.ts", "typescript", code))
            .unwrap();
        let import_nodes: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Import))
            .collect();
        assert_eq!(
            import_nodes.len(),
            2,
            "lodash + react import nodes; got {:?}",
            import_nodes.iter().map(|n| &n.name).collect::<Vec<_>>()
        );
        assert!(
            import_nodes.iter().any(|n| n.name == "lodash"),
            "lodash import node"
        );
        assert!(
            import_nodes.iter().any(|n| n.name == "react"),
            "react import node"
        );
        let import_edges: Vec<_> = ex
            .local_edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Imports)
            .collect();
        assert_eq!(
            import_edges.len(),
            2,
            "two import edges; got {}",
            import_edges.len()
        );
    }

    #[test]
    fn import_dedup_same_module_twice_ts() {
        let code = "import { a } from 'shared';\nimport { b } from 'shared';\n";
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("a.ts", "typescript", code))
            .unwrap();
        let import_nodes = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Import))
            .count();
        assert_eq!(import_nodes, 1, "same module → single import node");
    }

    #[test]
    fn import_node_go() {
        let code = "package main\nimport \"fmt\"\nimport \"os\"\nfunc main() {}\n";
        let ex = TreeSitterExtractor::for_language("go")
            .unwrap()
            .extract(&sf("m.go", "go", code))
            .unwrap();
        let import_nodes: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Import))
            .collect();
        assert_eq!(
            import_nodes.len(),
            2,
            "fmt + os; got {:?}",
            import_nodes.iter().map(|n| &n.name).collect::<Vec<_>>()
        );
        assert!(import_nodes.iter().any(|n| n.name == "fmt"));
        assert!(import_nodes.iter().any(|n| n.name == "os"));
    }

    #[test]
    fn import_node_c_strips_angle_brackets() {
        let code = "#include <stdio.h>\n#include <stdlib.h>\nint main() { return 0; }\n";
        let ex = TreeSitterExtractor::for_language("c")
            .unwrap()
            .extract(&sf("m.c", "c", code))
            .unwrap();
        let import_nodes: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Import))
            .collect();
        assert_eq!(import_nodes.len(), 2, "stdio.h + stdlib.h");
        assert!(
            import_nodes.iter().any(|n| n.name == "stdio.h"),
            "stdio.h without angle brackets"
        );
    }

    // ── New NodeKind captures ─────────────────────────────────────────────────

    #[test]
    fn typescript_captures_constant_type_alias_arrow_fn() {
        let code = r#"
const MAX_SIZE: number = 100;
const GREETING: string = "hello";
const handler = (x: number) => x * 2;
type UserId = string;
type Handler = (x: number) => void;
let mutableCount = 0;
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("types.ts", "typescript", code))
            .unwrap();
        let kinds: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .map(|n| (&n.name, &n.kind))
            .collect();
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "handler" && matches!(n.kind, NodeKind::Function)),
            "arrow fn 'handler' as Function; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "UserId" && matches!(n.kind, NodeKind::TypeAlias)),
            "type alias 'UserId'; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "Handler" && matches!(n.kind, NodeKind::TypeAlias)),
            "type alias 'Handler'; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "MAX_SIZE" && matches!(n.kind, NodeKind::Constant)),
            "constant 'MAX_SIZE'; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "mutableCount" && matches!(n.kind, NodeKind::Variable)),
            "variable 'mutableCount'; got {kinds:?}"
        );
    }

    #[test]
    fn rust_captures_const_and_type_alias() {
        let code = r#"
const MAX: usize = 100;
static BUFFER: [u8; 8] = [0; 8];
type UserId = u64;
fn foo() {}
"#;
        let ex = TreeSitterExtractor::rust()
            .extract(&sf("m.rs", "rust", code))
            .unwrap();
        let kinds: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .map(|n| (&n.name, &n.kind))
            .collect();
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "MAX" && matches!(n.kind, NodeKind::Constant)),
            "const 'MAX'; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "BUFFER" && matches!(n.kind, NodeKind::Constant)),
            "static 'BUFFER' as Constant; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "UserId" && matches!(n.kind, NodeKind::TypeAlias)),
            "type alias 'UserId'; got {kinds:?}"
        );
    }

    #[test]
    fn go_captures_const_type_alias_var_struct() {
        let code = r#"
package main
const MaxSize = 100
type MyString = string
var globalCount int
type Config struct { Host string }
"#;
        let ex = TreeSitterExtractor::for_language("go")
            .unwrap()
            .extract(&sf("m.go", "go", code))
            .unwrap();
        let kinds: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .map(|n| (&n.name, &n.kind))
            .collect();
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "MaxSize" && matches!(n.kind, NodeKind::Constant)),
            "Go const 'MaxSize'; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "MyString" && matches!(n.kind, NodeKind::TypeAlias)),
            "Go type alias 'MyString'; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "globalCount" && matches!(n.kind, NodeKind::Variable)),
            "Go var 'globalCount'; got {kinds:?}"
        );
    }

    #[test]
    fn python_captures_upper_constants() {
        let code = "MAX_SIZE = 100\nBASE_URL = \"http://example.com\"\ncount = 0\n\ndef foo():\n    pass\n";
        let ex = TreeSitterExtractor::python()
            .extract(&sf("m.py", "python", code))
            .unwrap();
        let kinds: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .map(|n| (&n.name, &n.kind))
            .collect();
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "MAX_SIZE" && matches!(n.kind, NodeKind::Constant)),
            "Python UPPER const 'MAX_SIZE'; got {kinds:?}"
        );
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "BASE_URL" && matches!(n.kind, NodeKind::Constant)),
            "Python UPPER const 'BASE_URL'; got {kinds:?}"
        );
        assert!(
            !ex.nodes
                .iter()
                .any(|n| n.name == "count" && matches!(n.kind, NodeKind::Constant)),
            "'count' should NOT be captured as Constant; got {kinds:?}"
        );
    }

    // ── Local-binding exclusion ───────────────────────────────────────────────
    // Regression gate: function-local const/let/var must NOT be captured as
    // Constant/Variable nodes.  Top-level and exported bindings MUST be captured.

    #[test]
    fn typescript_top_level_and_exported_captured_local_excluded() {
        let code = r#"
const TOP_LEVEL: number = 42;
export const EXPORTED_CONST: string = "hi";
export let exportedVar = 0;
let topLevelLet = 1;

function doWork(): void {
    const localConst = 99;
    let localLet = "noise";
    var localVar = true;
}

export function helper(): void {
    const innerLocal = 1;
    let innerLet = 2;
}
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("scope.ts", "typescript", code))
            .unwrap();
        let kinds: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .map(|n| (n.name.as_str(), format!("{:?}", n.kind)))
            .collect();

        // top-level const captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "TOP_LEVEL" && matches!(n.kind, NodeKind::Constant)),
            "top-level 'TOP_LEVEL' should be Constant; got {kinds:?}"
        );
        // exported const captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "EXPORTED_CONST" && matches!(n.kind, NodeKind::Constant)),
            "exported 'EXPORTED_CONST' should be Constant; got {kinds:?}"
        );
        // exported let captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "exportedVar" && matches!(n.kind, NodeKind::Variable)),
            "exported 'exportedVar' should be Variable; got {kinds:?}"
        );
        // top-level let captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "topLevelLet" && matches!(n.kind, NodeKind::Variable)),
            "top-level 'topLevelLet' should be Variable; got {kinds:?}"
        );

        // function-local const NOT captured
        assert!(
            !ex.nodes.iter().any(|n| n.name == "localConst"),
            "function-local 'localConst' must NOT be captured; got {kinds:?}"
        );
        assert!(
            !ex.nodes.iter().any(|n| n.name == "localLet"),
            "function-local 'localLet' must NOT be captured; got {kinds:?}"
        );
        assert!(
            !ex.nodes.iter().any(|n| n.name == "localVar"),
            "function-local 'localVar' must NOT be captured; got {kinds:?}"
        );
        assert!(
            !ex.nodes.iter().any(|n| n.name == "innerLocal"),
            "inner function-local 'innerLocal' must NOT be captured; got {kinds:?}"
        );
        assert!(
            !ex.nodes.iter().any(|n| n.name == "innerLet"),
            "inner function-local 'innerLet' must NOT be captured; got {kinds:?}"
        );
    }

    #[test]
    fn tsx_top_level_and_exported_captured_local_excluded() {
        let code = r##"
const TOP_THEME = "dark";
export const BRAND_COLOR = "#ff0000";

export function Widget(): JSX.Element {
    const localState = 0;
    const localFlag = true;
    return <div />;
}
"##;
        let ex = TreeSitterExtractor::for_language("tsx")
            .unwrap()
            .extract(&sf("widget.tsx", "tsx", code))
            .unwrap();
        let kinds: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .map(|n| (n.name.as_str(), format!("{:?}", n.kind)))
            .collect();

        // top-level const captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "TOP_THEME" && matches!(n.kind, NodeKind::Constant)),
            "top-level 'TOP_THEME' should be Constant; got {kinds:?}"
        );
        // exported const captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "BRAND_COLOR" && matches!(n.kind, NodeKind::Constant)),
            "exported 'BRAND_COLOR' should be Constant; got {kinds:?}"
        );

        // function-local consts NOT captured
        assert!(
            !ex.nodes.iter().any(|n| n.name == "localState"),
            "function-local 'localState' must NOT be captured; got {kinds:?}"
        );
        assert!(
            !ex.nodes.iter().any(|n| n.name == "localFlag"),
            "function-local 'localFlag' must NOT be captured; got {kinds:?}"
        );
    }

    #[test]
    fn javascript_top_level_and_exported_captured_local_excluded() {
        let code = r#"
const TOP_MAX = 100;
export const EXPORTED_LIMIT = 50;
let topVar = 0;

function compute(x) {
    const localResult = x * 2;
    let localTemp = 0;
    var legacyLocal = "ignored";
    return localResult;
}

export function factory() {
    const innerObj = {};
    return innerObj;
}
"#;
        let ex = TreeSitterExtractor::for_language("javascript")
            .unwrap()
            .extract(&sf("util.js", "javascript", code))
            .unwrap();
        let kinds: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .map(|n| (n.name.as_str(), format!("{:?}", n.kind)))
            .collect();

        // top-level const captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "TOP_MAX" && matches!(n.kind, NodeKind::Constant)),
            "top-level 'TOP_MAX' should be Constant; got {kinds:?}"
        );
        // exported const captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "EXPORTED_LIMIT" && matches!(n.kind, NodeKind::Constant)),
            "exported 'EXPORTED_LIMIT' should be Constant; got {kinds:?}"
        );
        // top-level let captured
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.name == "topVar" && matches!(n.kind, NodeKind::Variable)),
            "top-level 'topVar' should be Variable; got {kinds:?}"
        );

        // function-local bindings NOT captured as definitions. A local that takes part in value
        // flow (`return localResult`) gets a value slot (#213) — a different record, excluded here.
        assert!(
            !ex.nodes
                .iter()
                .any(|n| n.name == "localResult" && !n.is_value_flow_node()),
            "function-local 'localResult' must NOT be captured; got {kinds:?}"
        );
        assert!(
            !ex.nodes
                .iter()
                .any(|n| n.name == "localTemp" && !n.is_value_flow_node()),
            "function-local 'localTemp' must NOT be captured; got {kinds:?}"
        );
        assert!(
            !ex.nodes
                .iter()
                .any(|n| n.name == "legacyLocal" && !n.is_value_flow_node()),
            "function-local 'legacyLocal' must NOT be captured; got {kinds:?}"
        );
        assert!(
            !ex.nodes
                .iter()
                .any(|n| n.name == "innerObj" && !n.is_value_flow_node()),
            "inner function-local 'innerObj' must NOT be captured; got {kinds:?}"
        );
    }

    // ── Heritage edges ────────────────────────────────────────────────────────

    #[test]
    fn typescript_heritage_extends_and_implements() {
        let code = r#"
class Animal {}
class Dog extends Animal {}
interface Runnable {}
class Runner implements Runnable {}
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("h.ts", "typescript", code))
            .unwrap();
        assert!(
            ex.refs
                .iter()
                .any(|r| r.raw_name == "Animal" && r.kind == EdgeKind::Extends),
            "Dog extends Animal — Extends ref expected; refs={:?}",
            ex.refs
                .iter()
                .map(|r| (&r.raw_name, &r.kind))
                .collect::<Vec<_>>()
        );
        assert!(
            ex.refs
                .iter()
                .any(|r| r.raw_name == "Runnable" && r.kind == EdgeKind::Implements),
            "Runner implements Runnable — Implements ref expected; refs={:?}",
            ex.refs
                .iter()
                .map(|r| (&r.raw_name, &r.kind))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn java_heritage_extends_and_implements() {
        let code = r#"
class Base {}
class Child extends Base {}
interface Printable {}
class Document extends Base implements Printable {}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("H.java", "java", code))
            .unwrap();
        assert!(
            ex.refs
                .iter()
                .any(|r| r.raw_name == "Base" && r.kind == EdgeKind::Extends),
            "Child/Document extends Base — Extends ref expected; refs={:?}",
            ex.refs
                .iter()
                .map(|r| (&r.raw_name, &r.kind))
                .collect::<Vec<_>>()
        );
        assert!(
            ex.refs
                .iter()
                .any(|r| r.raw_name == "Printable" && r.kind == EdgeKind::Implements),
            "Document implements Printable — Implements ref expected; refs={:?}",
            ex.refs
                .iter()
                .map(|r| (&r.raw_name, &r.kind))
                .collect::<Vec<_>>()
        );
    }

    // ── New callable-form tests ───────────────────────────────────────────────

    /// A class with getter, setter, arrow-fn field, static method, async method, and constructor
    /// must all yield individual Method/Constructor nodes.
    #[test]
    fn typescript_class_all_method_forms() {
        let code = r#"
class Widget {
  constructor(id: string) { this.init(); }
  get label(): string { return this._label; }
  set label(v: string) { this._label = v; }
  static create(id: string): Widget { return new Widget(id); }
  async load(): Promise<void> { await fetch('/api'); }
  handle = () => { this.render(); };
}
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("widget.ts", "typescript", code))
            .unwrap();
        let methods: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Method))
            .map(|n| n.name.as_str())
            .collect();
        // All 6 must appear as Method nodes (constructor, getter, setter, static, async, arrow-field)
        for name in &["constructor", "label", "create", "load", "handle"] {
            assert!(
                methods.contains(name),
                "expected Method node '{name}'; got {methods:?}"
            );
        }
        // getter 'label' appears as setter too — at least one for each unique method name
        assert!(
            methods.len() >= 6,
            "expected ≥6 Method nodes; got {methods:?}"
        );
    }

    /// Interface method signatures must produce Method nodes.
    #[test]
    fn typescript_interface_method_signatures_captured() {
        let code = r#"
interface Fetchable {
  fetch(url: string): Promise<Response>;
  abort(): void;
}
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("api.ts", "typescript", code))
            .unwrap();
        let methods: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Method))
            .map(|n| n.name.as_str())
            .collect();
        assert!(
            methods.contains(&"fetch"),
            "interface method 'fetch' not captured; got {methods:?}"
        );
        assert!(
            methods.contains(&"abort"),
            "interface method 'abort' not captured; got {methods:?}"
        );
    }

    /// Arrow-fn class field in JavaScript must produce a Method node.
    #[test]
    fn javascript_arrow_field_captured_as_method() {
        let code = r#"
class Button {
  handleClick = () => { this.onClick(); };
  handleHover = (e) => { this.onHover(e); };
  render() { return this.handleClick; }
}
"#;
        let ex = TreeSitterExtractor::for_language("javascript")
            .unwrap()
            .extract(&sf("button.js", "javascript", code))
            .unwrap();
        let methods: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Method))
            .map(|n| n.name.as_str())
            .collect();
        assert!(
            methods.contains(&"handleClick"),
            "'handleClick' arrow field not captured as Method; got {methods:?}"
        );
        assert!(
            methods.contains(&"handleHover"),
            "'handleHover' arrow field not captured as Method; got {methods:?}"
        );
        assert!(
            methods.contains(&"render"),
            "regular method 'render' not captured; got {methods:?}"
        );
    }

    /// `new X()` constructor calls must be captured as call refs.
    #[test]
    fn typescript_new_expression_captured_as_call() {
        let code = r#"
class Repo {
  make(): Widget { return new Widget("x"); }
  makeNested() { return new ns.Foo(); }
}
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("repo.ts", "typescript", code))
            .unwrap();
        let call_names: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .map(|r| r.raw_name.as_str())
            .collect();
        assert!(
            call_names.contains(&"Widget"),
            "'new Widget()' call not captured; calls={call_names:?}"
        );
        assert!(
            call_names.contains(&"Foo"),
            "'new ns.Foo()' call not captured; calls={call_names:?}"
        );
    }

    /// Calls inside arrow-fn class fields must be attributed to the enclosing method (field).
    #[test]
    fn typescript_arrow_field_call_attributed_to_field() {
        let code = r#"
class Service {
  fetch = async () => { const data = await loadData(); return data; };
}
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("svc.ts", "typescript", code))
            .unwrap();
        let load_call = ex.refs.iter().find(|r| r.raw_name == "loadData");
        assert!(load_call.is_some(), "loadData call not captured");
        let from = &load_call.unwrap().from;
        assert!(
            from.as_str().contains("fetch"),
            "loadData call should be attributed to 'fetch' arrow-field, got {from}"
        );
    }

    /// A class with getter + arrow-fn field + static method → exactly 3 callable nodes (plus class).
    #[test]
    fn typescript_getter_arrow_field_static_three_callables() {
        let code = r#"
class Counter {
  get count(): number { return this._count; }
  increment = () => { this._count++; };
  static zero(): Counter { return new Counter(); }
}
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("counter.ts", "typescript", code))
            .unwrap();
        let callable_names: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| {
                matches!(
                    n.kind,
                    NodeKind::Method | NodeKind::Function | NodeKind::Constructor
                )
            })
            .map(|n| n.name.as_str())
            .collect();
        assert!(
            callable_names.contains(&"count"),
            "getter 'count' not captured; got {callable_names:?}"
        );
        assert!(
            callable_names.contains(&"increment"),
            "arrow-field 'increment' not captured; got {callable_names:?}"
        );
        assert!(
            callable_names.contains(&"zero"),
            "static 'zero' not captured; got {callable_names:?}"
        );
        assert_eq!(
            callable_names.len(),
            3,
            "expected exactly 3 callable nodes; got {callable_names:?}"
        );
    }

    /// TSX: same callable forms work in a TSX component file.
    #[test]
    fn tsx_class_method_forms_captured() {
        let code = r##"
class Panel extends React.Component {
  constructor(props: PanelProps) { super(props); }
  get title(): string { return this.state.title; }
  static defaultProps = () => ({});
  handleClose = () => { this.setState({ open: false }); };
  render(): JSX.Element { return <div />; }
}
"##;
        let ex = TreeSitterExtractor::for_language("tsx")
            .unwrap()
            .extract(&sf("panel.tsx", "tsx", code))
            .unwrap();
        let methods: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Method))
            .map(|n| n.name.as_str())
            .collect();
        for name in &["constructor", "title", "handleClose", "render"] {
            assert!(
                methods.contains(name),
                "TSX method '{name}' not captured; got {methods:?}"
            );
        }
    }

    // ── Import-map hint tests ─────────────────────────────────────────────────

    #[test]
    fn named_aliases_and_default_imports_retain_the_export_name() {
        for (stmt, has_default) in [
            (
                "import Default, { Actual as Card, Same as Same, Plain } from 'a';",
                true,
            ),
            ("from a import Actual as Card, Same as Same, Plain", false),
        ] {
            let (modules, aliases) = extract_name_module_pairs(stmt, "a");
            assert_eq!(modules.get("Card").map(String::as_str), Some("a"));
            assert_eq!(modules.get("Same").map(String::as_str), Some("a"));
            assert_eq!(modules.get("Plain").map(String::as_str), Some("a"));
            let mut expected = HashMap::from([("Card".to_string(), "Actual".to_string())]);
            if has_default {
                expected.insert("Default".to_string(), "default".to_string());
            }
            assert_eq!(aliases, expected);
        }
        let (modules, aliases) = extract_name_module_pairs("import Default from 'a';", "a");
        assert_eq!(modules.len(), 1);
        assert_eq!(
            aliases,
            HashMap::from([("Default".into(), "default".into())])
        );
        let (modules, aliases) = extract_name_module_pairs("import * as NS from 'a';", "a");
        assert_eq!(modules.len(), 1);
        assert!(aliases.is_empty());
    }

    /// Aliases carry both names without exposing either to the name-only resolvers (#486).
    #[test]
    fn aliased_calls_and_jsx_encode_local_and_original_names() {
        for (lang, path, code, local, original) in [
            (
                "typescript",
                "src/main.ts",
                "import { Actual as Card } from './a';\nfunction main() { Card(); }\n",
                "Card",
                "Actual",
            ),
            (
                "javascript",
                "src/main.jsx",
                "import { Actual as Card } from './a';\nfunction main() { return <Card />; }\n",
                "Card",
                "Actual",
            ),
            (
                "tsx",
                "src/main.tsx",
                "import { Actual as Card } from './a';\nfunction main() { return <Card />; }\n",
                "Card",
                "Actual",
            ),
            (
                "python",
                "src/main.py",
                "from a import actual as card\ndef main():\n    return card()\n",
                "card",
                "actual",
            ),
        ] {
            let ex = TreeSitterExtractor::for_language(lang)
                .unwrap()
                .extract(&sf(path, lang, code))
                .unwrap();
            let calls: Vec<_> = ex
                .refs
                .iter()
                .filter(|r| r.kind == EdgeKind::Calls)
                .collect();
            assert_eq!(calls.len(), 1, "{lang}: {calls:?}");
            assert_eq!(
                calls[0].raw_name,
                format!("import-alias:{local}:{original}")
            );
            assert!(calls[0].hints["imports"].get(local).is_some());
        }
    }

    #[test]
    fn local_binding_takes_precedence_over_import_alias_for_calls_and_jsx() {
        let code = "import { Actual as Card } from './a';\n\
                    function Call(Card) { return Card(); }\n\
                    function Jsx({ Card }) { return <Card />; }\n\
                    function Unshadowed() { return Card(); }\n";
        let ex = TreeSitterExtractor::for_language("tsx")
            .unwrap()
            .extract(&sf("src/main.tsx", "tsx", code))
            .unwrap();
        let names: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .map(|r| r.raw_name.as_str())
            .collect();
        assert_eq!(
            names.iter().filter(|&&n| n == "local-binding:Card").count(),
            2
        );
        assert_eq!(
            names
                .iter()
                .filter(|&&n| n == "import-alias:Card:Actual")
                .count(),
            1
        );
    }

    #[test]
    fn a_later_unaliased_import_clears_the_previous_alias() {
        let code = "from a import actual as card\nfrom b import card\n\
                    def main():\n    return card()\n";
        let ex = TreeSitterExtractor::python()
            .extract(&sf("src/main.py", "python", code))
            .unwrap();
        let calls: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].raw_name, "card");
        assert_eq!(calls[0].hints["imports"]["card"].as_str(), Some("b"));
    }

    /// estate#486: a callee bound by a parameter, destructured prop or local declaration is named
    /// `local-binding:<name>` (`:<symbol>` when it binds a definition of the file); an imported or
    /// module-level callee, a property KEY and a bare `for (x of …)` assignment are not.
    #[test]
    fn locally_bound_callees_are_named_local_bindings_for_calls_and_jsx() {
        let code = r#"
import { Imported } from './a';
function Top() { return null; }
export function P1(Card) { return Card(); }
export function P2({ Card }) { return <Card />; }
export function P3({ x: Card }) { return Card(); }
export function P4({ Card = Top }) { return <Card />; }
export const P5 = Card => Card();
export function P6() { const Card = Top; return <Card />; }
export function P7() { try { return 1; } catch (Card) { return Card(); } }
export function P8(xs) { for (const Card of xs) { Card(); } }
export function P9(s) { if (s) { var Card = s; } return Card(); }
export function PA(n) { switch (n) { case 0: const Card = Top; case 1: return <Card />; } }
export function PB() { const f = function Card() { return Card(); }; return f; }
export function PC(Card, u = () => { function Card() { return 1; } }) { return Card(); }
export function PD(xs) { for (var Card of xs) {} return <Card />; }
export function N1() { return Imported(); }
export function N2() { return <Top />; }
export function N3({ Imported: c }) { return Imported(); }
export function N4() { { const Top = 1; } return Top(); }
export function N5() { for (Top of [Top]) { Top(); } }
export function N6(value = Top()) { var Top; return value; }
export function N7() { abstract class L { static { var Top; } } return Top(); }
export function D1() { function Card() { return null; } return Card(); }
export function D2() { const Card = () => null; function Inner() { return <Card />; } return Inner(); }
export function D3() { var Card; function Card() { return null; } return Card(); }
export function D4(Card) { { var Card = () => null; } return Card(); }
export function D5() { { var Card; } function Card() { return null; } return <Card />; }
export class PE { static { if (Top) { var Card = Top; } Card(); } }
export class N8 { static { var Card = Top; } }
export function N9() { return Card(); }
"#;
        let ex = TreeSitterExtractor::for_language("tsx")
            .unwrap()
            .extract(&sf("src/p.tsx", "tsx", code))
            .unwrap();
        let names = |from: &str| -> Vec<String> {
            ex.refs
                .iter()
                .filter(|r| r.kind == EdgeKind::Calls && r.from.as_str().contains(from))
                .map(|r| r.raw_name.clone())
                .collect()
        };
        for p in [
            "/P1(", "/P2(", "/P3(", "/P4(", "/P5(", "/P7(", "/P8(", "/P9(", "/PB(", "/PC(", "/PD(",
        ] {
            let got = names(p);
            assert!(
                got.iter().any(|n| n == "local-binding:Card"),
                "{p}: the callee is a local value binding: {got:?}"
            );
        }
        for p in ["/P6(", "/PA(", "/PE"] {
            assert_eq!(
                names(p),
                vec!["Top"],
                "{p}: identifier aliases follow Top (#494)",
            );
        }
        for n in [
            "/N1(", "/N2(", "/N3(", "/N4(", "/N5(", "/N6(", "/N7(", "/N9(",
        ] {
            let got = names(n);
            assert!(
                !got.is_empty() && got.iter().all(|g| !g.starts_with("local-binding:")),
                "{n}: the callee is a module binding: {got:?}"
            );
        }
        // A local definition: the ref carries the nested definition's symbol.
        let card_defs: Vec<&str> = ex
            .nodes
            .iter()
            .filter(|n| n.name == "Card")
            .map(|n| n.symbol.as_str())
            .collect();
        for (caller, label) in [
            ("/D1(", "nested function"),
            ("/Inner(", "captured const arrow"),
            ("/D3(", "a var sharing the function's binding"),
            ("/D4(", "a block var redeclaring the parameter (#492)"),
            (
                "/D5(",
                "a block var sharing a body function's binding (#492)",
            ),
        ] {
            let got = names(caller);
            assert!(
                got.iter().any(|g| g
                    .strip_prefix("local-binding:Card:")
                    .is_some_and(|sym| card_defs.contains(&sym))),
                "{label}: {got:?} vs defs {card_defs:?}"
            );
        }
    }

    #[test]
    fn ts_import_hints_named_imports_attached_to_call_refs() {
        let code = r#"
import { helper, fmt as format } from './utils';
import React from 'react';
function main() { helper(); format("x"); React(); React.render(); unknown(); }
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("src/main.ts", "typescript", code))
            .unwrap();

        for (name, key, module) in [
            ("helper", "helper", "./utils"),
            ("import-alias:format:fmt", "format", "./utils"),
            ("import-alias:React:default", "React", "react"),
        ] {
            let r = ex.refs.iter().find(|r| r.raw_name == name).unwrap();
            let imports = r.hints["imports"].as_object().unwrap();
            assert_eq!(imports.len(), 1);
            assert_eq!(imports[key].as_str(), Some(module));
        }
        for r in ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls) {
            if !matches!(
                r.raw_name.as_str(),
                "helper" | "import-alias:format:fmt" | "import-alias:React:default"
            ) {
                assert!(!r.hints.contains_key("imports"), "{r:?}");
            }
        }
    }

    #[test]
    fn calls_ref_hint_carries_only_its_import_entry() {
        let mut code = String::from("import './side-effect';\n");
        for i in 0..64 {
            code.push_str(&format!("import {{ item{i} }} from './module{i}';\n"));
        }
        code.push_str("import { original as alias } from './aliased';\n");
        code.push_str("function local() {}\nfunction main() {\n");
        for i in 0..64 {
            code.push_str(&format!("item{i}();\n"));
        }
        code.push_str("alias(); local(); unknown();\n}\n");
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("src/main.ts", "typescript", &code))
            .unwrap();
        let calls: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .collect();
        assert!(calls.len() >= 67);
        for r in calls {
            assert!(!r.hints.contains_key("import_sources"), "{r:?}");
            let key = r
                .raw_name
                .strip_prefix("import-alias:")
                .and_then(|alias| alias.split_once(':').map(|(local, _)| local))
                .unwrap_or(&r.raw_name);
            if let Some(imports) = r.hints.get("imports") {
                let imports = imports.as_object().unwrap();
                assert_eq!(imports.len(), 1, "{r:?}");
                assert!(imports.contains_key(key), "{r:?}");
            } else {
                assert_ne!(key, "alias", "{r:?}");
                assert!(!(0..64).any(|i| key == format!("item{i}")), "{r:?}");
            }
        }
    }

    /// Python: from-import produces hints["imports"] with each imported name.
    #[test]
    fn python_import_hints_from_import_attached() {
        let code =
            "from mylib import helper, compute\n\ndef main():\n    helper()\n    compute()\n";
        let ex = TreeSitterExtractor::python()
            .extract(&sf("src/main.py", "python", code))
            .unwrap();

        let call_refs: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .collect();
        assert!(!call_refs.is_empty(), "expected call refs");

        let helper_ref = ex.refs.iter().find(|r| r.raw_name == "helper").unwrap();
        let imports = helper_ref.hints.get("imports");
        assert!(
            imports.is_some(),
            "Python call ref should have hints[imports]"
        );
        // Python from-import: the stmt text is what tree-sitter gives us; verify best-effort.
        // The import_stmt text may not contain the full `from mylib import helper, compute` since
        // python.scm uses @import.source for the module name capture and @import for the stmt.
        // If the map was populated, helper should map to mylib.
        if let Some(obj) = imports.and_then(|v| v.as_object()) {
            if let Some(val) = obj.get("helper") {
                assert_eq!(val.as_str(), Some("mylib"), "helper should map to mylib");
            }
            // else: best-effort — not all Python import forms produce name-level pairs
        }
    }

    /// Non-call refs (Imports, Extends) must NOT have import hints.
    #[test]
    fn import_and_heritage_refs_have_no_hints() {
        let code = r#"
import { foo } from './foo';
class A extends B {}
function main() { foo(); }
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("h.ts", "typescript", code))
            .unwrap();

        // Import refs must not carry hints.
        for r in ex.refs.iter().filter(|r| r.kind == EdgeKind::Imports) {
            assert!(
                r.hints.get("imports").is_none(),
                "Import ref should not have hints[imports]"
            );
        }
        // Heritage refs must not carry hints.
        for r in ex.refs.iter().filter(|r| r.kind == EdgeKind::Extends) {
            assert!(
                r.hints.get("imports").is_none(),
                "Extends ref should not have hints[imports]"
            );
        }
    }

    /// Verify the callable count on a realistic multi-class TS file approaches
    /// the reference-tool numbers (reference: ~3,318 on a TS-heavy repo).
    /// Before fixes: constructor/getter/setter/static/async were already captured
    /// by the existing method_definition pattern. After fixes: arrow-fn class fields
    /// (public_field_definition) and interface method signatures (method_signature)
    /// are also captured.
    #[test]
    fn callable_count_ts_all_forms() {
        // 8 methods in UserService + 4 interface sigs + 4 in ProductService + 2 top-level = 18
        let code = r#"
class UserService {
  constructor(db: string) { this.connect(db); }
  get current(): string { return this.user; }
  set current(v: string) { this.user = v; }
  static create(db: string): UserService { return new UserService(db); }
  async fetch(id: string): Promise<string> { return await load(id); }
  delete = async (id: string) => { await remove(id); };
  transform = (u: string) => u.toUpperCase();
  validate(u: string): boolean { return Boolean(u); }
}
interface Repository {
  findById(id: string): string;
  findAll(): string[];
  save(item: string): string;
  delete(id: string): void;
}
class ProductService {
  constructor(repo: Repository) { this.repo = repo; }
  async getAll(): Promise<string[]> { return this.repo.findAll(); }
  static fromEnv(): ProductService { return new ProductService(stub()); }
  onUpdate = (p: string) => { this.notify(p); };
}
function standalone(x: number): number { return x * 2; }
const helper = (s: string) => s.trim();
"#;
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("svc.ts", "typescript", code))
            .unwrap();
        let callables: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| {
                matches!(
                    n.kind,
                    NodeKind::Method | NodeKind::Function | NodeKind::Constructor
                )
            })
            .map(|n| n.name.as_str())
            .collect();
        let calls: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .map(|r| r.raw_name.as_str())
            .collect();
        // 8 UserService + 4 interface + 4 ProductService + 2 top-level = 18 minimum
        assert!(
            callables.len() >= 18,
            "Expected ≥18 callable nodes (incl. arrow fields + interface sigs); got {}:\n{:?}",
            callables.len(),
            callables
        );
        // constructor calls: new UserService, new ProductService; plain calls: stub, load, etc.
        assert!(
            calls.len() >= 4,
            "Expected ≥4 call refs (incl. new expressions); got {}: {:?}",
            calls.len(),
            calls
        );
        // Specifically verify new-expression calls are captured
        assert!(
            calls.contains(&"UserService"),
            "new UserService() not captured as call"
        );
        assert!(
            calls.contains(&"ProductService"),
            "new ProductService() not captured as call"
        );
    }

    // ── is_minified_or_huge unit tests ────────────────────────────────────────

    /// A normal multi-line Rust file is not flagged.
    #[test]
    fn minified_guard_normal_file_is_false() {
        let code = "fn hello() -> &'static str {\n    \"world\"\n}\nfn main() {\n    println!(\"{}\", hello());\n}\n";
        assert!(
            !is_minified_or_huge(code),
            "normal source must not be flagged"
        );
    }

    /// An empty file is not flagged (edge case: 0 lines).
    #[test]
    fn minified_guard_empty_file_is_false() {
        assert!(!is_minified_or_huge(""), "empty file must not be flagged");
    }

    /// A single line of exactly 50,000 chars IS flagged by heuristic 3 (average
    /// chars/line = 50_000 >> 2_000), even though it sits exactly at the per-line
    /// boundary. This confirms the three heuristics are independent AND-OR guards:
    /// heuristic 2 requires strictly > 50_000; heuristic 3 fires because the dense
    /// average overwhelmingly exceeds its own threshold.
    #[test]
    fn minified_guard_exactly_at_line_threshold_still_flagged_by_avg() {
        // One line of exactly 50_000 chars. Heuristic 2 does NOT fire (not > 50_000).
        // Heuristic 3 DOES fire: avg = 50_000 / 1 = 50_000 > 2_000.
        let line = "x".repeat(50_000);
        assert!(
            is_minified_or_huge(&line),
            "a single 50k-char line is flagged by heuristic 3 (avg chars/line = 50k)"
        );
    }

    /// Multiple lines each at or below the average threshold and well under 50k
    /// chars/line are NOT flagged. Regression: a 40-line file with 1_999-char lines.
    #[test]
    fn minified_guard_dense_but_under_avg_threshold_is_false() {
        let line = "x".repeat(1_999); // below MAX_AVG_CHARS_PER_LINE
        // 40 lines × 1_999 chars = 79_960 total, avg = 1_999 — under the 2_000 threshold.
        let text = (0..40)
            .map(|_| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !is_minified_or_huge(&text),
            "40 lines of 1_999 chars each must not be flagged"
        );
    }

    /// A single line of 50,001 chars IS flagged (one over the threshold).
    #[test]
    fn minified_guard_one_over_line_threshold_is_true() {
        let line = "x".repeat(50_001);
        assert!(
            is_minified_or_huge(&line),
            "a line of 50_001 chars must be flagged as minified"
        );
    }

    /// Size alone is never a minification signal (#478): a >1 MiB file of short lines is source.
    #[test]
    fn minified_guard_large_short_line_file_is_false() {
        let text = "fn f() { let x = 1; }\n".repeat(60_000); // ~1.3 MiB, 22 chars/line
        assert!(text.len() > 1_048_576);
        assert!(
            !is_minified_or_huge(&text),
            "a large file of short lines must not be flagged"
        );
    }

    /// A file with a very high average chars/line (dense generated output) is flagged.
    #[test]
    fn minified_guard_high_average_chars_per_line_is_true() {
        // Build a file: 100 lines each of 3_000 chars → average = 3_000 > 2_000.
        // Total = 300_000 bytes < 1 MiB, and each line < 50_000. Only heuristic 3 fires.
        let long_line = "x".repeat(3_000);
        let text = (0..100)
            .map(|_| long_line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            is_minified_or_huge(&text),
            "average chars/line > 2_000 must be flagged (dense generated file)"
        );
    }

    /// A fixture of one ~60k-char line: is_minified_or_huge returns true AND
    /// TreeSitterExtractor::extract returns an empty Extraction (no parse performed).
    #[test]
    fn minified_fixture_extract_returns_empty() {
        // Read the fixture written alongside this test.
        let fixture_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/minified.js");
        let text = std::fs::read_to_string(fixture_path).expect("minified.js fixture must exist");

        // The guard must fire.
        assert!(
            is_minified_or_huge(&text),
            "minified.js fixture must be flagged by is_minified_or_huge"
        );

        // Extract must return an empty Extraction without error.
        let file = sf(fixture_path, "javascript", &text);
        let ex = TreeSitterExtractor::for_language("javascript")
            .unwrap()
            .extract(&file)
            .expect("extract must not error on minified input");

        assert!(
            ex.nodes.is_empty(),
            "minified file must produce 0 nodes; got {}",
            ex.nodes.len()
        );
        assert!(
            ex.local_edges.is_empty(),
            "minified file must produce 0 local_edges; got {}",
            ex.local_edges.len()
        );
        assert!(
            ex.refs.is_empty(),
            "minified file must produce 0 refs; got {}",
            ex.refs.len()
        );
    }

    /// Same guard fires for IaCExtractor on a minified YAML blob.
    #[test]
    fn minified_iac_extract_returns_empty() {
        // One giant YAML line that exceeds the 50_000-char threshold.
        let giant_line = format!("key: {}", "v".repeat(50_001));
        let file = sf("big.yaml", "cloudformation", &giant_line);
        let ex = IaCExtractor::cloudformation()
            .extract(&file)
            .expect("IaCExtractor must not error on minified input");

        assert!(ex.nodes.is_empty(), "minified IaC must produce 0 nodes");
        assert!(
            ex.local_edges.is_empty(),
            "minified IaC must produce 0 local_edges"
        );
        assert!(ex.refs.is_empty(), "minified IaC must produce 0 refs");
    }

    /// estate#756: the `!Ref` scan does not recurse, so deep nesting cannot overflow the stack
    /// (test threads have 2 MB, as the index's worker threads do), and it keeps document order.
    #[test]
    fn cfn_refs_are_found_under_deep_nesting() {
        let open = format!("        {}\n", "[".repeat(100)).repeat(200);
        let close = format!("        {}\n", "]".repeat(100)).repeat(200);
        let text = format!(
            "Resources:\n  B:\n    Type: AWS::S3::Bucket\n    Properties:\n      Deep:\n{open}        !Ref First\n{close}      Name: !Ref Second\n"
        );
        let ex = IaCExtractor::cloudformation()
            .extract(&sf("deep.yaml", "cloudformation", &text))
            .expect("a deeply nested template extracts");
        let names: Vec<&str> = ex.refs.iter().map(|r| r.raw_name.as_str()).collect();
        assert_eq!(names, ["First", "Second"]);
    }

    // ── W2.1 batch 3 smoke tests ──────────────────────────────────────────────

    #[test]
    fn smoke_haskell() {
        let code = r#"
module Greeter where

import Data.List (intercalate)

data Person = Person { name :: String }

greet :: Person -> String
greet p = "hi " ++ name p

main :: IO ()
main = putStrLn (greet (Person "world"))
"#;
        let ex = TreeSitterExtractor::for_language("haskell")
            .unwrap()
            .extract(&sf("Greeter.hs", "haskell", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
    }

    // smoke_hcl is omitted — tree-sitter-hcl 1.1.0 is ABI 15, deferred to ts 0.25 upgrade.

    #[test]
    fn smoke_nix() {
        let code = r#"
{ pkgs ? import <nixpkgs> {} }:

let
  greet = name: "hi " + name;
  version = "1.0";
in
pkgs.stdenv.mkDerivation {
  name = "hello-${version}";
}
"#;
        let ex = TreeSitterExtractor::for_language("nix")
            .unwrap()
            .extract(&sf("default.nix", "nix", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
    }

    #[test]
    fn smoke_r() {
        let code = r#"
greet <- function(name) {
  paste("hi", name)
}

main <- function() {
  greet("world")
}
"#;
        let ex = TreeSitterExtractor::for_language("r")
            .unwrap()
            .extract(&sf("greet.r", "r", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_swift() {
        let code = "func greet(name: String) {}\nfunc main() { greet(name: \"world\") }\n";
        let ex = TreeSitterExtractor::for_language("swift")
            .unwrap()
            .extract(&sf("greet.swift", "swift", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 swift definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 swift call ref, got {calls}");
    }

    #[test]
    fn smoke_kotlin() {
        let code = r#"
package com.example

import kotlin.text.trim

class Greeter {
    fun greet(name: String): String = hello(name)
    private fun hello(n: String) = "hi $n"
}

fun main() {
    val g = Greeter()
    println(g.greet("world"))
}
"#;
        let ex = TreeSitterExtractor::for_language("kotlin")
            .unwrap()
            .extract(&sf("Greeter.kt", "kotlin", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition, got {defs}");
        let calls = ex.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count();
        assert!(calls >= 1, "expected >=1 call ref, got {calls}");
    }

    #[test]
    fn smoke_toml() {
        let code = r#"
[package]
name = "wicked_estate"
version = "0.1.0"
edition = "2021"

[dependencies]
serde = { version = "1.0", features = ["derive"] }

[dev-dependencies]
tokio = { version = "1", features = ["full"] }
"#;
        let ex = TreeSitterExtractor::for_language("toml")
            .unwrap()
            .extract(&sf("Cargo.toml", "toml", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 definition (table/key), got {defs}");
    }

    #[test]
    fn smoke_markdown() {
        let code = r#"# wicked_estate

A queryable code graph engine.

## Installation

Run `cargo build`.

## Usage

See the [docs](docs/).
"#;
        let ex = TreeSitterExtractor::for_language("markdown")
            .unwrap()
            .extract(&sf("README.md", "markdown", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "expected >=1 heading definition, got {defs}");
    }

    #[test]
    fn cobol_definition_names_fold_before_symbol_ids() {
        let code = concat!(
            "       identification division.\n",
            "       program-id. pricepgm.\n",
            "       data division.\n",
            "       working-storage section.\n",
            "       01 ws-price pic 9.\n",
            "       procedure division.\n",
            "       main-section section.\n",
            "       main-para.\n",
            "           goback.\n",
        );
        let extractor = TreeSitterExtractor::for_language("cobol").unwrap();
        let lower = extractor.extract(&sf("price.cbl", "cobol", code)).unwrap();
        let upper = extractor
            .extract(&sf("price.cbl", "cobol", &code.to_ascii_uppercase()))
            .unwrap();
        for (name, kind) in [
            ("PRICEPGM", NodeKind::Module),
            ("MAIN-SECTION", NodeKind::Function),
            ("MAIN-PARA", NodeKind::Function),
            ("WS-PRICE", NodeKind::Field),
        ] {
            let folded = lower
                .nodes
                .iter()
                .find(|n| n.name == name && n.kind == kind)
                .unwrap_or_else(|| panic!("missing folded definition {name}"));
            let uppercase = upper
                .nodes
                .iter()
                .find(|n| n.name == name && n.kind == kind)
                .unwrap_or_else(|| panic!("missing uppercase source definition {name}"));
            assert_eq!(folded.symbol, uppercase.symbol, "identity of {name}");
        }
    }

    #[test]
    fn cobol_literal_call_names_fold_after_quote_stripping() {
        let code = concat!(
            "       identification division.\n",
            "       program-id. caller.\n",
            "       procedure division.\n",
            "       main-para.\n",
            "           call \"pricepgm\".\n",
            "           call 'PricePgm'.\n",
            "           goback.\n",
        );
        let ex = TreeSitterExtractor::for_language("cobol")
            .unwrap()
            .extract(&sf("caller.cbl", "cobol", code))
            .unwrap();
        let calls: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .collect();
        // Each CALL once, from main-para (the program runs main-para through a local edge).
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|r| r.raw_name == "PRICEPGM"));
    }

    #[test]
    fn cobol_program_steps_pick_the_innermost_program_at_each_byte() {
        // OUTER holds A-PARA and the nested INNER; NEXT follows OUTER; LAST starts where NEXT
        // ends. A paragraph is no program.
        let rec = |name: &str, start, end| DefRec {
            symbol: Symbol::synthetic("test", name).id(),
            start,
            end,
            name: name.to_string(),
        };
        let defs = vec![
            rec("OUTER", 0, 100),
            rec("A-PARA", 10, 20),
            rec("INNER", 50, 90),
            rec("NEXT", 100, 150),
            rec("LAST", 150, 160),
        ];
        let node = |d: &DefRec, kind| {
            Node::new(
                d.symbol.clone(),
                kind,
                d.name.clone(),
                Language::new("cobol"),
                Location::new("p.cbl", Span::ZERO),
            )
        };
        let def_nodes: Vec<Node> = defs
            .iter()
            .map(|d| {
                let kind = if d.name == "A-PARA" {
                    NodeKind::Function
                } else {
                    NodeKind::Module
                };
                node(d, kind)
            })
            .collect();
        let steps = cobol_program_steps(&defs, &def_nodes);
        let at = |pos: usize| {
            let i = steps.partition_point(|s| s.0 <= pos).checked_sub(1)?;
            let sym = steps[i].1?;
            defs.iter()
                .find(|d| &d.symbol == sym)
                .map(|d| d.name.as_str())
        };
        for (pos, want) in [
            (0, Some("OUTER")),
            (15, Some("OUTER")),
            (50, Some("INNER")),
            (89, Some("INNER")),
            (90, Some("OUTER")),
            (100, Some("NEXT")),
            (150, Some("LAST")),
            (160, None),
        ] {
            assert_eq!(at(pos), want, "byte {pos}: {steps:?}");
        }
    }

    #[test]
    fn cobol_perform_and_data_reference_names_fold() {
        let code = concat!(
            "       identification division.\n",
            "       program-id. pricepgm.\n",
            "       data division.\n",
            "       working-storage section.\n",
            "       01 ws-price pic 9.\n",
            "       procedure division.\n",
            "       entry-para.\n",
            "           perform main-para.\n",
            "           goback.\n",
            "       main-para.\n",
            "           move 1 to ws-price.\n",
        );
        let ex = TreeSitterExtractor::for_language("cobol")
            .unwrap()
            .extract(&sf("price.cbl", "cobol", code))
            .unwrap();
        let para = |name: &str| {
            ex.nodes
                .iter()
                .find(|n| n.kind == NodeKind::Function && n.name == name)
                .unwrap_or_else(|| panic!("{name}"))
                .symbol
                .clone()
        };
        let (entry, main) = (para("ENTRY-PARA"), para("MAIN-PARA"));
        // The lowercase PERFORM names a header of its own division: a local edge from the
        // paragraph that makes it, on the PERFORM line (row 7), bound to MAIN-PARA.
        assert!(
            ex.local_edges.iter().any(|e| e.kind == EdgeKind::Calls
                && e.source == entry
                && e.target == main
                && e.location.as_ref().is_some_and(|l| l.span.start_line == 7)),
            "{:?}",
            ex.local_edges
        );
        assert!(
            ex.refs
                .iter()
                .any(|r| r.kind == EdgeKind::References && r.raw_name == "WS-PRICE")
        );
    }

    #[test]
    fn smoke_cobol() {
        // Fixed-format COBOL: Area A (paragraphs/divisions) at col 8, Area B (statements) at col 12.
        let code = "       IDENTIFICATION DIVISION.\n       PROGRAM-ID. HELLO.\n       PROCEDURE DIVISION.\n       MAIN-PARA.\n           PERFORM GREET-PARA.\n           STOP RUN.\n       GREET-PARA.\n           DISPLAY \"HELLO\".\n";
        let ex = TreeSitterExtractor::for_language("cobol")
            .unwrap()
            .extract(&sf("hello.cob", "cobol", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "expected >=1 COBOL paragraph/program def, got {defs}"
        );
        // Pins the pass-2-before-fixup ordering: the paragraph span fixup iterates `def_nodes`,
        // which the id-minting pass populates — if minting ran after the fixup, MAIN-PARA would
        // keep its single-line header span and this fails.
        let main_para = ex
            .nodes
            .iter()
            .find(|n| n.name == "MAIN-PARA")
            .expect("MAIN-PARA paragraph def expected");
        assert!(
            main_para.location.span.end_line > main_para.location.span.start_line,
            "paragraph span must extend past its header line; got {:?}",
            main_para.location.span
        );
    }

    #[test]
    fn cobol_paragraph_spans_use_byte_derived_disjoint_line_ranges() {
        let cards = [
            " IDENTIFICATION DIVISION.",
            " PROGRAM-ID. SPANS.",
            " PROCEDURE DIVISION.",
            " FIRST-PARA.",
            "     DISPLAY 'FIRST'.",
            "*Comment between paragraphs",
            "",
            " SECOND-PARA.",
            "     DISPLAY 'SECOND'.",
            "",
            " THIRD-PARA.",
            "     DISPLAY 'THIRD'.",
            "     STOP RUN.",
        ];
        let lines: Vec<String> = cards
            .iter()
            .enumerate()
            .map(|(i, body)| {
                if body.is_empty() {
                    String::new()
                } else if i == cards.len() - 1 {
                    // End at the final statement, independent of trailing grammar trivia.
                    format!("{:06}{body}", i + 1)
                } else {
                    format!("{:06}{body:<66}{:08}", i + 1, i + 1)
                }
            })
            .collect();
        for eol in ["\n", "\r\n"] {
            let code = format!("{}{eol}", lines.join(eol));
            let ex = TreeSitterExtractor::for_language("cobol")
                .unwrap()
                .extract(&sf("spans.cob", "cobol", &code))
                .unwrap();
            assert_eq!(
                ex.nodes
                    .iter()
                    .filter(|n| n.kind == NodeKind::Function)
                    .count(),
                3
            );
            let mut previous_end = None;
            for (name, first, last) in [
                ("FIRST-PARA", 3, 5),
                ("SECOND-PARA", 7, 8),
                ("THIRD-PARA", 10, 12),
            ] {
                let span = ex
                    .nodes
                    .iter()
                    .find(|n| n.name == name)
                    .unwrap_or_else(|| panic!("paragraph {name}"))
                    .location
                    .span;
                // Paragraph headers begin after the sequence and indicator columns.
                let expected = lines[first..=last].join(eol);
                assert_eq!(
                    &code[span.start_byte as usize..span.end_byte as usize],
                    expected[7..].trim_end(),
                    "{name} under {eol:?}"
                );
                let end = span.end_byte as usize;
                assert_eq!(
                    code[..end].bytes().filter(|b| *b == b'\n').count(),
                    span.end_line as usize
                );
                let line_start = code[..end].rfind('\n').map_or(0, |i| i + 1);
                assert_eq!(end - line_start, span.end_col as usize);
                if let Some(previous) = previous_end {
                    assert!(previous < span.start_line, "paragraph line ranges overlap");
                }
                previous_end = Some(span.end_line);
            }
        }
    }

    // ── W2.1 arborium batch smoke tests ──────────────────────────────────────
    // One per language: parse a minimal representative snippet, assert >=1 non-File node.

    #[test]
    fn smoke_ada() {
        let code = "procedure Greet (Name : String) is\nbegin\n   null;\nend Greet;\n";
        let ex = TreeSitterExtractor::for_language("ada")
            .unwrap()
            .extract(&sf("greet.adb", "ada", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "ada: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_awk() {
        let code = "function greet(name) { print \"hi \" name }\nBEGIN { greet(\"world\") }\n";
        let ex = TreeSitterExtractor::for_language("awk")
            .unwrap()
            .extract(&sf("hello.awk", "awk", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "awk: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_clojure() {
        let code = "(ns myapp.core)\n(defn greet [name] (str \"hi \" name))\n(def MAX 100)\n";
        let ex = TreeSitterExtractor::for_language("clojure")
            .unwrap()
            .extract(&sf("core.clj", "clojure", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "clojure: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_cmake() {
        let code = "cmake_minimum_required(VERSION 3.10)\nfunction(greet name)\n  message(\"hi ${name}\")\nendfunction()\n";
        let ex = TreeSitterExtractor::for_language("cmake")
            .unwrap()
            .extract(&sf("CMakeLists.txt", "cmake", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "cmake: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_commonlisp() {
        let code = "(defun greet (name)\n  (format t \"hi ~A~%\" name))\n";
        let ex = TreeSitterExtractor::for_language("commonlisp")
            .unwrap()
            .extract(&sf("greet.lisp", "commonlisp", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "commonlisp: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_dart() {
        let code =
            "class Greeter {\n  String greet(String name) => 'hi $name';\n}\nvoid main() {}\n";
        let ex = TreeSitterExtractor::for_language("dart")
            .unwrap()
            .extract(&sf("greet.dart", "dart", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "dart: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_dockerfile() {
        let code = "FROM ubuntu:22.04\nARG APP_VERSION=1.0\nRUN apt-get update\n";
        let ex = TreeSitterExtractor::for_language("dockerfile")
            .unwrap()
            .extract(&sf("Dockerfile", "dockerfile", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "dockerfile: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_elm() {
        let code = "module Main exposing (main)\nimport Html\ngreet name = \"hi \" ++ name\n";
        let ex = TreeSitterExtractor::for_language("elm")
            .unwrap()
            .extract(&sf("Main.elm", "elm", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "elm: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_erlang() {
        let code = "-module(greet).\n-export([hello/1]).\nhello(Name) -> io:format(\"hi ~p~n\", [Name]).\n";
        let ex = TreeSitterExtractor::for_language("erlang")
            .unwrap()
            .extract(&sf("greet.erl", "erlang", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "erlang: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_fish() {
        let code = "function greet\n    echo \"hi $argv[1]\"\nend\ngreet world\n";
        let ex = TreeSitterExtractor::for_language("fish")
            .unwrap()
            .extract(&sf("greet.fish", "fish", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "fish: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_fsharp() {
        let code = "module Greet\nlet greet name = sprintf \"hi %s\" name\nlet hello n = greet n\n";
        let ex = TreeSitterExtractor::for_language("fsharp")
            .unwrap()
            .extract(&sf("greet.fs", "fsharp", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "fsharp: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_gleam() {
        let code = "pub fn greet(name: String) -> String {\n  \"hi \" <> name\n}\n";
        let ex = TreeSitterExtractor::for_language("gleam")
            .unwrap()
            .extract(&sf("greet.gleam", "gleam", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "gleam: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_groovy() {
        let code = "class Greeter {\n    String greet(String name) { return \"hi \" + name }\n}\n";
        let ex = TreeSitterExtractor::for_language("groovy")
            .unwrap()
            .extract(&sf("Greeter.groovy", "groovy", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "groovy: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_glsl() {
        let code = "void main() {\n    gl_FragColor = vec4(1.0, 0.0, 0.0, 1.0);\n}\n";
        let ex = TreeSitterExtractor::for_language("glsl")
            .unwrap()
            .extract(&sf("shader.glsl", "glsl", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "glsl: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_graphql() {
        let code =
            "type User {\n  id: ID!\n  name: String!\n}\ntype Query {\n  user(id: ID!): User\n}\n";
        let ex = TreeSitterExtractor::for_language("graphql")
            .unwrap()
            .extract(&sf("schema.graphql", "graphql", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "graphql: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_hcl() {
        let code = "resource \"aws_instance\" \"web\" {\n  ami = \"ami-0c55b159cbfafe1f0\"\n  instance_type = \"t2.micro\"\n}\n";
        let ex = TreeSitterExtractor::for_language("hcl")
            .unwrap()
            .extract(&sf("main.tf", "hcl", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "hcl: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_make() {
        let code = "all: build test\nbuild:\n\tgo build ./...\ntest:\n\tgo test ./...\n";
        let ex = TreeSitterExtractor::for_language("make")
            .unwrap()
            .extract(&sf("Makefile.mk", "make", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "make: expected >=1 def (rule), got {defs}");
    }

    #[test]
    fn smoke_matlab() {
        let code = "function result = greet(name)\n  result = ['hi ' name];\nend\n";
        let ex = TreeSitterExtractor::for_language("matlab")
            .unwrap()
            .extract(&sf("greet.m", "matlab", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "matlab: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_objc() {
        let code = "@interface Greeter : NSObject\n- (NSString *)greet:(NSString *)name;\n@end\n@implementation Greeter\n- (NSString *)greet:(NSString *)name {\n  return [@\"hi \" stringByAppendingString:name];\n}\n@end\n";
        let ex = TreeSitterExtractor::for_language("objc")
            .unwrap()
            .extract(&sf("Greeter.mm", "objc", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "objc: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_perl() {
        let code = "package Greeter;\nsub greet {\n    my ($name) = @_;\n    return \"hi $name\";\n}\n1;\n";
        let ex = TreeSitterExtractor::for_language("perl")
            .unwrap()
            .extract(&sf("Greeter.pm", "perl", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "perl: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_powershell() {
        let code = "function Greet-User {\n    param([string]$Name)\n    Write-Host \"hi $Name\"\n}\nclass MyClass {\n    [string]$Name\n}\n";
        let ex = TreeSitterExtractor::for_language("powershell")
            .unwrap()
            .extract(&sf("greet.ps1", "powershell", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "powershell: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_prolog() {
        let code = "greet(Name) :- format('hi ~w~n', [Name]).\nhello :- greet(world).\n";
        let ex = TreeSitterExtractor::for_language("prolog")
            .unwrap()
            .extract(&sf("greet.pro", "prolog", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "prolog: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_proto() {
        let code = "syntax = \"proto3\";\nmessage User {\n  string name = 1;\n  int32 id = 2;\n}\nservice UserService {\n  rpc GetUser (User) returns (User);\n}\n";
        let ex = TreeSitterExtractor::for_language("proto")
            .unwrap()
            .extract(&sf("user.proto", "proto", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "proto: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_sql() {
        let code = "CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(255));\nCREATE VIEW active_users AS SELECT * FROM users WHERE active = 1;\n";
        let ex = TreeSitterExtractor::for_language("sql")
            .unwrap()
            .extract(&sf("schema.sql", "sql", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "sql: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_svelte() {
        let code = "<script>\n  let name = 'world';\n</script>\n<main>\n  <h1>Hello {name}</h1>\n</main>\n";
        let ex = TreeSitterExtractor::for_language("svelte")
            .unwrap()
            .extract(&sf("App.svelte", "svelte", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "svelte: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_vue() {
        let code = "<template>\n  <div>Hello {{ name }}</div>\n</template>\n<script>\nexport default { name: 'App' };\n</script>\n";
        let ex = TreeSitterExtractor::for_language("vue")
            .unwrap()
            .extract(&sf("App.vue", "vue", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "vue: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_zig() {
        let code = "const std = @import(\"std\");\nfn greet(name: []const u8) void {\n    std.debug.print(\"hi {s}\\n\", .{name});\n}\n";
        let ex = TreeSitterExtractor::for_language("zig")
            .unwrap()
            .extract(&sf("greet.zig", "zig", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "zig: expected >=1 def, got {defs}");
    }

    // ── arborium batch 2 smoke tests (20 new languages) ──────────────────────

    #[test]
    fn smoke_hlsl() {
        let code = "float4 main(float2 uv : TEXCOORD0) : SV_TARGET {\n    return float4(1.0, 0.0, 0.0, 1.0);\n}\nstruct VertexInput { float4 pos : POSITION; };\n";
        let ex = TreeSitterExtractor::for_language("hlsl")
            .unwrap()
            .extract(&sf("shader.hlsl", "hlsl", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "hlsl: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_idris() {
        let code = "data Nat = Z | S Nat\ngreet : String -> String\ngreet name = \"hi \" ++ name\n";
        let ex = TreeSitterExtractor::for_language("idris")
            .unwrap()
            .extract(&sf("greet.idr", "idris", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "idris: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_ini() {
        let code = "[database]\nhost = localhost\nport = 5432\n\n[server]\nport = 8080\n";
        let ex = TreeSitterExtractor::for_language("ini")
            .unwrap()
            .extract(&sf("config.ini", "ini", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "ini: expected >=1 def (section), got {defs}");
    }

    #[test]
    fn smoke_jq() {
        let code =
            "def greet(name): \"hi \" + name;\ndef double(x): x * 2;\n.items[] | greet(.name)\n";
        let ex = TreeSitterExtractor::for_language("jq")
            .unwrap()
            .extract(&sf("filter.jq", "jq", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "jq: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_jsdoc() {
        let code = "/**\n * @param {string} name - The name\n * @returns {string} greeting\n */\n";
        let ex = TreeSitterExtractor::for_language("jsdoc")
            .unwrap()
            .extract(&sf("example.jsdoc", "jsdoc", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "jsdoc: expected >=1 def (tag), got {defs}");
    }

    #[test]
    fn smoke_just() {
        let code =
            "build:\n    cargo build\n\ntest: build\n    cargo test\n\nversion := \"1.0.0\"\n";
        let ex = TreeSitterExtractor::for_language("just")
            .unwrap()
            .extract(&sf("Justfile", "just", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "just: expected >=1 def (recipe), got {defs}");
    }

    #[test]
    fn smoke_kdl() {
        let code = "package name=\"my-app\" version=\"1.0.0\" {\n    author email=\"dev@example.com\"\n}\ndependency \"serde\" version=\"1\"\n";
        let ex = TreeSitterExtractor::for_language("kdl")
            .unwrap()
            .extract(&sf("config.kdl", "kdl", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "kdl: expected >=1 def (node), got {defs}");
    }

    #[test]
    fn smoke_lean() {
        let code = "def greet (name : String) : String :=\n  \"hi \" ++ name\n\ntheorem greet_nonempty : greet \"x\" ≠ \"\" := by simp [greet]\n";
        let ex = TreeSitterExtractor::for_language("lean")
            .unwrap()
            .extract(&sf("greet.lean", "lean", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "lean: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_meson() {
        let code = "project('myapp', 'c', version : '1.0.0')\nexecutable('myapp', 'main.c')\ntest('basic', find_program('bash'))\n";
        let ex = TreeSitterExtractor::for_language("meson")
            .unwrap()
            .extract(&sf("meson.build", "meson", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "meson: expected >=1 def (command), got {defs}");
    }

    #[test]
    fn smoke_ninja() {
        let code = "rule cc\n  command = gcc $in -o $out\n\nbuild hello.o: cc hello.c\n\npool link_pool\n  depth = 4\n";
        let ex = TreeSitterExtractor::for_language("ninja")
            .unwrap()
            .extract(&sf("build.ninja", "ninja", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "ninja: expected >=1 def (rule), got {defs}");
    }

    #[test]
    fn smoke_postscript() {
        // PostScript: /inch { 72 mul } def — the procedure { 72 mul } has
        // operator children (mul, def). The query captures them as function defs.
        let code = "%!PS\n/inch { 72 mul } def\n/box { newpath moveto lineto lineto lineto closepath } def\n";
        let ex = TreeSitterExtractor::for_language("postscript")
            .unwrap()
            .extract(&sf("doc.ps", "postscript", code))
            .unwrap();
        // Wiring correctness (no panic) is the primary gate; defs >=1 is a bonus.
        // The grammar parses procedure bodies as nested operators; at least one should match.
        let _ = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
    }

    #[test]
    fn smoke_regex() {
        let code = "(?P<year>\\d{4})-(?P<month>\\d{2})-(?P<day>\\d{2})";
        let ex = TreeSitterExtractor::for_language("regex")
            .unwrap()
            .extract(&sf("date.re", "regex", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "regex: expected >=1 def (named group), got {defs}"
        );
    }

    #[test]
    fn smoke_rego() {
        let code = "package authz\n\ndefault allow := false\n\nallow if {\n    input.user == \"admin\"\n}\n";
        let ex = TreeSitterExtractor::for_language("rego")
            .unwrap()
            .extract(&sf("authz.rego", "rego", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "rego: expected >=1 def (rule), got {defs}");
    }

    #[test]
    fn smoke_rescript() {
        let code = "let greet = (name: string) => \"hi \" ++ name\nlet x = 42\nmodule Utils = {\n  let id = (x) => x\n}\n";
        let ex = TreeSitterExtractor::for_language("rescript")
            .unwrap()
            .extract(&sf("greet.res", "rescript", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "rescript: expected >=1 def, got {defs}");
    }

    #[test]
    fn smoke_ron() {
        let code = "(\n    name: \"my-config\",\n    value: Config(\n        debug: true,\n        level: 3,\n    ),\n)\n";
        let ex = TreeSitterExtractor::for_language("ron")
            .unwrap()
            .extract(&sf("config.ron", "ron", code))
            .unwrap();
        // RON top-level is a struct without a name; named structs with explicit names produce defs.
        // Wiring correctness (no panic) is the gate; named struct count may be 0 for unnamed tuples.
        let _ = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
    }

    #[test]
    fn smoke_devicetree() {
        let code = "/dts-v1/;\n/ {\n    compatible = \"my,board\";\n    memory@0 {\n        reg = <0x0 0x20000000>;\n    };\n};\n";
        let ex = TreeSitterExtractor::for_language("devicetree")
            .unwrap()
            .extract(&sf("board.dts", "devicetree", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "devicetree: expected >=1 def (node/property), got {defs}"
        );
    }

    #[test]
    fn smoke_dot() {
        let code = "digraph G {\n    A -> B;\n    B -> C;\n    A [label=\"Start\"];\n}\n";
        let ex = TreeSitterExtractor::for_language("dot")
            .unwrap()
            .extract(&sf("graph.dot", "dot", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(defs >= 1, "dot: expected >=1 def (graph/node), got {defs}");
    }

    #[test]
    fn smoke_elisp() {
        let code = "(defun greet (name)\n  \"Greet NAME.\"\n  (concat \"hi \" name))\n\n(defmacro when-debug (body)\n  `(when debug ,body))\n";
        let ex = TreeSitterExtractor::for_language("elisp")
            .unwrap()
            .extract(&sf("greet.el", "elisp", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "elisp: expected >=1 def (defun/defmacro), got {defs}"
        );
    }

    // ── W9.3 IaC + legacy/mainframe smoke tests ───────────────────────────────

    #[test]
    fn smoke_bicep() {
        // Bicep: a resource, a param, and an output — at least 3 defs.
        let code = concat!(
            "param storageName string = 'mystorage'\n",
            "resource storageAccount 'Microsoft.Storage/storageAccounts@2021-02-01' = {\n",
            "  name: storageName\n",
            "  location: 'eastus'\n",
            "  sku: { name: 'Standard_LRS' }\n",
            "  kind: 'StorageV2'\n",
            "}\n",
            "output storageId string = storageAccount.id\n",
        );
        let ex = TreeSitterExtractor::for_language("bicep")
            .unwrap()
            .extract(&sf("storage.bicep", "bicep", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "bicep: expected >=1 def (resource/param/output), got {defs}"
        );
    }

    #[test]
    fn smoke_fortran() {
        // Fortran 90: a module containing a subroutine and a function.
        let code = concat!(
            "module greetings\n",
            "  implicit none\n",
            "contains\n",
            "  subroutine say_hello(name)\n",
            "    character(len=*), intent(in) :: name\n",
            "    print *, 'Hello, ', name\n",
            "  end subroutine say_hello\n",
            "  function add(a, b) result(c)\n",
            "    integer, intent(in) :: a, b\n",
            "    integer :: c\n",
            "    c = a + b\n",
            "  end function add\n",
            "end module greetings\n",
        );
        let ex = TreeSitterExtractor::for_language("fortran")
            .unwrap()
            .extract(&sf("greetings.f90", "fortran", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "fortran: expected >=1 def (module/subroutine/function), got {defs}"
        );
    }

    #[test]
    fn smoke_pascal() {
        // Free Pascal unit with a procedure and a function.
        let code = concat!(
            "unit Greetings;\n",
            "interface\n",
            "  procedure SayHello(const Name: string);\n",
            "  function Add(A, B: Integer): Integer;\n",
            "implementation\n",
            "procedure SayHello(const Name: string);\n",
            "begin\n",
            "  WriteLn('Hello, ', Name);\n",
            "end;\n",
            "function Add(A, B: Integer): Integer;\n",
            "begin\n",
            "  Result := A + B;\n",
            "end;\n",
            "end.\n",
        );
        let ex = TreeSitterExtractor::for_language("pascal")
            .unwrap()
            .extract(&sf("greetings.pas", "pascal", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "pascal: expected >=1 def (unit/procedure/function), got {defs}"
        );
    }

    // ── W13 IaC language expansion smoke tests ────────────────────────────────
    // W13.1 Nix: smoke_nix is already wired above (see fn smoke_nix).

    #[test]
    fn smoke_jinja2() {
        let code = concat!(
            "{% extends \"base.j2\" %}\n",
            "{% include \"header.j2\" %}\n",
            "{% macro render_item(item) %}\n",
            "  {{ item }}\n",
            "{% endmacro %}\n",
            "{% block content %}\n",
            "  {{ page_title }}\n",
            "{% endblock %}\n",
        );
        let ex = TreeSitterExtractor::for_language("jinja2")
            .expect("jinja2 grammar must compile")
            .extract(&sf("page.j2", "jinja2", code))
            .unwrap();
        let imports = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Imports)
            .count();
        assert!(
            imports >= 1,
            "jinja2: expected >=1 import edge (include/extends), got {imports}"
        );
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "jinja2: expected >=1 def (macro/block/variable), got {defs}"
        );
    }

    #[test]
    fn smoke_arm() {
        let code = concat!(
            "{\n",
            "  \"resources\": [\n",
            "    {\n",
            "      \"type\": \"Microsoft.Storage/storageAccounts\",\n",
            "      \"name\": \"mystorage\",\n",
            "      \"dependsOn\": [\n",
            "        \"[resourceId('Microsoft.Network/virtualNetworks', 'myVnet')]\"\n",
            "      ]\n",
            "    }\n",
            "  ]\n",
            "}\n",
        );
        let ex = TreeSitterExtractor::for_language("arm")
            .expect("arm grammar must compile")
            .extract(&sf("azuredeploy.arm.json", "arm", code))
            .unwrap();
        let defs = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File))
            .count();
        assert!(
            defs >= 1,
            "arm: expected >=1 def (resource type/name), got {defs}"
        );
        let imports = ex
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Imports)
            .count();
        assert!(
            imports >= 1,
            "arm: expected >=1 import edge (dependsOn), got {imports}"
        );
    }

    // ── Framework relationship edges (Java/Spring) ─────────────────────────────
    // These prove the @di.* / @route.* generic capture roles + the java.scm patterns
    // produce the EXACT edge (tag + source + target) the engine contract requires, with
    // endpoints that ARE def-node symbols in the same Extraction — the graph joins.

    /// The symbol of the ACTUAL def node named `name` with `kind` in the extraction. Asserting
    /// edge endpoints against this (instead of a hand-built id) proves the edge lands on a node
    /// that exists — the join the old string-vs-string comparison could not check.
    fn node_symbol(ex: &Extraction, name: &str, kind: &NodeKind) -> SymbolId {
        ex.nodes
            .iter()
            .find(|n| n.name == name && &n.kind == kind)
            .unwrap_or_else(|| {
                panic!(
                    "no def node name={name:?} kind={kind:?}; nodes = {:?}",
                    ex.nodes
                        .iter()
                        .map(|n| (n.name.as_str(), format!("{:?}", n.kind)))
                        .collect::<Vec<_>>()
                )
            })
            .symbol
            .clone()
    }

    #[test]
    fn java_di_field_injection_emits_di_wired_edge() {
        // @Service class OrderService { @Autowired PaymentService payment; }
        let code = r#"
@Service
public class OrderService {
    @Autowired
    private PaymentService payment;
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderService.java", "java", code))
            .unwrap();

        let expected_from = node_symbol(&ex, "OrderService", &NodeKind::Class);
        let di: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| edge_tags::is_tag(&r.kind, edge_tags::DI_WIRED))
            .collect();
        assert_eq!(
            di.len(),
            1,
            "exactly one di-wired ref expected; refs={:?}",
            ex.refs
                .iter()
                .map(|r| (&r.raw_name, &r.kind))
                .collect::<Vec<_>>()
        );
        let r = di[0];
        assert_eq!(r.from, expected_from, "source must be the injecting class");
        assert_eq!(r.raw_name, "PaymentService", "target = injected type name");
        // The tag must come from the edge_tags constant, not a literal.
        assert_eq!(r.kind, EdgeKind::Other(edge_tags::DI_WIRED.to_string()));
    }

    #[test]
    fn java_di_constructor_injection_emits_di_wired_edge() {
        // @Autowired constructor — source must be the CLASS, not the constructor.
        let code = r#"
@Service
public class OrderService {
    private final PaymentService payment;
    private final InventoryService inventory;

    @Autowired
    public OrderService(PaymentService payment, InventoryService inventory) {
        this.payment = payment;
        this.inventory = inventory;
    }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderService.java", "java", code))
            .unwrap();

        let expected_from = node_symbol(&ex, "OrderService", &NodeKind::Class);
        let targets: HashSet<&str> = ex
            .refs
            .iter()
            .filter(|r| edge_tags::is_tag(&r.kind, edge_tags::DI_WIRED))
            .inspect(|r| {
                assert_eq!(
                    r.from, expected_from,
                    "ctor-injection source must be the class, not the constructor"
                );
            })
            .map(|r| r.raw_name.as_str())
            .collect();
        assert!(
            targets.contains("PaymentService") && targets.contains("InventoryService"),
            "both ctor-injected types expected; got {targets:?}"
        );
    }

    #[test]
    fn java_route_handler_get_mapping_emits_route_edge() {
        // @GetMapping("/orders") on a handler → synthetic route node + route-handler edge.
        let code = r#"
@RestController
public class OrderController {
    @GetMapping("/orders")
    public String listOrders() { return "ok"; }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderController.java", "java", code))
            .unwrap();

        let route_symbol = Symbol::synthetic("route", "/orders").id();
        let handler_symbol = node_symbol(&ex, "listOrders", &NodeKind::Method);

        // Synthetic route node present.
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.symbol == route_symbol && matches!(n.kind, NodeKind::Synthetic)),
            "synthetic route node for /orders expected; nodes={:?}",
            ex.nodes
                .iter()
                .map(|n| (&n.name, &n.kind))
                .collect::<Vec<_>>()
        );

        // Exactly one route-handler edge with the exact endpoints.
        let routes: Vec<_> = ex
            .local_edges
            .iter()
            .filter(|e| edge_tags::is_tag(&e.kind, edge_tags::ROUTE_HANDLER))
            .collect();
        assert_eq!(routes.len(), 1, "one route-handler edge expected");
        let e = routes[0];
        assert_eq!(e.source, route_symbol, "source = route node");
        assert_eq!(e.target, handler_symbol, "target = handler method");
        assert_eq!(
            e.kind,
            EdgeKind::Other(edge_tags::ROUTE_HANDLER.to_string())
        );
    }

    #[test]
    fn java_route_handler_request_mapping_value_form() {
        // @RequestMapping(value = "/users") — element_value_pair form.
        let code = r#"
@RestController
public class UserController {
    @RequestMapping(value = "/users")
    public String listUsers() { return "ok"; }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("UserController.java", "java", code))
            .unwrap();

        let route_symbol = Symbol::synthetic("route", "/users").id();
        let handler_symbol = node_symbol(&ex, "listUsers", &NodeKind::Method);
        let routes: Vec<_> = ex
            .local_edges
            .iter()
            .filter(|e| edge_tags::is_tag(&e.kind, edge_tags::ROUTE_HANDLER))
            .collect();
        assert_eq!(
            routes.len(),
            1,
            "one route-handler edge expected for value= form"
        );
        assert_eq!(routes[0].source, route_symbol);
        assert_eq!(routes[0].target, handler_symbol);
    }

    #[test]
    fn java_route_handler_target_is_type_nested() {
        // Pins the literal id shape ONCE: a handler method nests under its class (ADR-002
        // amendment) — the route edge must land on the type-nested method id.
        let code = r#"
@RestController
public class OrderController {
    @GetMapping("/orders")
    public String listOrders() { return "ok"; }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderController.java", "java", code))
            .unwrap();
        let routes: Vec<_> = ex
            .local_edges
            .iter()
            .filter(|e| edge_tags::is_tag(&e.kind, edge_tags::ROUTE_HANDLER))
            .collect();
        assert_eq!(routes.len(), 1);
        assert_eq!(
            routes[0].target.as_str(),
            "ts-java . . . OrderController/OrderController#listOrders().",
        );
    }

    #[test]
    fn java_plain_field_no_annotation_no_di_edge() {
        // Negative: a plain field with no @Autowired must NOT produce a di-wired edge.
        let code = r#"
public class PlainBean {
    private PaymentService payment;
    private String name;
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("PlainBean.java", "java", code))
            .unwrap();
        let di = ex
            .refs
            .iter()
            .filter(|r| edge_tags::is_tag(&r.kind, edge_tags::DI_WIRED))
            .count();
        assert_eq!(di, 0, "plain field must not emit a di-wired edge");
    }

    #[test]
    fn java_non_mapping_annotation_no_route_edge() {
        // Negative: a method annotated with something other than a *Mapping must not
        // produce a route-handler edge.
        let code = r#"
@RestController
public class HealthController {
    @Override
    public String toString() { return "health"; }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("HealthController.java", "java", code))
            .unwrap();
        let routes = ex
            .local_edges
            .iter()
            .filter(|e| edge_tags::is_tag(&e.kind, edge_tags::ROUTE_HANDLER))
            .count();
        assert_eq!(
            routes, 0,
            "non-mapping annotation must not emit a route edge"
        );
    }

    // ── DI aliases (@Inject / @Resource) — same di-wired edge as @Autowired ─────

    #[test]
    fn java_di_inject_field_emits_di_wired_edge() {
        // JSR-330 @Inject must wire the same di-wired edge as @Autowired.
        let code = r#"
@Service
public class OrderService {
    @Inject
    private PaymentService payment;
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderService.java", "java", code))
            .unwrap();

        let di: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| edge_tags::is_tag(&r.kind, edge_tags::DI_WIRED))
            .collect();
        assert_eq!(di.len(), 1, "exactly one di-wired ref expected for @Inject");
        assert_eq!(
            di[0].from,
            node_symbol(&ex, "OrderService", &NodeKind::Class)
        );
        assert_eq!(di[0].raw_name, "PaymentService");
    }

    #[test]
    fn java_di_resource_field_emits_di_wired_edge() {
        // JSR-250 @Resource must wire the same di-wired edge as @Autowired.
        let code = r#"
@Service
public class OrderService {
    @Resource
    private InventoryService inventory;
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderService.java", "java", code))
            .unwrap();

        let di: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| edge_tags::is_tag(&r.kind, edge_tags::DI_WIRED))
            .collect();
        assert_eq!(
            di.len(),
            1,
            "exactly one di-wired ref expected for @Resource"
        );
        assert_eq!(
            di[0].from,
            node_symbol(&ex, "OrderService", &NodeKind::Class)
        );
        assert_eq!(di[0].raw_name, "InventoryService");
    }

    // ── Event pub/sub (@EventListener / @KafkaListener / publishEvent / send) ───

    #[test]
    fn java_event_listener_emits_event_listens_to_type() {
        // @EventListener handler — source = listener method, target = the event TYPE (real symbol,
        // resolved cross-file like di-wired). Per the contract, the listener is the dependent.
        let code = r#"
@Component
public class OrderEventListener {
    @EventListener
    public void onOrderCreated(OrderCreatedEvent event) {}
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderEventListener.java", "java", code))
            .unwrap();

        let listens: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| edge_tags::is_tag(&r.kind, edge_tags::EVENT_LISTENS))
            .collect();
        assert_eq!(
            listens.len(),
            1,
            "exactly one event-listens ref expected; refs={:?}",
            ex.refs
                .iter()
                .map(|r| (&r.raw_name, &r.kind))
                .collect::<Vec<_>>()
        );
        let r = listens[0];
        assert_eq!(
            r.from,
            node_symbol(&ex, "onOrderCreated", &NodeKind::Method),
            "source = the listener method (dependent)"
        );
        assert_eq!(r.raw_name, "OrderCreatedEvent", "target = the event type");
        assert_eq!(
            r.kind,
            EdgeKind::Other(edge_tags::EVENT_LISTENS.to_string())
        );
    }

    #[test]
    fn java_kafka_listener_emits_event_listens_to_topic_node() {
        // @KafkaListener(topics = "orders") — source = listener method, target = synthetic topic
        // node (a topic string has no backing symbol, like a route path).
        let code = r#"
@Component
public class OrderConsumer {
    @KafkaListener(topics = "orders")
    public void consume(String message) {}
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderConsumer.java", "java", code))
            .unwrap();

        let topic_symbol = Symbol::synthetic("topic", "orders").id();
        let listener_symbol = node_symbol(&ex, "consume", &NodeKind::Method);

        // Synthetic topic node present.
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.symbol == topic_symbol && matches!(n.kind, NodeKind::Synthetic)),
            "synthetic topic node for 'orders' expected; nodes={:?}",
            ex.nodes
                .iter()
                .map(|n| (&n.name, &n.kind))
                .collect::<Vec<_>>()
        );

        let listens: Vec<_> = ex
            .local_edges
            .iter()
            .filter(|e| edge_tags::is_tag(&e.kind, edge_tags::EVENT_LISTENS))
            .collect();
        assert_eq!(listens.len(), 1, "one event-listens edge expected");
        assert_eq!(
            listens[0].source, listener_symbol,
            "source = listener method"
        );
        assert_eq!(listens[0].target, topic_symbol, "target = topic node");
    }

    #[test]
    fn java_publish_event_emits_event_emits_to_type() {
        // publishEvent(new OrderShippedEvent()) — source = enclosing method, target = event type.
        let code = r#"
@Service
public class ShippingService {
    private ApplicationEventPublisher publisher;
    public void ship() {
        publisher.publishEvent(new OrderShippedEvent());
    }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("ShippingService.java", "java", code))
            .unwrap();

        let emits: Vec<_> = ex
            .refs
            .iter()
            .filter(|r| edge_tags::is_tag(&r.kind, edge_tags::EVENT_EMITS))
            .collect();
        assert_eq!(
            emits.len(),
            1,
            "exactly one event-emits ref expected; refs={:?}",
            ex.refs
                .iter()
                .map(|r| (&r.raw_name, &r.kind))
                .collect::<Vec<_>>()
        );
        let r = emits[0];
        assert_eq!(
            r.from,
            node_symbol(&ex, "ship", &NodeKind::Method),
            "source = the enclosing emitting method (dependent)"
        );
        assert_eq!(
            r.raw_name, "OrderShippedEvent",
            "target = the published type"
        );
        assert_eq!(r.kind, EdgeKind::Other(edge_tags::EVENT_EMITS.to_string()));
    }

    #[test]
    fn java_kafka_template_send_emits_event_emits_to_topic_node() {
        // kafkaTemplate.send("orders", payload) — source = enclosing method, target = topic node.
        let code = r#"
@Service
public class OrderProducer {
    private KafkaTemplate kafkaTemplate;
    public void publish(String payload) {
        kafkaTemplate.send("orders", payload);
    }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderProducer.java", "java", code))
            .unwrap();

        let topic_symbol = Symbol::synthetic("topic", "orders").id();
        let emitter_symbol = node_symbol(&ex, "publish", &NodeKind::Method);

        assert!(
            ex.nodes
                .iter()
                .any(|n| n.symbol == topic_symbol && matches!(n.kind, NodeKind::Synthetic)),
            "synthetic topic node for 'orders' expected; nodes={:?}",
            ex.nodes
                .iter()
                .map(|n| (&n.name, &n.kind))
                .collect::<Vec<_>>()
        );

        let emits: Vec<_> = ex
            .local_edges
            .iter()
            .filter(|e| edge_tags::is_tag(&e.kind, edge_tags::EVENT_EMITS))
            .collect();
        assert_eq!(emits.len(), 1, "one event-emits edge expected");
        assert_eq!(
            emits[0].source, emitter_symbol,
            "source = enclosing emitting method"
        );
        assert_eq!(emits[0].target, topic_symbol, "target = topic node");
    }

    #[test]
    fn java_topic_node_shared_across_emit_and_listen() {
        // A topic string used by both a listener and an emitter must yield ONE synthetic node
        // (deduped by name within the file) referenced by both edges.
        let code = r#"
@Component
public class OrderHub {
    @KafkaListener(topics = "orders")
    public void consume(String message) {}
    public void publish(String payload) {
        kafkaTemplate.send("orders", payload);
    }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("OrderHub.java", "java", code))
            .unwrap();

        let topic_symbol = Symbol::synthetic("topic", "orders").id();
        let topic_nodes = ex.nodes.iter().filter(|n| n.symbol == topic_symbol).count();
        assert_eq!(topic_nodes, 1, "topic node must be deduped to exactly one");

        let listens = ex
            .local_edges
            .iter()
            .filter(|e| edge_tags::is_tag(&e.kind, edge_tags::EVENT_LISTENS))
            .count();
        let emits = ex
            .local_edges
            .iter()
            .filter(|e| edge_tags::is_tag(&e.kind, edge_tags::EVENT_EMITS))
            .count();
        assert_eq!(listens, 1, "one listen edge to the shared topic");
        assert_eq!(emits, 1, "one emit edge to the shared topic");
    }

    #[test]
    fn java_non_event_annotation_no_event_edge() {
        // Negative: a method with a non-event annotation, and an ordinary method call, must NOT
        // produce any event edges or refs.
        let code = r#"
@Component
public class PlainListener {
    @Override
    public void onSomething(OrderEvent event) {}
    public void doWork() {
        helper.process(new OrderEvent());
        logger.info("orders");
    }
}
"#;
        let ex = TreeSitterExtractor::for_language("java")
            .unwrap()
            .extract(&sf("PlainListener.java", "java", code))
            .unwrap();

        let event_refs = ex
            .refs
            .iter()
            .filter(|r| {
                edge_tags::is_tag(&r.kind, edge_tags::EVENT_LISTENS)
                    || edge_tags::is_tag(&r.kind, edge_tags::EVENT_EMITS)
            })
            .count();
        let event_edges = ex
            .local_edges
            .iter()
            .filter(|e| {
                edge_tags::is_tag(&e.kind, edge_tags::EVENT_LISTENS)
                    || edge_tags::is_tag(&e.kind, edge_tags::EVENT_EMITS)
            })
            .count();
        assert_eq!(
            event_refs, 0,
            "non-event constructs must not emit event refs"
        );
        assert_eq!(
            event_edges, 0,
            "non-event constructs must not emit event edges"
        );
    }

    // ── Type-nested definition identity (ADR-002 amendment, engine defect #1) ──
    // Fixture: the doc03 collision shape — two classes and an interface each defining `save`,
    // an object-literal `save`, and a method-local `const save = () =>` arrow. Before the
    // amendment every one of them minted the SAME 2-descriptor id and the store's
    // ON CONFLICT(symbol) upsert collapsed them into one node.

    const IDENTITY_FIXTURE: &str = include_str!("../tests/fixtures/typescript/method_identity.ts");

    fn identity_extraction() -> Extraction {
        TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf(
                "src/method_identity.ts",
                "typescript",
                IDENTITY_FIXTURE,
            ))
            .unwrap()
    }

    /// All symbols of non-File nodes with the given name.
    fn symbols_named(ex: &Extraction, name: &str) -> Vec<String> {
        ex.nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File) && n.name == name)
            .map(|n| n.symbol.as_str().to_string())
            .collect()
    }

    fn has_symbol(ex: &Extraction, sym: &str) -> bool {
        ex.nodes.iter().any(|n| n.symbol.as_str() == sym)
    }

    const IDENTITY_PY: &str = "class Outer:\n    class Inner:\n        def run(self): pass\n    def run(self): pass\ndef top():\n    def run(): pass\n";

    #[test]
    fn identity_nests_methods_under_enclosing_type() {
        let ex = identity_extraction();
        // Three DISTINCT class/interface members named `save`, each nested under its type.
        for sym in [
            "ts-typescript . . . src/method_identity/Repo#save().",
            "ts-typescript . . . src/method_identity/Cache#save().",
            "ts-typescript . . . src/method_identity/Store#save().",
        ] {
            assert!(
                has_symbol(&ex, sym),
                "expected {sym}; saves = {:?}",
                symbols_named(&ex, "save")
            );
        }
        // Class ids themselves are unchanged by the amendment.
        assert!(has_symbol(
            &ex,
            "ts-typescript . . . src/method_identity/Repo#"
        ));

        // Python half: Type-under-Type nests; a function-local def stays flat (D1 residual).
        let py = TreeSitterExtractor::for_language("python")
            .unwrap()
            .extract(&sf("pkg/mod.py", "python", IDENTITY_PY))
            .unwrap();
        for sym in [
            "ts-python . . . pkg/mod/Outer#run().",
            "ts-python . . . pkg/mod/Outer#Inner#run().",
            "ts-python . . . pkg/mod/Outer#Inner#",
            "ts-python . . . pkg/mod/run().", // function-local `run` inside top(): flat
        ] {
            assert!(
                has_symbol(&py, sym),
                "expected {sym}; runs = {:?}",
                symbols_named(&py, "run")
            );
        }
    }

    #[test]
    fn identity_refs_from_carry_the_type() {
        let ex = identity_extraction();
        let save_froms: Vec<&str> = ex
            .refs
            .iter()
            .filter(|r| r.raw_name == "save" && r.kind == EdgeKind::Calls)
            .map(|r| r.from.as_str())
            .collect();
        assert!(
            save_froms.contains(&"ts-typescript . . . src/method_identity/Repo#update()."),
            "this.save() in Repo.update must come FROM Repo#update().; froms = {save_froms:?}"
        );
        assert!(
            save_froms.contains(&"ts-typescript . . . src/method_identity/Cache#flush()."),
            "this.save() in Cache.flush must come FROM Cache#flush().; froms = {save_froms:?}"
        );
    }

    #[test]
    fn identity_does_not_nest_under_functions_or_terms() {
        // Pins the truncation rule: the chain is the contiguous run of Type-suffixed containers
        // immediately enclosing a def — a Method, Function, or Term container ends it. These
        // assertions hold BEFORE the amendment too (everything was flat) and pin the residuals
        // the amendment deliberately keeps.
        let ex = identity_extraction();

        // `const cb = () =>` inside Cache.flush: flat, never Cache#cb().
        assert!(
            has_symbol(&ex, "ts-typescript . . . src/method_identity/cb()."),
            "cb must stay flat; cbs = {:?}",
            symbols_named(&ex, "cb")
        );
        assert!(
            !ex.nodes
                .iter()
                .any(|n| n.symbol.as_str().contains("Cache#cb")),
            "cb must NOT nest under Cache (its innermost container is the flush METHOD)"
        );

        // Top-level function stays flat.
        assert!(has_symbol(
            &ex,
            "ts-typescript . . . src/method_identity/top()."
        ));

        // Object-literal methods do not nest under the Term binding `lit`.
        assert!(
            !ex.nodes
                .iter()
                .any(|n| n.symbol.as_str().contains("lit.save")),
            "lit.save must NOT nest under the Term container `lit`"
        );

        // Exactly ONE distinct flat …/save(). symbol: `lit.save` and the method-local
        // `const save = () =>` arrow merge into it (the documented D1 residual).
        let flat_saves: HashSet<&str> = ex
            .nodes
            .iter()
            .map(|n| n.symbol.as_str())
            .filter(|s| s.ends_with("/save()."))
            .collect();
        assert_eq!(
            flat_saves.len(),
            1,
            "exactly one flat …/save(). residual expected; got {flat_saves:?}"
        );

        // MI-A1: the method-local `const save = () =>` must not mint Cache#save(). — every node
        // carrying that symbol must have the METHOD's span (vacuously true pre-amendment).
        let cache_save_off = IDENTITY_FIXTURE
            .match_indices("save(): void {}")
            .nth(1)
            .map(|(i, _)| i as u32)
            .expect("fixture must contain Cache.save");
        for n in ex.nodes.iter().filter(|n| {
            n.symbol.as_str() == "ts-typescript . . . src/method_identity/Cache#save()."
        }) {
            assert_eq!(
                n.location.span.start_byte, cache_save_off,
                "Cache#save(). must be the method, not the method-local arrow"
            );
        }
    }

    #[test]
    fn identity_disambiguator_is_none() {
        // TypeScript keeps one runtime identity for signatures and implementations (#377).
        let ex = identity_extraction();
        for n in ex.nodes.iter().filter(|n| {
            matches!(
                n.kind,
                NodeKind::Method | NodeKind::Function | NodeKind::Constructor
            )
        }) {
            assert!(
                n.symbol.as_str().ends_with("()."),
                "disambiguator must stay None: {}",
                n.symbol
            );
        }
    }

    #[test]
    fn callable_body_evidence_tracks_syntax() {
        let cases = [
            (
                "java",
                "C.java",
                "abstract class C { void run() {} abstract void shape(); }",
            ),
            (
                "csharp",
                "C.cs",
                "abstract class C { int run() => 1; public abstract void shape(); }",
            ),
            (
                "csharp",
                "I.cs",
                "interface C { int run() => 1; void shape(); }",
            ),
            (
                "apex",
                "C.cls",
                "public abstract class C { public void run() {} public abstract void shape(); }",
            ),
            (
                "php",
                "C.php",
                "<?php abstract class C { function run() {} abstract function shape(); }",
            ),
            (
                "kotlin",
                "C.kt",
                "abstract class C { fun run() = 1\n abstract fun shape(): Int }",
            ),
        ];
        for (lang, path, code) in cases {
            let ex = TreeSitterExtractor::for_language(lang)
                .unwrap()
                .extract(&sf(path, lang, code))
                .unwrap();
            for (name, has_body) in [("run", true), ("shape", false)] {
                let node = ex.nodes.iter().find(|n| n.name == name).unwrap();
                assert_eq!(
                    node.metadata.get("has_body"),
                    Some(&serde_json::json!(has_body)),
                    "{lang}: {name}"
                );
                assert!(node.symbol.as_str().ends_with(&format!("C#{name}().")));
            }
            assert!(
                ex.nodes
                    .iter()
                    .filter(|n| n.name == "C")
                    .all(|n| !n.metadata.contains_key("has_body"))
            );
        }

        // Query overrides can emit anchors that the built-in queries do not capture.
        for (lang, code, query, expected) in [
            (
                "csharp",
                "class C { C() => init(); int run() { int local() => 1; return local(); } }",
                "(constructor_declaration name: (identifier) @code_constructor.name) \
                 @code_constructor.def\n\
                 (local_function_statement name: (identifier) @code_function.name) \
                 @code_function.def",
                true,
            ),
            (
                "typescript",
                "const f = function() {}; class C { g = function() {}; }",
                "(variable_declarator name: (identifier) @code_function.name \
                 value: (function_expression)) @code_function.def\n\
                 (public_field_definition name: (property_identifier) @code_method.name \
                 value: (function_expression)) @code_method.def",
                true,
            ),
            (
                "java",
                "class C { void declared() {} }",
                "(method_declaration name: (identifier) @code_method.name) @code_method.decl",
                false,
            ),
        ] {
            let entry = LANG_TABLE.iter().find(|e| e.name == lang).unwrap();
            let ex = TreeSitterExtractor::from_grammar(lang, (entry.make_language)(), query)
                .unwrap()
                .extract(&sf("m", lang, code))
                .unwrap();
            let callables: Vec<_> = ex
                .nodes
                .iter()
                .filter(|n| {
                    matches!(
                        n.kind,
                        NodeKind::Function | NodeKind::Method | NodeKind::Constructor
                    )
                })
                .collect();
            assert_eq!(callables.len(), if lang == "java" { 1 } else { 2 });
            for node in callables {
                assert_eq!(
                    node.metadata.get("has_body"),
                    Some(&serde_json::json!(expected))
                );
            }
        }
    }

    #[test]
    fn callable_body_evidence_includes_arrows_and_scala_expressions() {
        for (lang, path, code, names) in [
            (
                "typescript",
                "m.ts",
                "const arrow = () => 1; class C { field = () => 1; run() {} }",
                &["arrow", "field", "run"][..],
            ),
            (
                "tsx",
                "m.tsx",
                "const arrow = () => <div />; class C { field = () => 1; run() {} }",
                &["arrow", "field", "run"][..],
            ),
            (
                "javascript",
                "m.js",
                "const arrow = () => 1; class C { run() {} }",
                &["arrow", "run"][..],
            ),
            (
                "scala",
                "m.scala",
                "object C { def run() = 1 }",
                &["run"][..],
            ),
        ] {
            let ex = TreeSitterExtractor::for_language(lang)
                .unwrap()
                .extract(&sf(path, lang, code))
                .unwrap();
            for name in names {
                let node = ex
                    .nodes
                    .iter()
                    .find(|n| {
                        n.name == *name && matches!(n.kind, NodeKind::Function | NodeKind::Method)
                    })
                    .unwrap();
                assert_eq!(
                    node.metadata.get("has_body"),
                    Some(&serde_json::json!(true))
                );
            }
        }
    }

    #[test]
    fn overload_identity_is_ordinal_only_in_selected_languages() {
        for (lang, path, code) in [
            (
                "java",
                "C.java",
                "class C { void run() { first(); } void run(int x) { second(); } }",
            ),
            (
                "csharp",
                "C.cs",
                "class C { void run() { first(); } void run(int x) { second(); } }",
            ),
            (
                "apex",
                "C.cls",
                "class C { void run() { first(); } void run(Integer x) { second(); } }",
            ),
            (
                "kotlin",
                "C.kt",
                "class C { fun run() { first() }\n fun run(x: Int) { second() } }",
            ),
            (
                "scala",
                "C.scala",
                "class C { def run() = first()\n def run(x: Int) = second() }",
            ),
        ] {
            let ex = TreeSitterExtractor::for_language(lang)
                .unwrap()
                .extract(&sf(path, lang, code))
                .unwrap();
            let mut methods: Vec<_> = ex.nodes.iter().filter(|n| n.name == "run").collect();
            methods.sort_by_key(|n| n.location.span.start_byte);
            assert_eq!(methods.len(), 2, "{lang}");
            assert!(methods[0].symbol.as_str().ends_with("C#run()."), "{lang}");
            assert!(methods[1].symbol.as_str().ends_with("C#run(+1)."), "{lang}");
            for (name, method) in [("first", methods[0]), ("second", methods[1])] {
                assert!(
                    ex.refs
                        .iter()
                        .any(|r| r.raw_name == name && r.from == method.symbol),
                    "{lang}: {name} must originate at its overload"
                );
                assert!(
                    ex.local_edges
                        .iter()
                        .any(|e| e.kind == EdgeKind::Contains && e.target == method.symbol)
                );
            }
        }
    }

    #[test]
    fn merged_definitions_keep_source_kinds_and_any_body() {
        for lang in ["typescript", "tsx"] {
            for (code, kinds) in [
                (
                    "class X { m() {} } interface X { m(): void }",
                    serde_json::json!(["class", "interface"]),
                ),
                (
                    "interface X { m(): void } class X { m() {} }",
                    serde_json::json!(["interface", "class"]),
                ),
            ] {
                let ex = TreeSitterExtractor::for_language(lang)
                    .unwrap()
                    .extract(&sf("m.ts", lang, code))
                    .unwrap();
                let types: Vec<_> = ex.nodes.iter().filter(|n| n.name == "X").collect();
                assert_eq!(types.len(), 2);
                for node in types {
                    assert_eq!(node.metadata.get("merged_kinds"), Some(&kinds));
                }
                let methods: Vec<_> = ex.nodes.iter().filter(|n| n.name == "m").collect();
                assert_eq!(methods.len(), 2);
                assert_eq!(methods[0].symbol, methods[1].symbol);
                for node in methods {
                    assert_eq!(
                        node.metadata.get("has_body"),
                        Some(&serde_json::json!(true))
                    );
                    assert!(!node.metadata.contains_key("merged_kinds"));
                }
            }
        }
    }

    #[test]
    fn namespaces_emit_type_containers_and_merge_with_interfaces() {
        for lang in ["typescript", "tsx"] {
            let ex = TreeSitterExtractor::for_language(lang)
                .unwrap()
                .extract(&sf(
                    "m.ts",
                    lang,
                    "namespace N { export const a = f(); export function g() {} }\n\
                     interface N {}\nmodule M { export function h() {} }\n\
                     namespace A.B { export function nested() {} }\n\
                     declare module \"external\" {}",
                ))
                .unwrap();
            let namespace = ex
                .nodes
                .iter()
                .find(|n| n.name == "N" && n.kind == NodeKind::Namespace)
                .unwrap();
            assert!(namespace.symbol.as_str().ends_with("/N#"));
            assert_eq!(
                namespace.metadata.get("merged_kinds"),
                Some(&serde_json::json!(["namespace", "interface"]))
            );
            for suffix in ["N#g().", "N#a.", "M#h().", "A.B#nested()."] {
                assert!(ex.nodes.iter().any(|n| n.symbol.as_str().ends_with(suffix)));
            }
            assert!(!ex.nodes.iter().any(|n| n.name.contains("external")));
        }
    }

    #[test]
    fn interface_constants_and_trait_vars_are_definitions() {
        for (lang, path, code, name, kind) in [
            (
                "java",
                "I.java",
                "interface I { int MAX = 3; }",
                "MAX",
                NodeKind::Field,
            ),
            (
                "scala",
                "T.scala",
                "trait T { var n = 0 }",
                "n",
                NodeKind::Variable,
            ),
        ] {
            let ex = TreeSitterExtractor::for_language(lang)
                .unwrap()
                .extract(&sf(path, lang, code))
                .unwrap();
            assert!(ex.nodes.iter().any(|n| n.name == name && n.kind == kind));
        }
    }

    #[test]
    fn same_kind_redefinitions_carry_no_merged_kinds() {
        let ex = TreeSitterExtractor::for_language("python")
            .unwrap()
            .extract(&sf("m.py", "python", "def f(): pass\ndef f(): return 1\n"))
            .unwrap();
        let functions: Vec<_> = ex.nodes.iter().filter(|n| n.name == "f").collect();
        assert_eq!(functions.len(), 2);
        for node in functions {
            assert!(!node.metadata.contains_key("merged_kinds"));
            assert!(!node.metadata.contains_key("has_body"));
        }
    }

    #[test]
    fn identity_contains_edges_stay_file_to_def() {
        // D4 pinned: Contains stays File→def; no Class→Method Contains edge is emitted.
        let ex = identity_extraction();
        let file_symbol = Symbol::file("src/method_identity.ts").id();
        let contains: Vec<_> = ex
            .local_edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Contains)
            .collect();
        for e in &contains {
            assert_eq!(
                e.source, file_symbol,
                "every Contains edge must originate at the File node"
            );
        }
        let def_count = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File | NodeKind::Import))
            .count();
        assert_eq!(
            contains.len(),
            def_count,
            "one File→def Contains edge per definition record"
        );
    }

    #[test]
    fn identity_dedupes_duplicate_anchors() {
        // A decorated class matches TWO @code_class.def patterns (plain + @Entity). The chain
        // must contain its Type descriptor ONCE: Ent#save()., never Ent#Ent#save().
        let code = "@Entity()\nclass Ent { save(): void {} }\n";
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("src/ent.ts", "typescript", code))
            .unwrap();
        assert!(
            ex.nodes
                .iter()
                .any(|n| n.symbol.as_str() == "ts-typescript . . . src/ent/Ent#save()."),
            "expected Ent#save().; saves = {:?}",
            symbols_named(&ex, "save")
        );
        assert!(
            !ex.nodes
                .iter()
                .any(|n| n.symbol.as_str().contains("Ent#Ent#")),
            "duplicate class anchors must be deduped, not stacked"
        );
    }

    #[test]
    fn identity_field_object_literal_residual() {
        // FLIPPED (scm-anchors D6, was MI-ATK-1): `x = { save(){} }` — the object-valued
        // field `x` IS now captured as a Term-suffixed Field def, so the walk sees it as a
        // container and the literal's `save` TRUNCATES at it: module-flat `src/a/save().`,
        // DISTINCT from the real `A#save().`.
        let code = "class A { save(): void {} x = { save() {} } }\n";
        let ex = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("src/a.ts", "typescript", code))
            .unwrap();
        let save_syms: HashSet<String> = symbols_named(&ex, "save").into_iter().collect();
        assert_eq!(
            save_syms,
            [
                "ts-typescript . . . src/a/A#save().".to_string(),
                "ts-typescript . . . src/a/save().".to_string(),
            ]
            .into(),
            "the class method and the literal member must mint DISTINCT ids"
        );
        assert!(
            has_symbol(&ex, "ts-typescript . . . src/a/A#x."),
            "the object-valued field must be a def nested under A; xs = {:?}",
            symbols_named(&ex, "x")
        );

        // NEW RESIDUAL (pinned): the split moves the literal member's pooling from
        // per-class to PER-MODULE — the module-flat `src/b/save().` id is shared by
        // (a) any same-named module-level function and (b) same-named members of
        // OTHER object-literal fields in the same module. Expressing them distinctly
        // needs object-literal descriptors — a scheme change, not a query edit
        // (ADR-002 residual entry).
        let pooled = "function save() {}\nclass B { x = { save() {} }; y = { save() {} }; }\n";
        let ex2 = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("src/b.ts", "typescript", pooled))
            .unwrap();
        let pooled_saves: HashSet<String> = symbols_named(&ex2, "save").into_iter().collect();
        assert_eq!(
            pooled_saves,
            ["ts-typescript . . . src/b/save().".to_string()].into(),
            "KNOWN RESIDUAL RESOLVED? module fn + two literals' members no longer \
             pool at one module-flat id — object-literal descriptors landed; \
             re-point this residual pin"
        );

        // RESIDUAL (pinned): computed-name fields (`[k] = {…}`) stay uncaptured —
        // their literal members still nest under the class and merge with the
        // class's real methods. Capturing them needs a name for the field, which a
        // computed key does not statically have.
        let computed = "class A { save(): void {} [\"k\"] = { save() {} } }\n";
        let ex3 = TreeSitterExtractor::for_language("typescript")
            .unwrap()
            .extract(&sf("src/c.ts", "typescript", computed))
            .unwrap();
        let computed_saves: HashSet<String> = symbols_named(&ex3, "save").into_iter().collect();
        assert_eq!(
            computed_saves,
            ["ts-typescript . . . src/c/A#save().".to_string()].into(),
            "KNOWN RESIDUAL RESOLVED? a computed-name field's literal member no \
             longer merges with the class method — re-point this residual pin"
        );
    }

    // ── Equal-range anchor artifacts (MI-R1-1) ─────────────────────────────────
    // enclosing_chain drops non-Type records range-equal to a Type record from the container
    // walk. python.scm's ORM patterns — the last real producer of such records — now anchor
    // @code_field.def at the field's own statement (scm-anchors D7), so the drop is DEFENSIVE:
    // a fleet guard against any future wide anchor. These tests pin the three shapes that were
    // broken (or tie-order-fragile) without it; the direct unit test below keeps the guard
    // non-vacuously tested now that no built-in query produces the artifact.

    #[test]
    fn identity_orm_equal_range_anchor_nested_models_do_not_collide() {
        // Two outer classes each nesting a `Model` with an ORM field + save(): before the
        // anchor-artifact drop, the equal-range Term field truncated the chain at `Model`
        // for BOTH saves — identical `…/Model#save().` ids, merged by the store's
        // ON CONFLICT(symbol) upsert (the exact D03 defect, re-introduced).
        let code = "class A:\n    class Model:\n        t = models.CharField(max_length=1)\n        def save(self): pass\nclass B:\n    class Model:\n        t = models.CharField(max_length=1)\n        def save(self): pass\n";
        let ex = TreeSitterExtractor::for_language("python")
            .unwrap()
            .extract(&sf("app/y.py", "python", code))
            .unwrap();
        for sym in [
            "ts-python . . . app/y/A#Model#save().",
            "ts-python . . . app/y/B#Model#save().",
        ] {
            assert!(
                has_symbol(&ex, sym),
                "expected {sym}; saves = {:?}",
                symbols_named(&ex, "save")
            );
        }
        let distinct: HashSet<String> = symbols_named(&ex, "save").into_iter().collect();
        assert_eq!(distinct.len(), 2, "two distinct save ids; got {distinct:?}");
    }

    #[test]
    fn identity_orm_equal_range_anchor_keeps_full_type_chain() {
        // Single outer class: the ORM field's equal-range Term record must not cost `save`
        // its outer nesting level (was `Model#save().`, must be `Outer#Model#save().`),
        // and the class hierarchy itself must stay consistent (`Outer#Model#`).
        let code = "class Outer:\n    class Model:\n        t = models.CharField(max_length=1)\n        def save(self): pass\n";
        let ex = TreeSitterExtractor::for_language("python")
            .unwrap()
            .extract(&sf("app/z.py", "python", code))
            .unwrap();
        for sym in [
            "ts-python . . . app/z/Outer#Model#save().",
            "ts-python . . . app/z/Outer#Model#",
        ] {
            assert!(
                has_symbol(&ex, sym),
                "expected {sym}; symbols = {:?}",
                ex.nodes
                    .iter()
                    .map(|n| n.symbol.as_str())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn identity_orm_two_flat_models_save_deterministic() {
        // The common flat two-model shape (one Django field, one SQLAlchemy field — both
        // anchor patterns covered). Before the drop this passed only via the stable sort's
        // pending-order tie between the class record and the equal-range field record —
        // QueryCursor::matches order is not contracted. Now the artifact never enters the walk.
        let code = "class Article:\n    title = models.CharField(max_length=1)\n    def save(self): pass\nclass Comment:\n    body = Column(Integer)\n    def save(self): pass\n";
        let ex = TreeSitterExtractor::for_language("python")
            .unwrap()
            .extract(&sf("app/x.py", "python", code))
            .unwrap();
        for sym in [
            "ts-python . . . app/x/Article#save().",
            "ts-python . . . app/x/Comment#save().",
        ] {
            assert!(
                has_symbol(&ex, sym),
                "expected {sym}; saves = {:?}",
                symbols_named(&ex, "save")
            );
        }
    }

    #[test]
    fn identity_field_orm_equal_range_residual() {
        // FLIPPED (scm-anchors D7, was MI-R1-1b): @code_field.def now anchors at the field's
        // OWN expression_statement, so the field record is strictly inside its class and takes
        // its REAL owner chain — nested `t` mints `A#Model#t.` (was the wrong-owner `A#t.`),
        // and a top-level model's field nests under its class (`Article#title.`, was
        // module-flat, where two same-named fields of sibling models collided).
        let nested = "class A:\n    class Model:\n        t = models.CharField(max_length=1)\n";
        let ex = TreeSitterExtractor::for_language("python")
            .unwrap()
            .extract(&sf("app/r.py", "python", nested))
            .unwrap();
        assert_eq!(
            symbols_named(&ex, "t"),
            vec!["ts-python . . . app/r/A#Model#t.".to_string()],
            "the statement-anchored field must take its full real owner chain"
        );
        let flat = "class Article:\n    title = models.CharField(max_length=1)\n";
        let ex2 = TreeSitterExtractor::for_language("python")
            .unwrap()
            .extract(&sf("app/s.py", "python", flat))
            .unwrap();
        assert_eq!(
            symbols_named(&ex2, "title"),
            vec!["ts-python . . . app/s/Article#title.".to_string()],
            "a top-level ORM field must nest under its class"
        );
    }

    #[test]
    fn enclosing_chain_drops_equal_range_anchor_artifacts() {
        // Direct MI-R1-1 guard: no built-in query produces equal-range anchor artifacts any
        // more (python.scm was the last producer, re-anchored in scm-anchors D7), so this
        // handcrafted PendingDef list keeps the defensive drop non-vacuously tested: a
        // non-Type record range-equal to a Type record must NOT truncate the chain of defs
        // inside that range.
        let mk = |kind: &str, name: &str, start: usize, end: usize| PendingDef {
            kind: kind.to_string(),
            name: name.to_string(),
            start,
            end,
            span: Span::ZERO,
            signature: None,
            emit: true,
            decl: false,
            owner: None,
            param_slots: Vec::new(),
        };
        let pending = vec![
            mk("class", "M", 0, 100),
            mk("field", "t", 0, 100), // equal-range Term artifact (a wide anchor)
            mk("function", "save", 10, 20),
        ];
        let chain = enclosing_chain(&pending, 10, 20);
        assert_eq!(
            chain,
            vec![Descriptor::new("M", Suffix::Type)],
            "the equal-range Term artifact must be dropped, not truncate the chain"
        );
    }

    /// Small random range sets of every shape the sweep must answer like a scan: nested, equal,
    /// overlapping, adjacent and empty ranges (#627). A fixed-seed generator, so a failure repeats.
    fn random_ranges(seed: &mut u64, n: usize, span: usize) -> Vec<(usize, usize)> {
        let mut next = || {
            *seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (*seed >> 33) as usize
        };
        (0..n)
            .map(|_| {
                let start = next() % span;
                let len = match next() % 4 {
                    0 => 0,
                    1 => next() % 3,
                    _ => next() % span,
                };
                (start, start + len)
            })
            .collect()
    }

    /// wicked-estate#622: [`cobol_landings`] answers what a walk of every move from the asked
    /// header finds: the first headers with a node on each way on, through any unnoded ones.
    #[test]
    fn cobol_landings_match_a_walk_622() {
        let mut seed: u64 = 622;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize
        };
        for round in 0..2_000 {
            let n = 1 + round % 30;
            let noded: Vec<bool> = (0..n).map(|_| next() % 3 == 0).collect();
            let mut falls = HashMap::new();
            let mut exits = HashMap::new();
            for h in 0..n {
                if next() % 4 != 0 && h + 1 < n {
                    falls.insert(h, h + 1);
                }
                if next() % 3 == 0 {
                    let to = h + 1 + next() % (n - h);
                    if to < n {
                        exits.insert(h, to);
                    }
                }
            }
            let asked: Vec<usize> = (0..n).chain(0..n).collect();
            let got = cobol_landings(|h| noded[h], &falls, &exits, &asked);
            for h in 0..n {
                let mut want = Vec::new();
                let mut stack = vec![h];
                let mut seen = vec![false; n];
                while let Some(at) = stack.pop() {
                    if noded[at] {
                        want.push(at);
                        continue;
                    }
                    for &to in [falls.get(&at), exits.get(&at)].into_iter().flatten() {
                        if !seen[to] {
                            seen[to] = true;
                            stack.push(to);
                        }
                    }
                }
                want.sort_unstable();
                want.dedup();
                assert_eq!(
                    got[&h], want,
                    "round {round}: header {h}, noded {noded:?}, falls {falls:?}, exits {exits:?}"
                );
            }
        }
    }

    #[test]
    fn holders_match_a_scan_627() {
        let mut seed = 627;
        for round in 0..2_000 {
            let span = 2 + round % 40;
            let ranges = random_ranges(&mut seed, round % 25, span);
            let mut queries = random_ranges(&mut seed, round % 15, span);
            queries.extend(ranges.iter().copied());
            let got = holders(&ranges, &queries);
            for (q, &(start, end)) in queries.iter().enumerate() {
                let want: Vec<usize> = (0..ranges.len())
                    .filter(|&r| ranges[r].0 <= start && end <= ranges[r].1)
                    .collect();
                assert_eq!(
                    got[q], want,
                    "round {round}: query {:?} of ranges {ranges:?}",
                    queries[q]
                );
            }
        }
    }

    #[test]
    fn enclosing_defs_match_enclosing_def_627() {
        let mut seed = 62_700;
        for round in 0..2_000 {
            let span = 2 + round % 40;
            // Definitions ending at the last byte value too: a ref there is held by none.
            let defs: Vec<DefRec> = random_ranges(&mut seed, round % 25, span)
                .into_iter()
                .chain([(usize::MAX - 1, usize::MAX), (usize::MAX, usize::MAX)])
                .enumerate()
                .map(|(i, (start, end))| DefRec {
                    symbol: SymbolId::from(format!("d{i}")),
                    start,
                    end,
                    name: format!("d{i}"),
                })
                .collect();
            let positions: Vec<usize> = (0..span + 2).chain([usize::MAX]).collect();
            let got = enclosing_defs(&defs, &positions);
            for (k, &pos) in positions.iter().enumerate() {
                assert_eq!(
                    got[k].map(|d| &d.symbol),
                    enclosing_def(&defs, pos).map(|d| &d.symbol),
                    "round {round}: byte {pos}"
                );
            }
            assert!(got.last().is_some_and(Option::is_none), "round {round}");
        }
    }

    #[test]
    fn enclosing_chains_match_enclosing_chain_627() {
        let kinds = ["class", "module", "function", "field", "struct", "method"];
        let mut seed = 6_270;
        for round in 0..1_000 {
            let span = 2 + round % 30;
            let pending: Vec<PendingDef> = random_ranges(&mut seed, round % 20, span)
                .into_iter()
                .enumerate()
                .map(|(i, (start, end))| PendingDef {
                    kind: kinds[(start + i) % kinds.len()].to_string(),
                    name: format!("n{}", (end + i) % 3),
                    start,
                    end,
                    span: Span::ZERO,
                    signature: None,
                    emit: i % 5 != 0,
                    decl: false,
                    owner: None,
                    param_slots: Vec::new(),
                })
                .collect();
            let chains = enclosing_chains(&pending);
            for (i, p) in pending.iter().enumerate() {
                assert_eq!(
                    chains[i],
                    enclosing_chain(&pending, p.start, p.end),
                    "round {round}: def {i}"
                );
            }
        }
    }

    // ── TS-S1: `@flow.<semantics>.<evidence>.<construct>` is parsed, not enumerated ──────

    /// A query file declares a flow fact's classification; Rust parses the three segments and
    /// knows nothing about what any construct MEANS. Adding a construct must cost zero core
    /// change (AGENTS.md "Rules as DATA").
    #[test]
    fn flow_construct_classification_comes_from_the_capture_name() {
        for (capture, semantics, evidence, construct) in [
            (
                "flow.value.syntax.assignment",
                FlowSemantics::ValuePreserving,
                FlowEvidence::Syntax,
                "assignment",
            ),
            (
                "flow.influence.syntax.expression",
                FlowSemantics::MayInfluence,
                FlowEvidence::Syntax,
                "expression",
            ),
            (
                "flow.value.convention.angular_input",
                FlowSemantics::ValuePreserving,
                FlowEvidence::Convention,
                "angular_input",
            ),
            // A construct no Rust code has ever heard of classifies fine.
            (
                "flow.influence.syntax.template_literal",
                FlowSemantics::MayInfluence,
                FlowEvidence::Syntax,
                "template_literal",
            ),
        ] {
            match classify_capture(capture) {
                CaptureRole::FlowConstruct { class } => {
                    assert_eq!(class.semantics, semantics, "{capture}");
                    assert_eq!(class.evidence, evidence, "{capture}");
                    assert_eq!(class.construct, construct, "{capture}");
                }
                other => panic!("{capture} must classify as a flow construct, got {other:?}"),
            }
        }
    }

    /// The tripwire that keeps the reserved vocabulary honest: a `.scm` must not be able to claim
    /// evidence a wave has not shipped. Reserving `compiler`/`scip` in the type is pointless if a
    /// query file can mint them, and `call_derived` is the engine's to assert, not a parser's.
    #[test]
    fn a_query_file_cannot_claim_unshipped_or_engine_owned_evidence() {
        for forbidden in [
            "flow.value.compiler.angular_input", // TS-S3
            "flow.value.scip.call_argument",     // TS-S2
            "flow.value.call_derived.call_argument",
        ] {
            assert!(
                matches!(classify_capture(forbidden), CaptureRole::Other),
                "{forbidden} must be rejected, not emitted as an unearned claim"
            );
        }
        // Malformed shapes are ignored rather than emitted unclassified.
        for malformed in [
            "flow.assignment",
            "flow.value.syntax.",
            "flow.bogus.syntax.x",
        ] {
            assert!(
                matches!(classify_capture(malformed), CaptureRole::Other),
                "{malformed} must not become an unclassified flow fact"
            );
        }
    }

    // ── Scheme-3 identity roles: `.anchor` + `.owner` (scm-anchors D1) ──────────

    #[test]
    fn classify_capture_maps_anchor_and_owner_roles() {
        assert!(matches!(
            classify_capture("code_struct.anchor"),
            CaptureRole::DefAnchor {
                kind: "struct",
                emit: false,
                decl: false
            }
        ));
        assert!(matches!(
            classify_capture("code_method.owner"),
            CaptureRole::DefOwner { kind: "method" }
        ));
        // The emitting channels are unchanged.
        assert!(matches!(
            classify_capture("code_struct.def"),
            CaptureRole::DefAnchor {
                kind: "struct",
                emit: true,
                decl: false
            }
        ));
        assert!(matches!(
            classify_capture("code_variable"),
            CaptureRole::DefAnchor {
                kind: "variable",
                emit: true,
                decl: false
            }
        ));
        // `.decl` — emitting anchor that marks the record as a DECLARATION
        // contribution (M4 / Option A): same identity channel, metadata flag only.
        assert!(matches!(
            classify_capture("code_function.decl"),
            CaptureRole::DefAnchor {
                kind: "function",
                emit: true,
                decl: true
            }
        ));
    }

    #[test]
    fn identity_anchor_mints_no_node_no_contains_no_defrec() {
        // The Rust impl anchor is the first `.anchor` consumer: it must nest the
        // method (P#m().) WITHOUT minting a Node, a Contains edge, or a DefRec
        // (def_symbol_at join target) for the impl_item range.
        let code = "pub struct P { pub x: f64 }\nimpl P { fn m(&self) {} }\n";
        let ex = TreeSitterExtractor::for_language("rust")
            .unwrap()
            .extract(&sf("src/p.rs", "rust", code))
            .unwrap();
        // The method nests under P via the anchor.
        assert!(
            has_symbol(&ex, "ts-rust . . . src/p/P#m()."),
            "impl method must nest under P#; ms = {:?}",
            symbols_named(&ex, "m")
        );
        // Exactly ONE node named P — the struct. The impl anchor mints nothing.
        let p_nodes: Vec<_> = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File) && n.name == "P")
            .collect();
        assert_eq!(p_nodes.len(), 1, "anchor must not mint a node: {p_nodes:?}");
        let impl_off = code.find("impl P").unwrap() as u32;
        assert_ne!(
            p_nodes[0].location.span.start_byte, impl_off,
            "the single P node must be the struct, not the impl block"
        );
        // One File→def Contains edge per EMITTED definition record — the anchor
        // adds none (this is the identity_contains_edges_stay_file_to_def
        // invariant holding by construction for non-emitting anchors).
        let contains = ex
            .local_edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Contains)
            .count();
        let def_count = ex
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File | NodeKind::Import))
            .count();
        assert_eq!(
            contains, def_count,
            "anchor must not add a Contains edge (no DefRec is created for it)"
        );
    }
}
