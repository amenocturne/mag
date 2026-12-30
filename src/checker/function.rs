//! Functions and lambdas.

use super::block::{bind_tuple, block_expr, compile_block_in};
use super::compatible::compatible_static;
use super::equality::{record_equality_variables, with_equality_obligation_scope};
use super::messages::{located_error, written_type};
use super::names::{
    insert_checked_candidate, visible_type_variables, CheckedCandidate, CheckedScope, ScopeNames,
};
use super::resolve::resolve_type;
use super::variables::{
    fresh_lambda_variable, is_inference_variable, leaves_type_open, substitute_fully,
    with_fresh_variables, with_unknown_variables,
};
use super::{checked, compile_expr, resolve_checked_types};
use crate::authored::{BindingPattern, Expr, Function, Lambda};
use crate::checked::{
    BindingId, CheckedBinding, CheckedExpr, CheckedExprKind, CheckedFn, CheckedParam,
};
use crate::diagnostic::ByteSpan;
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// The type that a function literal states, where `vars` are in scope around it.
pub(super) fn function_signature(
    env: &Env,
    mut vars: HashSet<String>,
    function: &Function,
) -> Result<MagType, MagError> {
    vars.extend(function.type_params.iter().cloned());
    let params = function
        .params
        .iter()
        .map(|parameter| resolve_type(env, &parameter.ty, &vars))
        .collect::<Result<Vec<_>, _>>()?;
    let result = resolve_type(env, &function.result, &vars)?;
    Ok(MagType::Function(params, Box::new(result)))
}

/// The lambda an expression results in: itself, the last one of a block, or one
/// of those that every branch ends with. All of them take their types from the
/// context of the expression.
pub(super) fn resulting_lambda(expression: &Expr) -> Option<&Lambda> {
    match expression {
        Expr::Lambda(lambda) => Some(lambda),
        Expr::Call { callee, args, .. } if args.is_empty() => match callee.as_ref() {
            Expr::Lambda(block) if block.params.is_empty() => {
                resulting_lambda(block.body.last().and_then(block_expr)?)
            }
            _ => None,
        },
        Expr::If {
            then_branch,
            else_branch,
            ..
        } => resulting_lambda(then_branch).filter(|_| resulting_lambda(else_branch).is_some()),
        Expr::Match { arms, .. } => {
            let mut lambdas = arms.iter().map(|arm| resulting_lambda(&arm.body));
            let first = lambdas.next()??;
            lambdas.all(|lambda| lambda.is_some()).then_some(first)
        }
        _ => None,
    }
}

pub(super) fn compile_function(
    env: &Env,
    scopes: &[CheckedScope],
    name: Option<&str>,
    function: &Function,
    expected: Option<&MagType>,
    binding_id: Option<BindingId>,
) -> Result<CheckedExpr, MagError> {
    let signature = function_signature(env, visible_type_variables(scopes), function)?;
    let MagType::Function(params, result) = &signature else {
        unreachable!("a function literal has a function type")
    };
    if let Some(expected) = expected {
        compatible_static(env, &signature, expected, &mut HashMap::new())
            .map_err(MagError::Type)?;
    }
    let mut parameter_scope = Arc::new(ScopeNames {
        bindings: HashMap::new(),
        type_params: function.type_params.clone(),
    });
    let names = function.params.iter().map(|parameter| &parameter.pattern);
    let (params, projections) = bind_parameters(env, scopes, &mut parameter_scope, names, params)?;
    let mut body_scopes = scopes.to_vec();
    body_scopes.push(parameter_scope);
    let (mut body, equality_variables) = with_equality_obligation_scope(|| {
        compile_block_in(env, &body_scopes, &function.body, Some(result), true)
    })?;
    let (own, outer): (HashSet<_>, HashSet<_>) = equality_variables
        .into_iter()
        .partition(|variable| function.type_params.contains(variable));
    record_equality_variables(outer);
    let equality_params = function
        .type_params
        .iter()
        .filter(|parameter| own.contains(*parameter))
        .cloned()
        .collect::<Vec<_>>();
    if let Some(id) = binding_id {
        env.set_equality_requirements(
            id,
            equality_params.iter().cloned().map(MagType::Var).collect(),
        );
    }
    body.bindings.splice(..0, projections);
    let actual = body.result_type();
    compatible_static(env, &actual, result, &mut HashMap::new()).map_err(|message| {
        MagError::Type(format!(
            "function {}returns {actual}, declared {result}: {message}",
            name.map(|name| format!("{name} ")).unwrap_or_default(),
        ))
    })?;
    let function = CheckedFn {
        name: name.map(str::to_owned),
        type_params: function.type_params.clone(),
        equality_params,
        params,
        result: result.as_ref().clone(),
        body: Arc::new(body),
    };
    Ok(checked(
        signature,
        CheckedExprKind::Function(Arc::new(function)),
    ))
}

/// Allocates the parameters of a function and puts them in the scope of its body.
fn bind_parameters<'a>(
    env: &Env,
    scopes: &[CheckedScope],
    parameter_scope: &mut CheckedScope,
    patterns: impl Iterator<Item = &'a BindingPattern>,
    types: &[MagType],
) -> Result<(Vec<CheckedParam>, Vec<CheckedBinding>), MagError> {
    let mut params = Vec::new();
    let mut projections = Vec::new();
    let mut seen = HashSet::new();
    for (pattern, ty) in patterns.zip(types) {
        for name in pattern.names() {
            if !seen.insert(name) {
                return Err(MagError::Type(format!("duplicate parameter {name}")));
            }
        }
        let name = pattern.to_string();
        let id = env.allocate_binding_id(&name, Some(ty.clone()));
        match pattern {
            BindingPattern::Name(_) => insert_checked_candidate(
                env,
                scopes,
                parameter_scope,
                &name,
                CheckedCandidate::value(id, ty.clone()),
            )?,
            BindingPattern::Tuple(_) => projections.extend(bind_tuple(
                env,
                scopes,
                parameter_scope,
                pattern,
                &CheckedCandidate::value(id, ty.clone()),
            )?),
        }
        params.push(CheckedParam {
            id,
            name,
            ty: ty.clone(),
        });
    }
    Ok((params, projections))
}

/// Checks a lambda against the function type its context expects. The context
/// must say every parameter type; the parts of the result type it leaves open
/// are taken from the body.
pub(super) fn compile_lambda(
    env: &Env,
    scopes: &[CheckedScope],
    lambda: &Lambda,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let (params, result) = match expected {
        Some(MagType::Function(params, result)) => {
            let params = params.iter().map(with_unknown_variables);
            (params.collect::<Vec<_>>(), Some(result.as_ref()))
        }
        None => (vec![], None),
        Some(open) if is_inference_variable(open) => (vec![], None),
        Some(other) => {
            return Err(lambda_error(
                lambda,
                lambda.place.span,
                format!("a lambda cannot be a {}", written_type(other)),
            ))
        }
    };
    if let Some(expected) =
        expected.filter(|_| result.is_some() && params.len() != lambda.params.len())
    {
        return Err(lambda_error(
            lambda,
            lambda.place.span,
            format!(
                "a lambda with parameters |{}| cannot be a {}",
                lambda.names(),
                written_type(expected)
            ),
        ));
    }
    if let Some((index, parameter)) = lambda
        .params
        .iter()
        .enumerate()
        .find(|(index, _)| params.get(*index).is_none_or(leaves_type_open))
    {
        let known = (0..lambda.params.len())
            .map(|index| params.get(index).map_or_else(|| "_".into(), written_type))
            .collect::<Vec<_>>();
        let part = if known[index] == "_" { "" } else { " in full" };
        return Err(lambda_error(
            lambda,
            parameter.span,
            format!(
                "the type of lambda parameter {} is not known here{part}; {}",
                parameter.pattern,
                suggested_lambda_type(lambda, &known, result),
            ),
        ));
    }
    let open = result.is_none_or(leaves_type_open);
    let returned = match result {
        Some(result) if !open => result.clone(),
        // The context's variables are not the lambda's own: the body gets fresh
        // ones, and what it finds out goes back with the type of the lambda.
        Some(result) => with_fresh_variables(result),
        None => fresh_lambda_variable(),
    };
    let function = check_lambda_body(env, scopes, lambda, &params, &returned)?;
    if open && leaves_type_open(&function.result) {
        let known = params.iter().map(written_type).collect::<Vec<_>>();
        return Err(lambda_error(
            lambda,
            lambda.place.span,
            format!(
                "the type this lambda returns is not known in full; {}",
                suggested_lambda_type(lambda, &known, Some(&function.result)),
            ),
        ));
    }
    Ok(checked(
        MagType::Function(params, Box::new(function.result.clone())),
        CheckedExprKind::Function(Arc::new(function)),
    ))
}

/// Checks a lambda that is called where it is written, as every block is. The
/// arguments say the parameter types.
pub(super) fn compile_lambda_call(
    env: &Env,
    scopes: &[CheckedScope],
    lambda: &Lambda,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if lambda.params.len() != expressions.len() {
        return Err(MagError::Arity {
            expected: lambda.params.len(),
            got: expressions.len(),
        });
    }
    let args = expressions
        .iter()
        .map(|expression| compile_expr(env, scopes, expression, None))
        .collect::<Result<Vec<_>, _>>()?;
    let params = args.iter().map(|arg| arg.ty.clone()).collect::<Vec<_>>();
    let returned = expected.cloned().unwrap_or_else(fresh_lambda_variable);
    let function = check_lambda_body(env, scopes, lambda, &params, &returned)?;
    let result = function.result.clone();
    Ok(checked(
        result.clone(),
        CheckedExprKind::Call {
            callee: Box::new(checked(
                MagType::Function(params, Box::new(result)),
                CheckedExprKind::Function(Arc::new(function)),
            )),
            args,
            type_bindings: BTreeMap::new(),
        },
    ))
}

/// Checks the body of a lambda against `returned`, which may have inference
/// variables; the result type of the function has what the body says for them.
fn check_lambda_body(
    env: &Env,
    scopes: &[CheckedScope],
    lambda: &Lambda,
    params: &[MagType],
    returned: &MagType,
) -> Result<CheckedFn, MagError> {
    let mut parameter_scope = CheckedScope::default();
    let names = lambda.params.iter().map(|parameter| &parameter.pattern);
    let (params, projections) = bind_parameters(env, scopes, &mut parameter_scope, names, params)?;
    let mut body_scopes = scopes.to_vec();
    body_scopes.push(parameter_scope);
    // A bare variable expects nothing, and says so to what needs a context.
    let body_expected = Some(returned).filter(|ty| !is_inference_variable(ty));
    let (mut body, equality_variables) = with_equality_obligation_scope(|| {
        compile_block_in(env, &body_scopes, &lambda.body, body_expected, false)
    })?;
    record_equality_variables(equality_variables);
    body.bindings.splice(..0, projections);
    let actual = body.result_type();
    let mut substitution = HashMap::new();
    compatible_static(env, &actual, returned, &mut substitution).map_err(|message| {
        MagError::Type(format!(
            "lambda returns {}, expected {}: {message}",
            written_type(&actual),
            written_type(returned)
        ))
    })?;
    if let Some(returned) = body.expressions.last_mut() {
        resolve_checked_types(returned, &substitution);
    }
    Ok(CheckedFn {
        name: None,
        type_params: vec![],
        equality_params: vec![],
        params,
        result: substitute_fully(returned, &substitution),
        body: Arc::new(body),
    })
}

pub(super) const LAMBDA_CONTEXT_CODE: &str = "MAG3001";

/// Whether checking failed because the context doesn't say the type of a lambda.
pub(super) fn needs_context(error: &MagError) -> bool {
    matches!(error, MagError::Syntax(diagnostic) if diagnostic.code == LAMBDA_CONTEXT_CODE)
}

pub(super) fn lambda_error(lambda: &Lambda, span: ByteSpan, message: String) -> MagError {
    located_error(LAMBDA_CONTEXT_CODE, &lambda.place, span, message)
}

pub(super) fn suggested_lambda_type(
    lambda: &Lambda,
    params: &[String],
    result: Option<&MagType>,
) -> String {
    let signature = format!(
        "fn({}) -> {}",
        params.join(", "),
        result.map_or_else(|| "_".into(), written_type)
    );
    format!(
        "write ((|{}| => ...): {signature}){}",
        lambda.names(),
        if signature
            .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
            .any(|word| word == "_")
        {
            " with a type for each _"
        } else {
            ""
        }
    )
}
