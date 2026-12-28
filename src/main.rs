mod build_request;

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use mag::error::MagError;
use mag::inspect::{self, Query};
use serde::Serialize;
use serde_json::{Map, Value};

#[derive(Parser)]
#[command(
    name = "mag",
    version,
    about = "Compile MAG programs into data artifacts"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Compile a MAG program to an artifact; never executes it
    Compile(CompileArgs),
    /// Build a root-local MAG project to an artifact; never executes it
    Build(BuildArgs),
    /// Print the language tour bundled with this compiler
    Guide,
    /// Show the types of bindings and the last expression without evaluating the entry
    Type(InspectArgs),
    /// Also compute the last expression and show its JSON value
    Eval(InspectArgs),
    /// List a module's declarations without evaluating it
    Browse(ModuleArgs),
    /// Print a module's complete source, including comments and imports
    Source(ModuleArgs),
    /// Show comments and implementation for a declaration, including overloads
    Doc {
        #[arg(value_name = "MODULE.NAME")]
        name: String,
        /// MAG module search root; repeat for multiple roots
        #[arg(long = "module-root", default_value = ".")]
        module_roots: Vec<PathBuf>,
    },
}

#[derive(Args)]
struct ModuleArgs {
    module: String,
    /// MAG module search root; repeat for multiple roots
    #[arg(long = "module-root", default_value = ".")]
    module_roots: Vec<PathBuf>,
}

#[derive(Args)]
struct InspectArgs {
    /// Source file, resolved beneath --source-dir
    #[arg(value_name = "FILE")]
    entry: String,
    #[arg(long, default_value = ".")]
    source_dir: PathBuf,
    #[command(flatten)]
    common: CommonArgs,
}

#[derive(Args)]
struct CompileArgs {
    /// Entry file, resolved beneath --source-dir
    entry: String,

    /// Directory containing the entry file and files read by the program
    #[arg(long)]
    source_dir: PathBuf,

    #[command(flatten)]
    common: CommonArgs,
}

#[derive(Args)]
struct BuildArgs {
    /// .mag entry file relative to the selected project root
    entry: String,

    /// Project directory containing mag.toml (defaults to cwd; no upward search)
    #[arg(long)]
    project: Option<PathBuf>,
    /// Bypass all artifact cache reads and writes
    #[arg(long)]
    no_cache: bool,
    #[command(flatten)]
    common: CommonArgs,
}

#[derive(Args)]
struct CommonArgs {
    /// MAG module search root; repeat for multiple roots (defaults to --source-dir)
    #[arg(long = "module-root")]
    module_roots: Vec<PathBuf>,

    /// Immutable JSON host input as NAME=PATH; repeat for multiple inputs
    #[arg(long = "input", value_name = "NAME=PATH")]
    inputs: Vec<String>,

    /// Print phase timings and deterministic operation counters to stderr
    #[arg(long)]
    profile: bool,

    /// Maximum evaluator steps per compilation
    #[arg(long)]
    evaluation_step_limit: Option<u64>,

    /// Maximum nested function calls
    #[arg(long)]
    call_depth_limit: Option<u16>,

    /// Maximum nested expressions
    #[arg(long)]
    expression_depth_limit: Option<u16>,

    /// Maximum memoized function calls; zero disables memoization
    #[arg(long)]
    memoized_call_limit: Option<usize>,
}

#[derive(Serialize)]
struct Diagnostic {
    code: &'static str,
    stage: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic: Option<Box<mag::diagnostic::SyntaxDiagnostic>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<mag::profile::CompileProfile>,
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Compile(args) => compile(args, None),
        Command::Build(args) => build(args),
        Command::Guide => Ok((mag::GUIDE.as_bytes().to_vec(), None)),
        Command::Type(args) => inspect_file(args, Query::Type),
        Command::Eval(args) => inspect_file(args, Query::Eval),
        Command::Browse(args) => text(inspect::browse(&args.module_roots, &args.module)),
        Command::Source(args) => inspect::source(&args.module_roots, &args.module)
            .map(|source| (source.into_bytes(), None))
            .map_err(mag_diagnostic),
        Command::Doc { name, module_roots } => text(inspect::doc(&module_roots, &name)),
    };
    match result {
        Ok((artifact, profile)) => {
            if let Err(error) = std::io::stdout().lock().write_all(&artifact) {
                eprintln!("mag: cannot write output: {error}");
                std::process::exit(2);
            }
            if let Some(profile) = profile {
                print_json_stderr(&profile);
            }
        }
        Err(error) => {
            print_json_stderr(&error);
            std::process::exit(1);
        }
    }
}

#[allow(clippy::result_large_err)]
fn text(result: Result<String, MagError>) -> Result<(Vec<u8>, Option<Value>), Diagnostic> {
    let mut text = result.map_err(mag_diagnostic)?;
    text.push('\n');
    Ok((text.into_bytes(), None))
}

#[allow(clippy::result_large_err)]
fn inspect_file(args: InspectArgs, query: Query) -> Result<(Vec<u8>, Option<Value>), Diagnostic> {
    compile(
        CompileArgs {
            entry: args.entry,
            source_dir: args.source_dir,
            common: args.common,
        },
        Some(query),
    )
}

#[allow(clippy::result_large_err)]
fn compile(
    args: CompileArgs,
    query: Option<Query>,
) -> Result<(Vec<u8>, Option<Value>), Diagnostic> {
    let CompileArgs {
        entry,
        source_dir,
        common: args,
    } = args;
    require_directory(&source_dir, "source_dir")?;
    let module_roots = if args.module_roots.is_empty() {
        vec![source_dir.clone()]
    } else {
        args.module_roots.clone()
    };
    for root in &module_roots {
        require_directory(root, "module_root")?;
    }
    let inputs = load_inputs(&args.inputs, None)?;
    let options = args.options();
    let profiler = args.profile.then(mag::profile::CompileProfiler::new);
    let request = mag::FileCompileRequest {
        source_dir: &source_dir,
        entry: &entry,
        inputs,
        module_roots: &module_roots,
        options,
    };
    let artifact = match query {
        None => mag::compile_file(request, profiler.as_ref()),
        Some(query) => inspect::file(request, query, profiler.as_ref()),
    };
    match artifact {
        Ok(artifact) => Ok((
            mag::project_cache::serialize_artifact(&artifact).map_err(mag_diagnostic)?,
            profiler.map(|profiler| serde_json::json!(profiler.snapshot())),
        )),
        Err(error) => {
            let mut diagnostic = mag_diagnostic(error);
            diagnostic.profile = profiler.map(|profiler| profiler.snapshot());
            Err(diagnostic)
        }
    }
}

#[allow(clippy::result_large_err)]
fn require_directory(path: &Path, kind: &'static str) -> Result<(), Diagnostic> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(path_diagnostic(
            "path_not_directory",
            path,
            format!("{kind} is not a directory: {}", path.display()),
        )),
        Err(error) => Err(path_diagnostic(
            "path_unavailable",
            path,
            format!("cannot access {kind} {}: {error}", path.display()),
        )),
    }
}

#[allow(clippy::result_large_err)]
fn load_inputs(specs: &[String], root: Option<&Path>) -> Result<Value, Diagnostic> {
    let mut inputs = Map::new();
    for spec in specs {
        let (name, raw_path) = spec.split_once('=').ok_or_else(|| Diagnostic {
            code: "input_argument",
            stage: "input",
            message: format!("host input must be NAME=PATH, got {spec}"),
            path: None,
            diagnostic: None,
            profile: None,
        })?;
        if name.is_empty() || raw_path.is_empty() {
            return Err(Diagnostic {
                code: "input_argument",
                stage: "input",
                message: format!("host input must have a non-empty name and path, got {spec}"),
                path: None,
                diagnostic: None,
                profile: None,
            });
        }
        if inputs.contains_key(name) {
            return Err(Diagnostic {
                code: "input_duplicate",
                stage: "input",
                message: format!("host input {name:?} was supplied more than once"),
                path: None,
                diagnostic: None,
                profile: None,
            });
        }
        let path = root.map_or_else(|| PathBuf::from(raw_path), |root| root.join(raw_path));
        let source = std::fs::read_to_string(&path).map_err(|error| {
            path_diagnostic(
                "input_read",
                &path,
                format!("cannot read host input {}: {error}", path.display()),
            )
        })?;
        let value = serde_json::from_str(&source).map_err(|error| {
            path_diagnostic(
                "input_json",
                &path,
                format!("invalid host input JSON {}: {error}", path.display()),
            )
        })?;
        inputs.insert(name.to_owned(), value);
    }
    Ok(Value::Object(inputs))
}

fn mag_diagnostic(error: MagError) -> Diagnostic {
    if let MagError::Syntax(syntax) = error {
        return Diagnostic {
            code: syntax.code,
            stage: syntax.stage,
            message: syntax.message.clone(),
            path: syntax.path.clone(),
            diagnostic: Some(syntax),
            profile: None,
        };
    }
    let (code, stage) = match error {
        MagError::Syntax(_) => unreachable!("handled above"),
        MagError::Type(_)
        | MagError::OpenType { .. }
        | MagError::Unresolved(_)
        | MagError::Arity { .. } => ("type_error", "typecheck"),
        MagError::Budget(_) => ("evaluation_budget", "evaluate"),
        MagError::Eval(_) => ("evaluation_error", "evaluate"),
    };
    Diagnostic {
        code,
        stage,
        message: error.to_string(),
        path: None,
        diagnostic: None,
        profile: None,
    }
}

fn path_diagnostic(code: &'static str, path: &Path, message: String) -> Diagnostic {
    Diagnostic {
        code,
        stage: "input",
        message,
        path: Some(path.display().to_string()),
        diagnostic: None,
        profile: None,
    }
}

fn print_json_stderr<T: Serialize>(value: &T) {
    match serde_json::to_string(value) {
        Ok(json) => eprintln!("{json}"),
        Err(error) => {
            eprintln!("mag: cannot serialize JSON diagnostic: {error}");
            std::process::exit(2);
        }
    }
}

impl CommonArgs {
    fn options(&self) -> mag::CompilerOptions {
        let defaults = mag::CompilerLimits::default();
        mag::CompilerOptions {
            limits: mag::CompilerLimits {
                evaluation_steps: self
                    .evaluation_step_limit
                    .unwrap_or(defaults.evaluation_steps),
                call_depth: self.call_depth_limit.unwrap_or(defaults.call_depth),
                expression_depth: self
                    .expression_depth_limit
                    .unwrap_or(defaults.expression_depth),
                memoized_calls: self.memoized_call_limit.unwrap_or(defaults.memoized_calls),
            },
        }
    }
}

#[allow(clippy::result_large_err)]
fn build(args: BuildArgs) -> Result<(Vec<u8>, Option<Value>), Diagnostic> {
    let cwd = std::env::current_dir().map_err(|error| {
        path_diagnostic(
            "path_unavailable",
            Path::new("."),
            format!("cannot get current directory: {error}"),
        )
    })?;
    let request = build_request::prepare(
        &cwd,
        args.project.as_deref(),
        args.entry,
        &args.common.module_roots,
        &args.common.inputs,
        args.common.options(),
    )?;
    let policy = if args.no_cache {
        build_request::CachePolicy::Bypass
    } else {
        build_request::CachePolicy::Use
    };
    let profiler = args.common.profile.then(mag::profile::CompileProfiler::new);
    let artifact = mag::project_cache::build(
        request.as_file_request(),
        request.config_version,
        policy,
        profiler.as_ref(),
    );
    match artifact {
        Ok(output) => Ok((
            output.bytes,
            profiler.map(|profiler| {
                let mut profile = serde_json::json!(profiler.snapshot());
                profile["cache"] = serde_json::json!(output.cache);
                profile
            }),
        )),
        Err(error) => {
            let mut diagnostic = mag_diagnostic(error);
            diagnostic.profile = profiler.map(|profiler| profiler.snapshot());
            Err(diagnostic)
        }
    }
}
