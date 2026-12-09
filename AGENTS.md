# MAG

Standalone compiler, core library, and Book for MAG (Meta-Algebraic Grammar) — a strictly typed, pure functional language with no runtime that compiles algebraic data structures into static structured artifacts (JSON today).

## Working in this repo

- Use `just` for builds and checks (`just --list`). Both `just build` and `just check` run offline and `--locked` against the local Cargo cache.
- Keep throwaway scratch files in `tmp/` (gitignored), not system `/tmp`.
- `lib/` is the module root for `core.*` imports (`lib/core/`). The compiler neither discovers nor embeds it; CLI invocations and embedders pass it explicitly via `--module-root`, `mag.toml`, or `module_roots`.
- `tests/book_examples.rs` compiles `examples/*.mag`, checks the `mag` + `json` fences in the Five Minutes tour, and compiles standalone `mag` fences across the Book. Whenever syntax, built-ins, diagnostics, or Book paths change, keep Book fences and `tests/book_examples.rs` in sync.

## Compiler invariants

Read [docs/architecture.md](docs/architecture.md) before changing compiler internals, profiling, or caching. Load-bearing invariants:

- **Domain-neutral core:** The compiler knows nothing about agents, graphs, workflows, or any embedding host. Domain concepts belong in MAG libraries (`*.mag`) and host applications.
- **Cold-only compiler APIs:** `CompilerSession` and free `compile_*` / `compile_file_*` functions create independent state per compile and never touch `.mag/cache`. Artifacts retain no evaluator environment or callable handle.
- **Local allocation boundaries:** Nominal declaration lookup borrows frame slots and clones only the matching declaration (never copies dynamic values); call environments import only uncaptured caller declarations; semantic descriptor JSON is move-assembled without recursive re-serialization.
- **Deterministic boundaries:** Native `Map` and `Set` expose no observable iteration order to MAG code; deterministic sorting occurs only at artifact serialization.
- **Cache safety:** Project caching (`src/project_cache.rs`) stores compiler successes only and keys on the current executable's SHA-256 plus observed inputs. Storage errors or unavailable identities degrade cleanly to cold compilation without failing builds.

## Key references

- [docs/architecture.md](docs/architecture.md) — pipeline, profiling, allocation invariants, and project cache internals
- [tests/book_examples.rs](tests/book_examples.rs) — executable verification harness for `examples/` and `book/`
- [book/01. core/README.md](<book/01. core/README.md>) — current user-facing Book
