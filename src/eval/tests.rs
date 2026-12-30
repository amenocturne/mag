use super::builtins::{builtin, collection};
use super::call::apply;
use super::{equal, eval_checked_block, eval_program, fuel, raw};
use crate::authored::{BlockItem, Expr, Function, Parameter, Type};
use crate::checked::Value;
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::sync::Arc;

/// The value of a function literal, with what `env` holds captured.
fn function(env: &mut Env, function: Function) -> Result<Value, MagError> {
    let _fuel = fuel::ensure(crate::CompilerLimits::default());
    let block = [BlockItem::Expr(Expr::Function(function))];
    let checked = crate::checker::compile_block(env, &block)?;
    eval_checked_block(env, &checked)
}

/// `fn() -> Int` that returns the binding `name`.
fn constant_function(
    env: &Env,
    name: &str,
    closure: Vec<(String, Value)>,
) -> Result<Value, MagError> {
    let mut captured = env.child_for_call(&[]);
    for (name, value) in closure {
        captured.define(&name, value);
    }
    captured.define("Int", Value::Type(MagType::Int));
    let literal = Function {
        type_params: vec![],
        params: vec![],
        result: Type::Name("Int".into()),
        body: vec![BlockItem::Expr(Expr::Name(name.into()))],
    };
    function(&mut captured, literal)
}

fn typed_int(value: Value) -> i64 {
    match value {
        Value::Typed(value, _) => match value.as_ref() {
            Value::Int(value) => *value,
            other => panic!("expected typed Int, got {other:?}"),
        },
        other => panic!("expected typed Int, got {other:?}"),
    }
}

#[test]
fn float_equality_preserves_every_bit() {
    let env = Env::new();
    let nan = f64::from_bits(0x7ff8_0000_0000_0001);
    let other_nan = f64::from_bits(0x7ff8_0000_0000_0002);
    assert!(equal(&env, &Value::Float(nan), &Value::Float(nan)));
    assert!(!equal(&env, &Value::Float(nan), &Value::Float(other_nan)));
    assert!(!equal(&env, &Value::Float(0.0), &Value::Float(-0.0)));
}

#[test]
fn group_by_defensively_rejects_a_runtime_non_string_key() {
    let env = Env::new();
    let values = Value::List(Arc::new(vec![Value::List(Arc::new(vec![Value::Int(1)]))]));
    let error = builtin(&env, "group_by", &[Value::BuiltinFn("count"), values]).unwrap_err();

    assert_eq!(
        error.to_string(),
        "eval: group_by callback must return String"
    );
}

#[test]
fn default_evaluation_budget_counts_no_steps() {
    let limit = crate::CompilerLimits::default().evaluation_steps;
    assert_eq!(limit, crate::CompilerLimits::UNLIMITED_STEPS);
    let _fuel = fuel::install(limit);
    for _ in 0..1_000 {
        fuel::step().unwrap();
    }
    assert_eq!(
        fuel::remaining(),
        Some(crate::CompilerLimits::UNLIMITED_STEPS)
    );
}

#[test]
fn an_explicit_evaluation_budget_still_stops_evaluation() {
    let _fuel = fuel::install(3);
    for _ in 0..3 {
        fuel::step().unwrap();
    }
    assert!(matches!(fuel::step(), Err(MagError::Budget(_))));
}

#[test]
fn lexical_closure_overrides_colliding_caller_binding() {
    let mut caller = Env::new();
    caller.define("value", Value::Int(99));
    let function =
        constant_function(&caller, "value", vec![("value".into(), Value::Int(1))]).unwrap();
    let _fuel = fuel::install(100);

    assert_eq!(typed_int(apply(&caller, &function, &[]).unwrap()), 1);
}

#[test]
fn caller_only_late_binding_is_invisible() {
    let mut caller = Env::new();
    caller.define("late", Value::Int(42));
    let result = constant_function(&caller, "late", vec![]);

    assert!(matches!(result, Err(MagError::Unresolved(name)) if name == "late"));
}

#[test]
fn checked_same_type_closure_duplicates_are_ambiguous() {
    let caller = Env::new();
    let result = constant_function(
        &caller,
        "value",
        vec![
            ("value".into(), Value::Int(1)),
            ("value".into(), Value::Int(2)),
        ],
    );

    assert!(result
        .unwrap_err()
        .to_string()
        .contains("ambiguous overload value"));
}

#[test]
fn value_parameters_override_same_named_generic_bindings() {
    let mut env = Env::new();
    let literal = Function {
        type_params: vec!["T".into()],
        params: vec![Parameter {
            pattern: crate::authored::BindingPattern::Name("T".into()),
            ty: Type::Name("T".into()),
        }],
        result: Type::Name("T".into()),
        body: vec![BlockItem::Expr(Expr::Name("T".into()))],
    };
    let function = function(&mut env, literal).unwrap();
    let _fuel = fuel::install(100);

    assert_eq!(
        typed_int(apply(&Env::new(), &function, &[Value::Int(7)]).unwrap()),
        7
    );
}

#[test]
fn memoized_result_is_independent_of_caller_only_bindings() {
    let mut first_caller = Env::new();
    let function = constant_function(
        &first_caller,
        "value",
        vec![("value".into(), Value::Int(1))],
    )
    .unwrap();
    first_caller.define("value", Value::Int(99));
    let mut second_caller = first_caller.child_for_call(&[]);
    second_caller.define("value", Value::Int(100));
    let _fuel = fuel::install(100);

    assert_eq!(typed_int(apply(&first_caller, &function, &[]).unwrap()), 1);
    assert_eq!(typed_int(apply(&second_caller, &function, &[]).unwrap()), 1);
}

#[test]
fn repeated_call_reuses_the_cached_shared_result_without_spending_fuel() {
    let source = r#"
            let values = [1, 2, 3]
            let copy: fn(List<Int>) -> List<Int> = |items| =>
              map(((|item| => item): fn(Int) -> Int), items)
            let copied = copy(values)
            artifact(())
        "#;
    let source = crate::diagnostic::SourceSnapshot::named("test.mag", source);
    let module =
        crate::syntax::parse_source(&source, None, crate::syntax::SourceRole::Entry).unwrap();
    let mut env = Env::new();
    let _fuel = fuel::install(1_000);
    eval_program(&mut env, &module).unwrap();
    let argument = env.lookup("values").unwrap().clone();
    let function = env.lookup("copy").unwrap().clone();

    let first = apply(&env, &function, std::slice::from_ref(&argument)).unwrap();
    let after_first = fuel::remaining().unwrap();
    let second = apply(&env, &function, &[argument]).unwrap();

    assert_eq!(fuel::remaining(), Some(after_first));
    match (first, second) {
        (Value::Typed(left, _), Value::Typed(right, _)) => {
            assert!(Arc::ptr_eq(&left, &right));
        }
        values => panic!("expected typed results, got {values:?}"),
    }
}

#[test]
fn a_fold_holds_one_accumulator_and_a_map_every_result() {
    let source = r#"
            let double: fn(List<Int>) -> List<Int> = |half| => concat(half, half)
            let items = double(double(double([0, 0, 0, 0, 0, 0, 0, 0])))
            let append: fn(List<Int>, Int) -> List<Int> = |gathered, item| => {
              let one = [item]
              let longer = concat(gathered, one)
              longer
            }
            let wrap: fn(Int) -> List<Int> = |item| => {
              let one = [item]
              one
            }
            artifact(())
        "#;
    let source = crate::diagnostic::SourceSnapshot::named("test.mag", source);
    let module =
        crate::syntax::parse_source(&source, None, crate::syntax::SourceRole::Entry).unwrap();
    // Memoization keeps results of its own.
    let mut env = Env::for_program(
        std::path::Path::new("."),
        vec![],
        None,
        crate::CompilerLimits {
            memoized_calls: 0,
            ..crate::CompilerLimits::default()
        },
    );
    let _fuel = fuel::install(crate::CompilerLimits::default());
    eval_program(&mut env, &module).unwrap();
    let items = env.lookup("items").unwrap();
    let held_after = |name: &str, args: &[Value]| {
        let before = env.held_results();
        let result = builtin(&env, name, args).unwrap();
        assert_eq!(collection(name, &result).unwrap().len(), 64, "{name}");
        env.held_results() - before
    };

    let start = Value::List(Arc::new(vec![]));
    let append = env.lookup("append").unwrap();
    assert_eq!(held_after("fold", &[append, start, items.clone()]), 1);
    let wrap = env.lookup("wrap").unwrap();
    assert_eq!(held_after("map", &[wrap, items]), 64);
}

#[test]
fn every_builtin_of_the_checker_can_be_called() {
    let env = Env::new();
    let _fuel = fuel::install(100);
    for name in crate::checker::builtin_names() {
        for ty in crate::checker::builtin_types(name) {
            let MagType::Function(params, _) = ty else {
                panic!("{name}: {ty}")
            };
            let args = vec![Value::Unit; params.len()];
            if let Err(error) = builtin(&env, name, &args) {
                assert!(!error.to_string().contains("no builtin"), "{error}");
            }
        }
    }
}

#[test]
fn replay_shares_the_leaf_fields_and_type_but_repeats_the_construction() {
    let source = crate::diagnostic::SourceSnapshot::named(
        "test.mag",
        r#"
        type Leaf { n: Int }
        let leaf: fn(Int) -> Leaf = |n| => Leaf { n: n }
        artifact(())
    "#,
    );
    let module =
        crate::syntax::parse_source(&source, None, crate::syntax::SourceRole::Entry).unwrap();
    let mut env = Env::new();
    let _fuel = fuel::install(1_000);
    eval_program(&mut env, &module).unwrap();
    let function = env.lookup("leaf").unwrap().clone();
    let make = || apply(&env, &function, &[Value::Int(3)]);
    let first = make().unwrap();
    let _one_step = fuel::install(1);
    let second = make().unwrap();
    assert_eq!(fuel::remaining(), Some(0));
    assert!(matches!(make(), Err(MagError::Budget(_))));
    let (Value::Typed(_, t), Value::Typed(_, u)) = (&first, &second) else {
        panic!("missing leaf type");
    };
    assert!(Arc::ptr_eq(t, u));
    let (Value::Fields(a, left), Value::Fields(b, right)) = (raw(&first), raw(&second)) else {
        panic!("missing leaf fields");
    };
    assert!(Arc::ptr_eq(a, b));
    assert_ne!(left, right);
}
