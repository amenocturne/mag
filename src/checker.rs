use crate::authored::{
    BlockItem, ConstructorArguments, Expr, Function, Lambda, NamePath, Place, Type, TypeArgument,
};
use crate::checked::{
    BindingId, CheckedBinding, CheckedBlock, CheckedExpr, CheckedExprKind, CheckedFn,
    CheckedMatchArm, CheckedParam, ConstructorDecl, ConstructorDeclarationId, TypeDeclBody, Value,
};
use crate::diagnostic::{ByteSpan, SyntaxDiagnostic};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use std::sync::Arc;

thread_local! {
    static EQUALITY_OBLIGATIONS: RefCell<Vec<HashSet<String>>> = const { RefCell::new(Vec::new()) };
}

fn with_equality_obligation_scope<T>(
    operation: impl FnOnce() -> Result<T, MagError>,
) -> Result<(T, HashSet<String>), MagError> {
    EQUALITY_OBLIGATIONS.with(|scopes| scopes.borrow_mut().push(HashSet::new()));
    let result = operation();
    let obligations =
        EQUALITY_OBLIGATIONS.with(|scopes| scopes.borrow_mut().pop().unwrap_or_default());
    result.map(|value| (value, obligations))
}

fn record_equality_variables(variables: impl IntoIterator<Item = String>) {
    EQUALITY_OBLIGATIONS.with(|scopes| {
        if let Some(scope) = scopes.borrow_mut().last_mut() {
            scope.extend(variables);
        }
    });
}

#[cfg(test)]
pub(crate) fn compile_resolved_function(
    env: &Env,
    name: Option<&str>,
    type_params: &[String],
    params: &[String],
    param_types: &[MagType],
    result: &MagType,
    body: &[BlockItem],
) -> Result<CheckedFn, MagError> {
    let mut parameter_scope = CheckedScope::default();
    if !type_params.is_empty() {
        Arc::make_mut(&mut parameter_scope).insert(
            TYPE_BINDER_SCOPE_KEY.into(),
            vec![CheckedCandidate {
                id: BindingId(u64::MAX),
                ty: MagType::Product(type_params.iter().cloned().map(MagType::Var).collect()),
                generic_binders: vec![],
                parameter_names: None,
                contributes_type_vars: true,
            }],
        );
    }
    let mut checked_params = Vec::with_capacity(params.len());
    for (parameter_name, ty) in params.iter().zip(param_types) {
        let id = env.allocate_binding_id(parameter_name, Some(ty.clone()));
        insert_checked_candidate(
            env,
            &[],
            &mut parameter_scope,
            parameter_name,
            CheckedCandidate {
                id,
                ty: ty.clone(),
                generic_binders: vec![],
                parameter_names: None,
                contributes_type_vars: false,
            },
        )?;
        checked_params.push(CheckedParam {
            id,
            name: parameter_name.clone(),
            ty: ty.clone(),
        });
    }
    let (checked_body, equality_variables) = with_equality_obligation_scope(|| {
        compile_block_in(env, &[parameter_scope], body, Some(result), true)
    })?;
    let equality_params = type_params
        .iter()
        .filter(|parameter| equality_variables.contains(*parameter))
        .cloned()
        .collect::<Vec<_>>();
    let actual = checked_body
        .expressions
        .last()
        .map(|expression| expression.ty.clone())
        .unwrap_or(MagType::Unit);
    compatible_static(env, &actual, result, &mut HashMap::new()).map_err(|message| {
        MagError::Type(format!(
            "function {}returns {actual}, declared {result}: {message}",
            name.map(|name| format!("{name} ")).unwrap_or_default()
        ))
    })?;
    Ok(CheckedFn {
        name: name.map(str::to_owned),
        type_params: type_params.to_vec(),
        equality_params,
        params: checked_params,
        result: result.clone(),
        body: Arc::new(checked_body),
    })
}

fn direct_let(item: &BlockItem) -> Option<(&str, &Expr)> {
    match item {
        BlockItem::Let { name, value } => Some((name, value)),
        BlockItem::Expr(_) => None,
    }
}

fn block_expr(item: &BlockItem) -> Option<&Expr> {
    match item {
        BlockItem::Expr(expression) => Some(expression),
        BlockItem::Let { .. } => None,
    }
}

fn function_parameter_names(expression: &Expr) -> Option<Vec<String>> {
    let function = match expression {
        Expr::Function(function) => function,
        Expr::Lambda(lambda) => {
            return Some(
                lambda
                    .params
                    .iter()
                    .map(|parameter| parameter.name.clone())
                    .collect(),
            )
        }
        Expr::Ascribe { value, .. } | Expr::Annotate { value, .. } => {
            return function_parameter_names(value)
        }
        _ => return None,
    };
    Some(
        function
            .params
            .iter()
            .map(|parameter| parameter.name.clone())
            .collect(),
    )
}

fn infer_fn_signature(
    env: &Env,
    outer: &[CheckedScope],
    function: &Function,
) -> Result<MagType, MagError> {
    infer_fn_signature_scoped(env, &local_type_variables(outer), function)
}

fn infer_fn_signature_scoped(
    env: &Env,
    scoped_type_vars: &HashSet<String>,
    function: &Function,
) -> Result<MagType, MagError> {
    let mut vars = scoped_type_vars.clone();
    vars.extend(function.type_params.iter().cloned());
    let params = function
        .params
        .iter()
        .map(|parameter| resolve_type(env, &parameter.ty, &vars))
        .collect::<Result<Vec<_>, _>>()?;
    let result = resolve_type(env, &function.result, &vars)?;
    Ok(MagType::Function(params, Box::new(result)))
}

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
    let mut order = (0..function.param_types.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| contains_union(&function.param_types[*index]));
    for index in order {
        let actual = &actual_types[index];
        let expected = substitute(&function.param_types[index], &subst);
        compatible(env, actual, &expected, &mut subst).map_err(MagError::Type)?;
    }
    validate_equality_requirements(
        env,
        &function
            .equality_params
            .iter()
            .cloned()
            .map(MagType::Var)
            .collect::<Vec<_>>(),
        &subst,
    )?;
    Ok((substitute(&function.return_type, &subst), subst))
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
    let mut order = (0..function.param_types.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| contains_union(&function.param_types[*index]));
    for index in order {
        let expected = substitute(&function.param_types[index], &substitution);
        compatible(env, &resolved_params[index], &expected, &mut substitution)
            .map_err(MagError::Type)?;
    }
    let expected_result = substitute(&function.return_type, &substitution);
    compatible(env, result, &expected_result, &mut substitution).map_err(MagError::Type)?;
    validate_equality_requirements(
        env,
        &function
            .equality_params
            .iter()
            .cloned()
            .map(MagType::Var)
            .collect::<Vec<_>>(),
        &substitution,
    )?;
    Ok((result.as_ref().clone(), substitution))
}

/// Why inference has no type for an expression. It reads the types an expression
/// states and visits no function body.
enum InferError {
    /// The type depends on a lambda, which gets its type from its context and its
    /// body, or on the type arguments of a use of a generic function that nothing
    /// states, so the expression has to be checked instead.
    NeedsChecking,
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
        Expr::Name(name) => match local_candidates(locals, name).as_slice() {
            [candidate] if !candidate.generic_binders.is_empty() => Err(InferError::NeedsChecking),
            [candidate] => Ok(candidate.ty.clone()),
            candidates if !candidates.is_empty() => {
                let data = candidates
                    .iter()
                    .filter(|candidate| !matches!(candidate.ty, MagType::Function(_, _)))
                    .collect::<Vec<_>>();
                match data.as_slice() {
                    [candidate] => Ok(candidate.ty.clone()),
                    _ => Err(MagError::Type(format!(
                        "ambiguous overload {name}; candidates: {}",
                        candidates
                            .iter()
                            .map(|candidate| candidate.ty.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                    .into()),
                }
            }
            _ => {
                let value = env.lookup(name).ok();
                if matches!(&value, Some(Value::Fn(function)) if !function.type_params.is_empty()) {
                    return Err(InferError::NeedsChecking);
                }
                if let Some(ty) = value.and_then(|value| value_type(&value)) {
                    return Ok(ty);
                }
                let names_value = |path: &str| {
                    !local_candidates(locals, path).is_empty()
                        || env
                            .lookup_candidates(path)
                            .iter()
                            .any(|value| !matches!(value, Value::Type(_) | Value::TypeDecl(_)))
                };
                match dotted_reference(env, &local_type_variables(locals), name, names_value) {
                    Some(DottedReference::Constructor(owner)) => {
                        infer_construct(env, locals, owner, name.last(), ConstructorPayload::Bare)
                    }
                    Some(DottedReference::Field { value, fields }) => {
                        let ty = infer(env, locals, &Expr::Name(value))?;
                        Ok(fields
                            .iter()
                            .try_fold(ty, |ty, field| record_field(env, &ty, field, None))?)
                    }
                    None => Err(MagError::Unresolved(name.to_string()).into()),
                }
            }
        },
        Expr::Vector(items) => infer_list(env, locals, items),
        Expr::Tuple(items) => Ok(MagType::Product(
            items
                .iter()
                .map(|item| infer(env, locals, item))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        Expr::Fields(_) => Err(MagError::Type(
            "standalone record values are unsupported; use a named type or Map".into(),
        )
        .into()),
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
            Ok(common_shape(env, &left, &right).map_err(|_| {
                MagError::Type(format!(
                    "if branches must return one compatible type, got {left} and {right}"
                ))
            })?)
        }
        Expr::Construct {
            owner,
            constructor,
            arguments,
        } => {
            let owner =
                resolve_authored_constructor_owner(env, &local_type_variables(locals), owner)?;
            infer_construct(env, locals, owner, constructor, arguments.into())
        }
        Expr::Match { value, arms } => infer_match(env, locals, value, arms),
        Expr::Ascribe { target, value } => {
            let vars = local_type_variables(locals);
            if let Some((owner, constructor, fields)) =
                braced_construction(env, &vars, target, value)
            {
                return infer_construct(env, locals, owner, constructor, fields);
            }
            let target = resolve_type(env, target, &vars)?;
            match value.as_ref() {
                Expr::Name(name) if local_candidates(locals, name).len() > 1 => {
                    let matches = local_candidates(locals, name)
                        .into_iter()
                        .filter(|candidate| {
                            compatible(env, &candidate.ty, &target, &mut HashMap::new()).is_ok()
                        })
                        .collect::<Vec<_>>();
                    match matches.as_slice() {
                        [_] => {}
                        [] => {
                            return Err(MagError::Type(format!(
                                "no overload {name} matches {target}"
                            ))
                            .into())
                        }
                        _ => {
                            return Err(MagError::Type(format!(
                                "ambiguous overload {name} for {target}"
                            ))
                            .into())
                        }
                    }
                }
                Expr::Name(name) if env.lookup_candidates(name).len() > 1 => {
                    let _ = env.lookup_by_type(name, &target)?;
                }
                _ => {}
            }
            Ok(target)
        }
        // An annotation is the binding's type. Its value is checked against
        // that type by the checking pass, which can use it as the expected type;
        // inferring the value here, without one, would reject what it accepts.
        Expr::Annotate { target, .. } => {
            Ok(resolve_type(env, target, &local_type_variables(locals))?)
        }
        Expr::TypeTag(target) => {
            let vars = local_type_variables(locals);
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
        Expr::Function(function) => Ok(infer_fn_signature(env, locals, function)?),
        Expr::Lambda(_) => Err(InferError::NeedsChecking),
        Expr::Call {
            callee,
            type_args,
            args,
        } => infer_call(env, locals, callee, type_args.as_deref(), args),
    }
}

fn infer_list(env: &Env, locals: &[CheckedScope], items: &[Expr]) -> Result<MagType, InferError> {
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
fn common_shape(env: &Env, left: &MagType, right: &MagType) -> Result<MagType, String> {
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
fn common_type(env: &Env, left: &MagType, right: &MagType) -> Result<MagType, String> {
    let covered = |actual: &MagType, expected: &MagType| {
        let mut substitution = HashMap::new();
        compatible_static(env, actual, expected, &mut substitution)
            .map(|()| substitute_fully(expected, &substitution))
    };
    covered(left, right).or_else(|error| covered(right, left).map_err(|_| error))
}

/// Gives a value the type it has together with others, such as the branch of an
/// `if`. The type arguments the value left open are part of what it evaluates to.
fn settle(env: &Env, value: &mut CheckedExpr, ty: &MagType) {
    if internal_type_variables(&value.ty).is_empty() {
        return;
    }
    let mut substitution = HashMap::new();
    if compatible_static(env, &value.ty, ty, &mut substitution).is_ok() {
        resolve_checked_types(value, &substitution);
    }
}

/// Whether a type leaves something for its context to say: an undetermined
/// type argument, or the element type of an empty list.
fn leaves_type_open(ty: &MagType) -> bool {
    match ty {
        MagType::EmptyList => true,
        MagType::Var(name) => name.starts_with('\0'),
        MagType::Named(_, items) | MagType::Product(items) => items.iter().any(leaves_type_open),
        MagType::List(item) | MagType::Set(item) | MagType::TypeTag(item) => leaves_type_open(item),
        MagType::Map(key, value) => leaves_type_open(key) || leaves_type_open(value),
        MagType::Function(params, result) => {
            params.iter().any(leaves_type_open) || leaves_type_open(result)
        }
        _ => false,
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

fn infer_call(
    env: &Env,
    locals: &[CheckedScope],
    callee: &Expr,
    explicit_type_args: Option<&[TypeArgument]>,
    args: &[Expr],
) -> Result<MagType, InferError> {
    if let Expr::Name(name) = callee {
        let env_candidates = env.lookup_candidates(name);
        let builtin = env_candidates
            .iter()
            .any(|candidate| matches!(candidate, Value::BuiltinFn(_)));
        let mut signatures = local_candidates(locals, name)
            .into_iter()
            .filter_map(|candidate| match &candidate.ty {
                MagType::Function(params, result) => Some((
                    candidate.generic_binders.is_empty(),
                    candidate.generic_binders.clone(),
                    params.clone(),
                    (**result).clone(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        for signature in env_candidates.iter().filter_map(|candidate| {
            // An annotated function binding is stored with its annotation.
            let candidate = match candidate {
                Value::Typed(function, _) => function.as_ref(),
                other => other,
            };
            let Value::Fn(function) = candidate else {
                return None;
            };
            Some((
                function.type_params.is_empty(),
                function.type_params.clone(),
                function.param_types.clone(),
                function.return_type.clone(),
            ))
        }) {
            if !signatures.contains(&signature) {
                signatures.push(signature);
            }
        }
        if !signatures.is_empty() {
            if explicit_type_args.is_some()
                && signatures
                    .iter()
                    .all(|(_, binders, _, _)| binders.is_empty())
            {
                return Err(MagError::Type(format!(
                    "{name} is not a generic function and does not accept explicit type arguments"
                ))
                .into());
            }
            let argument_types = args
                .iter()
                .map(|argument| infer(env, locals, argument))
                .collect::<Result<Vec<_>, _>>()?;
            let visible_vars = local_type_variables(locals);
            let mut matching = signatures
                .iter()
                .filter_map(|(concrete, binders, params, result)| {
                    if params.len() != argument_types.len() {
                        return None;
                    }
                    let mut substitution = HashMap::new();
                    if let Some(type_args) = explicit_type_args {
                        if binders.len() != type_args.len() {
                            return None;
                        }
                        for (binder, argument) in binders.iter().zip(type_args) {
                            if let TypeArgument::Explicit(argument) = argument {
                                let ty = resolve_type(env, argument, &visible_vars).ok()?;
                                substitution.insert(binder.clone(), ty);
                            }
                        }
                    }
                    let mut order = (0..params.len()).collect::<Vec<_>>();
                    order.sort_by_key(|index| contains_union(&params[*index]));
                    let bindable = binders.iter().cloned().collect::<HashSet<_>>();
                    for index in order {
                        compatible_with_bindable(
                            env,
                            &argument_types[index],
                            &substitute(&params[index], &substitution),
                            &mut substitution,
                            &bindable,
                        )
                        .ok()?;
                    }
                    // Binders are bound under their declared names, which a
                    // caller's own type variables may share, so they are
                    // substituted once; only inference variables chain.
                    let inferred = substitution
                        .iter()
                        .filter(|(name, _)| name.starts_with('\0'))
                        .map(|(name, ty)| (name.clone(), ty.clone()))
                        .collect();
                    let mut variables = HashSet::new();
                    collect_vars(result, &mut variables);
                    let open = binders
                        .iter()
                        .any(|name| variables.contains(name) && !substitution.contains_key(name));
                    let result = substitute_fully(&substitute(result, &substitution), &inferred);
                    Some((*concrete, (!open).then_some(result)))
                })
                .collect::<Vec<_>>();
            if matching.len() > 1 {
                let concrete = matching
                    .iter()
                    .filter(|(concrete, _)| *concrete)
                    .cloned()
                    .collect::<Vec<_>>();
                if concrete.len() == 1 {
                    matching = concrete;
                }
            }
            return match matching.as_slice() {
                [(_, result)] => result.clone().ok_or(InferError::NeedsChecking),
                [] if builtin && explicit_type_args.is_none() => {
                    infer_builtin(env, name, args, |index| infer(env, locals, &args[index]))
                }
                [] => Err(MagError::Type(format!("no overload {name} matches call")).into()),
                _ => Err(MagError::Type(format!("ambiguous overload {name} for call")).into()),
            };
        } else if builtin && explicit_type_args.is_none() {
            return infer_builtin(env, name, args, |index| infer(env, locals, &args[index]));
        }
        let names_value = !local_candidates(locals, name).is_empty()
            || env_candidates
                .iter()
                .any(|candidate| !matches!(candidate, Value::Type(_) | Value::TypeDecl(_)));
        if explicit_type_args.is_none() && !names_value {
            if let Some(owner) = constructor_owner(env, &local_type_variables(locals), name) {
                return infer_construct(
                    env,
                    locals,
                    owner,
                    name.last(),
                    ConstructorPayload::Positional(args),
                );
            }
        }
    }
    if explicit_type_args.is_some() {
        return Err(MagError::Type(
            "explicit type arguments require an immediate call to a named generic function".into(),
        )
        .into());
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
    let argument_types = args
        .iter()
        .map(|argument| infer(env, locals, argument))
        .collect::<Result<Vec<_>, _>>()?;
    let mut substitution = HashMap::new();
    let mut order = (0..params.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| contains_union(&params[*index]));
    for index in order {
        compatible(
            env,
            &argument_types[index],
            &substitute(&params[index], &substitution),
            &mut substitution,
        )
        .map_err(MagError::Type)?;
    }
    Ok(substitute(&result, &substitution))
}

fn local_type_variables(locals: &[CheckedScope]) -> HashSet<String> {
    let mut vars = HashSet::new();
    for candidate in locals.iter().flat_map(|scope| scope.values()).flatten() {
        collect_vars(&candidate.ty, &mut vars);
    }
    vars
}

/// Constructor arguments from either authored spelling: an explicit
/// construction node or a dotted call the checker resolved to a constructor.
#[derive(Clone, Copy)]
enum ConstructorPayload<'a> {
    Positional(&'a [Expr]),
    Named(&'a [(String, Expr)]),
    /// No argument list: `Owner.Constructor`, the spelling of a constructor
    /// declared without a payload.
    Bare,
}

impl<'a> From<&'a ConstructorArguments> for ConstructorPayload<'a> {
    fn from(arguments: &'a ConstructorArguments) -> Self {
        match arguments {
            ConstructorArguments::Positional(values) => Self::Positional(values),
            ConstructorArguments::Named(fields) => Self::Named(fields),
            ConstructorArguments::Bare => Self::Bare,
        }
    }
}

/// A type argument of a construction's owner that was not written and is
/// inferred like the type argument of a generic call.
struct OpenArgument {
    parameter: String,
    variable: String,
}

/// The type a construction builds. Written without type arguments, a generic
/// owner is instantiated with fresh inference variables, so the construction is
/// typed like a call of `fn(Payload<T...>) -> Owner<T...>`.
struct ConstructionOwner {
    ty: MagType,
    declared: String,
    open: Vec<OpenArgument>,
}

impl ConstructionOwner {
    fn bindable(&self) -> HashSet<String> {
        self.open
            .iter()
            .map(|argument| argument.variable.clone())
            .collect()
    }

    /// The owner with every inferred argument substituted. An argument that
    /// neither the payload nor the expected type determined stays open.
    fn resolved(&self, substitution: &HashMap<String, MagType>) -> MagType {
        substitute_fully(&self.ty, substitution)
    }

    fn undetermined(
        &self,
        constructor: &str,
        applied: bool,
        substitution: &HashMap<String, MagType>,
    ) -> Option<MagError> {
        let undetermined = self
            .open
            .iter()
            .filter(|argument| {
                has_open_variables(&substitute_fully(
                    &MagType::Var(argument.variable.clone()),
                    substitution,
                ))
            })
            .map(|argument| argument.parameter.as_str())
            .collect::<Vec<_>>();
        if undetermined.is_empty() {
            return None;
        }
        let short = self.declared.rsplit('.').next().unwrap_or(&self.declared);
        Some(MagError::Type(format!(
            "cannot infer type argument {} of {} from the payload or the expected type; write {short}<...>.{constructor}{} with explicit type arguments",
            undetermined.join(", "),
            self.declared,
            if applied { "(...)" } else { "" },
        )))
    }
}

/// Unifies an argument's type with the payload type it fills, binding the
/// owner's inferred type arguments.
fn unify_payload(
    env: &Env,
    actual: &MagType,
    expected: &MagType,
    substitution: &mut HashMap<String, MagType>,
    bindable: &HashSet<String>,
) -> Result<(), MagError> {
    let expected = substitute_fully(expected, substitution);
    compatible_with_bindable(env, actual, &expected, substitution, bindable).map_err(MagError::Type)
}

const OPEN_VARIABLE_PREFIX: &str = "\0open.";

fn fresh_open_variable() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{OPEN_VARIABLE_PREFIX}{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn has_open_variables(ty: &MagType) -> bool {
    let mut variables = HashSet::new();
    collect_vars(ty, &mut variables);
    variables
        .iter()
        .any(|name| name.starts_with(OPEN_VARIABLE_PREFIX))
}

/// Applies a substitution until no bound variable remains; inference binds
/// variables to types that may themselves mention bound variables.
fn substitute_fully(ty: &MagType, substitution: &HashMap<String, MagType>) -> MagType {
    let mut current = ty.clone();
    for _ in 0..64 {
        let next = substitute(&current, substitution);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

/// Resolves the owner of a construction by ordinary type resolution: local,
/// imported, aliased and re-exported owners all resolve.
fn resolve_construction_owner(
    env: &Env,
    vars: &HashSet<String>,
    authored: &Type,
) -> Result<ConstructionOwner, MagError> {
    if let Type::Name(name) = authored {
        if !vars.contains(name.as_str()) {
            let candidates = env.lookup_candidates(name);
            let mut types = candidates
                .iter()
                .filter(|value| matches!(value, Value::Type(_) | Value::TypeDecl(_)));
            if let (Some(Value::TypeDecl(declaration)), None) = (types.next(), types.next()) {
                if !declaration.params.is_empty() {
                    let open = declaration
                        .params
                        .iter()
                        .map(|parameter| OpenArgument {
                            parameter: parameter.clone(),
                            variable: fresh_open_variable(),
                        })
                        .collect::<Vec<_>>();
                    let applied = MagType::Named(
                        declaration.name.clone(),
                        open.iter()
                            .map(|argument| MagType::Var(argument.variable.clone()))
                            .collect(),
                    );
                    return Ok(ConstructionOwner {
                        ty: expand_transparent_alias(env, &applied)?,
                        declared: declaration.name.clone(),
                        open,
                    });
                }
            }
        }
    }
    let ty = resolve_type(env, authored, vars)?;
    Ok(ConstructionOwner {
        declared: ty.to_string(),
        ty,
        open: Vec::new(),
    })
}

/// What a dotted path that names no value refers to.
enum DottedReference<'a> {
    /// `Owner.Constructor`: a constructor in the scope of a type.
    Constructor(ConstructionOwner),
    /// `value.field`: field access on the longest prefix that names a value.
    Field {
        value: NamePath,
        fields: &'a [String],
    },
}

/// Resolves a dotted path once imports are known. A value named by the whole
/// path wins; then a constructor of an owner type; then field access. No path
/// has two meanings to choose from: a module, a value and a type of one name
/// already collide as imports. A name bound around the path is not looked up
/// here, because the parser has made the dots after it field access.
fn dotted_reference<'a>(
    env: &Env,
    vars: &HashSet<String>,
    path: &'a NamePath,
    names_value: impl Fn(&str) -> bool,
) -> Option<DottedReference<'a>> {
    let segments = path.segments();
    if segments.len() < 2 || names_value(path.as_str()) {
        return None;
    }
    if let Some(owner) = constructor_owner(env, vars, path) {
        return Some(DottedReference::Constructor(owner));
    }
    (1..segments.len()).rev().find_map(|split| {
        let value = NamePath::from_segments(segments[..split].to_vec());
        names_value(value.as_str()).then(|| DottedReference::Field {
            value,
            fields: &segments[split..],
        })
    })
}

/// Whether a visible candidate is a value rather than a type declaration. An
/// inline record payload is declared as a type named like its constructor.
fn is_value_candidate(env: &Env, candidate: &CheckedCandidate) -> bool {
    !matches!(
        env.ready_binding(candidate.id),
        Ok(Value::Type(_) | Value::TypeDecl(_))
    )
}

/// The type that owns `Owner.Constructor`, when the path's owner names a type.
/// A constructor lives in its type's scope, so a dotted call is a construction
/// exactly when its owner resolves as a type.
fn constructor_owner(
    env: &Env,
    vars: &HashSet<String>,
    path: &NamePath,
) -> Option<ConstructionOwner> {
    resolve_construction_owner(env, vars, &Type::Name(path.owner()?)).ok()
}

/// `Owner.Constructor {field: value}` parses as a braced record of a type
/// named `Owner.Constructor`; it is a construction when `Owner` is a type.
fn braced_construction<'a>(
    env: &Env,
    vars: &HashSet<String>,
    target: &'a Type,
    value: &'a Expr,
) -> Option<(ConstructionOwner, &'a str, ConstructorPayload<'a>)> {
    let (Type::Name(path), Expr::Fields(fields)) = (target, value) else {
        return None;
    };
    Some((
        constructor_owner(env, vars, path)?,
        path.last(),
        ConstructorPayload::Named(fields),
    ))
}

fn resolve_authored_constructor_owner(
    env: &Env,
    vars: &HashSet<String>,
    owner: &Type,
) -> Result<ConstructionOwner, MagError> {
    resolve_construction_owner(env, vars, owner).map_err(|error| match (error, owner) {
        (MagError::Unresolved(_), Type::Name(name)) => MagError::Type(format!(
            "named arguments are only valid for constructor payloads; {name} is not a type in scope"
        )),
        (error, _) => error,
    })
}

fn field_error(constructor: &ConstructorDeclarationId, field: &str, error: MagError) -> MagError {
    let detail = match &error {
        MagError::Type(message) => message.clone(),
        other => other.to_string(),
    };
    MagError::Type(format!(
        "field {field} of constructor {}.{}: {detail}",
        constructor.owner, constructor.name
    ))
}

fn payload_arity_error(
    constructor: &ConstructorDeclarationId,
    payload_type: &MagType,
    got: usize,
) -> MagError {
    MagError::Type(format!(
        "constructor {}.{} takes a payload of type {payload_type}, got {got} arguments",
        constructor.owner, constructor.name
    ))
}

/// The fields a construction fills, each paired with its declared type.
type ConstructorFields<'a> = Vec<(String, &'a Expr, MagType)>;

/// Field names of a constructor declared with an inline record payload
/// (`C {a: A, b: B}`), in declared order. Such a payload type is private to
/// its constructor, so positional arguments can only mean its fields.
fn inline_field_order(
    env: &Env,
    constructor: &ConstructorDeclarationId,
    payload_type: &MagType,
) -> Option<Vec<String>> {
    let MagType::Named(name, _) = payload_type else {
        return None;
    };
    if crate::env::inline_payload_name(&constructor.owner, &constructor.name).as_ref() != Some(name)
    {
        return None;
    }
    match env.type_decl(name)?.body {
        TypeDeclBody::Fields(fields) => Some(fields.declared_order),
        _ => None,
    }
}

/// Shapes constructor arguments into the fields of a record payload, or
/// `None` when the arguments are the payload itself.
fn constructor_fields<'a>(
    env: &Env,
    constructor: &ConstructorDeclarationId,
    payload_type: &MagType,
    arguments: ConstructorPayload<'a>,
) -> Result<Option<ConstructorFields<'a>>, MagError> {
    let fields = match arguments {
        ConstructorPayload::Named(fields) => fields,
        ConstructorPayload::Bare => return Ok(None),
        ConstructorPayload::Positional(values) => {
            let Some(order) = inline_field_order(env, constructor, payload_type) else {
                return Ok(None);
            };
            if order.len() != values.len() {
                return Err(MagError::Type(format!(
                    "constructor {}.{} takes {} fields ({}), got {} arguments",
                    constructor.owner,
                    constructor.name,
                    order.len(),
                    order.join(", "),
                    values.len()
                )));
            }
            let types = named_field_types(env, payload_type).unwrap_or_default();
            // Positional arguments fill the fields in declared order.
            return order
                .into_iter()
                .zip(values)
                .map(|(name, value)| {
                    let ty = types.get(&name).cloned().ok_or_else(|| {
                        MagError::Type(format!(
                            "constructor {}.{} has no declared type for field {name}",
                            constructor.owner, constructor.name
                        ))
                    })?;
                    Ok((name, value, ty))
                })
                .collect::<Result<Vec<_>, MagError>>()
                .map(Some);
        }
    };
    let expected_fields = named_field_types(env, payload_type).ok_or_else(|| {
        MagError::Type(format!(
            "constructor {}.{} takes a payload of type {payload_type}, not named fields",
            constructor.owner, constructor.name
        ))
    })?;
    let authored_names = fields.iter().map(|(name, _)| name).collect::<HashSet<_>>();
    let expected_names = expected_fields.keys().collect::<HashSet<_>>();
    if authored_names != expected_names || authored_names.len() != fields.len() {
        return Err(MagError::Type(format!(
            "constructor fields must exactly match {payload_type}"
        )));
    }
    Ok(Some(
        fields
            .iter()
            .map(|(name, value)| (name.clone(), value, expected_fields[name].clone()))
            .collect(),
    ))
}

fn infer_construct(
    env: &Env,
    locals: &[CheckedScope],
    owner: ConstructionOwner,
    constructor: &str,
    arguments: ConstructorPayload<'_>,
) -> Result<MagType, InferError> {
    let resolved = constructor_payload(env, &owner.ty, constructor)?;
    resolved.check_spelling(arguments)?;
    let (constructor, payload_type) = (resolved.id, resolved.payload);
    let bindable = owner.bindable();
    let mut substitution = HashMap::new();
    if let Some(fields) = constructor_fields(env, &constructor, &payload_type, arguments)? {
        for (name, value, declared) in &fields {
            let actual = infer(env, locals, value)?;
            unify_payload(env, &actual, declared, &mut substitution, &bindable)
                .map_err(|error| field_error(&constructor, name, error))?;
        }
        return Ok(owner.resolved(&substitution));
    }
    match arguments {
        ConstructorPayload::Named(_) | ConstructorPayload::Bare => {}
        ConstructorPayload::Positional([]) => {
            return Err(payload_arity_error(&constructor, &payload_type, 0).into());
        }
        ConstructorPayload::Positional([value]) => {
            unify_payload(
                env,
                &infer(env, locals, value)?,
                &payload_type,
                &mut substitution,
                &bindable,
            )?;
        }
        ConstructorPayload::Positional(values) => {
            if !matches!(payload_type, MagType::Product(_)) {
                return Err(payload_arity_error(&constructor, &payload_type, values.len()).into());
            }
            let actual = MagType::Product(
                values
                    .iter()
                    .map(|value| infer(env, locals, value))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            unify_payload(env, &actual, &payload_type, &mut substitution, &bindable)?;
        }
    }
    // This pass has no expected type, so an argument the payload leaves open
    // stays an inference variable; the checking pass gives the final verdict.
    Ok(owner.resolved(&substitution))
}

fn infer_match(
    env: &Env,
    locals: &[CheckedScope],
    value: &Expr,
    arms: &[crate::authored::MatchArm],
) -> Result<MagType, InferError> {
    let owner = infer(env, locals, value)?;
    let constructors = adt_constructors(env, &owner)?;
    let mut seen = HashSet::new();
    let mut result = None;
    for arm in arms {
        let resolved_pattern_owner = if let Some(pattern_owner) = arm.pattern.owner() {
            let vars = local_type_variables(locals);
            Some(resolve_type(env, &Type::Name(pattern_owner), &vars)?)
        } else {
            None
        };
        let constructor_name =
            match_constructor_name(&owner, resolved_pattern_owner.as_ref(), &arm.pattern)?;
        let declared = instantiated_constructor(env, &owner, constructor_name)?;
        check_pattern_spelling(&declared, arm.binding.as_deref())?;
        let (constructor, payload_type) = (declared.id, declared.payload);
        if !seen.insert(constructor.clone()) {
            return Err(MagError::Type(format!("duplicate match arm for {}", arm.pattern)).into());
        }
        let mut arm_locals = locals.to_vec();
        if let Some(binding) = &arm.binding {
            if local_candidates(locals, binding)
                .iter()
                .any(|candidate| candidate.ty == payload_type)
            {
                return Err(MagError::Type(format!(
                    "duplicate visible overload {binding}: {payload_type}"
                ))
                .into());
            }
            arm_locals.push(Arc::new(HashMap::from([(
                binding.clone(),
                vec![CheckedCandidate {
                    // Inference reads types only; the checking pass allocates
                    // the binding.
                    id: BindingId(u64::MAX),
                    ty: payload_type,
                    generic_binders: vec![],
                    parameter_names: None,
                    contributes_type_vars: false,
                }],
            )])));
        }
        let body_type = infer(env, &arm_locals, &arm.body)?;
        if result.as_ref() == Some(&MagType::Never) && body_type != MagType::Never {
            result = Some(body_type);
        } else if let Some(current) = &result {
            let shape = common_shape(env, &body_type, current).map_err(|_| {
                MagError::Type(format!(
                    "match arms must return one compatible type, got {current} and {body_type}"
                ))
            })?;
            result = Some(shape);
        } else {
            result = Some(body_type);
        }
    }
    ensure_adt_exhaustive(&constructors, &seen)?;
    Ok(result.unwrap_or(MagType::Unit))
}

fn require_equality_admissible(env: &Env, ty: &MagType) -> Result<(), MagError> {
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
            let substitution = declaration
                .params
                .iter()
                .cloned()
                .zip(arguments.iter().cloned())
                .collect::<HashMap<_, _>>();
            let result = match declaration.body {
                TypeDeclBody::Fields(crate::checked::FieldTypes { types: fields, .. }) => {
                    fields.values().try_for_each(|field| {
                        equality_admissible_in(
                            env,
                            &substitute(field, &substitution),
                            variables,
                            visiting,
                        )
                    })
                }
                TypeDeclBody::TransparentAlias(body) | TypeDeclBody::Alias(body) => {
                    equality_admissible_in(
                        env,
                        &substitute(&body, &substitution),
                        variables,
                        visiting,
                    )
                }
                TypeDeclBody::Adt(constructors) => {
                    constructors.iter().try_for_each(|constructor| {
                        equality_admissible_in(
                            env,
                            &substitute(&constructor.payload, &substitution),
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
        MagType::Artifact
        | MagType::TypeDescriptor
        | MagType::TypeSchema
        | MagType::SemanticTypeId
        | MagType::PackedValue
        | MagType::HostInputs
        | MagType::TypeTag(_) => Err(format!("type {ty} does not support equality")),
    }
}

fn validate_equality_requirements(
    env: &Env,
    requirements: &[MagType],
    substitution: &HashMap<String, MagType>,
) -> Result<(), MagError> {
    for requirement in requirements {
        require_equality_admissible(env, &substitute(requirement, substitution))?;
    }
    Ok(())
}

/// The result type of a builtin call, from the types of its arguments.
fn infer_builtin<E: From<MagError>>(
    env: &Env,
    name: &str,
    args: &[Expr],
    argument: impl Fn(usize) -> Result<MagType, E>,
) -> Result<MagType, E> {
    let exact = |expected| {
        if args.len() == expected {
            Ok(())
        } else {
            Err(MagError::Type(format!(
                "{name} expects {expected} arguments, got {}",
                args.len()
            )))
        }
    };
    match name {
        "__map_empty" => {
            if !(1..=2).contains(&args.len()) {
                return Err(MagError::Type(format!(
                    "__map_empty expects 1-2 arguments, got {}",
                    args.len()
                ))
                .into());
            }
            let key = match argument(0)? {
                MagType::TypeTag(key) => *key,
                actual => {
                    return Err(MagError::Type(format!(
                        "__map_empty expects TypeTag keys, got {actual}"
                    ))
                    .into())
                }
            };
            require_equality_admissible(env, &key)?;
            let value = if args.len() > 1 {
                match argument(1)? {
                    MagType::TypeTag(value) => *value,
                    actual => {
                        return Err(MagError::Type(format!(
                            "__map_empty expects TypeTag values, got {actual}"
                        ))
                        .into())
                    }
                }
            } else {
                MagType::Var("\0builtin.value".into())
            };
            Ok(MagType::Map(Box::new(key), Box::new(value)))
        }
        "__map_insert" | "__map_put" | "__map_get_or" | "__map_get" | "__map_contains" => {
            exact(
                if matches!(name, "__map_insert" | "__map_put" | "__map_get_or") {
                    3
                } else {
                    2
                },
            )?;
            let target = argument(0)?;
            let MagType::Map(key, value) = target else {
                return Err(MagError::Type(format!("{name} expects Map, got {target}")).into());
            };
            require_equality_admissible(env, &key)?;
            let actual_key = argument(1)?;
            compatible(env, &actual_key, &key, &mut HashMap::new()).map_err(MagError::Type)?;
            if matches!(name, "__map_insert" | "__map_put" | "__map_get_or") {
                let actual_value = argument(2)?;
                compatible(env, &actual_value, &value, &mut HashMap::new())
                    .map_err(MagError::Type)?;
                if name == "__map_get_or" {
                    Ok(*value)
                } else {
                    Ok(MagType::Map(key, value))
                }
            } else if name == "__map_get" {
                Ok(*value)
            } else {
                Ok(MagType::Bool)
            }
        }
        "__map_union_left" => {
            exact(2)?;
            let left = argument(0)?;
            let right = argument(1)?;
            compatible(env, &right, &left, &mut HashMap::new()).map_err(MagError::Type)?;
            let MagType::Map(key, value) = left else {
                return Err(
                    MagError::Type(format!("__map_union_left expects Map, got {left}")).into(),
                );
            };
            require_equality_admissible(env, &key)?;
            Ok(MagType::Map(key, value))
        }
        "__map_count" => {
            exact(1)?;
            match argument(0)? {
                MagType::Map(key, _) => {
                    require_equality_admissible(env, &key)?;
                    Ok(MagType::Int)
                }
                actual => {
                    Err(MagError::Type(format!("__map_count expects Map, got {actual}")).into())
                }
            }
        }
        "__set_empty" => {
            exact(1)?;
            let item = match argument(0)? {
                MagType::TypeTag(item) => *item,
                actual => {
                    return Err(MagError::Type(format!(
                        "__set_empty expects TypeTag, got {actual}"
                    ))
                    .into())
                }
            };
            require_equality_admissible(env, &item)?;
            Ok(MagType::Set(Box::new(item)))
        }
        "__set_insert" | "__set_contains" => {
            exact(2)?;
            let target = argument(0)?;
            let MagType::Set(item) = target else {
                return Err(MagError::Type(format!("{name} expects Set, got {target}")).into());
            };
            require_equality_admissible(env, &item)?;
            let actual = argument(1)?;
            compatible(env, &actual, &item, &mut HashMap::new()).map_err(MagError::Type)?;
            if name == "__set_insert" {
                Ok(MagType::Set(item))
            } else {
                Ok(MagType::Bool)
            }
        }
        "__set_count" => {
            exact(1)?;
            match argument(0)? {
                MagType::Set(item) => {
                    require_equality_admissible(env, &item)?;
                    Ok(MagType::Int)
                }
                actual => {
                    Err(MagError::Type(format!("__set_count expects Set, got {actual}")).into())
                }
            }
        }
        "get" => {
            exact(2)?;
            let target = argument(0)?;
            if target != MagType::JsonValue {
                let hint = match (named_field_types(env, &target), &args[1]) {
                    (Some(_), Expr::Str(field)) => format!("; write value.{field}"),
                    (Some(_), _) => "; write value.field".into(),
                    (None, _) => String::new(),
                };
                return Err(MagError::Type(format!(
                    "get reads a key of a JSON value, got {}{hint}",
                    written_type(&target)
                ))
                .into());
            }
            let key_type = argument(1)?;
            compatible(env, &key_type, &MagType::String, &mut HashMap::new())
                .map_err(MagError::Type)?;
            Ok(MagType::JsonValue)
        }
        "assoc" => {
            exact(3)?;
            let target = argument(0)?;
            if matches!(target, MagType::Map(_, _)) {
                return Err(MagError::Type("assoc expects a record".into()).into());
            }
            let key_type = argument(1)?;
            compatible(env, &key_type, &MagType::String, &mut HashMap::new())
                .map_err(MagError::Type)?;
            let key = match &args[1] {
                Expr::Str(s) => Some(s.as_str()),
                _ => None,
            };
            let expected = field_type(env, &target, key)
                .ok_or_else(|| MagError::Type(format!("cannot assoc {:?} into {target}", key)))?;
            let value = argument(2)?;
            compatible(env, &value, &expected, &mut HashMap::new()).map_err(MagError::Type)?;
            Ok(target)
        }
        "count" => {
            exact(1)?;
            let actual = argument(0)?;
            if matches!(actual, MagType::List(_) | MagType::String)
                || named_field_types(env, &actual).is_some()
            {
                Ok(MagType::Int)
            } else {
                Err(MagError::Type(format!("count expects a collection, got {actual}")).into())
            }
        }
        "=" => {
            exact(2)?;
            let left = argument(0)?;
            let right = argument(1)?;
            compatible(env, &left, &right, &mut HashMap::new()).map_err(MagError::Type)?;
            require_equality_admissible(env, &left)?;
            require_equality_admissible(env, &right)?;
            Ok(MagType::Bool)
        }
        "not" => {
            exact(1)?;
            let actual = argument(0)?;
            compatible(env, &actual, &MagType::Bool, &mut HashMap::new())
                .map_err(MagError::Type)?;
            Ok(MagType::Bool)
        }
        "int_mul" | "int_gt" => {
            exact(2)?;
            for index in 0..args.len() {
                let actual = argument(index)?;
                compatible(env, &actual, &MagType::Int, &mut HashMap::new())
                    .map_err(MagError::Type)?;
            }
            if name == "int_mul" {
                Ok(MagType::Int)
            } else {
                Ok(MagType::Bool)
            }
        }
        "host_input" => {
            exact(2)?;
            let key = argument(0)?;
            compatible(env, &key, &MagType::String, &mut HashMap::new()).map_err(MagError::Type)?;
            match argument(1)? {
                MagType::TypeTag(expected) => Ok(*expected),
                actual => {
                    Err(MagError::Type(format!("host_input expects TypeTag, got {actual}")).into())
                }
            }
        }
        "type_evidence" => {
            exact(1)?;
            match argument(0)? {
                MagType::TypeTag(_) => Ok(MagType::TypeDescriptor),
                actual => Err(MagError::Type(format!(
                    "type_evidence expects TypeTag, got {actual}"
                ))
                .into()),
            }
        }
        "type_schema" => {
            exact(1)?;
            match argument(0)? {
                MagType::TypeTag(_) => Ok(MagType::TypeSchema),
                actual => {
                    Err(MagError::Type(format!("type_schema expects TypeTag, got {actual}")).into())
                }
            }
        }
        "type_constructor" => {
            exact(1)?;
            let descriptor = argument(0)?;
            compatible(
                env,
                &descriptor,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            Ok(MagType::String)
        }
        "adt_constructor_payload" => {
            exact(2)?;
            let descriptor = argument(0)?;
            compatible(
                env,
                &descriptor,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            let name = argument(1)?;
            compatible(env, &name, &MagType::String, &mut HashMap::new())
                .map_err(MagError::Type)?;
            Ok(MagType::TypeDescriptor)
        }
        "type_arguments" | "type_components" => {
            exact(1)?;
            let descriptor = argument(0)?;
            compatible(
                env,
                &descriptor,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            Ok(MagType::List(Box::new(MagType::TypeDescriptor)))
        }
        "list_type" => {
            exact(1)?;
            let descriptor = argument(0)?;
            compatible(
                env,
                &descriptor,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            Ok(MagType::TypeDescriptor)
        }
        "descriptor_schema" => {
            exact(1)?;
            let descriptor = argument(0)?;
            compatible(
                env,
                &descriptor,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            Ok(MagType::TypeSchema)
        }
        "type_id" => {
            exact(1)?;
            let descriptor = argument(0)?;
            compatible(
                env,
                &descriptor,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            Ok(MagType::SemanticTypeId)
        }
        "value_type_id" => {
            exact(2)?;
            let actual = argument(0)?;
            match argument(1)? {
                MagType::TypeTag(expected) => {
                    compatible(env, &expected, &actual, &mut HashMap::new())
                        .map_err(MagError::Type)?;
                }
                MagType::TypeDescriptor => {}
                _ => {
                    return Err(MagError::Type(
                        "value_type_id expects TypeTag or TypeDescriptor evidence".into(),
                    )
                    .into())
                }
            }
            Ok(MagType::SemanticTypeId)
        }
        "value_type_evidence" => {
            exact(2)?;
            let _ = argument(0)?;
            let evidence = argument(1)?;
            compatible(
                env,
                &evidence,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            Ok(MagType::TypeDescriptor)
        }
        "or" => {
            exact(2)?;
            let a = argument(0)?;
            let b = argument(1)?;
            compatible(env, &a, &b, &mut HashMap::new()).map_err(|_| {
                MagError::Type(format!(
                    "or operands must return one compatible type, got {a} and {b}"
                ))
            })?;
            Ok(b)
        }
        "str" => Ok(MagType::String),
        "canonical" => {
            exact(1)?;
            let _ = argument(0)?;
            Ok(MagType::String)
        }
        "function_name" => {
            exact(1)?;
            match argument(0)? {
                MagType::Function(_, _) => Ok(MagType::String),
                actual => Err(MagError::Type(format!(
                    "function_name expects a function, got {actual}"
                ))
                .into()),
            }
        }
        "conforms" => {
            exact(2)?;
            let _ = argument(0)?;
            let evidence = argument(1)?;
            compatible(
                env,
                &evidence,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            Ok(MagType::Bool)
        }
        "fail" => {
            exact(1)?;
            let _ = argument(0)?;
            Ok(MagType::Never)
        }
        "pack" => {
            exact(1)?;
            let _ = argument(0)?;
            Ok(MagType::PackedValue)
        }
        "packed_empty_record" => {
            exact(1)?;
            let value = argument(0)?;
            compatible(env, &value, &MagType::PackedValue, &mut HashMap::new())
                .map_err(MagError::Type)?;
            Ok(MagType::Bool)
        }
        "packed_path_strings" => {
            exact(3)?;
            let value = argument(0)?;
            compatible(env, &value, &MagType::PackedValue, &mut HashMap::new())
                .map_err(MagError::Type)?;
            let path = argument(1)?;
            compatible(
                env,
                &path,
                &MagType::List(Box::new(MagType::String)),
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            let list = argument(2)?;
            compatible(env, &list, &MagType::Bool, &mut HashMap::new()).map_err(MagError::Type)?;
            Ok(MagType::List(Box::new(MagType::String)))
        }
        "packed_record_has_only_key" | "packed_record_has_only_keys" | "packed_field_conforms" => {
            exact(if name == "packed_field_conforms" {
                3
            } else {
                2
            })?;
            let value = argument(0)?;
            compatible(env, &value, &MagType::PackedValue, &mut HashMap::new())
                .map_err(MagError::Type)?;
            let key = argument(1)?;
            let expected_key = if name == "packed_record_has_only_keys" {
                MagType::List(Box::new(MagType::String))
            } else {
                MagType::String
            };
            compatible(env, &key, &expected_key, &mut HashMap::new()).map_err(MagError::Type)?;
            if name == "packed_field_conforms" {
                let descriptor = argument(2)?;
                compatible(
                    env,
                    &descriptor,
                    &MagType::TypeDescriptor,
                    &mut HashMap::new(),
                )
                .map_err(MagError::Type)?;
            }
            Ok(MagType::Bool)
        }
        "descriptor_accepts"
        | "descriptor_accepts_value"
        | "descriptor_input_covered_by"
        | "descriptor_input_assignments"
        | "descriptor_output_covered_by" => {
            exact(2)?;
            let descriptor = argument(0)?;
            compatible(
                env,
                &descriptor,
                &MagType::TypeDescriptor,
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            let expected = if matches!(name, "descriptor_accepts" | "descriptor_accepts_value") {
                MagType::TypeDescriptor
            } else {
                MagType::List(Box::new(MagType::TypeDescriptor))
            };
            let value = argument(1)?;
            compatible(env, &value, &expected, &mut HashMap::new()).map_err(MagError::Type)?;
            if name == "descriptor_input_assignments" {
                Ok(MagType::List(Box::new(MagType::Int)))
            } else {
                Ok(MagType::Bool)
            }
        }
        "descriptor_table" => {
            exact(1)?;
            let descriptors = argument(0)?;
            compatible(
                env,
                &descriptors,
                &MagType::List(Box::new(MagType::TypeDescriptor)),
                &mut HashMap::new(),
            )
            .map_err(MagError::Type)?;
            Ok(MagType::Map(
                Box::new(MagType::String),
                Box::new(MagType::TypeDescriptor),
            ))
        }
        "read" => {
            if !(1..=2).contains(&args.len()) {
                return Err(MagError::Type(format!(
                    "read expects 1-2 arguments, got {}",
                    args.len()
                ))
                .into());
            }
            let path = argument(0)?;
            compatible(env, &path, &MagType::String, &mut HashMap::new())
                .map_err(MagError::Type)?;
            if args.len() == 2 {
                let _ = argument(1)?;
            }
            Ok(MagType::String)
        }
        "read_json" => {
            exact(1)?;
            let path = argument(0)?;
            compatible(env, &path, &MagType::String, &mut HashMap::new())
                .map_err(MagError::Type)?;
            Ok(MagType::JsonValue)
        }
        "artifact" => {
            exact(1)?;
            Ok(MagType::Artifact)
        }
        "strip_margin" => {
            exact(1)?;
            let value = argument(0)?;
            compatible(env, &value, &MagType::String, &mut HashMap::new())
                .map_err(MagError::Type)?;
            Ok(MagType::String)
        }
        "replace" => {
            exact(3)?;
            for index in 0..args.len() {
                let value = argument(index)?;
                compatible(env, &value, &MagType::String, &mut HashMap::new())
                    .map_err(MagError::Type)?;
            }
            Ok(MagType::String)
        }
        "concat" => {
            exact(2)?;
            let a = argument(0)?;
            let b = argument(1)?;
            compatible(env, &a, &b, &mut HashMap::new()).map_err(MagError::Type)?;
            Ok(a)
        }
        "remove_at" => {
            exact(2)?;
            let collection = argument(0)?;
            let index = argument(1)?;
            compatible(env, &index, &MagType::Int, &mut HashMap::new()).map_err(MagError::Type)?;
            match collection {
                MagType::List(_) => Ok(collection),
                actual => {
                    Err(MagError::Type(format!("remove_at expects List, got {actual}")).into())
                }
            }
        }
        "keys" => {
            exact(1)?;
            let actual = argument(0)?;
            // A JSON value may be an object; its keys are checked when the
            // program runs, like every other use of JSON data.
            if named_field_types(env, &actual).is_some() || actual == MagType::JsonValue {
                Ok(MagType::List(Box::new(MagType::String)))
            } else {
                Err(MagError::Type(format!("keys expects a named value, got {actual}")).into())
            }
        }
        "first" => {
            exact(1)?;
            match argument(0)? {
                MagType::List(item) => Ok(*item),
                actual => Err(MagError::Type(format!("first expects List, got {actual}")).into()),
            }
        }
        "map" | "filter" | "flat_map" | "sort_by" | "group_by" => {
            exact(2)?;
            let fun = argument(0)?;
            let collection = argument(1)?;
            let item = match collection {
                MagType::List(t) => *t,
                _ => return Err(MagError::Type(format!("{name} expects List")).into()),
            };
            let (params, result) = match fun {
                MagType::Function(p, r) => (p, r),
                _ => return Err(MagError::Type(format!("{name} expects function")).into()),
            };
            if params.len() != 1 {
                return Err(MagError::Type(format!("{name} callback expects 1 parameter")).into());
            }
            compatible(env, &item, &params[0], &mut HashMap::new()).map_err(MagError::Type)?;
            if name == "filter" {
                compatible(env, &result, &MagType::Bool, &mut HashMap::new())
                    .map_err(MagError::Type)?;
                Ok(MagType::List(Box::new(item)))
            } else if name == "sort_by" || name == "group_by" {
                compatible(env, &result, &MagType::String, &mut HashMap::new())
                    .map_err(MagError::Type)?;
                if name == "group_by" {
                    Ok(MagType::Map(
                        Box::new(MagType::String),
                        Box::new(MagType::List(Box::new(item))),
                    ))
                } else {
                    Ok(MagType::List(Box::new(item)))
                }
            } else if name == "flat_map" {
                match *result {
                    MagType::List(_) => Ok(*result),
                    actual => Err(MagError::Type(format!(
                        "flat_map callback must return List, got {actual}"
                    ))
                    .into()),
                }
            } else {
                Ok(MagType::List(result))
            }
        }
        "indexed_map" => {
            exact(2)?;
            let fun = argument(0)?;
            let collection = argument(1)?;
            let item = match collection {
                MagType::List(t) => *t,
                _ => return Err(MagError::Type("indexed_map expects List".into()).into()),
            };
            let (params, result) = match fun {
                MagType::Function(p, r) => (p, r),
                _ => return Err(MagError::Type("indexed_map expects function".into()).into()),
            };
            if params.len() != 2 {
                return Err(
                    MagError::Type("indexed_map callback expects 2 parameters".into()).into(),
                );
            }
            compatible(env, &MagType::Int, &params[0], &mut HashMap::new())
                .map_err(MagError::Type)?;
            compatible(env, &item, &params[1], &mut HashMap::new()).map_err(MagError::Type)?;
            Ok(MagType::List(result))
        }
        "fold" => {
            exact(3)?;
            let fun = argument(0)?;
            let init = argument(1)?;
            let collection = argument(2)?;
            let item = match collection {
                MagType::List(t) => *t,
                _ => return Err(MagError::Type("fold expects List".into()).into()),
            };
            let (params, result) = match fun {
                MagType::Function(p, r) => (p, r),
                _ => return Err(MagError::Type("fold expects function".into()).into()),
            };
            if params.len() != 2 {
                return Err(MagError::Type("fold callback expects 2 parameters".into()).into());
            }
            compatible(env, &init, &params[0], &mut HashMap::new()).map_err(MagError::Type)?;
            compatible(env, &item, &params[1], &mut HashMap::new()).map_err(MagError::Type)?;
            compatible(env, &result, &params[0], &mut HashMap::new()).map_err(MagError::Type)?;
            Ok(*result)
        }
        _ => Err(MagError::Type(format!("no type rule for builtin {name}")).into()),
    }
}

#[derive(Clone)]
struct CheckedCandidate {
    id: BindingId,
    ty: MagType,
    generic_binders: Vec<String>,
    parameter_names: Option<Vec<String>>,
    contributes_type_vars: bool,
}

/// Every nested function, block and match arm holds the scopes around it, so
/// they are shared rather than copied.
type CheckedScope = Arc<HashMap<String, Vec<CheckedCandidate>>>;
const TYPE_BINDER_SCOPE_KEY: &str = "\0type-binders";

pub(crate) const BUILTIN_NAMES: &[&str] = &[
    "__map_empty",
    "__map_insert",
    "__map_put",
    "__map_get",
    "__map_get_or",
    "__map_contains",
    "__map_count",
    "__map_union_left",
    "__set_empty",
    "__set_insert",
    "__set_contains",
    "__set_count",
    "str",
    "strip_margin",
    "replace",
    "map",
    "group_by",
    "indexed_map",
    "filter",
    "flat_map",
    "fold",
    "concat",
    "get",
    "assoc",
    "keys",
    "count",
    "first",
    "canonical",
    "function_name",
    "sort_by",
    "remove_at",
    "conforms",
    "or",
    "not",
    "int_mul",
    "int_gt",
    "=",
    "fail",
    "type_evidence",
    "read",
    "read_json",
    "artifact",
    "type_schema",
    "type_constructor",
    "adt_constructor_payload",
    "type_arguments",
    "type_components",
    "list_type",
    "descriptor_schema",
    "type_id",
    "value_type_id",
    "value_type_evidence",
    "pack",
    "packed_empty_record",
    "packed_path_strings",
    "packed_record_has_only_key",
    "packed_record_has_only_keys",
    "packed_field_conforms",
    "descriptor_accepts",
    "descriptor_accepts_value",
    "descriptor_input_covered_by",
    "descriptor_input_assignments",
    "descriptor_output_covered_by",
    "descriptor_table",
    "host_input",
];

fn builtin_overload_types(name: &str, candidate: Option<&MagType>) -> Vec<MagType> {
    let var = |name: &str| MagType::Var(format!("\0builtin.{name}"));
    let function =
        |params: Vec<MagType>, result: MagType| MagType::Function(params, Box::new(result));
    let list = |item: MagType| MagType::List(Box::new(item));
    let set = |item: MagType| MagType::Set(Box::new(item));
    let map = |key: MagType, value: MagType| MagType::Map(Box::new(key), Box::new(value));
    let tag = |value: MagType| MagType::TypeTag(Box::new(value));
    let descriptor = MagType::TypeDescriptor;
    let packed = MagType::PackedValue;
    let mut signatures = match name {
        "__map_empty" => vec![
            function(vec![tag(var("key"))], map(var("key"), var("value"))),
            function(
                vec![tag(var("key")), tag(var("value"))],
                map(var("key"), var("value")),
            ),
        ],
        "__map_insert" => vec![function(
            vec![map(var("key"), var("value")), var("key"), var("value")],
            map(var("key"), var("value")),
        )],
        "__map_put" => vec![function(
            vec![map(var("key"), var("value")), var("key"), var("value")],
            map(var("key"), var("value")),
        )],
        "__map_get_or" => vec![function(
            vec![map(var("key"), var("value")), var("key"), var("value")],
            var("value"),
        )],
        "__map_get" => vec![function(
            vec![map(var("key"), var("value")), var("key")],
            var("value"),
        )],
        "__map_contains" => vec![function(
            vec![map(var("key"), var("value")), var("key")],
            MagType::Bool,
        )],
        "__map_count" => vec![function(vec![map(var("key"), var("value"))], MagType::Int)],
        "__map_union_left" => vec![function(
            vec![map(var("key"), var("value")), map(var("key"), var("value"))],
            map(var("key"), var("value")),
        )],
        "__set_empty" => vec![function(vec![tag(var("item"))], set(var("item")))],
        "__set_insert" => vec![function(
            vec![set(var("item")), var("item")],
            set(var("item")),
        )],
        "__set_contains" => vec![function(vec![set(var("item")), var("item")], MagType::Bool)],
        "__set_count" => vec![function(vec![set(var("item"))], MagType::Int)],
        "str" => candidate
            .and_then(|candidate| match candidate {
                MagType::Function(params, _) => {
                    Some(vec![function(params.clone(), MagType::String)])
                }
                _ => None,
            })
            .unwrap_or_default(),
        "strip_margin" => vec![function(vec![MagType::String], MagType::String)],
        "replace" => vec![function(
            vec![MagType::String, MagType::String, MagType::String],
            MagType::String,
        )],
        "count" => vec![
            function(vec![list(var("item"))], MagType::Int),
            function(vec![MagType::String], MagType::Int),
        ],
        "first" => vec![function(vec![list(var("item"))], var("item"))],
        "remove_at" => vec![function(
            vec![list(var("item")), MagType::Int],
            list(var("item")),
        )],
        "concat" => vec![
            function(
                vec![list(var("item")), list(var("item"))],
                list(var("item")),
            ),
            function(vec![MagType::String, MagType::String], MagType::String),
        ],
        "not" => vec![function(vec![MagType::Bool], MagType::Bool)],
        "int_mul" => vec![function(vec![MagType::Int, MagType::Int], MagType::Int)],
        "int_gt" => vec![function(vec![MagType::Int, MagType::Int], MagType::Bool)],
        "=" => vec![function(vec![var("value"), var("value")], MagType::Bool)],
        "host_input" => vec![function(
            vec![MagType::String, tag(var("value"))],
            var("value"),
        )],
        "type_evidence" => vec![function(vec![tag(var("value"))], descriptor)],
        "type_schema" => vec![function(vec![tag(var("value"))], MagType::TypeSchema)],
        "type_constructor" => vec![function(vec![descriptor.clone()], MagType::String)],
        "adt_constructor_payload" => vec![function(
            vec![descriptor.clone(), MagType::String],
            descriptor,
        )],
        "type_arguments" | "type_components" => {
            vec![function(vec![descriptor], list(MagType::TypeDescriptor))]
        }
        "list_type" => vec![function(vec![descriptor], MagType::TypeDescriptor)],
        "descriptor_schema" => vec![function(vec![descriptor], MagType::TypeSchema)],
        "type_id" => vec![function(vec![descriptor], MagType::SemanticTypeId)],
        "value_type_id" => vec![
            function(
                vec![var("value"), tag(var("value"))],
                MagType::SemanticTypeId,
            ),
            function(
                vec![var("value"), descriptor.clone()],
                MagType::SemanticTypeId,
            ),
        ],
        "value_type_evidence" => vec![function(
            vec![var("value"), descriptor.clone()],
            descriptor.clone(),
        )],
        "canonical" => vec![function(vec![var("value")], MagType::String)],
        "function_name" => vec![function(
            vec![function(vec![var("input")], var("output"))],
            MagType::String,
        )],
        "conforms" => vec![function(vec![var("value"), descriptor], MagType::Bool)],
        "fail" => vec![function(vec![var("value")], MagType::Never)],
        "pack" => vec![function(vec![var("value")], packed.clone())],
        "packed_empty_record" => vec![function(vec![packed.clone()], MagType::Bool)],
        "packed_path_strings" => vec![function(
            vec![packed.clone(), list(MagType::String), MagType::Bool],
            list(MagType::String),
        )],
        "packed_record_has_only_key" => vec![function(
            vec![packed.clone(), MagType::String],
            MagType::Bool,
        )],
        "packed_record_has_only_keys" => vec![function(
            vec![packed.clone(), list(MagType::String)],
            MagType::Bool,
        )],
        "packed_field_conforms" => vec![function(
            vec![packed, MagType::String, descriptor],
            MagType::Bool,
        )],
        "descriptor_accepts" | "descriptor_accepts_value" => vec![function(
            vec![descriptor.clone(), descriptor.clone()],
            MagType::Bool,
        )],
        "descriptor_input_covered_by" | "descriptor_output_covered_by" => vec![function(
            vec![descriptor.clone(), list(descriptor.clone())],
            MagType::Bool,
        )],
        "descriptor_input_assignments" => vec![function(
            vec![descriptor.clone(), list(descriptor.clone())],
            list(MagType::Int),
        )],
        "descriptor_table" => vec![function(
            vec![list(descriptor.clone())],
            map(MagType::String, descriptor.clone()),
        )],
        "read" => vec![
            function(vec![MagType::String], MagType::String),
            function(vec![MagType::String, var("fallback")], MagType::String),
        ],
        "read_json" => vec![function(vec![MagType::String], MagType::JsonValue)],
        "artifact" => vec![function(vec![var("value")], MagType::Artifact)],
        "or" => vec![function(vec![var("value"), var("value")], var("value"))],
        "keys" => vec![function(vec![var("named")], list(MagType::String))],
        "get" => vec![function(
            vec![MagType::JsonValue, MagType::String],
            MagType::JsonValue,
        )],
        "assoc" => vec![function(
            vec![var("named"), MagType::String, var("field")],
            var("named"),
        )],
        "map" => vec![function(
            vec![
                function(vec![var("item")], var("result")),
                list(var("item")),
            ],
            list(var("result")),
        )],
        "group_by" => vec![function(
            vec![
                function(vec![var("item")], MagType::String),
                list(var("item")),
            ],
            map(MagType::String, list(var("item"))),
        )],
        "filter" => vec![function(
            vec![
                function(vec![var("item")], MagType::Bool),
                list(var("item")),
            ],
            list(var("item")),
        )],
        "flat_map" => vec![function(
            vec![
                function(vec![var("item")], list(var("result"))),
                list(var("item")),
            ],
            list(var("result")),
        )],
        "sort_by" => vec![function(
            vec![
                function(vec![var("item")], MagType::String),
                list(var("item")),
            ],
            list(var("item")),
        )],
        "indexed_map" => vec![function(
            vec![
                function(vec![MagType::Int, var("item")], var("result")),
                list(var("item")),
            ],
            list(var("result")),
        )],
        "fold" => vec![function(
            vec![
                function(vec![var("state"), var("item")], var("state")),
                var("state"),
                list(var("item")),
            ],
            var("state"),
        )],
        _ => Vec::new(),
    };
    if let Some(MagType::Function(params, _)) = candidate {
        if name == "or" && params.len() == 2 && params[0] == params[1] {
            signatures.push(function(params.clone(), params[0].clone()));
        }
    }
    signatures
}

fn collides_with_builtin(env: &Env, name: &str, candidate: &MagType) -> bool {
    builtin_overload_types(name, Some(candidate))
        .iter()
        .any(|builtin| {
            let bindable = internal_type_variables(builtin);
            compatible_with_bindable(env, candidate, builtin, &mut HashMap::new(), &bindable)
                .is_ok()
        })
}

// A function's constraints must survive value transport (records, conditionals,
// returned callbacks), not only a direct call through its original name.
fn check_equality_specialization(
    env: &Env,
    expression: &CheckedExpr,
    expected: &MagType,
    outer: &HashMap<String, MagType>,
) -> Result<(), MagError> {
    let mut substitutions = outer.clone();
    let original = substitute(&expression.ty, outer);
    let expected = substitute(expected, outer);
    let mut bindable = HashSet::new();
    collect_vars(&original, &mut bindable);
    // This mapping is local evidence propagation; ordinary checking has already
    // established compatibility and owns diagnostics for mismatched types.
    let _ = compatible_with_bindable(env, &expected, &original, &mut substitutions, &bindable);
    let resolved = substitute(&expression.ty, &substitutions);
    match &expression.kind {
        CheckedExprKind::BindingRef(id) => {
            for requirement in resolved_binding_requirements(env, *id, &resolved) {
                require_equality_admissible(env, &substitute(&requirement, &substitutions))?;
            }
        }
        CheckedExprKind::Function(function) => {
            for parameter in &function.equality_params {
                require_equality_admissible(
                    env,
                    &substitute(&MagType::Var(parameter.clone()), &substitutions),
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
            let signature = substitute(&callee.ty, &substitutions);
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
        CheckedExprKind::Field { value, .. } => {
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

fn collect_called_bindings(expression: &CheckedExpr, calls: &mut Vec<(BindingId, MagType)>) {
    match &expression.kind {
        CheckedExprKind::Call { callee, args, .. } => {
            if let CheckedExprKind::BindingRef(id) = callee.kind {
                calls.push((id, callee.ty.clone()));
            }
            collect_called_bindings(callee, calls);
            for argument in args {
                collect_called_bindings(argument, calls);
            }
        }
        CheckedExprKind::Vector(items) => {
            for item in items {
                collect_called_bindings(item, calls);
            }
        }
        CheckedExprKind::Fields(fields) => {
            for (_, value) in fields {
                collect_called_bindings(value, calls);
            }
        }
        CheckedExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_called_bindings(condition, calls);
            collect_called_bindings(then_branch, calls);
            collect_called_bindings(else_branch, calls);
        }
        CheckedExprKind::Construct { payload, .. }
        | CheckedExprKind::Field { value: payload, .. }
        | CheckedExprKind::Ascribe { value: payload, .. } => {
            collect_called_bindings(payload, calls);
        }
        CheckedExprKind::Match { value, arms } => {
            collect_called_bindings(value, calls);
            for arm in arms {
                collect_called_bindings(&arm.body, calls);
            }
        }
        CheckedExprKind::Function(function) => {
            collect_called_bindings_in_block(&function.body, calls)
        }
        CheckedExprKind::Unit
        | CheckedExprKind::Str(_)
        | CheckedExprKind::Int(_)
        | CheckedExprKind::Float(_)
        | CheckedExprKind::Bool(_)
        | CheckedExprKind::BindingRef(_)
        | CheckedExprKind::TypeTag(_) => {}
    }
}

fn collect_called_bindings_in_block(block: &CheckedBlock, calls: &mut Vec<(BindingId, MagType)>) {
    for binding in &block.bindings {
        collect_called_bindings(&binding.initializer, calls);
    }
    for expression in &block.expressions {
        collect_called_bindings(expression, calls);
    }
}

fn resolved_binding_requirements(env: &Env, id: BindingId, resolved: &MagType) -> Vec<MagType> {
    let mut requirements = env.equality_requirements(id);
    if requirements.is_empty() {
        if let Ok(Value::Fn(function)) = env.ready_binding(id) {
            requirements = function
                .equality_params
                .iter()
                .cloned()
                .map(MagType::Var)
                .collect();
        }
    }
    if requirements.is_empty() {
        return requirements;
    }
    let Some(original) = env.binding_metadata(id).and_then(|metadata| metadata.ty) else {
        return requirements;
    };
    let mut variables = HashSet::new();
    collect_vars(&original, &mut variables);
    let mut substitution = HashMap::new();
    if compatible_with_bindable(env, resolved, &original, &mut substitution, &variables).is_err() {
        return requirements;
    }
    requirements
        .iter()
        .map(|requirement| substitute(requirement, &substitution))
        .collect()
}

fn finalize_block_equality_requirements(
    env: &Env,
    bindings: &mut [CheckedBinding],
) -> Result<(), MagError> {
    let mut changed = true;
    while changed {
        changed = false;
        for binding in bindings.iter() {
            let CheckedExprKind::Function(function) = &binding.initializer.kind else {
                let (_, variables) = with_equality_obligation_scope(|| {
                    check_equality_specialization(
                        env,
                        &binding.initializer,
                        &binding.ty,
                        &HashMap::new(),
                    )
                })?;
                let mut requirements = variables.into_iter().map(MagType::Var).collect::<Vec<_>>();
                requirements.sort_by_key(ToString::to_string);
                if requirements != env.equality_requirements(binding.id) {
                    env.set_equality_requirements(binding.id, requirements);
                    changed = true;
                }
                continue;
            };
            let mut required = env
                .equality_requirements(binding.id)
                .into_iter()
                .collect::<HashSet<_>>();
            let (_, variables) = with_equality_obligation_scope(|| {
                check_equality_specialization(
                    env,
                    &binding.initializer,
                    &binding.ty,
                    &HashMap::new(),
                )
            })?;
            required.extend(
                variables
                    .into_iter()
                    .filter(|name| function.type_params.contains(name))
                    .map(MagType::Var),
            );
            let mut calls = Vec::new();
            collect_called_bindings_in_block(&function.body, &mut calls);
            for (callee, resolved) in calls {
                for requirement in resolved_binding_requirements(env, callee, &resolved) {
                    let mut variables = HashSet::new();
                    equality_admissible_in(env, &requirement, &mut variables, &mut HashSet::new())
                        .map_err(MagError::Type)?;
                    required.extend(variables.into_iter().map(MagType::Var));
                }
            }
            let mut required = required.into_iter().collect::<Vec<_>>();
            required.sort_by_key(ToString::to_string);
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

/// Resolves a source block into typed expressions whose authored references
/// point at stable binding identities. Evaluation never has to repeat name or
/// overload resolution.
pub fn compile_block(env: &Env, expressions: &[BlockItem]) -> Result<CheckedBlock, MagError> {
    compile_block_in(env, &[], expressions, None, false)
}

/// `declared` says that `result_expected` is the declared type of a function. A
/// mismatch is then reported by the caller, as what the function returns.
fn compile_block_in(
    env: &Env,
    outer: &[CheckedScope],
    expressions: &[BlockItem],
    result_expected: Option<&MagType>,
    declared: bool,
) -> Result<CheckedBlock, MagError> {
    let allocated = expressions
        .iter()
        .filter_map(direct_let)
        .map(|(name, initializer)| (name, initializer, env.allocate_binding_id(name, None)))
        .collect::<Vec<_>>();
    let declared_names = allocated
        .iter()
        .map(|(name, _, _)| *name)
        .collect::<HashSet<_>>();

    let mut current = CheckedScope::default();
    let scoped_type_vars = visible_type_variables(outer);
    let mut pending = Vec::new();
    for (name, initializer, id) in &allocated {
        if let Expr::Function(function) = initializer {
            let ty = infer_fn_signature_scoped(env, &scoped_type_vars, function)?;
            insert_checked_candidate(
                env,
                outer,
                &mut current,
                name,
                CheckedCandidate {
                    id: *id,
                    ty,
                    generic_binders: function.type_params.clone(),
                    parameter_names: function_parameter_names(initializer),
                    contributes_type_vars: false,
                },
            )?;
        } else {
            pending.push((*name, *initializer, *id));
        }
    }

    // Strict initializers are inferred as a dependency fixpoint. Function
    // bodies are intentionally not visited here: their signatures provide the
    // complete peer inventory before any body is checked.
    let mut lambda_dependent = Vec::new();
    let mut checked_early = HashMap::new();
    while !pending.is_empty() || !lambda_dependent.is_empty() {
        let mut next = Vec::new();
        let mut progressed = false;
        for (name, initializer, id) in pending {
            let mut types = outer.to_vec();
            types.push(current.clone());
            let inferred = if let Expr::Name(source) = initializer {
                let candidates = visible_candidates(env, outer, &current, source);
                match candidates.as_slice() {
                    [candidate] if !candidate.generic_binders.is_empty() => {
                        Ok(instantiate_candidate(candidate, Instance::fresh()).0)
                    }
                    _ => infer(env, &types, initializer),
                }
            } else {
                infer(env, &types, initializer)
            };
            // The next insertion copies `current` while anything else holds it.
            drop(types);
            match inferred {
                Ok(ty) => {
                    insert_strict_candidate(env, outer, &mut current, name, initializer, id, ty)?;
                    progressed = true;
                }
                Err(InferError::NeedsChecking) => {
                    lambda_dependent.push((name, initializer, id));
                }
                Err(InferError::Failed(MagError::Unresolved(symbol)))
                    if declared_names.contains(symbol.as_str()) =>
                {
                    next.push((name, initializer, id));
                }
                Err(InferError::Failed(error)) => return Err(error),
            }
        }
        if !progressed {
            // Checking an initializer needs the types of all the peers it
            // names, so the ones inference can type go first.
            let untyped = next
                .iter()
                .chain(&lambda_dependent)
                .map(|(name, _, _)| *name)
                .collect::<HashSet<_>>();
            let ready = lambda_dependent
                .iter()
                .position(|(_, initializer, _)| !names_any(initializer, &untyped, &mut Vec::new()));
            let Some(ready) = ready else {
                let names = next
                    .iter()
                    .chain(&lambda_dependent)
                    .map(|(name, _, _)| *name)
                    .collect::<Vec<_>>();
                return Err(MagError::Type(format!(
                    "cannot infer recursive strict bindings: {}",
                    names.join(", ")
                )));
            };
            let (name, initializer, id) = lambda_dependent.remove(ready);
            let mut scopes = outer.to_vec();
            scopes.push(current.clone());
            let mut checked = compile_expr(env, &scopes, initializer, None)?;
            drop(scopes);
            // The value exists once, so no use of it can still settle what its
            // type leaves open: that keeps the name it has in the declaration of
            // the generic function. A function gets its type arguments in each call.
            if !matches!(checked.ty, MagType::Function(_, _)) {
                let unknown = internal_type_variables(&checked.ty)
                    .into_iter()
                    .map(|name| {
                        let binder = Instance::binder(&name).unwrap_or("_").to_owned();
                        (name, MagType::Var(binder))
                    })
                    .collect();
                resolve_checked_types(&mut checked, &unknown);
            }
            let ty = checked.ty.clone();
            insert_strict_candidate(env, outer, &mut current, name, initializer, id, ty)?;
            checked_early.insert(id, checked);
        }
        pending = next;
    }

    let mut scopes = outer.to_vec();
    scopes.push(current.clone());
    let mut bindings = Vec::with_capacity(allocated.len());
    for (name, initializer, id) in allocated {
        let candidate = current
            .get(name)
            .and_then(|candidates| candidates.iter().find(|candidate| candidate.id == id))
            .ok_or_else(|| MagError::Unresolved(name.into()))?;
        let checked = if let Expr::Function(function) = initializer {
            compile_function(
                env,
                &scopes,
                Some(name),
                function,
                Some(&candidate.ty),
                Some(id),
            )?
        } else if let Some(checked) = checked_early.remove(&id) {
            checked
        } else {
            compile_expr(env, &scopes, initializer, Some(&candidate.ty))?
        };
        if has_open_variables(&candidate.ty) {
            return Err(MagError::Type(format!(
                "cannot infer the type of {name}: {} has an undetermined type argument; annotate the binding",
                checked.ty
            )));
        }
        bindings.push(CheckedBinding {
            id,
            name: name.into(),
            ty: candidate.ty.clone(),
            initializer: Arc::new(checked),
        });
    }
    finalize_block_equality_requirements(env, &mut bindings)?;

    let last_expression = expressions
        .iter()
        .rposition(|item| matches!(item, BlockItem::Expr(_)));
    let mut checked_expressions = Vec::new();
    for (index, item) in expressions.iter().enumerate() {
        if let Some(expression) = block_expr(item) {
            let expected = (Some(index) == last_expression)
                .then_some(result_expected)
                .flatten();
            let checked = match compile_expr(env, &scopes, expression, expected) {
                Ok(checked) => checked,
                Err(error) if declared && expected.is_some() => {
                    compile_expr(env, &scopes, expression, None).map_err(|retry| {
                        if needs_context(&retry) {
                            error
                        } else {
                            retry
                        }
                    })?
                }
                Err(error) => return Err(error),
            };
            checked_expressions.push(checked);
        }
    }
    env.profile_counters(|counters| {
        counters.checked_bindings = counters
            .checked_bindings
            .saturating_add(bindings.len() as u64);
    });
    Ok(CheckedBlock {
        frame_layout: bindings.iter().map(|binding| binding.id).collect(),
        bindings,
        expressions: checked_expressions,
    })
}

fn insert_strict_candidate(
    env: &Env,
    outer: &[CheckedScope],
    current: &mut CheckedScope,
    name: &str,
    initializer: &Expr,
    id: BindingId,
    ty: MagType,
) -> Result<(), MagError> {
    let candidate = CheckedCandidate {
        id,
        ty,
        generic_binders: vec![],
        parameter_names: function_parameter_names(initializer),
        contributes_type_vars: false,
    };
    insert_checked_candidate(env, outer, current, name, candidate)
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
        bound.extend(body.iter().filter_map(|item| match item {
            BlockItem::Let { name, .. } => Some(name.as_str()),
            _ => None,
        }));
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
                    bound.extend(arm.binding.as_deref());
                    let found = names_any(&arm.body, names, bound);
                    bound.truncate(outside);
                    found
                })
        }
        Expr::Call { callee, args, .. } => {
            names_any(callee, names, bound) || args.iter().any(|arg| names_any(arg, names, bound))
        }
        Expr::Function(function) => in_block(
            function.params.iter().map(|param| param.name.as_str()),
            &function.body,
            names,
            bound,
        ),
        Expr::Lambda(lambda) => in_block(
            lambda.params.iter().map(|param| param.name.as_str()),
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

#[allow(clippy::too_many_arguments)]
fn insert_checked_candidate(
    env: &Env,
    outer: &[CheckedScope],
    current: &mut CheckedScope,
    name: &str,
    candidate: CheckedCandidate,
) -> Result<(), MagError> {
    let canonical = canonical_type(&candidate.ty);
    // An imported value and a local declaration of one name are overloads
    // unless their types coincide; that pairing is an import collision.
    if let Some(collision) = env.pending_import_collision(name) {
        if env_candidates(env, name)
            .iter()
            .any(|imported| canonical_type(&imported.ty) == canonical)
        {
            return Err(MagError::Type(collision.replacen(
                "; same type",
                &format!("; same type {}", candidate.ty),
                1,
            )));
        }
    }
    if visible_candidates(env, outer, current, name)
        .iter()
        .any(|candidate| canonical_type(&candidate.ty) == canonical)
        || collides_with_builtin(env, name, &candidate.ty)
    {
        return Err(MagError::Type(format!(
            "duplicate visible overload {name}: {}",
            candidate.ty
        )));
    }
    env.set_binding_type(candidate.id, candidate.ty.clone());
    Arc::make_mut(current)
        .entry(name.to_owned())
        .or_default()
        .push(candidate);
    Ok(())
}

fn env_candidates(env: &Env, name: &str) -> Vec<CheckedCandidate> {
    env.lookup_candidate_ids(name)
        .into_iter()
        .filter_map(|id| {
            env.binding_metadata(id)
                .and_then(|metadata| metadata.ty)
                .map(|ty| {
                    let (generic_binders, parameter_names) = match env.ready_binding(id) {
                        Ok(Value::Fn(function)) => {
                            (function.type_params.clone(), Some(function.params.clone()))
                        }
                        _ => (vec![], None),
                    };
                    CheckedCandidate {
                        id,
                        ty,
                        generic_binders,
                        parameter_names,
                        contributes_type_vars: false,
                    }
                })
        })
        .collect()
}

fn builtin_id(env: &Env, name: &str) -> Option<BindingId> {
    env.lookup_candidate_ids(name).into_iter().find(
        |id| matches!(env.ready_binding(*id), Ok(Value::BuiltinFn(ref builtin)) if builtin == name),
    )
}

fn visible_candidates(
    env: &Env,
    scopes: &[CheckedScope],
    current: &CheckedScope,
    name: &str,
) -> Vec<CheckedCandidate> {
    let mut candidates = scopes
        .iter()
        .flat_map(|scope| scope.get(name).into_iter().flatten().cloned())
        .chain(current.get(name).into_iter().flatten().cloned())
        .chain(env_candidates(env, name))
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.id));
    candidates
}

fn all_candidates(env: &Env, scopes: &[CheckedScope], name: &str) -> Vec<CheckedCandidate> {
    visible_candidates(env, scopes, &CheckedScope::default(), name)
}

fn local_candidates<'a>(locals: &'a [CheckedScope], name: &str) -> Vec<&'a CheckedCandidate> {
    locals
        .iter()
        .filter_map(|scope| scope.get(name))
        .flatten()
        .collect()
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
        Expr::Str(value) => checked(MagType::String, CheckedExprKind::Str(value.clone())),
        Expr::Name(name) => {
            let names_value = |path: &str| {
                all_candidates(env, scopes, path)
                    .iter()
                    .any(|candidate| is_value_candidate(env, candidate))
            };
            match dotted_reference(env, &visible_type_variables(scopes), name, names_value) {
                Some(DottedReference::Constructor(owner)) => compile_construct(
                    env,
                    scopes,
                    owner,
                    name.last(),
                    ConstructorPayload::Bare,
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
        Expr::Fields(_) => {
            return Err(MagError::Type(
                "standalone record values are unsupported; use a named type or Map".into(),
            ))
        }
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
        counters.checked_expressions = counters.checked_expressions.saturating_add(1);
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
                arm.binding.ty = substitute_fully(&arm.binding.ty, substitution);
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
        CheckedExprKind::Field { value, .. } => resolve_checked_types(value, substitution),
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
            if !internal_type_variables(&function.result).is_empty() {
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

fn compile_symbol(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let candidates = all_candidates(env, scopes, name);
    let mut matches = candidates
        .iter()
        .filter_map(|candidate| {
            let (candidate_type, mut bindable) =
                instantiate_candidate(candidate, Instance::fresh());
            let resolved = if let Some(expected) = expected {
                bindable.extend(internal_type_variables(expected));
                let mut substitution = HashMap::new();
                if !candidate.generic_binders.is_empty() {
                    compatible_with_bindable(
                        env,
                        expected,
                        &candidate_type,
                        &mut substitution,
                        &bindable,
                    )
                    .ok()?;
                    substitute(&candidate_type, &substitution)
                } else {
                    compatible_with_bindable(
                        env,
                        &candidate_type,
                        expected,
                        &mut substitution,
                        &bindable,
                    )
                    .ok()?;
                    candidate_type
                }
            } else {
                candidate_type
            };
            Some((candidate, resolved))
        })
        .collect::<Vec<_>>();
    if matches.len() > 1 {
        let concrete = matches
            .iter()
            .filter(|(candidate, _)| candidate.generic_binders.is_empty())
            .count();
        if concrete == 1 {
            matches.retain(|(candidate, _)| candidate.generic_binders.is_empty());
        }
    }
    if expected.is_none() && matches.len() > 1 {
        let data = matches
            .iter()
            .filter(|(_, resolved)| !matches!(resolved, MagType::Function(_, _)))
            .cloned()
            .collect::<Vec<_>>();
        if data.len() == 1 {
            matches = data;
        }
    }
    match matches.as_slice() {
        [(candidate, resolved)] => Ok(checked(
            resolved.clone(),
            CheckedExprKind::BindingRef(candidate.id),
        )),
        [] if candidates.is_empty() => Err(MagError::Unresolved(name.into())),
        [] => Err(MagError::Type(format!(
            "no overload {name} matches {}",
            expected
                .map(ToString::to_string)
                .unwrap_or_else(|| "context".into())
        ))),
        _ => Err(MagError::Type(format!(
            "ambiguous overload {name}; candidates: {}",
            matches
                .iter()
                .map(|(_, resolved)| resolved.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

fn compile_vector(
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
        Some(MagType::List(item))
            if !items.is_empty()
                && matches!(item.as_ref(), MagType::Var(name) if name.starts_with('\0')) =>
        {
            None
        }
        Some(MagType::List(item)) => Some(item.as_ref()),
        _ => None,
    };
    let mut checked_items = Vec::with_capacity(items.len());
    let mut item_type = expected_item.cloned();
    let mut substitution = HashMap::new();
    for item in items {
        let item_expected = expected_item.map(|ty| substitute(ty, &substitution));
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
            item_type = expected_item.map(|ty| substitute(ty, &substitution));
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

fn compile_tuple(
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

fn compile_map(
    env: &Env,
    scopes: &[CheckedScope],
    fields: &[(String, Expr)],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let expected = expected.ok_or_else(|| {
        MagError::Type("standalone record values are unsupported; use a named type or Map".into())
    })?;
    let expected_fields = named_field_types(env, expected).ok_or_else(|| {
        MagError::Type(format!("named field literal cannot construct {expected}"))
    })?;
    let mut names = HashSet::new();
    let mut checked_fields = Vec::with_capacity(fields.len());
    for (key, value) in fields {
        if !names.insert(key) {
            return Err(MagError::Type(format!("duplicate named field {key}")));
        }
        let value = match expected_fields.get(key) {
            Some(expected_field) => compile_expr(env, scopes, value, Some(expected_field))?,
            None => compile_expr(env, scopes, value, None)?,
        };
        checked_fields.push((key.clone(), value));
    }
    Ok(checked(
        expected.clone(),
        CheckedExprKind::Fields(checked_fields),
    ))
}

fn compile_call(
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
        let names_value = candidates
            .iter()
            .any(|candidate| is_value_candidate(env, candidate));
        if !names_value && explicit_type_args.is_none() {
            if let Some(owner) = constructor_owner(env, &visible_type_variables(scopes), name) {
                return compile_construct(
                    env,
                    scopes,
                    owner,
                    name.last(),
                    ConstructorPayload::Positional(expressions),
                    expected,
                );
            }
        }
        let function_candidates = candidates
            .into_iter()
            .filter(|candidate| matches!(candidate.ty, MagType::Function(_, _)))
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
                return Err(MagError::Type(format!(
                    "{name} is not a generic function and does not accept explicit type arguments"
                )));
            }
            return compile_builtin_call(env, scopes, name, id, expressions, expected);
        }
    }
    if explicit_type_args.is_some() {
        return Err(MagError::Type(
            "explicit type arguments require an immediate call to a named generic function".into(),
        ));
    }
    if let Expr::Lambda(lambda) = callee_expression {
        return compile_lambda_call(env, scopes, lambda, expressions, expected);
    }
    let callee = compile_expr(env, scopes, callee_expression, None)?;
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
        let parameter = substitute(parameter, &substitution);
        let argument = compile_expr(env, scopes, expression, Some(&parameter))?;
        compatible_static(env, &argument.ty, &parameter, &mut substitution)
            .map_err(MagError::Type)?;
        args.push(argument);
    }
    let result = substitute(result, &substitution);
    if let Some(expected) = expected {
        let bindable = internal_type_variables(&callee.ty);
        constrain_result(env, &result, expected, &mut substitution, &bindable)?;
    }
    let result = substitute(&result, &substitution);
    Ok(checked(
        result,
        CheckedExprKind::Call {
            callee: Box::new(callee),
            args,
            type_bindings: BTreeMap::new(),
        },
    ))
}

fn compile_construct(
    env: &Env,
    scopes: &[CheckedScope],
    owner: ConstructionOwner,
    constructor_name: &str,
    arguments: ConstructorPayload<'_>,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let resolved = constructor_payload(env, &owner.ty, constructor_name)?;
    resolved.check_spelling(arguments)?;
    let (constructor, payload_type) = (resolved.id, resolved.payload);
    let bindable = owner.bindable();
    let mut substitution = HashMap::new();
    // The expected type goes first so that the payload is checked against the
    // most specific payload type; a mismatch is reported once the construction
    // has a type of its own.
    if let (Some(MagType::Named(expected_name, _)), MagType::Named(owner_name, _)) =
        (expected, &owner.ty)
    {
        if expected_name == owner_name && !owner.open.is_empty() {
            let mut constrained = substitution.clone();
            if let Some(expected) = expected {
                if compatible_with_bindable(env, expected, &owner.ty, &mut constrained, &bindable)
                    .is_ok()
                {
                    substitution = constrained;
                }
            }
        }
    }
    enum Shape {
        Plain,
        Ascribed,
    }
    let fields = constructor_fields(env, &constructor, &payload_type, arguments)?;
    let (mut payload, shape) = match (fields, arguments) {
        (Some(fields), _) => {
            let mut names = HashSet::new();
            let mut checked_fields = Vec::with_capacity(fields.len());
            for (name, _, _) in &fields {
                if !names.insert(name) {
                    return Err(MagError::Type(format!("duplicate named field {name}")));
                }
            }
            // Like the arguments of a call, the fields of one construction
            // are solved together: a field whose type is still undetermined
            // waits for the constraints of the others. A lambda that lacks a
            // parameter type waits unchecked, because a block around it would be
            // checked in vain.
            let mut waiting = fields.iter().collect::<Vec<_>>();
            let mut check_all = false;
            loop {
                let mut still_waiting = Vec::new();
                let mut unchecked = false;
                let mut first_error = None;
                let before = checked_fields.len();
                for field in waiting {
                    let (name, value, declared) = field;
                    let field_expected = substitute_fully(declared, &substitution);
                    let lacks_parameter = matches!(&field_expected, MagType::Function(params, _)
                        if params.iter().any(leaves_type_open));
                    if !check_all && lacks_parameter && resulting_lambda(value).is_some() {
                        unchecked = true;
                        still_waiting.push(field);
                        continue;
                    }
                    let compiled = compile_expr(env, scopes, value, Some(&field_expected))
                        .map_err(|error| match error {
                            MagError::Type(_) => field_error(&constructor, name, error),
                            other => other,
                        })
                        .and_then(|value| {
                            unify_payload(env, &value.ty, declared, &mut substitution, &bindable)
                                .map_err(|error| field_error(&constructor, name, error))?;
                            Ok(value)
                        });
                    match compiled {
                        Ok(value) => checked_fields.push((name.clone(), value)),
                        Err(error) if has_type_variables(&field_expected) => {
                            first_error.get_or_insert(error);
                            still_waiting.push(field);
                        }
                        Err(error) => return Err(error),
                    }
                }
                waiting = still_waiting;
                if waiting.is_empty() {
                    break;
                }
                let progressed = checked_fields.len() > before;
                match first_error {
                    Some(error) if !progressed && !unchecked => return Err(error),
                    _ => check_all = !progressed,
                }
            }
            (
                checked(
                    payload_type.clone(),
                    CheckedExprKind::Fields(checked_fields),
                ),
                Shape::Ascribed,
            )
        }
        (None, ConstructorPayload::Named(_)) => {
            return Err(MagError::Type(format!(
                "constructor {}.{} does not take named fields",
                constructor.owner, constructor.name
            )));
        }
        (None, ConstructorPayload::Bare) => {
            (checked(MagType::Unit, CheckedExprKind::Unit), Shape::Plain)
        }
        (None, ConstructorPayload::Positional([])) => {
            return Err(payload_arity_error(&constructor, &payload_type, 0));
        }
        (None, ConstructorPayload::Positional([value])) => {
            let value_expected = substitute_fully(&payload_type, &substitution);
            let value = compile_expr(env, scopes, value, Some(&value_expected))?;
            unify_payload(env, &value.ty, &payload_type, &mut substitution, &bindable)?;
            (value, Shape::Plain)
        }
        (None, ConstructorPayload::Positional(values)) => {
            if !matches!(payload_type, MagType::Product(_)) {
                return Err(payload_arity_error(
                    &constructor,
                    &payload_type,
                    values.len(),
                ));
            }
            let tuple_expected = substitute_fully(&payload_type, &substitution);
            let tuple = compile_vector(env, scopes, values, Some(&tuple_expected))?;
            unify_payload(env, &tuple.ty, &payload_type, &mut substitution, &bindable)?;
            (tuple, Shape::Ascribed)
        }
    };
    let applied = !matches!(arguments, ConstructorPayload::Bare);
    if let Some(error) = owner.undetermined(&constructor.name, applied, &substitution) {
        return Err(error);
    }
    let owner = owner.resolved(&substitution);
    let payload_type = substitute_fully(&payload_type, &substitution);
    resolve_checked_types(&mut payload, &substitution);
    // Several arguments and labelled arguments are sugar for a tuple or record
    // payload; ascribing the declared payload type gives them its identity.
    if matches!(payload.kind, CheckedExprKind::Fields(_)) {
        payload.ty = payload_type.clone();
    }
    if matches!(shape, Shape::Ascribed) {
        payload = checked(
            payload_type.clone(),
            CheckedExprKind::Ascribe {
                target: payload_type,
                value: Box::new(payload),
            },
        );
    }
    Ok(checked(
        owner.clone(),
        CheckedExprKind::Construct {
            owner,
            constructor,
            payload: Box::new(payload),
        },
    ))
}

fn compile_match(
    env: &Env,
    scopes: &[CheckedScope],
    value_expression: &Expr,
    arm_expressions: &[crate::authored::MatchArm],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let value = compile_expr(env, scopes, value_expression, None)?;
    let constructors = adt_constructors(env, &value.ty)?;
    let mut seen = HashSet::new();
    let mut arms = Vec::with_capacity(arm_expressions.len());
    let mut result = expected.cloned();
    for arm_expression in arm_expressions {
        let resolved_pattern_owner = arm_expression
            .pattern
            .owner()
            .map(|owner| parse_checked_type(env, scopes, &Type::Name(owner)))
            .transpose()?;
        let constructor_name = match_constructor_name(
            &value.ty,
            resolved_pattern_owner.as_ref(),
            &arm_expression.pattern,
        )?;
        let declared = instantiated_constructor(env, &value.ty, constructor_name)?;
        check_pattern_spelling(&declared, arm_expression.binding.as_deref())?;
        let (constructor, payload_type) = (declared.id, declared.payload);
        if !seen.insert(constructor.clone()) {
            return Err(MagError::Type(format!(
                "duplicate match arm for {}",
                arm_expression.pattern
            )));
        }
        // A pattern without a binding still receives the (Unit) payload at
        // evaluation; its slot has no name the arm could refer to.
        let binding_name = arm_expression.binding.clone().unwrap_or_default();
        let binding_id = env.allocate_binding_id(&binding_name, Some(payload_type.clone()));
        let mut arm_scope = CheckedScope::default();
        if arm_expression.binding.is_some() {
            insert_checked_candidate(
                env,
                scopes,
                &mut arm_scope,
                &binding_name,
                CheckedCandidate {
                    id: binding_id,
                    ty: payload_type.clone(),
                    generic_binders: vec![],
                    parameter_names: None,
                    contributes_type_vars: false,
                },
            )?;
        }
        let mut arm_scopes = scopes.to_vec();
        arm_scopes.push(arm_scope);
        let arm_expected = result.as_ref().filter(|ty| **ty != MagType::Never);
        let body = match compile_expr(env, &arm_scopes, &arm_expression.body, arm_expected) {
            // The arms before may say less than this one: `[]`, then `[1]`.
            Err(error)
                if arm_expected != expected && arm_expected.is_some_and(leaves_type_open) =>
            {
                compile_expr(env, &arm_scopes, &arm_expression.body, expected).map_err(|_| error)?
            }
            body => body?,
        };
        if result.as_ref() == Some(&MagType::Never) && body.ty != MagType::Never {
            result = Some(body.ty.clone());
        } else if let Some(current) = &result {
            let common = common_type(env, &body.ty, current).map_err(|_| {
                MagError::Type(format!(
                    "match arms must return one compatible type, got {current} and {}",
                    body.ty
                ))
            })?;
            result = Some(common);
        } else {
            result = Some(body.ty.clone());
        }
        arms.push(CheckedMatchArm {
            constructor,
            binding: CheckedParam {
                id: binding_id,
                name: binding_name.clone(),
                ty: payload_type,
            },
            body: Box::new(body),
        });
    }
    ensure_adt_exhaustive(&constructors, &seen)?;
    let result = result.unwrap_or(MagType::Unit);
    for arm in &mut arms {
        settle(env, &mut arm.body, &result);
    }
    Ok(checked(
        result,
        CheckedExprKind::Match {
            value: Box::new(value),
            arms,
        },
    ))
}

fn adt_constructors(env: &Env, owner: &MagType) -> Result<Vec<ConstructorDecl>, MagError> {
    let MagType::Named(name, arguments) = owner else {
        return Err(MagError::Type(format!(
            "match expects an ADT value, got {owner}"
        )));
    };
    let declaration = env
        .type_decl(name)
        .ok_or_else(|| MagError::Type(format!("unknown nominal type {name}")))?;
    if declaration.params.len() != arguments.len() {
        return Err(MagError::Type(format!(
            "{name} expects {} type arguments, got {}",
            declaration.params.len(),
            arguments.len()
        )));
    }
    let TypeDeclBody::Adt(constructors) = declaration.body else {
        return Err(MagError::Type(format!(
            "match expects an ADT value, got {owner}"
        )));
    };
    let substitutions = declaration
        .params
        .iter()
        .cloned()
        .zip(arguments.iter().cloned())
        .collect::<HashMap<_, _>>();
    Ok(constructors
        .into_iter()
        .map(|constructor| ConstructorDecl {
            payloadless: constructor.payloadless,
            id: constructor.id,
            payload: substitute(&constructor.payload, &substitutions),
        })
        .collect())
}

fn match_constructor_name<'a>(
    owner: &MagType,
    resolved_pattern_owner: Option<&MagType>,
    pattern: &'a NamePath,
) -> Result<&'a str, MagError> {
    if let Some(pattern_owner) = resolved_pattern_owner {
        let same_owner = matches!(
            (owner, pattern_owner),
            (MagType::Named(actual, _), MagType::Named(authored, _)) if actual == authored
        );
        if !same_owner {
            return Err(MagError::Type(format!(
                "pattern owner {pattern_owner} does not match scrutinee owner {owner}"
            )));
        }
    }
    Ok(pattern.last())
}

fn instantiated_constructor(
    env: &Env,
    owner: &MagType,
    name: &str,
) -> Result<ConstructorDecl, MagError> {
    let constructors = adt_constructors(env, owner)?;
    if let Some(constructor) = constructors
        .iter()
        .find(|constructor| constructor.id.name == name)
    {
        return Ok(constructor.clone());
    }
    Err(unknown_constructor(
        name,
        owner,
        constructors.iter().map(|constructor| &constructor.id),
    ))
}

fn unknown_constructor<'a>(
    name: &str,
    owner: &MagType,
    constructors: impl Iterator<Item = &'a ConstructorDeclarationId>,
) -> MagError {
    MagError::Type(format!(
        "constructor {name} is not a member of {owner}; available constructors: {}",
        constructors
            .map(|constructor| constructor.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Looks `name` up in the scope of the type being constructed.
fn constructor_payload(
    env: &Env,
    owner: &MagType,
    name: &str,
) -> Result<ResolvedConstructor, MagError> {
    let not_an_adt = || {
        MagError::Type(format!(
            "{owner} is not an ADT and has no constructor {name}; only ADT alternatives are constructed as Type.Constructor(...)"
        ))
    };
    let MagType::Named(type_name, arguments) = owner else {
        return Err(not_an_adt());
    };
    let declaration = env.type_decl(type_name).ok_or_else(not_an_adt)?;
    let TypeDeclBody::Adt(constructors) = &declaration.body else {
        return Err(not_an_adt());
    };
    if !constructors
        .iter()
        .any(|constructor| constructor.id.name == name)
    {
        return Err(unknown_constructor(
            name,
            owner,
            constructors.iter().map(|constructor| &constructor.id),
        ));
    }
    if declaration.params.len() != arguments.len() {
        return Err(MagError::Type(format!(
            "{type_name} expects {} type arguments, got {}; construct it with explicit arguments as {}<...>.{name}(...)",
            declaration.params.len(),
            arguments.len(),
            type_name.rsplit('.').next().unwrap_or(type_name),
        )));
    }
    let constructor = instantiated_constructor(env, owner, name)?;
    Ok(ResolvedConstructor {
        id: constructor.id,
        payload: constructor.payload,
        payloadless: constructor.payloadless,
    })
}

/// A constructor of the type being constructed, with the payload type at the
/// owner's type arguments.
struct ResolvedConstructor {
    id: ConstructorDeclarationId,
    payload: MagType,
    /// Declared as a bare name. The declaration decides this, not the payload
    /// type: `Empty(Unit)` and `Full(T)` at `T = Unit` both take a `nil`.
    payloadless: bool,
}

impl ResolvedConstructor {
    fn spelling(&self) -> String {
        let short = self.id.owner.rsplit('.').next().unwrap_or(&self.id.owner);
        format!("{short}.{}", self.id.name)
    }

    /// A constructor declared without a payload is written `Type.C`, with no
    /// argument list; every other constructor is applied to its payload.
    fn check_spelling(&self, arguments: ConstructorPayload<'_>) -> Result<(), MagError> {
        match (self.payloadless, arguments) {
            (true, ConstructorPayload::Bare)
            | (false, ConstructorPayload::Positional(_) | ConstructorPayload::Named(_)) => Ok(()),
            (true, _) => Err(MagError::Type(format!(
                "constructor {}.{} has no payload and takes no argument list; write {}",
                self.id.owner,
                self.id.name,
                self.spelling()
            ))),
            (false, ConstructorPayload::Bare) => Err(MagError::Type(format!(
                "constructor {}.{} takes a payload of type {}; write {}(...)",
                self.id.owner,
                self.id.name,
                self.payload,
                self.spelling()
            ))),
        }
    }
}

/// How a `case` pattern must be written for a constructor.
fn check_pattern_spelling(
    constructor: &ConstructorDecl,
    binding: Option<&str>,
) -> Result<(), MagError> {
    match (constructor.payloadless, binding) {
        (true, Some(_)) => Err(MagError::Type(format!(
            "constructor {}.{} has no payload to bind; write case {} =>",
            constructor.id.owner, constructor.id.name, constructor.id.name
        ))),
        (false, None) => Err(MagError::Type(format!(
            "constructor {}.{} has a payload of type {}; write case {}(name) =>",
            constructor.id.owner, constructor.id.name, constructor.payload, constructor.id.name
        ))),
        _ => Ok(()),
    }
}

fn ensure_adt_exhaustive(
    constructors: &[ConstructorDecl],
    seen: &HashSet<ConstructorDeclarationId>,
) -> Result<(), MagError> {
    let missing = constructors
        .iter()
        .filter(|constructor| !seen.contains(&constructor.id))
        .map(|constructor| constructor.id.name.clone())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(MagError::Type(format!(
            "non-exhaustive match; missing {}",
            missing.join(", ")
        )))
    }
}

fn compile_if(
    env: &Env,
    scopes: &[CheckedScope],
    condition: &Expr,
    then_expression: &Expr,
    else_expression: &Expr,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let condition = compile_expr(env, scopes, condition, Some(&MagType::Bool))?;
    let mut then_branch = compile_expr(env, scopes, then_expression, expected)?;
    let mut else_branch = compile_expr(env, scopes, else_expression, expected)?;
    let ty = if then_branch.ty == MagType::Never {
        else_branch.ty.clone()
    } else if else_branch.ty == MagType::Never {
        then_branch.ty.clone()
    } else {
        common_type(env, &then_branch.ty, &else_branch.ty).map_err(|_| {
            MagError::Type(format!(
                "if branches must return one compatible type, got {} and {}",
                then_branch.ty, else_branch.ty
            ))
        })?
    };
    settle(env, &mut then_branch, &ty);
    settle(env, &mut else_branch, &ty);
    Ok(checked(
        ty,
        CheckedExprKind::If {
            condition: Box::new(condition),
            then_branch: Box::new(then_branch),
            else_branch: Box::new(else_branch),
        },
    ))
}

fn compile_ascribe(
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
    let target = parse_checked_type(env, scopes, authored_target)?;
    let underlying = newtype_underlying(env, &target);
    let source_expected = match source {
        Expr::Fields(_) => Some(&target),
        Expr::Name(name) if all_candidates(env, scopes, name).len() != 1 => Some(&target),
        source if resulting_lambda(source).is_some() => {
            Some(underlying.as_ref().unwrap_or(&target))
        }
        _ => None,
    };
    let mut value = match source {
        Expr::Fields(fields) => compile_map(env, scopes, fields, Some(&target))?,
        Expr::Vector(values) if matches!(target, MagType::Product(_)) => {
            compile_vector(env, scopes, values, Some(&target))?
        }
        // An explicit ascription owns a possible newtype conversion, while
        // ordinary result-only overloads and generics still need target context.
        Expr::Call {
            callee,
            type_args,
            args,
        } if underlying.is_some() => {
            match compile_call(
                env,
                scopes,
                callee,
                type_args.as_deref(),
                args,
                underlying.as_ref(),
            ) {
                Ok(value) => value,
                Err(context_error) => {
                    match compile_call(env, scopes, callee, type_args.as_deref(), args, None) {
                        Ok(value)
                            if compatible_static(env, &value.ty, &target, &mut HashMap::new())
                                .is_ok()
                                || is_newtype_boundary(env, &value.ty, &target) =>
                        {
                            value
                        }
                        _ => return Err(context_error),
                    }
                }
            }
        }
        Expr::Call {
            callee,
            type_args,
            args,
        } if contains_newtype(env, &target) => {
            let call =
                |expected| compile_call(env, scopes, callee, type_args.as_deref(), args, expected);
            match call(None) {
                Err(error) if needs_context(&error) => call(Some(&target))?,
                value => value?,
            }
        }
        Expr::Call {
            callee,
            type_args,
            args,
        } => compile_call(
            env,
            scopes,
            callee,
            type_args.as_deref(),
            args,
            Some(&target),
        )?,
        source if source_expected.is_some() => compile_expr(env, scopes, source, source_expected)?,
        source => compile_convertible(env, scopes, source, Some(&target))?,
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
fn compile_convertible(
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

fn compile_annotate(
    env: &Env,
    scopes: &[CheckedScope],
    authored_target: &Type,
    source: &Expr,
) -> Result<CheckedExpr, MagError> {
    let target = parse_checked_type(env, scopes, authored_target)?;
    let value = match source {
        Expr::Fields(fields) => compile_map(env, scopes, fields, Some(&target))?,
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
    let TypeDeclBody::Alias(body) = declaration.body else {
        return None;
    };
    let substitutions = declaration
        .params
        .into_iter()
        .zip(arguments.iter().cloned())
        .collect();
    Some(substitute(&body, &substitutions))
}

fn is_newtype_boundary(env: &Env, source: &MagType, target: &MagType) -> bool {
    newtype_underlying(env, source).is_some_and(|underlying| {
        compatible_static(env, &underlying, target, &mut HashMap::new()).is_ok()
    }) || newtype_underlying(env, target).is_some_and(|underlying| {
        compatible_static(env, source, &underlying, &mut HashMap::new()).is_ok()
    })
}

fn contains_newtype(env: &Env, ty: &MagType) -> bool {
    if newtype_underlying(env, ty).is_some() {
        return true;
    }
    match ty {
        MagType::List(item) | MagType::Set(item) | MagType::TypeTag(item) => {
            contains_newtype(env, item)
        }
        MagType::Map(key, value) => contains_newtype(env, key) || contains_newtype(env, value),
        MagType::Product(items) => items.iter().any(|item| contains_newtype(env, item)),
        MagType::Function(params, result) => {
            params.iter().any(|param| contains_newtype(env, param)) || contains_newtype(env, result)
        }
        MagType::Named(_, arguments) => arguments
            .iter()
            .any(|argument| contains_newtype(env, argument)),
        _ => false,
    }
}

fn compile_type_tag(
    env: &Env,
    scopes: &[CheckedScope],
    authored_target: &Type,
) -> Result<CheckedExpr, MagError> {
    let target = parse_checked_type(env, scopes, authored_target)?;
    Ok(checked(
        MagType::TypeTag(Box::new(target.clone())),
        CheckedExprKind::TypeTag(target),
    ))
}

/// A candidate as one call uses it.
#[derive(Clone, Copy)]
struct CallCandidate<'a> {
    candidate: &'a CheckedCandidate,
    instance: Instance,
    value_arity: usize,
    explicit_type_arity: Option<usize>,
    declaration_order: usize,
}

impl<'a> CallCandidate<'a> {
    fn reject(
        self,
        checked_arguments: usize,
        reason: CallRejectionReason,
    ) -> CallCandidateRejection<'a> {
        CallCandidateRejection {
            origin: self,
            checked_arguments,
            reason,
        }
    }
}

struct CallCandidateRejection<'a> {
    origin: CallCandidate<'a>,
    checked_arguments: usize,
    reason: CallRejectionReason,
}

enum CallRejectionReason {
    TypeArguments {
        error: String,
    },
    ValueArity {
        expected: usize,
        actual: usize,
    },
    Argument {
        index: usize,
        name: Option<String>,
        expected: MagType,
        actual: Option<MagType>,
        error: String,
    },
    ResultMismatch {
        expected: MagType,
        actual: MagType,
        error: String,
    },
    SubstitutionConflict {
        index: usize,
        name: Option<String>,
        hole_index: usize,
        hole_binder: String,
        expected: MagType,
        actual: MagType,
        error: String,
    },
    /// An error inside an argument that knows its place in the source.
    Located {
        diagnostic: Box<SyntaxDiagnostic>,
    },
    HoleConflict {
        error: String,
    },
    Equality {
        error: String,
    },
}

impl CallCandidateRejection<'_> {
    fn closeness(&self) -> (usize, usize, usize) {
        let stage = match self.reason {
            CallRejectionReason::TypeArguments { .. } => 0,
            CallRejectionReason::ValueArity { .. } => 1,
            CallRejectionReason::Argument { .. }
            | CallRejectionReason::Located { .. }
            | CallRejectionReason::SubstitutionConflict { .. } => 2,
            CallRejectionReason::ResultMismatch { .. } => 3,
            CallRejectionReason::HoleConflict { .. } => 4,
            CallRejectionReason::Equality { .. } => 5,
        };
        (
            self.checked_arguments,
            stage,
            usize::MAX - self.origin.declaration_order,
        )
    }
}

fn render_call_rejections(name: &str, mut rejections: Vec<CallCandidateRejection<'_>>) -> MagError {
    rejections.sort_by_key(|rejection| std::cmp::Reverse(rejection.closeness()));
    if let Some(CallRejectionReason::Located { diagnostic }) =
        rejections.first().map(|rejection| &rejection.reason)
    {
        return MagError::Syntax(diagnostic.clone());
    }
    let mut lines = vec![format!(
        "no overload {name} matches call; closest candidates:"
    )];
    for rejection in rejections {
        let candidate = rejection.origin.candidate;
        let signature = match &candidate.ty {
            MagType::Function(params, result) => {
                let params = params
                    .iter()
                    .enumerate()
                    .map(|(index, ty)| {
                        candidate
                            .parameter_names
                            .as_ref()
                            .and_then(|names| names.get(index))
                            .map_or_else(
                                || ty.to_string(),
                                |parameter| format!("{parameter}: {ty}"),
                            )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let binders = if candidate.generic_binders.is_empty() {
                    String::new()
                } else {
                    format!("<{}>", candidate.generic_binders.join(", "))
                };
                format!("{name}{binders}({params}) -> {result}")
            }
            ty => format!("{name}: {ty}"),
        };
        let type_arity = rejection.origin.explicit_type_arity.map_or_else(
            || "type args inferred".into(),
            |arity| format!("{arity} explicit type args"),
        );
        let arities = format!(
            "candidate #{}; {} value args; {type_arity}",
            candidate.id.0, rejection.origin.value_arity,
        );
        let reason = match rejection.reason {
            CallRejectionReason::TypeArguments { error }
            | CallRejectionReason::HoleConflict { error }
            | CallRejectionReason::Equality { error } => error,
            CallRejectionReason::Located { diagnostic } => diagnostic.message,
            CallRejectionReason::ValueArity { expected, actual } => {
                format!("expects {expected} value arguments, got {actual}")
            }
            CallRejectionReason::Argument {
                index,
                name,
                expected,
                actual,
                error,
            } => {
                let label = name.map_or_else(
                    || format!("argument {}", index + 1),
                    |name| format!("argument {} '{name}'", index + 1),
                );
                let actual = actual
                    .map(|actual| format!(", got {actual}"))
                    .unwrap_or_default();
                format!("{label} expected {expected}{actual}: {error}")
            }
            CallRejectionReason::SubstitutionConflict {
                index,
                name: parameter_name,
                hole_index,
                hole_binder,
                expected,
                actual,
                error,
            } => {
                let label = parameter_name.map_or_else(
                    || format!("argument {}", index + 1),
                    |parameter_name| format!("argument {} '{parameter_name}'", index + 1),
                );
                format!(
                    "{label} expected {expected}, got {actual}: conflicting inference for explicit type argument hole in {name} at position {} ({hole_binder}): {error}",
                    hole_index + 1,
                )
            }
            CallRejectionReason::ResultMismatch {
                expected,
                actual,
                error,
            } => {
                format!("result expected {expected}, got {actual}: {error}")
            }
        };
        let reason = rejection.origin.instance.name_variables(candidate, &reason);
        lines.push(format!("- {signature} [{arities}]: {reason}"));
    }
    MagError::Type(lines.join("\n"))
}

fn compile_overloaded_call(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    candidates: &[CheckedCandidate],
    explicit_type_args: Option<&[TypeArgument]>,
    expressions: &[Expr],
    expected_result: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let specialized_candidates;
    let candidates = if let Some(arguments) = explicit_type_args {
        if candidates
            .iter()
            .all(|candidate| candidate.generic_binders.is_empty())
        {
            return Err(MagError::Type(format!(
                "{name} is not a generic function and does not accept explicit type arguments"
            )));
        }
        specialized_candidates = candidates
            .iter()
            .filter(|candidate| candidate.generic_binders.len() == arguments.len())
            .cloned()
            .collect::<Vec<_>>();
        if specialized_candidates.is_empty() {
            let mut arities = candidates
                .iter()
                .map(|candidate| candidate.generic_binders.len())
                .collect::<Vec<_>>();
            arities.sort_unstable();
            arities.dedup();
            return Err(MagError::Type(format!(
                "generic call {name} has no overload with exactly {} type arguments; declared arities: {}",
                arguments.len(),
                arities
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        specialized_candidates.as_slice()
    } else {
        candidates
    };

    let mut attempts = Vec::new();
    let mut rejections = Vec::new();
    for (declaration_order, candidate) in candidates.iter().enumerate() {
        let origin = CallCandidate {
            candidate,
            instance: Instance::fresh(),
            value_arity: expressions.len(),
            explicit_type_arity: explicit_type_args.map(<[TypeArgument]>::len),
            declaration_order,
        };
        let (candidate_type, bindable, holes, type_bindings) = match instantiate_call_candidate(
            env,
            scopes,
            name,
            candidate,
            explicit_type_args,
            origin.instance,
        ) {
            Ok(instantiated) => instantiated,
            Err(error) => {
                rejections.push(origin.reject(
                    0,
                    CallRejectionReason::TypeArguments {
                        error: error.to_string(),
                    },
                ));
                continue;
            }
        };
        let MagType::Function(params, result) = candidate_type else {
            rejections.push(origin.reject(
                0,
                CallRejectionReason::TypeArguments {
                    error: format!("candidate is not callable: {candidate_type}"),
                },
            ));
            continue;
        };
        if params.len() != expressions.len() {
            rejections.push(origin.reject(
                0,
                CallRejectionReason::ValueArity {
                    expected: params.len(),
                    actual: expressions.len(),
                },
            ));
            continue;
        }
        let site = CallSite {
            context: (env, scopes),
            expressions,
            params,
            result: *result,
            expected: expected_result,
            parameter_names: candidate.parameter_names.as_deref(),
            bindable,
            holes,
        };
        // When the arguments alone leave a type argument undetermined, the
        // expected result type is one more constraint of the same call.
        let (started, failure) = match site.start(HashMap::new()) {
            // An empty list has not said which list a lambda returns.
            Ok(args) if site.takes_lambda() && args.has_empty_list() => {
                let seeded = site.seed().and_then(|seed| site.start(seed).ok());
                (Some(seeded.unwrap_or(args)), None)
            }
            Ok(args) => (Some(args), None),
            Err(failure) => (
                site.seed().and_then(|seed| site.start(seed).ok()),
                Some(failure),
            ),
        };
        attempts.push(CallAttempt {
            origin,
            site,
            type_bindings,
            started,
            failure,
        });
    }
    choose_before_lambdas(name, expressions, &mut attempts)?;

    let mut matches = Vec::new();
    for attempt in attempts {
        let CallAttempt {
            origin,
            site,
            type_bindings,
            started,
            failure,
        } = attempt;
        let compiled = match (started, failure) {
            (Some(args), None) => site.finish(args).or_else(|failure| {
                // The lambdas already had the expected result type.
                let seed = (failure.needs_context() || !site.takes_lambda())
                    .then(|| site.seed())
                    .flatten();
                match seed {
                    Some(seed) => site
                        .start(seed)
                        .and_then(|args| site.finish(args))
                        .map_err(|_| failure),
                    None => Err(failure),
                }
            }),
            (Some(args), Some(failure)) => site.finish(args).map_err(|_| failure),
            (None, Some(failure)) => Err(failure),
            (None, None) => continue,
        };
        let (mut args, mut substitution) = match compiled {
            Ok(checked) => checked,
            Err(failure) => {
                let reason = match (failure.located, failure.conflicting_hole) {
                    (Some(diagnostic), _) => CallRejectionReason::Located { diagnostic },
                    (None, Some((hole_index, hole_binder, actual))) => {
                        CallRejectionReason::SubstitutionConflict {
                            index: failure.index,
                            name: failure.name,
                            hole_index,
                            hole_binder,
                            expected: failure.expected,
                            actual,
                            error: failure.error,
                        }
                    }
                    (None, None) => CallRejectionReason::Argument {
                        index: failure.index,
                        name: failure.name,
                        expected: failure.expected,
                        actual: failure.actual,
                        error: failure.error,
                    },
                };
                rejections.push(origin.reject(failure.checked_arguments, reason));
                continue;
            }
        };
        let CallSite {
            params,
            result,
            bindable,
            holes,
            ..
        } = site;
        let output = substitute(&result, &substitution);
        if let Some(expected) = expected_result {
            if let Err(error) =
                constrain_result(env, &output, expected, &mut substitution, &bindable)
            {
                rejections.push(origin.reject(
                    expressions.len(),
                    CallRejectionReason::ResultMismatch {
                        expected: expected.clone(),
                        actual: output,
                        error: error.to_string(),
                    },
                ));
                continue;
            }
        }
        if let Err(error) = validate_inferred_holes(name, &holes, &substitution) {
            rejections.push(origin.reject(
                expressions.len(),
                CallRejectionReason::HoleConflict {
                    error: error.to_string(),
                },
            ));
            continue;
        }
        if let Err(error) = validate_equality_requirements(
            env,
            &instantiated_equality_requirements(env, origin.candidate, origin.instance),
            &substitution,
        ) {
            rejections.push(origin.reject(
                expressions.len(),
                CallRejectionReason::Equality {
                    error: error.to_string(),
                },
            ));
            continue;
        }
        let output = substitute_fully(&result, &substitution);
        let callee_type = MagType::Function(
            params
                .iter()
                .map(|parameter| substitute_fully(parameter, &substitution))
                .collect(),
            Box::new(output.clone()),
        );
        let type_bindings: BTreeMap<String, MagType> = type_bindings
            .into_iter()
            .map(|(name, ty)| (name, substitute_fully(&ty, &substitution)))
            .collect();
        // An argument checked before the call was solved may still mention
        // the call's inference variables; it is evaluated at its final type.
        for argument in &mut args {
            resolve_checked_types(argument, &substitution);
        }
        matches.push((origin.candidate, args, output, callee_type, type_bindings));
    }
    if matches.len() > 1 {
        let concrete = matches
            .iter()
            .filter(|(candidate, _, _, _, _)| candidate.generic_binders.is_empty())
            .count();
        if concrete == 1 {
            matches.retain(|(candidate, _, _, _, _)| candidate.generic_binders.is_empty());
        }
    }
    match matches.as_slice() {
        [(candidate, args, result, callee_type, type_bindings)] => {
            let callee = checked(
                callee_type.clone(),
                CheckedExprKind::BindingRef(candidate.id),
            );
            Ok(checked(
                result.clone(),
                CheckedExprKind::Call {
                    callee: Box::new(callee),
                    args: args.clone(),
                    type_bindings: type_bindings.clone(),
                },
            ))
        }
        [] => Err(render_call_rejections(name, rejections)),
        _ => Err(MagError::Type(format!(
            "ambiguous overload {name} for call"
        ))),
    }
}

fn constrain_result(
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

struct CallArgumentFailure {
    index: usize,
    name: Option<String>,
    checked_arguments: usize,
    expected: MagType,
    actual: Option<MagType>,
    conflicting_hole: Option<(usize, String, MagType)>,
    /// The error, when it knows its place in the source.
    located: Option<Box<SyntaxDiagnostic>>,
    error: String,
}

impl CallArgumentFailure {
    /// Whether the context doesn't say the type of a lambda.
    fn needs_context(&self) -> bool {
        self.located
            .as_ref()
            .is_some_and(|diagnostic| diagnostic.code == LAMBDA_CONTEXT_CODE)
    }
}

type CompiledCallArgs = (Vec<CheckedExpr>, HashMap<String, MagType>);

/// One call of one candidate: its arguments, and the signature of this use.
struct CallSite<'a> {
    context: (&'a Env, &'a [CheckedScope]),
    expressions: &'a [Expr],
    params: Vec<MagType>,
    result: MagType,
    expected: Option<&'a MagType>,
    parameter_names: Option<&'a [String]>,
    bindable: HashSet<String>,
    holes: Vec<InferredTypeArgumentHole>,
}

/// The lambda an expression results in: itself, the last one of a block, or one
/// of those that every branch ends with. All of them take their types from the
/// context of the expression.
fn resulting_lambda(expression: &Expr) -> Option<&Lambda> {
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

/// The arguments of a call checked so far, and what they say about its type
/// arguments.
struct CallArgs {
    args: Vec<Option<CheckedExpr>>,
    checked_arguments: usize,
    substitution: HashMap<String, MagType>,
    /// Arguments that could not be typed yet, with the number of type arguments
    /// known at the time.
    waiting: Vec<(usize, usize, Box<CallArgumentFailure>)>,
}

impl CallArgs {
    /// Whether a type argument is known only from an empty list.
    fn has_empty_list(&self) -> bool {
        self.substitution
            .values()
            .any(|ty| leaves_type_open(ty) && internal_type_variables(ty).is_empty())
    }
}

impl CallSite<'_> {
    fn takes_lambda(&self) -> bool {
        self.expressions
            .iter()
            .any(|expression| resulting_lambda(expression).is_some())
    }

    /// Adds what the expected result type says about the type arguments. Leaves
    /// `substitution` alone when the call cannot return that type.
    fn expect_result(&self, substitution: &mut HashMap<String, MagType>) -> bool {
        let Some(expected) = self.expected else {
            return true;
        };
        let output = substitute_fully(&self.result, substitution);
        let mut constrained = substitution.clone();
        let (env, _) = self.context;
        let fits =
            constrain_result(env, &output, expected, &mut constrained, &self.bindable).is_ok();
        if fits {
            *substitution = constrained;
        }
        fits
    }

    /// The type arguments that the expected result type alone determines.
    fn seed(&self) -> Option<HashMap<String, MagType>> {
        let mut seed = HashMap::new();
        (has_type_variables(&self.result) && self.expect_result(&mut seed) && !seed.is_empty())
            .then_some(seed)
    }

    /// Checks one argument against its parameter and unifies their types.
    fn check(&self, index: usize, call: &mut CallArgs) -> Result<(), Box<CallArgumentFailure>> {
        let (env, scopes) = self.context;
        let expression = &self.expressions[index];
        let parameter = substitute_fully(&self.params[index], &call.substitution);
        let name = self.parameter_name(index);
        let hole = |actual: &MagType, substitution: &HashMap<String, MagType>| {
            conflicting_explicit_hole(
                env,
                actual,
                &self.params[index],
                substitution,
                &self.bindable,
                &self.holes,
            )
            .map(|(hole_index, binder)| (hole_index, binder, actual.clone()))
        };
        let argument = match compile_expr(env, scopes, expression, Some(&parameter)) {
            Ok(argument) => argument,
            Err(error) => {
                let actual = infer(env, scopes, expression).ok();
                return Err(Box::new(CallArgumentFailure {
                    index,
                    name,
                    checked_arguments: call.checked_arguments,
                    expected: parameter,
                    conflicting_hole: actual
                        .as_ref()
                        .and_then(|actual| hole(actual, &call.substitution)),
                    actual,
                    error: error.to_string(),
                    located: match error {
                        MagError::Syntax(diagnostic) => Some(diagnostic),
                        _ => None,
                    },
                }));
            }
        };
        if let Err(error) = compatible_with_bindable(
            env,
            &argument.ty,
            &parameter,
            &mut call.substitution,
            &self.bindable,
        ) {
            return Err(Box::new(CallArgumentFailure {
                index,
                name,
                checked_arguments: call.checked_arguments,
                expected: parameter,
                conflicting_hole: hole(&argument.ty, &call.substitution),
                actual: Some(argument.ty),
                located: None,
                error,
            }));
        }
        call.args[index] = Some(argument);
        call.checked_arguments += 1;
        Ok(())
    }

    /// Whether an argument that waits for more type arguments can fit at all. One
    /// that has a type without them may be of another type than its parameter
    /// whatever they are: `1` is no `List<A>`. `types` keeps what the candidates
    /// of a call have asked for.
    fn may_fit_later(
        &self,
        index: usize,
        substitution: &HashMap<String, MagType>,
        types: &mut BTreeMap<usize, Result<MagType, MagError>>,
    ) -> bool {
        let (env, scopes) = self.context;
        let parameter = substitute_fully(&self.params[index], substitution);
        let actual = types.entry(index).or_insert_with(|| {
            compile_expr(env, scopes, &self.expressions[index], None).map(|argument| argument.ty)
        });
        actual.as_ref().map_or(true, |actual| {
            compatible_with_bindable(
                env,
                actual,
                &parameter,
                &mut substitution.clone(),
                &self.bindable,
            )
            .is_ok()
        })
    }

    fn parameter_name(&self, index: usize) -> Option<String> {
        self.parameter_names
            .and_then(|names| names.get(index))
            .cloned()
    }

    /// Checks the arguments in `order`. They are solved together: one that
    /// cannot be typed while its parameter still has undetermined type arguments
    /// waits until the others have contributed their constraints.
    fn check_all(
        &self,
        order: impl Iterator<Item = usize>,
        call: &mut CallArgs,
    ) -> Result<(), Box<CallArgumentFailure>> {
        for index in order {
            let known = call.substitution.len();
            match self.check(index, call) {
                Ok(()) => {}
                Err(failure) if !internal_type_variables(&failure.expected).is_empty() => {
                    call.waiting.push((index, known, failure));
                }
                Err(failure) => return Err(failure),
            }
        }
        let mut progressed = true;
        while progressed {
            progressed = false;
            for (index, known, failure) in std::mem::take(&mut call.waiting) {
                if call.substitution.len() == known {
                    call.waiting.push((index, known, failure));
                    continue;
                }
                let known = call.substitution.len();
                match self.check(index, call) {
                    Ok(()) => progressed = true,
                    Err(failure) => call.waiting.push((index, known, failure)),
                }
            }
        }
        Ok(())
    }

    /// Checks every argument except the lambdas.
    fn start(&self, seed: HashMap<String, MagType>) -> Result<CallArgs, Box<CallArgumentFailure>> {
        let mut call = CallArgs {
            args: vec![None; self.params.len()],
            checked_arguments: 0,
            substitution: seed,
            waiting: Vec::new(),
        };
        let mut order = (0..self.params.len())
            .filter(|index| resulting_lambda(&self.expressions[*index]).is_none())
            .collect::<Vec<_>>();
        order.sort_by_key(|index| contains_union(&self.params[*index]));
        self.check_all(order.into_iter(), &mut call)?;
        Ok(call)
    }

    /// Checks the lambdas, whose parameter types come from the other arguments
    /// and then from the expected result type, and completes the call.
    fn finish(&self, mut call: CallArgs) -> Result<CompiledCallArgs, Box<CallArgumentFailure>> {
        if self.takes_lambda() {
            self.expect_result(&mut call.substitution);
            let lambdas = (0..self.params.len())
                .filter(|index| resulting_lambda(&self.expressions[*index]).is_some());
            self.check_all(lambdas, &mut call)?;
        }
        let CallArgs {
            args,
            checked_arguments,
            substitution,
            waiting,
        } = call;
        // A lambda that still lacks a type may only be waiting for an argument
        // with a mistake in it.
        if let Some((_, _, failure)) = waiting
            .into_iter()
            .min_by_key(|(_, _, failure)| failure.needs_context())
        {
            return Err(failure);
        }
        let failure = |index: usize, expected, actual, error| {
            Box::new(CallArgumentFailure {
                index,
                name: self.parameter_name(index),
                checked_arguments,
                expected,
                actual,
                conflicting_hole: None,
                located: None,
                error,
            })
        };
        let args = args
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                let expected = self.params.first().cloned().unwrap_or(MagType::Unit);
                failure(
                    0,
                    expected,
                    None,
                    "internal error: unchecked call argument".into(),
                )
            })?;
        let (env, _) = self.context;
        for (index, (argument, parameter)) in args.iter().zip(&self.params).enumerate() {
            let expected = substitute(parameter, &substitution);
            if let Err(error) =
                check_equality_specialization(env, argument, &expected, &substitution)
            {
                return Err(failure(
                    index,
                    expected,
                    Some(argument.ty.clone()),
                    error.to_string(),
                ));
            }
        }
        Ok((args, substitution))
    }
}

/// A candidate of an overloaded call and the arguments checked for it so far.
struct CallAttempt<'a> {
    origin: CallCandidate<'a>,
    site: CallSite<'a>,
    type_bindings: BTreeMap<String, MagType>,
    /// The arguments except the lambdas, unless one of them does not fit.
    started: Option<CallArgs>,
    /// Why they do not fit without the expected result type.
    failure: Option<Box<CallArgumentFailure>>,
}

impl CallAttempt<'_> {
    /// Whether everything known before the lambdas are checked fits.
    fn may_match(&self, types: &mut BTreeMap<usize, Result<MagType, MagError>>) -> bool {
        let Some(call) = &self.started else {
            return false;
        };
        let mut substitution = call.substitution.clone();
        let arguments = self.site.expressions.iter().zip(&self.site.params);
        self.site.expect_result(&mut substitution)
            && call
                .waiting
                .iter()
                .all(|(index, _, _)| self.site.may_fit_later(*index, &substitution, types))
            && arguments
                .filter_map(|(expression, parameter)| {
                    let lambda = resulting_lambda(expression)?;
                    Some((lambda, substitute_fully(parameter, &substitution)))
                })
                .all(|(lambda, parameter)| match parameter {
                    MagType::Function(params, _) => params.len() == lambda.params.len(),
                    MagType::Var(name) => name.starts_with('\0'),
                    _ => false,
                })
    }
}

/// Settles which overload a call with lambdas means before their bodies are
/// checked, so that a body never decides it. As among finished matches, the only
/// candidate without type parameters is preferred.
fn choose_before_lambdas(
    name: &str,
    expressions: &[Expr],
    attempts: &mut Vec<CallAttempt<'_>>,
) -> Result<(), MagError> {
    let lambda = expressions.iter().find_map(resulting_lambda);
    let Some(lambda) = lambda.filter(|_| attempts.len() > 1) else {
        return Ok(());
    };
    let is_generic =
        |attempt: &CallAttempt<'_>| !attempt.origin.candidate.generic_binders.is_empty();
    let mut types = BTreeMap::new();
    let fits = attempts
        .iter()
        .map(|attempt| attempt.may_match(&mut types))
        .collect::<Vec<_>>();
    let fitting = || {
        let attempts = attempts.iter().zip(&fits);
        attempts.filter_map(|(attempt, fits)| fits.then_some(attempt))
    };
    if fitting().count() < 2 {
        return Ok(());
    }
    if fitting().filter(|attempt| !is_generic(attempt)).count() == 1 {
        let mut fits = fits.into_iter();
        attempts.retain(|attempt| !(fits.next().unwrap_or(false) && is_generic(attempt)));
        return Ok(());
    }
    // An argument without a type of its own is what leaves the overload open.
    if let Some(error) = types.into_values().find_map(Result::err) {
        return Err(error);
    }
    let signatures = fitting()
        .map(|attempt| written_type(&attempt.origin.candidate.ty))
        .collect::<Vec<_>>();
    let unknown = vec!["_".to_owned(); lambda.params.len()];
    Err(lambda_error(
        lambda,
        lambda.place.span,
        format!(
            "this lambda does not say which {name} is called: {}; {}",
            signatures.join(" or "),
            suggested_lambda_type(lambda, &unknown, None),
        ),
    ))
}

fn conflicting_explicit_hole(
    env: &Env,
    actual: &MagType,
    parameter: &MagType,
    substitution: &HashMap<String, MagType>,
    bindable: &HashSet<String>,
    holes: &[InferredTypeArgumentHole],
) -> Option<(usize, String)> {
    let parameter_variables = {
        let mut variables = HashSet::new();
        collect_vars(parameter, &mut variables);
        variables
    };
    let relevant = holes
        .iter()
        .filter(|(_, _, variable)| {
            parameter_variables.contains(variable) && substitution.contains_key(variable)
        })
        .collect::<Vec<_>>();
    if relevant.is_empty() {
        return None;
    }
    let mut without_hole_bindings = substitution.clone();
    for (_, _, variable) in &relevant {
        without_hole_bindings.remove(variable);
    }
    compatible_with_bindable(env, actual, parameter, &mut without_hole_bindings, bindable).ok()?;
    relevant
        .first()
        .map(|(index, binder, _)| (*index, binder.clone()))
}

fn compile_artifact_expr(
    env: &Env,
    scopes: &[CheckedScope],
    expression: &Expr,
) -> Result<CheckedExpr, MagError> {
    match expression {
        Expr::Fields(fields) => {
            let mut names = HashSet::new();
            let mut checked_fields = Vec::with_capacity(fields.len());
            for (name, value) in fields {
                if !names.insert(name) {
                    return Err(MagError::Type(format!("duplicate artifact field {name}")));
                }
                checked_fields.push((name.clone(), compile_artifact_expr(env, scopes, value)?));
            }
            Ok(checked(
                MagType::JsonValue,
                CheckedExprKind::Fields(checked_fields),
            ))
        }
        Expr::Vector(items) => Ok(checked(
            MagType::JsonValue,
            CheckedExprKind::Vector(
                items
                    .iter()
                    .map(|item| compile_artifact_expr(env, scopes, item))
                    .collect::<Result<_, _>>()?,
            ),
        )),
        _ => compile_expr(env, scopes, expression, None),
    }
}

fn compile_builtin_call(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    id: BindingId,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if name == "__map_empty" && expressions.len() == 1 {
        let Some(MagType::Map(key_type, _)) = expected else {
            return Err(MagError::Type(
                "one-argument __map_empty requires an expected Map type".into(),
            ));
        };
        require_equality_admissible(env, key_type)?;
        let key = compile_expr(
            env,
            scopes,
            &expressions[0],
            Some(&MagType::TypeTag(key_type.clone())),
        )?;
        let output = expected.cloned().unwrap_or_else(|| unreachable!());
        return Ok(checked(
            output.clone(),
            CheckedExprKind::Call {
                callee: Box::new(checked(
                    MagType::Function(vec![key.ty.clone()], Box::new(output.clone())),
                    CheckedExprKind::BindingRef(id),
                )),
                args: vec![key],
                type_bindings: BTreeMap::new(),
            },
        ));
    }
    if name == "canonical" && expressions.len() != 1 {
        return Err(MagError::Arity {
            expected: 1,
            got: expressions.len(),
        });
    }
    if name == "artifact" {
        if expressions.len() != 1 {
            return Err(MagError::Arity {
                expected: 1,
                got: expressions.len(),
            });
        }
        let data = compile_artifact_expr(env, scopes, &expressions[0])?;
        let result = MagType::Artifact;
        return Ok(checked(
            result.clone(),
            CheckedExprKind::Call {
                callee: Box::new(checked(
                    MagType::Function(vec![data.ty.clone()], Box::new(result.clone())),
                    CheckedExprKind::BindingRef(id),
                )),
                args: vec![data],
                type_bindings: BTreeMap::new(),
            },
        ));
    }
    if name == "str" {
        let args = expressions
            .iter()
            .map(|expression| compile_expr(env, scopes, expression, None))
            .collect::<Result<Vec<_>, _>>()?;
        let result = MagType::String;
        return Ok(checked(
            result.clone(),
            CheckedExprKind::Call {
                callee: Box::new(checked(
                    MagType::Function(
                        args.iter().map(|argument| argument.ty.clone()).collect(),
                        Box::new(result.clone()),
                    ),
                    CheckedExprKind::BindingRef(id),
                )),
                args,
                type_bindings: BTreeMap::new(),
            },
        ));
    }
    if matches!(
        name,
        "map" | "filter" | "flat_map" | "sort_by" | "group_by" | "indexed_map"
    ) {
        return compile_collection_builtin(env, scopes, name, id, expressions, expected);
    }
    if name == "fold" {
        return compile_fold_builtin(env, scopes, id, expressions, expected);
    }
    let mut args = Vec::<CheckedExpr>::with_capacity(expressions.len());
    for expression in expressions {
        let field = match (name, args.as_slice(), expressions) {
            ("assoc", [record, _], [_, Expr::Str(field), _]) => {
                field_type(env, &record.ty, Some(field))
            }
            _ => None,
        };
        args.push(compile_expr(env, scopes, expression, field.as_ref())?);
    }
    if let ("=" | "or" | "concat", [left, right]) = (name, args.as_mut_slice()) {
        if let Ok(common) = common_type(env, &left.ty, &right.ty) {
            settle(env, left, &common);
            settle(env, right, &common);
        }
    }
    let result = infer_builtin(env, name, expressions, |index| {
        args.get(index)
            .map(|argument| argument.ty.clone())
            .ok_or(MagError::Arity {
                expected: index + 1,
                got: args.len(),
            })
    })?;
    let callee_type = MagType::Function(
        args.iter().map(|argument| argument.ty.clone()).collect(),
        Box::new(result.clone()),
    );
    Ok(checked(
        result,
        CheckedExprKind::Call {
            callee: Box::new(checked(callee_type, CheckedExprKind::BindingRef(id))),
            args,
            type_bindings: BTreeMap::new(),
        },
    ))
}

fn compile_collection_builtin(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    id: BindingId,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if expressions.len() != 2 {
        return Err(MagError::Arity {
            expected: 2,
            got: expressions.len(),
        });
    }
    let mut collection = compile_expr(env, scopes, &expressions[1], None)?;
    let MagType::List(item) = &collection.ty else {
        return Err(MagError::Type(format!("{name} expects List")));
    };
    let callback_result = match name {
        "filter" => MagType::Bool,
        "sort_by" | "group_by" => MagType::String,
        "map" => match expected {
            Some(MagType::List(result)) => (**result).clone(),
            _ => MagType::Var("\0builtin.result".into()),
        },
        "flat_map" => expected
            .cloned()
            .unwrap_or_else(|| MagType::List(Box::new(MagType::Var("\0builtin.result".into())))),
        "indexed_map" => match expected {
            Some(MagType::List(result)) => (**result).clone(),
            _ => MagType::Var("\0builtin.result".into()),
        },
        _ => unreachable!(),
    };
    let callback_params = if name == "indexed_map" {
        vec![MagType::Int, (**item).clone()]
    } else {
        vec![(**item).clone()]
    };
    let callback_expected = MagType::Function(callback_params, Box::new(callback_result));
    let callback =
        compile_expr(env, scopes, &expressions[0], Some(&callback_expected)).map_err(|error| {
            match name {
                _ if matches!(error, MagError::Syntax(_)) => error,
                "sort_by" | "group_by" => {
                    MagError::Type(format!("{name} callback must return String: {error}"))
                }
                "filter" => MagError::Type(format!("filter callback must return Bool: {error}")),
                _ => error,
            }
        })?;
    let MagType::Function(params, result) = &callback.ty else {
        unreachable!("callback expectation guarantees a function")
    };
    if let Some(item) = params.last() {
        settle(env, &mut collection, &MagType::List(Box::new(item.clone())));
    }
    let output = match name {
        "filter" | "sort_by" => collection.ty.clone(),
        "group_by" => MagType::Map(Box::new(MagType::String), Box::new(collection.ty.clone())),
        "flat_map" => (**result).clone(),
        "map" | "indexed_map" => MagType::List(result.clone()),
        _ => unreachable!(),
    };
    let callee_type = MagType::Function(
        vec![callback.ty.clone(), collection.ty.clone()],
        Box::new(output.clone()),
    );
    Ok(checked(
        output,
        CheckedExprKind::Call {
            callee: Box::new(checked(callee_type, CheckedExprKind::BindingRef(id))),
            args: vec![callback, collection],
            type_bindings: BTreeMap::new(),
        },
    ))
}

fn compile_fold_builtin(
    env: &Env,
    scopes: &[CheckedScope],
    id: BindingId,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if expressions.len() != 3 {
        return Err(MagError::Arity {
            expected: 3,
            got: expressions.len(),
        });
    }
    let mut init = compile_expr(env, scopes, &expressions[1], None)?;
    if leaves_type_open(&init.ty) {
        // An initial `[]` is a state of the type the fold returns, or of the
        // type its callback takes.
        let state = match expected {
            Some(expected) if !leaves_type_open(expected) => Some(expected.clone()),
            _ if resulting_lambda(&expressions[0]).is_some() => None,
            _ => match compile_expr(env, scopes, &expressions[0], None)?.ty {
                MagType::Function(params, _) => params.into_iter().next(),
                _ => None,
            },
        };
        if let Some(state) = state {
            init = compile_expr(env, scopes, &expressions[1], Some(&state)).unwrap_or(init);
        }
    }
    let mut collection = compile_expr(env, scopes, &expressions[2], None)?;
    let MagType::List(item) = &collection.ty else {
        return Err(MagError::Type("fold expects List".into()));
    };
    let callback_expected = MagType::Function(
        vec![init.ty.clone(), (**item).clone()],
        Box::new(init.ty.clone()),
    );
    let callback = compile_expr(env, scopes, &expressions[0], Some(&callback_expected))?;
    if let MagType::Function(params, _) = &callback.ty {
        if let [state, item] = params.as_slice() {
            settle(env, &mut init, state);
            settle(env, &mut collection, &MagType::List(Box::new(item.clone())));
        }
    }
    let output = init.ty.clone();
    let callee_type = MagType::Function(
        vec![callback.ty.clone(), init.ty.clone(), collection.ty.clone()],
        Box::new(output.clone()),
    );
    Ok(checked(
        output,
        CheckedExprKind::Call {
            callee: Box::new(checked(callee_type, CheckedExprKind::BindingRef(id))),
            args: vec![callback, init, collection],
            type_bindings: BTreeMap::new(),
        },
    ))
}

#[derive(Clone)]
struct ParsedFunction {
    type_params: Vec<String>,
    params: Vec<(String, MagType)>,
    result: MagType,
    body: Vec<BlockItem>,
}

fn parse_function(
    env: &Env,
    scopes: &[CheckedScope],
    function: &Function,
) -> Result<ParsedFunction, MagError> {
    let mut vars = visible_type_variables(scopes);
    vars.extend(function.type_params.iter().cloned());
    Ok(ParsedFunction {
        type_params: function.type_params.clone(),
        params: function
            .params
            .iter()
            .map(|parameter| {
                Ok((
                    parameter.name.clone(),
                    resolve_type(env, &parameter.ty, &vars)?,
                ))
            })
            .collect::<Result<Vec<_>, MagError>>()?,
        result: resolve_type(env, &function.result, &vars)?,
        body: function.body.clone(),
    })
}

fn compile_function(
    env: &Env,
    scopes: &[CheckedScope],
    name: Option<&str>,
    authored: &Function,
    expected: Option<&MagType>,
    binding_id: Option<BindingId>,
) -> Result<CheckedExpr, MagError> {
    let function = parse_function(env, scopes, authored)?;
    let signature = MagType::Function(
        function.params.iter().map(|(_, ty)| ty.clone()).collect(),
        Box::new(function.result.clone()),
    );
    if let Some(expected) = expected {
        compatible_static(env, &signature, expected, &mut HashMap::new())
            .map_err(MagError::Type)?;
    }
    let mut parameter_scope = CheckedScope::default();
    if !function.type_params.is_empty() {
        Arc::make_mut(&mut parameter_scope).insert(
            TYPE_BINDER_SCOPE_KEY.into(),
            vec![CheckedCandidate {
                id: BindingId(u64::MAX),
                ty: MagType::Product(
                    function
                        .type_params
                        .iter()
                        .cloned()
                        .map(MagType::Var)
                        .collect(),
                ),
                generic_binders: vec![],
                parameter_names: None,
                contributes_type_vars: true,
            }],
        );
    }
    let checked_params = bind_parameters(
        env,
        scopes,
        &mut parameter_scope,
        function.params.into_iter(),
    )?;
    let mut body_scopes = scopes.to_vec();
    body_scopes.push(parameter_scope);
    let (body, equality_variables) = with_equality_obligation_scope(|| {
        compile_block_in(
            env,
            &body_scopes,
            &function.body,
            Some(&function.result),
            true,
        )
    })?;
    record_equality_variables(
        equality_variables
            .iter()
            .filter(|variable| !function.type_params.contains(variable))
            .cloned(),
    );
    let equality_params = function
        .type_params
        .iter()
        .filter(|parameter| equality_variables.contains(*parameter))
        .cloned()
        .collect::<Vec<_>>();
    if let Some(id) = binding_id {
        env.set_equality_requirements(
            id,
            equality_params.iter().cloned().map(MagType::Var).collect(),
        );
    }
    let actual = body
        .expressions
        .last()
        .map(|expression| expression.ty.clone())
        .unwrap_or(MagType::Unit);
    compatible_static(env, &actual, &function.result, &mut HashMap::new()).map_err(|message| {
        MagError::Type(format!(
            "function {}returns {actual}, declared {}: {message}",
            name.map(|name| format!("{name} ")).unwrap_or_default(),
            function.result
        ))
    })?;
    Ok(checked(
        signature,
        CheckedExprKind::Function(Arc::new(CheckedFn {
            name: name.map(str::to_owned),
            type_params: function.type_params,
            equality_params,
            params: checked_params,
            result: function.result,
            body: Arc::new(body),
        })),
    ))
}

fn bind_parameters(
    env: &Env,
    scopes: &[CheckedScope],
    parameter_scope: &mut CheckedScope,
    params: impl Iterator<Item = (String, MagType)>,
) -> Result<Vec<CheckedParam>, MagError> {
    params
        .map(|(name, ty)| {
            let id = env.allocate_binding_id(&name, Some(ty.clone()));
            let candidate = CheckedCandidate {
                id,
                ty: ty.clone(),
                generic_binders: vec![],
                parameter_names: None,
                contributes_type_vars: false,
            };
            insert_checked_candidate(env, scopes, parameter_scope, &name, candidate)?;
            Ok(CheckedParam { id, name, ty })
        })
        .collect()
}

/// Checks a lambda against the function type its context expects. The context
/// must say every parameter type; the parts of the result type it leaves open
/// are taken from the body.
fn compile_lambda(
    env: &Env,
    scopes: &[CheckedScope],
    lambda: &Lambda,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let (params, result) = match expected {
        Some(MagType::Function(params, result)) => (params.as_slice(), Some(result.as_ref())),
        Some(MagType::Var(name)) if name.starts_with('\0') => (&[][..], None),
        None => (&[][..], None),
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
                parameter.name,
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
    let params = params.to_vec();
    let function = check_lambda_body(env, scopes, lambda, params.clone(), &returned)?;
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
fn compile_lambda_call(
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
    let function = check_lambda_body(env, scopes, lambda, params.clone(), &returned)?;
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
    params: Vec<MagType>,
    returned: &MagType,
) -> Result<CheckedFn, MagError> {
    let mut parameter_scope = CheckedScope::default();
    let names = lambda.params.iter().map(|parameter| parameter.name.clone());
    let params = bind_parameters(env, scopes, &mut parameter_scope, names.zip(params))?;
    let mut body_scopes = scopes.to_vec();
    body_scopes.push(parameter_scope);
    // A bare variable expects nothing, and says so to what needs a context.
    let body_expected =
        Some(returned).filter(|ty| !matches!(ty, MagType::Var(name) if name.starts_with('\0')));
    let (mut body, equality_variables) = with_equality_obligation_scope(|| {
        compile_block_in(env, &body_scopes, &lambda.body, body_expected, false)
    })?;
    record_equality_variables(equality_variables);
    let actual = body
        .expressions
        .last()
        .map_or(MagType::Unit, |expression| expression.ty.clone());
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

fn fresh_lambda_variable() -> MagType {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    MagType::Var(format!(
        "\0lambda{}.",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

fn with_fresh_variables(ty: &MagType) -> MagType {
    let variables = internal_type_variables(ty)
        .into_iter()
        .map(|name| (name, fresh_lambda_variable()))
        .collect();
    substitute(ty, &variables)
}

const LAMBDA_CONTEXT_CODE: &str = "MAG3001";
const FIELD_CODE: &str = "MAG3002";

/// Whether checking failed because the context doesn't say the type of a lambda.
fn needs_context(error: &MagError) -> bool {
    matches!(error, MagError::Syntax(diagnostic) if diagnostic.code == LAMBDA_CONTEXT_CODE)
}

fn lambda_error(lambda: &Lambda, span: ByteSpan, message: String) -> MagError {
    located_error(LAMBDA_CONTEXT_CODE, &lambda.place, span, message)
}

fn located_error(code: &'static str, place: &Place, span: ByteSpan, message: String) -> MagError {
    MagError::Syntax(Box::new(SyntaxDiagnostic::new(
        code,
        "typecheck",
        message,
        &place.source,
        span,
        None,
    )))
}

fn suggested_lambda_type(lambda: &Lambda, params: &[String], result: Option<&MagType>) -> String {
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

/// A type as a program writes it, with `_` for what is not known.
fn written_type(ty: &MagType) -> String {
    let list = |types: &[MagType]| {
        types
            .iter()
            .map(written_type)
            .collect::<Vec<_>>()
            .join(", ")
    };
    match ty {
        MagType::Var(name) if name.starts_with('\0') => "_".into(),
        MagType::EmptyList => "List<_>".into(),
        MagType::Named(name, arguments) => {
            let own = format!("{}.", crate::env::PROGRAM);
            let name = name.strip_prefix(&own).unwrap_or(name);
            if arguments.is_empty() {
                name.into()
            } else {
                format!("{name}<{}>", list(arguments))
            }
        }
        MagType::TypeTag(item) => format!("TypeTag<{}>", written_type(item)),
        MagType::List(item) => format!("List<{}>", written_type(item)),
        MagType::Set(item) => format!("Set<{}>", written_type(item)),
        MagType::Map(key, value) => format!("Map<{}, {}>", written_type(key), written_type(value)),
        MagType::Product(items) => format!("({})", list(items)),
        MagType::Function(params, result) => {
            format!("fn({}) -> {}", list(params), written_type(result))
        }
        _ => ty.to_string(),
    }
}

fn parse_checked_type(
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
            let declaration = match env.lookup(constructor)? {
                Value::TypeDecl(declaration) => declaration,
                _ => {
                    return Err(MagError::Type(format!(
                        "{constructor} is not a declared type"
                    )))
                }
            };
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
            match (declaration.body, arguments.as_slice()) {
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
                    let substitutions = declaration.params.iter().cloned().zip(arguments).collect();
                    expand_transparent_alias(env, &substitute(&body, &substitutions))
                }
                _ => Ok(MagType::Named(declaration.name, arguments)),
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

fn expand_transparent_alias(env: &Env, ty: &MagType) -> Result<MagType, MagError> {
    let MagType::Named(name, arguments) = ty else {
        return Ok(ty.clone());
    };
    let Some(declaration) = env.type_decl(name) else {
        return Ok(ty.clone());
    };
    let TypeDeclBody::TransparentAlias(body) = declaration.body else {
        return Ok(ty.clone());
    };
    let substitutions = declaration
        .params
        .into_iter()
        .zip(arguments.iter().cloned())
        .collect();
    expand_transparent_alias(env, &substitute(&body, &substitutions))
}

fn visible_type_variables(scopes: &[CheckedScope]) -> HashSet<String> {
    let mut variables = HashSet::new();
    for candidate in scopes.iter().flat_map(|scope| scope.values()).flatten() {
        if candidate.contributes_type_vars {
            collect_vars(&candidate.ty, &mut variables);
        }
    }
    variables
}

fn has_type_variables(ty: &MagType) -> bool {
    let mut variables = HashSet::new();
    collect_vars(ty, &mut variables);
    !variables.is_empty()
}

fn contains_union(ty: &MagType) -> bool {
    match ty {
        MagType::Var(_) => true,
        MagType::Named(_, arguments) | MagType::Product(arguments) => {
            arguments.iter().any(contains_union)
        }
        MagType::TypeTag(value) | MagType::List(value) | MagType::Set(value) => {
            contains_union(value)
        }
        MagType::Map(key, value) => contains_union(key) || contains_union(value),
        MagType::Function(parameters, result) => {
            parameters.iter().any(contains_union) || contains_union(result)
        }
        _ => false,
    }
}

/// One use of a generic binding. Its type parameters become inference variables
/// of that use alone, so a call inside an argument of the same function never
/// shares a variable with the call around it.
#[derive(Clone, Copy)]
struct Instance(u64);

impl Instance {
    fn fresh() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    fn variable(&self, index: usize, binder: &str) -> String {
        // The closing dot keeps one name from being a prefix of another.
        format!("\0use{}.{index}.{binder}.", self.0)
    }

    /// The name a variable's parameter has in the declaration.
    fn binder(variable: &str) -> Option<&str> {
        let mut parts = variable.strip_prefix("\0use")?.splitn(3, '.');
        parts.nth(2)?.strip_suffix('.')
    }

    /// The type parameters of `candidate` paired with this use's variables.
    fn substitution(&self, candidate: &CheckedCandidate) -> HashMap<String, MagType> {
        candidate
            .generic_binders
            .iter()
            .enumerate()
            .map(|(index, binder)| (binder.clone(), MagType::Var(self.variable(index, binder))))
            .collect()
    }

    /// Writes this use's variables under the names their parameters have in
    /// the declaration.
    fn name_variables(&self, candidate: &CheckedCandidate, message: &str) -> String {
        candidate
            .generic_binders
            .iter()
            .enumerate()
            .fold(message.to_owned(), |message, (index, binder)| {
                message.replace(&self.variable(index, binder), binder)
            })
    }
}

fn instantiated_equality_requirements(
    env: &Env,
    candidate: &CheckedCandidate,
    instance: Instance,
) -> Vec<MagType> {
    let substitutions = instance.substitution(candidate);
    let mut requirements = env.equality_requirements(candidate.id);
    if requirements.is_empty() {
        if let Ok(Value::Fn(function)) = env.ready_binding(candidate.id) {
            requirements = function
                .equality_params
                .iter()
                .cloned()
                .map(MagType::Var)
                .collect();
        }
    }
    requirements
        .iter()
        .map(|requirement| substitute(requirement, &substitutions))
        .collect()
}

type InferredTypeArgumentHole = (usize, String, String);
type InstantiatedCallCandidate = (
    MagType,
    HashSet<String>,
    Vec<InferredTypeArgumentHole>,
    BTreeMap<String, MagType>,
);

fn instantiate_call_candidate(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    candidate: &CheckedCandidate,
    explicit_type_args: Option<&[TypeArgument]>,
    instance: Instance,
) -> Result<InstantiatedCallCandidate, MagError> {
    let Some(arguments) = explicit_type_args else {
        let (ty, bindable) = instantiate_candidate(candidate, instance);
        let bindings = instance.substitution(candidate).into_iter().collect();
        return Ok((ty, bindable, Vec::new(), bindings));
    };
    if arguments.len() != candidate.generic_binders.len() {
        return Err(MagError::Type(format!(
            "generic call {name} expects exactly {} type arguments, got {}",
            candidate.generic_binders.len(),
            arguments.len()
        )));
    }
    let mut substitutions = HashMap::new();
    let mut bindable = HashSet::new();
    let mut holes = Vec::new();
    for (index, (binder, argument)) in candidate.generic_binders.iter().zip(arguments).enumerate() {
        let ty = match argument {
            TypeArgument::Explicit(ty) => parse_checked_type(env, scopes, ty)?,
            TypeArgument::Infer => {
                let variable = instance.variable(index, binder);
                bindable.insert(variable.clone());
                holes.push((index, binder.clone(), variable.clone()));
                MagType::Var(variable)
            }
        };
        substitutions.insert(binder.clone(), ty);
    }
    let bindings = substitutions
        .iter()
        .map(|(name, ty)| (name.clone(), ty.clone()))
        .collect();
    Ok((
        substitute(&candidate.ty, &substitutions),
        bindable,
        holes,
        bindings,
    ))
}

fn validate_inferred_holes(
    name: &str,
    holes: &[InferredTypeArgumentHole],
    substitution: &HashMap<String, MagType>,
) -> Result<(), MagError> {
    let unresolved = holes
        .iter()
        .filter_map(|(index, binder, variable)| {
            let resolved = substitute(&MagType::Var(variable.clone()), substitution);
            (!internal_type_variables(&resolved).is_empty())
                .then(|| format!("position {} ({binder})", index + 1))
        })
        .collect::<Vec<_>>();
    if unresolved.is_empty() {
        Ok(())
    } else {
        Err(MagError::Type(format!(
            "cannot infer explicit type argument hole for {name} at {}",
            unresolved.join(", ")
        )))
    }
}

fn instantiate_candidate(
    candidate: &CheckedCandidate,
    instance: Instance,
) -> (MagType, HashSet<String>) {
    let substitutions = instance.substitution(candidate);
    let bindable = substitutions
        .values()
        .filter_map(|ty| match ty {
            MagType::Var(name) => Some(name.clone()),
            _ => None,
        })
        .collect();
    (substitute(&candidate.ty, &substitutions), bindable)
}

fn internal_type_variables(ty: &MagType) -> HashSet<String> {
    let mut variables = HashSet::new();
    collect_vars(ty, &mut variables);
    variables.retain(|name| name.starts_with('\0'));
    variables
}

fn canonical_type(ty: &MagType) -> String {
    fn canonicalize(
        ty: &MagType,
        variables: &mut HashMap<String, MagType>,
        next: &mut usize,
    ) -> MagType {
        match ty {
            MagType::Var(name) => variables
                .entry(name.clone())
                .or_insert_with(|| {
                    let variable = MagType::Var(format!("${next}"));
                    *next += 1;
                    variable
                })
                .clone(),
            MagType::Named(name, args) => MagType::Named(
                name.clone(),
                args.iter()
                    .map(|arg| canonicalize(arg, variables, next))
                    .collect(),
            ),
            MagType::TypeTag(item) => {
                MagType::TypeTag(Box::new(canonicalize(item, variables, next)))
            }
            MagType::List(item) => MagType::List(Box::new(canonicalize(item, variables, next))),
            MagType::Set(item) => MagType::Set(Box::new(canonicalize(item, variables, next))),
            MagType::Map(key, value) => MagType::Map(
                Box::new(canonicalize(key, variables, next)),
                Box::new(canonicalize(value, variables, next)),
            ),
            MagType::Product(items) => MagType::Product(
                items
                    .iter()
                    .map(|item| canonicalize(item, variables, next))
                    .collect(),
            ),
            MagType::Function(params, result) => MagType::Function(
                params
                    .iter()
                    .map(|param| canonicalize(param, variables, next))
                    .collect(),
                Box::new(canonicalize(result, variables, next)),
            ),
            _ => ty.clone(),
        }
    }
    canonicalize(ty, &mut HashMap::new(), &mut 0).to_string()
}

pub(crate) fn value_type(value: &Value) -> Option<MagType> {
    match value {
        Value::Unit => Some(MagType::Unit),
        Value::Bool(_) => Some(MagType::Bool),
        Value::Int(_) => Some(MagType::Int),
        Value::Float(_) => Some(MagType::Float),
        Value::Str(_) => Some(MagType::String),
        Value::List(v) if v.is_empty() => Some(MagType::EmptyList),
        Value::List(v) => Some(MagType::List(Box::new(v.first().and_then(value_type)?))),
        Value::Product(v) => Some(MagType::Product(
            v.iter().map(value_type).collect::<Option<Vec<_>>>()?,
        )),
        Value::Fields(_) | Value::ModuleNamespace(_) => None,
        Value::Map(entries) => {
            let (key, value) = entries.first()?;
            Some(MagType::Map(
                Box::new(value_type(key)?),
                Box::new(value_type(value)?),
            ))
        }
        Value::Set(items) => Some(MagType::Set(Box::new(value_type(items.first()?)?))),
        Value::Fn(f) => Some(MagType::Function(
            f.param_types.clone(),
            Box::new(f.return_type.clone()),
        )),
        Value::Type(t) => Some(t.clone()),
        Value::TypeDecl(d) => Some(MagType::Named(d.name.clone(), vec![])),
        Value::TypeTag(ty) => Some(MagType::TypeTag(Box::new(ty.to_mag_type()))),
        Value::TypeDescriptor(_) => Some(MagType::TypeDescriptor),
        Value::TypeSchema(_) => Some(MagType::TypeSchema),
        Value::SemanticTypeId(_) => Some(MagType::SemanticTypeId),
        Value::PackedValue(_) => Some(MagType::PackedValue),
        Value::JsonValue(_) => Some(MagType::JsonValue),
        Value::HostInputs(_) => Some(MagType::HostInputs),
        Value::Artifact(_) => Some(MagType::Artifact),
        Value::Adt { owner, .. } => Some(owner.clone()),
        Value::Typed(_, ty) => Some(ty.clone()),
        Value::BuiltinFn(_) => None,
    }
}

pub(crate) fn canonical_value_type(value: &Value) -> Option<String> {
    if let Value::Typed(function, _) = value {
        if matches!(function.as_ref(), Value::Fn(_)) {
            return canonical_value_type(function);
        }
    }
    if let Value::Type(ty) = value {
        return Some(format!("Type<{ty}>"));
    }
    if let Value::Fn(function) = value {
        let substitutions = function
            .type_params
            .iter()
            .enumerate()
            .map(|(index, name)| (name.clone(), MagType::Var(format!("${index}"))))
            .collect::<HashMap<_, _>>();
        let params = function
            .param_types
            .iter()
            .map(|ty| substitute(ty, &substitutions).to_string())
            .collect::<Vec<_>>()
            .join(",");
        let result = substitute(&function.return_type, &substitutions);
        return Some(format!(
            "forall[{}].Fn({params})->{result}",
            function.type_params.len()
        ));
    }
    value_type(value).map(|ty| ty.to_string())
}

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
        let substitutions = decl
            .params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect();
        match decl.body {
            TypeDeclBody::Fields(crate::checked::FieldTypes { types: fields, .. }) => Some(
                fields
                    .iter()
                    .map(|(name, ty)| (name.clone(), substitute(ty, &substitutions)))
                    .collect(),
            ),
            TypeDeclBody::TransparentAlias(body) | TypeDeclBody::Alias(body) => {
                resolve(env, &substitute(&body, &substitutions), visiting)
            }
            TypeDeclBody::Adt(_) | TypeDeclBody::Native => None,
        }
    }
    resolve(env, ty, &mut HashSet::new())
}

/// The type of `value.field` for a value of type `ty`.
fn record_field(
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
        (None, MagType::Var(name)) if name.starts_with('\0') => format!(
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

fn compile_field(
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

fn field_type(env: &Env, ty: &MagType, key: Option<&str>) -> Option<MagType> {
    match ty {
        MagType::JsonValue => Some(MagType::JsonValue),
        _ => key.and_then(|key| named_field_types(env, ty)?.get(key).cloned()),
    }
}

fn compatible(
    env: &Env,
    actual: &MagType,
    expected: &MagType,
    subst: &mut HashMap<String, MagType>,
) -> Result<(), String> {
    compatible_in(env, actual, expected, subst, None)
}

fn compatible_static(
    env: &Env,
    actual: &MagType,
    expected: &MagType,
    subst: &mut HashMap<String, MagType>,
) -> Result<(), String> {
    let mut bindable = internal_type_variables(actual);
    bindable.extend(internal_type_variables(expected));
    compatible_in(env, actual, expected, subst, Some(&bindable))
}

fn compatible_with_bindable(
    env: &Env,
    actual: &MagType,
    expected: &MagType,
    subst: &mut HashMap<String, MagType>,
    bindable: &HashSet<String>,
) -> Result<(), String> {
    let mut active = bindable.clone();
    active.extend(internal_type_variables(actual));
    active.extend(internal_type_variables(expected));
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
        let mut open = internal_type_variables(target)
            .into_iter()
            .collect::<Vec<_>>();
        while let Some(variable) = open.pop() {
            if variable == name {
                return Err(format!("{name} cannot be {ty}, which contains it"));
            }
            if let Some(bound) = subst.get(&variable).filter(|_| !seen.contains(&variable)) {
                open.extend(internal_type_variables(bound));
            }
            seen.insert(variable);
        }
    }
    subst.insert(name.to_owned(), ty.clone());
    Ok(())
}

fn compatible_in(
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
                    .map_err(|_| format!("{name} was {bound}, got {actual}"));
            }
            return bind_variable(name, actual, subst);
        }
        if actual == expected {
            return Ok(());
        }
    }
    if let MagType::Var(name) = actual {
        if bindable.is_some_and(|bindable| bindable.contains(name)) {
            if let Some(bound) = subst.get(name) {
                let bound = bound.clone();
                return compatible_in(env, &bound, expected, subst, bindable)
                    .map_err(|_| format!("{name} was {bound}, expected {expected}"));
            }
            return bind_variable(name, expected, subst);
        }
    }
    if matches!(expected, MagType::Var(_)) {
        return Err(format!("expected {expected}, got {actual}"));
    }
    if actual == expected {
        return Ok(());
    }
    if matches!(actual, MagType::Never) {
        return Ok(());
    }
    if matches!(actual, MagType::EmptyList) && matches!(expected, MagType::List(_)) {
        return Ok(());
    }
    if let (Ok(actual), Ok(expected)) = (
        crate::types::ConcreteType::resolve(env, actual),
        crate::types::ConcreteType::resolve(env, expected),
    ) {
        return expected.accepts(&actual).then_some(()).ok_or_else(|| {
            if matches!(expected, crate::types::ConcreteType::Named { .. }) {
                format!(
                    "expected nominal {expected:?}, got {actual:?}; use as for explicit refinement"
                )
            } else {
                format!("expected {expected:?}, got {actual:?}")
            }
        });
    }
    match expected {
        MagType::Named(expected_name, expected_args) => match actual {
            MagType::Named(actual_name, actual_args)
                if actual_name == expected_name && actual_args.len() == expected_args.len() =>
            {
                for (actual_arg, expected_arg) in actual_args.iter().zip(expected_args) {
                    compatible_in(env, actual_arg, expected_arg, subst, bindable)?;
                }
                Ok(())
            }
            _ => Err(format!(
                "expected nominal {expected}, got {actual}; use as for explicit refinement"
            )),
        },
        MagType::TypeTag(expected_type) => match actual {
            MagType::TypeTag(actual_type) => {
                compatible_in(env, actual_type, expected_type, subst, bindable)
            }
            _ => Err(format!("expected {expected}, got {actual}")),
        },
        MagType::List(e) => match actual {
            MagType::List(a) => compatible_in(env, a, e, subst, bindable),
            _ => Err(format!("expected {expected}, got {actual}")),
        },
        MagType::Set(e) => match actual {
            MagType::Set(a) => compatible_in(env, a, e, subst, bindable),
            _ => Err(format!("expected {expected}, got {actual}")),
        },
        MagType::Map(ek, ev) => match actual {
            MagType::Map(ak, av) => {
                compatible_in(env, ak, ek, subst, bindable)?;
                compatible_in(env, av, ev, subst, bindable)
            }
            _ => Err(format!("expected {expected}, got {actual}")),
        },
        MagType::Product(expected_items) => match actual {
            MagType::Product(actual_items) if actual_items.len() == expected_items.len() => {
                for (actual_item, expected_item) in actual_items.iter().zip(expected_items) {
                    compatible_in(env, actual_item, expected_item, subst, bindable)?;
                }
                Ok(())
            }
            _ => Err(format!("expected {expected}, got {actual}")),
        },
        MagType::Function(ep, er) => match actual {
            MagType::Function(ap, ar) if ap.len() == ep.len() => {
                for (a, e) in ap.iter().zip(ep) {
                    compatible_in(env, a, e, subst, bindable)?;
                }
                compatible_in(env, ar, er, subst, bindable)
            }
            _ => Err(format!("expected {expected}, got {actual}")),
        },
        _ => Err(format!("expected {expected}, got {actual}")),
    }
}
pub(crate) fn substitute(ty: &MagType, subst: &HashMap<String, MagType>) -> MagType {
    match ty {
        MagType::Var(n) => subst.get(n).cloned().unwrap_or_else(|| ty.clone()),
        MagType::Named(n, a) => {
            MagType::Named(n.clone(), a.iter().map(|t| substitute(t, subst)).collect())
        }
        MagType::TypeTag(t) => MagType::TypeTag(Box::new(substitute(t, subst))),
        MagType::List(t) => MagType::List(Box::new(substitute(t, subst))),
        MagType::Set(t) => MagType::Set(Box::new(substitute(t, subst))),
        MagType::Map(k, v) => MagType::Map(
            Box::new(substitute(k, subst)),
            Box::new(substitute(v, subst)),
        ),
        MagType::Product(v) => MagType::Product(v.iter().map(|t| substitute(t, subst)).collect()),
        MagType::Function(p, r) => MagType::Function(
            p.iter().map(|t| substitute(t, subst)).collect(),
            Box::new(substitute(r, subst)),
        ),
        _ => ty.clone(),
    }
}

fn collect_vars(ty: &MagType, out: &mut HashSet<String>) {
    match ty {
        MagType::Var(name) => {
            out.insert(name.clone());
        }
        MagType::Named(_, args) | MagType::Product(args) => {
            for arg in args {
                collect_vars(arg, out);
            }
        }
        MagType::List(item) | MagType::Set(item) => collect_vars(item, out),
        MagType::TypeTag(item) => collect_vars(item, out),
        MagType::Map(key, value) => {
            collect_vars(key, out);
            collect_vars(value, out);
        }
        MagType::Function(params, result) => {
            for param in params {
                collect_vars(param, out);
            }
            collect_vars(result, out);
        }
        _ => {}
    }
}

#[cfg(test)]
mod builtin_signature_tests {
    use super::*;

    #[test]
    fn every_visible_builtin_has_collision_signatures() {
        let env = Env::new_with_stdlib();
        for &name in BUILTIN_NAMES {
            let signatures = if name == "str" {
                let representative =
                    MagType::Function(vec![MagType::Int], Box::new(MagType::String));
                builtin_overload_types(name, Some(&representative))
            } else {
                builtin_overload_types(name, None)
            };
            assert!(
                !signatures.is_empty(),
                "visible builtin {name} has no signature inventory"
            );
            for signature in signatures {
                assert!(
                    collides_with_builtin(&env, name, &signature),
                    "visible builtin {name} does not recognize signature {signature}"
                );
            }
        }
    }

    #[test]
    fn visible_word_builtins_use_canonical_snake_case() {
        for &name in BUILTIN_NAMES {
            if name.chars().any(char::is_alphanumeric) {
                assert!(
                    !name.contains('-') && !name.contains('?'),
                    "noncanonical builtin {name}"
                );
            }
        }
    }

    #[test]
    fn generic_product_components_are_inferred_positionally() {
        let env = Env::new_with_stdlib();
        let actual = MagType::Product(vec![MagType::String, MagType::String]);
        let expected = MagType::Product(vec![MagType::Var("A".into()), MagType::Var("B".into())]);
        let bindable = HashSet::from(["A".into(), "B".into()]);
        let mut substitution = HashMap::new();
        compatible_in(&env, &actual, &expected, &mut substitution, Some(&bindable))
            .expect("a product should infer each generic occurrence");
        assert_eq!(substitution.get("A"), Some(&MagType::String));
        assert_eq!(substitution.get("B"), Some(&MagType::String));
    }
}
