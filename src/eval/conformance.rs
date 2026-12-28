//! Whether a value has the type that an ascription or a function declares.

use super::values::raw;
use crate::checked::{FieldTypes, TypeDeclBody, Value};
use crate::checker;
use crate::env::Env;
use crate::error::MagError;
use crate::types::{ConcreteType, MagType};
use std::sync::Arc;

fn record_field_diff(env: &Env, value: &Value, ty: &MagType) -> Option<String> {
    let Value::Fields(actual, _) = raw(value) else {
        return None;
    };
    let expected = checker::named_field_types(env, ty)?;
    let missing = expected
        .keys()
        .filter(|key| !actual.contains_key(*key))
        .cloned()
        .collect::<Vec<_>>();
    let unexpected = actual
        .keys()
        .filter(|key| !expected.contains_key(*key))
        .cloned()
        .collect::<Vec<_>>();
    let invalid = expected
        .iter()
        .filter_map(|(key, ty)| {
            let value = actual.get(key)?;
            validate_value(env, value, ty).is_err().then(|| {
                format!(
                    "{key}: expected {ty}, got {}",
                    checker::value_type(value)
                        .map(|actual| actual.to_string())
                        .unwrap_or_else(|| value.type_name().to_owned())
                )
            })
        })
        .collect::<Vec<_>>();
    let details = [
        ("missing", missing),
        ("unexpected", unexpected),
        ("invalid", invalid),
    ]
    .into_iter()
    .filter(|(_, fields)| !fields.is_empty())
    .map(|(what, fields)| format!("{what} fields: {}", fields.join(", ")))
    .collect::<Vec<_>>();
    (!details.is_empty()).then(|| details.join("; "))
}

pub(super) fn checked_typed_value(env: &Env, value: Value, ty: MagType) -> Result<Value, MagError> {
    if let MagType::Product(components) = &ty {
        let values = match raw(&value) {
            Value::List(values) | Value::Product(values) => values,
            _ => {
                return Err(MagError::Type(format!(
                    "value does not conform to {ty}: expected an ordered tuple"
                )))
            }
        };
        if values.len() != components.len() {
            return Err(MagError::Type(format!(
                "value does not conform to {ty}: expected {} tuple positions, got {}",
                components.len(),
                values.len()
            )));
        }
        let positions = values
            .iter()
            .cloned()
            .zip(components)
            .map(|(position, component)| checked_typed_value(env, position, component.clone()))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Value::Product(Arc::new(positions)));
    }

    validate_value(env, &value, &ty)?;
    Ok(typed_value(value, ty))
}

/// A value together with a type that it is known to have.
pub(super) fn typed_value(value: Value, ty: MagType) -> Value {
    if let (MagType::Product(components), Value::List(values) | Value::Product(values)) =
        (&ty, raw(&value))
    {
        let positions = values.iter().cloned().zip(components.iter().cloned());
        let positions = positions.map(|(position, component)| typed_value(position, component));
        return Value::Product(Arc::new(positions.collect()));
    }
    Value::Typed(Arc::new(value), Arc::new(ty))
}

pub(super) fn validate_value(env: &Env, value: &Value, ty: &MagType) -> Result<(), MagError> {
    env.profile_counters(|counters| {
        counters.runtime_value_validation_visits += 1;
        let boundary = match ty {
            MagType::Named(name, _) => format!("nominal:{name}"),
            MagType::Function(_, _) => "function".to_owned(),
            other => format!("type:{other}"),
        };
        *counters
            .runtime_validation_visits_by_boundary
            .entry(boundary)
            .or_default() += 1;
    });
    if let Value::Typed(_, evidence) = value {
        if **evidence == *ty {
            return Ok(());
        }
        if let (Ok(expected), Ok(actual)) = (
            ConcreteType::resolve(env, ty),
            ConcreteType::resolve(env, evidence),
        ) {
            if expected.accepts(&actual) {
                return Ok(());
            }
        }
    }
    let original = value;
    let value = raw(value);
    let valid = match ty {
        MagType::Artifact => matches!(value, Value::Artifact(_)),
        MagType::JsonValue => matches!(value, Value::JsonValue(_)),
        MagType::TypeDescriptor => matches!(value, Value::TypeDescriptor(_)),
        MagType::TypeSchema => matches!(value, Value::TypeSchema(_)),
        MagType::SemanticTypeId => matches!(value, Value::SemanticTypeId(_)),
        MagType::PackedValue => matches!(value, Value::PackedValue(_, _)),
        MagType::HostInputs => matches!(value, Value::HostInputs(_)),
        MagType::Never => false,
        MagType::Unit => matches!(value, Value::Unit),
        MagType::Bool => matches!(value, Value::Bool(_)),
        MagType::Int => matches!(value, Value::Int(_)),
        MagType::Float => matches!(value, Value::Float(_)),
        MagType::String => matches!(value, Value::Str(_)),
        MagType::List(item) => match value {
            Value::List(xs) => xs.iter().all(|x| validate_value(env, x, item).is_ok()),
            _ => false,
        },
        MagType::EmptyList => {
            matches!(value, Value::List(items) if items.is_empty())
        }
        MagType::Map(key, item) => match value {
            Value::Map(map) => map.iter().all(|(k, v)| {
                validate_value(env, k, key).is_ok() && validate_value(env, v, item).is_ok()
            }),
            _ => false,
        },
        MagType::Set(item) => match value {
            Value::Set(items) => items.iter().all(|v| validate_value(env, v, item).is_ok()),
            _ => false,
        },
        MagType::Named(name, args) => env.type_decl(name).is_some_and(|decl| {
            let substitution = decl.substitution(args);
            match &decl.body {
                TypeDeclBody::Fields(FieldTypes { types: fields, .. }) => match value {
                    Value::Fields(map, _) => {
                        map.len() == fields.len()
                            && fields.iter().all(|(key, field)| {
                                map.get(key).is_some_and(|value| {
                                    validate_value(env, value, &field.substitute(&substitution))
                                        .is_ok()
                                })
                            })
                    }
                    _ => false,
                },
                TypeDeclBody::TransparentAlias(body) | TypeDeclBody::Alias(body) => {
                    validate_value(env, value, &body.substitute(&substitution)).is_ok()
                }
                TypeDeclBody::Adt(_) => matches!(
                    value,
                    Value::Adt { owner, .. } if **owner == *ty
                ),
                TypeDeclBody::Native => false,
            }
        }),
        MagType::TypeTag(expected) => matches!(
            value,
            Value::TypeTag(actual)
                if ConcreteType::resolve(env, expected)
                    .is_ok_and(|expected| **actual == expected)
        ),
        MagType::Product(types) => match value {
            Value::List(values) | Value::Product(values) => {
                values.len() == types.len()
                    && values
                        .iter()
                        .zip(types)
                        .all(|(position, ty)| validate_value(env, position, ty).is_ok())
            }
            _ => false,
        },
        MagType::Function(_, _) => matches!(value, Value::Fn(_)),
        MagType::Var(_) => true,
    };
    if valid {
        Ok(())
    } else if let Some(diff) = record_field_diff(env, original, ty) {
        Err(MagError::Type(format!(
            "value does not conform to {ty}: {diff}"
        )))
    } else {
        Err(MagError::Type(format!("value does not conform to {ty}")))
    }
}
