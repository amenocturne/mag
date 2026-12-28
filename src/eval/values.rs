//! Equality of values, and how they read as text and as a condition.

use crate::checked::Value;
use crate::env::Env;
use std::sync::Arc;

pub(super) fn truthy(v: &Value) -> bool {
    !matches!(raw(v), Value::Unit | Value::Bool(false))
}

pub(super) fn value_string(v: &Value) -> String {
    match raw(v) {
        Value::Unit => "()".into(),
        Value::Str(s) => s.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(n) => n.to_string(),
        Value::Bool(n) => n.to_string(),
        Value::TypeTag(t) => t.to_mag_type().to_string(),
        _ => format!("<{:?}>", v.type_name()),
    }
}

/// Equality of the language: constructors and contents. The checker has already
/// made sure that both sides have one type. The types that the values carry say
/// nothing more, and can say less: `none()` in a binding does not know its `T`.
pub(crate) fn equal(env: &Env, a: &Value, b: &Value) -> bool {
    env.profile_counters(|counters| {
        counters.value_equality_visits += 1;
    });
    compare(env, a, b, equal)
}

// An update can keep its parent when the field still contains the same
// records. Look through containers, but stop at each record encountered.
pub(super) fn unchanged(env: &Env, a: &Value, b: &Value) -> bool {
    match (raw(a), raw(b)) {
        (Value::Fields(left), Value::Fields(right)) => Arc::ptr_eq(left, right),
        // The same opaque handle can be put back without comparing functions
        // or unpacking their contents.
        (Value::Fn(left), Value::Fn(right)) => Arc::ptr_eq(left, right),
        (Value::PackedValue(left), Value::PackedValue(right)) => Arc::ptr_eq(left, right),
        (Value::BuiltinFn(left), Value::BuiltinFn(right)) => left == right,
        (Value::TypeTag(left), Value::TypeTag(right)) => left == right,
        (Value::TypeSchema(left), Value::TypeSchema(right)) => left == right,
        (Value::Artifact(left), Value::Artifact(right))
        | (Value::HostInputs(left), Value::HostInputs(right)) => left == right,
        (Value::List(left), Value::List(right))
        | (Value::Product(left), Value::Product(right))
        | (Value::Set(left), Value::Set(right))
            if Arc::ptr_eq(left, right) =>
        {
            true
        }
        (Value::Map(left), Value::Map(right)) if Arc::ptr_eq(left, right) => true,
        _ => compare(env, a, b, unchanged),
    }
}

fn compare(env: &Env, a: &Value, b: &Value, equal: fn(&Env, &Value, &Value) -> bool) -> bool {
    match (raw(a), raw(b)) {
        (Value::Unit, Value::Unit) => true,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => a == b,
        // Equality is bit-exact, including the sign of zero and NaN payloads.
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (Value::Bool(a), Value::Bool(b)) => a == b,
        // `[1, 2]` given as a tuple is still a list here.
        (Value::List(a) | Value::Product(a), Value::List(b) | Value::Product(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(left, right)| equal(env, left, right))
        }
        (Value::Map(a), Value::Map(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.iter().any(|(other_key, other_value)| {
                        equal(env, key, other_key) && equal(env, value, other_value)
                    })
                })
        }
        (Value::Set(a), Value::Set(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|item| b.iter().any(|other| equal(env, item, other)))
        }
        (Value::Fields(a), Value::Fields(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| equal(env, value, other)))
        }
        (
            Value::Adt {
                constructor: left_constructor,
                payload: left_payload,
                ..
            },
            Value::Adt {
                constructor: right_constructor,
                payload: right_payload,
                ..
            },
        ) => left_constructor == right_constructor && equal(env, left_payload, right_payload),
        (Value::JsonValue(a), Value::JsonValue(b)) => json_equal(a, b),
        (Value::TypeDescriptor(a), Value::TypeDescriptor(b)) => Arc::ptr_eq(a, b) || a == b,
        (Value::SemanticTypeId(a), Value::SemanticTypeId(b)) => a == b,
        _ => false,
    }
}

pub(crate) fn json_equal(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value as Json;
    match (a, b) {
        (Json::Number(a), Json::Number(b)) if a.is_f64() && b.is_f64() => a
            .as_f64()
            .zip(b.as_f64())
            .is_some_and(|(a, b)| a.to_bits() == b.to_bits()),
        (Json::Array(a), Json::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| json_equal(a, b))
        }
        (Json::Object(a), Json::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, a)| b.get(k).is_some_and(|b| json_equal(a, b)))
        }
        _ => a == b,
    }
}

pub(super) fn raw(value: &Value) -> &Value {
    match value {
        Value::Typed(inner, _) => raw(inner),
        other => other,
    }
}
