pub(crate) mod authored;
mod checked;
mod checker;
pub mod diagnostic;
mod env;
pub mod error;
mod eval;
pub mod inspect;
pub mod json;
pub mod observation;
pub mod profile;
pub mod project_cache;
pub mod project_config;
mod resolver;
pub mod schema;
mod syntax;
pub mod types;

use checked::Value;
use env::Env;
use error::MagError;
use profile::{CompileProfiler, Phase};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The executable language tour for this version of the compiler.
pub const GUIDE: &str = include_str!("../book/01. core/00. MAG in Five Minutes.md");

/// Resource bounds applied during one compilation.
/// These limits bound cost and failure; they do not alter successful values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerLimits {
    /// Evaluator steps allowed per compilation. The default,
    /// [`CompilerLimits::UNLIMITED_STEPS`], counts nothing: a caller who wants
    /// a budget passes one.
    pub evaluation_steps: u64,
    pub call_depth: u16,
    pub expression_depth: u16,
    pub memoized_calls: usize,
}

impl CompilerLimits {
    /// No evaluation-step budget.
    pub const UNLIMITED_STEPS: u64 = u64::MAX;
}

impl Default for CompilerLimits {
    fn default() -> Self {
        Self {
            evaluation_steps: Self::UNLIMITED_STEPS,
            call_depth: 64,
            expression_depth: 128,
            memoized_calls: 16_384,
        }
    }
}

impl From<u64> for CompilerLimits {
    fn from(evaluation_steps: u64) -> Self {
        Self {
            evaluation_steps,
            ..Self::default()
        }
    }
}

/// Options shared by in-memory and file-backed compilation entry points.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompilerOptions {
    pub limits: CompilerLimits,
}

/// Everything that decides what compiling an in-memory entry program gives.
#[derive(Debug, Clone)]
pub struct CompileRequest<'a> {
    pub source: &'a str,
    /// The directory the program's file inputs are relative to.
    pub source_dir: &'a Path,
    pub inputs: serde_json::Value,
    /// Where imports are searched. The source directory is one only if listed.
    pub module_roots: &'a [PathBuf],
    pub options: CompilerOptions,
}

/// Everything that decides what compiling an entry file gives.
#[derive(Debug, Clone)]
pub struct FileCompileRequest<'a> {
    pub source_dir: &'a Path,
    /// The entry file, relative to `source_dir`.
    pub entry: &'a str,
    pub inputs: serde_json::Value,
    /// Where imports are searched. The source directory is one only if listed.
    pub module_roots: &'a [PathBuf],
    pub options: CompilerOptions,
}

/// Compiles an in-memory entry program. Nothing is kept between calls. The
/// profiler, if any, can be read after a failure too.
pub fn compile(
    request: CompileRequest<'_>,
    profiler: Option<&CompileProfiler>,
) -> Result<serde_json::Value, MagError> {
    let _total = profiler.map(CompileProfiler::start_total);
    let CompileRequest {
        source,
        source_dir,
        inputs,
        module_roots,
        options,
    } = request;
    let _fuel = eval::fuel::install(options.limits);
    let env = Env::for_program(
        source_dir,
        module_roots.to_vec(),
        profiler.cloned(),
        options.limits,
    );
    let source = diagnostic::SourceSnapshot::named("<memory>", source);
    compile_entry(env, &source, inputs, profiler)
}

/// Compiles an entry file, like [`compile`].
pub fn compile_file(
    request: FileCompileRequest<'_>,
    profiler: Option<&CompileProfiler>,
) -> Result<serde_json::Value, MagError> {
    compile_file_observing(request, profiler, None)
}

pub(crate) fn compile_file_observing(
    request: FileCompileRequest<'_>,
    profiler: Option<&CompileProfiler>,
    observer: Option<observation::Observer>,
) -> Result<serde_json::Value, MagError> {
    with_file(request, profiler, observer, |env, source, inputs| {
        compile_entry(env, source, inputs, profiler)
    })
}

fn with_file<T>(
    request: FileCompileRequest<'_>,
    profiler: Option<&CompileProfiler>,
    observer: Option<observation::Observer>,
    use_source: impl FnOnce(Env, &diagnostic::SourceSnapshot, serde_json::Value) -> Result<T, MagError>,
) -> Result<T, MagError> {
    resolver::check_source_path(request.entry)?;
    let _total = profiler.map(CompileProfiler::start_total);
    let FileCompileRequest {
        source_dir,
        entry,
        inputs,
        module_roots,
        options,
    } = request;
    let _fuel = eval::fuel::install(options.limits);
    let path = resolver::resolve_workspace_path(source_dir, entry)?;
    let phase = profiler.map(|profiler| profiler.start_phase(Phase::EntryRead));
    let source = std::fs::read_to_string(&path)
        .map_err(|e| MagError::Eval(format!("cannot read program {}: {e}", path.display())))?;
    drop(phase);

    let mut env = Env::for_program(
        source_dir,
        module_roots.to_vec(),
        profiler.cloned(),
        options.limits,
    );
    env.set_observer(observer);
    env.observe(
        || observation::Query::entry(source_dir, entry),
        Some(&path),
        &source,
    );
    let source = diagnostic::SourceSnapshot::file(&path, &source);
    use_source(env, &source, inputs)
}

fn compile_entry(
    mut env: Env,
    source: &diagnostic::SourceSnapshot,
    inputs: serde_json::Value,
    profiler: Option<&CompileProfiler>,
) -> Result<serde_json::Value, MagError> {
    env.define("inputs", Value::HostInputs(inputs.into()));
    let module = syntax::parse_source(source, profiler, syntax::SourceRole::Entry)?;

    let phase = profiler.map(|profiler| profiler.start_phase(Phase::EntryEvaluate));
    let value = eval::eval_program(&mut env, &module)?;
    drop(phase);
    // Nothing else holds the artifact then, so it is not copied.
    drop(env);

    let _phase = profiler.map(|profiler| profiler.start_phase(Phase::ArtifactConversion));
    extract_artifact(value, "top-level program")
}

fn extract_artifact(value: Value, source: &str) -> Result<serde_json::Value, MagError> {
    match value {
        Value::Artifact(artifact) => Ok(Arc::unwrap_or_clone(artifact)),
        Value::Typed(inner, ty) if *ty == types::MagType::Artifact => {
            extract_artifact(Arc::unwrap_or_clone(inner), source)
        }
        other => Err(MagError::Eval(format!(
            "{source} must return Artifact, got {}",
            other.type_name()
        ))),
    }
}
