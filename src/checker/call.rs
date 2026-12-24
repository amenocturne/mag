//! Calls. A call by name that can mean several functions is in `overload.rs`.

use super::builtins::{builtin_id, compile_builtin_call, infer_builtin};
use super::compatible::{
    compatible, compatible_static, compatible_with_bindable, concrete_first, constrain_result,
};
use super::constructors::{
    compile_construct, constructor_owner, infer_construct, WrittenArguments,
};
use super::equality::validate_equality_requirements;
use super::function::compile_lambda_call;
use super::names::{
    all_candidates, is_function, local_candidates, mentioned_type_variables, prefer_only,
    visible_type_variables, CheckedScope,
};
use super::overload::compile_overloaded_call;
use super::resolve::resolve_type;
use super::values::value_type;
use super::variables::{inference_variables, substitute_fully, type_variables, Instance};
use super::{checked, compile_expr, infer, resolve_checked_types, InferError};
use crate::authored::{Expr, TypeArgument};
use crate::checked::{CheckedExpr, CheckedExprKind, Value};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{BTreeMap, HashMap, HashSet};

pub fn check_call(
    env: &Env,
    function: &crate::checked::FnValue,
    args: &[Value],
) -> Result<(MagType, HashMap<String, MagType>), MagError> {
    if function.param_types.len() != args.len() {
        return Err(MagError::Arity {
            expected: function.param_types.len(),
            got: args.len(),
        });
    }
    let actual_types = args
        .iter()
        .map(|value| {
            value_type(value).ok_or_else(|| {
                MagError::Type(format!(
                    "cannot pass {} as a typed argument",
                    value.type_name()
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut subst = HashMap::new();
    for index in concrete_first(&function.param_types) {
        let actual = &actual_types[index];
        let expected = function.param_types[index].substitute(&subst);
        compatible(env, actual, &expected, &mut subst).map_err(MagError::Type)?;
    }
    validate_equality_requirements(env, &function.equality_requirements(), &subst)?;
    Ok((function.return_type.substitute(&subst), subst))
}

pub fn check_resolved_call(
    env: &Env,
    function: &crate::checked::FnValue,
    resolved: &MagType,
    explicit_bindings: &BTreeMap<String, MagType>,
) -> Result<(MagType, HashMap<String, MagType>), MagError> {
    let MagType::Function(resolved_params, result) = resolved else {
        return Err(MagError::Type(format!(
            "checked call target must be a function, got {resolved}"
        )));
    };
    if resolved_params.len() != function.param_types.len() {
        return Err(MagError::Type(format!(
            "checked call arity changed from {} to {}",
            function.param_types.len(),
            resolved_params.len()
        )));
    }
    let mut substitution = explicit_bindings
        .iter()
        .map(|(name, ty)| (name.clone(), ty.clone()))
        .collect::<HashMap<_, _>>();
    for index in concrete_first(&function.param_types) {
        let expected = function.param_types[index].substitute(&substitution);
        compatible(env, &resolved_params[index], &expected, &mut substitution)
            .map_err(MagError::Type)?;
    }
    let expected_result = function.return_type.substitute(&substitution);
    compatible(env, result, &expected_result, &mut substitution).map_err(MagError::Type)?;
    validate_equality_requirements(env, &function.equality_requirements(), &substitution)?;
    Ok((result.as_ref().clone(), substitution))
}

pub(super) fn ambiguous_call(name: &str) -> MagError {
    MagError::Type(format!("ambiguous overload {name} for call"))
}

pub(super) fn not_generic(name: &str) -> MagError {
    MagError::Type(format!(
        "{name} is not a generic function and does not accept explicit type arguments"
    ))
}

fn type_arguments_without_a_name() -> MagError {
    MagError::Type(
        "explicit type arguments require an immediate call to a named generic function".into(),
    )
}

pub(super) fn infer_call(
    env: &Env,
    locals: &[CheckedScope],
    callee: &Expr,
    explicit_type_args: Option<&[TypeArgument]>,
    args: &[Expr],
) -> Result<MagType, InferError> {
    let argument_types = || {
        args.iter()
            .map(|argument| infer(env, locals, argument))
            .collect::<Result<Vec<_>, _>>()
    };
    if let Expr::Name(name) = callee {
        let env_candidates = env.lookup_candidates(name);
        let is_builtin = explicit_type_args.is_none()
            && env_candidates
                .iter()
                .any(|candidate| matches!(candidate, Value::BuiltinFn(_)));
        let builtin = || infer_builtin(env, name, args, |index| infer(env, locals, &args[index]));
        let signatures = named_signatures(locals, name, &env_candidates);
        if !signatures.is_empty() {
            let is_concrete = |signature: &Signature| !signature.is_generic;
            if explicit_type_args.is_some() && signatures.iter().all(is_concrete) {
                return Err(not_generic(name).into());
            }
            let vars = mentioned_type_variables(locals);
            let argument_types = argument_types()?;
            let mut matching = signatures
                .iter()
                .filter_map(|signature| {
                    let result =
                        signature.applied(env, &vars, explicit_type_args, &argument_types)?;
                    Some((signature, result))
                })
                .collect::<Vec<_>>();
            prefer_only(&mut matching, |(signature, _)| is_concrete(signature));
            return match matching.len() {
                1 => matching.remove(0).1.ok_or(InferError::NeedsChecking),
                0 if is_builtin => builtin(),
                0 => Err(MagError::Type(format!("no overload {name} matches call")).into()),
                _ => Err(ambiguous_call(name).into()),
            };
        }
        if is_builtin {
            return builtin();
        }
        let names_value = !local_candidates(locals, name).is_empty()
            || !env_candidates.iter().all(Value::is_type);
        if explicit_type_args.is_none() && !names_value {
            if let Some(owner) = constructor_owner(env, &mentioned_type_variables(locals), name) {
                let arguments = WrittenArguments::Positional(args);
                return infer_construct(env, locals, owner, name.last(), arguments);
            }
        }
    }
    if explicit_type_args.is_some() {
        return Err(type_arguments_without_a_name().into());
    }
    let callable = infer(env, locals, callee)?;
    let MagType::Function(params, result) = callable else {
        return Err(MagError::Type(format!("cannot call {callable}")).into());
    };
    if params.len() != args.len() {
        return Err(MagError::Type(format!(
            "call expects {} arguments, got {}",
            params.len(),
            args.len()
        ))
        .into());
    }
    let argument_types = argument_types()?;
    let mut substitution = HashMap::new();
    for index in concrete_first(&params) {
        let parameter = params[index].substitute(&substitution);
        compatible(env, &argument_types[index], &parameter, &mut substitution)
            .map_err(MagError::Type)?;
    }
    Ok(result.substitute(&substitution))
}

/// A function that a name can mean in a call.
#[derive(PartialEq)]
struct Signature {
    /// Declared with type parameters.
    is_generic: bool,
    /// The variables that each use has its own types for.
    binders: Vec<String>,
    params: Vec<MagType>,
    result: MagType,
}

fn named_signatures(
    locals: &[CheckedScope],
    name: &str,
    env_candidates: &[Value],
) -> Vec<Signature> {
    let mut signatures = local_candidates(locals, name)
        .into_iter()
        .filter_map(|candidate| match &candidate.ty {
            MagType::Function(params, result) => Some(Signature {
                is_generic: !candidate.is_concrete(),
                binders: candidate.generic_binders.clone(),
                params: params.clone(),
                result: (**result).clone(),
            }),
            _ => None,
        })
        .collect::<Vec<_>>();
    for candidate in env_candidates {
        // An annotated function binding is stored with its annotation.
        let candidate = match candidate {
            Value::Typed(function, _) => function.as_ref(),
            other => other,
        };
        if let Value::Fn(function) = candidate {
            let signature = Signature {
                is_generic: !function.checked.type_params.is_empty(),
                binders: function.checked.type_params.clone(),
                params: function.param_types.clone(),
                result: function.return_type.clone(),
            };
            if !signatures.contains(&signature) {
                signatures.push(signature);
            }
        }
    }
    signatures
}

impl Signature {
    /// What a call with these arguments returns, or `None` when they do not fit. The
    /// type itself is `None` when the arguments leave a type parameter open in it.
    fn applied(
        &self,
        env: &Env,
        vars: &HashSet<String>,
        explicit_type_args: Option<&[TypeArgument]>,
        argument_types: &[MagType],
    ) -> Option<Option<MagType>> {
        if self.params.len() != argument_types.len() {
            return None;
        }
        let mut substitution = HashMap::new();
        // The caller may have type parameters of the same names.
        let instance = Instance::fresh();
        let variables = self.binders.iter().enumerate();
        let variables = variables.map(|(index, binder)| instance.variable(index, binder));
        let variables = variables.collect::<Vec<_>>();
        let own = self.binders.iter().cloned();
        let own = own.zip(variables.iter().cloned().map(MagType::Var));
        let own = own.collect::<HashMap<_, _>>();
        if let Some(type_args) = explicit_type_args {
            if !self.is_generic || self.binders.len() != type_args.len() {
                return None;
            }
            for (variable, argument) in variables.iter().zip(type_args) {
                if let TypeArgument::Explicit(argument) = argument {
                    let ty = resolve_type(env, argument, vars).ok()?;
                    substitution.insert(variable.clone(), ty);
                }
            }
        }
        let bindable = variables.iter().cloned().collect::<HashSet<_>>();
        for index in concrete_first(&self.params) {
            let parameter = self.params[index].substitute(&own);
            compatible_with_bindable(
                env,
                &argument_types[index],
                &parameter.substitute(&substitution),
                &mut substitution,
                &bindable,
            )
            .ok()?;
        }
        let result = substitute_fully(&self.result.substitute(&own), &substitution);
        let open = type_variables(&result);
        Some((!variables.iter().any(|variable| open.contains(variable))).then_some(result))
    }
}

pub(super) fn compile_call(
    env: &Env,
    scopes: &[CheckedScope],
    callee_expression: &Expr,
    explicit_type_args: Option<&[TypeArgument]>,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if let Expr::Name(name) = callee_expression {
        let candidates = all_candidates(env, scopes, name);
        // A constructor is not a module-scope symbol, so a dotted path that
        // names no value is looked up in the scope of its owner type.
        if candidates.is_empty() && explicit_type_args.is_none() {
            if let Some(owner) = constructor_owner(env, &visible_type_variables(scopes), name) {
                return compile_construct(
                    env,
                    scopes,
                    owner,
                    name.last(),
                    WrittenArguments::Positional(expressions),
                    expected,
                );
            }
        }
        let function_candidates = candidates
            .into_iter()
            .filter(|candidate| is_function(&candidate.ty))
            .collect::<Vec<_>>();
        if !function_candidates.is_empty() {
            let user_call = compile_overloaded_call(
                env,
                scopes,
                name,
                &function_candidates,
                explicit_type_args,
                expressions,
                expected,
            );
            if user_call.is_ok() || builtin_id(env, name).is_none() {
                return user_call;
            }
        }
        if let Some(id) = builtin_id(env, name) {
            if explicit_type_args.is_some() {
                return Err(not_generic(name));
            }
            return compile_builtin_call(env, scopes, name, id, expressions, expected);
        }
    }
    if explicit_type_args.is_some() {
        return Err(type_arguments_without_a_name());
    }
    if let Expr::Lambda(lambda) = callee_expression {
        return compile_lambda_call(env, scopes, lambda, expressions, expected);
    }
    let mut callee = compile_expr(env, scopes, callee_expression, None)?;
    let MagType::Function(params, result) = &callee.ty else {
        return Err(MagError::Type(format!("cannot call {}", callee.ty)));
    };
    if params.len() != expressions.len() {
        return Err(MagError::Arity {
            expected: params.len(),
            got: expressions.len(),
        });
    }
    let mut substitution = HashMap::new();
    let mut args = Vec::with_capacity(params.len());
    for (expression, parameter) in expressions.iter().zip(params) {
        let parameter = parameter.substitute(&substitution);
        let argument = compile_expr(env, scopes, expression, Some(&parameter))?;
        compatible_static(env, &argument.ty, &parameter, &mut substitution)
            .map_err(MagError::Type)?;
        args.push(argument);
    }
    let result = result.substitute(&substitution);
    if let Some(expected) = expected {
        let bindable = inference_variables(&callee.ty);
        constrain_result(env, &result, expected, &mut substitution, &bindable)?;
    }
    let result = result.substitute(&substitution);
    // The function may be the result of a call that left its type arguments open.
    resolve_checked_types(&mut callee, &substitution);
    for argument in &mut args {
        resolve_checked_types(argument, &substitution);
    }
    Ok(checked(
        result,
        CheckedExprKind::Call {
            callee: Box::new(callee),
            args,
            type_bindings: BTreeMap::new(),
        },
    ))
}
