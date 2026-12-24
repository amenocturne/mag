//! Lists and tuples.

use super::ascription::compile_convertible;
use super::compatible::{common_shape, common_type, compatible_static, settle};
use super::names::CheckedScope;
use super::variables::is_inference_variable;
use super::{checked, compile_expr, infer, InferError};
use crate::authored::Expr;
use crate::checked::{CheckedExpr, CheckedExprKind};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::HashMap;

pub(super) fn infer_list(
    env: &Env,
    locals: &[CheckedScope],
    items: &[Expr],
) -> Result<MagType, InferError> {
    if items.is_empty() {
        return Ok(MagType::EmptyList);
    }
    let mut first = infer(env, locals, &items[0])?;
    for item in &items[1..] {
        let ty = infer(env, locals, item)?;
        first = common_shape(env, &ty, &first).map_err(MagError::Type)?;
    }
    Ok(MagType::List(Box::new(first)))
}

pub(super) fn compile_vector(
    env: &Env,
    scopes: &[CheckedScope],
    items: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if let Some(MagType::Product(types)) = expected {
        let types = (types.len() == items.len()).then_some(types);
        let checked_items = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                compile_convertible(env, scopes, item, types.map(|types| &types[index]))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let actual = checked_items
            .iter()
            .map(|item| item.ty.clone())
            .collect::<Vec<_>>();
        return Ok(checked(
            MagType::Product(actual),
            CheckedExprKind::Vector(checked_items),
        ));
    }
    let expected_item = match expected {
        // An open type argument says nothing of the elements, and the first of
        // them must not settle it: `[]`, then `[1]`.
        Some(MagType::List(item)) if !items.is_empty() && is_inference_variable(item) => None,
        Some(MagType::List(item)) => Some(item.as_ref()),
        _ => None,
    };
    let mut checked_items = Vec::with_capacity(items.len());
    let mut item_type = expected_item.cloned();
    let mut substitution = HashMap::new();
    for item in items {
        let item_expected = expected_item.map(|ty| ty.substitute(&substitution));
        let value = match (&item_expected, &item_type) {
            // Without a contextual list type, earlier elements are the only
            // expected type a later generic call or construction can use.
            (None, Some(established)) => compile_expr(env, scopes, item, Some(established))
                .or_else(|_| compile_expr(env, scopes, item, None))?,
            _ => compile_expr(env, scopes, item, item_expected.as_ref())?,
        };
        if let Some(ty) = &item_expected {
            // Element constraints must survive the contextual list type: callers
            // infer their generic arguments from the vector's resulting type.
            compatible_static(env, &value.ty, ty, &mut substitution).map_err(MagError::Type)?;
            item_type = expected_item.map(|ty| ty.substitute(&substitution));
        } else if let Some(current) = &item_type {
            let common = common_type(env, &value.ty, current).map_err(|_| {
                MagError::Type(format!(
                    "list elements must have one compatible type, got {current} and {}",
                    value.ty
                ))
            })?;
            item_type = Some(common);
        } else {
            item_type = Some(value.ty.clone());
        }
        checked_items.push(value);
    }
    if let Some(ty) = &item_type {
        for item in &mut checked_items {
            settle(env, item, ty);
        }
    }
    let ty = item_type
        .map(|item| MagType::List(Box::new(item)))
        .unwrap_or(MagType::EmptyList);
    Ok(checked(ty, CheckedExprKind::Vector(checked_items)))
}

pub(super) fn compile_tuple(
    env: &Env,
    scopes: &[CheckedScope],
    items: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let expected_items = match expected {
        Some(MagType::Product(types)) if types.len() == items.len() => Some(types),
        _ => None,
    };
    let checked_items = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            compile_expr(env, scopes, item, expected_items.map(|types| &types[index]))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let target = MagType::Product(checked_items.iter().map(|item| item.ty.clone()).collect());
    Ok(checked(
        target.clone(),
        CheckedExprKind::Ascribe {
            target: target.clone(),
            value: Box::new(checked(target, CheckedExprKind::Vector(checked_items))),
        },
    ))
}
