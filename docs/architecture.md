# MAG Compiler Architecture and Internals

This document describes the compiler pipeline, embedding invariants, profiling semantics, and project cache internals for contributors and host embedders inspecting how `mag` works under the hood.

## Compiler pipeline

MAG keeps surface syntax separate from language semantics:

```text
selected lexer/parser -> authored module IR -> checked IR -> evaluation -> artifact serialization
```

- **Frontends (`src/frontend.rs`, `src/new_syntax.rs`, `src/lisp.rs`):** The expression-oriented frontend (`.mag`) parses nominal declarations, calls, tuples, blocks, typed lambdas, imports, and binding-scoped infix chains. A compatibility Lisp frontend (`.magl`) retains its reader and lowering path (planned for removal). Both lower into the same authored IR (`src/authored.rs`), which keeps unresolved names and explicit declarations, block items, expressions, and type forms.
- **File entry selection:** Deterministic across the CLI, compiler sessions, project builds, observation, and host loading: `.mag` selects the ML-style syntax and `.magl` selects Lisp. CLI `--syntax new|lisp` and Rust `*_with_syntax` functions override only the entry; in-memory APIs default to `SyntaxMode::New`. Required modules always use their own suffix, both suffixes for one module identity are ambiguous, and a syntax error never retries another frontend.
- **Checker (`src/checker.rs`):** Owns environment-dependent binding, overload, generic, nominal construction, and compatibility resolution.
- **Evaluator (`src/eval.rs`, `src/env.rs`):** Syntax-independent, eager, bounded, pure evaluation over immutable values. MAG core contains no application-specific or host-runtime ontology.
- **Artifact boundary (`src/json.rs`, `src/schema.rs`):** Extracts the `Artifact` value and serializes it deterministically to JSON (`serde_json::Value`). No compiled artifact retains an evaluator environment or callable function handle.

## Cold sessions and local cost invariants

- **Cold-only compilation (`src/session.rs`, `src/lib.rs`):** `CompilerSession` accepts explicit `CompileRequest` (in-memory entry) and `FileCompileRequest` (file-backed entry) values carrying the source directory, host inputs, module roots, and `CompilerOptions`. Every call creates independent compiler state; `CompilerSessionStats` accounts for requests without implying a cache. Free `compile_*` and `compile_file_*` functions use the same cold implementation.
- **One declaration table (`src/env.rs`):** A canonical name has one nominal declaration per compilation. Declarations are looked up in that table by name, never in frames, so a call environment is the function's captured scopes plus one fresh frame.
- **Frame collection by reference (`src/env.rs`):** Collecting unreachable frames walks live values without copying them.
- **Held results survive a frame collection (`src/env.rs`, `src/eval.rs`):** A collection can start in any call, while the evaluator holds results that no frame reaches yet, such as arguments waiting for the next one. Every evaluated expression and callback therefore holds its result until the expression around it is done; a fold holds only its last accumulator.
- **Shared scopes while checking (`src/checker.rs`):** Nested functions, blocks and match arms share the scopes around them, and inference reads those same scopes.
- **Lookahead without copies (`src/new_syntax.rs`):** The parser looks ahead on its own tokens and puts back the ones it split.
- **Move-assembled descriptor JSON (`src/json.rs`):** Semantic descriptor JSON is assembled by moving child values rather than recursively re-serializing completed subtrees at each parent.
- These are local cost reductions, not cross-compilation caches or changes to descriptor identities.

## Profiling semantics

`CompileProfiler` (`src/profile.rs`) records deterministic operation counts plus inclusive wall-clock phase durations:

- **Inclusive, non-additive phases:** Evaluation durations include nested checking and module work, so phases overlap and must not be summed.
- **Complete attempt timing:** `total_duration_ns` covers the complete compile/load attempt on both success and failure. A phase is recorded whenever it starts, even if it returns an error.
- **Side-effect-free on errors and outputs:** A profiler passed to `CompilerSession::compile_with_profiler` or `compile_file_with_profiler` can be snapshotted after an error without changing the returned `MagError`. Profiling never alters successful artifacts or the CLI's artifact stdout.
- **Frontend accounting:** Both the `.mag` and `.magl` frontends record entry/module lexing and parsing; `.mag` parsing includes lowering into authored IR.
- **`module_cache_hits`:** Counts repeated module requests served by the module table of the single program currently being compiled. It is deterministic per-program accounting, not a cache shared across compilations.

## Explicit project builds and cache internals

### Project configuration (`src/project_config.rs`)

`project_config::prepare(project_root, extra_roots)` loads `<project_root>/mag.toml`, rejects unsupported versions and unknown fields, and validates the project and effective root directories. It returns `PreparedProject { project_root, module_roots, config_version }`.

- Effective roots are `[project_root, ...manifest_roots, ...extra_roots]`, preserving order and duplicates; relative roots are joined to the explicit `project_root`.
- There is no upward parent discovery or path canonicalization (original path spelling is part of cache identity).
- `ProjectError` exposes input-stage `code`, `path`, and `message`; CLI diagnostics preserve these fields.

### Artifact cache (`src/project_cache.rs`, `src/observation.rs`)

Pass prepared roots and freshly materialized host inputs in a `FileCompileRequest` to `project_cache::build_in(request, config_version, cache_dir, policy, profiler)` when immutable project source needs separate writable cache storage.

- **Directory layout:** `<cache_dir>/v2/<compiler>/<request>/<record>`. The cache directory's own location is not an identity input; original project root, entry, ordered module roots, complete host inputs, compiler options/limits, manifest version, syntax mode, and compiler executable bytes are.
- **Compiler identity:** Embedders should supply absolute project and cache paths. The compiler identity (`CompilerBuildId::current()`) hashes the current embedding executable's bytes (SHA-256) once per process, not a separate CLI binary, version string, or filename.
- **Storage entry points and test seams:** `build` and `build_with_identity` use root-local `.mag/cache` storage, as does CLI `mag build`. `build_in_with_identity` supplies the isolated test/benchmark identity seam for explicit storage.
- **Policies and failure isolation:** `CachePolicy::Bypass` skips lookups, executable hashing, observations, and publication. Successful output bytes remain exact; `BuildOutput.cache` is diagnostic metadata outside the artifact. Unavailable identity reports `CacheStatus::Unavailable`; an unsuccessful lookup reports `CacheStatus::Miss` (including when later publication fails). Storage failures never prevent successful cold output. Records are not synced to disk: one that a crash left incomplete fails its checksums and counts as a miss.
- **Boundary guarantee:** The project cache stores compiler successes only, not runtime acceptance. Embedders must still validate artifacts against their current runtime.

## Verification

- `tests/book_examples.rs` compiles every file in `examples/`, verifies the `mag` and `json` fences in `MAG in Five Minutes`, and checks standalone `mag` fences across the Book.
- `tests/cache_scenarios.rs`, `tests/observed_compilation.rs`, `tests/profiling.rs`, `tests/compiler_session.rs`, `tests/frontend.rs`, `tests/language.rs`, and `tests/cli.rs` cover cache isolation, observation invalidation, profiler invariants, frontend parity, language semantics, and CLI behavior.
