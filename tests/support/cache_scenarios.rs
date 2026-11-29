use mag::error::MagError;
use mag::profile::{CompileProfile, CompileProfiler};
use mag::{CompilerOptions, CompilerSession, CompilerSessionStats, FileCompileRequest};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, PartialEq)]
enum SemanticOutcome {
    Success { artifact_json: Value },
    Error { class: String, message: String },
}

pub struct CacheScenarioSample {
    semantic_observation: SemanticOutcome,
    pub compile_profile: CompileProfile,
    pub session_stats: CompilerSessionStats,
    pub target_duration_ns: u64,
}

pub const SCENARIOS: &[&str] = &[
    "cold-module-chain",
    "populate-module-chain",
    "identical-repeat-module-chain",
    "identical-repeat-broken-module",
    "entry-bytes-changed",
    "transitive-module-changed",
    "module-ambiguity-introduced",
    "read-target-changed",
    "read_json-target-changed",
    "read_json-ambiguity-introduced",
    "host_input-changed",
    "compiler-options-changed",
    "broken-module-repaired",
    "entry-lex-precedes-module-ambiguity",
    "module-ambiguity-precedes-host_input",
    "required-module-precedes-entry-error",
    "entry-deleted-after-success",
    "alternating-context-a-b-a-b",
];

pub fn run_sample(name: &str) -> CacheScenarioSample {
    let mut prepared = PreparedScenario::new(name);
    prepared.setup(name);
    execute_prepared(&prepared, name)
}

/// Compare project-cache behavior with cold compilation for this scenario.
pub fn run_project_sample(name: &str) {
    use mag::project_cache::{build_with_identity, CachePolicy, CacheStatus, CompilerBuildId};
    let mut prepared = PreparedScenario::new(name);
    prepared.project_cache = true;
    prepared.write("mag.toml", "");
    if !prepared.module_roots.contains(&prepared.source_dir) {
        prepared.module_roots.insert(0, prepared.source_dir.clone());
    }
    prepared.setup(name);
    let profiler = CompileProfiler::new();
    let cached = build_with_identity(
        prepared.request(),
        1,
        CachePolicy::Use,
        Some(&profiler),
        || Ok(CompilerBuildId::from_executable_bytes(b"scenario-endpoint")),
    );
    let cold = prepared.session.compile_file(prepared.request());
    let cached = cached.map(|out| {
        let hit = matches!(out.cache.status, CacheStatus::Hit);
        assert_eq!(
            hit,
            matches!(
                name,
                "identical-repeat-module-chain" | "alternating-context-a-b-a-b"
            ),
            "{name}"
        );
        if hit {
            assert_eq!(profiler.snapshot(), Default::default());
        }
        let cold_bytes =
            mag::project_cache::serialize_artifact(cold.as_ref().expect("cold success"))
                .expect("serialize");
        assert_eq!(out.bytes, cold_bytes, "exact bytes: {name}");
        serde_json::from_slice(&out.bytes).expect("artifact")
    });
    assert_eq!(
        observe(cached, &prepared.root),
        observe(cold, &prepared.root),
        "{name}"
    );
}

pub fn run_batch(name: &str, batch_count: u64) -> (Vec<CacheScenarioSample>, u64) {
    let prepared = (0..batch_count)
        .map(|_| {
            let mut sample = PreparedScenario::new(name);
            sample.setup(name);
            sample
        })
        .collect::<Vec<_>>();
    let started = Instant::now();
    let samples = prepared
        .iter()
        .map(|sample| execute_prepared(sample, name))
        .collect::<Vec<_>>();
    let raw_batch_ns = nanos(started.elapsed());
    (samples, raw_batch_ns)
}

fn execute_prepared(prepared: &PreparedScenario, name: &str) -> CacheScenarioSample {
    let profiler = CompileProfiler::new();
    let started = Instant::now();
    let result = prepared
        .session
        .compile_file_with_profiler(prepared.request(), &profiler);
    let target_duration_ns = nanos(started.elapsed());
    let semantic_observation = observe(result, &prepared.root);
    let sample = CacheScenarioSample {
        semantic_observation,
        compile_profile: profiler.snapshot(),
        session_stats: prepared.session.stats(),
        target_duration_ns,
    };
    assert_expected(name, &sample);
    sample
}

struct PreparedScenario {
    root: PathBuf,
    source_dir: PathBuf,
    entry: String,
    module_roots: Vec<PathBuf>,
    inputs: Value,
    options: CompilerOptions,
    session: CompilerSession,
    project_cache: bool,
}

impl PreparedScenario {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "mag-cache-scenario-{name}-{}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        let source_dir = root.join("source");
        fs::create_dir_all(&source_dir).expect("create isolated cache scenario fixture");
        let mut this = Self {
            root,
            source_dir: source_dir.clone(),
            entry: "main.mag".into(),
            module_roots: vec![source_dir],
            inputs: json!({}),
            options: CompilerOptions::default(),
            session: CompilerSession::new(),
            project_cache: false,
        };
        this.seed(name);
        this
    }

    fn seed(&mut self, name: &str) {
        match name {
            "read-target-changed" => {
                self.write("main.mag", "artifact(read(\"note.txt\"))");
                self.write("note.txt", "v1");
            }
            "read_json-target-changed" | "read_json-ambiguity-introduced" => {
                self.write("main.mag", "artifact(read_json(\"data/value.json\"))");
                self.write("data/value.json", "{\"version\":1}");
            }
            "host_input-changed" | "alternating-context-a-b-a-b" => {
                self.write(
                    "main.mag",
                    "artifact(host_input(\"value\", type_tag<Int>()))",
                );
                self.inputs = json!({"value": 1});
            }
            "compiler-options-changed" => {
                self.write("main.mag", "artifact(concat([1], [2]))");
            }
            "entry-lex-precedes-module-ambiguity" => {
                self.module_chain();
            }
            "module-ambiguity-precedes-host_input" => {
                self.write(
                    "main.mag",
                    "import a.{}\nartifact(host_input(\"missing\", type_tag<Int>()))",
                );
                self.write("a.mag", "let value = 1");
                self.inputs = json!({"missing": 1});
            }
            "required-module-precedes-entry-error" => {
                self.write("main.mag", "import a.{}\nartifact(a.value)");
                self.write("a.mag", "let value = 1");
            }
            "entry-deleted-after-success" => self.write("main.mag", "artifact(1)"),
            _ => self.module_chain(),
        }
    }

    fn module_chain(&self) {
        self.write("main.mag", "import a.{}\nartifact(a.value)");
        self.write("a.mag", "import b.{}\nlet value = b.value");
        self.write("b.mag", "let value = 1");
    }

    fn setup(&mut self, name: &str) {
        match name {
            "identical-repeat-module-chain" => self.compile_setup_success(),
            "identical-repeat-broken-module" => {
                self.write("b.mag", "let value = missing");
                self.compile_setup_unresolved("missing");
            }
            "entry-bytes-changed" => {
                self.compile_setup_success();
                self.write("main.mag", "import a.{}\nartifact(2)");
            }
            "transitive-module-changed" => {
                self.compile_setup_success();
                self.write("b.mag", "let value = 2");
            }
            "module-ambiguity-introduced" => {
                self.compile_setup_success();
                self.add_ambiguous_module("a.mag", "let value = 2");
            }
            "read-target-changed" => {
                self.compile_setup_success();
                self.write("note.txt", "v2");
            }
            "read_json-target-changed" => {
                self.compile_setup_success();
                self.write("data/value.json", "{\"version\":2}");
            }
            "read_json-ambiguity-introduced" => {
                self.compile_setup_success();
                self.add_ambiguous_module("data/value.json", "{\"version\":2}");
            }
            "host_input-changed" => {
                self.compile_setup_success();
                self.inputs = json!({"value": 2});
            }
            "compiler-options-changed" => {
                self.compile_setup_success();
                self.options.limits.evaluation_steps = 1;
            }
            "broken-module-repaired" => {
                self.write("b.mag", "let value = missing");
                self.compile_setup_unresolved("missing");
                self.write("b.mag", "let value = 2");
            }
            "entry-lex-precedes-module-ambiguity" => {
                self.compile_setup_success();
                self.add_ambiguous_module("a.mag", "let value = 2");
                self.write("main.mag", "import a.{}\nartifact(λ)");
            }
            "module-ambiguity-precedes-host_input" => {
                self.compile_setup_success();
                self.inputs = json!({});
                self.add_ambiguous_module("a.mag", "let value = 2");
            }
            "required-module-precedes-entry-error" => {
                self.compile_setup_success();
                self.write("a.mag", "let value = missing");
                self.write("main.mag", "import a.{}\nartifact(later_missing)");
            }
            "entry-deleted-after-success" => {
                self.compile_setup_success();
                fs::remove_file(self.source_dir.join("main.mag")).expect("delete entry");
            }
            "alternating-context-a-b-a-b" => {
                self.compile_setup_success();
                self.inputs = json!({"value": 2});
                self.compile_setup_success();
                self.inputs = json!({"value": 1});
                self.compile_setup_success();
                self.inputs = json!({"value": 2});
            }
            _ => {}
        }
    }

    fn request(&self) -> FileCompileRequest<'_> {
        FileCompileRequest {
            source_dir: &self.source_dir,
            entry: &self.entry,
            inputs: self.inputs.clone(),
            module_roots: &self.module_roots,
            options: self.options,
        }
    }

    fn compile_setup(&self) -> Result<Value, MagError> {
        if self.project_cache {
            use mag::project_cache::{build_with_identity, CachePolicy, CompilerBuildId};
            build_with_identity(self.request(), 1, CachePolicy::Use, None, || {
                Ok(CompilerBuildId::from_executable_bytes(b"scenario-endpoint"))
            })
            .map(|out| serde_json::from_slice(&out.bytes).expect("artifact"))
        } else {
            self.session.compile_file(self.request())
        }
    }

    fn compile_setup_success(&self) {
        self.compile_setup().expect("scenario setup succeeds");
    }

    fn compile_setup_unresolved(&self, expected_symbol: &str) {
        let error = self.compile_setup().expect_err("scenario setup fails");
        assert!(
            matches!(error, MagError::Unresolved(symbol) if symbol == expected_symbol),
            "scenario setup must fail on unresolved symbol {expected_symbol:?}"
        );
    }

    fn add_ambiguous_module(&mut self, relative: &str, contents: &str) {
        let root = self
            .root
            .join(format!("ambiguity-{}", self.module_roots.len()));
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("ambiguous parent"))
            .expect("create ambiguous root");
        fs::write(path, contents).expect("write ambiguous candidate");
        self.module_roots.push(root);
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.source_dir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(path, contents).expect("write cache scenario fixture");
    }
}

impl Drop for PreparedScenario {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).ok();
    }
}

fn observe(result: Result<Value, MagError>, fixture_root: &Path) -> SemanticOutcome {
    match result {
        Ok(artifact_json) => SemanticOutcome::Success { artifact_json },
        Err(error) => {
            let message = normalize_fixture_path(&error.to_string(), fixture_root);
            SemanticOutcome::Error {
                class: error_class(&error).into(),
                message,
            }
        }
    }
}

fn normalize_fixture_path(message: &str, fixture_root: &Path) -> String {
    let direct = fixture_root.display().to_string();
    let canonical = fixture_root
        .canonicalize()
        .ok()
        .map(|path| path.display().to_string());
    let normalized = message.replace(&direct, "<fixture>");
    canonical
        .filter(|path| path != &direct)
        .map_or(normalized.clone(), |path| {
            normalized.replace(&path, "<fixture>")
        })
}

fn assert_expected(name: &str, sample: &CacheScenarioSample) {
    let success_value = match &sample.semantic_observation {
        SemanticOutcome::Success { artifact_json, .. } => Some(artifact_json),
        SemanticOutcome::Error { .. } => None,
    };
    match name {
        "cold-module-chain" | "populate-module-chain" | "identical-repeat-module-chain" => {
            assert_eq!(success_value, Some(&json!(1)))
        }
        "identical-repeat-broken-module" => {
            assert_error_class(sample, "unresolved");
            assert_error_message(sample, "unresolved symbol: missing");
            assert_eq!(
                sample.session_stats.cold_compilations, sample.session_stats.file_compile_requests,
                "identical failures must perform cold work rather than be cached"
            );
            assert!(sample.compile_profile.phases.module_read_ns > 0);
        }
        "entry-bytes-changed" | "transitive-module-changed" | "broken-module-repaired" => {
            assert_eq!(success_value, Some(&json!(2)))
        }
        "read-target-changed" => assert_eq!(success_value, Some(&json!("v2"))),
        "read_json-target-changed" => assert_eq!(success_value, Some(&json!({"version":2}))),
        "host_input-changed" | "alternating-context-a-b-a-b" => {
            assert_eq!(success_value, Some(&json!(2)))
        }
        "module-ambiguity-introduced"
        | "read_json-ambiguity-introduced"
        | "module-ambiguity-precedes-host_input" => assert_error_contains(sample, "ambiguous"),
        "compiler-options-changed" => assert_error_contains(sample, "budget exceeded"),
        "entry-lex-precedes-module-ambiguity" => assert_error_class(sample, "syntax"),
        "required-module-precedes-entry-error" => {
            assert_error_class(sample, "unresolved");
            assert_error_message(sample, "unresolved symbol: missing");
        }
        "entry-deleted-after-success" => assert_error_contains(sample, "cannot read program"),
        other => panic!("unknown cache scenario {other}"),
    }
    assert!(sample.compile_profile.total_duration_ns > 0);
    assert_session_accounting(sample);
}

fn assert_session_accounting(sample: &CacheScenarioSample) {
    let stats = sample.session_stats;
    let requests = stats.memory_compile_requests + stats.file_compile_requests;
    assert_eq!(
        stats.successful_compilations + stats.failed_compilations,
        requests
    );
    assert!(stats.cold_compilations <= requests);
}

fn assert_error_class(sample: &CacheScenarioSample, expected: &str) {
    let SemanticOutcome::Error { class, .. } = &sample.semantic_observation else {
        panic!("expected {expected} error, got success")
    };
    assert_eq!(class, expected);
}

fn assert_error_message(sample: &CacheScenarioSample, expected: &str) {
    let SemanticOutcome::Error { message, .. } = &sample.semantic_observation else {
        panic!("expected error {expected:?}, got success")
    };
    assert_eq!(message, expected);
}

fn assert_error_contains(sample: &CacheScenarioSample, expected: &str) {
    let SemanticOutcome::Error { message, .. } = &sample.semantic_observation else {
        panic!("expected error containing {expected}, got success")
    };
    assert!(message.contains(expected), "{message:?} lacks {expected:?}");
}

fn error_class(error: &MagError) -> &'static str {
    match error {
        MagError::Syntax(_) => "syntax",
        MagError::Lex(_) => "lex",
        MagError::Parse(_) => "parse",
        MagError::Eval(_) => "eval",
        MagError::Budget(_) => "budget",
        MagError::Type(_) => "type",
        MagError::Unresolved(_) => "unresolved",
        MagError::Arity { .. } => "arity",
    }
}

fn nanos(duration: std::time::Duration) -> u64 {
    duration.as_nanos().min(u128::from(u64::MAX)) as u64
}
