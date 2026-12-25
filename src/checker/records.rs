//! Records and their fields.

use super::constructors::adt_constructors;
use super::messages::{located_error, written_type};
use super::names::CheckedScope;
use super::variables::is_inference_variable;
use super::{checked, compile_expr};
use crate::authored::{Expr, Place};
use crate::checked::{CheckedExpr, CheckedExprKind, FieldTypes, TypeDeclBody};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{BTreeMap, HashSet};

pub(super) fn record_without_a_type() -> MagError {
    MagError::Type("standalone record values are unsupported; use a named type or Map".into())
}

/// The fields of `Type {field: value}` for a record type.
pub(super) fn compile_record(
    env: &Env,
    scopes: &[CheckedScope],
    fields: &[(String, Expr)],
    target: &MagType,
) -> Result<CheckedExpr, MagError> {
    let field_types = named_field_types(env, target)
        .ok_or_else(|| MagError::Type(format!("named field literal cannot construct {target}")))?;
    let mut names = HashSet::new();
    let mut checked_fields = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        if !names.insert(name) {
            return Err(MagError::Type(format!("duplicate named field {name}")));
        }
        let value = compile_expr(env, scopes, value, field_types.get(name))?;
        checked_fields.push((name.clone(), value));
    }
    Ok(checked(
        target.clone(),
        CheckedExprKind::Fields(checked_fields),
    ))
}

const FIELD_CODE: &str = "MAG3002";

pub(crate) fn named_field_types(env: &Env, ty: &MagType) -> Option<BTreeMap<String, MagType>> {
    fn resolve(
        env: &Env,
        ty: &MagType,
        visiting: &mut HashSet<MagType>,
    ) -> Option<BTreeMap<String, MagType>> {
        if !visiting.insert(ty.clone()) {
            return None;
        }
        let MagType::Named(name, args) = ty else {
            return None;
        };
        let decl = env.type_decl(name)?;
        let substitutions = decl.substitution(args);
        match &decl.body {
            TypeDeclBody::Fields(FieldTypes { types: fields, .. }) => Some(
                fields
                    .iter()
                    .map(|(name, ty)| (name.clone(), ty.substitute(&substitutions)))
                    .collect(),
            ),
            TypeDeclBody::TransparentAlias(body) | TypeDeclBody::Alias(body) => {
                resolve(env, &body.substitute(&substitutions), visiting)
            }
            TypeDeclBody::Adt(_) | TypeDeclBody::Native => None,
        }
    }
    resolve(env, ty, &mut HashSet::new())
}

/// The type of `value.field` for a value of type `ty`.
pub(super) fn record_field(
    env: &Env,
    ty: &MagType,
    field: &str,
    place: Option<&Place>,
) -> Result<MagType, MagError> {
    let written = written_type(ty);
    let message = match (named_field_types(env, ty), ty) {
        (Some(mut fields), _) => match fields.remove(field) {
            Some(ty) => return Ok(ty),
            None => format!(
                "{written} has no field {field}; its fields are {}",
                fields.into_keys().collect::<Vec<_>>().join(", ")
            ),
        },
        (None, MagType::JsonValue) => format!(
            "a JSON value has no fields to check, only keys that may be missing; write get(value, \"{field}\")"
        ),
        (None, MagType::Map(_, _)) => {
            format!("{written} is a map, not a record; look a key up with core.map.get")
        }
        (None, MagType::Var(_)) if is_inference_variable(ty) => format!(
            "the type of the value before .{field} is not known here; write it as (value: Type).{field}"
        ),
        (None, MagType::Var(_)) => format!(
            "{written} is a type parameter and can be any type, so its values have no field {field}"
        ),
        (None, _) if adt_constructors(env, ty).is_ok() => {
            format!("{written} is a choice between alternatives; match it before reading the field {field}")
        }
        (None, _) => format!("{written} is not a record and has no field {field}"),
    };
    Err(place.map_or_else(
        || MagError::Type(message.clone()),
        |place| located_error(FIELD_CODE, place, place.span, message.clone()),
    ))
}

pub(super) fn compile_field(
    env: &Env,
    value: CheckedExpr,
    field: &str,
    place: Option<&Place>,
) -> Result<CheckedExpr, MagError> {
    Ok(checked(
        record_field(env, &value.ty, field, place)?,
        CheckedExprKind::Field {
            value: Box::new(value),
            field: field.to_owned(),
        },
    ))
}

pub(super) fn field_type(env: &Env, ty: &MagType, key: Option<&str>) -> Option<MagType> {
    match ty {
        MagType::JsonValue => Some(MagType::JsonValue),
        _ => key.and_then(|key| named_field_types(env, ty)?.get(key).cloned()),
    }
}
