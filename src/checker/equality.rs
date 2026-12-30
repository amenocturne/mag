//! Which types support `=`, and which type parameters have to.

use super::checked;
use super::compatible::compatible_with_bindable;
use super::records::named_field_types;
use super::variables::{has_inference_variables, type_variables};
use crate::checked::{
    BindingId, CheckedBinding, CheckedExpr, CheckedExprKind, FieldTypes, TypeDeclBody, Value,
};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

thread_local! {
    static EQUALITY_OBLIGATIONS: RefCell<Vec<HashSet<String>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn with_equality_obligation_scope<T>(
    operation: impl FnOnce() -> Result<T, MagError>,
) -> Result<(T, HashSet<String>), MagError> {
    EQUALITY_OBLIGATIONS.with(|scopes| scopes.borrow_mut().push(HashSet::new()));
    let result = operation();
    let obligations =
        EQUALITY_OBLIGATIONS.with(|scopes| scopes.borrow_mut().pop().unwrap_or_default());
    result.map(|value| (value, obligations))
}

pub(super) fn record_equality_variables(variables: impl IntoIterator<Item = String>) {
    EQUALITY_OBLIGATIONS.with(|scopes| {
        if let Some(scope) = scopes.borrow_mut().last_mut() {
            scope.extend(variables);
        }
    });
}

pub(super) fn require_equality_admissible(env: &Env, ty: &MagType) -> Result<(), MagError> {
    let mut variables = HashSet::new();
    equality_admissible_in(env, ty, &mut variables, &mut HashSet::new()).map_err(MagError::Type)?;
    record_equality_variables(variables);
    Ok(())
}

fn equality_admissible_in(
    env: &Env,
    ty: &MagType,
    variables: &mut HashSet<String>,
    visiting: &mut HashSet<MagType>,
) -> Result<(), String> {
    match ty {
        MagType::Var(name) => {
            variables.insert(name.clone());
            Ok(())
        }
        MagType::Unit
        | MagType::Bool
        | MagType::Int
        | MagType::Float
        | MagType::String
        | MagType::JsonValue
        | MagType::TypeDescriptor
        | MagType::SemanticTypeId
        | MagType::Never
        | MagType::EmptyList => Ok(()),
        MagType::List(item) | MagType::Set(item) => {
            equality_admissible_in(env, item, variables, visiting)
        }
        MagType::Map(key, value) => {
            equality_admissible_in(env, key, variables, visiting)?;
            equality_admissible_in(env, value, variables, visiting)
        }
        MagType::Product(items) => items
            .iter()
            .try_for_each(|item| equality_admissible_in(env, item, variables, visiting)),
        MagType::Named(name, arguments) => {
            for argument in arguments {
                equality_admissible_in(env, argument, variables, visiting)?;
            }
            if !visiting.insert(ty.clone()) {
                return Ok(());
            }
            let declaration = env
                .type_decl(name)
                .ok_or_else(|| format!("unknown nominal type {name}"))?;
            let substitution = declaration.substitution(arguments);
            let result = match &declaration.body {
                TypeDeclBody::Fields(FieldTypes { types: fields, .. }) => {
                    fields.values().try_for_each(|field| {
                        equality_admissible_in(
                            env,
                            &field.substitute(&substitution),
                            variables,
                            visiting,
                        )
                    })
                }
                TypeDeclBody::TransparentAlias(body) | TypeDeclBody::Alias(body) => {
                    equality_admissible_in(
                        env,
                        &body.substitute(&substitution),
                        variables,
                        visiting,
                    )
                }
                TypeDeclBody::Adt(constructors) => {
                    constructors.iter().try_for_each(|constructor| {
                        equality_admissible_in(
                            env,
                            &constructor.payload.substitute(&substitution),
                            variables,
                            visiting,
                        )
                    })
                }
                TypeDeclBody::Native => Err(format!(
                    "type {ty} has opaque native behavior and does not support equality"
                )),
            };
            visiting.remove(ty);
            result
        }
        MagType::Function(_, _) => Err(format!("function type {ty} does not support equality")),
        // Two tags of one type are always equal, so comparing them says nothing.
        MagType::TypeTag(_) => Err(format!(
            "type {ty} does not support equality; compare type_evidence(tag)"
        )),
        MagType::Artifact | MagType::TypeSchema | MagType::PackedValue | MagType::HostInputs => {
            Err(format!("type {ty} does not support equality"))
        }
    }
}

pub(super) fn validate_equality_requirements(
    env: &Env,
    requirements: &[MagType],
    substitution: &HashMap<String, MagType>,
) -> Result<(), MagError> {
    for requirement in requirements {
        require_equality_admissible(env, &requirement.substitute(substitution))?;
    }
    Ok(())
}

/// Whether an expression has a function in it whose type parameters must support
/// equality. Most have none, and then there is nothing to check.
fn requires_equality(env: &Env, expression: &CheckedExpr) -> bool {
    match &expression.kind {
        CheckedExprKind::BindingRef(id) => return !binding_requirements(env, *id).is_empty(),
        CheckedExprKind::Function(function) if !function.equality_params.is_empty() => return true,
        _ => {}
    }
    let mut requires = false;
    expression.for_each_part(&mut |part| requires = requires || requires_equality(env, part));
    requires
}

// A function's constraints must survive value transport (records, conditionals,
// returned callbacks), not only a direct call through its original name.
pub(super) fn check_equality_specialization(
    env: &Env,
    expression: &CheckedExpr,
    expected: &MagType,
    outer: &HashMap<String, MagType>,
) -> Result<(), MagError> {
    if !requires_equality(env, expression) {
        return Ok(());
    }
    let mut substitutions = outer.clone();
    let original = expression.ty.substitute(outer);
    let expected = expected.substitute(outer);
    let bindable = type_variables(&original);
    // This mapping is local evidence propagation; ordinary checking has already
    // established compatibility and owns diagnostics for mismatched types.
    if !bindable.is_empty() || has_inference_variables(&expected) {
        let _ = compatible_with_bindable(env, &expected, &original, &mut substitutions, &bindable);
    }
    let resolved = expression.ty.substitute(&substitutions);
    match &expression.kind {
        CheckedExprKind::BindingRef(id) => {
            for requirement in resolved_binding_requirements(env, *id, &resolved) {
                require_equality_admissible(env, &requirement.substitute(&substitutions))?;
            }
        }
        CheckedExprKind::Function(function) => {
            for parameter in &function.equality_params {
                require_equality_admissible(
                    env,
                    &MagType::Var(parameter.clone()).substitute(&substitutions),
                )?;
            }
            for binding in &function.body.bindings {
                check_equality_specialization(
                    env,
                    &binding.initializer,
                    &binding.ty,
                    &substitutions,
                )?;
            }
            for expression in &function.body.expressions {
                check_equality_specialization(env, expression, &expression.ty, &substitutions)?;
            }
        }
        CheckedExprKind::Call { callee, args, .. } => {
            let signature = callee.ty.substitute(&substitutions);
            check_equality_specialization(env, callee, &signature, &substitutions)?;
            if let MagType::Function(params, _) = signature {
                for (argument, parameter) in args.iter().zip(params) {
                    check_equality_specialization(env, argument, &parameter, &substitutions)?;
                }
            }
        }
        CheckedExprKind::Vector(items) => {
            for (index, item) in items.iter().enumerate() {
                let expected = match &resolved {
                    MagType::List(item) => item.as_ref(),
                    MagType::Product(items) => items.get(index).unwrap_or(&item.ty),
                    _ => &item.ty,
                };
                check_equality_specialization(env, item, expected, &substitutions)?;
            }
        }
        CheckedExprKind::Fields(fields) => {
            for (name, field) in fields {
                let expected = named_field_types(env, &resolved)
                    .and_then(|fields| fields.get(name).cloned())
                    .unwrap_or_else(|| field.ty.clone());
                check_equality_specialization(env, field, &expected, &substitutions)?;
            }
        }
        CheckedExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            check_equality_specialization(env, condition, &MagType::Bool, &substitutions)?;
            check_equality_specialization(env, then_branch, &resolved, &substitutions)?;
            check_equality_specialization(env, else_branch, &resolved, &substitutions)?;
        }
        CheckedExprKind::Project { value, .. } | CheckedExprKind::Field { value, .. } => {
            check_equality_specialization(env, value, &value.ty, &substitutions)?
        }
        CheckedExprKind::Ascribe { value, .. } => {
            check_equality_specialization(env, value, &resolved, &substitutions)?
        }
        CheckedExprKind::Construct { payload, .. } => {
            check_equality_specialization(env, payload, &payload.ty, &substitutions)?
        }
        CheckedExprKind::Match { value, arms } => {
            check_equality_specialization(env, value, &value.ty, &substitutions)?;
            for arm in arms {
                check_equality_specialization(env, &arm.body, &resolved, &substitutions)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The bindings that an expression calls, each with the type of that use.
fn collect_called_bindings(expression: &CheckedExpr, calls: &mut Vec<(BindingId, MagType)>) {
    if let CheckedExprKind::Call { callee, .. } = &expression.kind {
        if let CheckedExprKind::BindingRef(id) = callee.kind {
            calls.push((id, callee.ty.clone()));
        }
    }
    expression.for_each_part(&mut |part| collect_called_bindings(part, calls));
}

/// The types that must support equality wherever a binding is used, in terms of
/// its own type parameters.
pub(super) fn binding_requirements(env: &Env, id: BindingId) -> Vec<MagType> {
    let requirements = env.equality_requirements(id);
    if requirements.is_empty() {
        if let Ok(Value::Fn(function)) = env.ready_binding(id) {
            return function.equality_requirements();
        }
    }
    requirements
}

/// [`binding_requirements`] at a use of the binding with the type `resolved`.
fn resolved_binding_requirements(env: &Env, id: BindingId, resolved: &MagType) -> Vec<MagType> {
    let requirements = binding_requirements(env, id);
    if requirements.is_empty() {
        return requirements;
    }
    let Some(original) = env.binding_type(id) else {
        return requirements;
    };
    let variables = type_variables(&original);
    let mut substitution = HashMap::new();
    if compatible_with_bindable(env, resolved, &original, &mut substitution, &variables).is_err() {
        return requirements;
    }
    requirements
        .iter()
        .map(|requirement| requirement.substitute(&substitution))
        .collect()
}

pub(super) fn finalize_block_equality_requirements(
    env: &Env,
    bindings: &mut [CheckedBinding],
) -> Result<(), MagError> {
    let mut changed = true;
    while changed {
        changed = false;
        for binding in bindings.iter() {
            let (_, variables) = with_equality_obligation_scope(|| {
                check_equality_specialization(
                    env,
                    &binding.initializer,
                    &binding.ty,
                    &HashMap::new(),
                )
            })?;
            let mut required = variables
                .into_iter()
                .map(MagType::Var)
                .collect::<HashSet<_>>();
            if let CheckedExprKind::Function(function) = &binding.initializer.kind {
                required.retain(|requirement| {
                    matches!(requirement, MagType::Var(name) if function.type_params.contains(name))
                });
                required.extend(env.equality_requirements(binding.id));
                let mut calls = Vec::new();
                collect_called_bindings(&binding.initializer, &mut calls);
                for (callee, resolved) in calls {
                    for requirement in resolved_binding_requirements(env, callee, &resolved) {
                        let mut variables = HashSet::new();
                        equality_admissible_in(
                            env,
                            &requirement,
                            &mut variables,
                            &mut HashSet::new(),
                        )
                        .map_err(MagError::Type)?;
                        required.extend(variables.into_iter().map(MagType::Var));
                    }
                }
            }
            let mut required = required.into_iter().collect::<Vec<_>>();
            // Not by how they are written: two variables can look the same.
            required.sort_by_key(|requirement| format!("{requirement:?}"));
            if required != env.equality_requirements(binding.id) {
                env.set_equality_requirements(binding.id, required);
                changed = true;
            }
        }
    }
    for binding in bindings {
        let CheckedExprKind::Function(function) = &binding.initializer.kind else {
            continue;
        };
        let mut updated = function.as_ref().clone();
        updated.equality_params = env
            .equality_requirements(binding.id)
            .into_iter()
            .filter_map(|requirement| match requirement {
                MagType::Var(name) if updated.type_params.contains(&name) => Some(name),
                _ => None,
            })
            .collect();
        binding.initializer = Arc::new(checked(
            binding.ty.clone(),
            CheckedExprKind::Function(Arc::new(updated)),
        ));
    }
    Ok(())
}
