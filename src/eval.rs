//! Runs a checked program.

mod builtins;
mod call;
mod conformance;
mod descriptors;
mod force;
pub(crate) mod fuel;
mod imports;
#[cfg(test)]
mod tests;
mod values;

use crate::authored::{Form, Module, TypeDeclaration, TypeDeclarationBody};
use crate::checked::{
    BindingId, CheckedBlock, CheckedExpr, CheckedExprKind, CheckedPattern, ConstructorDecl,
    ConstructorDeclarationId, FieldTypes, FnValue, TypeDecl, TypeDeclBody, Value,
};
use crate::checker;
use crate::env::{BindingForce, BindingSlot, Env};
use crate::error::MagError;
use crate::profile::Phase;
use crate::types::{ConcreteType, MagType};
use call::{apply_with_signature, open_call_error};
use conformance::checked_typed_value;
use force::{cycle_error, enter_call_binding, enter_force, force_stack_active};
use imports::eval_imports;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
pub(crate) use values::{equal, json_equal};
use values::{raw, truthy};

pub(crate) fn eval_program(env: &mut Env, module: &Module) -> Result<Value, MagError> {
    let _fuel = fuel::ensure(env.compiler_limits());
    let checked = check_program(env, module)?;
    eval_program_body(env, &checked)
}

pub(crate) fn check_program(env: &mut Env, module: &Module) -> Result<CheckedBlock, MagError> {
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
    let _checking = env.profile_phase(Phase::Checking);
    checker::compile_block(env, &source).map_err(|error| enrich_unresolved_import(env, error))
}

pub(crate) fn eval_program_body(env: &mut Env, checked: &CheckedBlock) -> Result<Value, MagError> {
    let held = env.held_results();
    let evaluated = eval_checked_block(env, checked);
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
        if *existing != declaration {
            return Err(MagError::Type(format!(
                "conflicting semantic type declaration {}",
                declaration.name
            )));
        }
    }
    env.define(&authored.name, Value::TypeDecl(Arc::new(declaration)));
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
    let (binding, initializer) = match env.begin_force(id)? {
        BindingForce::Ready(value) => return Ok(value),
        BindingForce::Initialize(binding, initializer) => (binding, initializer),
        BindingForce::Cycle(binding) => return Err(cycle_error(env, binding)),
    };
    let _force = enter_force(binding);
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
        CheckedExprKind::Project { value, index } => {
            let Value::Product(items) = eval_checked_expr(env, value)? else {
                return Err(MagError::Type("expected a tuple for projection".into()));
            };
            items
                .get(*index)
                .cloned()
                .ok_or_else(|| MagError::Type(format!("tuple has no element at index {index}")))
        }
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
            Ok(Value::Fields(Arc::new(fields), env.fresh_origin()))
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
                Value::Fields(fields, _) => fields.get(field).cloned(),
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
            owner: Arc::new(runtime_type(env, owner)),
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
                .find(|arm| match &arm.pattern {
                    CheckedPattern::Constructor { id, .. } => *id == **constructor,
                    CheckedPattern::AnythingElse => true,
                })
                .ok_or_else(|| {
                    MagError::Type(format!(
                        "match has no arm for selected constructor {}",
                        constructor.name
                    ))
                })?;
            let CheckedPattern::Constructor { binding, .. } = &arm.pattern else {
                return eval_checked_expr(env, &arm.body);
            };
            let payload = payload.as_ref().clone();
            env.push_scope();
            env.define_ready(binding.id, payload);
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
            let runtime_types = type_bindings
                .iter()
                .map(|(name, ty)| (name.clone(), runtime_type(env, ty)))
                .collect::<BTreeMap<_, _>>();
            let _call_binding = match &callee.kind {
                CheckedExprKind::BindingRef(id) if force_stack_active() => {
                    Some(enter_call_binding(*id))
                }
                _ => None,
            };
            let resolved_signature = Arc::new(runtime_type(env, &callee.ty));
            let value = apply_with_signature(
                env,
                &function,
                &args,
                Some(&resolved_signature),
                &runtime_types,
            )
            .map_err(|error| open_call_error(env, error, callee, &function, type_bindings))?;
            Ok(with_checked_type(env, value, &expression.ty))
        }
        CheckedExprKind::Function(function) => Ok(Value::Fn(Arc::new(FnValue {
            origin: env.fresh_origin(),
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
        CheckedExprKind::TypeTag(ty) => {
            let ty = ConcreteType::resolve(env, &runtime_type(env, ty))?;
            Ok(Value::TypeTag(Arc::new(ty)))
        }
    }
}

/// A native map or set keeps the type it was checked at, which an empty one
/// could not say itself. So does the record that `assoc` returns.
fn with_checked_type(env: &Env, value: Value, ty: &MagType) -> Value {
    let is_record = matches!(value, Value::Fields(_, _));
    let keeps = |ty: &MagType| match ty {
        MagType::Map(_, _) | MagType::Set(_) => true,
        MagType::Named(_, _) => is_record,
        _ => false,
    };
    if !keeps(ty) && !matches!(ty, MagType::Var(_)) {
        return value;
    }
    let ty = runtime_type(env, ty);
    if keeps(&ty) {
        Value::Typed(Arc::new(value), Arc::new(ty))
    } else {
        value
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
        env.type_argument(name)
    })
}

fn binding_initialization_error(name: &str, error: MagError) -> MagError {
    match error {
        MagError::Type(message) => MagError::Type(format!("initializing {name}: {message}")),
        MagError::Eval(message) => MagError::Eval(format!("initializing {name}: {message}")),
        MagError::OpenType { variable, within } => MagError::OpenType {
            variable,
            within: format!("initializing {name}: {within}"),
        },
        other => other,
    }
}
