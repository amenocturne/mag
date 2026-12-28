# MAG

**Meta-Algebraic Grammar** — a strictly typed, pure functional language with no runtime.

*Write data structures like code. Emit them as static artifacts.*

## Why

Sooner or later you need to generate structured data — configs, workflows, manifests, schemas, IRs.

Plain JSON and YAML don't compose, don't check invariants, and break silently once they outgrow a screen. Config templating languages bolt abstraction onto a data format after the fact. General-purpose scripts (Python, TypeScript) *do* compose, but running them executes arbitrary code with ambient I/O, mutation, and no boundary between describing a structure and acting on it.

MAG takes the opposite path — think of it as the reverse of parsing. A parser turns text into typed data structures. MAG lets you build, transform, and statically validate algebraic data structures in a pure functional language, and compiles the result into one static structured artifact (**JSON today**).

It is **not** a general-purpose scripting runtime, **not** a templating engine over JSON, and **not** a workflow engine. Compilation has no side effects — no network, no shell, no writes, no ambient machine state. Your host application decides what the artifact means and whether to run it.

## What it looks like

```mag
type Step {name: String, command: String}
type Target = Local | Ci(String)
type Plan {target: String, entry: String, steps: List<Step>}

let describe_target: fn(Target) -> String = |target| => match target {
  case Local => "local",
  case Ci(runner) => str("ci:", runner),
}

let build = Step {name: "build", command: "cargo build --locked"}
let test = Step {name: "test", command: "cargo test --locked"}

artifact(Plan {
  target: describe_target(Target.Ci("linux")),
  entry: build.name,
  steps: [build, test],
})
```

Compiling this program produces one JSON artifact on stdout and stops:

```json
{
  "entry": "build",
  "steps": [
    { "command": "cargo build --locked", "name": "build" },
    { "command": "cargo test --locked", "name": "test" }
  ],
  "target": "ci:linux"
}
```

## Features

**Pure, bounded, no runtime** — A program evaluates an immutable source snapshot, read files, and typed host inputs into one static artifact (JSON today). Explicit step and depth limits keep compilation bounded and safe to embed.

**ML-grade algebraic types** — Nominal records with `record.field` access, closed ADTs with scoped `Owner.Constructor` syntax and exhaustive `match`, tuples, generics with call-level inference, transparent aliases, and distinct `newtype`s.

**Built for domain libraries** — User-defined `infix`/`infixl`/`infixr` operators, type-directed overloading, and first-class checked type evidence (`TypeTag`, `TypeDescriptor`, `SemanticTypeId`, `TypeSchema`) let libraries enforce domain invariants and emit validation schemas without touching the compiler.

**Actionable diagnostics** — Structured JSON diagnostics on stderr with stage, code, span, and concrete repairs instead of raw compiler dumps.

**Deterministic project builds** — Explicit `mag.toml` manifests and a content-addressed `.mag/cache/` keyed on the compiler executable and observed inputs.

**CLI and Rust library** — The compiler ships the language guide and core modules. Use them from the command line or embed the `mag` crate directly in Rust.

## Quick start

### Build from source

```sh
git clone https://github.com/amenocturne/mag
cd mag
cargo build --locked
```

With dependencies already in your local Cargo cache, `just build` and `just check` run offline builds, formatting checks, and the full test suite.

### Compile a program

```sh
cargo run --locked --bin mag -- compile 04-modules-and-files.mag --source-dir examples
```

Imports such as `core.types` work with the binary alone. For local development,
pass a directory with `--module-root`, `mag.toml` or the Rust API's
`module_roots`. A file there takes precedence over the bundled module of the
same name. Two distinct files for one name are ambiguous.

### Ask the compiler

With `mag` on your path, try a scratch file in the current directory.

```sh
mag guide
mag browse core.map
mag doc core.map.insert
mag source core.map
printf 'let labels = ["first", "next"]\nfirst(labels)\n' > try.mag
mag type try.mag
mag eval try.mag
```

`guide` prints the executable tour. `browse` lists declarations as written.
`doc` shows their comments and definitions, including overloads. `source`
prints the whole module exactly as written, including its imports and final
expression. All three module commands accept repeated `--module-root` options
and work without evaluating the module.

`type` returns JSON with binding names and types, plus the final expression's
type if present. It loads imports without evaluating the entry. `eval` adds
the value of the final expression, which must be serializable. Both read
files relative to `--source-dir` (default `.`) and accept the same
`--module-root` and `--input NAME=PATH` options as `compile`.

### Project builds

For repeated builds, add a `mag.toml` in your project directory:

```toml
version = 1
module-roots = ["lib"]
```

Then run:

```sh
mag build main.mag --project .
```

## Embed in Rust

Add `mag` to your `Cargo.toml` and compile a file directly to a `serde_json::Value`:

```rust
use std::path::Path;

let source_dir = Path::new("./mag");
let artifact = mag::compile_file(
    mag::FileCompileRequest {
        source_dir,
        entry: "main.mag",
        inputs: serde_json::json!({}),
        module_roots: &[source_dir.to_path_buf()],
        options: mag::CompilerOptions::default(),
    },
    None,
)?;
```

`mag::compile` takes the entry program as text instead. The second argument is an optional `profile::CompileProfiler`. For projects with a `mag.toml` and for caching, see `project_config` and `project_cache` via `cargo doc --open` or [docs/architecture.md](docs/architecture.md).

`mag::GUIDE` is the [executable tour](<book/01. core/00. MAG in Five Minutes.md>) as Markdown for this version of the compiler.

## Documentation

- [MAG in Five Minutes](<book/01. core/00. MAG in Five Minutes.md>) — executable tour of the language
- [The MAG Book](<book/01. core/README.md>) — guided introduction to core MAG
- [Tree-sitter for MAG](tree-sitter-mag/README.md) — build the parser, set up highlighting and run the grammar checks
- [Language reference](docs/language.md) · [Compiling MAG](docs/compiling.md) · [Errors and recovery](docs/errors.md)
- [Compiler architecture and internals](docs/architecture.md) — pipeline, profiling, allocation invariants, and project cache internals
- [AGENTS.md](AGENTS.md) — contributor workflow and invariants

## License

[MIT](LICENSE)
