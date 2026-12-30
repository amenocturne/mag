//! Blocks: the bindings of a function body or of a program, and its result.

use super::equality::finalize_block_equality_requirements;
use super::function::{compile_function, function_signature, needs_context};
use super::names::{
    all_candidates, insert_checked_candidate, instantiate_candidate, is_function,
    visible_type_variables, CheckedCandidate, CheckedScope, OpenValue,
};
use super::variables::{
    has_open_variables, inference_variables, type_variables, unknown_variable, Instance,
};
use super::{checked, compile_expr, infer, resolve_checked_types, InferError};
use crate::authored::{BindingPattern, BlockItem, ConstructorArguments, Expr, NamePath};
use crate::checked::{
    BindingId, CheckedBinding, CheckedBlock, CheckedExpr, CheckedExprKind, CheckedFn,
};
use crate::env::Env;
use crate::error::MagError;
use crate::types::{MagType, UNKNOWN_PREFIX};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(super) fn block_expr(item: &BlockItem) -> Option<&Expr> {
    match item {
        BlockItem::Expr(expression) => Some(expression),
        BlockItem::Let { .. } => None,
    }
}

fn function_parameter_names(expression: &Expr) -> Option<Vec<String>> {
    match expression {
        Expr::Function(function) => {
            let names = function
                .params
                .iter()
                .map(|parameter| parameter.pattern.to_string());
            Some(names.collect())
        }
        Expr::Lambda(lambda) => {
            let names = lambda
                .params
                .iter()
                .map(|parameter| parameter.pattern.to_string());
            Some(names.collect())
        }
        Expr::Ascribe { value, .. } | Expr::Annotate { value, .. } => {
            function_parameter_names(value)
        }
        _ => None,
    }
}

/// Resolves a source block into typed expressions whose authored references
/// point at stable binding identities. Evaluation never has to repeat name or
/// overload resolution.
pub fn compile_block(env: &Env, expressions: &[BlockItem]) -> Result<CheckedBlock, MagError> {
    compile_block_in(env, &[], expressions, None, false)
}

/// `declared` says that `result_expected` is the declared type of a function. A
/// mismatch is then reported by the caller, as what the function returns.
pub(super) fn compile_block_in(
    env: &Env,
    outer: &[CheckedScope],
    items: &[BlockItem],
    result_expected: Option<&MagType>,
    declared: bool,
) -> Result<CheckedBlock, MagError> {
    let lets = items
        .iter()
        .filter_map(|item| match item {
            BlockItem::Let { pattern, value } => Some(LetItem {
                pattern,
                initializer: value,
                id: env.allocate_binding_id(&pattern.to_string(), None),
            }),
            BlockItem::Expr(_) => None,
        })
        .collect::<Vec<_>>();
    let mut projections = HashMap::new();
    let (names, mut checked_early) = infer_binding_types(env, outer, &lets, &mut projections)?;
    let mut scopes = outer.to_vec();
    scopes.push(names.clone());

    let mut bindings = Vec::with_capacity(lets.len());
    for LetItem {
        pattern,
        initializer,
        id,
    } in lets
    {
        let label = pattern.to_string();
        let name = label.as_str();
        let candidate = names
            .bindings
            .get(name)
            .and_then(|candidates| candidates.iter().find(|candidate| candidate.id == id))
            .ok_or_else(|| MagError::Unresolved(name.into()))?;
        let ty = &candidate.ty;
        let checked = if let Expr::Function(function) = initializer {
            compile_function(env, &scopes, Some(name), function, Some(ty), Some(id))?
        } else if let Some(checked) = checked_early.remove(&id) {
            checked
        } else {
            compile_expr(env, &scopes, initializer, Some(ty))?
        };
        if has_open_variables(ty) {
            return Err(MagError::Type(format!(
                "cannot infer the type of {name}: {} has an undetermined type argument; annotate the binding",
                checked.ty
            )));
        }
        let open_value = match candidate.open_value {
            Some(OpenValue::Function(id)) => Some(open_value_function(
                id,
                name,
                candidate.generic_binders.clone(),
                checked.clone(),
            )),
            _ => None,
        };
        bindings.push(CheckedBinding {
            id,
            name: name.into(),
            ty: ty.clone(),
            initializer: Arc::new(checked),
        });
        bindings.extend(open_value);
        bindings.extend(projections.remove(&id).into_iter().flatten());
    }
    finalize_block_equality_requirements(env, &mut bindings)?;

    let last = items.iter().rposition(|item| block_expr(item).is_some());
    let mut expressions = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(expression) = block_expr(item) else {
            continue;
        };
        let expected = result_expected.filter(|_| Some(index) == last);
        let checked = compile_expr(env, &scopes, expression, expected).or_else(|error| {
            if !declared || expected.is_none() {
                return Err(error);
            }
            compile_expr(env, &scopes, expression, None).map_err(|retry| {
                if needs_context(&retry) {
                    error
                } else {
                    retry
                }
            })
        })?;
        expressions.push(checked);
    }
    env.profile_counters(|counters| {
        counters.checked_bindings += bindings.len() as u64;
    });
    Ok(CheckedBlock {
        bindings,
        expressions,
    })
}

/// A binding of a block, before it has a type.
#[derive(Clone, Copy)]
struct LetItem<'a> {
    pattern: &'a BindingPattern,
    initializer: &'a Expr,
    id: BindingId,
}

/// The names of a block with their types, and the initializers that had to be
/// checked to get one.
///
/// Function bodies are not visited here: the signatures of all functions are known
/// before any body is checked. Other initializers are inferred again and again,
/// until all the bindings they depend on have a type.
fn infer_binding_types(
    env: &Env,
    outer: &[CheckedScope],
    lets: &[LetItem<'_>],
    projections: &mut HashMap<BindingId, Vec<CheckedBinding>>,
) -> Result<(CheckedScope, HashMap<BindingId, CheckedExpr>), MagError> {
    let mut names = CheckedScope::default();
    let mut insert = |names: &mut CheckedScope,
                      item: LetItem<'_>,
                      ty: MagType,
                      generic_binders: Vec<String>,
                      unknown: Vec<String>| {
        let name = item.pattern.to_string();
        let mut candidate = CheckedCandidate {
            generic_binders,
            parameter_names: function_parameter_names(item.initializer),
            ..CheckedCandidate::value(item.id, ty)
        };
        if !unknown.is_empty() {
            candidate.generic_binders = unknown;
            let ty = MagType::Function(vec![], Box::new(candidate.ty.clone()));
            let id = env.allocate_binding_id(&open_value_name(&name), Some(ty));
            candidate.open_value = Some(OpenValue::Function(id));
        }
        if let BindingPattern::Tuple(_) = item.pattern {
            let leaves = bind_tuple(env, outer, names, item.pattern, &candidate)?;
            projections.insert(item.id, leaves);
        }
        insert_checked_candidate(env, outer, names, &name, candidate)
    };
    let with_names = |names: &CheckedScope| {
        let mut scopes = outer.to_vec();
        scopes.push(names.clone());
        scopes
    };
    let mut pending = Vec::new();
    for item in lets {
        if let Expr::Function(function) = item.initializer {
            let ty = function_signature(env, visible_type_variables(outer), function)?;
            insert(&mut names, *item, ty, function.type_params.clone(), vec![])?;
        } else {
            pending.push(*item);
        }
    }
    let is_peer = |symbol: &str| {
        lets.iter()
            .any(|item| item.pattern.names().iter().any(|name| *name == symbol))
    };
    let mut lambda_dependent = Vec::new();
    let mut checked_early = HashMap::new();
    while !pending.is_empty() || !lambda_dependent.is_empty() {
        let mut next = Vec::new();
        let mut progressed = false;
        for item in pending {
            // `scopes` is gone before the insertion, which copies `names` while
            // anything else holds it.
            let inferred = {
                let scopes = with_names(&names);
                infer_initializer(env, &scopes, item.initializer)
            };
            match inferred {
                Ok(ty) => {
                    insert(&mut names, item, ty, vec![], vec![])?;
                    progressed = true;
                }
                Err(InferError::NeedsChecking) => lambda_dependent.push(item),
                Err(InferError::Unbound { name, .. }) if is_peer(&name) => next.push(item),
                Err(InferError::Failed(MagError::Unresolved(name))) if is_peer(&name) => {
                    return Err(MagError::Type(format!("{name} is not a type")));
                }
                Err(InferError::Unbound { error, .. } | InferError::Failed(error)) => {
                    return Err(error)
                }
            }
        }
        pending = next;
        if !progressed {
            // Checking an initializer needs the types of all the peers it
            // names, so the ones inference can type go first.
            let untyped = || {
                pending
                    .iter()
                    .chain(&lambda_dependent)
                    .flat_map(|item| item.pattern.names())
                    .map(String::as_str)
            };
            let untyped_names = untyped().collect::<HashSet<_>>();
            let ready = lambda_dependent
                .iter()
                .position(|item| !names_any(item.initializer, &untyped_names, &mut Vec::new()));
            let Some(ready) = ready else {
                let untyped = untyped().collect::<Vec<_>>();
                return Err(MagError::Type(format!(
                    "cannot infer recursive strict bindings: {}",
                    untyped.join(", ")
                )));
            };
            let item = lambda_dependent.remove(ready);
            let (checked, unknown) = {
                let scopes = with_names(&names);
                compile_untyped_initializer(env, &scopes, item.initializer)?
            };
            insert(&mut names, item, checked.ty.clone(), vec![], unknown)?;
            checked_early.insert(item.id, checked);
        }
    }
    Ok((names, checked_early))
}

fn infer_initializer(
    env: &Env,
    scopes: &[CheckedScope],
    initializer: &Expr,
) -> Result<MagType, InferError> {
    if let Expr::Name(source) = initializer {
        // Another name of a generic function is one use of it.
        if let [candidate] = all_candidates(env, scopes, source).as_slice() {
            if !candidate.is_concrete() {
                return Ok(instantiate_candidate(candidate, Instance::fresh()).0);
            }
        }
    }
    infer(env, scopes, initializer)
}

/// Checks an initializer that has no type before it is checked. Also returns the
/// variables in its type that nothing in it says.
fn compile_untyped_initializer(
    env: &Env,
    scopes: &[CheckedScope],
    initializer: &Expr,
) -> Result<(CheckedExpr, Vec<String>), MagError> {
    let mut checked = compile_expr(env, scopes, initializer, None)?;
    let open = inference_variables(&checked.ty);
    // A module can export a function, and each call of it says these types.
    if is_function(&checked.ty) || has_open_variables(&checked.ty) {
        return Ok((checked, open.into_iter().collect()));
    }
    let unknown = open.iter().map(|name| (name, unknown_variable(name)));
    let types = unknown
        .clone()
        .map(|(name, unknown)| (name.clone(), MagType::Var(unknown)));
    resolve_checked_types(&mut checked, &types.collect());
    Ok((checked, unknown.map(|(_, unknown)| unknown).collect()))
}

/// The name of [`CheckedCandidate::open_value`], which no program can write.
fn open_value_name(name: &str) -> String {
    format!("{UNKNOWN_PREFIX}{name}")
}

fn open_value_function(
    id: BindingId,
    name: &str,
    type_params: Vec<String>,
    value: CheckedExpr,
) -> CheckedBinding {
    let ty = MagType::Function(vec![], Box::new(value.ty.clone()));
    let function = CheckedFn {
        name: Some(name.to_owned()),
        type_params,
        equality_params: vec![],
        params: vec![],
        result: value.ty.clone(),
        body: Arc::new(CheckedBlock {
            bindings: vec![],
            expressions: vec![value],
        }),
    };
    let initializer = checked(ty.clone(), CheckedExprKind::Function(Arc::new(function)));
    CheckedBinding {
        id,
        name: open_value_name(name),
        ty,
        initializer: Arc::new(initializer),
    }
}

/// Whether an expression refers to one of `names`; `bound` holds the names bound
/// inside the expression around the part being read.
fn names_any<'a>(expr: &'a Expr, names: &HashSet<&str>, bound: &mut Vec<&'a str>) -> bool {
    fn in_block<'a>(
        parameters: impl Iterator<Item = &'a str>,
        body: &'a [BlockItem],
        names: &HashSet<&str>,
        bound: &mut Vec<&'a str>,
    ) -> bool {
        let outside = bound.len();
        bound.extend(parameters);
        bound.extend(
            body.iter()
                .flat_map(|item| match item {
                    BlockItem::Let { pattern, .. } => pattern.names(),
                    BlockItem::Expr(_) => vec![],
                })
                .map(String::as_str),
        );
        let found = body.iter().any(|item| match item {
            BlockItem::Let { value, .. } | BlockItem::Expr(value) => names_any(value, names, bound),
        });
        bound.truncate(outside);
        found
    }
    let refers = |path: &NamePath, bound: &[&str]| {
        path.segments()
            .first()
            .is_some_and(|name| names.contains(name.as_str()) && !bound.contains(&name.as_str()))
    };
    match expr {
        Expr::Name(path) => refers(path, bound),
        Expr::Vector(items) | Expr::Tuple(items) => {
            items.iter().any(|item| names_any(item, names, bound))
        }
        Expr::Fields(fields) => fields
            .iter()
            .any(|(_, value)| names_any(value, names, bound)),
        Expr::If {
            condition,
            then_branch,
            else_branch,
        } => [condition, then_branch, else_branch]
            .into_iter()
            .any(|part| names_any(part, names, bound)),
        Expr::Construct { arguments, .. } => match arguments {
            ConstructorArguments::Positional(values) => {
                values.iter().any(|value| names_any(value, names, bound))
            }
            ConstructorArguments::Named(fields) => fields
                .iter()
                .any(|(_, value)| names_any(value, names, bound)),
            ConstructorArguments::Bare => false,
        },
        Expr::Match { value, arms } => {
            names_any(value, names, bound)
                || arms.iter().any(|arm| {
                    let outside = bound.len();
                    bound.extend(arm.pattern.binding());
                    let found = names_any(&arm.body, names, bound);
                    bound.truncate(outside);
                    found
                })
        }
        Expr::Call { callee, args, .. } => {
            names_any(callee, names, bound) || args.iter().any(|arg| names_any(arg, names, bound))
        }
        Expr::Function(function) => in_block(
            function
                .params
                .iter()
                .flat_map(|param| param.pattern.names())
                .map(String::as_str),
            &function.body,
            names,
            bound,
        ),
        Expr::Lambda(lambda) => in_block(
            lambda
                .params
                .iter()
                .flat_map(|param| param.pattern.names())
                .map(String::as_str),
            &lambda.body,
            names,
            bound,
        ),
        Expr::Ascribe { value, .. } | Expr::Annotate { value, .. } | Expr::Field { value, .. } => {
            names_any(value, names, bound)
        }
        Expr::Unit
        | Expr::Str(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::TypeTag(_) => false,
    }
}

/// Give each leaf an ordinary binding. Every projection starts at the same
/// slot, so a forward reference forces the whole initializer exactly once.
pub(super) fn bind_tuple(
    env: &Env,
    outer: &[CheckedScope],
    names: &mut CheckedScope,
    pattern: &BindingPattern,
    tuple: &CheckedCandidate,
) -> Result<Vec<CheckedBinding>, MagError> {
    fn walk(
        pattern: &BindingPattern,
        value: CheckedExpr,
        bind: &mut impl FnMut(&str, CheckedExpr) -> Result<(), MagError>,
    ) -> Result<(), MagError> {
        match pattern {
            BindingPattern::Name(name) => bind(name, value),
            BindingPattern::Tuple(parts) => {
                let types = match &value.ty {
                    MagType::Product(types) if types.len() == parts.len() => types,
                    other => {
                        return Err(MagError::Type(format!(
                            "tuple pattern {pattern} requires a tuple of arity {}, got {}",
                            parts.len(),
                            super::messages::written_type(other)
                        )))
                    }
                };
                for (index, (part, ty)) in parts.iter().zip(types).enumerate() {
                    let child = checked(
                        ty.clone(),
                        CheckedExprKind::Project {
                            value: Box::new(value.clone()),
                            index,
                        },
                    );
                    walk(part, child, bind)?;
                }
                Ok(())
            }
        }
    }
    let mut leaves = Vec::new();
    let root = checked(tuple.ty.clone(), CheckedExprKind::BindingRef(tuple.id));
    walk(pattern, root, &mut |name, expr| {
        let id = env.allocate_binding_id(name, None);
        let mut candidate = CheckedCandidate::value(id, expr.ty.clone());
        if tuple.open_value.is_some() {
            // A use can only supply the variables visible in this leaf. Leave
            // unrelated siblings unknown, and share concrete leaves as usual.
            let variables = type_variables(&expr.ty);
            candidate.generic_binders = tuple
                .generic_binders
                .iter()
                .filter(|name| variables.contains(*name))
                .cloned()
                .collect();
            if !candidate.generic_binders.is_empty() {
                let types = candidate
                    .generic_binders
                    .iter()
                    .map(|name| (name.clone(), MagType::Var(name.clone())))
                    .collect();
                let mut projection = expr.clone();
                let mut kind = &mut projection.kind;
                while let CheckedExprKind::Project { value, .. } = kind {
                    kind = &mut value.kind;
                }
                *kind = tuple.reference(tuple.ty.clone(), types).kind;
                candidate.open_value = Some(OpenValue::Projection(Arc::new(projection)));
            }
        }
        insert_checked_candidate(env, outer, names, name, candidate)?;
        leaves.push(CheckedBinding {
            id,
            name: name.into(),
            ty: expr.ty.clone(),
            initializer: Arc::new(expr),
        });
        Ok(())
    })?;
    Ok(leaves)
}
