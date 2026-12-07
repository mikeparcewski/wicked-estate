; wicked_estate TypeScript extraction queries — @code_* convention.

; ── Callable definitions ─────────────────────────────────────────────────────

; Function declarations
(function_declaration
  name: (identifier) @code_function.name
  parameters: (formal_parameters) @code_function.params
  body: (statement_block) @code_function.body
) @code_function.def

; Generator declarations own callable identities and their return barrier.
(generator_function_declaration
  name: (identifier) @code_function.name
  parameters: (formal_parameters) @code_function.params
  body: (statement_block) @code_function.body
) @code_function.def
(generator_function_declaration body: (statement_block) @flow.barrier.owned)

; Arrow functions assigned to a const/let/var binding (module-scope and class-field)
(variable_declarator
  name: (identifier) @code_function.name
  value: (arrow_function)
) @code_function.def

; Class expressions assigned to a module binding share the canonical class identity.
(variable_declarator
  name: (identifier) @code_class.name
  value: (class body: (class_body) @code_class.body)
) @code_class.def

; Method definitions: covers regular, async, static, get, set, and constructor
; (they all parse as method_definition with property_identifier name)
(method_definition
  name: (property_identifier) @code_method.name
  parameters: (formal_parameters) @code_method.params
  body: (statement_block) @code_method.body
) @code_method.def

; Arrow-function class fields: handler = () => {}
; public_field_definition with an arrow_function value — these are methods too
(public_field_definition
  name: (property_identifier) @code_method.name
  value: (arrow_function)
) @code_method.def

; Object-valued class fields: `x = { ... }` / `#x = { ... }` become Term-suffixed
; Field defs (scm-anchors D6): the field is then a container in the
; enclosing_chain walk, so the literal's members TRUNCATE at it (module-flat)
; instead of nesting under the class and merging with the class's real methods.
; Computed-name fields (`[k] = { ... }`) stay uncaptured — documented residual
; (their literal members still merge with same-named class methods).
(public_field_definition
  name: [(property_identifier) (private_property_identifier)] @code_field.name
  value: (object)
) @code_field.def

; Interface method signatures: interface Foo { bar(x: T): R; }
(interface_body
  (method_signature
    name: (property_identifier) @code_method.name
    parameters: (formal_parameters) @code_method.params
  ) @code_method.def
)

; Class declarations
(class_declaration
  name: (type_identifier) @code_class.name
  body: (class_body) @code_class.body
) @code_class.def

; `abstract class` declarations are classes too (TS-S3): without this an abstract base — the
; usual home of an inherited Angular `@Input()` — has no node, and its fields have no type owner.
(abstract_class_declaration
  name: (type_identifier) @code_class.name
  body: (class_body) @code_class.body
) @code_class.def

; Class extends clause
(class_declaration
  name: (type_identifier) @code_class.name
  (class_heritage
    (extends_clause value: (identifier) @code_extends.target))
) @code_extends.def

; Class implements clause
(class_declaration
  name: (type_identifier) @code_class.name
  (class_heritage
    (implements_clause (type_identifier) @code_implements.target))
) @code_implements.def

; Interface declarations
(interface_declaration
  name: (type_identifier) @code_interface.name
  body: (interface_body) @code_interface.body
) @code_interface.def

; Interface extends interface
(interface_declaration
  name: (type_identifier) @code_interface.name
  (extends_type_clause (type_identifier) @code_extends.target)
) @code_extends.def

; Namespace containers, excluding string-named ambient modules (#377).
(internal_module
  name: [(identifier) (nested_identifier)] @code_namespace.name
) @code_namespace.def

(module
  name: [(identifier) (nested_identifier)] @code_namespace.name
) @code_namespace.def

; Type alias declarations
(type_alias_declaration
  name: (type_identifier) @code_type.name
  value: (_) @code_type.value
) @code_type.def

; Enum declarations
(enum_declaration
  name: (identifier) @code_enum.name
) @code_enum.def

; ── Scoped constant/variable capture ────────────────────────────────────────
; Only MEANINGFUL declarations are captured:
;   (a) top-level — lexical_declaration/variable_declaration that are direct
;       children of (program …)
;   (b) exported — inside (export_statement …)
; Function-local bindings (inside statement_block) are intentionally excluded.

; Top-level const declarations
(program
  (lexical_declaration kind: "const"
    (variable_declarator
      name: (identifier) @code_constant.name)
  ) @code_constant.def)

; Exported const declarations
(export_statement
  (lexical_declaration kind: "const"
    (variable_declarator
      name: (identifier) @code_constant.name)
  ) @code_constant.def)

; Top-level let declarations
(program
  (lexical_declaration kind: "let"
    (variable_declarator name: (identifier) @code_variable.name)
  ) @code_variable.def)

; Exported let declarations
(export_statement
  (lexical_declaration kind: "let"
    (variable_declarator name: (identifier) @code_variable.name)
  ) @code_variable.def)

; Top-level var declarations (legacy)
(program
  (variable_declaration
    (variable_declarator name: (identifier) @code_variable.name)
  ) @code_variable.def)

; Exported var declarations (legacy)
(export_statement
  (variable_declaration
    (variable_declarator name: (identifier) @code_variable.name)
  ) @code_variable.def)

; ── ORM / framework-aware extraction (W6.2) ──────────────────────────────────
;
; TypeORM @Entity decorated class → NodeKind::Class
; Gate: the class_declaration must carry a @Entity() (or @Entity("table_name")) decorator.
; Uses the `decorator:` named field on class_declaration (tree-sitter-typescript 0.23+).

(class_declaration
  decorator: (decorator
    (call_expression
      function: (identifier) @_entity_dec
      (#eq? @_entity_dec "Entity")))
  name: (type_identifier) @code_class.name
) @code_class.def

; TypeORM column-like decorated property → NodeKind::Field
; Gate: property must carry one of the recognised TypeORM column decorators.
; public_field_definition carries `decorator:` as a named field.

(public_field_definition
  decorator: (decorator
    (call_expression
      function: (identifier) @_col_dec
      (#any-of? @_col_dec
        "Column"
        "PrimaryColumn"
        "PrimaryGeneratedColumn"
        "CreateDateColumn"
        "UpdateDateColumn"
        "DeleteDateColumn"
        "VersionColumn"
        "ViewColumn"
        "ObjectIdColumn"
        "JoinColumn"
        "JoinTable"
        "OneToOne"
        "OneToMany"
        "ManyToOne"
        "ManyToMany")))
  name: (property_identifier) @code_field.name
) @code_field.def

; ── Import statements ────────────────────────────────────────────────────────

(import_statement
  source: (string) @import.source
) @import @binding.import.grammar

; Grammar-owned module bindings (#717): names/positions, never member visibility guesses.
; A declaration has one canonical emitted node even if callable/type and variable queries overlap.
(program (function_declaration name: (identifier) @module.binding))
(program (generator_function_declaration name: (identifier) @module.binding))
(program (class_declaration name: (type_identifier) @module.binding))
(program (abstract_class_declaration name: (type_identifier) @module.binding))
(program (enum_declaration name: (identifier) @module.binding))
(program (lexical_declaration (variable_declarator name: (identifier) @module.binding)))
(program (variable_declaration (variable_declarator name: (identifier) @module.binding)))
(program (export_statement declaration: (function_declaration name: (identifier) @module.binding)))
(program (export_statement declaration: (generator_function_declaration name: (identifier) @module.binding)))
(program (export_statement declaration: (class_declaration name: (type_identifier) @module.binding)))
(program (export_statement declaration: (abstract_class_declaration name: (type_identifier) @module.binding)))
(program (export_statement declaration: (enum_declaration name: (identifier) @module.binding)))
(program (export_statement declaration: (lexical_declaration (variable_declarator name: (identifier) @module.binding))))
(program (export_statement declaration: (variable_declaration (variable_declarator name: (identifier) @module.binding))))

; Import grammar captures survive comments, newlines, `$` and mixed namespace/named clauses.
(program
  (import_statement
    (import_clause (identifier) @binding.import.default)
    source: (string) @binding.import.source) @binding.import.statement)
(program
  (import_statement
    (import_clause (namespace_import (identifier) @binding.import.namespace))
    source: (string) @binding.import.source) @binding.import.statement)
(program
  (import_statement
    (import_clause (named_imports
      (import_specifier
        name: (_) @binding.import.original
        alias: (identifier) @binding.import.local) @binding.import.specifier))
    source: (string) @binding.import.source) @binding.import.statement)
(program
  (import_statement
    (import_clause (named_imports
      (import_specifier !alias
        name: (identifier) @binding.import.local) @binding.import.specifier))
    source: (string) @binding.import.source) @binding.import.statement)

; Preserve EVERY runtime default designation; unsupported values remain null refusal evidence.
(program (export_statement "default") @export.default.anchor)
(program
  (export_statement "default"
    declaration: (function_declaration name: (identifier) @export.default.local)) @export.default.anchor)
(program
  (export_statement "default"
    declaration: (generator_function_declaration name: (identifier) @export.default.local)) @export.default.anchor)
(program
  (export_statement "default"
    declaration: (class_declaration name: (type_identifier) @export.default.local)) @export.default.anchor)
(program
  (export_statement "default"
    declaration: (abstract_class_declaration name: (type_identifier) @export.default.local)) @export.default.anchor)
(program
  (export_statement "default" value: (_) @export.default.value) @export.default.anchor)
(program
  (export_statement !source
    (export_clause
      (export_specifier
        name: (_) @export.default.local
        alias: [(identifier) (string)] @_default_export_name
        (#any-of? @_default_export_name "default" "\"default\"" "'default'")) @export.default.anchor)))
; Type declarations and overload signatures carry no runtime default designation.
(program
  (export_statement "default" declaration: (interface_declaration)) @export.default.type)
(program
  (export_statement "default" declaration: (function_signature)) @export.default.type)

; Bounded CommonJS support: only a direct top-level assignment can prove a local default.
; Every competing write is still counted, including conditional/nested/augmented writes.
(assignment_expression
  left: (member_expression object: (identifier) @_cjs_module
    property: (property_identifier) @_cjs_exports)
  (#eq? @_cjs_module "module") (#eq? @_cjs_exports "exports")) @export.default.commonjs
(program (expression_statement
  (assignment_expression
    left: (member_expression object: (identifier) @_cjs_module
      property: (property_identifier) @_cjs_exports)
    right: (_) @export.default.value
    (#eq? @_cjs_module "module") (#eq? @_cjs_exports "exports")) @export.default.commonjs))
(augmented_assignment_expression
  left: (member_expression object: (identifier) @_cjs_module
    property: (property_identifier) @_cjs_exports)
  (#eq? @_cjs_module "module") (#eq? @_cjs_exports "exports")) @export.default.commonjs
; Computed writes to `module` cannot prove the static property and therefore only block.
(assignment_expression
  left: (subscript_expression object: (identifier) @_cjs_module)
  (#eq? @_cjs_module "module")) @export.default.commonjs
(augmented_assignment_expression
  left: (subscript_expression object: (identifier) @_cjs_module)
  (#eq? @_cjs_module "module")) @export.default.commonjs

; Re-exports with a source are imports too: `export * from './y'`, `export { a } from './y'`.
(export_statement
  source: (string) @import.source
) @import

; Dynamic import: `import('./dyn')` — the grammar exposes `import` as a callable keyword.
(call_expression
  function: (import)
  arguments: (arguments . (string) @import.source)
) @import

; CommonJS require: `require('./z')` — gated on the callee text so ordinary calls never match.
(call_expression
  function: (identifier) @_req
  arguments: (arguments . (string) @import.source)
  (#eq? @_req "require")
) @import

; TS import-equals: `import r = require('./req')`.
(import_statement
  (import_require_clause
    source: (string) @import.source)
) @import

; ── Direct value-flow sites ─────────────────────────────────────────────────
;
; The whole-pattern anchor capture names the fact's CLASSIFICATION, so the classification is data
; in this file rather than a `match language` arm in Rust:
;
;     @flow.<semantics>.<evidence>.<construct>
;
;   <semantics>  value     — the producer's value becomes the consumer's value, whole
;                influence — the producer contributes to it (NOT a claim the value is preserved)
;   <evidence>   syntax     — the AST proves this fact at this site
;                convention — a framework naming/shape match the parser CANNOT prove. An
;                             identifier named `Input` is not necessarily `@angular/core`'s
;                             `Input`; a receiver named `route` is not necessarily an
;                             `ActivatedRoute`. These edges are emitted at the Heuristic tier.
;   <construct>  free-form; becomes part of the stable rule id
;                `typescript/<evidence>/<construct>` carried on every emitted edge.
;
; See `wicked_estate_core::flow` and docs/ENGINE-CONTRACT.md §3.2.

; const a = b / let a = b / var a = b
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (identifier) @flow.producer.local
) @flow.value.syntax.assignment

; const c = a + b
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (binary_expression
    left: (identifier) @flow.producer.local
    right: (identifier) @flow.producer.local)
) @flow.influence.syntax.expression

; ADR-014 S5c, destructuring: `const { k, a: alias, b: bb = d, c = d, ...rest } = obj` and
; `const [first, second = d, ...others] = arr`. A destructured binding is a PART of the value, or a default
; when the part is absent, so every hop is `may_influence`, never the value whole. Only a flat
; pattern over an identifier counts: a nested pattern (`{ a: { b } }`) or a member/call source
; contributes nothing. The bindings themselves are scoped by `@flow.declare.*` below.
(variable_declarator
  name: (object_pattern
    (shorthand_property_identifier_pattern) @flow.consumer.local)
  value: (identifier) @flow.producer.local
) @flow.influence.syntax.destructuring

(variable_declarator
  name: (object_pattern
    (pair_pattern
      value: [(identifier) @flow.consumer.local
              (assignment_pattern left: (identifier) @flow.consumer.local)]))
  value: (identifier) @flow.producer.local
) @flow.influence.syntax.destructuring

(variable_declarator
  name: (object_pattern
    (object_assignment_pattern
      left: (shorthand_property_identifier_pattern) @flow.consumer.local))
  value: (identifier) @flow.producer.local
) @flow.influence.syntax.destructuring

(variable_declarator
  name: [(object_pattern (rest_pattern (identifier) @flow.consumer.local))
         (array_pattern (rest_pattern (identifier) @flow.consumer.local))
         (array_pattern (identifier) @flow.consumer.local)
         (array_pattern (assignment_pattern left: (identifier) @flow.consumer.local))]
  value: (identifier) @flow.producer.local
) @flow.influence.syntax.destructuring

; out = tainted — a REASSIGNMENT is a value hop too (#217): without it `let out = trusted;
; out = tainted; return out;` stored only the `trusted` hop and the partial lineage looked whole.
(expression_statement
  (assignment_expression
    left: (identifier) @flow.consumer.local
    right: (identifier) @flow.producer.local)
) @flow.value.syntax.reassignment

; ADR-014 S5d, loop-carried reassignment: `acc = acc + it` and `acc += it`. The new value combines
; its operands, so `may_influence`. Identifier operands only, like `const c = a + b` above.
(expression_statement
  (assignment_expression
    left: (identifier) @flow.consumer.local
    right: (binary_expression
      left: (identifier) @flow.producer.local
      right: (identifier) @flow.producer.local))
) @flow.influence.syntax.reassignment_expression

(expression_statement
  (augmented_assignment_expression
    left: (identifier) @flow.consumer.local
    right: (identifier) @flow.producer.local)
) @flow.influence.syntax.augmented_assignment

; ADR-014 S5d, loop element binding: `for (const it of items)` / `for (const [k, v] of pairs)` /
; `for (const { a } of rows)`. The binding is ONE element of the iterable, so `may_influence`.
; `for…in` binds keys, not elements, and contributes nothing. The binding is scoped to the loop by
; the `for_in_statement` scope and `@flow.declare.*` below.
(for_in_statement
  left: [(identifier) @flow.consumer.local
         (array_pattern (identifier) @flow.consumer.local)
         (object_pattern (shorthand_property_identifier_pattern) @flow.consumer.local)]
  operator: "of"
  right: (identifier) @flow.producer.local
) @flow.influence.syntax.loop_element

; ADR-014 S6a, inline array callbacks. These are `convention` evidence (Heuristic tier): a method
; NAME (`map`, `find`, …) does not prove an array receiver; `repo.find(x => …)` or an Observable's
; `map` matches the same shape. An INLINE arrow or function expression passed first to an
; array method runs once per element: its first parameter is ONE element of the receiver (the
; second for `reduce`, whose first is the accumulator), so `may_influence`. A named callback
; (`items.map(fmt)`) contributes nothing: binding its parameters would be interprocedural. The
; receiver is an identifier or a class field (`this.items`); a chained receiver contributes nothing.
; A function expression's TypeScript `this` parameter is erased at runtime and is skipped.
(call_expression
  function: (member_expression
    object: [(identifier) @flow.producer.local
             (member_expression
               object: (this)
               property: (property_identifier) @flow.producer.field)]
    property: (property_identifier) @_cb_method)
  arguments: (arguments
    .
    [(arrow_function parameter: (identifier) @flow.consumer.local)
     (arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))])
  (#any-of? @_cb_method
    "map" "flatMap" "forEach" "filter" "find" "findLast" "findIndex" "findLastIndex" "some"
    "every")
) @flow.influence.convention.callback_element

(call_expression
  function: (member_expression
    object: [(identifier) @flow.producer.local
             (member_expression
               object: (this)
               property: (property_identifier) @flow.producer.field)]
    property: (property_identifier) @_cb_method)
  arguments: (arguments
    .
    [(arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: [(identifier) (object_pattern) (array_pattern)])
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: [(identifier) (object_pattern) (array_pattern)])
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter)
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))])
  (#any-of? @_cb_method "reduce" "reduceRight")
) @flow.influence.convention.callback_element

; `reduce(cb, init)`: the initial value is the accumulator's first value.
(call_expression
  function: (member_expression
    property: (property_identifier) @_cb_method)
  arguments: (arguments
    .
    [(arrow_function parameter: (identifier) @flow.consumer.local)
     (arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))]
    .
    (identifier) @flow.producer.local
    .)
  (#any-of? @_cb_method "reduce" "reduceRight")
) @flow.influence.convention.callback_accumulator

; The callback's RETURN becomes the call's result for `map` / `flatMap` / `reduce`: its expression
; body, or a `return` directly in its block body. `@flow.producer.callable_return` expands to that
; value's identifier contributors, the same shapes `return_call` / `expression` take (the
; expression itself, an identifier receiver or argument of a call, an operand, a member read's
; object; see `callable_return_contributors`). The result is a new value (an array of results, an
; accumulation), so `may_influence`. Its consumer is a `const`/`let` binding or the owner's return.
; `filter` / `find` return ELEMENTS, not the callback's boolean: see `callback_select` below.
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (call_expression
    function: (member_expression
      property: (property_identifier) @_cb_method)
    arguments: (arguments
      .
      [(arrow_function) (function_expression)] @flow.producer.callable_return))
  (#any-of? @_cb_method "map" "flatMap" "reduce" "reduceRight")
) @flow.influence.convention.callback_return

(return_statement
  (call_expression
    function: (member_expression
      property: (property_identifier) @_cb_method)
    arguments: (arguments
      .
      [(arrow_function) (function_expression)] @flow.producer.callable_return)) @flow.consumer.return
  (#any-of? @_cb_method "map" "flatMap" "reduce" "reduceRight")
) @flow.influence.convention.callback_return

; `filter` / `find` select ELEMENTS of the receiver: the receiver influences the result, the
; callback's boolean does not. An inline callback is required, as above, so `repo.find(query)`
; (a repository lookup, not an array) contributes nothing.
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (call_expression
    function: (member_expression
      object: [(identifier) @flow.producer.local
               (member_expression
                 object: (this)
                 property: (property_identifier) @flow.producer.field)]
      property: (property_identifier) @_cb_method)
    arguments: (arguments . [(arrow_function) (function_expression)]))
  (#any-of? @_cb_method "filter" "find" "findLast")
) @flow.influence.convention.callback_select

(return_statement
  (call_expression
    function: (member_expression
      object: [(identifier) @flow.producer.local
               (member_expression
                 object: (this)
                 property: (property_identifier) @flow.producer.field)]
      property: (property_identifier) @_cb_method)
    arguments: (arguments . [(arrow_function) (function_expression)])) @flow.consumer.return
  (#any-of? @_cb_method "filter" "find" "findLast")
) @flow.influence.convention.callback_select

; ADR-014 S6b, `await` and `.then`. An awaited or `.then`-resolved value is the promise's RESULT,
; not the promise, so every hop is `may_influence`. `await p` reads an identifier promise; `await
; f(x)` composes like `return_call` (S5b): the call's identifier receiver and arguments influence
; its awaited result. When the callee resolves uniquely, its return slot reaches the awaited
; binding too (`@call.result.awaited`, the engine's `await_result` hop). No async model: the
; ordering of settlements, rejections and `.catch` are not represented. A `.then` call is excluded
; from this composition (and from S5b's `return_call`): its result is its callback's returned
; value (`then_return` below), and `p` reaching it directly would bypass the callback. The callee's
; text must not END in the word `then` (`p.then`, `p. then`, `p./* c */then`, a bare `then`);
; every other callee composes as before.
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (await_expression (identifier) @flow.producer.local)
) @flow.influence.syntax.await_value

(return_statement
  (await_expression (identifier) @flow.producer.local) @flow.consumer.return
) @flow.influence.syntax.await_value

(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (await_expression
    [(call_expression
       function: (member_expression object: (identifier) @flow.producer.local) @_await_fn)
     (call_expression
       function: (_) @_await_fn
       arguments: (arguments (identifier) @flow.producer.local))])
  (#not-match? @_await_fn "(^|[^A-Za-z0-9_$])then$")
) @flow.influence.syntax.await_call

(return_statement
  (await_expression
    [(call_expression
       function: (member_expression object: (identifier) @flow.producer.local) @_await_fn)
     (call_expression
       function: (_) @_await_fn
       arguments: (arguments (identifier) @flow.producer.local))])
    @flow.consumer.return
  (#not-match? @_await_fn "(^|[^A-Za-z0-9_$])then$")
) @flow.influence.syntax.await_call

(variable_declarator
  name: (identifier) @call.result.awaited
  value: (await_expression (call_expression) @call.value))

; `p.then(v => …)`: `convention` evidence, like S6a's callbacks: the name `then` does not prove a
; Promise (any thenable matches). The callback's first parameter (a TypeScript `this` parameter is
; skipped) is the promise's result. The promise is an identifier, a class field, a call whose
; identifier receiver and arguments compose into it, or an inline `.then` whose callback's returned
; value it is (a chain). A resolved call's return slot reaches `v` through `@call.result.then`
; (the engine's `then_result`). A named callback (`p.then(fmt)`), the rejection handler and `.catch`
; contribute nothing.
(call_expression
  function: (member_expression
    object: [(identifier) @flow.producer.local
             (member_expression
               object: (this)
               property: (property_identifier) @flow.producer.field)]
    property: (property_identifier) @_then)
  arguments: (arguments
    .
    [(arrow_function parameter: (identifier) @flow.consumer.local)
     (arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))])
  (#eq? @_then "then")
) @flow.influence.convention.then_value

(call_expression
  function: (member_expression
    object: (call_expression
              function: (identifier)
              arguments: (arguments (identifier) @flow.producer.local))
    property: (property_identifier) @_then)
  arguments: (arguments
    .
    [(arrow_function parameter: (identifier) @flow.consumer.local)
     (arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))])
  (#eq? @_then "then")
) @flow.influence.convention.then_value

(call_expression
  function: (member_expression
    object: (call_expression
              function: (member_expression
                object: (identifier) @flow.producer.local
                property: (property_identifier) @_inner))
    property: (property_identifier) @_then)
  arguments: (arguments
    .
    [(arrow_function parameter: (identifier) @flow.consumer.local)
     (arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))])
  (#eq? @_then "then")
  (#not-eq? @_inner "then")
) @flow.influence.convention.then_value

(call_expression
  function: (member_expression
    object: (call_expression
              function: (member_expression
                property: (property_identifier) @_inner)
              arguments: (arguments (identifier) @flow.producer.local))
    property: (property_identifier) @_then)
  arguments: (arguments
    .
    [(arrow_function parameter: (identifier) @flow.consumer.local)
     (arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))])
  (#eq? @_then "then")
  (#not-eq? @_inner "then")
) @flow.influence.convention.then_value

(call_expression
  function: (member_expression
    object: (call_expression
              function: (member_expression
                property: (property_identifier) @_inner)
              arguments: (arguments
                .
                [(arrow_function) (function_expression)] @flow.producer.callable_return))
    property: (property_identifier) @_then)
  arguments: (arguments
    .
    [(arrow_function parameter: (identifier) @flow.consumer.local)
     (arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter pattern: (identifier) @flow.consumer.local)))])
  (#eq? @_then "then")
  (#eq? @_inner "then")
) @flow.influence.convention.then_value

(call_expression
  function: (member_expression
    object: (call_expression) @call.value
    property: (property_identifier) @_then)
  arguments: (arguments
    .
    [(arrow_function parameter: (identifier) @call.result.then)
     (arrow_function
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @call.result.then)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (identifier) @call.result.then)))
     (function_expression
       parameters: (formal_parameters
         .
         (required_parameter pattern: (this))
         .
         (required_parameter pattern: (identifier) @call.result.then)))])
  (#eq? @_then "then"))

; The `.then` callback's RETURN is the chained promise's result (`@flow.producer.callable_return`,
; as `callback_return` in S6a), read by a binding, an `await`ed binding or the owner's return.
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: [(call_expression
            function: (member_expression
              property: (property_identifier) @_then)
            arguments: (arguments
              .
              [(arrow_function) (function_expression)] @flow.producer.callable_return))
          (await_expression
            (call_expression
              function: (member_expression
                property: (property_identifier) @_then)
              arguments: (arguments
                .
                [(arrow_function) (function_expression)] @flow.producer.callable_return)))]
  (#eq? @_then "then")
) @flow.influence.convention.then_return

(return_statement
  [(call_expression
     function: (member_expression
       property: (property_identifier) @_then)
     arguments: (arguments
       .
       [(arrow_function) (function_expression)] @flow.producer.callable_return))
   (await_expression
     (call_expression
       function: (member_expression
         property: (property_identifier) @_then)
       arguments: (arguments
         .
         [(arrow_function) (function_expression)] @flow.producer.callable_return)))] @flow.consumer.return
  (#eq? @_then "then")
) @flow.influence.convention.then_return

; this.field = value
(expression_statement
  (assignment_expression
    left: (member_expression
      object: (this)
      property: (property_identifier) @flow.consumer.field)
    right: (identifier) @flow.producer.local)
) @flow.value.syntax.assignment

; const id = customer.id
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (member_expression
    object: (identifier)
    property: (property_identifier)) @flow.producer.property
) @flow.value.syntax.property_read

; const t = this.tenantId — a read of the CLASS's field (#215). `@flow.producer.field` mints the
; same class-owned `:field:<name>` slot an `@Input()` / `this.f = v` writes, so the read joins that
; slot instead of minting a per-method `:property:` node, and `@Input() tenantId` reaches `t`.
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (member_expression
    object: (this)
    property: (property_identifier) @flow.producer.field)
) @flow.value.syntax.field_read

; TS-S3: every property and accessor of a DECORATED class (`@Component`, `@Directive`, however
; the decorator is spelled or imported: `@Cmp`, `@ng.Component`) gets its class-owned `:field:`
; slot, so compiler-resolved template bindings (semantic evidence, docs/ENGINE-CONTRACT.md §3.5)
; have a canonical endpoint. A slot only: no flow, no edge. Undecorated classes gain nothing.
; `@Component(...) export class X` puts the decorator on the export statement.
(class_declaration
  decorator: (decorator)
  body: (class_body
    (public_field_definition
      name: (property_identifier) @flow.slot.field)))

(export_statement
  decorator: (decorator)
  declaration: (class_declaration
    body: (class_body
      (public_field_definition
        name: (property_identifier) @flow.slot.field))))

(class_declaration
  decorator: (decorator)
  body: (class_body
    (method_definition
      ["get" "set"]
      name: (property_identifier) @flow.slot.field)))

(export_statement
  decorator: (decorator)
  declaration: (class_declaration
    body: (class_body
      (method_definition
        ["get" "set"]
        name: (property_identifier) @flow.slot.field))))

(abstract_class_declaration
  decorator: (decorator)
  body: (class_body
    (public_field_definition
      name: (property_identifier) @flow.slot.field)))

(export_statement
  decorator: (decorator)
  declaration: (abstract_class_declaration
    body: (class_body
      (public_field_definition
        name: (property_identifier) @flow.slot.field))))

(abstract_class_declaration
  decorator: (decorator)
  body: (class_body
    (method_definition
      ["get" "set"]
      name: (property_identifier) @flow.slot.field)))

(export_statement
  decorator: (decorator)
  declaration: (abstract_class_declaration
    body: (class_body
      (method_definition
        ["get" "set"]
        name: (property_identifier) @flow.slot.field))))

; @Input() tenantId
(public_field_definition
  decorator: (decorator
    (call_expression
      function: (identifier) @_input_dec
      (#eq? @_input_dec "Input")))
  name: (property_identifier) @flow.consumer.field @flow.producer.angular_input
) @flow.value.convention.angular_input

; const routeId = route.snapshot.paramMap.get('id')
(variable_declarator
  name: (identifier) @flow.consumer.local
  value: (call_expression
    function: (member_expression
      object: (member_expression
        object: (member_expression
          object: (identifier) @_route_obj
          property: (property_identifier) @_snapshot)
        property: (property_identifier) @_param_map)
      property: (property_identifier) @_get)
    arguments: (arguments (string) @flow.producer.route_param)
    (#eq? @_route_obj "route")
    (#eq? @_snapshot "snapshot")
    (#eq? @_param_map "paramMap")
    (#eq? @_get "get"))
) @flow.value.convention.route_param

; Callable parameters and simple returns become stable value nodes/edges. The call resolver
; later joins exact call-site argument facts to these callable-owned values.
; `optional_parameter` (`a?: string`) fills its own positional slot like a required one (#213):
; without it `value_params` held `null` there and the call-site argument hop was lost.
(function_declaration
  parameters: (formal_parameters
    [(required_parameter
      pattern: (identifier) @flow.parameter.local)
     (optional_parameter
      pattern: (identifier) @flow.parameter.local)]))

(method_definition
  parameters: (formal_parameters
    [(required_parameter
      pattern: (identifier) @flow.parameter.local)
     (optional_parameter
      pattern: (identifier) @flow.parameter.local)]))

(return_statement
  (identifier) @flow.return.local)

; ADR-014 S5b, callee return composition: `return raw.replace(...)` / `return f(x)`. The call's
; result is influenced by its receiver and by its arguments, and it is never claimed to be either
; one whole, so the hop into the owner's return slot is `may_influence`. Only an identifier
; receiver or argument counts: a chained receiver (`raw.trim().x()`), `this.f.x()`, a literal or a
; callback contributes nothing. `@flow.consumer.return` obeys the `return x` barriers below.
(return_statement
  (call_expression
    function: (member_expression
      object: (identifier) @flow.producer.local) @_return_fn) @flow.consumer.return
  (#not-match? @_return_fn "(^|[^A-Za-z0-9_$])then$")
) @flow.influence.syntax.return_call

(return_statement
  (call_expression
    function: (_) @_return_fn
    arguments: (arguments (identifier) @flow.producer.local)) @flow.consumer.return
  (#not-match? @_return_fn "(^|[^A-Za-z0-9_$])then$")
) @flow.influence.syntax.return_call

; ADR-014 S6d (primitive 4; S5b carried only `return () => captured`): a RETURNED closure, an arrow
; or function expression, carries the values its returned expression captures. The returned value
; is a function, not those values, so `may_influence`. `@flow.producer.closure_return` expands to
; the contributors of its expression body or of each `return` directly in its block body (the
; `callable_return_contributors` shapes), minus the closure's own parameters: `return x => x`
; returns a future call's argument, not a contributor.
(return_statement
  [(arrow_function) (function_expression)] @flow.producer.closure_return @flow.consumer.return
) @flow.influence.syntax.return_closure

; Return barriers. A `return x` is only the OWNER callable's return value when no other callable
; body lies between them: in the canonical RxJS shape
; `svc.get(id).subscribe((customer) => { return customer; })` the returned value belongs to the
; callback, not to the enclosing method, and anonymous callables are not definition records — so
; without this the method's return value is asserted to be the callback's, at confidence 1.00
; (wicked-estate#207 review, C5a). `.owned` marks a body that IS its own definition's body (an
; arrow bound to a const or a class field is captured as a def above), whose returns are kept.
(arrow_function body: (statement_block) @flow.barrier)
(function_expression body: (statement_block) @flow.barrier)
; Anonymous generators are separate return scopes; named declarations own their returns.
(generator_function body: (statement_block) @flow.barrier)
(generator_function_declaration body: (statement_block) @flow.barrier)

; Only the shapes a definition pattern above captures OWN their body: an identifier-bound arrow
; and a `property_identifier` field. A destructured binding (`const { a } = () => {..}`) or a
; private field (`#h = () => {..}`) mints no definition, so its `return` was attributed to the
; enclosing function or class (ADR-014 S5b review); now it is a plain barrier and is dropped.
(variable_declarator
  name: (identifier)
  value: (arrow_function body: (statement_block) @flow.barrier.owned))
(public_field_definition
  name: (property_identifier)
  value: (arrow_function body: (statement_block) @flow.barrier.owned))

; A named callable's body is an OWNED barrier even when the callable is declared inside a
; callback: `items.map(() => { function inner() { return v; } })` returns `v` from `inner`, and
; `inner` is a definition record, so the barrier must stop at it rather than at the arrow.
(function_declaration body: (statement_block) @flow.barrier.owned)
; Only a method a definition pattern captures (a `property_identifier` name) owns its returns: a
; computed (`[key]() {}`) or private method has no definition record, so its body is a plain
; barrier and its `return` is dropped rather than attributed to the enclosing definition. The
; barrier map ORs `owned`, so a named method's body is owned by the second pattern.
(method_definition body: (statement_block) @flow.barrier)
(method_definition
  name: (property_identifier)
  body: (statement_block) @flow.barrier.owned)

; ── Value scopes (#216) ─────────────────────────────────────────────────────
;
; Value identity is owner-scoped (`{owner}:local:{name}`), so two distinct bindings with one name in
; one callable used to become ONE node and a false flow ran between them: a callback parameter
; shadowing the method's parameter, or a block-scoped `const` shadowing it. These captures give the
; extractor the binding structure. A reference resolves to the innermost declaration of its name
; whose scope contains it; a declaration in a nested scope is keyed `{owner}:local:{name}@{n}`,
; where `n` numbers the owner's nested scopes that bind THAT name, in source order (structural:
; line shifts and unrelated blocks keep it — ADR-002).
; A declaration in the owner's own body keeps the plain `{owner}:local:{name}`, and a read of the
; owner's parameter joins its `{owner}:param:{name}` slot.
;
;   @flow.scope            a block scope (let/const/class bindings live here)
;   @flow.scope.callable   a callback boundary (its parameters and its `var`s live here)
;   @flow.scope.owned      a callable that IS its definition's body (an arrow bound to a const or a
;                          class field): transparent, its parameters belong to the owner itself
;   @flow.declare.block    a let/const/catch/callback-parameter binding, bound in the innermost
;                          scope. The capture is a binding PATTERN: the extractor walks it for every
;                          name it binds (`{a, b: c, ...d}`, `[e = f]`), never into default values.
;   @flow.declare.var      the same for a `var` binding, bound in the innermost callable scope
(statement_block) @flow.scope
(for_statement) @flow.scope
(for_in_statement) @flow.scope
(catch_clause) @flow.scope
(switch_body) @flow.scope

(arrow_function) @flow.scope.callable
(function_expression) @flow.scope.callable
(generator_function) @flow.scope.callable

(variable_declarator name: (identifier) value: (arrow_function) @flow.scope.owned)
(public_field_definition name: (property_identifier) value: (arrow_function) @flow.scope.owned)

(lexical_declaration (variable_declarator name: (_) @flow.declare.block))
(variable_declaration (variable_declarator name: (_) @flow.declare.var))
(for_in_statement kind: "const" left: (_) @flow.declare.block)
(for_in_statement kind: "let" left: (_) @flow.declare.block)
(for_in_statement kind: "var" left: (_) @flow.declare.var)
(catch_clause parameter: (_) @flow.declare.block)

(arrow_function parameter: (identifier) @flow.declare.block)
(arrow_function parameters: (formal_parameters (_) @flow.declare.block))
(function_expression parameters: (formal_parameters (_) @flow.declare.block))
; A named function expression's name is bound inside it (ADR-014 S6a review): in
; `items.map(function x(v) { return x; })` the returned `x` is the callback, not an outer `x`.
(function_expression name: (identifier) @flow.declare.block)
(generator_function parameters: (formal_parameters (_) @flow.declare.block))

; Generic call value-flow facts. These are carried as UnresolvedRef hints and only become
; edges when the existing Calls resolver binds the exact site.
(call_expression
  arguments: (arguments
    (identifier) @call.arg.local) @call.arguments
) @call.value

; this.field passed as an argument, e.g. this.loadCustomer(service, this.customerId)
(call_expression
  arguments: (arguments
    (member_expression
      object: (this)
      property: (property_identifier) @call.arg.field)) @call.arguments
) @call.value

(variable_declarator
  name: (identifier) @call.result.local
  value: (call_expression) @call.value)

; ── Call sites ───────────────────────────────────────────────────────────────

; Function calls — simple: foo()
(call_expression
  function: (identifier) @call.function
  arguments: (arguments) @call.args
) @call.value

; Method calls — member expression: a.b(), a.b.c(), a?.b()
; The optional_chain variant also uses member_expression with property_identifier
(call_expression
  function: (member_expression
    property: (property_identifier) @call.method
  )
) @call.value

; Constructor calls — new X()
(new_expression
  constructor: (identifier) @call.function
) @call.value

; Constructor calls — new a.B()
(new_expression
  constructor: (member_expression
    property: (property_identifier) @call.method
  )
) @call.value
