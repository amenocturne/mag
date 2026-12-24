//! Calls of functions.

use super::builtins::builtin;
use super::conformance::{checked_typed_value, validate_value};
use super::eval_checked_block;
use super::fuel;
use super::values::raw;
use crate::checked::{FnValue, Value};
use crate::checker;
use crate::env::{Env, MemoCall};
use crate::error::MagError;
use crate::types::MagType;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Calls a function that a builtin was given.
pub(super) fn apply(caller: &Env, f: &Value, args: &[Value]) -> Result<Value, MagError> {
    let held = caller.held_results();
    let result = apply_with_signature(caller, f, args, None, &BTreeMap::new());
    // A builtin may gather the results of many callbacks.
    caller.hold_result(held, result.as_ref().ok());
    result
}

pub(super) fn apply_with_signature(
    caller: &Env,
    f: &Value,
    args: &[Value],
    resolved_signature: Option<&MagType>,
    type_bindings: &BTreeMap<String, MagType>,
) -> Result<Value, MagError> {
    caller.profile_counters(|counters| {
        counters.function_calls += 1;
        if matches!(f, Value::BuiltinFn(_)) {
            counters.builtin_calls += 1;
        } else if let Value::Fn(function) = f {
            counters.user_function_calls += 1;
            let name = function.profile_name();
            *counters
                .user_function_calls_by_name
                .entry(name)
                .or_default() += 1;
        }
    });
    match raw(f) {
        Value::Fn(function) => {
            call_function(caller, function, args, resolved_signature, type_bindings)
        }
        Value::BuiltinFn(name) => builtin(caller, name, args),
        _ => Err(MagError::Eval(format!("cannot call {}", f.type_name()))),
    }
}

fn call_function(
    caller: &Env,
    function: &Arc<FnValue>,
    args: &[Value],
    resolved_signature: Option<&MagType>,
    type_bindings: &BTreeMap<String, MagType>,
) -> Result<Value, MagError> {
    let _call_depth = fuel::enter_call()?;
    let checked = &function.checked;
    if args.len() != checked.params.len() {
        return Err(MagError::Arity {
            expected: checked.params.len(),
            got: args.len(),
        });
    }
    let named = |what: &str, error: MagError| match &checked.name {
        Some(name) => MagError::Type(format!("{what} {name}: {error}")),
        None => error,
    };
    let (expected_return, type_bindings) = match resolved_signature {
        Some(signature) => checker::check_resolved_call(caller, function, signature, type_bindings),
        None => checker::check_call(caller, function, args),
    }
    .map_err(|error| named("calling", error))?;
    let memo = MemoCall::new(function, resolved_signature, &type_bindings, args);
    if let Some(result) = memo.as_ref().and_then(|call| caller.memoized_call(call)) {
        return Ok(result);
    }
    caller.profile_counters(|counters| {
        *counters
            .user_function_executions_by_name
            .entry(function.profile_name())
            .or_default() += 1;
    });
    let mut env = caller.child_for_call(&function.closure);
    for (name, ty) in type_bindings {
        env.define(&name, Value::Type(ty));
    }
    for (parameter, value) in checked.params.iter().zip(args) {
        env.define_ready(parameter.id, &parameter.name, value.clone());
    }
    let evaluated = eval_checked_block(&mut env, &checked.body).and_then(|value| {
        validate_value(caller, &value, &expected_return)
            .map_err(|error| named("returning from", error))?;
        checked_typed_value(caller, value, expected_return)
    });
    drop(env);
    if let (Ok(result), Some(call)) = (&evaluated, memo) {
        caller.memoize_call(call, result);
    }
    if caller.frame_collection_due() {
        let mut roots = vec![Value::Fn(function.clone())];
        roots.extend_from_slice(args);
        roots.extend(evaluated.as_ref().ok().cloned());
        caller.collect_frames(&roots);
    }
    evaluated
}
