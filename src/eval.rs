use crate::authored::{
    BlockItem, Form, Import, ImportExposure, Module, TypeDeclaration, TypeDeclarationBody,
};
use crate::checked::{
    BindingId, CheckedBlock, CheckedExpr, CheckedExprKind, ConstructorDecl,
    ConstructorDeclarationId, FieldTypes, FnValue, TypeDecl, TypeDeclBody, Value,
};
use crate::checker;
use crate::env::{ActiveBinding, BindingForce, BindingSlot, Env, MemoCall, ModuleSource};
use crate::error::MagError;
use crate::profile::{OperationCounters, Phase};
use crate::resolver::resolve_workspace_path;
use crate::types::{ConcreteType, InputAssignmentError, MagType};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

struct ForceEntry {
    binding: ActiveBinding,
    name: String,
    /// Whether the binding is being initialized, and not called.
    initializing: bool,
}

thread_local! {
    /// The bindings under evaluation, for the names in the error about a cycle.
    static FORCE_STACK: RefCell<Vec<ForceEntry>> = const { RefCell::new(Vec::new()) };
}

struct ForceStackGuard;

impl Drop for ForceStackGuard {
    fn drop(&mut self) {
        FORCE_STACK.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

fn binding_name(env: &Env, id: BindingId) -> String {
    env.binding_metadata(id)
        .map_or_else(|| format!("binding#{}", id.0), |binding| binding.name)
}

fn enter_force(
    env: &Env,
    id: BindingId,
    binding: ActiveBinding,
) -> Result<ForceStackGuard, MagError> {
    let name = binding_name(env, id);
    FORCE_STACK.with(|stack| {
        let mut stack = stack.borrow_mut();
        if let Some(start) = stack
            .iter()
            .position(|entry| entry.binding == binding && entry.initializing)
        {
            let mut cycle = stack[start..]
                .iter()
                .map(|entry| entry.name.clone())
                .collect::<Vec<_>>();
            cycle.push(name);
            return Err(MagError::Eval(format!(
                "binding initialization cycle: {}",
                cycle.join(" -> ")
            )));
        }
        stack.push(ForceEntry {
            binding,
            name,
            initializing: true,
        });
        Ok(ForceStackGuard)
    })
}

fn enter_call_binding(env: &Env, id: BindingId) -> Result<ForceStackGuard, MagError> {
    let entry = ForceEntry {
        binding: env.active_binding(id)?,
        name: binding_name(env, id),
        initializing: false,
    };
    FORCE_STACK.with(|stack| stack.borrow_mut().push(entry));
    Ok(ForceStackGuard)
}

fn force_stack_active() -> bool {
    FORCE_STACK.with(|stack| !stack.borrow().is_empty())
}

pub mod fuel {
    use crate::error::MagError;
    use std::cell::Cell;
    use std::thread::LocalKey;

    thread_local! {
        static REMAINING: Cell<Option<u64>> = const { Cell::new(None) };
        static CALL_DEPTH: Cell<u16> = const { Cell::new(0) };
        static EXPR_DEPTH: Cell<u16> = const { Cell::new(0) };
        static CALL_LIMIT: Cell<u16> = const { Cell::new(64) };
        static EXPR_LIMIT: Cell<u16> = const { Cell::new(128) };
    }

    /// Puts back the limits that were there before.
    pub struct Guard {
        previous: Option<(Option<u64>, u16, u16)>,
    }

    pub fn install(limits: impl Into<crate::CompilerLimits>) -> Guard {
        let limits = limits.into();
        let previous = (
            REMAINING.replace(Some(limits.evaluation_steps)),
            CALL_LIMIT.replace(limits.call_depth),
            EXPR_LIMIT.replace(limits.expression_depth),
        );
        Guard {
            previous: Some(previous),
        }
    }

    /// [`install`], unless a program around this one has installed its limits.
    pub fn ensure(limits: impl Into<crate::CompilerLimits>) -> Guard {
        if REMAINING.get().is_some() {
            Guard { previous: None }
        } else {
            install(limits)
        }
    }

    pub fn step() -> Result<(), MagError> {
        match REMAINING.get() {
            Some(crate::CompilerLimits::UNLIMITED_STEPS) => Ok(()),
            Some(0) => Err(MagError::Budget("expression step limit reached".into())),
            Some(left) => {
                REMAINING.set(Some(left - 1));
                Ok(())
            }
            None => Err(MagError::Budget(
                "evaluation started without an installed budget".into(),
            )),
        }
    }

    #[cfg(test)]
    pub fn remaining() -> Option<u64> {
        REMAINING.get()
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some((remaining, call_limit, expr_limit)) = self.previous {
                REMAINING.set(remaining);
                CALL_LIMIT.set(call_limit);
                EXPR_LIMIT.set(expr_limit);
            }
        }
    }

    type Depth = &'static LocalKey<Cell<u16>>;

    /// One level of nesting, until it is dropped.
    pub struct Level(Depth);

    fn enter(depth: Depth, limit: Depth, message: &str) -> Result<Level, MagError> {
        let current = depth.get();
        if current >= limit.get() {
            return Err(MagError::Budget(message.into()));
        }
        depth.set(current + 1);
        Ok(Level(depth))
    }

    pub fn enter_call() -> Result<Level, MagError> {
        enter(
            &CALL_DEPTH,
            &CALL_LIMIT,
            "function call depth limit reached",
        )
    }

    pub fn enter_expr() -> Result<Level, MagError> {
        enter(&EXPR_DEPTH, &EXPR_LIMIT, "expression nesting limit reached")
    }

    impl Drop for Level {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }
}

pub(crate) fn eval_program(env: &mut Env, module: &Module) -> Result<Value, MagError> {
    let _fuel = fuel::ensure(env.compiler_limits());
    eval_imports(env, module)?;
    let mut source = Vec::new();
    for form in &module.forms {
        if let Form::Block(item) = form {
            source.push(item.clone());
            continue;
        }
        let _depth = fuel::enter_expr()?;
        fuel::step()?;
        env.profile_counters(|counters| counters.evaluator_steps += 1);
        if let Form::Type(declaration) = form {
            eval_type_declaration(env, declaration)
                .map_err(|error| enrich_unresolved_import(env, error))?;
        }
    }
    let checking_phase = env.profile_phase(Phase::Checking);
    let checked = checker::compile_block(env, &source)
        .map_err(|error| enrich_unresolved_import(env, error))?;
    drop(checking_phase);
    let held = env.held_results();
    let evaluated = eval_checked_block(env, &checked);
    env.hold_result(held, None);
    env.collect_frames(evaluated.as_ref().map_or(&[], std::slice::from_ref));
    evaluated
}

fn enrich_unresolved_import(env: &Env, error: MagError) -> MagError {
    let MagError::Unresolved(name) = error else {
        return error;
    };
    let suggestions = crate::resolver::import_suggestions(env.module_roots(), &name);
    if suggestions.is_empty() {
        MagError::Unresolved(name)
    } else {
        MagError::Unresolved(format!(
            "{name}; possible imports: {}",
            suggestions.join(", ")
        ))
    }
}

fn eval_type_declaration(env: &mut Env, authored: &TypeDeclaration) -> Result<(), MagError> {
    let vars = authored.params.iter().cloned().collect();
    let qualified = env.qualify(&authored.name);
    let body = match &authored.body {
        TypeDeclarationBody::Fields(fields) => TypeDeclBody::Fields(FieldTypes {
            types: checker::resolve_field_types(env, fields, &vars)?,
            declared_order: fields.iter().map(|(name, _)| name.clone()).collect(),
        }),
        TypeDeclarationBody::TransparentAlias(body) => {
            TypeDeclBody::TransparentAlias(checker::resolve_type(env, body, &vars)?)
        }
        TypeDeclarationBody::Newtype(body) => {
            TypeDeclBody::Alias(checker::resolve_type(env, body, &vars)?)
        }
        TypeDeclarationBody::Adt(constructors) => {
            if constructors.is_empty() {
                return Err(MagError::Type(format!(
                    "ADT {} must declare at least one constructor",
                    authored.name
                )));
            }
            let mut seen = HashSet::new();
            let constructors = constructors
                .iter()
                .map(|constructor| {
                    if !seen.insert(constructor.name.clone()) {
                        return Err(MagError::Type(format!(
                            "duplicate constructor {} in {}",
                            constructor.name, authored.name
                        )));
                    }
                    Ok(ConstructorDecl {
                        id: ConstructorDeclarationId {
                            owner: qualified.clone(),
                            name: constructor.name.clone(),
                        },
                        payload: checker::resolve_type(env, &constructor.payload, &vars)?,
                        payloadless: constructor.payloadless,
                    })
                })
                .collect::<Result<Vec<_>, MagError>>()?;
            TypeDeclBody::Adt(constructors)
        }
    };
    let declaration = TypeDecl {
        name: qualified,
        params: authored.params.clone(),
        body,
    };
    if let Some(existing) = env.type_decl(&declaration.name) {
        if existing != declaration {
            return Err(MagError::Type(format!(
                "conflicting semantic type declaration {}",
                declaration.name
            )));
        }
    }
    env.define(&authored.name, Value::TypeDecl(declaration));
    Ok(())
}

fn eval_checked_block(env: &mut Env, block: &CheckedBlock) -> Result<Value, MagError> {
    for binding in &block.bindings {
        env.declare_binding_slot(binding.id, &binding.name, binding.initializer.clone())?;
    }
    for binding in &block.bindings {
        force_binding(env, binding.id)
            .map_err(|error| binding_initialization_error(&binding.name, error))?;
    }
    let mut result = Value::Unit;
    for expression in &block.expressions {
        result = eval_checked_expr(env, expression)?;
    }
    Ok(result)
}

fn force_binding(env: &mut Env, id: BindingId) -> Result<Value, MagError> {
    let binding = env.active_binding(id)?;
    let _force = enter_force(env, id, binding).inspect_err(|_| env.profile_force_cycle())?;
    let initializer = match env.begin_force(binding)? {
        BindingForce::Ready(value) => return Ok(value),
        BindingForce::Initialize(initializer) => initializer,
    };
    match eval_checked_expr(env, &initializer) {
        Ok(value) => {
            env.end_force(binding, BindingSlot::Ready(value.clone()))?;
            Ok(value)
        }
        Err(error) => {
            env.end_force(binding, BindingSlot::Uninitialized(initializer))?;
            Err(error)
        }
    }
}

fn eval_checked_expr(env: &mut Env, expression: &CheckedExpr) -> Result<Value, MagError> {
    let held = env.held_results();
    let result = eval_unheld_expr(env, expression);
    env.hold_result(held, result.as_ref().ok());
    result
}

fn eval_unheld_expr(env: &mut Env, expression: &CheckedExpr) -> Result<Value, MagError> {
    let _depth = fuel::enter_expr()?;
    fuel::step()?;
    env.profile_counters(|counters| {
        counters.evaluator_steps += 1;
    });
    match &expression.kind {
        CheckedExprKind::Unit => Ok(Value::Unit),
        CheckedExprKind::Str(value) => Ok(Value::Str(value.clone())),
        CheckedExprKind::Int(value) => Ok(Value::Int(*value)),
        CheckedExprKind::Float(value) => Ok(Value::Float(*value)),
        CheckedExprKind::Bool(value) => Ok(Value::Bool(*value)),
        CheckedExprKind::BindingRef(id) => force_binding(env, *id),
        CheckedExprKind::Vector(items) => Ok(Value::List(Arc::new(
            items
                .iter()
                .map(|item| eval_checked_expr(env, item))
                .collect::<Result<_, _>>()?,
        ))),
        CheckedExprKind::Fields(fields) => {
            let fields = fields
                .iter()
                .map(|(name, value)| Ok((name.clone(), eval_checked_expr(env, value)?)))
                .collect::<Result<BTreeMap<_, _>, MagError>>()?;
            Ok(Value::Fields(Arc::new(fields)))
        }
        CheckedExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            if truthy(&eval_checked_expr(env, condition)?) {
                eval_checked_expr(env, then_branch)
            } else {
                eval_checked_expr(env, else_branch)
            }
        }
        CheckedExprKind::Field { value, field } => {
            let record = eval_checked_expr(env, value)?;
            let value = match raw(&record) {
                Value::Fields(fields) => fields.get(field).cloned(),
                _ => None,
            }
            .ok_or_else(|| {
                MagError::Type(format!(
                    "a {} was checked as a record with a field {field}",
                    record.type_name()
                ))
            })?;
            Ok(with_checked_type(env, value, &expression.ty))
        }
        CheckedExprKind::Construct {
            owner,
            constructor,
            payload,
        } => Ok(Value::Adt {
            owner: runtime_type(env, owner),
            constructor: constructor.clone(),
            payload: Arc::new(eval_checked_expr(env, payload)?),
        }),
        CheckedExprKind::Match { value, arms } => {
            let value = eval_checked_expr(env, value)?;
            let Value::Adt {
                constructor,
                payload,
                ..
            } = raw(&value)
            else {
                return Err(MagError::Type("match value is not an ADT".into()));
            };
            let arm = arms
                .iter()
                .find(|arm| &arm.constructor == constructor)
                .ok_or_else(|| {
                    MagError::Type(format!(
                        "match has no arm for selected constructor {}",
                        constructor.name
                    ))
                })?;
            let payload = payload.as_ref().clone();
            env.push_scope();
            env.define_ready(arm.binding.id, &arm.binding.name, payload);
            let result = eval_checked_expr(env, &arm.body);
            env.pop_scope();
            result
        }
        CheckedExprKind::Call {
            callee,
            args,
            type_bindings,
        } => {
            let function = eval_checked_expr(env, callee)?;
            let args = args
                .iter()
                .map(|argument| eval_checked_expr(env, argument))
                .collect::<Result<Vec<_>, _>>()?;
            let type_bindings = type_bindings
                .iter()
                .map(|(name, ty)| (name.clone(), runtime_type(env, ty)))
                .collect::<BTreeMap<_, _>>();
            let _call_binding = match &callee.kind {
                CheckedExprKind::BindingRef(id) if force_stack_active() => {
                    Some(enter_call_binding(env, *id)?)
                }
                _ => None,
            };
            let resolved_signature = runtime_type(env, &callee.ty);
            let value = apply_with_signature(
                env,
                &function,
                &args,
                Some(&resolved_signature),
                &type_bindings,
            )?;
            Ok(with_checked_type(env, value, &expression.ty))
        }
        CheckedExprKind::Function(function) => Ok(Value::Fn(Arc::new(FnValue {
            param_types: function
                .params
                .iter()
                .map(|parameter| runtime_type_outside(env, &parameter.ty, &function.type_params))
                .collect(),
            return_type: runtime_type_outside(env, &function.result, &function.type_params),
            checked: function.clone(),
            closure: env.snapshot(),
        }))),
        CheckedExprKind::Ascribe { target, value } => {
            let value = eval_checked_expr(env, value)?;
            checked_typed_value(env, value, runtime_type(env, target))
        }
        CheckedExprKind::TypeTag(ty) => Ok(Value::TypeTag(ConcreteType::resolve(
            env,
            &runtime_type(env, ty),
        )?)),
    }
}

/// A native map or set keeps the type it was checked at, which an empty one
/// could not say itself. So does the record that `assoc` returns.
fn with_checked_type(env: &Env, value: Value, ty: &MagType) -> Value {
    match runtime_type(env, ty) {
        ty @ (MagType::Map(_, _) | MagType::Set(_)) => Value::Typed(Arc::new(value), ty),
        ty @ MagType::Named(_, _) if matches!(value, Value::Fields(_)) => {
            Value::Typed(Arc::new(value), ty)
        }
        _ => value,
    }
}

fn runtime_type(env: &Env, ty: &MagType) -> MagType {
    runtime_type_outside(env, ty, &[])
}

/// A type in the signature of a function value. The type parameters of the
/// functions around it are known once the value exists; `own` are known only in
/// a call.
fn runtime_type_outside(env: &Env, ty: &MagType, own: &[String]) -> MagType {
    ty.replace_variables(&mut |name| {
        if own.iter().any(|parameter| parameter == name) {
            return None;
        }
        match env.lookup(name) {
            Ok(Value::Type(ty)) => Some(ty),
            _ => None,
        }
    })
}

fn binding_initialization_error(name: &str, error: MagError) -> MagError {
    match error {
        MagError::Type(message) => MagError::Type(format!("initializing {name}: {message}")),
        MagError::Eval(message) => MagError::Eval(format!("initializing {name}: {message}")),
        other => other,
    }
}

fn record_field_diff(env: &Env, value: &Value, ty: &MagType) -> Option<String> {
    let Value::Fields(actual) = raw(value) else {
        return None;
    };
    let expected = checker::named_field_types(env, ty)?;
    let missing = expected
        .keys()
        .filter(|key| !actual.contains_key(*key))
        .cloned()
        .collect::<Vec<_>>();
    let unexpected = actual
        .keys()
        .filter(|key| !expected.contains_key(*key))
        .cloned()
        .collect::<Vec<_>>();
    let invalid = expected
        .iter()
        .filter_map(|(key, ty)| {
            let value = actual.get(key)?;
            validate_value(env, value, ty).is_err().then(|| {
                format!(
                    "{key}: expected {ty}, got {}",
                    checker::value_type(value)
                        .map(|actual| actual.to_string())
                        .unwrap_or_else(|| value.type_name().to_owned())
                )
            })
        })
        .collect::<Vec<_>>();
    let details = [
        ("missing", missing),
        ("unexpected", unexpected),
        ("invalid", invalid),
    ]
    .into_iter()
    .filter(|(_, fields)| !fields.is_empty())
    .map(|(what, fields)| format!("{what} fields: {}", fields.join(", ")))
    .collect::<Vec<_>>();
    (!details.is_empty()).then(|| details.join("; "))
}

fn checked_typed_value(env: &Env, value: Value, ty: MagType) -> Result<Value, MagError> {
    if let MagType::Product(components) = &ty {
        let values = match raw(&value) {
            Value::List(values) | Value::Product(values) => values,
            _ => {
                return Err(MagError::Type(format!(
                    "value does not conform to {ty}: expected an ordered tuple"
                )))
            }
        };
        if values.len() != components.len() {
            return Err(MagError::Type(format!(
                "value does not conform to {ty}: expected {} tuple positions, got {}",
                components.len(),
                values.len()
            )));
        }
        let positions = values
            .iter()
            .cloned()
            .zip(components)
            .map(|(position, component)| checked_typed_value(env, position, component.clone()))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Value::Product(Arc::new(positions)));
    }

    validate_value(env, &value, &ty)?;
    Ok(Value::Typed(Arc::new(value), ty))
}

fn validate_value(env: &Env, value: &Value, ty: &MagType) -> Result<(), MagError> {
    env.profile_counters(|counters| {
        counters.runtime_value_validation_visits += 1;
        let boundary = match ty {
            MagType::Named(name, _) => format!("nominal:{name}"),
            MagType::Function(_, _) => "function".to_owned(),
            other => format!("type:{other}"),
        };
        *counters
            .runtime_validation_visits_by_boundary
            .entry(boundary)
            .or_default() += 1;
    });
    if let Value::Typed(_, evidence) = value {
        if evidence == ty {
            return Ok(());
        }
        if let (Ok(expected), Ok(actual)) = (
            ConcreteType::resolve(env, ty),
            ConcreteType::resolve(env, evidence),
        ) {
            if expected.accepts(&actual) {
                return Ok(());
            }
        }
    }
    let original = value;
    let value = raw(value);
    let valid = match ty {
        MagType::Artifact => matches!(value, Value::Artifact(_)),
        MagType::JsonValue => matches!(value, Value::JsonValue(_)),
        MagType::TypeDescriptor => matches!(value, Value::TypeDescriptor(_)),
        MagType::TypeSchema => matches!(value, Value::TypeSchema(_)),
        MagType::SemanticTypeId => matches!(value, Value::SemanticTypeId(_)),
        MagType::PackedValue => matches!(value, Value::PackedValue(_)),
        MagType::HostInputs => matches!(value, Value::HostInputs(_)),
        MagType::Never => false,
        MagType::Unit => matches!(value, Value::Unit),
        MagType::Bool => matches!(value, Value::Bool(_)),
        MagType::Int => matches!(value, Value::Int(_)),
        MagType::Float => matches!(value, Value::Float(_)),
        MagType::String => matches!(value, Value::Str(_)),
        MagType::List(item) => match value {
            Value::List(xs) => xs.iter().all(|x| validate_value(env, x, item).is_ok()),
            _ => false,
        },
        MagType::EmptyList => {
            matches!(value, Value::List(items) if items.is_empty())
        }
        MagType::Map(key, item) => match value {
            Value::Map(map) => map.iter().all(|(k, v)| {
                validate_value(env, k, key).is_ok() && validate_value(env, v, item).is_ok()
            }),
            _ => false,
        },
        MagType::Set(item) => match value {
            Value::Set(items) => items.iter().all(|v| validate_value(env, v, item).is_ok()),
            _ => false,
        },
        MagType::Named(name, args) => env.type_decl(name).is_some_and(|decl| {
            let substitution = decl.substitution(args);
            match &decl.body {
                TypeDeclBody::Fields(FieldTypes { types: fields, .. }) => match value {
                    Value::Fields(map) => {
                        map.len() == fields.len()
                            && fields.iter().all(|(key, field)| {
                                map.get(key).is_some_and(|value| {
                                    validate_value(env, value, &field.substitute(&substitution))
                                        .is_ok()
                                })
                            })
                    }
                    _ => false,
                },
                TypeDeclBody::TransparentAlias(body) | TypeDeclBody::Alias(body) => {
                    validate_value(env, value, &body.substitute(&substitution)).is_ok()
                }
                TypeDeclBody::Adt(_) => matches!(
                    value,
                    Value::Adt { owner, .. } if owner == ty
                ),
                TypeDeclBody::Native => false,
            }
        }),
        MagType::TypeTag(expected) => matches!(
            value,
            Value::TypeTag(actual)
                if ConcreteType::resolve(env, expected)
                    .is_ok_and(|expected| actual == &expected)
        ),
        MagType::Product(types) => match value {
            Value::List(values) | Value::Product(values) => {
                values.len() == types.len()
                    && values
                        .iter()
                        .zip(types)
                        .all(|(position, ty)| validate_value(env, position, ty).is_ok())
            }
            _ => false,
        },
        MagType::Function(_, _) => matches!(value, Value::Fn(_)),
        MagType::Var(_) => true,
    };
    if valid {
        Ok(())
    } else if let Some(diff) = record_field_diff(env, original, ty) {
        Err(MagError::Type(format!(
            "value does not conform to {ty}: {diff}"
        )))
    } else {
        Err(MagError::Type(format!("value does not conform to {ty}")))
    }
}

/// Calls a function that a builtin was given.
fn apply(caller: &Env, f: &Value, args: &[Value]) -> Result<Value, MagError> {
    let held = caller.held_results();
    let result = apply_with_signature(caller, f, args, None, &BTreeMap::new());
    // A builtin may gather the results of many callbacks.
    caller.hold_result(held, result.as_ref().ok());
    result
}

fn apply_with_signature(
    caller: &Env,
    f: &Value,
    args: &[Value],
    resolved_signature: Option<&MagType>,
    type_bindings: &BTreeMap<String, MagType>,
) -> Result<Value, MagError> {
    caller.profile_counters(|counters| {
        counters.function_calls += 1;
        if matches!(f, Value::BuiltinFn(_)) {
            counters.builtin_calls += 1;
        } else if let Value::Fn(function) = f {
            counters.user_function_calls += 1;
            let name = function.profile_name();
            *counters
                .user_function_calls_by_name
                .entry(name)
                .or_default() += 1;
        }
    });
    match raw(f) {
        Value::Fn(function) => {
            call_function(caller, function, args, resolved_signature, type_bindings)
        }
        Value::BuiltinFn(name) => builtin(caller, name, args),
        _ => Err(MagError::Eval(format!("cannot call {}", f.type_name()))),
    }
}

fn call_function(
    caller: &Env,
    function: &Arc<FnValue>,
    args: &[Value],
    resolved_signature: Option<&MagType>,
    type_bindings: &BTreeMap<String, MagType>,
) -> Result<Value, MagError> {
    let _call_depth = fuel::enter_call()?;
    let checked = &function.checked;
    if args.len() != checked.params.len() {
        return Err(MagError::Arity {
            expected: checked.params.len(),
            got: args.len(),
        });
    }
    let named = |what: &str, error: MagError| match &checked.name {
        Some(name) => MagError::Type(format!("{what} {name}: {error}")),
        None => error,
    };
    let (expected_return, type_bindings) = match resolved_signature {
        Some(signature) => checker::check_resolved_call(caller, function, signature, type_bindings),
        None => checker::check_call(caller, function, args),
    }
    .map_err(|error| named("calling", error))?;
    let memo = MemoCall::new(function, resolved_signature, &type_bindings, args);
    if let Some(result) = memo.as_ref().and_then(|call| caller.memoized_call(call)) {
        return Ok(result);
    }
    caller.profile_counters(|counters| {
        *counters
            .user_function_executions_by_name
            .entry(function.profile_name())
            .or_default() += 1;
    });
    let mut env = caller.child_for_call(&function.closure);
    for (name, ty) in type_bindings {
        env.define(&name, Value::Type(ty));
    }
    for (parameter, value) in checked.params.iter().zip(args) {
        env.define_ready(parameter.id, &parameter.name, value.clone());
    }
    let evaluated = eval_checked_block(&mut env, &checked.body).and_then(|value| {
        validate_value(caller, &value, &expected_return)
            .map_err(|error| named("returning from", error))?;
        checked_typed_value(caller, value, expected_return)
    });
    drop(env);
    if let (Ok(result), Some(call)) = (&evaluated, memo) {
        caller.memoize_call(call, result);
    }
    if caller.frame_collection_due() {
        let mut roots = vec![Value::Fn(function.clone())];
        roots.extend_from_slice(args);
        roots.extend(evaluated.as_ref().ok().cloned());
        caller.collect_frames(&roots);
    }
    evaluated
}

/// Runs a builtin on evaluated arguments. The checker has made sure of their number,
/// and of their types except for one thing: it takes the name of a type for a value
/// of that type, as in `strip_margin(String)`.
fn builtin(env: &Env, name: &str, args: &[Value]) -> Result<Value, MagError> {
    env.profile_counters(|counters| profile_builtin(counters, name, args));
    let get = |entries: &[(Value, Value)], key: &Value| {
        entries.iter().position(|(other, _)| equal(env, other, key))
    };
    match (name, args) {
        ("__map_empty", [_] | [_, _]) => Ok(Value::Map(Arc::default())),
        ("__map_insert", [map, key, value]) => {
            let entries = map_entries(name, map)?;
            if get(entries, key).is_some() {
                return Err(MagError::Eval("duplicate Map key".into()));
            }
            let mut entries = entries.clone();
            entries.push((key.clone(), value.clone()));
            Ok(Value::Map(Arc::new(entries)))
        }
        ("__map_put", [map, key, value]) => {
            let mut entries = map_entries(name, map)?.clone();
            match get(&entries, key) {
                Some(at) => entries[at].1 = value.clone(),
                None => entries.push((key.clone(), value.clone())),
            }
            Ok(Value::Map(Arc::new(entries)))
        }
        ("__map_get", [map, key]) => {
            let entries = map_entries(name, map)?;
            let at = get(entries, key).ok_or_else(|| MagError::Eval("Map key not found".into()))?;
            Ok(entries[at].1.clone())
        }
        ("__map_get_or", [map, key, fallback]) => {
            let entries = map_entries(name, map)?;
            Ok(get(entries, key)
                .map_or(fallback, |at| &entries[at].1)
                .clone())
        }
        ("__map_contains", [map, key]) => {
            Ok(Value::Bool(get(map_entries(name, map)?, key).is_some()))
        }
        ("__map_union_left", [left, right]) => {
            let (Value::Map(left), Value::Map(right)) = (raw(left), raw(right)) else {
                return Err(expects(name, "Map arguments"));
            };
            let mut entries = left.as_ref().clone();
            for (key, value) in right.iter() {
                if get(&entries, key).is_none() {
                    entries.push((key.clone(), value.clone()));
                }
            }
            Ok(Value::Map(Arc::new(entries)))
        }
        ("__map_count" | "__set_count", [collection]) => match (name, raw(collection)) {
            ("__map_count", Value::Map(entries)) => Ok(count(entries.len())),
            ("__set_count", Value::Set(items)) => Ok(count(items.len())),
            _ => Err(MagError::Type(format!("invalid collection for {name}"))),
        },
        ("__set_empty", [_]) => Ok(Value::Set(Arc::default())),
        ("__set_insert", [set, item]) => {
            let items = set_items(name, set)?;
            if items.iter().any(|other| equal(env, other, item)) {
                return Err(MagError::Eval("duplicate Set member".into()));
            }
            let mut items = items.clone();
            items.push(item.clone());
            Ok(Value::Set(Arc::new(items)))
        }
        ("__set_contains", [set, item]) => {
            let mut items = set_items(name, set)?.iter();
            Ok(Value::Bool(items.any(|other| equal(env, other, item))))
        }

        ("map", [function, items]) => {
            let results = collection(name, items)?
                .iter()
                .map(|item| apply(env, function, std::slice::from_ref(item)));
            Ok(Value::List(Arc::new(results.collect::<Result<_, _>>()?)))
        }
        ("indexed_map", [function, items]) => {
            let results = collection(name, items)?
                .iter()
                .enumerate()
                .map(|(index, item)| apply(env, function, &[count(index), item.clone()]));
            Ok(Value::List(Arc::new(results.collect::<Result<_, _>>()?)))
        }
        ("filter", [function, items]) => {
            let mut kept = vec![];
            for item in collection(name, items)? {
                if truthy(&apply(env, function, std::slice::from_ref(item))?) {
                    kept.push(item.clone());
                }
            }
            Ok(Value::List(Arc::new(kept)))
        }
        ("flat_map", [function, items]) => {
            let mut results = vec![];
            for item in collection(name, items)? {
                let result = apply(env, function, std::slice::from_ref(item))?;
                results.extend_from_slice(collection(name, &result)?);
            }
            Ok(Value::List(Arc::new(results)))
        }
        ("fold", [function, initial, items]) => {
            let mut accumulator = initial.clone();
            let held = env.held_results();
            for item in collection(name, items)? {
                accumulator = apply(env, function, &[accumulator, item.clone()])?;
                // Only the last accumulator is needed, unlike a map's results.
                env.hold_result(held, Some(&accumulator));
            }
            Ok(accumulator)
        }
        ("group_by", [function, items]) => {
            let mut groups = BTreeMap::<String, Vec<Value>>::new();
            for (key, item) in keyed(env, name, function, items)? {
                groups.entry(key).or_default().push(item);
            }
            let groups = groups
                .into_iter()
                .map(|(key, items)| (Value::Str(key), Value::List(Arc::new(items))));
            Ok(Value::Map(Arc::new(groups.collect())))
        }
        ("sort_by", [function, items]) => {
            let mut items = keyed(env, name, function, items)?;
            items.sort_by(|(left, _), (right, _)| left.cmp(right));
            Ok(list(items.into_iter().map(|(_, item)| item)))
        }
        ("first", [items]) => {
            let Value::List(items) = raw(items) else {
                return Err(MagError::Eval("first expects a List".into()));
            };
            let first = items.first().cloned();
            first.ok_or_else(|| MagError::Eval("first expects a non-empty List".into()))
        }
        ("remove_at", [items, index]) => {
            let Value::List(items) = raw(items) else {
                return Err(MagError::Eval("remove_at expects List".into()));
            };
            let mut items = items.as_ref().clone();
            let index = match raw(index) {
                Value::Int(index) if *index >= 0 => *index as usize,
                _ => {
                    return Err(MagError::Eval(
                        "remove_at index must be non-negative Int".into(),
                    ))
                }
            };
            if index >= items.len() {
                return Err(MagError::Eval(format!(
                    "remove_at index {index} is out of bounds for {} values",
                    items.len()
                )));
            }
            items.remove(index);
            Ok(Value::List(Arc::new(items)))
        }
        ("concat", [left, right]) => match (raw(left), raw(right)) {
            (Value::Str(left), Value::Str(right)) => Ok(Value::Str(format!("{left}{right}"))),
            (Value::List(left), Value::List(right)) => {
                Ok(list(left.iter().chain(right.iter()).cloned()))
            }
            _ => Err(MagError::Eval(
                "concat expects matching strings or collections".into(),
            )),
        },
        ("count", [collection]) => match raw(collection) {
            Value::List(items) => Ok(count(items.len())),
            Value::Fields(fields) => Ok(count(fields.len())),
            Value::Str(text) => Ok(count(text.chars().count())),
            _ => Err(MagError::Eval("count expects a collection".into())),
        },
        ("get", [value, key]) => match raw(value) {
            Value::JsonValue(serde_json::Value::Object(fields)) => {
                let value = fields.get(&value_string(key));
                Ok(crate::json::project_json_value(
                    value.unwrap_or(&serde_json::Value::Null),
                ))
            }
            _ => Err(MagError::Eval("get expects a JSON object".into())),
        },
        ("assoc", [record, key, value]) => {
            let Value::Fields(fields) = raw(record) else {
                return Err(MagError::Eval("assoc expects a map".into()));
            };
            let mut fields = fields.as_ref().clone();
            let key = value_string(key);
            fields.insert(key.trim_start_matches(':').into(), value.clone());
            Ok(Value::Fields(Arc::new(fields)))
        }
        ("keys", [value]) => match raw(value) {
            Value::Fields(fields) => Ok(list(fields.keys().cloned().map(Value::Str))),
            Value::JsonValue(serde_json::Value::Object(fields)) => {
                Ok(list(fields.keys().cloned().map(Value::Str)))
            }
            Value::JsonValue(_) => Err(MagError::Eval(
                "keys expects a JSON object, got another JSON value".into(),
            )),
            _ => Err(MagError::Eval("keys expects a map".into())),
        },

        ("=", [left, right]) => Ok(Value::Bool(equal(env, left, right))),
        ("not", [value]) => Ok(Value::Bool(!truthy(value))),
        ("or", [left, right]) => Ok(if truthy(left) { left } else { right }.clone()),
        ("int_mul", [left, right]) => {
            let (left, right) = (int(name, left)?, int(name, right)?);
            left.checked_mul(right)
                .map(Value::Int)
                .ok_or_else(|| MagError::Eval(format!("int_mul overflow: {left} * {right}")))
        }
        ("int_gt", [left, right]) => Ok(Value::Bool(int(name, left)? > int(name, right)?)),
        ("str", _) => Ok(Value::Str(args.iter().map(value_string).collect())),
        ("strip_margin", [value]) => Ok(Value::Str(strip_margin(text(
            value,
            "strip_margin expects a String",
        )?))),
        ("replace", [value, from, to]) => {
            let value = text(value, "replace expects a String")?;
            let from = text(from, "replace expects a String pattern")?;
            let to = text(to, "replace expects a String replacement")?;
            Ok(Value::Str(value.replace(from, to)))
        }
        ("canonical", [value]) => canonical_text(env, value),
        ("artifact", [value]) => Ok(Value::Artifact(crate::json::value_to_json(env, value)?)),
        ("fail", [value]) => {
            let diagnostic = crate::json::value_to_json(env, value)?;
            Err(MagError::Eval(format!("validation failed: {diagnostic}")))
        }
        ("function_name", [function]) => {
            let Value::Fn(function) = raw(function) else {
                return Err(expects(name, "a function"));
            };
            function.checked.name.clone().map(Value::Str).ok_or_else(|| {
                MagError::Eval(
                    "function_name requires a function bound by let; anonymous closures have no authored identity"
                        .into(),
                )
            })
        }
        ("read" | "read_json", [path, values @ ..]) => {
            let path = path
                .as_str()
                .ok_or_else(|| MagError::Eval(format!("{name} path must be a string")))?;
            if name == "read" {
                read_text(env, path, values.first())
            } else {
                read_json(env, path)
            }
        }
        ("host_input", [key, expected]) => {
            let key = text(key, "host_input key must be a String")?;
            let Value::TypeTag(expected) = raw(expected) else {
                return Err(expects(name, "a TypeTag"));
            };
            host_input(env, key, expected)
        }

        ("type_evidence" | "type_schema", [ty]) => {
            let Value::TypeTag(ty) = raw(ty) else {
                let what = format!("TypeTag, got {}", raw(ty).type_name());
                return Err(expects(name, &what));
            };
            if name == "type_evidence" {
                return Ok(Value::TypeDescriptor(ty.clone()));
            }
            let schema = crate::schema::TypeSchema::reify(env, &ty.to_mag_type())?;
            Ok(Value::TypeSchema(schema))
        }
        ("descriptor_schema", [ty]) => Ok(Value::TypeSchema(
            crate::schema::TypeSchema::from_concrete(descriptor(name, ty)?)?,
        )),
        ("type_id", [ty]) => Ok(Value::SemanticTypeId(descriptor(name, ty)?.stable_id())),
        ("value_type_id", [_, ty]) => match raw(ty) {
            Value::TypeTag(ty) | Value::TypeDescriptor(ty) => {
                Ok(Value::SemanticTypeId(ty.stable_id()))
            }
            _ => Err(MagError::Type(
                "value type evidence must be TypeTag or TypeDescriptor".into(),
            )),
        },
        ("value_type_evidence", [_, ty]) => {
            Ok(Value::TypeDescriptor(descriptor(name, ty)?.clone()))
        }
        ("type_constructor", [ty]) => Ok(Value::Str(match descriptor(name, ty)? {
            ConcreteType::Named { name, .. } | ConcreteType::Adt { name, .. } => name.clone(),
            _ => String::new(),
        })),
        ("type_arguments", [ty]) => Ok(descriptors(match descriptor(name, ty)? {
            ConcreteType::Named { arguments, .. } | ConcreteType::Adt { arguments, .. } => {
                arguments.as_slice()
            }
            _ => &[],
        })),
        ("type_components", [ty]) => Ok(descriptors(descriptor(name, ty)?.parts())),
        ("list_type", [ty]) => Ok(Value::TypeDescriptor(ConcreteType::List {
            item: Box::new(descriptor(name, ty)?.clone()),
        })),
        ("adt_constructor_payload", [ty, constructor]) => {
            let ty = descriptor(name, ty)?;
            let constructor = text(
                constructor,
                "adt_constructor_payload expects a constructor name",
            )?;
            let ConcreteType::Adt { constructors, .. } = ty else {
                return Err(MagError::Type(
                    "adt_constructor_payload requires an ADT owner".into(),
                ));
            };
            let member = constructors
                .iter()
                .find(|member| member.name == constructor);
            let member = member.ok_or_else(|| {
                MagError::Type(format!(
                    "constructor {constructor} is not a member of this ADT"
                ))
            })?;
            Ok(Value::TypeDescriptor(member.payload.clone()))
        }
        ("conforms", [value, ty]) => {
            let ty = descriptor(name, ty)?.to_mag_type();
            let Ok(schema) = crate::schema::TypeSchema::reify(env, &ty) else {
                return Ok(Value::Bool(false));
            };
            let value = crate::json::value_to_json(env, value)?.to_string();
            Ok(Value::Bool(schema.validate_json(&value).ok))
        }
        ("descriptor_accepts" | "descriptor_accepts_value", [target, source]) => {
            let (Value::TypeDescriptor(target), Value::TypeDescriptor(source)) =
                (raw(target), raw(source))
            else {
                return Err(expects(name, "TypeDescriptor arguments"));
            };
            Ok(Value::Bool(if name == "descriptor_accepts_value" {
                target.accepts(source)
            } else {
                target.accepts_edge_source(source)
            }))
        }
        (
            "descriptor_input_covered_by"
            | "descriptor_output_covered_by"
            | "descriptor_input_assignments",
            [target, others],
        ) => {
            let Value::TypeDescriptor(target) = raw(target) else {
                return Err(expects(name, "a TypeDescriptor target"));
            };
            let others = descriptor_list(name, others)?;
            match name {
                "descriptor_input_covered_by" => {
                    Ok(Value::Bool(target.input_is_covered_by(&others)))
                }
                "descriptor_output_covered_by" => {
                    Ok(Value::Bool(target.output_is_covered_by(&others)))
                }
                _ => input_assignments(env, target, &others),
            }
        }
        ("descriptor_table", [types]) => descriptor_table(env, &descriptor_list(name, types)?),

        ("pack", [value]) => Ok(Value::PackedValue(Arc::new(value.clone()))),
        ("packed_empty_record", [value]) => {
            let fields = packed_fields(name, value)?;
            Ok(Value::Bool(fields.is_some_and(BTreeMap::is_empty)))
        }
        ("packed_record_has_only_key", [value, key]) => {
            let fields = packed_fields(name, value)?;
            let key = text(key, "packed record key must be String")?;
            Ok(Value::Bool(fields.is_some_and(|fields| {
                fields.len() == 1 && fields.contains_key(key)
            })))
        }
        ("packed_record_has_only_keys", [value, keys]) => {
            let fields = packed_fields(name, value)?;
            let keys = texts(keys, "packed_record_has_only_keys expects a String list")?;
            let keys = keys.into_iter().collect::<BTreeSet<_>>();
            Ok(Value::Bool(fields.is_some_and(|fields| {
                fields.keys().map(String::as_str).eq(keys)
            })))
        }
        ("packed_field_conforms", [value, key, ty]) => {
            let fields = packed_fields(name, value)?;
            let key = text(key, "packed record key must be String")?;
            let Value::TypeDescriptor(ty) = raw(ty) else {
                return Err(expects(name, "TypeDescriptor"));
            };
            let field = fields.and_then(|fields| fields.get(key));
            Ok(Value::Bool(field.is_some_and(|field| {
                validate_value(env, field, &ty.to_mag_type()).is_ok()
            })))
        }
        ("packed_path_strings", [value, path, expect_list]) => {
            let value = packed(name, value)?;
            let path = texts(path, "packed_path_strings expects a String path")?;
            let Value::Bool(expect_list) = raw(expect_list) else {
                return Err(expects(name, "Bool as its third argument"));
            };
            packed_path_strings(value, &path, *expect_list)
        }
        _ => Err(MagError::Eval(format!(
            "no builtin {name} with {} arguments",
            args.len()
        ))),
    }
}

/// The counters of one builtin call: the items it goes through and copies.
fn profile_builtin(counters: &mut OperationCounters, name: &str, args: &[Value]) {
    let items = |index: usize| match args.get(index).map(raw) {
        Some(Value::List(items) | Value::Product(items)) => items.len() as u64,
        Some(Value::Fields(fields)) => fields.len() as u64,
        _ => 0,
    };
    let count = |counters: &mut BTreeMap<String, u64>, items: u64| {
        *counters.entry(name.to_owned()).or_default() += items;
    };
    count(&mut counters.builtin_calls_by_name, 1);
    let input = match name {
        "remove_at" | "descriptor_table" => items(0),
        "map"
        | "group_by"
        | "indexed_map"
        | "filter"
        | "flat_map"
        | "sort_by"
        | "descriptor_input_assignments" => items(1),
        "fold" => items(2),
        "concat" => items(0) + items(1),
        _ => return,
    };
    count(&mut counters.builtin_input_items_by_name, input);
    if name == "concat" {
        count(&mut counters.builtin_copied_items_by_name, input);
    } else if name == "remove_at" {
        count(&mut counters.builtin_cloned_items_by_name, input);
        let shifted = match args.get(1).map(raw) {
            Some(Value::Int(index)) if *index >= 0 => input.saturating_sub(*index as u64 + 1),
            _ => 0,
        };
        count(&mut counters.builtin_shifted_items_by_name, shifted);
    }
}

fn expects(name: &str, what: &str) -> MagError {
    MagError::Type(format!("{name} expects {what}"))
}

fn map_entries<'a>(name: &str, value: &'a Value) -> Result<&'a Vec<(Value, Value)>, MagError> {
    match raw(value) {
        Value::Map(entries) => Ok(entries),
        _ => Err(expects(name, "Map")),
    }
}

fn set_items<'a>(name: &str, value: &'a Value) -> Result<&'a Vec<Value>, MagError> {
    match raw(value) {
        Value::Set(items) => Ok(items),
        _ => Err(expects(name, "Set")),
    }
}

fn collection<'a>(name: &str, value: &'a Value) -> Result<&'a Vec<Value>, MagError> {
    match raw(value) {
        Value::List(items) => Ok(items),
        _ => Err(MagError::Eval(format!("{name} expects a collection"))),
    }
}

fn int(name: &str, value: &Value) -> Result<i64, MagError> {
    match raw(value) {
        Value::Int(value) => Ok(*value),
        _ => Err(expects(name, "Int arguments")),
    }
}

fn text<'a>(value: &'a Value, error: &str) -> Result<&'a str, MagError> {
    value.as_str().ok_or_else(|| MagError::Type(error.into()))
}

fn texts<'a>(value: &'a Value, error: &str) -> Result<Vec<&'a str>, MagError> {
    match raw(value) {
        Value::List(items) => items.iter().map(|item| text(item, error)).collect(),
        _ => Err(MagError::Type(error.into())),
    }
}

fn descriptor<'a>(name: &str, value: &'a Value) -> Result<&'a ConcreteType, MagError> {
    match raw(value) {
        Value::TypeDescriptor(ty) => Ok(ty),
        _ => Err(expects(name, "a TypeDescriptor")),
    }
}

fn descriptor_list(name: &str, value: &Value) -> Result<Vec<ConcreteType>, MagError> {
    let types = match raw(value) {
        Value::List(items) => items
            .iter()
            .map(|item| descriptor(name, item).ok().cloned())
            .collect::<Option<_>>(),
        _ => None,
    };
    types.ok_or_else(|| expects(name, "a descriptor list"))
}

fn list(items: impl Iterator<Item = Value>) -> Value {
    Value::List(Arc::new(items.collect()))
}

fn descriptors<'a>(types: impl IntoIterator<Item = &'a ConcreteType>) -> Value {
    list(types.into_iter().cloned().map(Value::TypeDescriptor))
}

fn count(items: usize) -> Value {
    Value::Int(items as i64)
}

/// The items of a list, each with the text that a callback has for it.
fn keyed(
    env: &Env,
    name: &str,
    function: &Value,
    items: &Value,
) -> Result<Vec<(String, Value)>, MagError> {
    collection(name, items)?
        .iter()
        .map(|item| {
            let key = apply(env, function, std::slice::from_ref(item))?;
            let key = key
                .as_str()
                .ok_or_else(|| MagError::Eval(format!("{name} callback must return String")))?;
            Ok((key.to_owned(), item.clone()))
        })
        .collect()
}

fn canonical_text(env: &Env, value: &Value) -> Result<Value, MagError> {
    let json = crate::json::canonicalize_json(crate::json::value_to_json(env, value)?);
    let text = json.to_string();
    env.profile_counters(|counters| {
        counters.canonicalization_recursive_visits += json_recursive_visits(&json);
        counters.canonicalization_serialized_bytes += text.len() as u64;
    });
    Ok(Value::Str(text))
}

/// A file of the program, with `{{name}}` replaced by the fields of `values`.
fn read_text(env: &Env, path: &str, values: Option<&Value>) -> Result<Value, MagError> {
    let full = resolve_workspace_path(env.source_dir(), path)?;
    let mut text = env.read_file(&full, path)?;
    env.observe(
        || crate::observation::Query::read(env.source_dir(), path),
        &full,
        &text,
    );
    if let Some(Value::Fields(values)) = values {
        for (name, value) in values.iter() {
            text = text.replace(&format!("{{{{{name}}}}}"), &value_string(value));
        }
    }
    Ok(Value::Str(text))
}

fn read_json(env: &Env, path: &str) -> Result<Value, MagError> {
    let roots = std::iter::once(env.source_dir().to_path_buf())
        .chain(env.module_roots().iter().cloned())
        .collect::<Vec<_>>();
    let full = crate::resolver::resolve_json(&roots, path)?;
    let source = env.read_file(&full, path)?;
    env.observe(
        || crate::observation::Query::json(roots, path),
        &full,
        &source,
    );
    let value = serde_json::from_str(&source)
        .map_err(|error| MagError::Eval(format!("cannot parse JSON {path}: {error}")))?;
    Ok(Value::JsonValue(value))
}

/// A value that the caller of the compiler passed in.
fn host_input(env: &Env, key: &str, expected: &ConcreteType) -> Result<Value, MagError> {
    let host_inputs = env.lookup_by_type("inputs", &MagType::HostInputs)?;
    let Value::HostInputs(inputs) = raw(&host_inputs) else {
        return Err(MagError::Type(
            "host_input requires compiler host inputs".into(),
        ));
    };
    let value = inputs
        .get(key)
        .ok_or_else(|| MagError::Type(format!("host input {key:?} is not present")))?;
    crate::json::decode_typed_value(env, value, &expected.to_mag_type())
        .map_err(|error| MagError::Type(format!("host input {key:?}: {error}")))
}

fn packed<'a>(name: &str, value: &'a Value) -> Result<&'a Value, MagError> {
    match raw(value) {
        Value::PackedValue(value) => Ok(value),
        _ => Err(expects(name, "PackedValue")),
    }
}

/// The fields of a packed value, if it is a record.
fn packed_fields<'a>(
    name: &str,
    value: &'a Value,
) -> Result<Option<&'a BTreeMap<String, Value>>, MagError> {
    Ok(match raw(packed(name, value)?) {
        Value::Fields(fields) => Some(fields),
        _ => None,
    })
}

/// The text, or the list of texts, that a packed record has at `path`.
fn packed_path_strings(value: &Value, path: &[&str], expect_list: bool) -> Result<Value, MagError> {
    let written = |path: &[&str]| match path {
        [] => "<root>".to_owned(),
        path => path.join("."),
    };
    let mut selected = value;
    for (index, segment) in path.iter().enumerate() {
        let Value::Fields(fields) = raw(selected) else {
            return Err(MagError::Eval(format!(
                "packed_path_strings cannot traverse {}: expected record, got {}",
                written(&path[..index]),
                raw(selected).type_name()
            )));
        };
        selected = fields.get(*segment).ok_or_else(|| {
            MagError::Eval(format!(
                "packed_path_strings path {} has no field {segment:?}",
                written(&path[..index])
            ))
        })?;
    }
    let mismatch = |expected: &str, got: String| {
        MagError::Eval(format!(
            "packed_path_strings expected {expected} at {}, got {got}",
            written(path)
        ))
    };
    let strings = if expect_list {
        let Value::List(values) = raw(selected) else {
            return Err(mismatch("List<String>", raw(selected).type_name().into()));
        };
        values
            .iter()
            .map(|value| {
                value.as_str().ok_or_else(|| {
                    let got = format!("list containing {}", raw(value).type_name());
                    mismatch("List<String>", got)
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let text = selected.as_str();
        vec![text.ok_or_else(|| mismatch("String", raw(selected).type_name().into()))?]
    };
    Ok(list(
        strings.into_iter().map(|text| Value::Str(text.to_owned())),
    ))
}

/// For each source, the position in the product `target` that it feeds, or -1 when
/// it feeds the whole input.
fn input_assignments(
    env: &Env,
    target: &ConcreteType,
    sources: &[ConcreteType],
) -> Result<Value, MagError> {
    let result = target.assign_input_sources(sources);
    env.profile_counters(|counters| {
        let (checks, branches) = descriptor_assignment_search_profile(target, sources);
        counters.descriptor_assignment_compatibility_checks += checks;
        counters.descriptor_assignment_search_branches += branches;
        counters.descriptor_assignment_sources_examined += sources.len() as u64;
        if let ConcreteType::Product { items } = target {
            counters.descriptor_assignment_target_product_occurrences += items.len() as u64;
        }
        match &result {
            Ok(assignments) => {
                counters.descriptor_assignment_assignments_produced += assignments.len() as u64;
            }
            Err(InputAssignmentError::IncompleteCoverage) => {
                counters.descriptor_assignment_incomplete_outcomes += 1;
            }
            Err(InputAssignmentError::AmbiguousCoverage) => {
                counters.descriptor_assignment_ambiguous_outcomes += 1;
            }
        }
    });
    let positions = result.map_err(|error| MagError::Type(error.to_string()))?;
    Ok(list(positions.into_iter().map(|position| {
        Value::Int(position.map_or(-1, |position| position as i64))
    })))
}

/// The declarations of the given types and of the types inside them, by their ids.
fn descriptor_table(env: &Env, types: &[ConcreteType]) -> Result<Value, MagError> {
    let mut declarations = BTreeMap::new();
    let mut duplicates = 0_u64;
    for ty in types {
        for (id, declaration) in ty.declarations()? {
            if let Some(existing) = declarations.insert(id.clone(), declaration.clone()) {
                duplicates += 1;
                if existing != declaration {
                    return Err(MagError::Type(format!(
                        "semantic type identity collision at {id}"
                    )));
                }
            }
        }
    }
    env.profile_counters(|counters| {
        let nodes = types.iter().map(descriptor_node_count).sum::<u64>();
        counters.descriptor_table_top_level_descriptors += types.len() as u64;
        counters.descriptor_table_recursive_nodes += nodes;
        counters.descriptor_table_declaration_inserts += declarations.len() as u64;
        counters.descriptor_table_duplicate_declaration_hits += duplicates;
        counters.descriptor_table_stable_id_invocations += nodes;
        counters.descriptor_table_hashed_bytes +=
            types.iter().map(descriptor_hashed_bytes).sum::<u64>();
    });
    let entries = declarations
        .into_iter()
        .map(|(id, ty)| (Value::Str(id), Value::TypeDescriptor(ty)));
    Ok(Value::Map(Arc::new(entries.collect())))
}

fn json_recursive_visits(value: &serde_json::Value) -> u64 {
    1 + match value {
        serde_json::Value::Array(items) => items.iter().map(json_recursive_visits).sum(),
        serde_json::Value::Object(fields) => fields.values().map(json_recursive_visits).sum(),
        _ => 0,
    }
}

fn descriptor_assignment_search_profile(
    target: &ConcreteType,
    sources: &[ConcreteType],
) -> (u64, u64) {
    let ConcreteType::Product { items } = target else {
        let mut checks = 0_u64;
        for source in sources {
            checks = checks.saturating_add(1);
            if !target.accepts_edge_source(source) {
                break;
            }
        }
        return (checks, 0);
    };
    let mut checks = 0_u64;
    let component_sources = sources
        .iter()
        .filter(|source| {
            checks = checks.saturating_add(1);
            !target.accepts(source)
        })
        .collect::<Vec<_>>();
    if component_sources.is_empty() {
        for source in sources {
            checks = checks.saturating_add(1);
            if !target.accepts(source) {
                break;
            }
        }
        return (checks, 0);
    }
    if component_sources.len() != items.len() {
        return (checks, 0);
    }
    let mut capacities = BTreeMap::<ConcreteType, usize>::new();
    for item in items {
        *capacities.entry(item.clone()).or_default() += 1;
    }
    fn walk(
        sources: &[&ConcreteType],
        index: usize,
        capacities: &mut BTreeMap<ConcreteType, usize>,
        checks: &mut u64,
        branches: &mut u64,
    ) {
        let Some(source) = sources.get(index) else {
            return;
        };
        let candidates = capacities
            .iter()
            .filter(|(component, remaining)| {
                if **remaining == 0 {
                    return false;
                }
                *checks = checks.saturating_add(1);
                component.accepts(source)
            })
            .map(|(component, _)| component.clone())
            .collect::<Vec<_>>();
        for component in candidates {
            *branches = branches.saturating_add(1);
            if let Some(remaining) = capacities.get_mut(&component) {
                *remaining -= 1;
            }
            walk(sources, index + 1, capacities, checks, branches);
            if let Some(remaining) = capacities.get_mut(&component) {
                *remaining += 1;
            }
        }
    }
    let mut branches = 0_u64;
    walk(
        &component_sources,
        0,
        &mut capacities,
        &mut checks,
        &mut branches,
    );
    (checks, branches)
}

fn descriptor_node_count(ty: &ConcreteType) -> u64 {
    let parts = ty.parts().into_iter();
    1 + parts.map(descriptor_node_count).sum::<u64>()
}

fn descriptor_hashed_bytes(ty: &ConcreteType) -> u64 {
    let own = serde_json::to_vec(ty).map_or(0, |bytes| bytes.len() as u64);
    let parts = ty.parts().into_iter();
    own + parts.map(descriptor_hashed_bytes).sum::<u64>()
}

fn truthy(v: &Value) -> bool {
    !matches!(raw(v), Value::Unit | Value::Bool(false))
}
fn value_string(v: &Value) -> String {
    match raw(v) {
        Value::Unit => "()".into(),
        Value::Str(s) => s.clone(),
        Value::Int(n) => n.to_string(),
        Value::Float(n) => n.to_string(),
        Value::Bool(n) => n.to_string(),
        Value::Type(t) => t.to_string(),
        Value::TypeDecl(d) => d.name.clone(),
        Value::TypeTag(t) => t.to_mag_type().to_string(),
        _ => format!("<{:?}>", v.type_name()),
    }
}

fn strip_margin(value: &str) -> String {
    value
        .split_inclusive('\n')
        .map(|line| {
            let margin = line.char_indices().find_map(|(index, character)| {
                if character == '|' {
                    Some(Some(index + character.len_utf8()))
                } else if character.is_whitespace() {
                    None
                } else {
                    Some(None)
                }
            });
            match margin.flatten() {
                Some(content_start) => &line[content_start..],
                None => line,
            }
        })
        .collect()
}

/// Equality of the language: constructors and contents. The checker has already
/// made sure that both sides have one type. The types that the values carry say
/// nothing more, and can say less: `none()` in a binding does not know its `T`.
pub(crate) fn equal(env: &Env, a: &Value, b: &Value) -> bool {
    env.profile_counters(|counters| {
        counters.value_equality_visits += 1;
    });
    match (raw(a), raw(b)) {
        (Value::Unit, Value::Unit) => true,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Int(a), Value::Int(b)) => a == b,
        // Equality is bit-exact, including the sign of zero and NaN payloads.
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (Value::Bool(a), Value::Bool(b)) => a == b,
        // `[1, 2]` given as a tuple is still a list here.
        (Value::List(a) | Value::Product(a), Value::List(b) | Value::Product(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(left, right)| equal(env, left, right))
        }
        (Value::Map(a), Value::Map(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.iter().any(|(other_key, other_value)| {
                        equal(env, key, other_key) && equal(env, value, other_value)
                    })
                })
        }
        (Value::Set(a), Value::Set(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|item| b.iter().any(|other| equal(env, item, other)))
        }
        (Value::Fields(a), Value::Fields(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| equal(env, value, other)))
        }
        (
            Value::Adt {
                constructor: left_constructor,
                payload: left_payload,
                ..
            },
            Value::Adt {
                constructor: right_constructor,
                payload: right_payload,
                ..
            },
        ) => left_constructor == right_constructor && equal(env, left_payload, right_payload),
        (Value::JsonValue(a), Value::JsonValue(b)) => json_equal(a, b),
        _ => false,
    }
}

pub(crate) fn json_equal(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value as Json;
    match (a, b) {
        (Json::Number(a), Json::Number(b)) if a.is_f64() && b.is_f64() => a
            .as_f64()
            .zip(b.as_f64())
            .is_some_and(|(a, b)| a.to_bits() == b.to_bits()),
        (Json::Array(a), Json::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| json_equal(a, b))
        }
        (Json::Object(a), Json::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, a)| b.get(k).is_some_and(|b| json_equal(a, b)))
        }
        _ => a == b,
    }
}

fn raw(value: &Value) -> &Value {
    match value {
        Value::Typed(inner, _) => raw(inner),
        other => other,
    }
}

fn is_type_declaration(form: &Form) -> bool {
    matches!(form, Form::Type(_))
}

/// The name a form declares. The record that a constructor declares inline has a
/// name with a dot, which no import reaches.
fn declared_name(form: &Form) -> Option<&String> {
    match form {
        Form::Type(declaration) if !declaration.name.contains('.') => Some(&declaration.name),
        Form::Block(BlockItem::Let { name, .. }) => Some(name),
        _ => None,
    }
}

/// What a module declares, by name.
type ModuleValues = BTreeMap<String, Vec<Value>>;

fn eval_module(env: &mut Env, name: &str) -> Result<ModuleValues, MagError> {
    if let Some(values) = env.module_cached(name) {
        return Ok(values);
    }
    env.begin_module(name)?;
    let ModuleSource { path, text, parsed } = &*env.read_module(name)?;
    env.observe(
        || crate::observation::Query::module(env.module_roots(), name),
        path,
        text,
    );
    let mut module = env.module_env(name);
    let eval_phase = env.profile_phase(Phase::ModuleEvaluate);
    eval_program(&mut module, parsed)?;
    drop(eval_phase);
    let names = parsed.forms.iter().filter_map(declared_name);
    let values = module.user_defs(&names.cloned().collect());
    env.finish_module(name, values.clone());
    Ok(values)
}

/// A declaration of an imported module.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Export {
    module: String,
    name: String,
}

/// Something that a name in a module can mean. Ordered by its description.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Meaning {
    description: String,
    kind: MeaningKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MeaningKind {
    Builtin,
    LocalType,
    LocalValue,
    /// The first part of the names of imported modules.
    Namespace,
    ImportedType,
    ImportedValue,
}

/// The imports of one module.
struct Imports<'a> {
    imports: Vec<&'a Import>,
    /// The names each imported module declares, and whether as a type.
    exports: BTreeMap<String, BTreeMap<String, bool>>,
    /// The modules whose declarations can be used by their full names.
    qualified: BTreeSet<String>,
    aliases: BTreeMap<String, BTreeSet<String>>,
    /// The declarations that names without a module stand for. One declaration can
    /// come in several times, and overloads of a name are one declaration here.
    opened: BTreeMap<String, BTreeSet<Export>>,
}

impl<'a> Imports<'a> {
    fn read(env: &Env, module: &'a Module) -> Result<Self, MagError> {
        let imports = module
            .forms
            .iter()
            .filter_map(|form| match form {
                Form::Import(import) => Some(import),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut exports = BTreeMap::new();
        for import in &imports {
            if !exports.contains_key(&import.module) {
                let mut names = BTreeMap::new();
                for form in &env.read_module(&import.module)?.parsed.forms {
                    if let Some(name) = declared_name(form) {
                        *names.entry(name.clone()).or_insert(false) |= is_type_declaration(form);
                    }
                }
                exports.insert(import.module.clone(), names);
            }
        }
        let mut imports = Self {
            imports,
            exports,
            qualified: BTreeSet::new(),
            aliases: BTreeMap::new(),
            opened: BTreeMap::new(),
        };
        imports.expose()?;
        Ok(imports)
    }

    /// Reads what each import makes visible, and under which name.
    fn expose(&mut self) -> Result<(), MagError> {
        let mut open = BTreeSet::new();
        let mut hidden = BTreeSet::new();
        for import in &self.imports {
            let module = &import.module;
            match &import.exposure {
                ImportExposure::NamespaceAlias(alias) => {
                    let modules = self.aliases.entry(alias.clone()).or_default();
                    modules.insert(module.clone());
                    continue;
                }
                ImportExposure::Open => {
                    open.insert(module);
                }
                ImportExposure::Qualified => {}
                ImportExposure::Selective(selectors) => {
                    for selector in selectors {
                        if !self.exports[module].contains_key(&selector.export) {
                            return Err(MagError::Unresolved(format!(
                                "{module}.{} (import selector)",
                                selector.export
                            )));
                        }
                        let export = Export {
                            module: module.clone(),
                            name: selector.export.clone(),
                        };
                        match &selector.local {
                            Some(local) => {
                                let exports = self.opened.entry(local.clone()).or_default();
                                exports.insert(export);
                            }
                            None => {
                                hidden.insert(export);
                            }
                        }
                    }
                }
            }
            self.qualified.insert(module.clone());
        }
        for module in open {
            for name in self.exports[module].keys() {
                let export = Export {
                    module: module.clone(),
                    name: name.clone(),
                };
                if !hidden.contains(&export) {
                    self.opened.entry(name.clone()).or_default().insert(export);
                }
            }
        }
        Ok(())
    }

    fn is_type(&self, export: &Export) -> bool {
        self.exports[&export.module][&export.name]
    }

    /// Everything that each name in the module can mean.
    fn meanings(&self, module: &Module) -> BTreeMap<String, BTreeSet<Meaning>> {
        let mut meanings = BTreeMap::<String, BTreeSet<Meaning>>::new();
        let mut add = |name: &str, kind, description| {
            let meaning = Meaning { description, kind };
            meanings.entry(name.to_owned()).or_default().insert(meaning);
        };
        for form in &module.forms {
            if let Some(name) = declared_name(form) {
                if is_type_declaration(form) {
                    add(name, MeaningKind::LocalType, format!("local type {name}"));
                } else {
                    add(name, MeaningKind::LocalValue, format!("local let {name}"));
                }
            }
        }
        for name in Env::builtin_names() {
            add(name, MeaningKind::Builtin, format!("builtin {name}"));
        }
        for module in &self.qualified {
            let root = module.split('.').next().unwrap_or(module);
            add(
                root,
                MeaningKind::Namespace,
                format!("canonical namespace {root}"),
            );
        }
        for (alias, modules) in &self.aliases {
            for module in modules {
                add(
                    alias,
                    MeaningKind::Namespace,
                    format!("namespace alias {alias} for {module}"),
                );
            }
        }
        let imported = |export: &Export| {
            let kind = if self.is_type(export) {
                MeaningKind::ImportedType
            } else {
                MeaningKind::ImportedValue
            };
            (
                kind,
                format!("imported export {}.{}", export.module, export.name),
            )
        };
        for (local, exports) in &self.opened {
            for export in exports {
                let (kind, description) = imported(export);
                add(local, kind, description);
            }
        }
        // `a.b` can be the module `a.b` and the export `b` of the module `a`.
        for module in &self.qualified {
            for (at, _) in module.match_indices('.') {
                let (prefix, rest) = (&module[..at], &module[at + 1..]);
                let name = rest.split('.').next().unwrap_or(rest);
                let exports = self.exports.get(prefix);
                if self.qualified.contains(prefix)
                    && exports.is_some_and(|exports| exports.contains_key(name))
                {
                    let full_name = format!("{prefix}.{name}");
                    let (kind, description) = imported(&Export {
                        module: prefix.into(),
                        name: name.into(),
                    });
                    add(&full_name, kind, description);
                    let namespace = format!("canonical namespace {full_name}");
                    add(&full_name, MeaningKind::Namespace, namespace);
                }
            }
        }
        meanings
    }

    fn collision(&self, name: &str, meanings: &BTreeSet<Meaning>, detail: &str) -> String {
        let mut repairs = BTreeSet::new();
        for import in &self.imports {
            let module = &import.module;
            match &import.exposure {
                ImportExposure::Open if self.exports[module].contains_key(name) => {
                    repairs.insert(format!(
                        "replace `import {module}` with `import {module}.{{}}`, or add `import {module}.{{{name} as _}}`"
                    ));
                }
                ImportExposure::Selective(selectors) => {
                    for selector in selectors {
                        if selector.local.as_deref() == Some(name) {
                            repairs.insert(format!(
                                "remove or rename selector `{module}.{{{}}}`",
                                selector.export
                            ));
                        }
                    }
                }
                ImportExposure::Qualified if module.split('.').next() == Some(name) => {
                    repairs.insert(format!(
                        "replace `import {module}.{{}}` with `import {module} as alias` and qualify its uses through `alias`"
                    ));
                }
                _ => {}
            }
        }
        let repairs = repairs.into_iter().collect::<Vec<_>>().join("; ");
        let candidates = meanings
            .iter()
            .map(|meaning| meaning.description.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "import collision at '{name}'; candidates: {candidates}{detail}{}{repairs}",
            if repairs.is_empty() {
                ""
            } else {
                "; repairs: "
            }
        )
    }
}

/// Whether two meanings of one name collide whatever they are. Values are
/// overloadable: two of them collide only when they have the same type, which is
/// known after the modules are evaluated and, for a local `let`, after it is checked.
/// Types are not, but several imports can bring the same type to a name, directly
/// and through transparent aliases; that too is known only after evaluation.
fn collides_by_name(meanings: &BTreeSet<Meaning>) -> bool {
    use MeaningKind::{Builtin, ImportedType, ImportedValue, LocalType, LocalValue};
    let all = |test: fn(MeaningKind) -> bool| meanings.iter().all(|meaning| test(meaning.kind));
    meanings.len() > 1
        && !all(|kind| matches!(kind, LocalValue | ImportedValue))
        && !all(|kind| matches!(kind, ImportedType))
        && !all(|kind| matches!(kind, Builtin | LocalType | LocalValue))
}

fn eval_imports(env: &mut Env, module: &Module) -> Result<(), MagError> {
    let imports = Imports::read(env, module)?;
    let meanings = imports.meanings(module);
    if let Some((name, meanings)) = meanings
        .iter()
        .find(|(_, meanings)| collides_by_name(meanings))
    {
        return Err(MagError::Type(imports.collision(name, meanings, "")));
    }

    let mut modules = BTreeMap::new();
    for import in &imports.imports {
        if !modules.contains_key(&import.module) {
            modules.insert(import.module.clone(), eval_module(env, &import.module)?);
        }
    }
    for module in &imports.qualified {
        env.install_module(module, modules[module].clone());
    }
    for (alias, targets) in &imports.aliases {
        if let Some(module) = targets.first() {
            env.install_module(alias, modules[module].clone());
        }
    }
    let mut pending = BTreeMap::new();
    for (local, exports) in &imports.opened {
        let meanings = &meanings[local];
        let collision = |detail: &str| MagError::Type(imports.collision(local, meanings, detail));
        if exports.len() > 1 && exports.iter().all(|export| imports.is_type(export)) {
            let types = exports
                .iter()
                .filter_map(
                    |export| match modules[&export.module].get(&export.name)?.first()? {
                        Value::TypeDecl(declaration) => Some(declaration),
                        _ => None,
                    },
                )
                .collect::<Vec<_>>();
            let declaration = one_type(env, &types, collision)?.clone();
            env.define(local, Value::TypeDecl(declaration));
            continue;
        }
        // One name may gather values from several declarations. They form an
        // overload set unless two of them have the same type.
        let mut installed = Vec::<(&Export, &Value)>::new();
        for export in exports {
            for value in modules[&export.module]
                .get(&export.name)
                .into_iter()
                .flatten()
            {
                let ty = checker::canonical_value_type(value);
                if installed.iter().any(|(source, existing)| {
                    *source != export && checker::canonical_value_type(existing) == ty
                }) {
                    let ty = checker::value_type(value);
                    let ty = ty.map_or_else(|| "value".into(), |ty| ty.to_string());
                    return Err(collision(&format!("; same type {ty}")));
                }
                installed.push((export, value));
            }
        }
        let is_local = |meaning: &Meaning| meaning.kind == MeaningKind::LocalValue;
        if !installed.is_empty() && meanings.iter().any(is_local) {
            pending.insert(
                local.clone(),
                imports.collision(local, meanings, "; same type"),
            );
        }
        for (_, value) in installed {
            env.define(local, value.clone());
        }
    }
    env.set_pending_import_collisions(pending);
    Ok(())
}

/// The type that several imports bring to one name. The same type is one binding,
/// however it was reached; two different types are a collision.
fn one_type<'a>(
    env: &Env,
    types: &[&'a TypeDecl],
    collision: impl Fn(&str) -> MagError,
) -> Result<&'a TypeDecl, MagError> {
    let identities = types
        .iter()
        .map(|declaration| checker::declared_type_identity(env, declaration))
        .collect::<Result<Vec<_>, _>>()?;
    if identities.iter().any(|identity| *identity != identities[0]) {
        let distinct = identities.iter().map(ToString::to_string);
        let distinct = distinct.collect::<BTreeSet<_>>();
        let distinct = distinct.into_iter().collect::<Vec<_>>().join(", ");
        return Err(collision(&format!("; distinct types {distinct}")));
    }
    // Bind the nominal declaration itself when it is among them.
    let nominal = types.iter().zip(&identities).find(|(declaration, identity)| {
        matches!(identity, MagType::Named(name, _) if *name == declaration.name)
    });
    Ok(nominal.map_or(types[0], |(declaration, _)| declaration))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authored::{BlockItem, Expr, Function, Parameter, Type};

    /// The value of a function literal, with what `env` holds captured.
    fn function(env: &mut Env, function: Function) -> Result<Value, MagError> {
        let _fuel = fuel::ensure(crate::CompilerLimits::default());
        let block = [BlockItem::Expr(Expr::Function(function))];
        let checked = crate::checker::compile_block(env, &block)?;
        eval_checked_block(env, &checked)
    }

    /// `fn() -> Int` that returns the binding `name`.
    fn constant_function(
        env: &Env,
        name: &str,
        closure: Vec<(String, Value)>,
    ) -> Result<Value, MagError> {
        let mut captured = env.child_for_call(&[]);
        for (name, value) in closure {
            captured.define(&name, value);
        }
        captured.define("Int", Value::Type(MagType::Int));
        let literal = Function {
            type_params: vec![],
            params: vec![],
            result: Type::Name("Int".into()),
            body: vec![BlockItem::Expr(Expr::Name(name.into()))],
        };
        function(&mut captured, literal)
    }

    fn typed_int(value: Value) -> i64 {
        match value {
            Value::Typed(value, _) => match value.as_ref() {
                Value::Int(value) => *value,
                other => panic!("expected typed Int, got {other:?}"),
            },
            other => panic!("expected typed Int, got {other:?}"),
        }
    }

    #[test]
    fn float_equality_preserves_every_bit() {
        let env = Env::new();
        let nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let other_nan = f64::from_bits(0x7ff8_0000_0000_0002);
        assert!(equal(&env, &Value::Float(nan), &Value::Float(nan)));
        assert!(!equal(&env, &Value::Float(nan), &Value::Float(other_nan)));
        assert!(!equal(&env, &Value::Float(0.0), &Value::Float(-0.0)));
    }

    #[test]
    fn group_by_defensively_rejects_a_runtime_non_string_key() {
        let env = Env::new();
        let values = Value::List(Arc::new(vec![Value::List(Arc::new(vec![Value::Int(1)]))]));
        let error = builtin(
            &env,
            "group_by",
            &[Value::BuiltinFn("count".into()), values],
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "eval: group_by callback must return String"
        );
    }

    #[test]
    fn default_evaluation_budget_counts_no_steps() {
        let limit = crate::CompilerLimits::default().evaluation_steps;
        assert_eq!(limit, crate::CompilerLimits::UNLIMITED_STEPS);
        let _fuel = fuel::install(limit);
        for _ in 0..1_000 {
            fuel::step().unwrap();
        }
        assert_eq!(
            fuel::remaining(),
            Some(crate::CompilerLimits::UNLIMITED_STEPS)
        );
    }

    #[test]
    fn an_explicit_evaluation_budget_still_stops_evaluation() {
        let _fuel = fuel::install(3);
        for _ in 0..3 {
            fuel::step().unwrap();
        }
        assert!(matches!(fuel::step(), Err(MagError::Budget(_))));
    }

    #[test]
    fn lexical_closure_overrides_colliding_caller_binding() {
        let mut caller = Env::new();
        caller.define("value", Value::Int(99));
        let function =
            constant_function(&caller, "value", vec![("value".into(), Value::Int(1))]).unwrap();
        let _fuel = fuel::install(100);

        assert_eq!(typed_int(apply(&caller, &function, &[]).unwrap()), 1);
    }

    #[test]
    fn caller_only_late_binding_is_invisible() {
        let mut caller = Env::new();
        caller.define("late", Value::Int(42));
        let result = constant_function(&caller, "late", vec![]);

        assert!(matches!(result, Err(MagError::Unresolved(name)) if name == "late"));
    }

    #[test]
    fn checked_same_type_closure_duplicates_are_ambiguous() {
        let caller = Env::new();
        let result = constant_function(
            &caller,
            "value",
            vec![
                ("value".into(), Value::Int(1)),
                ("value".into(), Value::Int(2)),
            ],
        );

        assert!(result
            .unwrap_err()
            .to_string()
            .contains("ambiguous overload value"));
    }

    #[test]
    fn value_parameters_override_same_named_generic_bindings() {
        let mut env = Env::new();
        let literal = Function {
            type_params: vec!["T".into()],
            params: vec![Parameter {
                name: "T".into(),
                ty: Type::Name("T".into()),
            }],
            result: Type::Name("T".into()),
            body: vec![BlockItem::Expr(Expr::Name("T".into()))],
        };
        let function = function(&mut env, literal).unwrap();
        let _fuel = fuel::install(100);

        assert_eq!(
            typed_int(apply(&Env::new(), &function, &[Value::Int(7)]).unwrap()),
            7
        );
    }

    #[test]
    fn memoized_result_is_independent_of_caller_only_bindings() {
        let mut first_caller = Env::new();
        let function = constant_function(
            &first_caller,
            "value",
            vec![("value".into(), Value::Int(1))],
        )
        .unwrap();
        first_caller.define("value", Value::Int(99));
        let mut second_caller = first_caller.child_for_call(&[]);
        second_caller.define("value", Value::Int(100));
        let _fuel = fuel::install(100);

        assert_eq!(typed_int(apply(&first_caller, &function, &[]).unwrap()), 1);
        assert_eq!(typed_int(apply(&second_caller, &function, &[]).unwrap()), 1);
    }

    #[test]
    fn repeated_call_reuses_the_cached_shared_result_without_spending_fuel() {
        let source = r#"
            let values = [1, 2, 3]
            let copy: fn(List<Int>) -> List<Int> = |items| =>
              map(((|item| => item): fn(Int) -> Int), items)
            let copied = copy(values)
            artifact(())
        "#;
        let source = crate::diagnostic::SourceSnapshot::named("test.mag", source);
        let module =
            crate::syntax::parse_source(&source, None, crate::syntax::SourceRole::Entry).unwrap();
        let mut env = Env::new();
        let _fuel = fuel::install(1_000);
        eval_program(&mut env, &module).unwrap();
        let argument = env.lookup("values").unwrap().clone();
        let function = env.lookup("copy").unwrap().clone();

        let first = apply(&env, &function, std::slice::from_ref(&argument)).unwrap();
        let after_first = fuel::remaining().unwrap();
        let second = apply(&env, &function, &[argument]).unwrap();

        assert_eq!(fuel::remaining(), Some(after_first));
        match (first, second) {
            (Value::Typed(left, _), Value::Typed(right, _)) => {
                assert!(Arc::ptr_eq(&left, &right));
            }
            values => panic!("expected typed results, got {values:?}"),
        }
    }

    #[test]
    fn a_fold_holds_one_accumulator_and_a_map_every_result() {
        let source = r#"
            let double: fn(List<Int>) -> List<Int> = |half| => concat(half, half)
            let items = double(double(double([0, 0, 0, 0, 0, 0, 0, 0])))
            let append: fn(List<Int>, Int) -> List<Int> = |gathered, item| => {
              let one = [item]
              let longer = concat(gathered, one)
              longer
            }
            let wrap: fn(Int) -> List<Int> = |item| => {
              let one = [item]
              one
            }
            artifact(())
        "#;
        let source = crate::diagnostic::SourceSnapshot::named("test.mag", source);
        let module =
            crate::syntax::parse_source(&source, None, crate::syntax::SourceRole::Entry).unwrap();
        // Memoization keeps results of its own.
        let mut env = Env::for_program(
            std::path::Path::new("."),
            vec![],
            None,
            crate::CompilerLimits {
                memoized_calls: 0,
                ..crate::CompilerLimits::default()
            },
        );
        let _fuel = fuel::install(crate::CompilerLimits::default());
        eval_program(&mut env, &module).unwrap();
        let items = env.lookup("items").unwrap();
        let held_after = |name: &str, args: &[Value]| {
            let before = env.held_results();
            let result = builtin(&env, name, args).unwrap();
            assert_eq!(collection(name, &result).unwrap().len(), 64, "{name}");
            env.held_results() - before
        };

        let start = Value::List(Arc::new(vec![]));
        let append = env.lookup("append").unwrap();
        assert_eq!(held_after("fold", &[append, start, items.clone()]), 1);
        let wrap = env.lookup("wrap").unwrap();
        assert_eq!(held_after("map", &[wrap, items]), 64);
    }
}
