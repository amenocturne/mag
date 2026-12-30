//! Checks a program and gives every expression its type.
//!
//! Two passes read an expression. `infer*` finds the type that it states, without
//! an expected type and without reading function bodies; the bindings of a block get
//! their types this way. `compile_*` checks it, with the type its context expects if
//! there is one, and gives the code that the evaluator runs. What the two passes do
//! with one form of the language is in one file.

mod ascription;
mod block;
mod branches;
mod builtins;
mod call;
mod compatible;
mod constructors;
mod equality;
mod function;
mod lists;
mod messages;
mod names;
mod overload;
mod records;
mod rejection;
mod resolve;
#[cfg(test)]
mod tests;
mod values;
mod variables;

use crate::authored::{Expr, Type};
use crate::checked::{CheckedExpr, CheckedExprKind, CheckedPattern};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use ascription::{compile_annotate, compile_ascribe};
pub(crate) use block::compile_block;
use branches::{branches_differ, compile_if, compile_match, infer_match};
pub(crate) use builtins::builtin_names;
#[cfg(test)]
pub(crate) use builtins::builtin_types;
pub(crate) use call::{check_call, check_resolved_call};
use call::{compile_call, infer_call};
use compatible::{common_shape, compatible, compatible_static};
use constructors::{
    braced_construction, compile_construct, infer_construct, resolve_authored_constructor_owner,
    WrittenArguments,
};
use equality::check_equality_specialization;
use function::{compile_function, compile_lambda, function_signature};
use lists::{compile_tuple, compile_vector, infer_list};
pub(crate) use messages::written_type;
use names::{
    all_candidates, check_ascribed_overload, compile_symbol, dotted_reference, infer_name,
    mentioned_type_variables, visible_type_variables, CheckedScope, DottedReference,
};
pub(crate) use names::{ambiguous_overload, prefer_only};
pub(crate) use records::named_field_types;
use records::{compile_field, record_field, record_without_a_type};
use resolve::resolve_type_in;
pub(crate) use resolve::{declared_type_identity, resolve_field_types, resolve_type};
use std::collections::HashMap;
use std::sync::Arc;
pub(crate) use values::{canonical_value_type, value_type};
use variables::{has_inference_variables, substitute_fully};

/// Why inference has no type for an expression. It reads the types an expression
/// states and visits no function body.
enum InferError {
    /// The type depends on a lambda, which gets its type from its context and its
    /// body, or on the type arguments of a use of a generic function that nothing
    /// states, so the expression has to be checked instead.
    NeedsChecking,
    /// No value has this name yet. A binding of the same block may still get it.
    Unbound {
        name: String,
        error: MagError,
    },
    Failed(MagError),
}

impl From<MagError> for InferError {
    fn from(error: MagError) -> Self {
        Self::Failed(error)
    }
}

fn infer(env: &Env, locals: &[CheckedScope], expr: &Expr) -> Result<MagType, InferError> {
    match expr {
        Expr::Unit => Ok(MagType::Unit),
        Expr::Bool(_) => Ok(MagType::Bool),
        Expr::Int(_) => Ok(MagType::Int),
        Expr::Float(_) => Ok(MagType::Float),
        Expr::Str(_) => Ok(MagType::String),
        Expr::Name(name) => infer_name(env, locals, name),
        Expr::Vector(items) => infer_list(env, locals, items),
        Expr::Tuple(items) => Ok(MagType::Product(
            items
                .iter()
                .map(|item| infer(env, locals, item))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        Expr::Fields(_) => Err(record_without_a_type().into()),
        Expr::If {
            condition,
            then_branch,
            else_branch,
        } => {
            compatible(
                env,
                &infer(env, locals, condition)?,
                &MagType::Bool,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            let left = infer(env, locals, then_branch)?;
            let right = infer(env, locals, else_branch)?;
            if left == MagType::Never {
                return Ok(right);
            }
            if right == MagType::Never {
                return Ok(left);
            }
            Ok(common_shape(env, &left, &right).map_err(|_| branches_differ(&left, &right))?)
        }
        Expr::Construct {
            owner,
            constructor,
            arguments,
        } => {
            let owner =
                resolve_authored_constructor_owner(env, &mentioned_type_variables(locals), owner)?;
            infer_construct(env, locals, owner, constructor, arguments.into())
        }
        Expr::Match { value, arms } => infer_match(env, locals, value, arms),
        Expr::Ascribe { target, value } => {
            let vars = mentioned_type_variables(locals);
            if let Some((owner, constructor, fields)) =
                braced_construction(env, &vars, target, value)
            {
                return infer_construct(env, locals, owner, constructor, fields);
            }
            let target = resolve_type(env, target, &vars)?;
            if let Expr::Name(name) = value.as_ref() {
                check_ascribed_overload(env, locals, name, &target)?;
            }
            Ok(target)
        }
        // An annotation is the binding's type. Its value is checked against
        // that type by the checking pass, which can use it as the expected type;
        // inferring the value here, without one, would reject what it accepts.
        Expr::Annotate { target, .. } => Ok(resolve_type(
            env,
            target,
            &mentioned_type_variables(locals),
        )?),
        Expr::TypeTag(target) => {
            let vars = mentioned_type_variables(locals);
            Ok(MagType::TypeTag(Box::new(resolve_type(
                env, target, &vars,
            )?)))
        }
        Expr::Field {
            value,
            field,
            place,
        } => {
            let ty = infer(env, locals, value)?;
            Ok(record_field(env, &ty, field, Some(place))?)
        }
        Expr::Function(function) => Ok(function_signature(
            env,
            mentioned_type_variables(locals),
            function,
        )?),
        Expr::Lambda(_) => Err(InferError::NeedsChecking),
        Expr::Call {
            callee,
            type_args,
            args,
        } => infer_call(env, locals, callee, type_args.as_deref(), args),
    }
}

fn compile_expr(
    env: &Env,
    scopes: &[CheckedScope],
    expression: &Expr,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let value = match expression {
        Expr::Unit => checked(MagType::Unit, CheckedExprKind::Unit),
        Expr::Bool(value) => checked(MagType::Bool, CheckedExprKind::Bool(*value)),
        Expr::Int(value) => checked(MagType::Int, CheckedExprKind::Int(*value)),
        Expr::Float(value) => checked(MagType::Float, CheckedExprKind::Float(*value)),
        Expr::Str(value) => {
            let value = value.as_str().into();
            checked(MagType::String, CheckedExprKind::Str(value))
        }
        Expr::Name(name) => {
            let names_value = |path: &str| !all_candidates(env, scopes, path).is_empty();
            match dotted_reference(env, &visible_type_variables(scopes), name, names_value) {
                Some(DottedReference::Constructor(owner)) => compile_construct(
                    env,
                    scopes,
                    owner,
                    name.last(),
                    WrittenArguments::Bare,
                    expected,
                )?,
                Some(DottedReference::Field { value, fields }) => {
                    let value = compile_symbol(env, scopes, &value, None)?;
                    fields
                        .iter()
                        .try_fold(value, |value, field| compile_field(env, value, field, None))?
                }
                None => compile_symbol(env, scopes, name, expected)?,
            }
        }
        Expr::Vector(items) => compile_vector(env, scopes, items, expected)?,
        Expr::Tuple(items) => compile_tuple(env, scopes, items, expected)?,
        Expr::Fields(_) => return Err(record_without_a_type()),
        Expr::If {
            condition,
            then_branch,
            else_branch,
        } => compile_if(env, scopes, condition, then_branch, else_branch, expected)?,
        Expr::Construct {
            owner,
            constructor,
            arguments,
        } => {
            let owner =
                resolve_authored_constructor_owner(env, &visible_type_variables(scopes), owner)?;
            compile_construct(env, scopes, owner, constructor, arguments.into(), expected)?
        }
        Expr::Match { value, arms } => compile_match(env, scopes, value, arms, expected)?,
        Expr::Ascribe { target, value } => compile_ascribe(env, scopes, target, value, expected)?,
        Expr::Annotate { target, value } => compile_annotate(env, scopes, target, value)?,
        Expr::TypeTag(target) => compile_type_tag(env, scopes, target)?,
        Expr::Field {
            value,
            field,
            place,
        } => {
            let value = compile_expr(env, scopes, value, None)?;
            compile_field(env, value, field, Some(place))?
        }
        Expr::Function(function) => compile_function(env, scopes, None, function, expected, None)?,
        Expr::Lambda(lambda) => compile_lambda(env, scopes, lambda, expected)?,
        Expr::Call {
            callee,
            type_args,
            args,
        } => compile_call(env, scopes, callee, type_args.as_deref(), args, expected)?,
    };
    if let Some(expected) = expected {
        compatible_static(env, &value.ty, expected, &mut HashMap::new()).map_err(MagError::Type)?;
    }
    check_equality_specialization(env, &value, expected.unwrap_or(&value.ty), &HashMap::new())?;
    env.profile_counters(|counters| {
        counters.checked_expressions += 1;
    });
    Ok(value)
}

/// Applies a solved substitution to every type recorded in a checked
/// expression. Of a function literal, only a result type and the expression that
/// returns it can carry inference variables of an enclosing call.
fn resolve_checked_types(expression: &mut CheckedExpr, substitution: &HashMap<String, MagType>) {
    if substitution.is_empty() {
        return;
    }
    expression.ty = substitute_fully(&expression.ty, substitution);
    match &mut expression.kind {
        CheckedExprKind::Vector(items) => {
            for item in items {
                resolve_checked_types(item, substitution);
            }
        }
        CheckedExprKind::Fields(fields) => {
            for (_, value) in fields {
                resolve_checked_types(value, substitution);
            }
        }
        CheckedExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            resolve_checked_types(condition, substitution);
            resolve_checked_types(then_branch, substitution);
            resolve_checked_types(else_branch, substitution);
        }
        CheckedExprKind::Construct { owner, payload, .. } => {
            *owner = substitute_fully(owner, substitution);
            resolve_checked_types(payload, substitution);
        }
        CheckedExprKind::Match { value, arms } => {
            resolve_checked_types(value, substitution);
            for arm in arms {
                if let CheckedPattern::Constructor { binding, .. } = &mut arm.pattern {
                    binding.ty = substitute_fully(&binding.ty, substitution);
                }
                resolve_checked_types(&mut arm.body, substitution);
            }
        }
        CheckedExprKind::Call {
            callee,
            args,
            type_bindings,
        } => {
            resolve_checked_types(callee, substitution);
            for argument in args {
                resolve_checked_types(argument, substitution);
            }
            for ty in type_bindings.values_mut() {
                *ty = substitute_fully(ty, substitution);
            }
        }
        CheckedExprKind::Project { value, .. } | CheckedExprKind::Field { value, .. } => {
            resolve_checked_types(value, substitution)
        }
        CheckedExprKind::Ascribe { target, value } => {
            *target = substitute_fully(target, substitution);
            resolve_checked_types(value, substitution);
        }
        CheckedExprKind::TypeTag(ty) => *ty = substitute_fully(ty, substitution),
        CheckedExprKind::Unit
        | CheckedExprKind::Str(_)
        | CheckedExprKind::Int(_)
        | CheckedExprKind::Float(_)
        | CheckedExprKind::Bool(_)
        | CheckedExprKind::BindingRef(_) => {}
        CheckedExprKind::Function(function) => {
            if has_inference_variables(&function.result) {
                let function = Arc::make_mut(function);
                function.result = substitute_fully(&function.result, substitution);
                if let Some(returned) = Arc::make_mut(&mut function.body).expressions.last_mut() {
                    resolve_checked_types(returned, substitution);
                }
            }
        }
    }
}

fn checked(ty: MagType, kind: CheckedExprKind) -> CheckedExpr {
    CheckedExpr { ty, kind }
}

fn compile_type_tag(
    env: &Env,
    scopes: &[CheckedScope],
    authored_target: &Type,
) -> Result<CheckedExpr, MagError> {
    let target = resolve_type_in(env, scopes, authored_target)?;
    Ok(checked(
        MagType::TypeTag(Box::new(target.clone())),
        CheckedExprKind::TypeTag(target),
    ))
}
