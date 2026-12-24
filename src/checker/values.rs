//! The types of values that exist while a program runs.

use crate::checked::Value;
use crate::types::MagType;
use std::collections::HashMap;

pub(crate) fn value_type(value: &Value) -> Option<MagType> {
    match value {
        Value::Unit => Some(MagType::Unit),
        Value::Bool(_) => Some(MagType::Bool),
        Value::Int(_) => Some(MagType::Int),
        Value::Float(_) => Some(MagType::Float),
        Value::Str(_) => Some(MagType::String),
        Value::List(v) if v.is_empty() => Some(MagType::EmptyList),
        Value::List(v) => Some(MagType::List(Box::new(v.first().and_then(value_type)?))),
        Value::Product(v) => Some(MagType::Product(
            v.iter().map(value_type).collect::<Option<Vec<_>>>()?,
        )),
        Value::Fields(_) => None,
        Value::Map(entries) => {
            let (key, value) = entries.first()?;
            Some(MagType::Map(
                Box::new(value_type(key)?),
                Box::new(value_type(value)?),
            ))
        }
        Value::Set(items) => Some(MagType::Set(Box::new(value_type(items.first()?)?))),
        Value::Fn(f) => Some(MagType::Function(
            f.param_types.clone(),
            Box::new(f.return_type.clone()),
        )),
        Value::Type(t) => Some(t.clone()),
        Value::TypeDecl(d) => Some(MagType::Named(d.name.clone(), vec![])),
        Value::TypeTag(ty) => Some(MagType::TypeTag(Box::new(ty.to_mag_type()))),
        Value::TypeDescriptor(_) => Some(MagType::TypeDescriptor),
        Value::TypeSchema(_) => Some(MagType::TypeSchema),
        Value::SemanticTypeId(_) => Some(MagType::SemanticTypeId),
        Value::PackedValue(_) => Some(MagType::PackedValue),
        Value::JsonValue(_) => Some(MagType::JsonValue),
        Value::HostInputs(_) => Some(MagType::HostInputs),
        Value::Artifact(_) => Some(MagType::Artifact),
        Value::Adt { owner, .. } => Some(owner.clone()),
        Value::Typed(_, ty) => Some(ty.clone()),
        Value::BuiltinFn(_) => None,
    }
}

pub(crate) fn canonical_value_type(value: &Value) -> Option<String> {
    if let Value::Typed(function, _) = value {
        if matches!(function.as_ref(), Value::Fn(_)) {
            return canonical_value_type(function);
        }
    }
    if let Value::Type(ty) = value {
        return Some(format!("Type<{ty}>"));
    }
    if let Value::Fn(function) = value {
        let substitutions = function
            .checked
            .type_params
            .iter()
            .enumerate()
            .map(|(index, name)| (name.clone(), MagType::Var(format!("${index}"))))
            .collect::<HashMap<_, _>>();
        let params = function
            .param_types
            .iter()
            .map(|ty| ty.substitute(&substitutions).to_string())
            .collect::<Vec<_>>()
            .join(",");
        let result = function.return_type.substitute(&substitutions);
        return Some(format!(
            "forall[{}].Fn({params})->{result}",
            function.checked.type_params.len()
        ));
    }
    value_type(value).map(|ty| ty.to_string())
}
