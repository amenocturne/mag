//! What a type written in a program stands for.

use super::names::{visible_type_variables, CheckedScope};
use crate::authored::Type;
use crate::checked::{TypeDeclBody, Value};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{BTreeMap, HashSet};

pub(super) fn resolve_type_in(
    env: &Env,
    scopes: &[CheckedScope],
    expression: &Type,
) -> Result<MagType, MagError> {
    resolve_type(env, expression, &visible_type_variables(scopes))
}

pub(crate) fn resolve_field_types(
    env: &Env,
    authored: &[(String, Type)],
    vars: &HashSet<String>,
) -> Result<BTreeMap<String, MagType>, MagError> {
    let mut resolved = BTreeMap::new();
    for (name, ty) in authored {
        if resolved
            .insert(name.clone(), resolve_type(env, ty, vars)?)
            .is_some()
        {
            return Err(MagError::Type(format!("duplicate named field {name}")));
        }
    }
    Ok(resolved)
}

pub(crate) fn resolve_type(
    env: &Env,
    authored: &Type,
    vars: &HashSet<String>,
) -> Result<MagType, MagError> {
    match authored {
        Type::Name(name) if vars.contains(name.as_str()) => Ok(MagType::Var(name.to_string())),
        Type::Name(name) => {
            let candidates = env.lookup_candidates(name);
            let types = candidates
                .iter()
                .filter_map(|value| match value {
                    Value::Type(ty) => Some(ty.clone()),
                    Value::TypeDecl(decl) => Some(MagType::Named(decl.name.clone(), vec![])),
                    _ => None,
                })
                .collect::<Vec<_>>();
            match types.as_slice() {
                [ty] => expand_transparent_alias(env, ty),
                [] if candidates.is_empty() => Err(MagError::Unresolved(name.to_string())),
                [] => Err(MagError::Type(format!("{name} is not a type"))),
                _ => Err(MagError::Type(format!("ambiguous type name {name}"))),
            }
        }
        Type::Product(types) => types
            .iter()
            .map(|ty| resolve_type(env, ty, vars))
            .collect::<Result<Vec<_>, _>>()
            .map(MagType::Product),
        Type::Tag(ty) => Ok(MagType::TypeTag(Box::new(resolve_type(env, ty, vars)?))),
        Type::Function { params, result } => Ok(MagType::Function(
            params
                .iter()
                .map(|ty| resolve_type(env, ty, vars))
                .collect::<Result<Vec<_>, _>>()?,
            Box::new(resolve_type(env, result, vars)?),
        )),
        Type::Apply {
            constructor,
            arguments,
        } => {
            let candidates = env.lookup_candidates(constructor);
            let declaration = candidates.iter().find_map(|value| match value {
                Value::TypeDecl(declaration) => Some(declaration),
                _ => None,
            });
            let declaration = declaration.ok_or_else(|| {
                if candidates.is_empty() {
                    return MagError::Unresolved(constructor.to_string());
                }
                MagError::Type(format!("{constructor} is not a declared type"))
            })?;
            if declaration.params.len() != arguments.len() {
                return Err(MagError::Type(format!(
                    "{} expects {} type arguments, got {}",
                    declaration.name,
                    declaration.params.len(),
                    arguments.len()
                )));
            }
            let arguments = arguments
                .iter()
                .map(|ty| resolve_type(env, ty, vars))
                .collect::<Result<Vec<_>, _>>()?;
            match (&declaration.body, arguments.as_slice()) {
                (TypeDeclBody::Native, [item]) if declaration.name == "core.List" => {
                    Ok(MagType::List(Box::new(item.clone())))
                }
                (TypeDeclBody::Native, [key, value]) if declaration.name == "core.Map" => {
                    Ok(MagType::Map(Box::new(key.clone()), Box::new(value.clone())))
                }
                (TypeDeclBody::Native, [item]) if declaration.name == "core.Set" => {
                    Ok(MagType::Set(Box::new(item.clone())))
                }
                (TypeDeclBody::Native, _) => Err(MagError::Type(format!(
                    "unsupported native type application {}",
                    declaration.name
                ))),
                (TypeDeclBody::TransparentAlias(body), _) => {
                    let substitutions = declaration.substitution(&arguments);
                    expand_transparent_alias(env, &body.substitute(&substitutions))
                }
                _ => Ok(MagType::Named(declaration.name.clone(), arguments)),
            }
        }
    }
}

/// The type a declaration's name stands for, with its parameters replaced by
/// positional variables so that two declarations of one generic type compare
/// equal. A transparent alias stands for its target; a `newtype` and every
/// other nominal declaration stand for themselves.
pub(crate) fn declared_type_identity(
    env: &Env,
    declaration: &crate::checked::TypeDecl,
) -> Result<MagType, MagError> {
    let arguments = (0..declaration.params.len())
        .map(|index| MagType::Var(format!("${index}")))
        .collect();
    expand_transparent_alias(env, &MagType::Named(declaration.name.clone(), arguments))
}

pub(super) fn expand_transparent_alias(env: &Env, ty: &MagType) -> Result<MagType, MagError> {
    let MagType::Named(name, arguments) = ty else {
        return Ok(ty.clone());
    };
    let Some(declaration) = env.type_decl(name) else {
        return Ok(ty.clone());
    };
    let TypeDeclBody::TransparentAlias(body) = &declaration.body else {
        return Ok(ty.clone());
    };
    let substitutions = declaration.substitution(arguments);
    expand_transparent_alias(env, &body.substitute(&substitutions))
}
