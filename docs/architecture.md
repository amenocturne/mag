# MAG Compiler Architecture and Internals

This document describes the compiler pipeline, embedding invariants, profiling semantics, and project cache internals for contributors and host embedders inspecting how `mag` works under the hood.

## Compiler pipeline

MAG keeps surface syntax separate from language semantics:

```text
parser -> authored module IR -> checked IR -> evaluation -> artifact serialization
```

- **Parser (`src/syntax.rs`, `src/syntax/`):** Lexes and parses nominal declarations, calls, tuples, blocks, lambdas, imports, and binding-scoped infix chains into the authored IR (`src/authored.rs`), which keeps unresolved names and explicit declarations, block items, expressions, and type forms.
- **Sources (`src/resolver.rs`):** Entries and modules end in `.mag`. An import resolves to one distinct file in the supplied roots. If there is no file, the resolver checks the bundled `core.*` sources. Both kinds of source follow the same parser, checker and evaluator.
- **Checker (`src/checker.rs`, `src/checker/`):** Resolves names, overloads, type parameters and constructors, and decides which types are compatible. Two passes read an expression: `infer` finds the type it states, `compile_expr` checks it and produces the checked IR (`src/checked.rs`). What both do with one form of the language is in one file, such as `constructors.rs` or `branches.rs`.
- **Evaluator (`src/eval.rs`, `src/eval/`, `src/env.rs`):** Syntax-independent, eager, bounded, pure evaluation over immutable values. MAG core contains no application-specific or host-runtime ontology.
- **Artifact boundary (`src/json.rs`, `src/schema.rs`):** Extracts the `Artifact` value and serializes it deterministically to JSON (`serde_json::Value`). No compiled artifact retains an evaluator environment or callable function handle.

## How types reach a lambda

The checker works in one direction at a time. `compile_expr` takes the type its context expects, if there is one, and returns the checked expression with its type. There is no constraint solver: one call, or one construction, is the largest unit that is solved together.

- **Two kinds of function literal (`src/authored.rs`):** `Function` states its types, because a `let` with a type written as `fn(...)` stands next to it. Everything else is a `Lambda`, and so is a block whose type isn't evident: a lambda without parameters, called at once.
- **One lambda (`compile_lambda` in `src/checker/function.rs`):** Every parameter type must be known in full, without inference variables and without the element type of an empty list missing. An open part of the expected result type becomes a fresh variable that the body solves. If the body leaves it open, that is an error as well.
- **One call (`CallSite` in `src/checker/overload.rs`):** `start` checks the arguments that are not lambdas. `finish` applies the expected result type, then checks the lambdas; one that has to wait for the result of another is tried again when more is known. `choose_before_lambdas` settles the overload between the two steps, so no body is checked to select one. Each use of a generic function has its own inference variables.
- **Bindings without a type (`infer_binding_types` in `src/checker/block.rs`):** `infer` types an initializer from what it states, without visiting function bodies, so peers can refer to each other in any order. An initializer that depends on a lambda, or on type arguments of a generic function that nothing states, is checked instead, once, after all the peers it names have a type. What its type leaves open even then, every use of the binding says for itself: a use calls a hidden function without parameters that evaluates the initializer with the types of that use (`CheckedCandidate::open_value`). An importing module gets the value alone, so there those types stay unknown; only a function takes them from each call.
- **Conversions:** An ascription may convert a value or refine it when the program runs, so its type is an expected type only for a lambda and what contains one (`compile_convertible` in `src/checker/ascription.rs`).

## Cold sessions and local cost invariants

- **Cold-only compilation (`src/lib.rs`):** `mag::compile` takes a `CompileRequest` (in-memory entry) and `mag::compile_file` a `FileCompileRequest` (entry file). A request carries the source directory, host inputs, module roots, and `CompilerOptions`, all of them explicit. Every call creates independent compiler state.
- **One declaration table (`src/env.rs`):** A canonical name has one nominal declaration per compilation. Declarations are looked up in that table by name, never in frames, so a call environment is the function's captured scopes plus one fresh frame.
- **Frame collection by reference (`src/env.rs`):** Collecting unreachable frames walks live values without copying them. The next collection comes after as many new frames as the last one walked frames and values, so collecting stays a fixed share of the work, and memory follows what the program still holds.
- **Held results survive a frame collection (`src/env.rs`, `src/eval.rs`):** A collection can start in any call, while the evaluator holds results that no frame reaches yet, such as arguments waiting for the next one. Every evaluated expression and callback therefore holds its result until the expression around it is done; a fold holds only its last accumulator.
- **Values share what is long (`src/checked.rs`):** Reading a variable clones its value, so texts, types, constructors and JSON in a `Value` are behind an `Arc`.
- **Names are for the checker (`src/env.rs`):** Checked code refers to bindings by id. A call's frame has the slots of its parameters and its type arguments, and no names.
- **Shared scopes while checking (`src/checker/names.rs`):** Nested functions, blocks and match arms share the scopes around them, and inference reads those same scopes.
- **Modules are read once (`Env::read_module`):** An import needs the names a module declares before the module is evaluated. The parsed file is kept for that and for every other import of it.
- **Move-assembled JSON (`src/json.rs`):** JSON is assembled by moving finished parts into their parent. `serde_json::json!` around a finished part copies it, once per level of nesting.
- **Canonical text at once (`src/json/canonical.rs`):** `canonical` writes its text without building JSON first. Programs compare and look up types by it, and these texts are often tens of kilobytes long.
- These are local cost reductions, not cross-compilation caches or changes to descriptor identities.

## Record origins and memoized calls

`same_origin` compares the private construction origins of two records. Structural
equality and JSON ignore them. A record and its immutable field map are separate
so two constructions can share storage. A no-op `assoc` returns the old record.
A change creates a new parent and keeps every untouched descendant.

The call cache compares record arguments by origin. Each call remembers how many
origins already existed when it started. If the call created more, the first
repeat inspects its result once (`src/env/replay.rs`). Existing records and packed
values are left intact. The plan visits shared containers once, in child-first
order, and records which children each parent needs to replace. Later hits reuse
the plan. Each local record or packed handle gets one new origin and costs one
evaluation step. A leaf retains its field map and type evidence. Replacing a
child copies that enclosing container, retaining references to unchanged parts.

A call that initializes a binding in an enclosing frame does not populate the
cache, since the initialized value belongs to that frame. A plan that encounters
a newly captured closure or reaches 128 levels of nesting declines replay and
the function runs again. Origins are local to one compilation.

## Profiling semantics

`CompileProfiler` (`src/profile.rs`) records deterministic operation counts plus inclusive wall-clock phase durations:

- **Inclusive, non-additive phases:** Evaluation durations include nested checking and module work, so phases overlap and must not be summed.
- **Complete attempt timing:** `total_duration_ns` covers the complete compile/load attempt on both success and failure. A phase is recorded whenever it starts, even if it returns an error.
- **Side-effect-free on errors and outputs:** A profiler passed to `mag::compile` or `mag::compile_file` can be snapshotted after an error without changing the returned `MagError`. Profiling never alters successful artifacts or the CLI's artifact stdout.
- **Parser accounting:** Entries and modules record lexing and parsing separately; parsing includes building the authored IR.
- **`module_cache_hits`:** Counts repeated module requests served by the module table of the single program currently being compiled. It is deterministic per-program accounting, not a cache shared across compilations.

## Explicit project builds and cache internals

### Project configuration (`src/project_config.rs`)

`project_config::prepare(project_root, extra_roots)` loads `<project_root>/mag.toml`, rejects unsupported versions and unknown fields, and validates the project and effective root directories. It returns `PreparedProject { project_root, module_roots, config_version }`.

- Effective roots are `[project_root, ...manifest_roots, ...extra_roots]`, preserving order and duplicates; relative roots are joined to the explicit `project_root`.
- There is no upward parent discovery or path canonicalization (original path spelling is part of cache identity).
- `ProjectError` exposes input-stage `code`, `path`, and `message`; CLI diagnostics preserve these fields.

### Artifact cache (`src/project_cache.rs`, `src/observation.rs`)

An observed import records the query and source digest. Files also record the
selected and canonical paths. Repeating the query on a cache hit catches a
local module appearing in place of a bundled one, even with identical text.

Pass prepared roots and freshly materialized host inputs in a `FileCompileRequest` to `project_cache::build_in(request, config_version, cache_dir, policy, profiler)` when immutable project source needs separate writable cache storage.

- **Directory layout:** `<cache_dir>/v2/<compiler>/<request>/<record>`. The cache directory's own location is not an identity input; original project root, entry, ordered module roots, complete host inputs, compiler options/limits, manifest version, and compiler executable bytes are.
- **Compiler identity:** Embedders should supply absolute project and cache paths. The compiler identity (`CompilerBuildId::current()`) hashes the current embedding executable's bytes (SHA-256) once per process, not a separate CLI binary, version string, or filename.
- **Storage entry points and test seams:** `build` and `build_with_identity` use root-local `.mag/cache` storage, as does CLI `mag build`. `build_in_with_identity` supplies the isolated test/benchmark identity seam for explicit storage.
- **Policies and failure isolation:** `CachePolicy::Bypass` skips lookups, executable hashing, observations, and publication. Successful output bytes remain exact; `BuildOutput.cache` is diagnostic metadata outside the artifact. Unavailable identity reports `CacheStatus::Unavailable`; an unsuccessful lookup reports `CacheStatus::Miss` (including when later publication fails). Storage failures never prevent successful cold output. Records are not synced to disk: one that a crash left incomplete fails its checksums and counts as a miss.
- **Boundary guarantee:** The project cache stores compiler successes only, not runtime acceptance. Embedders must still validate artifacts against their current runtime.

## Verification

- `tests/book_examples.rs` compiles every file in `examples/`, verifies the `mag` and `json` fences in `MAG in Five Minutes`, and checks standalone `mag` fences across the Book.
- `tests/cache_scenarios.rs`, `tests/observed_compilation.rs`, `tests/profiling.rs`, `tests/compiler_session.rs`, `tests/frontend.rs`, `tests/language.rs`, and `tests/cli.rs` cover cache isolation, observation invalidation, profiler invariants, frontend parity, language semantics, and CLI behavior.
