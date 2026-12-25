//! Whether a value of one type can be used as another, and what that says about type
//! variables.

use super::resolve_checked_types;
use super::variables::{
    has_inference_variables, has_open_variables, has_type_variables, inference_variables,
    substitute_fully,
};
use crate::checked::CheckedExpr;
use crate::env::Env;
use crate::error::MagError;
use crate::types::{ConcreteType, MagType};
use std::collections::{HashMap, HashSet};

/// The order in which arguments are compared with their parameters: a parameter
/// without type variables has nothing to learn from the others, and what an
/// argument says about a variable must not hide that another one does not fit.
pub(super) fn concrete_first(params: &[MagType]) -> Vec<usize> {
    let mut order = (0..params.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| has_type_variables(&params[*index]));
    order
}

/// Compatibility for the shape pass, where a construction or generic call
/// without an expected type may still carry open inference variables.
fn compatible_shapes(env: &Env, actual: &MagType, expected: &MagType) -> Result<(), String> {
    compatible(env, actual, expected, &mut HashMap::new()).or_else(|error| {
        compatible_with_bindable(env, actual, expected, &mut HashMap::new(), &HashSet::new())
            .map_err(|_| error)
    })
}

/// The type of a value that is one of `left` and `right`: branches of an `if` or
/// `match`, or list elements. Either may be the one that says less, such as an
/// empty list. Fails with the reason `left` is not a `right`.
pub(super) fn common_shape(env: &Env, left: &MagType, right: &MagType) -> Result<MagType, String> {
    compatible_shapes(env, left, right)
        .map(|()| more_determined(left.clone(), right.clone()))
        .or_else(|error| {
            compatible_shapes(env, right, left)
                .map(|()| more_determined(right.clone(), left.clone()))
                .map_err(|_| error)
        })
}

/// [`common_shape`] for checked values, whose inference variables the other
/// type can determine.
pub(super) fn common_type(env: &Env, left: &MagType, right: &MagType) -> Result<MagType, String> {
    let covered = |actual: &MagType, expected: &MagType| {
        let mut substitution = HashMap::new();
        compatible_static(env, actual, expected, &mut substitution)
            .map(|()| substitute_fully(expected, &substitution))
    };
    covered(left, right).or_else(|error| covered(right, left).map_err(|_| error))
}

/// Gives a value the type it has together with others, such as the branch of an
/// `if`. The type arguments the value left open are part of what it evaluates to.
pub(super) fn settle(env: &Env, value: &mut CheckedExpr, ty: &MagType) {
    if !has_inference_variables(&value.ty) {
        return;
    }
    // Of a variable in both types, the one in `ty` stays.
    let own = inference_variables(&value.ty);
    let mut substitution = HashMap::new();
    let fits = compatible_in(env, &value.ty, ty, &mut substitution, Some(&own)).or_else(|_| {
        substitution.clear();
        compatible_static(env, &value.ty, ty, &mut substitution)
    });
    if fits.is_ok() {
        resolve_checked_types(value, &substitution);
    }
}

/// Of two compatible types, the one without open inference variables;
/// `fallback` when both or neither have them.
fn more_determined(candidate: MagType, fallback: MagType) -> MagType {
    if has_open_variables(&fallback) && !has_open_variables(&candidate) {
        candidate
    } else {
        fallback
    }
}

pub(super) fn constrain_result(
    env: &Env,
    output: &MagType,
    expected: &MagType,
    substitution: &mut HashMap<String, MagType>,
    bindable: &HashSet<String>,
) -> Result<(), MagError> {
    if has_type_variables(output) {
        compatible_with_bindable(env, expected, output, substitution, bindable)
            .map_err(MagError::Type)
    } else {
        compatible_with_bindable(env, output, expected, substitution, bindable)
            .map_err(MagError::Type)
    }
}

pub(super) fn compatible(
    env: &Env,
    actual: &MagType,
    expected: &MagType,
    subst: &mut HashMap<String, MagType>,
) -> Result<(), String> {
    compatible_in(env, actual, expected, subst, None)
}

pub(super) fn compatible_static(
    env: &Env,
    actual: &MagType,
    expected: &MagType,
    subst: &mut HashMap<String, MagType>,
) -> Result<(), String> {
    let mut bindable = inference_variables(actual);
    bindable.extend(inference_variables(expected));
    compatible_in(env, actual, expected, subst, Some(&bindable))
}

pub(super) fn compatible_with_bindable(
    env: &Env,
    actual: &MagType,
    expected: &MagType,
    subst: &mut HashMap<String, MagType>,
    bindable: &HashSet<String>,
) -> Result<(), String> {
    if actual == expected {
        return Ok(());
    }
    let mut active = bindable.clone();
    active.extend(inference_variables(actual));
    active.extend(inference_variables(expected));
    compatible_in(env, actual, expected, subst, Some(&active))
}

/// Binds an inference variable. A type that contains the variable itself would
/// have no end: `fn(T) -> (T, T)` is no `fn(A) -> A`.
fn bind_variable(
    name: &str,
    ty: &MagType,
    subst: &mut HashMap<String, MagType>,
) -> Result<(), String> {
    if name.starts_with('\0') {
        let mut target = ty;
        while let MagType::Var(variable) = target {
            if variable == name {
                return Ok(());
            }
            // A declared name may be bound to a caller's parameter of that name.
            let bound = subst.get(variable);
            let Some(bound) = bound.filter(|_| variable.starts_with('\0')) else {
                break;
            };
            target = bound;
        }
        let mut seen = HashSet::new();
        let mut open = inference_variables(target).into_iter().collect::<Vec<_>>();
        while let Some(variable) = open.pop() {
            if variable == name {
                let variable = MagType::Var(name.to_owned());
                return Err(format!("{variable} cannot be {ty}, which contains it"));
            }
            if let Some(bound) = subst.get(&variable).filter(|_| !seen.contains(&variable)) {
                open.extend(inference_variables(bound));
            }
            seen.insert(variable);
        }
    }
    subst.insert(name.to_owned(), ty.clone());
    Ok(())
}

pub(super) fn compatible_in(
    env: &Env,
    actual: &MagType,
    expected: &MagType,
    subst: &mut HashMap<String, MagType>,
    bindable: Option<&HashSet<String>>,
) -> Result<(), String> {
    if actual == expected {
        return Ok(());
    }
    if let MagType::Var(name) = expected {
        if bindable.is_none_or(|bindable| bindable.contains(name)) {
            if let Some(bound) = subst.get(name) {
                let bound = bound.clone();
                return compatible_in(env, actual, &bound, subst, bindable)
                    .map_err(|_| format!("{expected} was {bound}, got {actual}"));
            }
            return bind_variable(name, actual, subst);
        }
    }
    if let MagType::Var(name) = actual {
        if bindable.is_some_and(|bindable| bindable.contains(name)) {
            if let Some(bound) = subst.get(name) {
                let bound = bound.clone();
                return compatible_in(env, &bound, expected, subst, bindable)
                    .map_err(|_| format!("{actual} was {bound}, expected {expected}"));
            }
            return bind_variable(name, expected, subst);
        }
    }
    match (actual, expected) {
        (_, MagType::Var(_)) => return Err(format!("expected {expected}, got {actual}")),
        (MagType::Never, _) | (MagType::EmptyList, MagType::List(_)) => return Ok(()),
        _ => {}
    }
    // A type with variables does not resolve.
    let concrete = |ty| match has_type_variables(ty) {
        true => None,
        false => ConcreteType::resolve(env, ty).ok(),
    };
    let both = concrete(actual).and_then(|actual| Some((actual, concrete(expected)?)));
    if let Some((actual, expected)) = both {
        return expected.accepts(&actual).then_some(()).ok_or_else(|| {
            if matches!(expected, ConcreteType::Named { .. }) {
                format!(
                    "expected nominal {expected:?}, got {actual:?}; use as for explicit refinement"
                )
            } else {
                format!("expected {expected:?}, got {actual:?}")
            }
        });
    }
    let mut each = |actual: &[MagType], expected: &[MagType]| {
        actual
            .iter()
            .zip(expected)
            .try_for_each(|(actual, expected)| {
                compatible_in(env, actual, expected, subst, bindable)
            })
    };
    match (actual, expected) {
        (MagType::Named(name, actual), MagType::Named(expected_name, expected))
            if name == expected_name && actual.len() == expected.len() =>
        {
            each(actual, expected)
        }
        (_, MagType::Named(_, _)) => Err(format!(
            "expected nominal {expected}, got {actual}; use as for explicit refinement"
        )),
        (MagType::TypeTag(actual), MagType::TypeTag(expected))
        | (MagType::List(actual), MagType::List(expected))
        | (MagType::Set(actual), MagType::Set(expected)) => {
            compatible_in(env, actual, expected, subst, bindable)
        }
        (MagType::Map(key, value), MagType::Map(expected_key, expected_value)) => {
            compatible_in(env, key, expected_key, subst, bindable)?;
            compatible_in(env, value, expected_value, subst, bindable)
        }
        (MagType::Product(actual), MagType::Product(expected))
            if actual.len() == expected.len() =>
        {
            each(actual, expected)
        }
        (
            MagType::Function(params, result),
            MagType::Function(expected_params, expected_result),
        ) if params.len() == expected_params.len() => {
            each(params, expected_params)?;
            compatible_in(env, result, expected_result, subst, bindable)
        }
        _ => Err(format!("expected {expected}, got {actual}")),
    }
}
