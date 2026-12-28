use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("mag-cli-{name}-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).expect("create fixture");
        Self { root }
    }

    fn write(&self, relative: &str, source: &str) -> PathBuf {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(&path, source).expect("write fixture");
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mag"))
        .args(args)
        .output()
        .expect("run mag")
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout is one JSON document")
}

fn json_stderr(output: &Output) -> Value {
    serde_json::from_slice(&output.stderr).expect("stderr is one JSON diagnostic")
}

fn compile_args<'a>(root: &'a Path, extra: &'a [&'a str]) -> Vec<&'a str> {
    let mut args = vec!["compile", "main.mag", "--source-dir"];
    args.push(root.to_str().expect("utf8 fixture path"));
    args.extend_from_slice(extra);
    args
}

#[test]
fn compiles_with_caller_supplied_module_root_and_host_input() {
    let fixture = Fixture::new("success");
    let modules = fixture.root.join("modules");
    fs::create_dir_all(&modules).expect("modules");
    fixture.write(
        "modules/contracts.mag",
        "type Scheme {input_tags: List<String>, outputs: List<String>}\ntype Contract {identity: String, type_scheme: Scheme}\nlet contracts = host_input(\"factory_contracts\", type_tag<List<Contract>>())",
    );
    fixture.write(
        "main.mag",
        r#"import contracts.{}
type Result {contracts: List<contracts.Contract>}
artifact(Result {contracts: contracts.contracts})"#,
    );
    let contracts = fixture.write(
        "contracts.json",
        r#"[{
  "identity": "example.factory.echo",
  "implementation": "echo",
  "params": {},
  "type_scheme": {"variables": [], "inputs": {}, "input_tags": [], "outputs": []},
  "signals": []
}]"#,
    );
    let input = format!("factory_contracts={}", contracts.display());
    let output = run(&compile_args(
        &fixture.root,
        &[
            "--module-root",
            modules.to_str().expect("modules path"),
            "--input",
            &input,
        ],
    ));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = json_stdout(&output);
    assert_eq!(body["contracts"].as_array().map(Vec::len), Some(1));
    assert!(output.stderr.is_empty());
}

#[test]
fn profile_is_opt_in_machine_readable_and_separate_from_the_artifact() {
    let fixture = Fixture::new("profile");
    fixture.write(
        "main.mag",
        "type Result {metadata: String}\nartifact(Result {metadata: \"application data\"})",
    );

    let ordinary = run(&compile_args(&fixture.root, &[]));
    assert_eq!(
        json_stdout(&ordinary),
        serde_json::json!({"metadata": "application data"})
    );
    assert!(ordinary.stderr.is_empty());

    let profiled = run(&compile_args(&fixture.root, &["--profile"]));
    assert!(profiled.status.success());
    assert_eq!(
        json_stdout(&profiled),
        serde_json::json!({"metadata": "application data"})
    );
    let profile = json_stderr(&profiled);
    assert!(profile["phases"]["entry_evaluate_ns"].is_u64());
    assert!(profile["counters"]["evaluator_steps"].is_u64());
}

#[test]
fn syntax_type_and_evaluation_failures_are_structured() {
    for (name, source, code, stage) in [
        ("syntax", "artifact(", "MAG2001", "parser"),
        (
            "type",
            "artifact(1 + \"x\")",
            "type_error",
            "typecheck",
        ),
        (
            "evaluation",
            "type Failure {kind: String, message: String}\nfail(Failure {kind: \"application\", message: \"requested failure\"})",
            "evaluation_error",
            "evaluate",
        ),
    ] {
        let fixture = Fixture::new(name);
        fixture.write("main.mag", source);
        let output = run(&compile_args(&fixture.root, &[]));
        assert!(!output.status.success(), "{name} unexpectedly succeeded");
        assert!(output.stdout.is_empty(), "{name} produced a result value");
        assert!(!output.stderr.is_empty(), "{name} needs human stderr");
        let body = json_stderr(&output);
        assert_eq!(body["code"], code);
        assert_eq!(body["stage"], stage);
        assert!(body["message"].is_string());
        if name == "syntax" {
            assert_eq!(
                body["diagnostic"]["path"],
                fixture.root.join("main.mag").display().to_string()
            );
            assert_eq!(body["diagnostic"]["source"], source);
            assert_eq!(body["diagnostic"]["span"]["start"], source.len());
            assert_eq!(body["diagnostic"]["span"]["end"], source.len());
        }
    }
}

#[test]
fn profiling_does_not_change_failure_stdout_or_diagnostic() {
    let fixture = Fixture::new("profile-failure");
    fixture.write("main.mag", "artifact(1 + \"x\")");

    let ordinary = run(&compile_args(&fixture.root, &[]));
    let profiled = run(&compile_args(&fixture.root, &["--profile"]));

    assert!(!ordinary.status.success());
    assert!(!profiled.status.success());
    assert!(ordinary.stdout.is_empty());
    assert_eq!(profiled.stdout, ordinary.stdout);
    let ordinary_diagnostic = json_stderr(&ordinary);
    let profiled_diagnostic = json_stderr(&profiled);
    for field in ["code", "stage", "message", "path", "diagnostic"] {
        assert_eq!(profiled_diagnostic[field], ordinary_diagnostic[field]);
    }
    assert!(ordinary_diagnostic.get("profile").is_none());
    assert!(profiled_diagnostic["profile"]["total_duration_ns"].is_u64());
    assert!(profiled_diagnostic["profile"]["phases"]["checking_ns"].is_u64());
}

#[test]
fn required_module_syntax_diagnostic_owns_its_snapshot() {
    let fixture = Fixture::new("module-diagnostic");
    let module = fixture.write("bad.mag", "[λ]");
    fixture.write("main.mag", "import bad.{}\nartifact(())");
    let output = run(&compile_args(&fixture.root, &[]));
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let body = json_stderr(&output);
    assert_eq!(body["code"], "MAG1001");
    assert_eq!(
        body["diagnostic"]["path"],
        module
            .canonicalize()
            .expect("canonical module")
            .display()
            .to_string()
    );
    assert_eq!(body["diagnostic"]["source"], "[λ]");
    assert_eq!(body["diagnostic"]["span"]["start"], 1);
    assert_eq!(body["diagnostic"]["span"]["end"], 3);
}

#[test]
fn path_and_host_input_failures_are_structured() {
    let fixture = Fixture::new("paths");
    fixture.write("main.mag", "artifact(())");
    let missing = fixture.root.join("missing.json");
    let input = format!("data={}", missing.display());
    let output = run(&compile_args(&fixture.root, &["--input", &input]));
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let body = json_stderr(&output);
    assert_eq!(body["code"], "input_read");
    assert_eq!(body["path"], missing.to_str().expect("missing path"));
}

#[test]
fn compiler_limits_are_overridable_from_the_cli() {
    let fixture = Fixture::new("limits");
    fixture.write(
        "main.mag",
        r#"let identity: fn(Int) -> Int = |value| => value
let first_value = identity(1)
let second_value = identity(1)
artifact([first_value, second_value])"#,
    );

    for (flag, value) in [
        ("--evaluation-step-limit", "1"),
        ("--call-depth-limit", "0"),
        ("--expression-depth-limit", "1"),
    ] {
        let output = run(&compile_args(&fixture.root, &[flag, value]));
        assert!(
            !output.status.success(),
            "{flag} did not constrain evaluation"
        );
        assert!(output.stdout.is_empty());
        assert_eq!(json_stderr(&output)["code"], "evaluation_budget");
    }

    let output = run(&compile_args(
        &fixture.root,
        &["--memoized-call-limit", "0", "--profile"],
    ));
    assert!(output.status.success());
    assert_eq!(json_stdout(&output), serde_json::json!([1, 1]));
    let body = json_stderr(&output);
    let counters = &body["counters"];
    assert_eq!(counters["memoized_call_hits"], 0);
    assert_eq!(counters["memoized_call_stores"], 0);
}

#[test]
fn command_surface_has_no_execute_or_run_operation() {
    for forbidden in ["execute", "run"] {
        let output = run(&[forbidden]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("unrecognized subcommand"), "{stderr}");
    }

    let help = run(&["--help"]);
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("compile"));
    assert!(!stdout
        .lines()
        .any(|line| line.trim_start().starts_with("execute")));
    assert!(!stdout
        .lines()
        .any(|line| line.trim_start().starts_with("run")));

    let compile_help = run(&["compile", "--help"]);
    assert!(compile_help.status.success());
    let stdout = String::from_utf8_lossy(&compile_help.stdout);
    assert!(stdout.contains("artifact"), "{stdout}");
    assert!(!stdout.contains("resulting graph"), "{stdout}");
}

fn build_at(cwd: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mag"))
        .current_dir(cwd)
        .args(["build", "main.mag"])
        .args(extra)
        .output()
        .expect("run project build")
}

#[test]
fn project_is_explicit_or_cwd_and_never_discovered_upwards() {
    let fixture = Fixture::new("project-selection");
    fixture.write("mag.toml", "");
    fixture.write("main.mag", "type Result {a: Int}\nartifact(Result {a: 1})");
    fs::create_dir(fixture.root.join("child")).unwrap();
    let output = build_at(&fixture.root, &["--no-cache"]);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(output.stdout, b"{\"a\":1}\n");
    assert!(!fixture.root.join(".mag").exists());
    let output = build_at(&fixture.root.join("child"), &[]);
    assert_eq!(json_stderr(&output)["code"], "project_read");
    assert!(output.stdout.is_empty());
    let output = build_at(&fixture.root.join("child"), &["--project", ".."]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"{\"a\":1}\n");
}

#[test]
fn project_manifest_is_strict_and_input_stage() {
    let fixture = Fixture::new("project-manifest");
    fixture.write("main.mag", "artifact(1)");
    for (manifest, code) in [
        ("version = 2", "project_version"),
        ("targets = []", "project_config"),
        ("module-roots = 3", "project_config"),
        ("version = ", "project_config"),
    ] {
        fixture.write("mag.toml", manifest);
        let output = build_at(&fixture.root, &[]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(json_stderr(&output)["code"], code);
        assert_eq!(json_stderr(&output)["stage"], "input");
    }
}

#[test]
fn project_roots_and_host_inputs_are_anchored_to_project() {
    let fixture = Fixture::new("project-roots");
    let installed = Path::new(env!("CARGO_MANIFEST_DIR")).join("lib");
    fixture.write(
        "mag.toml",
        &format!("version = 1\nmodule-roots = [\"lib\", {:?}]", installed),
    );
    fixture.write("lib/value.mag", "let number = 7");
    fixture.write("extra/other.mag", "let number = 8");
    fixture.write("local.mag", "let number = 9");
    fixture.write(
        "main.mag",
        r#"import value.{}
import other.{}
import local.{}
artifact([value.number, other.number, local.number, host_input("data", type_tag<Int>())])"#,
    );
    fixture.write("data.json", "42");
    fs::create_dir(fixture.root.join("child")).unwrap();
    let output = build_at(
        &fixture.root.join("child"),
        &[
            "--project",
            "..",
            "--module-root",
            "extra",
            "--input",
            "data=data.json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"[7,8,9,42]\n");
    let output = build_at(
        &fixture.root,
        &[
            "--module-root",
            "extra",
            "--input",
            "data=data.json",
            "--input",
            "data=data.json",
        ],
    );
    assert_eq!(json_stderr(&output)["code"], "input_duplicate");
    let output = build_at(
        &fixture.root,
        &["--module-root", "absent", "--input", "data=absent.json"],
    );
    assert_eq!(json_stderr(&output)["code"], "path_unavailable");
    let output = build_at(&fixture.root, &["--input", "data=absent.json"]);
    assert_eq!(json_stderr(&output)["code"], "input_read");
}

#[test]
fn project_limits_and_profile_match_cold_compile() {
    let fixture = Fixture::new("project-limits");
    fixture.write("mag.toml", "");
    fixture.write(
        "main.mag",
        "let id: fn(Int) -> Int = |x| => x\nartifact([id(1), id(1)])",
    );
    for flags in [
        vec!["--evaluation-step-limit", "1"],
        vec!["--call-depth-limit", "0"],
        vec!["--expression-depth-limit", "1"],
        vec!["--memoized-call-limit", "0", "--profile"],
    ] {
        let build = build_at(&fixture.root, &flags);
        let cold = run(&compile_args(&fixture.root, &flags));
        assert_eq!(build.status.success(), cold.status.success());
        assert_eq!(build.stdout, cold.stdout);
        if !build.status.success() {
            assert_eq!(json_stderr(&build), json_stderr(&cold));
        } else {
            assert_eq!(
                json_stderr(&build)["counters"],
                json_stderr(&cold)["counters"]
            );
        }
    }
}

#[test]
fn project_build_replays_exact_bytes_with_real_executable_identity_and_zero_work() {
    use sha2::{Digest, Sha256};
    let fixture = Fixture::new("project-cache");
    fixture.write("mag.toml", "");
    fixture.write(
        "main.mag",
        "import value.{}\ntype Result {value: Int, text: String}\nartifact(Result {value: value.number, text: read(\"note.txt\")})",
    );
    fixture.write("value.mag", "let number = 7");
    fixture.write("note.txt", "hello\nworld");
    let cold = run(&compile_args(&fixture.root, &[]));
    let population = build_at(&fixture.root, &["--profile"]);
    assert!(population.status.success());
    assert_eq!(population.stdout, cold.stdout);
    assert_eq!(json_stderr(&population)["cache"]["status"], "miss");
    assert!(
        json_stderr(&population)["counters"]["evaluator_steps"]
            .as_u64()
            .unwrap()
            > 0
    );
    let executable_hash = format!(
        "{:x}",
        Sha256::digest(fs::read(env!("CARGO_BIN_EXE_mag")).unwrap())
    );
    assert!(fixture
        .root
        .join(".mag/cache/v2")
        .join(executable_hash)
        .is_dir());
    fixture.write(
        "mag.toml",
        "# Same effective configuration\nversion = 1\nmodule-roots = []\n",
    );
    fixture.write("unrelated.txt", "changed");
    let hit = build_at(&fixture.root, &["--profile"]);
    assert!(hit.status.success());
    assert_eq!(hit.stdout, cold.stdout);
    assert_eq!(json_stderr(&hit)["cache"]["status"], "hit");
    assert_eq!(
        json_stderr(&hit)["counters"],
        serde_json::to_value(mag::profile::OperationCounters::default()).unwrap()
    );
    assert_eq!(
        json_stderr(&hit)["phases"],
        serde_json::to_value(mag::profile::PhaseDurations::default()).unwrap()
    );
    let bypass = build_at(&fixture.root, &["--no-cache", "--profile"]);
    assert_eq!(bypass.stdout, hit.stdout);
    assert_eq!(json_stderr(&bypass)["cache"]["status"], "bypass");
    assert!(
        json_stderr(&bypass)["counters"]["evaluator_steps"]
            .as_u64()
            .unwrap()
            > 0
    );
    fixture.write("note.txt", "different");
    let changed = build_at(&fixture.root, &["--profile"]);
    assert_eq!(json_stderr(&changed)["cache"]["status"], "miss");
    assert_ne!(changed.stdout, hit.stdout);
    fixture.write("note.txt", "hello\nworld");
    assert_eq!(
        json_stderr(&build_at(&fixture.root, &["--profile"]))["cache"]["status"],
        "hit"
    );
}

#[test]
fn project_preparation_errors_still_precede_a_seeded_cache_hit() {
    let fixture = Fixture::new("project-cache-inputs");
    fixture.write("mag.toml", "");
    fixture.write("main.mag", "artifact(1)");
    fixture.write("data.json", "{\"unused\":1}");
    let flags = ["--input", "data=data.json", "--profile"];
    assert_eq!(
        json_stderr(&build_at(&fixture.root, &flags))["cache"]["status"],
        "miss"
    );
    fixture.write("data.json", "{\"unused\":2}");
    assert_eq!(
        json_stderr(&build_at(&fixture.root, &flags))["cache"]["status"],
        "miss"
    );
    fixture.write("data.json", "{\"unused\":1}");
    assert_eq!(
        json_stderr(&build_at(&fixture.root, &flags))["cache"]["status"],
        "hit"
    );
    fixture.write("data.json", "not json");
    let failed = build_at(&fixture.root, &flags);
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    assert_eq!(json_stderr(&failed)["code"], "input_json");
    fixture.write("mag.toml", "version = 99");
    assert_eq!(
        json_stderr(&build_at(&fixture.root, &flags))["code"],
        "project_version"
    );
}

#[test]
fn inspect_checks_a_file_in_context_without_requiring_an_artifact() {
    let f = Fixture::new("inspect");
    let source = f.root.to_str().unwrap();
    f.write(
        "main.mag",
        r#"import support.{twice}
let count_items = host_input("number", type_tag<Int>())
let values = [twice(count_items)]
values
"#,
    );
    f.write(
        "support.mag",
        "let twice: fn(Int) -> Int = |x| => int_mul(x, 2)",
    );
    let typed = run(&["type", "main.mag", "--source-dir", source]);
    let mut expected = serde_json::json!({
        "bindings": [{"name": "count_items", "type": "Int"}, {"name": "values", "type": "List<Int>"}],
        "type": "List<Int>"
    });
    assert_eq!(json_stdout(&typed), expected);
    let input = format!("number={}", f.write("data.json", "7").display());
    let args = [
        "eval",
        "main.mag",
        "--source-dir",
        source,
        "--input",
        &input,
    ];
    expected["value"] = serde_json::json!([14]);
    assert_eq!(json_stdout(&run(&args)), expected);
    f.write(
        "support.mag",
        "let twice: fn(Int) -> Int = |x| => int_mul(x, 3)",
    );
    expected["value"] = serde_json::json!([21]);
    assert_eq!(json_stdout(&run(&args)), expected);
    assert!(!f.root.join(".mag").exists());
    assert!(!run(&compile_args(&f.root, &["--input", &input]))
        .status
        .success());
}

#[test]
fn inspection_distinguishes_a_missing_expression_from_a_unit_value() {
    let f = Fixture::new("bindings");
    let source = f.root.to_str().unwrap();
    f.write("main.mag", "let (?): fn(Int) -> Int = |x| => int_mul(x, x)");
    let inspect = |mode: &str| run(&[mode, "main.mag", "--source-dir", source]);
    assert_eq!(
        json_stdout(&inspect("type")),
        serde_json::json!({
            "bindings": [{"name": "?", "type": "fn(Int) -> Int"}]
        })
    );
    assert!(json_stderr(&inspect("eval"))["message"]
        .as_str()
        .unwrap()
        .contains("final expression"));
    f.write("main.mag", "()");
    assert_eq!(
        json_stdout(&inspect("eval")),
        serde_json::json!({
            "bindings": [], "type": "Unit", "value": null
        })
    );
    f.write("main.mag", "let helper: fn(Int) -> Int = |x| => x\nhelper");
    assert_eq!(json_stdout(&inspect("type"))["type"], "fn(Int) -> Int");
    assert!(json_stderr(&inspect("eval"))["message"]
        .as_str()
        .unwrap()
        .contains("serialize"));
}

#[test]
fn documentation_follows_forwarded_types_and_overloaded_operators_without_evaluation() {
    let f = Fixture::new("docs");
    let root = f.root.to_str().unwrap();
    f.write(
        "api.mag",
        r#"import helpers as h
alias Data<A> = h.Data<A>
let `>>>` = h.`>>>`
let `again.here` = `>>>`
"#,
    );
    f.write(
        "helpers.mag",
        r#"import missing.{unused}
// Carries a tagged value.
type Data<T> = Item {value: T} | Empty
let required = host_input("required", type_tag<String>())
// Integer overload.
// A second line.
let `>>>`: fn(Int) -> Int =
  |a| => a
// Text overload.
let `>>>`: fn(String) -> String = |a| => a
"#,
    );
    let query = |mode: &str, name: &str| run(&[mode, name, "--module-root", root]);
    let browse = String::from_utf8(query("browse", "helpers").stdout).unwrap();
    assert_eq!(
        browse,
        "type Data<T>\nlet required\nlet `>>>`: fn(Int) -> Int\nlet `>>>`: fn(String) -> String\n"
    );
    let doc = String::from_utf8(query("doc", "api.>>>").stdout).unwrap();
    assert!(doc.contains("let `>>>` = h.`>>>`"));
    assert!(doc.contains(
        "// Integer overload.\n// A second line.\nlet `>>>`: fn(Int) -> Int =\n  |a| => a"
    ));
    assert!(doc.contains("// Text overload."));
    assert!(!doc.contains("host_input"));
    let local = String::from_utf8(query("doc", "api.`again.here`").stdout).unwrap();
    assert!(local.contains(&doc));
    let data = String::from_utf8(query("doc", "api.Data").stdout).unwrap();
    assert!(data.contains("// Carries a tagged value.\ntype Data<T> = Item {value: T} | Empty"));
    assert_eq!(
        json_stderr(&query("doc", "helpers.unused"))["code"],
        "type_error"
    );
}

#[test]
fn doc_points_to_the_declaring_module_without_exporting_imports() {
    let f = Fixture::new("signature-import");
    let root = f.root.to_str().unwrap();
    f.write("messages.mag", "type Envelope {text: String}");
    f.write(
        "api.mag",
        "import messages.{Envelope as Reply}\nlet echo: fn(Reply) -> Reply = |x| => x",
    );
    let doc = |name| run(&["doc", name, "--module-root", root]);
    let result = doc("api.Reply");
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(json_stderr(&result)["message"]
        .as_str()
        .unwrap()
        .contains("mag doc messages.Envelope"));
    assert!(doc("messages.Envelope").status.success());

    f.write("messages.mag", "import other.{Envelope}");
    assert!(!json_stderr(&doc("api.Reply"))["message"]
        .as_str()
        .unwrap()
        .contains("mag doc"));
}

#[test]
fn source_preserves_the_whole_module_without_parsing_or_loading_imports() {
    let f = Fixture::new("source");
    let root = f.root.to_str().unwrap();
    let read = || run(&["source", "music.show", "--module-root", root]);
    for text in [
        "// Café\r\nimport missing.{act}\r\nlet lineup = [act]\r\nlineup",
        "let unfinished =\n\n",
        "",
    ] {
        f.write("music/show.mag", text);
        let output = read();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, text.as_bytes());
    }
}

#[test]
fn source_respects_local_overrides_and_rejects_ambiguous_modules() {
    let f = Fixture::new("source-roots");
    let other = Fixture::new("source-other");
    let roots = [f.root.clone(), other.root.clone()];
    f.write("core/map.mag", "// local copy");
    assert_eq!(
        mag::inspect::source(&roots, "core.map").unwrap(),
        "// local copy"
    );
    other.write("core/map.mag", "// second copy");
    let result = run(&[
        "source",
        "core.map",
        "--module-root",
        f.root.to_str().unwrap(),
        "--module-root",
        other.root.to_str().unwrap(),
    ]);
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(json_stderr(&result)["message"]
        .as_str()
        .unwrap()
        .contains("module core.map is ambiguous"));
}

#[test]
fn the_guide_and_library_can_be_queried_from_an_empty_directory() {
    let f = Fixture::new("bundled");
    let ask = |args: &[&str]| {
        let reply = Command::new(env!("CARGO_BIN_EXE_mag"))
            .current_dir(&f.root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            reply.status.success(),
            "{}",
            String::from_utf8_lossy(&reply.stderr)
        );
        String::from_utf8(reply.stdout).unwrap()
    };
    assert_eq!(ask(&["guide"]), mag::GUIDE);
    assert_eq!(
        ask(&["source", "core.map"]),
        include_str!("../lib/core/map.mag")
    );
    assert!(ask(&["browse", "core.map"]).contains("let insert<K, V>:"));
    assert!(ask(&["doc", "core.map.insert"]).contains("__map_insert("));
    assert_eq!(fs::read_dir(&f.root).unwrap().count(), 0);
}
