//! `(value: Type)`, `let name: Type = value`, and newtypes.

use super::call::compile_call;
use super::compatible::{compatible_static, settle};
use super::constructors::{braced_construction, compile_construct};
use super::function::{needs_context, resulting_lambda};
use super::lists::compile_vector;
use super::names::{all_candidates, visible_type_variables, CheckedScope};
use super::records::compile_record;
use super::resolve::resolve_type_in;
use super::{checked, compile_expr};
use crate::authored::{Expr, Type};
use crate::checked::{CheckedExpr, CheckedExprKind, TypeDeclBody};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::HashMap;

pub(super) fn compile_ascribe(
    env: &Env,
    scopes: &[CheckedScope],
    authored_target: &Type,
    source: &Expr,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if let Some((owner, constructor, fields)) = braced_construction(
        env,
        &visible_type_variables(scopes),
        authored_target,
        source,
    ) {
        return compile_construct(env, scopes, owner, constructor, fields, expected);
    }
    let target = resolve_type_in(env, scopes, authored_target)?;
    let underlying = newtype_underlying(env, &target);
    let mut value = match source {
        Expr::Fields(fields) => compile_record(env, scopes, fields, &target)?,
        Expr::Vector(values) if matches!(target, MagType::Product(_)) => {
            compile_vector(env, scopes, values, Some(&target))?
        }
        Expr::Name(name) if all_candidates(env, scopes, name).len() != 1 => {
            compile_expr(env, scopes, source, Some(&target))?
        }
        // The ascription may convert to or from a newtype, while a call can still
        // need its context: an overload or a type argument that only the result
        // determines.
        Expr::Call {
            callee,
            type_args,
            args,
        } => {
            let call =
                |expected| compile_call(env, scopes, callee, type_args.as_deref(), args, expected);
            let converts = |value: &CheckedExpr| {
                compatible_static(env, &value.ty, &target, &mut HashMap::new()).is_ok()
                    || is_newtype_boundary(env, &value.ty, &target)
            };
            if underlying.is_some() {
                call(underlying.as_ref())
                    .or_else(|error| call(None).ok().filter(converts).ok_or(error))?
            } else if contains_newtype(env, &target) {
                match call(None) {
                    Err(error) if needs_context(&error) => call(Some(&target))?,
                    value => value?,
                }
            } else {
                call(Some(&target))?
            }
        }
        _ if resulting_lambda(source).is_some() => compile_expr(
            env,
            scopes,
            source,
            Some(underlying.as_ref().unwrap_or(&target)),
        )?,
        _ => compile_convertible(env, scopes, source, Some(&target))?,
    };
    if (contains_newtype(env, &value.ty) || contains_newtype(env, &target))
        && compatible_static(env, &value.ty, &target, &mut HashMap::new()).is_err()
        && !is_newtype_boundary(env, &value.ty, &target)
    {
        return Err(MagError::Type(format!(
            "invalid ascription from {} to {target}",
            value.ty
        )));
    }
    settle(env, &mut value, &target);
    Ok(checked(
        target.clone(),
        CheckedExprKind::Ascribe {
            target,
            value: Box::new(value),
        },
    ))
}

/// Checks a value that an ascription may still convert to `target`, or refine
/// when it runs. The target is a context only for what has no type without one.
pub(super) fn compile_convertible(
    env: &Env,
    scopes: &[CheckedScope],
    source: &Expr,
    target: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    match compile_expr(env, scopes, source, None) {
        Err(error) if target.is_some() && needs_context(&error) => {
            compile_expr(env, scopes, source, target)
        }
        value => value,
    }
}

pub(super) fn compile_annotate(
    env: &Env,
    scopes: &[CheckedScope],
    authored_target: &Type,
    source: &Expr,
) -> Result<CheckedExpr, MagError> {
    let target = resolve_type_in(env, scopes, authored_target)?;
    let value = match source {
        Expr::Fields(fields) => compile_record(env, scopes, fields, &target)?,
        Expr::Vector(values) if matches!(target, MagType::Product(_)) => {
            compile_vector(env, scopes, values, Some(&target))?
        }
        source => compile_expr(env, scopes, source, Some(&target))?,
    };
    compatible_static(env, &value.ty, &target, &mut HashMap::new()).map_err(MagError::Type)?;
    Ok(checked(
        target.clone(),
        CheckedExprKind::Ascribe {
            target,
            value: Box::new(value),
        },
    ))
}

fn newtype_underlying(env: &Env, ty: &MagType) -> Option<MagType> {
    let MagType::Named(name, arguments) = ty else {
        return None;
    };
    let declaration = env.type_decl(name)?;
    let TypeDeclBody::Alias(body) = &declaration.body else {
        return None;
    };
    let substitutions = declaration.substitution(arguments);
    Some(body.substitute(&substitutions))
}

fn is_newtype_boundary(env: &Env, source: &MagType, target: &MagType) -> bool {
    newtype_underlying(env, source).is_some_and(|underlying| {
        compatible_static(env, &underlying, target, &mut HashMap::new()).is_ok()
    }) || newtype_underlying(env, target).is_some_and(|underlying| {
        compatible_static(env, source, &underlying, &mut HashMap::new()).is_ok()
    })
}

fn contains_newtype(env: &Env, ty: &MagType) -> bool {
    ty.any(&|ty| newtype_underlying(env, ty).is_some())
}
