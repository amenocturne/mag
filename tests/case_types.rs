use mag::{CompileRequest, CompilerOptions};
use serde_json::{json, Value};
use std::path::Path;

fn compile(source: &str) -> Result<Value, mag::error::MagError> {
    mag::compile(
        CompileRequest {
            source,
            source_dir: Path::new("."),
            inputs: json!({}),
            module_roots: &[Path::new(env!("CARGO_MANIFEST_DIR")).join("lib")],
            options: CompilerOptions::default(),
        },
        None,
    )
}

#[test]
fn a_tagged_case_is_a_sum_with_only_its_own_constructor() {
    let output = compile(
        r#"
import core.type_shape.{type_shape, case_type}
type Decision = Approved(Unit) | Rejected(Unit)
let approved: Decision.Approved = Decision.Approved(())
let ordinary = Decision.Approved(())
let owner = type_evidence(type_tag<Decision>())
let narrow = type_evidence(type_tag<Decision.Approved>())
let tagged<T>: fn(T) -> TypeDescriptor = |value| => type_evidence(type_tag<T>())
artifact {
  value: approved,
  inferred: (=)(owner, tagged(ordinary)),
  matched: match approved { case Decision.Approved(value) => true },
  cases: match type_shape(owner) {
    case Sum(sum) => map(|member| => (=)(case_type(owner, member), narrow), sum.constructors),
    case _ => fail("expected sum"),
  },
  accepts: [conforms(ordinary, narrow), conforms(Decision.Rejected(()), narrow)],
}
"#,
    )
    .unwrap();
    assert_eq!(
        output,
        json!({
            "value": {"constructor":"Approved", "value":null},
            "matched":true, "inferred":true, "cases":[true, false], "accepts":[true, false]
        })
    );
}

#[test]
fn an_inline_case_keeps_its_payload_and_owner_arguments() {
    let output = compile(r#"
type Decision<T> = Approved {score: T} | Rejected
let approved: Decision.Approved<Int> = Decision.Approved {score: 8}
let rejected: Decision.Rejected<Int> = Decision.Rejected
let score: fn(Decision.Approved.Payload<Int>) -> Int = |it| => it.score
artifact {
  result: match approved { case Approved(it) => score(it) },
  other: match rejected { case Rejected => "no" },
  tagged: type_evidence(type_tag<Decision.Approved<Int>>()),
  payload: type_evidence(type_tag<Decision.Approved.Payload<Int>>()),
  different: (=)(type_evidence(type_tag<Decision.Rejected<Int>>()), type_evidence(type_tag<Decision.Rejected<String>>())),
}
"#).unwrap();
    assert_eq!(output["result"], 8);
    assert_eq!(output["other"], "no");
    assert_eq!(output["different"], false);
    assert_ne!(output["tagged"], output["payload"]);
    assert_eq!(
        output["tagged"]["constructors"][0]["payload"],
        output["payload"]
    );
}

#[test]
fn no_implicit_narrowing_from_a_sum_another_case_or_another_owner() {
    for value in ["ordinary", "Decision.Rejected(())", "Other.Approved(())"] {
        let error = compile(&format!(
            r#"
type Decision = Approved(Unit) | Rejected(Unit)
type Other = Approved(Unit) | Rejected(Unit)
let ordinary = Decision.Approved(())
let takes: fn(Decision.Approved) -> Int = |value| => 1
artifact(takes({value}))
"#
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("Decision.Approved"), "{error}");
    }
}

#[test]
fn the_same_case_through_imports_and_a_contextual_call() {
    let output = compile(
        r#"
import core.types.{Result}
let takes: fn(Result.Ok<String, Int>) -> Int = |value| => match value { case Ok(it) => it }
let input: core.types.Result.Ok<String, Int> = Result.Ok(4)
artifact((takes(input), takes(Result.Ok(5))))
"#,
    )
    .unwrap();
    assert_eq!(output, json!([4, 5]));
}
