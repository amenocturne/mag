use mag::error::MagError;
use mag::{CompileRequest, CompilerLimits, CompilerOptions, FileCompileRequest};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

fn compile(source: &str, source_dir: &Path) -> Result<Value, MagError> {
    compile_with_limits(source, source_dir, CompilerLimits::default())
}

fn compile_with_limits(
    source: &str,
    source_dir: &Path,
    limits: CompilerLimits,
) -> Result<Value, MagError> {
    mag::compile(
        CompileRequest {
            source,
            source_dir,
            inputs: json!({}),
            module_roots: &[source_dir.to_path_buf()],
            options: CompilerOptions { limits },
        },
        None,
    )
}

/// Compiles `main.mag` of a directory that is also the only module root.
fn compile_main(root: &Path, inputs: Value) -> Result<Value, MagError> {
    compile_main_in(root, inputs, &[root.to_path_buf()])
}

fn compile_main_in(
    source_dir: &Path,
    inputs: Value,
    module_roots: &[PathBuf],
) -> Result<Value, MagError> {
    mag::compile_file(
        FileCompileRequest {
            source_dir,
            entry: "main.mag",
            inputs,
            module_roots,
            options: CompilerOptions::default(),
        },
        None,
    )
}

fn workspace(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("mag-language-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(path.join("core")).unwrap();
    path
}

#[test]
fn nominal_adts_construct_match_and_serialize_by_constructor() {
    let root = workspace("nominal-adts");
    let artifact = compile(
        r#"
        type Result<E, A> = Error(E) | Ok(A)
let result = Result<String, Int>.Ok(42)
artifact {value: result, equal: (=)(result, Result<String, Int>.Ok(42)), different: (=)(result, Result<String, Int>.Error("42")), rendered: match result { case Error(error) => error, case Ok(answer) => str(answer) }}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(
        artifact,
        json!({
            "value": {"constructor": "Ok", "value": 42},
            "equal": true,
            "different": false,
            "rendered": "42",
        })
    );
}

#[test]
fn nominal_adt_construction_checks_the_selected_payload_type() {
    let root = workspace("nominal-adt-payload");
    let error = compile(
        r#"
        type Choice = Number(Int)
artifact(Choice.Number("not an integer"))
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("expected Int, got String"), "{error}");
}

#[test]
fn type_declarations_reject_duplicate_generic_parameters() {
    let root = workspace("duplicate-type-generics");
    let error = compile("type Bad<T, T> = Wrap(T)\nartifact {}", &root)
        .unwrap_err()
        .to_string();
    assert!(error.contains("duplicate generic parameter T"), "{error}");

    let error = compile(
        "let identity<T, T>: fn(T) -> T = |value| => value\nartifact(identity(1))",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("duplicate generic parameter T"), "{error}");
}

#[test]
fn an_inner_type_parameter_may_not_reuse_the_name_of_an_outer_one() {
    let root = workspace("nested-type-parameters");
    let error = compile(
        r#"let outer<T>: fn(T) -> Int = |x| => {
  let bad<T>: fn(T) -> T = |y| => x
  bad(3)
}
artifact(outer("s"))"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("type parameter T of bad reuses the name of a type parameter of outer"),
        "{error}"
    );
    assert!(error.contains("<memory>:2:11"), "{error}");
    assert!(
        error.contains("T of outer declared here at <memory>:1:11"),
        "{error}"
    );
}

#[test]
fn a_type_parameter_may_not_reuse_a_name_from_any_level_around_it() {
    let root = workspace("deeply-nested-type-parameters");
    let error = compile(
        r#"let outer<A, T>: fn(A, T) -> Int = |a, x| => {
  let middle<B>: fn(B) -> Int = |b| => {
    let choose = ((|flag| => {
      let inner<C, T>: fn(C, T) -> T = |c, y| => y
      inner(1, 2)
    }): fn(Bool) -> Int)
    choose(true)
  }
  middle(1)
}
artifact(outer(1, "s"))"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("type parameter T of inner reuses the name of a type parameter of outer"),
        "{error}"
    );
    assert!(error.contains("<memory>:4:20"), "{error}");
}

#[test]
fn functions_that_are_not_nested_may_share_type_parameter_names() {
    let root = workspace("sibling-type-parameters");
    let artifact = compile(
        r#"type Box<T> {value: T}
let first<T>: fn(T) -> T = |x| => {
  let left<U>: fn(U) -> U = |y| => y
  let right<U>: fn(U) -> U = |y| => y
  left(right(x))
}
let second<T>: fn(T) -> Box<T> = |x| => Box<T> {value: first(x)}
artifact(second("s"))"#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"value": "s"}));
}

#[test]
fn nominal_adt_descriptors_schemas_and_ids_include_owner_arguments() {
    let root = workspace("nominal-adt-evidence");
    let artifact = compile(
        r#"
        type Result<E, A> = Ok(A) | Error(E)
artifact {text: type_evidence(type_tag<Result<String, Int>>()), bool: type_evidence(type_tag<Result<Bool, Int>>()), text_id: type_id(type_evidence(type_tag<Result<String, Int>>())), bool_id: type_id(type_evidence(type_tag<Result<Bool, Int>>())), schema: type_schema(type_tag<Result<String, Int>>())}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(artifact["text"]["kind"], "adt");
    assert_eq!(artifact["text"]["name"], "<program>.Result");
    assert_eq!(artifact["text"]["constructors"][0]["name"], "Error");
    assert_eq!(artifact["text"]["constructors"][1]["name"], "Ok");
    assert_ne!(artifact["text_id"], artifact["bool_id"]);
    assert_eq!(artifact["schema"]["version"], 2);
    assert_eq!(artifact["schema"]["root"]["kind"], "adt");
    assert_eq!(artifact["schema"]["root"]["name"], "<program>.Result");
    assert_eq!(artifact["schema"]["root"]["owner_id"], artifact["text_id"]);
}

/// Compiles a program that uses the core library.
fn compile_with_core(source: &str) -> Result<Value, MagError> {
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

const SHAPES: &str = r#"
import core.type_shape.{TypeShape, type_shape}
type Box<T> {value: T, count: Int}
alias Alias<T> = Box<T>
newtype Label<T> = List<T>
type Choice<T> = Text(T) | Pair {left: Int, right: T} | Nothing
let evidence<T>: fn() -> TypeDescriptor = | | => type_evidence(type_tag<T>())
let shape<T>: fn() -> TypeShape = | | => type_shape(evidence<T>())
"#;

#[test]
fn a_type_shape_shows_one_layer_of_every_kind_of_type() {
    let artifact = compile_with_core(&format!(
        r#"{SHAPES}
let part: fn(TypeDescriptor) -> TypeDescriptor = |it| => it
artifact {{
  primitives: [
    shape<Unit>(), shape<Bool>(), shape<Int>(), shape<Float>(), shape<String>(), shape<JsonValue>(),
  ],
  record: shape<Box<Bool>>(),
  alias: (=)(shape<Alias<Bool>>(), shape<Box<Bool>>()),
  newtype_: shape<Label<Bool>>(),
  sum: shape<Choice<Bool>>(),
  list: shape<List<Bool>>(),
  set: shape<Set<Bool>>(),
  map: shape<Map<String, Bool>>(),
  product: shape<(Bool, String, (Bool, Bool))>(),
  a_map_is_no_pair: (=)(shape<Map<Bool, Bool>>(), shape<(Bool, Bool)>()),
  // The parts are types like any other.
  inner: match shape<Label<Box<Bool>>>() {{
    case Newtype(outer) => match type_shape(outer.target) {{
      case List(item) => type_shape(item),
      case _ => fail("no list"),
    }},
    case _ => fail("no newtype"),
  }},
}}
"#
    ))
    .unwrap();

    let primitive = |name: &str| json!({"kind": "primitive", "name": name});
    let (bool, int, string) = (primitive("Bool"), primitive("Int"), primitive("String"));
    let shape = |kind: &str, value: Value| json!({"constructor": kind, "value": value});
    let names = ["Unit", "Bool", "Int", "Float", "String", "JsonValue"];
    assert_eq!(
        artifact["primitives"],
        json!(names.map(|name| shape("Primitive", json!(name))))
    );
    let record = shape(
        "Record",
        json!({
            "name": "<program>.Box",
            "arguments": [bool],
            // By name, not as they are declared.
            "fields": [{"name": "count", "type": int}, {"name": "value", "type": bool}],
        }),
    );
    assert_eq!(artifact["record"], record);
    assert_eq!(artifact["inner"], record);
    assert_eq!(artifact["alias"], true);
    assert_eq!(
        artifact["newtype_"],
        shape(
            "Newtype",
            json!({
                "name": "<program>.Label",
                "arguments": [bool],
                "target": {"kind": "list", "item": bool},
            })
        )
    );
    let sum = &artifact["sum"];
    assert_eq!(sum["constructor"], "Sum");
    assert_eq!(sum["value"]["name"], "<program>.Choice");
    assert_eq!(sum["value"]["arguments"], json!([bool]));
    let constructors = sum["value"]["constructors"].as_array().unwrap();
    assert_eq!(
        constructors[0],
        json!({"name": "Nothing", "type": primitive("Unit")})
    );
    assert_eq!(constructors[1]["name"], "Pair");
    assert_eq!(constructors[1]["type"]["name"], "<program>:Choice.Pair");
    assert_eq!(constructors[2], json!({"name": "Text", "type": bool}));
    assert_eq!(artifact["list"], shape("List", bool.clone()));
    assert_eq!(artifact["set"], shape("Set", bool.clone()));
    assert_eq!(
        artifact["map"],
        shape("Map", json!({"key": string, "value": bool}))
    );
    assert_eq!(
        artifact["product"],
        shape(
            "Product",
            json!([bool, string, {"kind": "product", "items": [bool, bool]}])
        )
    );
    assert_eq!(artifact["a_map_is_no_pair"], false);
}

#[test]
fn a_library_can_print_and_search_types_by_their_shape() {
    let artifact = compile_with_core(&format!(
        r#"{SHAPES}
import core.type_shape.{{TypeMember}}
let joined: fn(List<String>) -> String = |texts| => fold(
  |all, text| => if (=)(all, "") then text else str(all, ", ", text), "", texts,
)
let named: fn(String, List<TypeDescriptor>) -> String = |name, arguments| =>
  if (=)(count(arguments), 0) then name else str(name, "<", joined(map(show, arguments)), ">")
let show: fn(TypeDescriptor) -> String = |it| => match type_shape(it) {{
  case Primitive(name) => name,
  case Record(record) => named(record.name, record.arguments),
  case Newtype(newtype_) => named(newtype_.name, newtype_.arguments),
  case Sum(sum) => named(sum.name, sum.arguments),
  case List(item) => named("List", [item]),
  case Set(item) => named("Set", [item]),
  case Map(entry) => named("Map", [entry.key, entry.value]),
  case Product(parts) => str("(", joined(map(show, parts)), ")"),
}}
let types: fn(List<TypeMember>) -> List<TypeDescriptor> = |members| => map(|member| => member.type, members)
let parts: fn(TypeDescriptor) -> List<TypeDescriptor> = |it| => match type_shape(it) {{
  case Primitive(_) => [],
  case Record(record) => types(record.fields),
  case Newtype(newtype_) => [newtype_.target],
  case Sum(sum) => types(sum.constructors),
  case List(item) => [item],
  case Set(item) => [item],
  case Map(entry) => [entry.key, entry.value],
  case Product(items) => items,
}}
let mentions: fn(TypeDescriptor, TypeDescriptor) -> Bool = |it, wanted| =>
  if (=)(it, wanted) then true else {{
    not((=)(count(filter(|part| => mentions(part, wanted), parts(it))), 0))
  }}
let nested = evidence<Map<String, List<Choice<(Label<Bool>, Set<Int>)>>>>()
artifact {{
  shown: show(nested),
  found: map(|wanted| => mentions(nested, wanted), [evidence<Bool>(), evidence<Label<Bool>>(), evidence<Label<Int>>(), evidence<Float>()]),
}}
"#
    ))
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "shown": "Map<String, List<<program>.Choice<(<program>.Label<Bool>, Set<Int>)>>>",
            "found": [true, true, false, false],
        })
    );
}

#[test]
fn the_functions_that_make_a_type_shape_are_checked_against_each_other() {
    let program = |record: &str| {
        format!(
            r#"
type Pair {{left: Int, right: String}}
let field: fn(String, TypeDescriptor) -> String = |name, it| => name
let record: fn(String, List<TypeDescriptor>, List<{record}>) -> List<String> = |name, arguments, fields| => []
let whole: fn(String, List<TypeDescriptor>, TypeDescriptor) -> List<String> = |name, arguments, target| => []
let sum: fn(String, List<TypeDescriptor>, List<String>) -> List<String> = |name, arguments, constructors| => constructors
let one: fn(TypeDescriptor) -> List<String> = |it| => ["one"]
let two: fn(TypeDescriptor, TypeDescriptor) -> List<String> = |key, value| => ["two"]
let more: fn(List<TypeDescriptor>) -> List<String> = |items| => map(|it| => "more", items)
let primitive: fn(String) -> List<String> = |name| => [name]
let kinds = map(
  |it| => {{
    // Nothing states the type of this binding.
    let kind = __type_shape(it, field, primitive, record, whole, sum, one, one, two, more)
    kind
  }},
  [type_evidence(type_tag<Int>()), type_evidence(type_tag<Pair>()), type_evidence(type_tag<Set<Int>>())],
)
artifact(kinds)
"#
        )
    };
    let root = workspace("type-shape-makers");
    assert_eq!(
        compile(&program("String"), &root).unwrap(),
        json!([["Int"], [], ["one"]])
    );
    let error = compile(&program("Int"), &root).unwrap_err().to_string();
    assert!(error.contains("_ was String, got Int"), "{error}");
}

#[test]
fn a_list_type_and_a_schema_are_made_from_a_descriptor() {
    let root = workspace("descriptor-operations");
    let artifact = compile(
        r#"
type Box<T> {value: T}
alias Alias<T> = Box<T>
let listed = list_type(type_evidence(type_tag<Alias<Bool>>()))
artifact {
  listed: listed,
  descriptor_schema: descriptor_schema(listed),
  tag_schema: type_schema(type_tag<List<Box<Bool>>>()),
}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(artifact["listed"]["kind"], "list");
    assert_eq!(artifact["listed"]["item"]["name"], "<program>.Box");
    assert_eq!(artifact["descriptor_schema"], artifact["tag_schema"]);

    let error = compile(
        "artifact(type_schema(type_evidence(type_tag<String>())))",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("type_schema expects TypeTag"), "{error}");
}

#[test]
fn nominal_adt_checker_enforces_ownership_exhaustiveness_and_branch_uniformity() {
    let root = workspace("nominal-adt-errors");
    let declarations = r#"
      type First = Same(Int) | Other(String)
type Second = Same(Int) | Other(String)
let value = First.Same(1)
    "#;
    for (expression, expected) in [
        (
            "match value { case Same(x) => x }",
            "non-exhaustive match; missing Other",
        ),
        (
            "match value { case Same(x) => x, case Same(y) => y, case Other(z) => 0 }",
            "duplicate match arm for Same",
        ),
        (
            "match value { case Same(x) => x, case Foreign(z) => 0 }",
            "constructor Foreign is not a member of <program>.First",
        ),
        (
            "if true then 1 else \"no\"",
            "if branches must return one compatible type",
        ),
        ("(1: First)", "value does not conform to <program>.First"),
    ] {
        let source = format!("{declarations}\nartifact({expression})");
        let error = compile(&source, &root).unwrap_err().to_string();
        assert!(error.contains(expected), "{expression}: {error}");
    }
}

#[test]
fn an_anything_else_case_takes_the_constructors_without_a_case_of_their_own() {
    let root = workspace("anything-else");
    let artifact = compile(
        r#"
type Option<T> = Some(T) | None
type Step = Unit | Wait(Int) | Read(String) | Stop
let waits: fn(Step) -> Bool = |step| => match step { case Wait(_) => true, case _ => false }
let named: fn(Step) -> String = |step| => match step {
  case Step.Stop => "stop"
  case Step.Read(path) => path
  case _ => "other"
}
let steps = [Step.Unit, Step.Wait(1), Step.Read("a"), Step.Stop]
let listed<T>: fn(Option<T>) -> List<T> = |option| => match option { case Some(it) => [it], case _ => [] }
let whatever = map(|step| => match step { case _ => 1 }, steps)
// A name around the match is still there, and _ is no name for the value.
let nested = match Option.Some(Step.Stop) {
  case Some(step) => match step { case Wait(count) => count, case _ => count(named(step)) }
  case _ => 0
}
artifact((map(waits, steps), map(named, steps), listed(Option.Some(1)), listed(Option<Int>.None), whatever, nested))
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!([
            [false, true, false, false],
            ["other", "other", "a", "stop"],
            [1],
            [],
            [1, 1, 1, 1],
            4
        ])
    );
}

#[test]
fn an_anything_else_case_is_last_binds_nothing_and_has_something_to_take() {
    let root = workspace("anything-else-errors");
    for (cases, expected) in [
        (
            "case A => 1, case _ => 2, case B(x) => x",
            "case _ takes everything that is left, so it has to be the last case",
        ),
        (
            "case A => 1, case _ => 2, case _ => 3",
            "case _ takes everything that is left, so it has to be the last case",
        ),
        (
            "case A => 1, case B(x) => x, case C => 3, case _ => 4",
            "case _ can never be chosen, because every constructor of <program>.Letter has a case of its own; remove it",
        ),
        ("case A => 1, case _(x) => x", "write case _ =>"),
        ("case A => 1, case _() => 2", "write case _ =>"),
        ("case A => 1, case Letter._ => 2", "write case _ =>"),
        // The others are as strict as without it.
        (
            "case D => 1, case _ => 2",
            "constructor D is not a member of <program>.Letter; available constructors: A, B, C",
        ),
        ("case A => 1, case A => 2, case _ => 3", "duplicate match arm for A"),
        ("case B => 1, case _ => 2", "write case B(name) =>"),
        ("case A => 1, case _ => \"no\"", "expected Int, got String"),
        ("case A => 1, case C => 3", "non-exhaustive match; missing B"),
        ("case A => 1, case _ => _", "unresolved symbol: _"),
    ] {
        let source = format!(
            "type Letter = A | B(Int) | C\nlet value: fn(Letter) -> Int = |letter| => match letter {{ {cases} }}\nartifact(value(Letter.A))"
        );
        let error = compile(&source, &root).unwrap_err().to_string();
        assert!(error.contains(expected), "{cases}: {error}");
    }
    for (source, expected) in [
        (
            "artifact(match 1 { case _ => 2 })",
            "match expects an ADT value, got Int",
        ),
        (
            "type Letter = A | _\nartifact(1)",
            "a constructor cannot be called _",
        ),
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(error.contains(expected), "{source}: {error}");
    }
}

#[test]
fn integer_builtins_are_registered_typed_and_evaluated() {
    let root = workspace("integer-builtins");
    let artifact = compile(
        r#"
let product: Int = int_mul(6, 7)
let positive_gt: Bool = int_gt(8, 3)
let equal_gt: Bool = int_gt(3, 3)
let negative_gt: Bool = int_gt(2, 5)
artifact {
  product: product,
  positive_gt: positive_gt,
  equal_gt: equal_gt,
  negative_gt: negative_gt,
}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(
        artifact,
        json!({
            "product": 42,
            "positive_gt": true,
            "equal_gt": false,
            "negative_gt": false,
        })
    );
}

#[test]
fn integer_builtins_reject_non_integer_arguments() {
    let root = workspace("integer-builtin-types");
    for source in [
        r#"artifact(int_mul(2, "3"))"#,
        r#"artifact(int_gt("2", 3))"#,
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(error.contains("expected Int, got String"), "{error}");
    }
}

#[test]
fn int_mul_rejects_i64_overflow() {
    let root = workspace("int-mul-overflow");
    let error = compile("artifact(int_mul(9223372036854775807, 2))", &root)
        .unwrap_err()
        .to_string();

    assert!(
        error.contains("int_mul overflow: 9223372036854775807 * 2"),
        "{error}"
    );
}

#[test]
fn artifact_is_the_only_top_level_output() {
    let root = workspace("artifact");
    let artifact = compile(r#"artifact {answer: 42}"#, &root).unwrap();
    assert_eq!(artifact, json!({"answer":42}));
    assert!(compile("42", &root)
        .unwrap_err()
        .to_string()
        .contains("must return Artifact"));
}

fn check_origins(name: &str, source: &str, expected: Value) {
    let root = workspace(name);
    for memoized_calls in [0, 1, CompilerLimits::default().memoized_calls] {
        let limits = CompilerLimits {
            memoized_calls,
            ..CompilerLimits::default()
        };
        let result = compile_with_limits(source, &root, limits).unwrap();
        assert_eq!(result, expected, "memoized_calls={memoized_calls}");
    }
}

#[test]
fn record_origins_survive_references_but_are_fresh_on_each_construction() {
    check_origins(
        "record-origins",
        r#"
type Box<T> {value: T}
let make<T>: fn(T) -> Box<T> = |value| => Box<T> {value: value}
let copy<T>: fn(T) -> T = |item| => item
let same<T>: fn(T, T) -> Bool = |left, right| => same_origin(left, right)
let a: Box<Int> = make(7)
let b = make(7)
let holder = make(a)
let made = map(|item| => make(item), [7, 7])
let refs = map(|_| => a, [7, 7])
let factory: fn(Int) -> fn() -> Box<Int> = |value| => {
  let captured = make(value)
  | | => captured
}
let one = factory(7)
let two = factory(7)
artifact {
  serialized: a,
  equal: (=)(a, b),
  distinct: same(a, b),
  through_call: same(a, copy(a)),
  through_field: same(a, holder.value),
  mapped: same(first(made), first(remove_at(made, 0))),
  captured: same(first(refs), first(remove_at(refs, 0))),
  one_closure: same(one(), one()),
  two_closures: same(one(), two()),
}
"#,
        json!({
            "serialized":{"value":7}, "equal":true, "distinct":false,
            "through_call":true, "through_field":true, "mapped":false,
            "captured":true, "one_closure":true, "two_closures":false,
        }),
    );
}

#[test]
fn updating_a_record_reuses_unchanged_parts_through_wrappers() {
    check_origins(
        "record-update-origins",
        r#"
type Part {text: String}
type Choice = Selected(Part) | Missing
type Job {part: Part, parts: List<Part>, pair: (Part, Int), choice: Choice}
let a = Part {text:"x"}
let b = Part {text:"x"}
let job = Job {part:a, parts:[a], pair:(a, 1), choice:Choice.Selected(a)}
let edit<T>: fn(T, fn(T) -> T) -> T = |value, change| => change(value)
let same = edit(job, |j| => assoc(j, "part", assoc(j.part, "text", str("x", ""))))
let changed = edit(job, |j| => assoc(j, "part", assoc(j.part, "text", "z")))
let replaced = assoc(job, "part", b)
artifact {
  noop: same_origin(job, same),
  parent: same_origin(job, changed),
  child: same_origin(job.part, changed.part),
  untouched: same_origin(job.part, first(changed.parts)),
  equal_but_new: same_origin(job, replaced),
  replacement: same_origin(b, replaced.part),
  lists: [same_origin(job, assoc(job,"parts",[a])), same_origin(job, assoc(job,"parts",[b]))],
  tuples: [same_origin(job, assoc(job,"pair",(a,1))), same_origin(job, assoc(job,"pair",(b,1)))],
  sums: [same_origin(job, assoc(job,"choice",Choice.Selected(a))), same_origin(job, assoc(job,"choice",Choice.Selected(b)))],
}
"#,
        json!({
            "noop":true, "parent":false, "child":false, "untouched":true, "equal_but_new":false,
            "replacement":true, "lists":[true,false], "tuples":[true,false], "sums":[true,false],
        }),
    );
}

#[test]
fn putting_back_an_opaque_field_is_also_a_noop() {
    check_origins(
        "opaque-field-origins",
        r#"
type Holder {get: fn() -> Int, packed: PackedValue}
let closure: fn(Int) -> fn() -> Int = |n| => | | => n
let hide: fn(Int) -> PackedValue = |n| => pack(n)
let a = Holder {get: closure(1), packed: hide(1)}
artifact([
  same_origin(a, assoc(a, "get", a.get)),
  same_origin(a, assoc(a, "packed", a.packed)),
  same_origin(a, assoc(a, "get", closure(1))),
  same_origin(a, assoc(a, "packed", hide(1))),
])
"#,
        json!([true, true, false, false]),
    );
}

#[test]
fn same_origin_requires_two_records_of_one_type() {
    let root = workspace("same-origin-types");
    for source in [
        "artifact(same_origin(1, 1))",
        "type A {n:Int}\ntype B {n:Int}\nartifact(same_origin(A {n:1}, B {n:1}))",
    ] {
        assert!(
            matches!(compile(source, &root), Err(MagError::Type(_))),
            "{source}"
        );
    }
    let same = "let same<T>: fn(T,T) -> Bool = |a,b| => same_origin(a,b)";
    let selected = format!("{same}\nartifact(same(1,1))");
    let unselected = format!("{same}\nartifact(if false then same(1,1) else false)");
    assert!(matches!(compile(&selected, &root), Err(MagError::Eval(_))));
    assert_eq!(compile(&unselected, &root).unwrap(), json!(false));
}

#[test]
fn packed_values_have_an_explicit_compiler_owned_envelope() {
    let root = workspace("packed-value-envelope");
    let artifact = compile(
        r#"type Nested {nested: Bool}
type PackedInput {type: String, value: Nested}
artifact(pack(PackedInput {type: "sha256:user-authored", value: Nested {nested: true}}))"#,
        &root,
    )
    .unwrap();

    assert_eq!(
        artifact,
        json!({
            "$mag": "packed-value",
            "value": {
                "type": "sha256:user-authored",
                "value": {"nested": true}
            }
        })
    );
}

#[test]
fn packed_path_strings_traverses_nominal_records_and_checks_the_selected_shape() {
    let root = workspace("packed-path-strings");
    let artifact = compile(
        r#"type References {one: String, many: List<String>}
type Params {references: References}
let params = pack(Params {references: References {one: "actor.one", many: ["actor.two", "actor.three"]}})
artifact {
  one: packed_path_strings(params, ["references", "one"], false),
  many: packed_path_strings(params, ["references", "many"], true),
}"#,
        &root,
    )
    .unwrap();

    assert_eq!(
        artifact,
        json!({
            "one": ["actor.one"],
            "many": ["actor.two", "actor.three"],
        })
    );

    let missing = compile(
        r#"type Params {reference: String}
let params = pack(Params {reference: "actor.one"})
artifact(packed_path_strings(params, ["missing"], false))"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        missing.contains("packed_path_strings path <root> has no field \"missing\""),
        "{missing}"
    );

    let wrong_shape = compile(
        r#"type Params {reference: String}
let params = pack(Params {reference: "actor.one"})
artifact(packed_path_strings(params, ["reference"], true))"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        wrong_shape.contains("packed_path_strings expected List<String> at reference, got string"),
        "{wrong_shape}"
    );
}

#[test]
fn raw_multiline_strings_support_scala_style_margins() {
    let root = workspace("raw-multiline-strings");
    let artifact = compile(
        r#"
          let script = strip_margin("""|set -e
                              |echo 'export PATH="$HOME/.local/bin:$PATH"'
                              |find . \( -name '*.mag' -o -name '*.md' \)""")
artifact {script: script, single_line: replace(script, "\n", " ")}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(
        artifact,
        json!({
            "script": "set -e\necho 'export PATH=\"$HOME/.local/bin:$PATH\"'\nfind . \\( -name '*.mag' -o -name '*.md' \\)",
            "single_line": "set -e echo 'export PATH=\"$HOME/.local/bin:$PATH\"' find . \\( -name '*.mag' -o -name '*.md' \\)"
        })
    );
}

#[test]
fn braces_around_an_expression_are_not_a_call() {
    let root = workspace("braces-without-let");
    let limits = CompilerLimits {
        call_depth: 1,
        ..CompilerLimits::default()
    };
    let program = |body: &str| {
        format!("let f: fn(Int) -> Int = |n| => if true then {body} else {{ 0 }}\nartifact(f(1))")
    };
    assert_eq!(
        compile_with_limits(&program("{\n  { n }\n}"), &root, limits).unwrap(),
        json!(1)
    );
    assert!(compile_with_limits(&program("{\n  let m = n\n  m\n}"), &root, limits).is_err());
}

#[test]
fn rust_compilation_returns_the_artifact_directly() {
    let root = workspace("compilation-artifact");
    assert_eq!(
        CompilerLimits::default(),
        CompilerLimits {
            evaluation_steps: CompilerLimits::UNLIMITED_STEPS,
            call_depth: 64,
            expression_depth: 128,
            memoized_calls: 16_384,
        }
    );
    let artifact = compile("artifact {answer: 42}", &root).unwrap();
    assert_eq!(artifact, json!({"answer": 42}));

    let constrained = compile_with_limits(
        "artifact {answer: 42}",
        &root,
        CompilerLimits {
            evaluation_steps: 0,
            ..CompilerLimits::default()
        },
    );
    assert!(constrained.is_err());
}

#[test]
fn direct_let_bindings_and_mutual_recursion_share_a_lexical_scope() {
    let root = workspace("direct-let-mutual");
    let artifact = compile(
        r#"
          let finished = "done"
let first: fn(List<Int>) -> String = |items| => if (=)(count(items), 0) then finished else second(remove_at(items, 0))
let second: fn(List<Int>) -> String = |items| => if (=)(count(items), 0) then finished else first(remove_at(items, 0))
artifact(first([1, 2, 3]))
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(artifact, json!("done"));
}

#[test]
fn direct_let_schedules_forward_values_and_rejects_strict_cycles() {
    let root = workspace("direct-let-forward");
    let artifact = compile(
        r#"
          let message = str(prefix, " world")
let prefix = "hello"
artifact(message)
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!("hello world"));

    let error = compile(
        r#"
          let x = str(y, "!")
let y = str(x, "?")
artifact(x)
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("x -> y -> x"), "{error}");

    let call_through = compile(
        r#"
          let read_value: fn() -> String = | | => value
let value = read_value()
artifact(value)
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        call_through.contains("value -> read_value -> value"),
        "{call_through}"
    );
}

#[test]
fn strict_binding_reports_unknown_symbol_instead_of_recursive_peers() {
    let root = workspace("direct-let-unknown");
    let error = compile(
        r#"
          let answer = missing
let rendered = str("answer: ", answer)
artifact(rendered)
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("unresolved symbol: missing"), "{error}");
    assert!(!error.contains("recursive strict bindings"), "{error}");
}

#[test]
fn recursive_activations_have_distinct_local_binding_slots() {
    let root = workspace("recursive-local-slots");
    let artifact = compile(
        r#"
          let countdown: fn(Bool) -> Int = |again| => {
let result = if again then countdown(false) else 0
result
}
artifact(countdown(true))
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!(0));
}

#[test]
fn direct_let_supports_typed_value_and_function_overloads() {
    let root = workspace("direct-let-overloads");
    let artifact = compile(
        r#"
          let render = "plain"
let render: fn(Int) -> String = |value| => str(value)
let render: fn(Bool) -> String = |value| => str(value)
artifact([(render: String), render(7), render(true)])
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!(["plain", "7", "true"]));

    let duplicate = compile(
        r#"
          let render<T>: fn(T) -> T = |value| => value
let render<U>: fn(U) -> U = |value| => value
artifact {}
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        duplicate.contains("duplicate visible overload"),
        "{duplicate}"
    );
}

#[test]
fn builtin_signatures_participate_in_typed_overload_sets() {
    let root = workspace("builtin-overload-collision");
    let error = compile(
        r#"
          let count<T>: fn(List<T>) -> Int = |items| => 99
artifact(count([1, 2, 3]))
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("duplicate visible overload count"),
        "{error}"
    );

    {
        let (name, declaration) = ("str", r#"let str: fn(Int) -> String = |value| => "custom""#);
        let source = format!("{declaration}\n(artifact {{}})");
        let error = match compile(&source, &root) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("{name} collision unexpectedly compiled"),
        };
        assert!(
            error.contains(&format!("duplicate visible overload {name}")),
            "{name}: {error}"
        );
    }

    let artifact = compile(
        r#"
          let count: fn(Int) -> Int = |value| => 99
artifact {custom: count(1), builtin: count([1, 2, 3])}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"custom":99,"builtin":3}));
}

#[test]
fn generic_binders_do_not_leak_from_peer_signatures() {
    let root = workspace("generic-binder-scope");
    let error = compile(
        r#"
          let identity<T>: fn(T) -> T = |value| => value
let leaked: fn(T) -> T = |value| => value
artifact {}
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("unresolved symbol: T"), "{error}");
}

#[test]
fn nested_same_name_generic_binders_are_fresh_per_candidate() {
    let root = workspace("fresh-generic-binders");
    let artifact = compile(
        r#"
          type Port<T> {value: T}
type Continue<T> {value: T}
let store_port<T>: fn(Port<T>) -> String = |port| => "stored"
let retry_gate<T>: fn(Port<Continue<T>>) -> String = |continued| => store_port(continued)
artifact(retry_gate(Port<Continue<Int>> {value: Continue<Int> {value: 1}}))
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!("stored"));
}

#[test]
fn ambient_generic_variables_remain_rigid_during_candidate_instantiation() {
    let root = workspace("rigid-ambient-generics");
    let error = compile(
        r#"
          let takes_string: fn(fn(String) -> String) -> String = |candidate| => candidate("value")
let outer<T>: fn(T) -> String = |x| => {
let local<U>: fn(U) -> T = |ignored| => x
takes_string(local)
}
artifact {}
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("no overload local matches (Fn String String)"),
        "{error}"
    );
}

#[test]
fn expected_results_resolve_return_only_overloads_and_generics() {
    let root = workspace("expected-result-overloads");
    let artifact = compile(
        r#"
          let choose: fn() -> Int = | | => 7
let choose: fn() -> String = | | => "selected"
let produce<T>: fn() -> T = | | => ("generic": T)
let produce_string: fn() -> String = | | => produce()
let invoke_string: fn(fn(Unit) -> String) -> String = |producer| => producer(nil)
let unit_producer<T>: fn(Unit) -> T = |ignored| => ("higher_order": T)
artifact {overload: (choose(): String), declared: produce_string(), higher_order: invoke_string(unit_producer)}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "overload": "selected",
            "declared": "generic",
            "higher_order": "higher_order",
        })
    );
}

#[test]
fn output_only_generic_memoization_is_specialization_aware() {
    let root = workspace("output-generic-memoization");
    let artifact = compile(
        r#"
          let identify<T>: fn() -> TypeTag<T> = | | => type_tag<T>()
artifact {string: (identify(): TypeTag<String>), integer: (identify(): TypeTag<Int>)}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact["string"]["name"], json!("String"));
    assert_eq!(artifact["integer"]["name"], json!("Int"));
}

#[test]
fn explicit_phantom_specializations_reach_evaluation_and_memoization() {
    let root = workspace("explicit-phantom-specialization");
    let artifact = compile(
        r#"
          let reveal<T>: fn() -> TypeDescriptor = | | => type_evidence(type_tag<T>())
artifact {string: reveal<String>(), integer: reveal<Int>(), string_again: reveal<String>()}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(artifact["string"]["name"], json!("String"));
    assert_eq!(artifact["integer"]["name"], json!("Int"));
    assert_eq!(artifact["string_again"], artifact["string"]);
}

#[test]
fn explicit_generic_calls_support_exact_arguments_holes_imports_aliases_and_overloads() {
    let root = workspace("explicit-generic-calls");
    fs::create_dir_all(root.join("helpers")).unwrap();
    fs::write(
        root.join("helpers/generic.mag"),
        r#"
        type Entry<Key, Value> {key: Key, value: Value}
let entry<Key, Value>: fn(Key, Value) -> Entry<Key, Value> = |key, value| => Entry<Key, Value> {key: key, value: value}
        "#,
    )
    .unwrap();
    fs::write(
        root.join("helpers/direct.mag"),
        "let identity<T>: fn(T) -> T = |value| => value\nlet `identity.with.dots`<T>: fn(T) -> T = |value| => value",
    )
    .unwrap();
    fs::write(
        root.join("main.mag"),
        r#"
        import helpers.generic as generic
import helpers.direct.{}
import helpers.generic.{entry as make}
let select<T>: fn(T) -> T = |value| => value
let select<Left, Right>: fn(Left, Right) -> Left = |left, right| => left
let ignore<T>: fn(Int) -> Int = |value| => value
let exact = generic.entry<String, Int>("exact", 1)
let hole = make<String, _>("hole", 2)
let inferred = make("inferred", 3)
artifact {exact: exact, field: exact.value, hole: hole, inferred: inferred, qualified: helpers.direct.identity<String>("qualified"), quoted: helpers.direct.`identity.with.dots`<String>("quoted"), one: select<Int>(4), two: select<Int, String>(5, "ignored"), unused: ignore<String>(6)}
        "#,
    )
    .unwrap();

    let artifact = compile_main_in(&root, json!({}), std::slice::from_ref(&root)).unwrap();
    assert_eq!(
        artifact,
        json!({
            "exact": {"key": "exact", "value": 1},
            "field": 1,
            "hole": {"key": "hole", "value": 2},
            "inferred": {"key": "inferred", "value": 3},
            "qualified": "qualified",
            "quoted": "quoted",
            "one": 4,
            "two": 5,
            "unused": 6,
        })
    );
}

#[test]
fn qualified_match_patterns_resolve_and_validate_the_scrutinee_owner() {
    let root = workspace("qualified-match-patterns");
    fs::create_dir_all(root.join("helpers")).unwrap();
    fs::write(
        root.join("helpers/outcome.mag"),
        "type Outcome<T> = Ok(T) | Error(String)",
    )
    .unwrap();

    fs::write(
        root.join("main.mag"),
        r#"
import helpers.outcome as outcome
let value: outcome.Outcome<Int> = outcome.Outcome<Int>.Ok(42)
artifact(match value { case outcome.Outcome.Ok(answer) => answer, case outcome.Outcome.Error(message) => 0 })
"#,
    )
    .unwrap();
    let artifact = compile_main_in(&root, json!({}), std::slice::from_ref(&root)).unwrap();
    assert_eq!(artifact, json!(42));

    fs::write(
        root.join("main.mag"),
        r#"
import helpers.outcome.{Outcome as Choice}
let value: Choice<Int> = Choice<Int>.Error("no")
artifact(match value { case Choice.Ok(answer) => answer, case Error(message) => 0 })
"#,
    )
    .unwrap();
    let artifact = compile_main_in(&root, json!({}), std::slice::from_ref(&root)).unwrap();
    assert_eq!(artifact, json!(0));

    let error = compile(
        r#"
type Outcome = Ok(Int) | Error(String)
type Other = Ok(Int) | Error(String)
let value: Outcome = Outcome.Ok(1)
artifact(match value { case Other.Ok(answer) => answer, case Outcome.Error(message) => 0 })
"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains(
            "pattern owner <program>.Other does not match scrutinee owner <program>.Outcome"
        ),
        "{error}"
    );

    for (arms, expected) in [
        (
            "case Outcome.Ok(answer) => answer, case Ok(other) => other, case Outcome.Error(message) => 0",
            "duplicate match arm for Ok",
        ),
        (
            "case Outcome.Ok(answer) => answer",
            "non-exhaustive match; missing Error",
        ),
    ] {
        let source = format!(
            "type Outcome = Ok(Int) | Error(String)\nlet value: Outcome = Outcome.Ok(1)\nartifact(match value {{ {arms} }})"
        );
        let error = compile(&source, &root).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn call_rejections_report_original_argument_positions_and_candidate_structure() {
    let root = workspace("call-rejection-structure");
    let declarations = r#"
let choose: fn(Int, String, Bool) -> Int = |first, middle, last| => first
let choose: fn(String, Int, Bool) -> String = |first, middle, last| => first
"#;
    for (arguments, position, parameter) in [
        ("\"wrong\", \"ok\", true", "argument 1", "'first'"),
        ("1, 2, true", "argument 2", "'middle'"),
        ("1, \"ok\", 3", "argument 3", "'last'"),
    ] {
        let source = format!("{declarations}\nartifact(choose({arguments}))");
        let error = compile(&source, &root).unwrap_err().to_string();
        assert!(error.contains("closest candidates"), "{error}");
        assert!(error.contains(position), "{error}");
        assert!(error.contains(parameter), "{error}");
        assert!(error.contains("3 value args"), "{error}");
    }

    let generic = compile(
        r#"
let same<T>: fn(T, T, T) -> T = |first, middle, last| => first
artifact(same<_>(1, 2, "wrong"))
"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(generic.contains("1 explicit type args"), "{generic}");
    assert!(generic.contains("argument 3 'last'"), "{generic}");
    assert!(generic.contains("conflicting inference"), "{generic}");

    let result = compile(
        r#"
let produce<T>: fn() -> T = | | => ("value": T)
artifact((produce<String>(): Int))
"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        result.contains("result expected Int, got String"),
        "{result}"
    );

    let higher_order = compile(
        r#"
let apply: fn(fn(Int) -> String, Int, Bool) -> String = |callback, value, enabled| => callback(value)
artifact(apply(((|value| => value): fn(Int) -> Int), 1, true))
"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        higher_order.contains("argument 1 'callback'") && higher_order.contains("(Fn Int String)"),
        "{higher_order}"
    );

    let fixed_after_hole = compile(
        r#"
let accept<T, U>: fn(T, U, Bool) -> T = |first, second, enabled| => first
artifact(accept<_, String>(1, "ok", 3))
"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        fixed_after_hole.contains("argument 3 'enabled' expected Bool, got Int"),
        "{fixed_after_hole}"
    );
    assert!(
        !fixed_after_hole.contains("conflicting inference for explicit type argument hole"),
        "{fixed_after_hole}"
    );

    let reordered = compile(
        r#"
let rank<T>: fn(T, T, Int) -> T = |first, second, last| => first
let rank<U>: fn(U, U, Bool) -> U = |first, second, last| => first
artifact(rank("value", true, 1))
"#,
        &root,
    )
    .unwrap_err()
    .to_string();
    let first_candidate = reordered.lines().nth(1).unwrap_or_default();
    assert!(
        first_candidate.contains("last: Int") && first_candidate.contains("argument 2 'second'"),
        "{reordered}"
    );
}

#[test]
fn nominal_ascription_accepts_compatible_function_call_results() {
    let root = workspace("nominal-ascription-call");
    let artifact = compile(
        r#"
newtype UserId = String
let raw: fn() -> String = | | => "u-1"
let already_wrapped: fn() -> UserId = | | => ("u-2": UserId)
artifact {introduced: (raw(): UserId), retained: (already_wrapped(): UserId)}
"#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"introduced": "u-1", "retained": "u-2"}));
}

#[test]
fn explicit_generic_calls_diagnose_arity_conflicts_and_unresolved_holes() {
    let root = workspace("explicit-generic-call-errors");
    let cases = [
        (
            "let entry<Key, Value>: fn(Key, Value) -> Value = |key, value| => value\nartifact(entry<String>(\"key\", 1))",
            "generic call entry has no overload with exactly 1 type arguments; declared arities: 2",
        ),
        (
            "let entry<Key, Value>: fn(Key, Value) -> Value = |key, value| => value\nartifact(entry<String, Int>(\"key\", \"wrong\"))",
            "expected Int, got String",
        ),
        (
            "let produce<T>: fn() -> T = | | => (\"value\": T)\nartifact(produce<_>())",
            "cannot infer explicit type argument hole for produce at position 1 (T)",
        ),
        (
            "let same<T>: fn(T, T) -> T = |left, right| => left\nartifact(same<_>(1, \"wrong\"))",
            "conflicting inference for explicit type argument hole in same at position 1 (T)",
        ),
        (
            "let produce<T>: fn() -> T = | | => (\"value\": T)\nlet produce<T>: fn(Int) -> T = |value| => (\"value\": T)\nartifact(produce<_>())",
            "cannot infer explicit type argument hole for produce at position 1 (T)",
        ),
        (
            "let same<T>: fn(T, T) -> T = |left, right| => left\nlet same<T>: fn(T, T, Unit) -> T = |left, right, ignored| => left\nartifact(same<_>(1, \"wrong\"))",
            "conflicting inference for explicit type argument hole in same at position 1 (T)",
        ),
        (
            "let plain: fn(Int) -> Int = |value| => value\nartifact(plain<Int>(1))",
            "plain is not a generic function and does not accept explicit type arguments",
        ),
    ];
    for (source, expected) in cases {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(
            error.contains(expected),
            "expected {expected:?} in {error:?}"
        );
    }
}

#[test]
fn expected_function_types_resolve_value_function_name_overloads() {
    let root = workspace("higher-order-overload");
    let artifact = compile(
        r#"
          let transform = "plain"
let transform: fn(Int) -> String = |value| => str(value)
let apply_one: fn(fn(Int) -> String) -> String = |operation| => operation(7)
artifact([(transform: String), apply_one(transform)])
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(artifact, json!(["plain", "7"]));
}

#[test]
fn nested_scopes_preserve_all_differently_typed_overloads() {
    let root = workspace("nested-overloads");
    let artifact = compile(
        r#"
          let render: fn(Int) -> String = |value| => str(value)
let use_outer: fn(String) -> String = |render| => str((render: String), render(7))
let run: fn() -> List<String> = | | => {
let show: fn(Int) -> String = |value| => str(value)
let show: fn(Bool) -> String = |value| => str(value)
[show(1), show(true)]
}
artifact {outer: use_outer("value="), local: run()}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(
        artifact,
        json!({"outer": "value=7", "local": ["1", "true"]})
    );
}

#[test]
fn closures_inside_strict_values_see_the_completed_peer_frame() {
    let root = workspace("closure-record-recursion");
    let artifact = compile(
        r#"
          type Handlers {even: fn(List<Int>) -> Bool, odd: fn(List<Int>) -> Bool}
let handlers = Handlers {even: ((|items| => if (=)(count(items), 0) then true else handlers.odd(remove_at(items, 0))): fn(List<Int>) -> Bool), odd: ((|items| => if (=)(count(items), 0) then false else handlers.even(remove_at(items, 0))): fn(List<Int>) -> Bool)}
artifact(handlers.even([1, 2]))
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(artifact, json!(true));
}

#[test]
fn direct_let_builds_nested_shared_scopes_and_checks_parameter_collisions() {
    let root = workspace("direct-let-nested");
    let artifact = compile(
        r#"
          let run: fn(List<Int>) -> String = |items| => {
let finished = "nested"
let first: fn(List<Int>) -> String = |remaining| => if (=)(count(remaining), 0) then finished else second(remove_at(remaining, 0))
let second: fn(List<Int>) -> String = |remaining| => if (=)(count(remaining), 0) then finished else first(remove_at(remaining, 0))
first(items)
}
artifact(run([1, 2]))
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!("nested"));

    let collision = compile(
        r#"
          let item = 1
let use_item: fn(Int) -> Int = |item| => item
artifact {}
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        collision.contains("duplicate visible overload item"),
        "{collision}"
    );
}

#[test]
fn typed_library_functions_return_artifacts() {
    let root = workspace("typed-artifact");
    let source = r#"
      type Answer {answer: Int}
let emit<T>: fn(T) -> Artifact = |value| => artifact(value)
emit(Answer {answer: 42})
    "#;
    let artifact = compile(source, &root).unwrap();
    assert_eq!(artifact, json!({"answer":42}));
}

#[test]
fn qualified_nominal_constructors_do_not_duck_type() {
    let root = workspace("qualified-nominals");
    fs::create_dir_all(root.join("left")).unwrap();
    fs::create_dir_all(root.join("right")).unwrap();
    fs::write(root.join("left/types.mag"), "type Payload {value: Int}").unwrap();
    fs::write(root.join("right/types.mag"), "type Payload {value: Int}").unwrap();
    fs::write(
        root.join("main.mag"),
        r#"
          import left.types.{}
import right.types.{}
let accept_left: fn(left.types.Payload) -> left.types.Payload = |value| => value
artifact(accept_left(right.types.Payload {value: 1}))
        "#,
    )
    .unwrap();

    let error = compile_main(&root, json!({})).unwrap_err().to_string();
    assert!(
        error.contains("left.types.Payload") && error.contains("right.types.Payload"),
        "same-shaped constructors from different modules must remain distinct: {error}"
    );
}

#[test]
fn product_type_evidence_preserves_order_and_grouping() {
    let root = workspace("product-grouping");
    let artifact = compile(
        r#"
          artifact {left: type_evidence(type_tag<((Int, String), Bool)>()), right: type_evidence(type_tag<(Int, (String, Bool))>()), flat: type_evidence(type_tag<(Int, String, Bool)>())}
        "#,
        &root,
    )
    .unwrap();

    let left = json!({"kind":"product","items":[
        {"kind":"product","items":[
            {"kind":"primitive","name":"Int"},
            {"kind":"primitive","name":"String"}
        ]},
        {"kind":"primitive","name":"Bool"}
    ]});
    let right = json!({"kind":"product","items":[
        {"kind":"primitive","name":"Int"},
        {"kind":"product","items":[
            {"kind":"primitive","name":"String"},
            {"kind":"primitive","name":"Bool"}
        ]}
    ]});
    let flat = json!({"kind":"product","items":[
        {"kind":"primitive","name":"Int"},
        {"kind":"primitive","name":"String"},
        {"kind":"primitive","name":"Bool"}
    ]});
    assert_eq!(artifact["left"], left);
    assert_eq!(artifact["right"], right);
    assert_eq!(artifact["flat"], flat);
    assert_ne!(artifact["left"], artifact["right"]);
    assert_ne!(artifact["left"], artifact["flat"]);
    assert_ne!(artifact["right"], artifact["flat"]);
}

#[test]
fn immutable_host_inputs_expose_only_typed_projections() {
    let root = workspace("inputs");
    fs::write(
        root.join("core/input.mag"),
        "type TypeScheme {input_tags: List<String>, outputs: List<String>}\ntype Contract {identity: String, type_scheme: TypeScheme}\nlet contracts = host_input(\"factory_contracts\", type_tag<List<Contract>>())",
    )
    .unwrap();
    fs::write(
        root.join("main.mag"),
        "let inputs = 1\nimport core.input.{}\nartifact {local: (inputs: Int), contracts: core.input.contracts}",
    )
    .unwrap();
    let loaded = compile_main(
        &root,
        json!({"factory_contracts":[{
            "identity":"x",
            "implementation":"private",
            "params":{"heterogeneous": true},
            "type_scheme":{
                "variables":[],
                "inputs":{"wire":{"kind":"private"}},
                "input_tags":["in"],
                "outputs":["out"]
            }
        }]}),
    )
    .unwrap();
    assert_eq!(
        loaded,
        json!({"local":1,"contracts":[{
            "identity":"x",
            "type_scheme":{"input_tags":["in"],"outputs":["out"]}
        }]})
    );
}

#[test]
fn host_input_projection_selects_the_hidden_capability_by_type() {
    let root = workspace("typed-input-capability");
    fs::write(
        root.join("main.mag"),
        r#"
          let inputs = 1
artifact {local: (inputs: Int), host: host_input("message", type_tag<String>())}
        "#,
    )
    .unwrap();

    let loaded = compile_main(&root, json!({"message":"hello"})).unwrap();
    assert_eq!(loaded, json!({"local":1,"host":"hello"}));
}

#[test]
fn host_input_projection_reports_missing_and_mistyped_values() {
    let root = workspace("input-errors");
    fs::write(
        root.join("main.mag"),
        "artifact(host_input(\"count\", type_tag<Int>()))",
    )
    .unwrap();

    let missing = compile_main(&root, json!({})).unwrap_err().to_string();
    assert!(
        missing.contains("host input \"count\" is not present"),
        "{missing}"
    );

    let mistyped = compile_main(&root, json!({"count":"many"}))
        .unwrap_err()
        .to_string();
    assert!(
        mistyped.contains("host input \"count\": type error: expected Int"),
        "{mistyped}"
    );

    for (ty, value) in [
        ("Bool", json!("true")),
        ("String", json!(true)),
        ("Unit", json!({})),
    ] {
        fs::write(
            root.join("main.mag"),
            format!("artifact(host_input(\"value\", type_tag<{ty}>()))"),
        )
        .unwrap();
        let error = compile_main(&root, json!({"value":value}))
            .unwrap_err()
            .to_string();
        assert!(error.contains(&format!("expected {ty}")), "{error}");
    }

    fs::write(
        root.join("main.mag"),
        "type Step {enabled: Bool, label: String}\ntype Config {steps: List<Step>}\nartifact(host_input(\"config\", type_tag<Config>()))",
    )
    .unwrap();
    let nested = compile_main(
        &root,
        json!({"config":{"steps":[{"enabled":"yes","label":"build"}]}}),
    )
    .unwrap_err()
    .to_string();
    assert!(nested.contains("expected Bool"), "{nested}");
}

#[test]
fn json_data_files_are_parsed_into_mag_values() {
    let root = workspace("file-read_json");
    let file = root.join("toolsets.json");
    fs::write(&file, r#"{"read_only":["read_file","read_image"]}"#).unwrap();
    fs::write(
        root.join("main.mag"),
        r#"
          let manifest = read_json("toolsets.json")
artifact(get(manifest, "read_only"))
        "#,
    )
    .unwrap();

    let loaded = compile_main(&root, json!({})).unwrap();
    assert_eq!(loaded, json!(["read_file", "read_image"]));

    fs::write(&file, "not json").unwrap();
    let error = compile_main(&root, json!({})).unwrap_err().to_string();
    assert!(error.contains("cannot parse JSON toolsets.json"), "{error}");
}

#[test]
fn fail_preserves_library_diagnostics() {
    let root = workspace("failure");
    let error = compile("type Failure {kind: String, errors: List<String>}\nfail(Failure {kind: \"Invalid\", errors: [\"bad route\"]})", &root)
        .unwrap_err()
        .to_string();
    assert!(error.contains("Invalid"), "{error}");
    assert!(error.contains("bad route"), "{error}");
}

#[test]
fn never_branch_adopts_the_returning_branch_type() {
    let root = workspace("never-branch");
    let artifact = compile(
        r#"
        type Choice = Stop | Go(String)
type Unreachable {kind: String}
let choice = Choice.Go("matched")
artifact {conditional: if true then "ok" else fail(Unreachable {kind: "unreachable"}), matched: match choice { case Stop => fail(Unreachable {kind: "unreachable"}), case Go(value) => value }}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"conditional":"ok","matched":"matched"}));
}

#[test]
fn typed_generic_functions_construct_nominal_records() {
    let root = workspace("typed-functions");
    let source = r#"
      type Box<T> {value: T}
let box<T>: fn(T) -> Box<T> = |value| => Box<T> {value: value}
artifact(box(42))
    "#;
    let artifact = compile(source, &root).unwrap();
    assert_eq!(artifact, json!({"value":42}));
}

#[test]
fn checker_rejects_bad_returns_and_calls() {
    let root = workspace("type-errors");
    let bad_return = compile(
        "let wrong: fn(Int) -> String = |value| => value\nartifact {}",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        bad_return.contains("returns Int, declared String"),
        "{bad_return}"
    );

    let bad_call = compile(
        "let only_int: fn(Int) -> Int = |value| => value\nartifact(only_int(\"no\"))",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(bad_call.contains("expected Int, got String"), "{bad_call}");
}

#[test]
fn host_inputs_are_opaque_outside_typed_projections() {
    let root = workspace("opaque-inputs");
    fs::write(
        root.join("main.mag"),
        "artifact(get(inputs, \"contracts\"))",
    )
    .unwrap();
    let error = compile_main(&root, json!({"contracts":[{"identity":"worker"}]}))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("get reads a key of a JSON value, got HostInputs"),
        "{error}"
    );
}

#[test]
fn factory_descriptions_use_ordinary_typed_functions() {
    let root = workspace("factory-data");
    let source = r#"
      type Params {seed: String}
type Input {prompt: String}
type Output {answer: String}
type FactoryDescription {factory: String, type_arguments: List<TypeDescriptor>, params: Params}
let worker: fn(Params, TypeTag<Input>, TypeTag<Output>) -> FactoryDescription = |params, input, output| => FactoryDescription {factory: "runtime.worker", type_arguments: [type_evidence(input), type_evidence(output)], params: params}
artifact(worker(Params {seed: "x"}, type_tag<Input>(), type_tag<Output>()))
    "#;
    let artifact = compile(source, &root).unwrap();
    assert_eq!(artifact["factory"], "runtime.worker");

    let bad = source.replace("{seed: \"x\"}", "{wrong: \"x\"}");
    assert!(compile(&bad, &root).is_err());
}

#[test]
fn empty_lists_retain_expected_element_types_at_runtime() {
    let root = workspace("empty-list");
    let source = r#"
      let accept_strings: fn(List<String>) -> Int = |items| => count(items)
artifact {count: accept_strings(([]: List<String>))}
    "#;
    let artifact = compile(source, &root).unwrap();
    assert_eq!(artifact["count"], 0);
}

#[test]
fn record_literals_do_not_construct_native_maps() {
    let root = workspace("record-map");
    let source = r#"
      let accept_string_map: fn(Map<String, String>) -> Int = |value| => count(value)
artifact {count: accept_string_map(Map<String, String> {kind: "task", prompt: "Audit"})}
    "#;
    assert!(compile(source, &root).is_err());
}

#[test]
fn standalone_record_values_and_types_are_rejected() {
    let root = workspace("anonymous-record-rejection");
    for source in [
        "let value = {x: 1}\nartifact(nil)",
        "let make: fn() -> Int = | | => {x: 1}\nartifact(nil)",
        "artifact([{x: 1}])",
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(
            error.contains("expected name")
                || error.contains("unresolved symbol")
                || error.contains("block result type requires an annotation"),
            "{source}: {error}"
        );
    }
}

#[test]
fn named_fields_remain_owned_by_nominals_and_adt_constructors() {
    let root = workspace("constructor-owned-fields");
    let artifact = compile(
        r#"
        type Payload {value: Int}
type Choice = Selected(Payload)
let payload = Payload {value: 7}
let selected = Choice.Selected(Payload {value: 9})
artifact {payload: payload, selected: match selected { case Selected(value) => value.value }}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"payload":{"value":7},"selected":9}));

    for fields in ["wrong: 9", "value: 9, extra: 1"] {
        let source = format!(
            "type Payload {{value: Int}}\ntype Choice = Selected(Payload)\nartifact(Choice.Selected(Payload {{{fields}}}))"
        );
        let error = compile(&source, &root).unwrap_err().to_string();
        assert!(
            error.contains("does not conform to <program>.Payload"),
            "{error}"
        );
    }
}

#[test]
fn circular_modules_report_the_cycle() {
    let root = workspace("cycle");
    fs::write(root.join("core/a.mag"), "import core.b.{}").unwrap();
    fs::write(root.join("core/b.mag"), "import core.a.{}").unwrap();
    fs::write(root.join("main.mag"), "import core.a.{}\nartifact {}").unwrap();
    let error = compile_main(&root, json!({})).unwrap_err().to_string();
    assert!(
        error.contains("circular import: core.a -> core.b -> core.a"),
        "{error}"
    );
}

#[test]
fn entry_and_module_search_roots_are_independent() {
    let root = workspace("module-roots");
    let entry_root = root.join("entry");
    let library_root = root.join("libraries");
    fs::create_dir_all(&entry_root).unwrap();
    fs::create_dir_all(library_root.join("core")).unwrap();
    fs::write(library_root.join("core/types.mag"), "let marker = 42").unwrap();
    fs::write(
        entry_root.join("main.mag"),
        "import core.types.{}\nartifact {marker: core.types.marker}",
    )
    .unwrap();
    let loaded = compile_main_in(&entry_root, json!({}), &[library_root]).unwrap();
    assert_eq!(loaded["marker"], 42);
}

#[test]
fn duplicate_canonical_modules_across_roots_are_rejected() {
    let root = workspace("duplicate-modules");
    let entry = root.join("entry");
    let left = root.join("left");
    let right = root.join("right");
    fs::create_dir_all(&entry).unwrap();
    fs::create_dir_all(left.join("core")).unwrap();
    fs::create_dir_all(right.join("core")).unwrap();
    fs::write(left.join("core/types.mag"), "let side = \"left\"").unwrap();
    fs::write(right.join("core/types.mag"), "let side = \"right\"").unwrap();
    fs::write(entry.join("main.mag"), "import core.types.{}\nartifact {}").unwrap();
    let error = compile_main_in(&entry, json!({}), &[left, right])
        .unwrap_err()
        .to_string();
    assert!(error.contains("ambiguous across search roots"), "{error}");
}

#[test]
fn nominal_values_require_explicit_refinement() {
    let root = workspace("nominal-opacity");
    let implicit = compile(
        "type User {name: String}\nlet user: fn(String) -> User = |name| => {name: name}\nartifact {}",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        implicit.contains("unresolved symbol: name") || implicit.contains("expected name"),
        "{implicit}"
    );

    let artifact = compile(
        "type User {name: String}\nlet user: fn(String) -> User = |name| => User {name: name}\nartifact(user(\"Ada\"))",
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"name":"Ada"}));
}

#[test]
fn product_values_are_exact_ordered_tuples_with_authored_grouping() {
    let root = workspace("product-values");
    let artifact = compile(
        r#"
          artifact {flat: ([1, "middle", 2]: (Int, String, Int)), left: ([([3, "left"]: (Int, String)), true]: ((Int, String), Bool)), right: ([4, (["right", false]: (String, Bool))]: (Int, (String, Bool)))}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "flat": [1, "middle", 2],
            "left": [[3, "left"], true],
            "right": [4, ["right", false]],
        })
    );

    for (name, source) in [
        ("short", r#"artifact(([1]: (Int, String)))"#),
        ("long", r#"artifact(([1, "x", 2]: (Int, String)))"#),
        ("positional", r#"artifact((["x", 1]: (Int, String)))"#),
        ("old-intersection", r#"artifact((1: (Int, Int)))"#),
    ] {
        let error = compile(source, &workspace(name)).unwrap_err().to_string();
        assert!(error.contains("does not conform"), "{name}: {error}");
    }
}

#[test]
fn tuple_bindings_export_each_name_from_one_evaluation() {
    let root = workspace("tuple-exports");
    fs::write(
        root.join("pairs.mag"),
        r#"
type Item {id: Int}
let make: fn() -> (Item, Item) = | | => {
  let item = Item {id: 7}
  (item, item)
}
let (left, right) = make()
"#,
    )
    .unwrap();
    let artifact = compile(
        "import pairs.{left, right}\nartifact(same_origin(left, right))",
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!(true));
}

#[test]
fn tuple_bindings_capture_generic_components_in_each_call() {
    let root = workspace("tuple-capture");
    let artifact = compile(
        r#"
let capture<T>: fn((Int, T)) -> fn() -> (T, Int) = |(id, value)| => {
  let (saved, (key,)): (T, (Int,)) = (value, (id,))
  | | => (saved, key)
}
let a = capture((1, "one"))
let b = capture((2, true))
artifact((b(), a()))
"#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!([[true, 2], ["one", 1]]));
}

#[test]
fn a_tuple_pattern_consumes_one_callback_argument() {
    let root = workspace("tuple-callback");
    let artifact = compile(
        r#"
let tasks = [(7, "read"), (9, "write")]
let (first_id, first_task) = first(tasks)
artifact {
  names: map(|(id, task)| => task, tasks),
  keys: indexed_map(|i, (id, task)| => (i, id), tasks),
  original: (first_id, first_task),
}
"#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"names": ["read", "write"], "keys": [[0, 7], [1, 9]], "original": [7, "read"]})
    );
}

#[test]
fn tuple_bindings_specialize_open_values_at_each_use() {
    let root = workspace("tuple-instantiation");
    let source = format!(
        r#"{OPEN_VALUES}
let (empty, size) = (none(), 2)
let number: Maybe<Int> = empty
let word: Maybe<String> = empty
let (left, (right, item)) = (none(), (none(), tagged<Int>(3)))
let both: (Maybe<String>, Maybe<Int>) = (left, right)
artifact {{
  size: size,
  repeated: (=)((number, word), (none<Int>(), none<String>())),
  independent: (=)(both, (none<String>(), none<Int>())),
  shared: same_origin(item, item),
}}
"#
    );
    assert_eq!(
        compile(&source, &root).unwrap(),
        json!({"size": 2, "repeated": true, "independent": true, "shared": true})
    );
}

#[test]
fn tuple_bindings_specialize_the_result_of_a_generic_call() {
    let root = workspace("tuple-open-call");
    let source = format!(
        r#"{OPEN_VALUES}
let make<T>: fn() -> (Maybe<T>, Tagged<Int>) = | | => (none<T>(), tagged<Int>(1))
let (empty, item) = make()
artifact([(=)(empty, none<Int>()), (=)(empty, some("a")), same_origin(item, item)])
"#
    );
    assert_eq!(compile(&source, &root).unwrap(), json!([true, false, true]));
}

#[test]
fn tuple_bindings_preserve_equality_requirements_on_open_values() {
    let root = workspace("tuple-open-equality");
    let source = format!(
        "{OPEN_VALUES}let (pair, n) = (rule(), 2)\nlet functions: Rule<fn(Int) -> Int> = pair\nartifact(n)"
    );
    let error = compile(&source, &root).unwrap_err().to_string();
    assert!(error.contains("does not support equality"), "{error}");
}

#[test]
fn tuple_patterns_require_exact_shape_and_distinct_names() {
    let root = workspace("tuple-pattern-errors");
    for source in [
        "let (x, y) = [1, 2]\nartifact(x)",
        "let (x, y) = (1, 2, 3)\nartifact(x)",
        "let (x, y): (Int, String) = (1, true)\nartifact(x)",
        "artifact(map(|(x, y, z)| => x, [(1, 2)]))",
        "artifact(map(|x, y| => x, [(1, 2)]))",
        "artifact(indexed_map(|(x, y)| => x, [1]))",
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(
            error.contains("type error") || error.contains("cannot be a fn"),
            "{source}: {error}"
        );
    }
    for source in [
        "let (x, (y, x)) = (1, (2, 3))\nartifact(0)",
        "artifact(map(|(x, x)| => 0, [(1, 2)]))",
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(error.contains("duplicate"), "{source}: {error}");
    }
}

#[test]
fn explicit_record_refinement_reports_missing_and_unexpected_fields() {
    let root = workspace("exact-refinement");
    let error = compile(
        "type ProcessOptions {timeout_ms: Int}\nartifact(ProcessOptions {`timeout-ms`: 30000})",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("does not conform"), "{error}");
    assert!(error.contains("missing fields: timeout_ms"), "{error}");
    assert!(error.contains("unexpected fields: timeout-ms"), "{error}");
}

#[test]
fn explicit_record_refinement_reports_field_diffs_for_generic_nominals() {
    let root = workspace("generic-exact-refinement");
    let error = compile(
        "type Pair<T> {first: T, second: T}\nartifact(Pair<Int> {first: 1, other: 2})",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("missing fields: second"), "{error}");
    assert!(error.contains("unexpected fields: other"), "{error}");
}

#[test]
fn recursive_evaluation_is_bounded() {
    let root = workspace("fuel");
    let error = compile(
        "let loop: fn(Int) -> Int = |n| => loop(n)\nartifact(loop(0))",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("evaluation budget exceeded"), "{error}");
}

#[test]
fn repeated_pure_calls_fit_the_budget_by_reusing_results() {
    let root = workspace("memoized-budget");
    let calls = std::iter::repeat_n("identity(value)", 28_000)
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "let value = 7\nlet identity: fn(Int) -> Int = |item| => item\nartifact([{calls}])"
    );

    let artifact = compile(&source, &root).unwrap();
    assert_eq!(artifact.as_array().unwrap().len(), 28_000);
}

#[test]
fn duplicate_visible_function_signatures_are_rejected() {
    let root = workspace("lexical-recursion");
    let error = compile(
        r#"
          let walk: fn(List<Int>) -> Int = |items| => if (=)(count(items), 0) then 0 else walk(remove_at(items, 0))
let saved = walk
let before = saved([1, 2, 3])
let walk: fn(List<Int>) -> Int = |items| => 99
artifact {before: before, after: saved([1, 2, 3])}
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("duplicate visible overload walk"), "{error}");
}

#[test]
fn deeply_nested_non_function_expressions_are_bounded() {
    let root = workspace("expression-depth");
    let mut expression = String::from("\"value\"");
    for _ in 0..130 {
        expression = format!("str({expression})");
    }
    let source = format!("artifact({expression})");
    let error = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || compile(&source, &root).unwrap_err().to_string())
        .unwrap()
        .join()
        .unwrap();
    assert!(
        error.contains("expression nesting limit reached"),
        "{error}"
    );
}

#[test]
fn builtin_type_rules_are_total_and_assoc_checks_values() {
    let root = workspace("builtin-rules");
    let arity = compile("artifact(map())", &root).unwrap_err().to_string();
    assert!(arity.contains("expected 2, got 0"), "{arity}");

    let mismatch = compile(
        "type Counter {count: Int}\nlet update: fn(Counter) -> Counter = |value| => assoc(value, \":count\", \"many\")\nartifact {}",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        mismatch.contains("cannot assoc") || mismatch.contains("expected Int, got String"),
        "{mismatch}"
    );

    fs::write(root.join("empty.json"), "{}").unwrap();
    for source in [
        "artifact(get(read_json(\"empty.json\"), 0))",
        "type Counter {count: Int}\nartifact(assoc(Counter {count: 1}, 0, 2))",
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(error.contains("expected String, got Int"), "{error}");
    }

    let keys = compile(
        r#"
          type Counter {count: Int}
let original = Counter {count: 1}
artifact {read: original.count, changed: assoc(original, "count", 2).count}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(keys, json!({"read":1,"changed":2}));
}

#[test]
fn group_by_produces_native_map_and_preserves_bucket_source_order() {
    let root = workspace("group_by-order");
    let artifact = compile(
        r#"
          let first_character: fn(String) -> String = |value| => if (=)(value, "a1") then "a" else "b"
let grouped = group_by(first_character, ["b1", "a1", "b2"])
let empty = group_by(((|value| => value): fn(String) -> String), ([]: List<String>))
let skewed = group_by(((|value| => "all"): fn(Int) -> String), [1, 2, 3, 4, 5, 6, 7, 8])
let interleaved = group_by(((|value| => if (=)(value, "a1") then "a" else if (=)(value, "a2") then "a" else "b"): fn(String) -> String), ["a1", "b1", "a2", "b2"])
artifact {grouped: grouped, a: __map_get(grouped, "a"), b: __map_get(grouped, "b"), b_concatenated: concat(__map_get(grouped, "b"), ["b3"]), b_equals_list: (=)(__map_get(grouped, "b"), ["b1", "b2"]), empty: empty, skewed: __map_get(skewed, "all"), interleaved_a: __map_get(interleaved, "a"), interleaved_b: __map_get(interleaved, "b")}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(
        artifact,
        json!({
            "grouped": {"a": ["a1"], "b": ["b1", "b2"]},
            "a": ["a1"],
            "b": ["b1", "b2"],
            "b_concatenated": ["b1", "b2", "b3"],
            "b_equals_list": true,
            "empty": {},
            "skewed": [1, 2, 3, 4, 5, 6, 7, 8],
            "interleaved_a": ["a1", "a2"],
            "interleaved_b": ["b1", "b2"]
        })
    );
}

#[test]
fn group_by_visits_left_to_right_and_stops_at_the_first_callback_error() {
    let root = workspace("group_by-callback-error");
    let error = compile(
        r#"
          let key: fn(String) -> String = |value| => if (=)(value, "first") then fail(str("visited:", value)) else fail(str("visited:", value))
artifact(group_by(key, ["first", "second"]))
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("visited:first"), "{error}");
    assert!(!error.contains("visited:second"), "{error}");
}

#[test]
fn group_by_rejects_invalid_static_calls() {
    let root = workspace("group_by-invalid-calls");
    for (label, source, expected) in [
        (
            "callback result",
            "artifact(group_by(((|value| => value): fn(Int) -> Int), [1]))",
            "group_by callback must return String",
        ),
        (
            "collection",
            "artifact(group_by(((|value| => str(value)): fn(Int) -> String), 1))",
            "group_by expects List",
        ),
        (
            "arity",
            "artifact(group_by(((|value| => str(value)): fn(Int) -> String)))",
            "arity: expected 2, got 1",
        ),
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(error.contains(expected), "{label}: {error}");
    }
}

#[test]
fn group_by_builtin_and_non_colliding_user_overload_are_distinguishable() {
    let root = workspace("group_by-overload");
    let artifact = compile(
        r#"
          let group_by: fn(Int) -> String = |value| => "custom"
let grouped = group_by(((|value| => value): fn(String) -> String), ["builtin", "builtin"])
artifact {custom: group_by(1), builtin: __map_get(grouped, "builtin")}
        "#,
        &root,
    )
    .unwrap();

    assert_eq!(
        artifact,
        json!({"custom": "custom", "builtin": ["builtin", "builtin"]})
    );
}

#[test]
fn canonical_and_sort_by_are_typed_deterministic_builtins() {
    let root = workspace("canonical-sort_by");
    let artifact = compile(
        r#"
          type Item {id: String, rank: Int}
type CanonicalMeta {z: Int, a: Int}
type CanonicalInput {nodes: List<String>, meta: CanonicalMeta, kind: String}
let items = ([Item {id: "third", rank: 30}, Item {id: "first", rank: 10}, Item {id: "second", rank: 20}]: List<Item>)
let ordered = sort_by(((|item| => item.id): fn(Item) -> String), items)
artifact {canonical: canonical(CanonicalInput {nodes: ["a", "b"], meta: CanonicalMeta {z: 2, a: 1}, kind: "edge"}), removed: remove_at(["a", "b", "c"], 1), string_ok: conforms("value", type_evidence(type_tag<String>())), string_bad: conforms(42, type_evidence(type_tag<String>())), item_ok: conforms(Item {id: "item", rank: 1}, type_evidence(type_tag<Item>())), ids: map(((|item| => item.id): fn(Item) -> String), ordered)}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "canonical": "{\"kind\":\"edge\",\"meta\":{\"a\":1,\"z\":2},\"nodes\":[\"a\",\"b\"]}",
            "removed": ["a", "c"],
            "string_ok": true,
            "string_bad": false,
            "item_ok": true,
            "ids": ["first", "second", "third"]
        })
    );

    let bad_key = compile(
        "artifact(sort_by(((|value| => value): fn(Int) -> Int), [2, 1]))",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        bad_key.contains("sort_by callback must return String"),
        "{bad_key}"
    );

    let bad_arity = compile("artifact(canonical(1, 2))", &root)
        .unwrap_err()
        .to_string();
    assert!(bad_arity.contains("expected 1, got 2"), "{bad_arity}");
}

#[test]
fn data_is_not_a_source_type_or_cast_target() {
    let root = workspace("removed-data");
    let declaration = compile("type Payload {value: Data}\nartifact {}", &root)
        .unwrap_err()
        .to_string();
    assert!(
        declaration.contains("unresolved symbol: Data"),
        "{declaration}"
    );

    let cast = compile("artifact(Data {value: 1})", &root)
        .unwrap_err()
        .to_string();
    assert!(cast.contains("unresolved symbol: Data"), "{cast}");
}

#[test]
fn type_tags_are_typed_canonical_witnesses() {
    let root = workspace("type-tags");
    let artifact = compile(
        "type Payload {value: Int}\nlet tag_of<T>: fn(T) -> TypeTag<T> = |value| => type_tag<T>()\nartifact(tag_of(Payload {value: 1}))",
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "kind":"named",
            "name":"<program>.Payload",
            "arguments":[],
            "body":{
                "kind":"record",
                "fields":[{
                    "name":"value",
                    "type":{"kind":"primitive","name":"Int"}
                }]
            }
        })
    );

    let unknown = compile("artifact(type_tag<Missing>())", &root)
        .unwrap_err()
        .to_string();
    assert!(unknown.contains("Missing"), "{unknown}");
}

#[test]
fn repeated_factory_identity_strings_are_ordinary_data() {
    let root = workspace("duplicate-factory-data");
    let artifact = compile("artifact([\"runtime.worker\", \"runtime.worker\"])", &root).unwrap();
    assert_eq!(artifact, json!(["runtime.worker", "runtime.worker"]));
}

#[test]
fn nested_callbacks_capture_enclosing_generic_binders() {
    let root = workspace("nested-generic-binders");
    let artifact = compile(
        "let contains<T>: fn(List<T>, T) -> Bool = |values, value| => (=)(count(filter(((|candidate| => (=)(candidate, value)): fn(T) -> Bool), values)), 1)\nartifact(contains([1, 2], 1))",
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!(true));
}

#[test]
fn generic_calls_unify_arguments_inside_the_same_nominal_type() {
    let root = workspace("nominal-generic-unification");
    let artifact = compile(
        "type Port<T> {actor: String}\nlet identity_port<O>: fn(Port<O>) -> Port<O> = |port| => port\nlet forward_port<T>: fn(Port<T>) -> Port<T> = |port| => identity_port(port)\nartifact(forward_port(Port<Int> {actor: \"worker\"}))",
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"actor":"worker"}));
}

#[test]
fn type_schema_preserves_qualified_nominals_and_substitutes_generics() {
    let root = workspace("type_schema");
    fs::write(
        root.join("core/types.mag"),
        "type Box<T> {value: T}\nlet schema = type_schema(type_tag<Box<List<String>>>())",
    )
    .unwrap();
    fs::write(
        root.join("main.mag"),
        "import core.types.{}\nartifact(core.types.schema)",
    )
    .unwrap();
    let artifact = compile_main(&root, json!({})).unwrap();
    assert_eq!(artifact["version"], 2);
    assert_eq!(artifact["root"]["kind"], "named");
    assert_eq!(artifact["root"]["name"], "core.types.Box");
    assert_eq!(
        artifact["root"]["body"]["fields"][0]["schema"]["kind"],
        "list"
    );
    assert_eq!(
        artifact["root"]["body"]["fields"][0]["schema"]["item"]["kind"],
        "string"
    );
}

#[test]
fn type_schema_rejects_non_data() {
    let root = workspace("type_schema-errors");
    for (ty, expected) in [
        (
            "fn(String) -> String",
            "Fn cannot enter a concrete semantic descriptor",
        ),
        (
            "Artifact",
            "Artifact cannot enter a concrete semantic descriptor",
        ),
        (
            "TypeTag<String>",
            "TypeTag cannot enter a concrete semantic descriptor",
        ),
    ] {
        let source = format!("artifact(type_schema(type_tag<{ty}>()))");
        let error = compile(&source, &root).unwrap_err().to_string();
        assert!(error.contains(expected), "{ty}: {error}");
    }
}

#[test]
fn generic_list_inference_preserves_element_evidence() {
    let root = workspace("generic-list-inference");
    for values in ["[1, 2]", "values", "([1, 2]: List<Int>)"] {
        let source = format!(
            r#"
          let values = [1, 2]
let element_tag<T>: fn(List<T>) -> TypeTag<T> = |values| => type_tag<T>()
artifact([type_evidence(element_tag({values})), type_evidence(type_tag<Int>())])
        "#
        );
        let evidence = compile(&source, &root).unwrap();
        assert_eq!(evidence[0], evidence[1], "{values}");
    }
}

#[test]
fn concrete_data_equality_is_recursive_and_float_bit_exact() {
    let root = workspace("concrete-equality");
    let artifact = compile(
        r#"
        type Comparable {a: List<Int>, b: List<Bool>}
let mapped = map(((|x| => x): fn(Int) -> Int), [1, 2])
artifact {list: (=)(mapped, [1, 2]), record: (=)(Comparable {b: [true, false], a: mapped}, Comparable {a: [1, 2], b: [true, false]}), ordered: not((=)([1, 2], [2, 1])), close: not((=)(1.0, 1.0000000000000002)), signed_zero: not((=)(0.0, -0.0)), same: (=)(-0.0, -0.0)}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"list":true,"record":true,"ordered":true,"close":true,"signed_zero":true,"same":true})
    );
}

#[test]
fn native_maps_and_sets_are_unordered_concrete_data() {
    let root = workspace("native-unordered-data");
    let artifact = compile(
        r#"
        type IdKey {id: Int}
let empty = __map_empty(type_tag<IdKey>(), type_tag<String>())
let left = __map_insert(__map_insert(empty, IdKey {id: 2}, "two"), IdKey {id: 1}, "one")
let right = __map_insert(__map_insert(empty, IdKey {id: 1}, "one"), IdKey {id: 2}, "two")
let set_empty = __set_empty(type_tag<Int>())
let a = __set_insert(__set_insert(set_empty, 2), 1)
let b = __set_insert(__set_insert(set_empty, 1), 2)
let keyed = __map_insert(__map_empty(type_tag<Set<Int>>(), type_tag<Bool>()), a, true)
artifact {map: left, set: a, map_equal: (=)(left, right), set_equal: (=)(a, b), lookup: __map_get(left, IdKey {id: 1}), set_key: __map_get(keyed, b), map_count: __map_count(left), set_count: __set_count(a), map_has: __map_contains(left, IdKey {id: 2}), map_missing: __map_contains(left, IdKey {id: 3}), set_has: __set_contains(a, 1), set_missing: __set_contains(a, 3)}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "map":{"$mag":"map","entries":[[{"id":1},"one"],[{"id":2},"two"]]},
            "set":{"$mag":"set","items":[1,2]},
            "map_equal":true,"set_equal":true,"lookup":"one","set_key":true,
            "map_count":2,"set_count":2,"map_has":true,"map_missing":false,"set_has":true,"set_missing":false
        })
    );
}

#[test]
fn native_collection_duplicates_and_missing_lookup_fail() {
    let root = workspace("native-duplicate-data");
    for (source, message) in [
        (
            r#"let m = __map_empty(type_tag<Int>(), type_tag<String>())
artifact(__map_insert(__map_insert(m, 1, "first"), 1, "second"))"#,
            "duplicate Map key",
        ),
        (
            r#"type SetItem {x: Int}
let s = __set_empty(type_tag<SetItem>())
artifact(__set_insert(__set_insert(s, SetItem {x: 1}), SetItem {x: 1}))"#,
            "duplicate Set member",
        ),
        (
            r#"artifact(__map_get(__map_empty(type_tag<Int>(), type_tag<String>()), 1))"#,
            "Map key not found",
        ),
        (r#"artifact {same: 1, same: 2}"#, "duplicate"),
        (
            r#"type Bad {same: Int, same: String}
artifact {}"#,
            "duplicate",
        ),
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(error.contains(message), "{source}: {error}");
    }
}

#[test]
fn maps_and_sets_have_no_ordered_collection_or_record_surface() {
    let root = workspace("native-no-enumeration");
    for expression in [
        "keys(m)",
        "get(m, \"key\")",
        "m.key",
        "assoc(m, \"key\", 1)",
        "first(m)",
        "remove_at(m, 0)",
        "map(((|x| => x): fn(Int) -> Int), m)",
        "keys(s)",
        "first(s)",
        "remove_at(s, 0)",
        "fold(((|a, b| => a): fn(Int, Int) -> Int), 0, s)",
    ] {
        let source = format!(
            r#"
            let m = __map_empty(type_tag<String>(), type_tag<Int>())
let s = __set_empty(type_tag<Int>())
artifact({expression})"#
        );
        assert!(compile(&source, &root).is_err(), "{expression}");
    }
    assert_eq!(
        compile(
            r#"
        type Pair {a: Int, b: Int}
type Single {a: Int}
let pair = Pair {b: 2, a: 1}
let single = Single {a: 1}
artifact {keys: keys(pair), get: single.a, assoc: assoc(single, "a", 2)}"#,
            &root
        )
        .unwrap(),
        json!({"keys":["a","b"],"get":1,"assoc":{"a":2}})
    );
}

#[test]
fn a_dot_reads_the_field_of_any_expression() {
    let root = workspace("fields-with-a-dot");
    fs::write(root.join("m.mag"), "let a = 100").unwrap();
    fs::write(root.join("data.json"), r#"{"key":{"a":1}}"#).unwrap();
    let declarations = r#"import m.{}
import m as aliased
type Inner {b: Int, type: String}
type Outer {a: Int, inner: Inner}
type Choice = Some(Outer) | None
let outer = Outer {a: 7, inner: Inner {b: 1, type: "kept"}}
let make: fn(Int) -> Outer = |n| => outer
let each<A, B>: fn(fn(A) -> B, List<A>) -> List<B> = |f, xs| => map(f, xs)
let data = read_json("data.json")
"#;
    let run = |tail: &str| {
        fs::write(root.join("main.mag"), format!("{declarations}{tail}")).unwrap();
        compile_main_in(&root, json!({}), std::slice::from_ref(&root))
    };

    for (expression, value) in [
        (
            "[make(1).a, make(1).inner.b, first([outer]).a]",
            json!([7, 1, 7]),
        ),
        (
            "[(outer).a, Outer {a: 5, inner: outer.inner}.a, outer.inner.b]",
            json!([7, 5, 1]),
        ),
        (
            "match Choice.None { case Some(some) => some, case None => outer }.a",
            json!(7),
        ),
        ("outer.inner.type", json!("kept")),
        ("each(|item| => item.inner.b, [outer])", json!([1])),
        // A name bound around the path wins over the module of that name.
        ("m.a", json!(100)),
        ("aliased.a", json!(100)),
        ("map(|m| => m.a, [outer])", json!([7])),
        ("map(|aliased| => aliased.a, [outer])", json!([7])),
        (
            "match Choice.Some(outer) { case Some(m) => m.a, case None => m.a }",
            json!(7),
        ),
        (
            "match Choice.None { case Some(m) => m.a, case None => m.a }",
            json!(100),
        ),
        ("{\n  let m = outer\n  m.a\n}", json!(7)),
        (
            r#"[get(data, "key"), get(data, "none"), get(get(data, "key"), "a")]"#,
            json!([{"a":1}, null, 1]),
        ),
    ] {
        assert_eq!(
            run(&format!("artifact({expression})")).unwrap(),
            value,
            "{expression}"
        );
    }

    for (tail, at, message) in [
        (
            "artifact(outer.nope)",
            "nope",
            "Outer has no field nope; its fields are a, inner",
        ),
        (
            "artifact(map(|m| => m.nope, [outer]))",
            "nope",
            "Outer has no field nope; its fields are a, inner",
        ),
        (
            "artifact(each(|x| => each(|y| => y.nope, [x.inner]), [outer]))",
            "nope",
            "Inner has no field nope; its fields are b, type",
        ),
        (
            "artifact(Choice.Some(outer).a)",
            "a",
            "Choice is a choice between alternatives; match it before reading the field a",
        ),
        ("artifact(count([1]).a)", "a", "Int is not a record and has no field a"),
        (
            "artifact(data.key)",
            "key",
            "a JSON value has no fields to check, only keys that may be missing; write get(value, \"key\")",
        ),
        (
            "let read<T>: fn(T) -> Int = |x| => x.a\nartifact(read(outer))",
            "a",
            "T is a type parameter and can be any type, so its values have no field a",
        ),
    ] {
        let MagError::Syntax(diagnostic) = run(tail).unwrap_err() else {
            panic!("no place in the source: {tail}");
        };
        assert_eq!(diagnostic.code, "MAG3002", "{tail}");
        assert_eq!(diagnostic.message, message, "{tail}");
        assert_eq!(
            &diagnostic.source[diagnostic.span.start..diagnostic.span.end],
            at,
            "{tail}"
        );
    }

    let unknown = run("let read = |x| => x.a\nartifact(read(outer))")
        .unwrap_err()
        .to_string();
    assert!(
        unknown.contains("the type of lambda parameter x is not known here"),
        "{unknown}"
    );
    let old = run("artifact(get(outer, \"a\"))").unwrap_err().to_string();
    assert!(
        old.contains("get reads a key of a JSON value, got Outer; write value.a"),
        "{old}"
    );
}

#[test]
fn equality_rejects_behavior_in_nested_and_generic_positions() {
    let root = workspace("equality-obligations");
    for source in [
        "let f: fn(Int) -> Int = |x| => x\nartifact((=)(f, f))",
        "let f: fn(Int) -> Int = |x| => x\nartifact((=)([f], [f]))",
        "let f: fn(Int) -> Int = |x| => x\nartifact((=)({f: f}, {f: f}))",
        "type Box<T> = Box(T)\nlet f: fn(Int) -> Int = |x| => x\nlet b = Box<fn(Int) -> Int>.Box(f)\nartifact((=)(b, b))",
        "let eq<T>: fn(T, T) -> Bool = |a, b| => (=)(a, b)\nlet f: fn(Int) -> Int = |x| => x\nartifact(eq(f, f))",
        "let eq<T>: fn(T, T) -> Bool = |a, b| => (=)(a, b)\nlet alias = eq\nlet f: fn(Int) -> Int = |x| => x\nartifact(alias(f, f))",
        "let eq<T>: fn(T, T) -> Bool = |a, b| => (=)(a, b)\nlet twice<T>: fn(T) -> Bool = |a| => eq(a, a)\nlet f: fn(Int) -> Int = |x| => x\nartifact(twice(f))",
        "let eq<T>: fn(T, T) -> Bool = |a, b| => (=)(a, b)\nlet f: fn(Int) -> Int = |x| => x\nartifact(if true then true else eq(f, f))",
        "artifact(__set_empty(type_tag<fn(Int) -> Int>()))",
        "artifact(__map_empty(type_tag<`:f`<fn(Int) -> Int>>(), type_tag<String>()))",
    ] {
        assert!(compile(source, &root).is_err(), "accepted {source}");
    }
    assert_eq!(
        compile(
            r#"
        type DataBox {data: List<Int>}
let eq<T>: fn(T, T) -> Bool = |a, b| => (=)(a, b)
let twice<T>: fn(T) -> Bool = |a| => eq(a, a)
let identity<T>: fn(T) -> T = |a| => a
let f = identity(((|x| => x): fn(Int) -> Int))
artifact {equal: twice(DataBox {data: [1, 2]}), function: f(7)}"#,
            &root
        )
        .unwrap(),
        json!({"equal":true,"function":7})
    );
}

#[test]
fn empty_native_collections_keep_their_wire_type() {
    let root = workspace("empty-native-wire");
    assert_eq!(
        compile(
            r#"artifact {map: __map_empty(type_tag<Int>(), type_tag<Bool>()), strings: __map_empty(type_tag<String>(), type_tag<Int>()), set: __set_empty(type_tag<String>())}"#,
            &root
        )
        .unwrap(),
        json!({
            "map":{"$mag":"map","entries":[]},"strings":{},"set":{"$mag":"set","items":[]}
        })
    );
}

#[test]
fn nominal_constructor_and_product_keys_remain_distinct_data() {
    let root = workspace("native-key-constructor");
    assert_eq!(compile(r#"
        type Key = Left(Int) | Right(Int)
let m = __map_empty(type_tag<Key>(), type_tag<String>())
let m1 = __map_insert(m, Key.Left(1), "left")
let m2 = __map_insert(m1, Key.Right(1), "right")
let tuple = ([1, "a"]: (Int, String))
let tuples = __set_insert(__set_empty(type_tag<(Int, String)>()), tuple)
artifact {left: __map_get(m2, Key.Left(1)), right: __map_get(m2, Key.Right(1)), tuple: __set_contains(tuples, ([1, "a"]: (Int, String)))}"#, &root).unwrap(), json!({"left":"left","right":"right","tuple":true}));
}

#[test]
fn ordinary_core_modules_expose_unordered_maps_and_sets() {
    let root = workspace("core-native-collections");
    fs::write(
        root.join("main.mag"),
        r#"
        import core.map.{}
import core.set.{}
let map = core.map.insert((core.map.empty<Int, String>(): Map<Int, String>), 1, "one")
let set = core.set.insert(core.set.empty<String>(), "ready")
artifact {map_value: core.map.get(map, 1), map_count: core.map.count(map), set_member: core.set.contains(set, "ready"), set_count: core.set.count(set)}
        "#,
    )
    .unwrap();
    let module_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("lib");
    assert_eq!(
        compile_main_in(&root, json!({}), std::slice::from_ref(&module_root)).unwrap(),
        json!({"map_value":"one", "map_count":1, "set_member":true, "set_count":1})
    );

    for source in [
        r#"import core.map.{}
let map = core.map.insert((core.map.empty<Int, String>(): Map<Int, String>), 1, "one")
artifact(core.map.insert(map, 1, "again"))"#,
        r#"import core.set.{}
let set = core.set.insert(core.set.empty<String>(), "ready")
artifact(core.set.insert(set, "ready"))"#,
    ] {
        fs::write(root.join("main.mag"), source).unwrap();
        assert!(compile_main_in(&root, json!({}), std::slice::from_ref(&module_root)).is_err());
    }
}

#[test]
fn generic_equality_obligations_are_static_in_higher_order_dead_code() {
    let root = workspace("equality-higher-order-static");
    for invocation in [
        "apply(eq, f)",
        "apply(if true then eq else eq, f)",
        "apply(CompareHolder {equal: eq}.equal, f)",
    ] {
        let source = format!(
            r#"
            type CompareHolder {{equal: fn(Int, Int) -> Bool}}
let eq<T>: fn(T, T) -> Bool = |a, b| => (=)(a, b)
let apply<T>: fn(fn(T, T) -> Bool, T) -> Bool = |compare, value| => compare(value, value)
let f: fn(Int) -> Int = |x| => x
artifact(if true then true else {invocation})"#
        );
        let valid = source.replace(invocation, &invocation.replace(", f)", ", 7)"));
        assert_eq!(
            compile(&valid, &root).unwrap_or_else(|error| panic!("{invocation}: {error}")),
            json!(true),
            "valid {invocation}"
        );
        assert!(compile(&source, &root).is_err(), "accepted {invocation}");
    }
}

#[test]
fn native_collections_support_ordinary_generic_wrappers() {
    let root = workspace("native-generic-wrappers");
    let source = r#"
        let empty<K, V>: fn(TypeTag<K>, TypeTag<V>) -> Map<K, V> = |key, value| => __map_empty(key, value)
let insert<K, V>: fn(Map<K, V>, K, V) -> Map<K, V> = |map, key, value| => __map_insert(map, key, value)
let lookup<K, V>: fn(Map<K, V>, K) -> V = |map, key| => __map_get(map, key)
let same<T>: fn(T, T) -> Bool = |left, right| => (=)(left, right)
let table = insert(empty(type_tag<String>(), type_tag<Int>()), ":key", 1)
artifact {lookup: lookup(table, ":key"), table: table, keyword: (=)(":key", ":key"), equal: same(table, insert(empty(type_tag<String>(), type_tag<Int>()), ":key", 1))}
    "#;
    assert_eq!(
        compile(source, &root).unwrap(),
        json!({"lookup":1,"table":{":key":1},"keyword":true,"equal":true})
    );
}

#[test]
fn equality_obligations_survive_forward_computed_function_bindings() {
    let root = workspace("equality-forward-computed");
    let source = r#"
        let compare = ((if true then eq else eq): fn(fn(Int) -> Int, fn(Int) -> Int) -> Bool)
let eq<T>: fn(T, T) -> Bool = |a, b| => (=)(a, b)
let f: fn(Int) -> Int = |x| => x
artifact(if true then true else compare(f, f))
    "#;
    assert!(compile(source, &root).is_err());
    assert_eq!(
        compile(
            r#"
        let compare = ((if true then eq else eq): fn(Int, Int) -> Bool)
let eq<T>: fn(T, T) -> Bool = |a, b| => (=)(a, b)
artifact(compare(1, 1))"#,
            &root
        )
        .unwrap(),
        json!(true)
    );
}

#[test]
fn closures_the_evaluator_still_holds_keep_their_bindings_through_many_calls() {
    let artifact = compile(
        r#"
type Boxed = Box(Int)
type Held { read: fn(Int) -> Int }
let double: fn(List<Int>) -> List<Int> = |items| => concat(items, items)
let many = double(double(double(double(double(double(double([0, 0, 0, 0, 0, 0, 0, 0])))))))
let busy: fn(Int) -> Int = |salt| => count(indexed_map((|index, item| => match Boxed.Box(index) {
  case Box(n) => [n, salt]
}): fn(Int, Int) -> List<Int>, many))
let read: fn(fn(Int) -> Int) -> Int = |held| => held(0)
let first: fn(fn(Int) -> Int, Int) -> Int = |held, ran| => held(0)
let read_all: fn(List<fn(Int) -> Int>, Int) -> List<Int> = |held, ran| => map(read, held)
let make: fn(TypeDescriptor, Int) -> fn(Int) -> Int = |kind, value| => {
  let ran = busy(value)
  match Boxed.Box(value) { case Box(n) => ((|x| => n): fn(Int) -> Int) }
}
let kinds = [type_evidence(type_tag<Int>()), type_evidence(type_tag<String>())]

artifact {
  argument: first(match Boxed.Box(11) { case Box(n) => ((|x| => n): fn(Int) -> Int) }, busy(11)),
  item: read_all([match Boxed.Box(12) { case Box(n) => ((|x| => n): fn(Int) -> Int) }], busy(12)),
  callee: (Held { read: match Boxed.Box(13) { case Box(n) => ((|x| => n): fn(Int) -> Int) } }).read(busy(13)),
  mapped: map(read, indexed_map((|index, kind| => make(kind, index)): fn(Int, TypeDescriptor) -> fn(Int) -> Int, kinds)),
}
"#,
        std::path::Path::new("."),
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"argument": 11, "item": [12], "callee": 13, "mapped": [0, 1]})
    );
}

const ITEM_MODULE: &str = r#"
type Item {name: String}
let make: fn() -> Item = | | => Item {name: "from the module"}
"#;

#[test]
fn a_type_of_a_module_called_main_is_not_the_type_of_the_program() {
    let root = workspace("module-called-main");
    for module in ["main", "other", "program"] {
        fs::write(root.join(format!("{module}.mag")), ITEM_MODULE).unwrap();
        let error = compile(
            &format!(
                r#"import {module}.{{}}
type Item {{name: String}}
let name_of: fn(Item) -> String = |item| => item.name
artifact(name_of({module}.make()))"#
            ),
            &root,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(&format!("expected <program>.Item, got {module}.Item")),
            "{error}"
        );
    }
}

#[test]
fn the_program_and_a_module_called_main_may_declare_different_types_of_one_name() {
    let root = workspace("module-called-main-types");
    fs::write(root.join("main.mag"), ITEM_MODULE).unwrap();
    let artifact = compile(
        r#"import main as imported
type Item {count: Int}
artifact {
  own: type_evidence(type_tag<Item>()),
  imported: type_evidence(type_tag<imported.Item>()),
}"#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact["own"]["name"], "<program>.Item");
    assert_eq!(artifact["imported"]["name"], "main.Item");
}

#[test]
fn a_constructor_payload_is_not_a_type_of_a_module_named_like_the_constructor_owner() {
    let root = workspace("inline-payload-module");
    fs::create_dir_all(root.join("pkg")).unwrap();
    fs::write(
        root.join("pkg.mag"),
        r#"
type A = C {name: String} | D
let make: fn() -> A = | | => A.C("own")
let take: fn(A.C.Payload) -> String = |payload| => payload.name
let use: fn(A) -> String = |a| => match a {
  case C(payload) => take(payload),
  case D => "none",
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("pkg/A.mag"),
        r#"
type C {name: String}
let make: fn() -> C = | | => C {name: "from another module"}
"#,
    )
    .unwrap();
    let imports = "import pkg as owner\nimport pkg.A as other\n";
    let artifact = compile(
        &format!("{imports}artifact(owner.use(owner.make()))"),
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!("own"));

    let error = compile(
        &format!("{imports}artifact(owner.take(other.make()))"),
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("expected pkg:A.C, got pkg.A.C"), "{error}");
}

#[test]
fn a_quoted_type_name_with_a_dot_is_not_a_type_of_another_module() {
    let root = workspace("dotted-type-name");
    fs::create_dir_all(root.join("pkg")).unwrap();
    fs::write(
        root.join("pkg.mag"),
        "type `A.C` {name: String}\nlet take: fn(`A.C`) -> String = |payload| => payload.name\n",
    )
    .unwrap();
    fs::write(
        root.join("pkg/A.mag"),
        "type C {name: String}\nlet make: fn() -> C = | | => C {name: \"x\"}\n",
    )
    .unwrap();
    let error = compile(
        "import pkg as owner\nimport pkg.A as other\nartifact(owner.take(other.make()))",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("expected pkg:A.C, got pkg.A.C"), "{error}");
}

#[test]
fn a_generic_call_inside_its_own_argument_has_type_arguments_of_its_own() {
    let root = workspace("generic-call-in-its-own-argument");
    let wrap = "let wrap<T>: fn(T) -> List<T> = |value| => [value]\n";
    assert_eq!(
        compile(&format!("{wrap}artifact(wrap(wrap(3)))"), &root).unwrap(),
        json!([[3]])
    );

    let error = compile(
        "let head<Item>: fn(List<Item>) -> Item = |items| => first(items)\nartifact(head(3))",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("expected (List Item), got Int"), "{error}");
    assert!(!error.contains('\0'), "{error}");
}

#[test]
fn an_empty_list_takes_its_element_type_from_the_other_branches() {
    let root = workspace("empty-list-branches");
    let artifact = compile(
        r#"
type Size = None | One(Int) | Unknown
let sizes: fn(Size) -> Int = |size| => count(match size { case None => [], case One(value) => [value], case Unknown => [] })
let then_branch = if true then [1] else []
let else_branch = if true then [] else [1]
let nested = if true then [[]] else [[1]]
let elements = [[], [1], []]
let arms = match Size.One(2) { case None => [], case One(value) => [value, 1], case Unknown => [] }
artifact {sizes: sizes(Size.One(1)), then_branch: then_branch, else_branch: else_branch, nested: nested, elements: elements, arms: arms}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "sizes": 1, "then_branch": [1], "else_branch": [], "nested": [[]],
            "elements": [[], [1], []], "arms": [2, 1],
        })
    );

    for source in [
        "artifact(if true then [1] else [\"one\"])",
        "let values = if true then [] else 1\nartifact(values)",
        "let values = [[], [1], [\"one\"]]\nartifact(values)",
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(error.contains("type"), "{source}: {error}");
    }
}

#[test]
fn a_lambda_takes_its_types_from_the_place_where_it_is_used() {
    let root = workspace("lambda-context");
    fs::write(
        root.join("core/types.mag"),
        include_str!("../lib/core/types.mag"),
    )
    .unwrap();
    let artifact = compile(
        r##"
import core.types.{Option, Result, result_and_then, option_map}
type Score {name: String, value: Int}
type Step {label: String, run: fn(Int) -> Int}
type Rule = Check(fn(Int) -> Bool) | Pair(String, fn(Int) -> Int) | Named {name: String, test: fn(Int) -> Bool}
alias Handler = (Int) -> Int
newtype Wrapped = (Int) -> Int
let apply<A, B>: fn(A, fn(A) -> B) -> B = |value, f| => f(value)
let compose<A, B, C>: fn(fn(A) -> B, fn(B) -> C) -> fn(A) -> C = |f, g| => |value| => g(f(value))
let my_fold<S, T>: fn(fn(S, T) -> S, S, List<T>) -> S = |step, state, items| => fold(step, state, items)
let both_ways<A, B>: fn(fn(A) -> B, fn(B) -> A, A) -> B = |f, g, value| => f(g(f(value)))
let with_default<T>: fn(Option<T>, fn() -> T) -> T = |option, f| => match option { case Some(value) => value, case None => f() }
let numbers = [1, 2, 3]
let scores = map(|n| => Score {name: str("s", n), value: n}, numbers)
let names = map(|score| => score.name, scores)
let kept = filter(|score| => int_gt(score.value, 1), scores)
let total = count(filter(|n| => int_gt(n, 1), numbers))
let both = flat_map(|n| => if int_gt(n, 1) then [n, n] else [], numbers)
let nested = map(|n| => map(|m| => str(n, m), numbers), numbers)
let folded: List<Int> = fold(|acc, n| => concat(acc, [n]), [], numbers)
let folded2: List<Int> = my_fold(|acc, n| => concat(acc, [n]), [], numbers)
let folded3 = my_fold(|acc, n| => concat(acc, [str(n)]), ([]: List<String>), numbers)
let indexed = indexed_map(|i, n| => (i, n), numbers)
let grouped = count(sort_by(|s| => s.name, scores))
let applied = apply(3, |n| => {
  let double = int_mul(n, 2)
  let shown = str(double)
  [shown]
})
let step = Step {label: "a", run: |n| => int_mul(n, 3)}
let steps: List<Step> = map(|n| => Step {label: str(n), run: |x| => int_mul(x, n)}, numbers)
let rule = Rule.Check(|n| => int_gt(n, 2))
let rule2 = Rule.Pair("x", |n| => n)
let rule3 = Rule.Named(name: "x", test: |n| => true)
let h: Handler = |x| => int_mul(x, 5)
let w = (|x| => int_mul(x, 7)): Wrapped
let chosen: fn(Int) -> Int = if true then |x| => x else |x| => int_mul(x, 2)
let c2 = (if false then |x| => x else |x| => int_mul(x, 2)): fn(Int) -> Int
let pick: fn(Option<Int>) -> fn(Int) -> Int = |o| => match o { case Some(a) => |x| => int_mul(a, x), case None => |x| => x }
let res = result_and_then(|n| => if int_gt(n, 0) then Result.Ok(str(n)) else Result.Error("no"), Result<String, Int>.Ok(4))
let opt = option_map(|n| => str(n), Option.Some(3))
let composed: fn(Int) -> String = compose(|n| => int_mul(n, 2), |n| => str(n))
let pair: (fn(Int) -> Int, Int) = (|n| => int_mul(n, 2), 4)
let back = both_ways(|n| => str(n), |text| => count(text), 5)
let or_else: List<Int> = map(|n| => with_default(Option.Some(n), | | => 0), numbers)
let block = {
  let a = 1
  let b = 2
  [a, b]
}
let imm = (|x| => str(x, "!"))(4)
let later = map(|n| => int_mul(n, factor), numbers)
let factor = first(filter(|n| => int_gt(n, 2), numbers))
let opts: List<Option<Int>> = map(|n| => Option.None, numbers)
let tripled = step.run
artifact {
  names: names, kept: kept, total: total, both: both, nested: nested, folded: folded, folded2: folded2, folded3: folded3,
  indexed: indexed, grouped: grouped, applied: applied, step: tripled(2), h: h(1), chosen: chosen(3), c2: c2(3),
  steps: map(|s| => apply(2, s.run), steps),
  pick: apply(4, pick(Option.Some(2))), res: res, opt: opt, composed: composed(3), block: block, imm: imm, later: later, opts: opts, back: back, or_else: or_else
}
"##,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
         "applied": [
          "6"
         ],
         "back": "1",
         "or_else": [1, 2, 3],
         "block": [
          1,
          2
         ],
         "both": [
          2,
          2,
          3,
          3
         ],
         "c2": 6,
         "chosen": 3,
         "composed": "6",
         "folded": [
          1,
          2,
          3
         ],
         "folded2": [
          1,
          2,
          3
         ],
         "folded3": [
          "1",
          "2",
          "3"
         ],
         "grouped": 3,
         "h": 5,
         "imm": "4!",
         "indexed": [
          [
           0,
           1
          ],
          [
           1,
           2
          ],
          [
           2,
           3
          ]
         ],
         "kept": [
          {
           "name": "s2",
           "value": 2
          },
          {
           "name": "s3",
           "value": 3
          }
         ],
         "later": [
          3,
          6,
          9
         ],
         "names": [
          "s1",
          "s2",
          "s3"
         ],
         "nested": [
          [
           "11",
           "12",
           "13"
          ],
          [
           "21",
           "22",
           "23"
          ],
          [
           "31",
           "32",
           "33"
          ]
         ],
         "opt": {
          "constructor": "Some",
          "value": "3"
         },
         "opts": [
          {
           "constructor": "None",
           "value": null
          },
          {
           "constructor": "None",
           "value": null
          },
          {
           "constructor": "None",
           "value": null
          }
         ],
         "pick": 8,
         "res": {
          "constructor": "Ok",
          "value": "4"
         },
         "step": 6,
         "steps": [
          2,
          4,
          6
         ],
         "total": 2
        })
    );
}

/// Declarations for the failing programs below.
const LAMBDA_ERRORS: &str = r#"
let apply<A, B>: fn(fn(A) -> B) -> Int = |f| => 1
let each<A, B>: fn(fn(A) -> B, List<A>) -> List<B> = |f, xs| => map(f, xs)
let over: fn(fn(Int) -> Int) -> Int = |f| => f(1)
let over: fn(fn(String) -> Int) -> Int = |f| => f("a")
let numbers = [1, 2]
"#;

#[test]
fn a_lambda_without_enough_context_says_which_type_is_missing() {
    let root = workspace("lambda-context-errors");
    for (source, message, underlined) in [
        (
            "let f = |value| => value\nartifact(1)",
            "the type of lambda parameter value is not known here; write ((|value| => ...): fn(_) -> _) with a type for each _",
            "value",
        ),
        (
            "artifact(each(|n| => each(|m| => apply(|inner| => 1), numbers), numbers))",
            "the type of lambda parameter inner is not known here; write ((|inner| => ...): fn(_) -> _) with a type for each _",
            "inner",
        ),
        (
            "let all = fold(|out, n| => concat(out, [n]), [], numbers)\nartifact(all)",
            "the type of lambda parameter out is not known here in full; write ((|out, n| => ...): fn(List<_>, Int) -> List<_>) with a type for each _",
            "out",
        ),
        (
            "let none = each(|n| => [], numbers)\nartifact(none)",
            "the type this lambda returns is not known in full; write ((|n| => ...): fn(Int) -> List<_>) with a type for each _",
            "|",
        ),
        (
            "artifact(each(|a, b| => a, numbers))",
            "a lambda with parameters |a, b| cannot be a fn(Int) -> _",
            "|",
        ),
        // Only one of these bodies fits, but a body never selects an overload.
        (
            "artifact(over(|n| => int_mul(n, 2)))",
            "this lambda does not say which over is called: fn(fn(Int) -> Int) -> Int or fn(fn(String) -> Int) -> Int; write ((|n| => ...): fn(_) -> _) with a type for each _",
            "|",
        ),
    ] {
        let error = compile(&format!("{LAMBDA_ERRORS}{source}"), &root).unwrap_err();
        let mag::error::MagError::Syntax(diagnostic) = error else {
            panic!("{source}: expected a located error, got {error:?}");
        };
        assert_eq!(diagnostic.message, message, "{source}");
        assert_eq!(diagnostic.code, "MAG3001");
        assert_eq!(diagnostic.stage, "typecheck");
        let span = diagnostic.span;
        assert_eq!(&diagnostic.source[span.start..span.end], underlined, "{source}");
    }
}

#[test]
fn a_lambda_type_that_the_error_suggests_is_enough() {
    let root = workspace("lambda-suggested-types");
    let artifact = compile(
        &format!(
            r#"{LAMBDA_ERRORS}
let all = fold((|out, n| => concat(out, [n])): fn(List<Int>, Int) -> List<Int>, [], numbers)
let none = each((|n| => []): fn(Int) -> List<Int>, numbers)
artifact {{all: all, none: none, over: over((|n| => int_mul(n, 2)): fn(Int) -> Int)}}
"#
        ),
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"all": [1, 2], "none": [[], []], "over": 2})
    );
}

#[test]
fn a_mistake_in_a_lambda_body_is_not_blamed_on_the_context() {
    let root = workspace("lambda-body-errors");
    for (source, message) in [
        ("artifact(map(|n| => concat(n, \"a\"), numbers))", "expected String, got Int"),
        ("artifact(each(|n| => concat(n, \"a\"), numbers))", "expected String, got Int"),
        ("artifact(filter(|n| => n, numbers))", "filter callback must return Bool"),
        ("artifact(map(|n| => missing(n), numbers))", "unresolved symbol: missing"),
        (
            "let on<A, B>: fn(List<A>, fn(A) -> B) -> List<B> = |xs, f| => map(f, xs)\nlet on<A, B>: fn(Set<A>, fn(A) -> B) -> Int = |xs, f| => 1\nartifact(on([1, \"a\"], |n| => n))",
            "list elements must have one compatible type",
        ),
        // The first lambda has no type only because the second one has a mistake.
        (
            "let then<A, B, C>: fn(fn(B) -> C, fn(A) -> B, A) -> C = |g, f, a| => g(f(a))\nartifact(then(|b| => b, |a| => missing(a), 1))",
            "unresolved symbol: missing",
        ),
        (
            "let f: fn(List<Int>) -> List<String> = |xs| => each(|x| => x, xs)\nartifact(f(numbers))",
            "function returns (List Int), declared (List String)",
        ),
        (
            "let a = map(|n| => count(b), numbers)\nlet b = map(|n| => count(a), numbers)\nartifact(a)",
            "cannot infer recursive strict bindings: a, b",
        ),
    ] {
        let error = compile(&format!("{LAMBDA_ERRORS}{source}"), &root)
            .unwrap_err()
            .to_string();
        assert!(error.contains(message), "{source}: {error}");
    }
}

#[test]
fn arguments_that_are_not_lambdas_select_among_generic_overloads() {
    let root = workspace("lambda-generic-overloads");
    let artifact = compile(
        r#"
type Box<T> {value: T}
type Bag<T> {values: List<T>}
let over<A, B>: fn(fn(A) -> B, Box<A>) -> B = |f, box| => f(box.value)
let over<A, B>: fn(fn(A) -> B, Bag<A>) -> List<B> = |f, bag| => map(f, bag.values)
let each<A, B>: fn(Box<A>, fn(A) -> B) -> Box<B> = |box, f| => Box<B> {value: f(box.value)}
let each<A, B>: fn(List<A>, fn(A) -> B) -> List<B> = |values, f| => map(f, values)
let bind<A, B>: fn(A, fn(A) -> B) -> B = |value, f| => f(value)
let bind<A, B>: fn(List<A>, fn(A) -> List<B>) -> List<B> = |values, f| => flat_map(f, values)
artifact {
  box: over(|n| => str(n), Box<Int> {value: 1}),
  bag: over(|n| => str(n), Bag<Int> {values: [1, 2]}),
  bind: bind(1, |n| => str(n)),
  chain: each(each([1, 2], |n| => int_mul(n, 2)), |n| => str(n)),
}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"box": "1", "bag": ["1", "2"], "bind": "1", "chain": ["2", "4"]})
    );
}

#[test]
fn a_value_takes_the_type_arguments_it_left_open_from_its_neighbours() {
    let root = workspace("open-type-arguments-of-neighbours");
    let artifact = compile(
        r#"
type Maybe<T> = None | Some(T)
let none<T>: fn() -> Maybe<T> = | | => Maybe<T>.None
let empty = Maybe<Int>.None
let branches = map(|n| => if true then none() else Maybe.Some(n), [1])
let arms = map(|m| => match m { case None => none(), case Some(n) => Maybe.Some(n) }, [empty])
let elements = map(|n| => [none(), Maybe.Some(n)], [1])
let ascribed = (none(), 1): (Maybe<Int>, Int)
artifact {
  branches: (=)(branches, [empty]),
  arms: (=)(arms, [empty]),
  elements: (=)(elements, [[empty, Maybe.Some(1)]]),
  ascribed: (=)(ascribed, (empty, 1)),
  inline: (=)(if true then none() else Maybe.Some(1), empty),
}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"branches": true, "arms": true, "elements": true, "ascribed": true, "inline": true})
    );
}

#[test]
fn the_operands_of_a_builtin_settle_each_others_type_arguments() {
    let root = workspace("open-type-arguments-of-operands");
    let artifact = compile(
        r#"
type Maybe<T> = None | Some(T)
let none<T>: fn() -> Maybe<T> = | | => Maybe<T>.None
let empty = Maybe<Int>.None
artifact {
  equal: ((=)(empty, none()), (=)(none(), empty)),
  joined: (=)(concat([empty], [none()]), [empty, empty]),
  mapped: map((|m| => (=)(m, empty)): fn(Maybe<Int>) -> Bool, [none()]),
}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"equal": [true, true], "joined": true, "mapped": [true]})
    );
}

#[test]
fn a_lambda_beside_an_empty_list_uses_the_expected_result() {
    let root = workspace("lambda-beside-empty-list");
    let artifact = compile(
        r#"
type Report {values: List<Int>}
let build<T>: fn(T, fn(Int) -> T) -> T = |initial, step| => step(1)
let list: List<Int> = build([], |n| => [n])
let pair: (List<Int>, Int) = build(([], 0), |n| => ([n], n))
artifact {list: list, pair: pair, field: Report {values: build([], |n| => [n])}}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"list": [1], "pair": [[1], 1], "field": {"values": [1]}})
    );
}

#[test]
fn a_lambda_behind_branches_or_a_block_is_treated_like_a_lambda() {
    let root = workspace("lambda-behind-branches");
    let declarations = r#"
newtype Id = Int
newtype Step = (Int) -> Int
let over: fn(fn(Int) -> Int) -> Int = |f| => f(1)
let over: fn(fn(String) -> Int) -> Int = |f| => f("a")
let my_fold<S, T>: fn(fn(S, T) -> S, S, List<T>) -> S = |step, state, items| => fold(step, state, items)
"#;
    for argument in [
        "if true then |n| => int_mul(n, 2) else |n| => n",
        "{ |n| => int_mul(n, 2) }",
    ] {
        let error = compile(&format!("{declarations}artifact(over({argument}))"), &root)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("this lambda does not say which over is called"),
            "{argument}: {error}"
        );
    }

    let artifact = compile(
        &format!(
            r#"{declarations}
let step = (if true then |n| => int_mul(n, 2) else |n| => n): Step
let from_id = ({{ |id| => (id: Int) }}): fn(Id) -> Int
let ids = (my_fold(|out, id| => concat(out, [id]), [], [(1: Id)])): List<Id>
artifact {{step: (step: fn(Int) -> Int)(3), from_id: from_id((4: Id)), ids: ids}}
"#
        ),
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"step": 6, "from_id": 4, "ids": [1]}));
}

#[test]
fn a_type_argument_cannot_contain_itself() {
    let root = workspace("infinite-type-argument");
    let error = compile(
        r#"
let twin<T>: fn(T) -> (T, T) = |value| => (value, value)
let repeat<T>: fn(fn(T) -> T) -> Int = |f| => 1
artifact(repeat(twin))
        "#,
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("no overload repeat matches"), "{error}");
    assert!(!error.contains('\0'), "{error}");
}

#[test]
fn the_type_of_a_let_is_not_the_type_of_an_operand_or_a_called_lambda() {
    let root = workspace("let-type-of-operand");
    let artifact = compile(
        r#"
infixl 5 >>>
let (>>>)<A, B, C>: fn(fn(A) -> B, fn(B) -> C) -> fn(A) -> C = |f, g| => |value| => g(f(value))
let label: fn((Int, Int), Int) -> String = |pair, n| => str(n)
let show: fn(Int) -> String = (|n| => int_mul(n, 2)) >>> (|n| => str(n))
let named: String = (1, 2) label 3
let times: fn(Int) -> Int = (|a| => |b| => int_mul(a, b))(3)
artifact {show: show(2), named: named, times: times(4)}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"show": "4", "named": "3", "times": 12}));
}

#[test]
fn a_tuple_is_checked_against_the_type_expected_of_it() {
    let root = workspace("expected-tuple");
    // Nothing calls these functions, so only the checker can see the mistake.
    for source in [
        "let f: fn() -> (String, Int) = | | => (\"a\", true)\nartifact(1)",
        "let f: fn() -> (Int, Int) = | | => if true then (1, 2) else (1, \"b\")\nartifact(1)",
    ] {
        let error = compile(source, &root).unwrap_err().to_string();
        assert!(error.contains("type error"), "{source}: {error}");
    }

    let artifact = compile(
        r#"
type Maybe<T> = None | Some(T)
let ap<A, B>: fn(fn(A) -> B, A) -> B = |f, value| => f(value)
let pair: (Maybe<Int>, Maybe<Int>) = (Maybe.None, ap(|n| => Maybe.None, 1))
artifact((=)(pair, (Maybe<Int>.None, Maybe<Int>.None)))
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!(true));
}

#[test]
fn an_empty_list_in_an_argument_takes_its_element_type_from_the_others() {
    let root = workspace("empty-list-in-argument");
    let artifact = compile(
        r#"
type Size = None | One(Int)
let same<T>: fn(T) -> T = |value| => value
let list<T>: fn(List<T>) -> List<T> = |values| => values
artifact {
  arms: same(match Size.One(1) { case None => [], case One(n) => [n] }),
  elements: list([[], [1]]),
  pairs: list([([], 1), ([2], 2)]),
}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"arms": [1], "elements": [[], [1]], "pairs": [[[], 1], [[2], 2]]})
    );
}

#[test]
fn a_builtin_calls_a_lambda_at_the_types_of_the_generic_function_around_it() {
    let root = workspace("builtin-callback-in-generic-function");
    let artifact = compile(
        r#"
type Maybe<T> = None | Some(T)
let with<B>: fn(B) -> List<(Int, Maybe<B>)> = |extra| => map(|n| => (n, Maybe.Some(extra)), [1])
let present<B>: fn(List<B>) -> List<Maybe<B>> = |values| => map(|value| => Maybe.Some(value), values)
artifact {
  with: (=)(with("a"), [(1, Maybe<String>.Some("a"))]),
  present: (=)(present([[1], []]), [Maybe<List<Int>>.Some([1]), Maybe<List<Int>>.Some([])]),
}
        "#,
        &root,
    )
    .unwrap();
    assert_eq!(artifact, json!({"with": true, "present": true}));
}

#[test]
fn a_binding_takes_type_arguments_from_the_whole_of_its_value() {
    let root = workspace("binding-type-arguments");
    let declarations = r#"
type Maybe<T> = None | Some(T)
let none<T>: fn() -> Maybe<T> = | | => Maybe<T>.None
let some<T>: fn(T) -> Maybe<T> = |value| => Maybe.Some(value)
let ap<A, B>: fn(fn(A) -> B, A) -> B = |f, value| => f(value)
let konst<A, B>: fn(A) -> fn(B) -> A = |a| => |b| => a
"#;
    let artifact = compile(
        &format!(
            r#"{declarations}
let first_of = first([konst(1), (|n| => 2): fn(Int) -> Int])
let constant = konst(3)
let applied = ap(some, 1)
let mapped = map(some, [1])
let elements = [none(), some(1)]
let branch = if true then none() else some(1)
artifact {{
  first_of: first_of(5),
  constant: [constant("a"), constant(1)],
  applied: (=)(applied, Maybe.Some(1)),
  mapped: (=)(mapped, [Maybe.Some(1)]),
  elements: (=)(elements, [Maybe<Int>.None, Maybe.Some(1)]),
  branch: (=)(branch, Maybe<Int>.None),
}}
"#
        ),
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "first_of": 1, "constant": [3, 3], "applied": true, "mapped": true,
            "elements": true, "branch": true,
        })
    );
}

const OPEN_VALUES: &str = r#"
type Maybe<T> = None | Some(T)
type Tagged<T> {tag: TypeTag<T>, value: Int}
type Rule<T> {same: fn(T, T) -> Bool}
let none<T>: fn() -> Maybe<T> = | | => Maybe<T>.None
let some<T>: fn(T) -> Maybe<T> = |value| => Maybe.Some(value)
let later<T>: fn(Int) -> fn(Int) -> Maybe<T> = |a| => |b| => none()
let tagged<T>: fn(Int) -> Tagged<T> = |value| => Tagged<T> {tag: type_tag<T>(), value: value}
let rule<T>: fn() -> Rule<T> = | | => Rule<T> {same: |a, b| => (=)(a, b)}
"#;

#[test]
fn every_use_of_a_value_with_an_open_type_says_that_type_for_itself() {
    let root = workspace("open-values");
    let artifact = compile(
        &format!(
            r#"{OPEN_VALUES}
let ints: fn(List<Maybe<Int>>) -> Int = |items| => count(items)
let texts: fn(List<Maybe<String>>) -> Int = |items| => count(items)
let open = none()
let two = [none(), open]
let chosen = match open {{ case Some(item) => some(item), case None => open }}
let answer = later(1)
let same_answer = answer
let pair = rule()
let int: Maybe<Int> = chosen
let text: Maybe<String> = chosen
let from_function: (Maybe<Int>, Maybe<String>) = (answer(1), same_answer(1))
let numbers: Rule<Int> = pair
artifact {{
  arguments: [ints(two), texts(two), ints([open, some(1)]), texts([open])],
  equal: [(=)(open, Maybe<Int>.None), (=)(open, some("a")), (=)(int, none<Int>()), (=)(text, none<String>())],
  branch: (=)(if true then open else some(1), none<Int>()),
  function: (=)(from_function, (none<Int>(), none<String>())),
  record: numbers.same(1, 1),
  callback: map(|item| => 1, two),
  callback_name: count(map(answer, [1, 2])),
}}
"#
        ),
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "arguments": [2, 2, 2, 1], "equal": [true, false, true, true], "branch": true,
            "function": true, "record": true, "callback": [1, 1], "callback_name": 2,
        })
    );

    // A value that uses another one twice does not evaluate it twice.
    let mut source = format!("{OPEN_VALUES}let step0 = none()\n");
    for step in 1..40 {
        let before = format!("step{}", step - 1);
        source += &format!("let step{step} = first([{before}, {before}])\n");
    }
    source += "let last: Maybe<Int> = step39\nartifact((=)(last, none<Int>()))";
    assert_eq!(compile(&source, &root).unwrap(), json!(true));

    // The value has a type parameter of its own, which must support equality.
    let source = format!(
        "{OPEN_VALUES}let pair = rule()\nlet functions: Rule<fn(Int) -> Int> = pair\nartifact(1)"
    );
    let error = compile(&source, &root).unwrap_err().to_string();
    assert!(error.contains("does not support equality"), "{error}");
}

#[test]
fn a_call_of_a_returned_function_says_the_type_arguments_of_both_calls() {
    let root = workspace("returned-function");
    let source = format!(
        "{OPEN_VALUES}let word: Maybe<String> = later(1)(2)\nlet number: fn() -> Maybe<Int> = | | => later(1)(2)\nartifact([(=)(word, none<String>()), (=)(number(), none<Int>())])"
    );
    assert_eq!(compile(&source, &root).unwrap(), json!([true, true]));
}

#[test]
fn the_name_of_a_type_parameter_does_not_matter() {
    let root = workspace("type-parameter-names");
    // The functions that are called name theirs `T` too.
    for name in ["T", "U"] {
        let with = |body: &str| {
            let caller =
                format!("let start<T>: fn(T) -> {body}").replace("<T>", &format!("<{name}>"));
            let caller = caller.replace("(T)", &format!("({name})"));
            format!("{OPEN_VALUES}{caller}")
        };
        let compile = |body: &str| compile(&with(body), &root).map_err(|error| error.to_string());
        for body in [
            "Maybe<T> = |value| => {\n  let empty = none()\n  empty\n}\nartifact((=)(start(1), none<Int>()))",
            "Maybe<T> = |value| => {\n  let answer = later(1)\n  answer(1)\n}\nartifact((=)(start(1), none<Int>()))",
            "Bool = |value| => {\n  let empty = none()\n  (=)(empty, some(1))\n}\nartifact((=)(start(1), false))",
        ] {
            assert_eq!(compile(body), Ok(json!(true)), "{name}: {body}");
        }
        // Only the last use says a type, and it is not the one of the binding.
        let error = compile(
            "Tagged<T> = |value| => {\n  let found = tagged(1)\n  found\n}\nartifact(start(1).value)",
        )
        .unwrap_err();
        assert!(
            error.contains(
                "nothing in this call of tagged says its type parameter T; write tagged<_>(...)"
            ),
            "{name}: {error}"
        );
    }
}

#[test]
fn a_function_that_asks_for_a_type_nothing_says_names_the_call() {
    let root = workspace("asked-types");
    std::fs::write(
        root.join("tags.mag"),
        format!("{OPEN_VALUES}let value_of<A, B>: fn(A) -> Int = |item| => {{\n  let found = tagged<B>(1)\n  found.value\n}}\n"),
    )
    .unwrap();
    let compile = |body: &str| {
        let source = format!("import tags.{{tagged, value_of}}\nlet maybe<T>: fn(Bool) -> Int = |ask| => if ask then tagged<T>(1).value else 0\nlet returns<T>: fn() -> fn(Int) -> Int = | | => |n| => tagged<T>(n).value\nlet returned = returns()\n{body}");
        compile(&source, &root).map_err(|error| error.to_string())
    };
    for (body, message) in [
        ("artifact(tagged(1).value)", "nothing in this call of tagged says its type parameter T; write tagged<_>(...)"),
        ("let found = tagged(1)\nartifact(1)", "initializing found: nothing in this call of tagged says its type parameter T; write tagged<_>(...)"),
        ("artifact(value_of(\"a\"))", "nothing in this call of value_of says its type parameter B; write value_of<String, _>(...)"),
        ("artifact(maybe(true))", "nothing in this call of maybe says its type parameter T; write maybe<_>(...)"),
        ("artifact(returned(1))", "calling tagged: nothing says what the type parameter T is"),
        ("artifact(map(value_of, [1]))", "calling value_of: nothing says what the type parameter B is"),
        ("artifact(count(map(tagged, [1])))", "calling tagged: nothing says what the type parameter T is"),
    ] {
        let error = compile(body).unwrap_err();
        assert!(error.contains(message), "{body}: {error}");
    }
    // A function that doesn't ask needs no answer.
    for body in [
        "artifact(maybe(false))",
        "artifact(if false then tagged(1).value else 0)",
    ] {
        assert_eq!(compile(body), Ok(json!(0)), "{body}");
    }
}

#[test]
fn a_builtin_takes_no_other_value_for_one_of_a_type_parameter() {
    let root = workspace("builtin-type-parameter");
    for function in [
        "fn(Map<String, T>) -> Map<String, T> = |values| => __map_put(values, \"a\", 1)",
        "fn(Map<String, T>) -> T = |values| => __map_get_or(values, \"a\", 1)",
        "fn(Set<T>) -> Set<T> = |values| => __set_insert(values, 1)",
        "fn(T) -> Bool = |value| => (=)(1, value)",
    ] {
        let source = format!("let run<T>: {function}\nartifact(1)");
        let error = compile(&source, &root).unwrap_err().to_string();
        assert!(error.contains("expected T, got Int"), "{function}: {error}");
    }
}

#[test]
fn nested_constructor_fields_that_end_in_a_lambda_are_checked_once() {
    let root = workspace("nested-lambda-fields");
    // Checking each of these blocks twice at every level would take minutes.
    let nested = (0..20).fold("1".to_owned(), |inner, depth| {
        format!("run(Rule.With(f: {{ let k{depth} = {inner}\n |x{depth}| => int_mul(k{depth}, x{depth}) }}, value: 1))")
    });
    let source = format!(
        "type Rule<T> = With {{f: fn(T) -> T, value: T}}\nlet run<T>: fn(Rule<T>) -> T = |rule| => match rule {{ case With(with) => with.value }}\nlet unused: fn(Int) -> Int = |n| => {nested}\nartifact(1)"
    );
    assert_eq!(compile(&source, &root).unwrap(), json!(1));

    let error = compile(
        "type Rule<T> = With {f: fn(T) -> T, g: fn(T) -> T}\nartifact(match Rule.With(f: |x| => x, g: |y| => y) { case With(with) => 1 })",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("the type of lambda parameter x is not known here"),
        "{error}"
    );
}

#[test]
fn equal_contents_are_equal_whatever_type_the_values_carry() {
    let root = workspace("equality-of-contents");
    let artifact = compile(
        r#"
type Point {x: Int}
newtype Origin = Point
newtype Id = Int
type Named = With {x: Int, y: Int}
type Maybe<T> = None | Some(T)
let none<T>: fn() -> Maybe<T> = | | => Maybe<T>.None
let some<T>: fn(T) -> Maybe<T> = |value| => Maybe<T>.Some(value)
let is_pair: fn((Int, Int)) -> Bool = |pair| => (=)(pair, (1, 2))
let origin = (Point {x: 0}: Origin)
let open = none()
let lists = [Maybe<List<Int>>.Some([1]), Maybe<List<Int>>.Some([])]
let mapped = map(some, [[1], []])
let set = __set_insert(__set_empty(type_tag<Maybe<List<Int>>>()), Maybe<List<Int>>.Some([]))
let table = __map_insert(__map_empty(type_tag<Maybe<List<Int>>>(), type_tag<Int>()), first(remove_at(mapped, 0)), 7)
artifact {
  changed_record: (=)(assoc(Point {x: 1}, "x", 2), Point {x: 2}),
  changed_newtype: (=)(assoc(origin, "x", 0), origin),
  changed_payload: match Named.With(x: 1, y: 2) { case With(with) => (=)(assoc(with, "x", 1), with) },
  mapped: (=)(mapped, lists),
  open: (=)(Maybe<Int>.None, open),
  list_as_pair: is_pair([1, 2]),
  unwrapped: (=)(((1: Id): Int), 1),
  member: map(|item| => __set_contains(set, item), mapped),
  key: map(|item| => __map_contains(table, item), lists),
  got: __map_get(table, Maybe<List<Int>>.Some([])),
  put: __map_count(__map_put(table, Maybe<List<Int>>.Some([]), 8)),
  joined: __map_count(__map_union_left(table, __map_insert(__map_empty(type_tag<Maybe<List<Int>>>(), type_tag<Int>()), Maybe<List<Int>>.Some([]), 9))),
}
"#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "changed_record": true, "changed_newtype": true, "changed_payload": true,
            "mapped": true, "open": true, "list_as_pair": true, "unwrapped": true,
            "member": [false, true], "key": [false, true], "got": 7, "put": 1, "joined": 1,
        })
    );

    let declarations = "type Maybe<T> = None | Some(T)\nlet some<T>: fn(T) -> Maybe<T> = |value| => Maybe<T>.Some(value)\nlet mapped = first(map(some, [[], [1]]))\nlet written = Maybe<List<Int>>.Some([])\n";
    for (insertions, expected) in [
        (
            "__set_insert(__set_insert(__set_empty(type_tag<Maybe<List<Int>>>()), written), mapped)",
            "duplicate Set member",
        ),
        (
            "__map_insert(__map_insert(__map_empty(type_tag<Maybe<List<Int>>>(), type_tag<Int>()), written, 1), mapped, 2)",
            "duplicate Map key",
        ),
    ] {
        let error = compile(&format!("{declarations}artifact({insertions})"), &root)
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn different_constructors_and_types_stay_different() {
    let root = workspace("equality-differences");
    let declarations = r#"
type Cat {name: String}
type Dog {name: String}
newtype Id = Int
type Pet = Purrs(Cat) | Barks(Dog)
type Switch = Off | On
type Side = Left(Int) | Right(Int)
type Maybe<T> = None | Some(T)
let none<T>: fn() -> Maybe<T> = | | => Maybe<T>.None
let same<T>: fn(T, T) -> Bool = |left, right| => (=)(left, right)
let cat = Pet.Purrs(Cat {name: "Kit"})
let dog = Pet.Barks(Dog {name: "Kit"})
"#;
    let artifact = compile(
        &format!(
            r#"{declarations}
let pets = __set_insert(__set_insert(__set_empty(type_tag<Pet>()), cat), dog)
let sides = __map_insert(__map_insert(__map_empty(type_tag<Side>(), type_tag<String>()), Side.Left(1), "left"), Side.Right(1), "right")
artifact {{
  pets: same(cat, dog),
  switches: ((=)(Switch.Off, Switch.On), (=)([Switch.Off], [Switch.On])),
  sides: (=)(Side.Left(1), Side.Right(1)),
  nested: same(Maybe<Maybe<Int>>.Some(none()), none()),
  tuples: (=)((1, Side.Left(1)), (1, Side.Right(1))),
  pet_count: __set_count(pets),
  got: (__map_get(sides, Side.Left(1)), __map_get(sides, Side.Right(1))),
}}
"#
        ),
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "pets": false, "switches": [false, false], "sides": false, "nested": false,
            "tuples": false, "pet_count": 2, "got": ["left", "right"],
        })
    );

    for comparison in [
        r#"(=)(Cat {name: "Kit"}, Dog {name: "Kit"})"#,
        r#"same(Cat {name: "Kit"}, Dog {name: "Kit"})"#,
        "(=)((1: Id), 1)",
        "(=)(1, (1: Id))",
        "(=)([1, 2], (1, 2))",
        "(=)(Maybe<Int>.None, Maybe<String>.None)",
    ] {
        assert!(
            compile(&format!("{declarations}artifact({comparison})"), &root).is_err(),
            "{comparison}"
        );
    }
}

/// Types that look alike, each of them different from all the others.
const LOOKALIKES: &str = r#"
import pets as pets
type Cat {name: String}
type Dog {name: String}
type Phantom<T> {name: String}
newtype Id = Int
newtype Key = Int
type Pet = Cat(Cat) | Dog(Dog)
type Animal = Cat(Cat) | Dog(Dog)
type Maybe<T> = None | Some(T)
alias Label = String
let evidence<T>: fn() -> TypeDescriptor = | | => type_evidence(type_tag<T>())
let types = [
  evidence<Unit>(), evidence<Bool>(), evidence<Int>(), evidence<Float>(), evidence<String>(),
  evidence<JsonValue>(), evidence<Cat>(), evidence<Dog>(), evidence<pets.Cat>(),
  evidence<Phantom<Int>>(), evidence<Phantom<String>>(), evidence<Id>(), evidence<Key>(),
  evidence<Pet>(), evidence<Animal>(), evidence<Maybe<Int>>(), evidence<Maybe<Id>>(),
  evidence<Maybe<Maybe<Int>>>(), evidence<List<Int>>(), evidence<Set<Int>>(),
  evidence<List<List<Int>>>(), evidence<Map<Int, Int>>(), evidence<(Int, Int)>(),
  evidence<(Int, String)>(), evidence<(String, Int)>(), evidence<((Int, Int), Int)>(),
  evidence<(Int, (Int, Int))>(), evidence<(Int, Int, Int)>(), evidence<Map<String, Int>>(),
]
"#;

#[test]
fn types_are_equal_when_they_are_the_same_type() {
    let root = workspace("equality-of-types");
    fs::write(root.join("pets.mag"), "type Cat {name: String}\n").unwrap();
    let artifact = compile(
        &format!(
            r#"{LOOKALIKES}
type Port {{wire: String, `type`: TypeDescriptor, type_id: SemanticTypeId}}
let port: fn(String, TypeDescriptor) -> Port = |wire, it| => Port {{wire: wire, `type`: it, type_id: type_id(it)}}
let same<T>: fn(T, T) -> Bool = |left, right| => (=)(left, right)
let compared: fn(fn(TypeDescriptor, TypeDescriptor) -> Bool) -> List<List<Bool>> = |test| =>
  map(|left| => map(|right| => test(left, right), types), types)
artifact {{
  by_type: compared(|left, right| => (=)(left, right)),
  by_text: compared(|left, right| => (=)(canonical(left), canonical(right))),
  by_id: compared(|left, right| => same(type_id(left), type_id(right))),
  inside: compared(|left, right| => same([port("a", left)], [port("a", right)])),
  other_field: same(port("a", evidence<Cat>()), port("b", evidence<Cat>())),
  made: (=)(list_type(evidence<Int>()), evidence<List<Int>>()),
  alias: (=)(evidence<Label>(), evidence<String>()),
}}
"#
        ),
        &root,
    )
    .unwrap();
    let types = artifact["by_type"].as_array().unwrap().len();
    let only_itself = (0..types)
        .map(|left| (0..types).map(|right| left == right).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    for comparison in ["by_type", "by_text", "by_id", "inside"] {
        assert_eq!(artifact[comparison], json!(only_itself), "{comparison}");
    }
    assert_eq!(artifact["other_field"], false);
    assert_eq!(artifact["made"], true);
    assert_eq!(artifact["alias"], true);

    for (comparison, expected) in [
        (
            "(=)(type_tag<Int>(), type_tag<Int>())",
            "type (TypeTag Int) does not support equality; compare type_evidence(tag)",
        ),
        (
            "(=)(type_schema(type_tag<Int>()), type_schema(type_tag<Int>()))",
            "type TypeSchema does not support equality",
        ),
        (
            "(=)(pack(evidence<Int>()), pack(evidence<Int>()))",
            "type PackedValue does not support equality",
        ),
        // A type is no value of the type.
        (
            "(=)(evidence<Unit>(), nil)",
            "expected Unit, got TypeDescriptor",
        ),
    ] {
        let source = format!("{LOOKALIKES}artifact({comparison})");
        let error = compile(&source, &root).unwrap_err().to_string();
        assert!(error.contains(expected), "{comparison}: {error}");
    }
}

#[test]
fn an_import_keeps_values_with_equal_contents_and_different_types() {
    let root = workspace("import-equal-contents");
    fs::write(
        root.join("pets.mag"),
        r#"
type Cat {name: String}
type Dog {name: String}
newtype Id = Int
type Maybe<T> = None | Some(T)
let pet = Cat {name: "Kit"}
let pet = Dog {name: "Kit"}
let number = 1
let number = (1: Id)
let nothing = Maybe<Int>.None
let nothing = Maybe<String>.None
let list: List<Int> = []
let list: List<String> = []
let renamed = assoc(Cat {name: "Kit"}, "name", "Tom")
"#,
    )
    .unwrap();
    let artifact = compile(
        r#"
import pets.{}
let cat: fn(pets.Cat) -> String = |value| => value.name
let dog: fn(pets.Dog) -> String = |value| => value.name
let int: fn(Int) -> String = |value| => "Int"
let id: fn(pets.Id) -> String = |value| => "Id"
let maybe_int: fn(pets.Maybe<Int>) -> String = |value| => "Int"
let maybe_string: fn(pets.Maybe<String>) -> String = |value| => "String"
let ints: fn(List<Int>) -> String = |value| => "Int"
let strings: fn(List<String>) -> String = |value| => "String"
artifact {
  pet: (cat(pets.pet), dog(pets.pet)),
  number: (int(pets.number), id(pets.number)),
  nothing: (maybe_int(pets.nothing), maybe_string(pets.nothing)),
  list: (ints(pets.list), strings(pets.list)),
  renamed: cat(pets.renamed),
}
"#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({
            "pet": ["Kit", "Kit"], "number": ["Int", "Id"], "nothing": ["Int", "String"],
            "list": ["Int", "String"], "renamed": "Tom",
        })
    );
}

#[test]
fn an_input_without_sources_is_not_covered() {
    let root = workspace("uncovered-input");
    let artifact = compile(
        r#"
let pair = type_evidence(type_tag<(Int, String)>())
let int = type_evidence(type_tag<Int>())
let string = type_evidence(type_tag<String>())
artifact {
  nothing: (descriptor_input_covered_by(pair, []), descriptor_input_covered_by(int, [])),
  half: descriptor_input_covered_by(pair, [int]),
  whole: (descriptor_input_covered_by(pair, [pair]), descriptor_input_covered_by(pair, [int, string])),
}
"#,
        &root,
    )
    .unwrap();
    assert_eq!(
        artifact,
        json!({"nothing": [false, false], "half": false, "whole": [true, true]})
    );

    let error = compile(
        "artifact(descriptor_input_assignments(type_evidence(type_tag<(Int, String)>()), []))",
        &root,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("incoming edge types do not completely cover the input"),
        "{error}"
    );
}

#[test]
fn the_name_of_a_type_is_no_value() {
    let root = workspace("type-is-no-value");
    let declarations = "type Foo {x: Int}\ntype Pick = One | Two\n";
    for (program, name) in [
        ("artifact {result: int_gt(Int, 1)}", "Int"),
        ("artifact {result: str(Int)}", "Int"),
        ("artifact {result: [Int, String]}", "Int"),
        ("let copy = Foo\nartifact {result: 1}", "Foo"),
        ("let copy: Foo = Foo\nartifact {result: 1}", "Foo"),
        ("let copy = Foo {x: Int}\nartifact {result: 1}", "Int"),
        (
            "let of_foo: fn(Foo) -> Int = |foo| => foo.x\nartifact {result: of_foo(Foo)}",
            "Foo",
        ),
        (
            "let either = if true then 1 else Int\nartifact {result: 1}",
            "Int",
        ),
        ("artifact {result: map(|x| => Pick, [1])}", "Pick"),
        ("artifact {result: type_evidence(Foo)}", "Foo"),
        ("artifact {result: Map}", "Map"),
        ("artifact {result: Foo(1)}", "Foo"),
        (
            "let same<T>: fn(T) -> T = |x| => T\nartifact {result: same(1)}",
            "T",
        ),
    ] {
        let error = compile(&format!("{declarations}{program}"), &root).unwrap_err();
        let expected = format!("{name} is a type, but a value is expected here");
        assert!(error.to_string().contains(&expected), "{program}: {error}");
    }
}

#[test]
fn a_value_and_a_type_of_one_name_do_not_meet() {
    let root = workspace("value-beside-type");
    for (program, expected) in [
        ("type Foo {x: Int}\nlet copy = Foo\nlet Foo = 5\nartifact {result: copy}", json!(5)),
        ("type Foo {x: Int}\nlet Foo: Foo = Foo {x: 1}\nartifact {result: Foo.x}", json!(1)),
        ("let Int = 5\nlet next: Int = Int\nartifact {result: next}", json!(5)),
        // The parameter `T` has the type `T`, whose name the body still means.
        (
            "let tag<T>: fn(T) -> TypeTag<T> = |T| => type_tag<T>()\nlet same = (=)(type_evidence(tag(1)), type_evidence(type_tag<Int>()))\nartifact {result: same}",
            json!(true),
        ),
    ] {
        assert_eq!(compile(program, &root).unwrap()["result"], expected, "{program}");
    }
    for program in [
        "let Foo = 5\nlet x: Foo = 1\nartifact {result: x}",
        "let Foo = 5\nlet x: List<Foo> = []\nartifact {result: x}",
        "let Foo = 5\nlet x: Foo<Int> = 1\nartifact {result: x}",
        "let Foo = 5\nlet x = type_tag<Foo>()\nartifact {result: 1}",
    ] {
        let error = compile(program, &root).unwrap_err().to_string();
        assert_eq!(error, "type error: Foo is not a type", "{program}");
    }
}
