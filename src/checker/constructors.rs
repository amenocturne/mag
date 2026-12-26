//! The constructors of a type, and values built with them.

use super::compatible::compatible_with_bindable;
use super::function::resulting_lambda;
use super::lists::compile_vector;
use super::names::CheckedScope;
use super::records::named_field_types;
use super::resolve::{expand_transparent_alias, resolve_type};
use super::variables::{
    fresh_open_variable, has_open_variables, has_type_variables, leaves_type_open, substitute_fully,
};
use super::{checked, compile_expr, infer, resolve_checked_types, InferError};
use crate::authored::{ConstructorArguments, Expr, NamePath, Type};
use crate::checked::{
    CheckedExpr, CheckedExprKind, ConstructorDecl, ConstructorDeclarationId, TypeDeclBody, Value,
};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The arguments of a construction as the program writes them, in either spelling:
/// an explicit construction, or a dotted call that means a constructor.
#[derive(Clone, Copy)]
pub(super) enum WrittenArguments<'a> {
    Positional(&'a [Expr]),
    Named(&'a [(String, Expr)]),
    /// No argument list: `Owner.Constructor`, the spelling of a constructor
    /// declared without a payload.
    Bare,
}

impl<'a> From<&'a ConstructorArguments> for WrittenArguments<'a> {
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
pub(super) struct ConstructionOwner {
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
        let short = short_name(&self.declared);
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
            let mut types = candidates.iter().filter(|value| value.is_type());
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

/// The type that owns `Owner.Constructor`, when the path's owner names a type.
/// A constructor lives in its type's scope, so a dotted call is a construction
/// exactly when its owner resolves as a type.
pub(super) fn constructor_owner(
    env: &Env,
    vars: &HashSet<String>,
    path: &NamePath,
) -> Option<ConstructionOwner> {
    resolve_construction_owner(env, vars, &Type::Name(path.owner()?)).ok()
}

/// `Owner.Constructor {field: value}` parses as a braced record of a type
/// named `Owner.Constructor`; it is a construction when `Owner` is a type.
pub(super) fn braced_construction<'a>(
    env: &Env,
    vars: &HashSet<String>,
    target: &'a Type,
    value: &'a Expr,
) -> Option<(ConstructionOwner, &'a str, WrittenArguments<'a>)> {
    let (Type::Name(path), Expr::Fields(fields)) = (target, value) else {
        return None;
    };
    Some((
        constructor_owner(env, vars, path)?,
        path.last(),
        WrittenArguments::Named(fields),
    ))
}

pub(super) fn resolve_authored_constructor_owner(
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

/// What the arguments of a construction mean for the payload of its constructor.
enum Payload<'a> {
    Unit,
    /// The payload itself.
    Value(&'a Expr),
    /// The components of a tuple.
    Items(&'a [Expr]),
    /// The fields of a record, each with its declared type.
    Fields(Vec<(String, &'a Expr, MagType)>),
}

/// Looks `name` up in the scope of the type being constructed.
fn constructor_to_build(
    env: &Env,
    owner: &MagType,
    name: &str,
) -> Result<ConstructorDecl, MagError> {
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
    let constructor = member(constructors, owner, name)?;
    if declaration.params.len() != arguments.len() {
        return Err(MagError::Type(format!(
            "{type_name} expects {} type arguments, got {}; construct it with explicit arguments as {}<...>.{name}(...)",
            declaration.params.len(),
            arguments.len(),
            short_name(type_name),
        )));
    }
    Ok(constructor.substitute(&declaration.substitution(arguments)))
}

/// The name of a type without the module it is declared in.
fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// A constructor declared without a payload is written `Type.C`, with no argument
/// list; every other constructor is applied to its payload.
fn check_construction_spelling(
    constructor: &ConstructorDecl,
    arguments: WrittenArguments<'_>,
) -> Result<(), MagError> {
    let ConstructorDeclarationId { owner, name } = &constructor.id;
    let short = short_name(owner);
    match (constructor.payloadless, arguments) {
        (true, WrittenArguments::Bare)
        | (false, WrittenArguments::Positional(_) | WrittenArguments::Named(_)) => Ok(()),
        (true, _) => Err(MagError::Type(format!(
            "constructor {owner}.{name} has no payload and takes no argument list; write {short}.{name}"
        ))),
        (false, WrittenArguments::Bare) => Err(MagError::Type(format!(
            "constructor {owner}.{name} takes a payload of type {}; write {short}.{name}(...)",
            constructor.payload
        ))),
    }
}

fn payload<'a>(
    env: &Env,
    constructor: &ConstructorDecl,
    arguments: WrittenArguments<'a>,
) -> Result<Payload<'a>, MagError> {
    check_construction_spelling(constructor, arguments)?;
    let ConstructorDecl {
        id, payload: ty, ..
    } = constructor;
    match arguments {
        WrittenArguments::Bare => Ok(Payload::Unit),
        WrittenArguments::Positional(values) => match inline_field_order(env, id, ty) {
            Some(order) => positional_fields(env, constructor, order, values),
            None => match values {
                [value] => Ok(Payload::Value(value)),
                [_, _, ..] if matches!(ty, MagType::Product(_)) => Ok(Payload::Items(values)),
                _ => Err(MagError::Type(format!(
                    "constructor {}.{} takes a payload of type {ty}, got {} arguments",
                    id.owner,
                    id.name,
                    values.len()
                ))),
            },
        },
        WrittenArguments::Named(fields) => {
            let expected_fields = named_field_types(env, ty).ok_or_else(|| {
                MagError::Type(format!(
                    "constructor {}.{} takes a payload of type {ty}, not named fields",
                    id.owner, id.name
                ))
            })?;
            let authored_names = fields.iter().map(|(name, _)| name).collect::<HashSet<_>>();
            let expected_names = expected_fields.keys().collect::<HashSet<_>>();
            if authored_names != expected_names || authored_names.len() != fields.len() {
                return Err(MagError::Type(format!(
                    "constructor fields must exactly match {ty}"
                )));
            }
            let typed = |(name, value): &'a (String, Expr)| {
                (name.clone(), value, expected_fields[name].clone())
            };
            Ok(Payload::Fields(fields.iter().map(typed).collect()))
        }
    }
}

/// Positional arguments of a record payload fill its fields in declared order.
fn positional_fields<'a>(
    env: &Env,
    constructor: &ConstructorDecl,
    order: Vec<String>,
    values: &'a [Expr],
) -> Result<Payload<'a>, MagError> {
    let ConstructorDeclarationId { owner, name } = &constructor.id;
    if order.len() != values.len() {
        return Err(MagError::Type(format!(
            "constructor {owner}.{name} takes {} fields ({}), got {} arguments",
            order.len(),
            order.join(", "),
            values.len()
        )));
    }
    let mut types = named_field_types(env, &constructor.payload).unwrap_or_default();
    let fields = order.into_iter().zip(values).map(|(field, value)| {
        let ty = types.remove(&field).ok_or_else(|| {
            MagError::Type(format!(
                "constructor {owner}.{name} has no declared type for field {field}"
            ))
        })?;
        Ok((field, value, ty))
    });
    Ok(Payload::Fields(fields.collect::<Result<_, MagError>>()?))
}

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
    match &env.type_decl(name)?.body {
        TypeDeclBody::Fields(fields) => Some(fields.declared_order.clone()),
        _ => None,
    }
}

pub(super) fn infer_construct(
    env: &Env,
    locals: &[CheckedScope],
    owner: ConstructionOwner,
    constructor: &str,
    arguments: WrittenArguments<'_>,
) -> Result<MagType, InferError> {
    let constructor = constructor_to_build(env, &owner.ty, constructor)?;
    let bindable = owner.bindable();
    let mut substitution = HashMap::new();
    let mut unify = |actual: &MagType, declared: &MagType| {
        unify_payload(env, actual, declared, &mut substitution, &bindable)
    };
    match payload(env, &constructor, arguments)? {
        Payload::Unit => {}
        Payload::Value(value) => unify(&infer(env, locals, value)?, &constructor.payload)?,
        Payload::Items(values) => {
            let types = values.iter().map(|value| infer(env, locals, value));
            let actual = MagType::Product(types.collect::<Result<_, _>>()?);
            unify(&actual, &constructor.payload)?;
        }
        Payload::Fields(fields) => {
            for (name, value, declared) in &fields {
                let actual = infer(env, locals, value)?;
                unify(&actual, declared)
                    .map_err(|error| field_error(&constructor.id, name, error))?;
            }
        }
    }
    // This pass has no expected type, so an argument the payload leaves open
    // stays an inference variable; the checking pass gives the final verdict.
    Ok(owner.resolved(&substitution))
}

pub(super) fn compile_construct(
    env: &Env,
    scopes: &[CheckedScope],
    owner: ConstructionOwner,
    constructor: &str,
    arguments: WrittenArguments<'_>,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let constructor = constructor_to_build(env, &owner.ty, constructor)?;
    let mut owner = owner;
    if let Some(expected @ MagType::Named(expected_name, _)) = expected {
        if *expected_name != constructor.id.owner {
            if let Some(case) = env.case_type(&owner.ty, &constructor.id.name) {
                if same_declaration(&case, expected) {
                    owner.ty = case;
                }
            }
        }
    }
    let declared = &constructor.payload;
    let bindable = owner.bindable();
    // The expected type goes first so that the payload is checked against the
    // most specific payload type; a mismatch is reported once the construction
    // has a type of its own.
    let mut substitution = HashMap::new();
    if let Some(expected) = expected.filter(|expected| same_declaration(expected, &owner.ty)) {
        let mut constrained = HashMap::new();
        if !bindable.is_empty()
            && compatible_with_bindable(env, expected, &owner.ty, &mut constrained, &bindable)
                .is_ok()
        {
            substitution = constrained;
        }
    }
    let payload = payload(env, &constructor, arguments)?;
    // Several arguments and labelled arguments are sugar for a tuple or record
    // payload; ascribing the declared payload type gives them its identity.
    let ascribed = matches!(payload, Payload::Items(_) | Payload::Fields(_));
    let mut payload = match payload {
        Payload::Unit => checked(MagType::Unit, CheckedExprKind::Unit),
        Payload::Value(value) => {
            let value_expected = substitute_fully(declared, &substitution);
            let value = compile_expr(env, scopes, value, Some(&value_expected))?;
            unify_payload(env, &value.ty, declared, &mut substitution, &bindable)?;
            value
        }
        Payload::Items(values) => {
            let tuple_expected = substitute_fully(declared, &substitution);
            let tuple = compile_vector(env, scopes, values, Some(&tuple_expected))?;
            unify_payload(env, &tuple.ty, declared, &mut substitution, &bindable)?;
            tuple
        }
        Payload::Fields(fields) => {
            let fields = compile_payload_fields(
                env,
                scopes,
                &constructor.id,
                &fields,
                &mut substitution,
                &bindable,
            )?;
            checked(declared.clone(), CheckedExprKind::Fields(fields))
        }
    };
    let applied = !matches!(arguments, WrittenArguments::Bare);
    if let Some(error) = owner.undetermined(&constructor.id.name, applied, &substitution) {
        return Err(error);
    }
    resolve_checked_types(&mut payload, &substitution);
    let payload_type = substitute_fully(declared, &substitution);
    if matches!(payload.kind, CheckedExprKind::Fields(_)) {
        payload.ty = payload_type.clone();
    }
    if ascribed {
        payload = checked(
            payload_type.clone(),
            CheckedExprKind::Ascribe {
                target: payload_type,
                value: Box::new(payload),
            },
        );
    }
    let owner = owner.resolved(&substitution);
    Ok(checked(
        owner.clone(),
        CheckedExprKind::Construct {
            owner,
            constructor: Arc::new(constructor.id),
            payload: Box::new(payload),
        },
    ))
}

/// Like the arguments of a call, the fields of one construction are solved
/// together: a field whose type is still undetermined waits for the constraints of
/// the others. A lambda that lacks a parameter type waits unchecked, because a
/// block around it would be checked in vain.
fn compile_payload_fields(
    env: &Env,
    scopes: &[CheckedScope],
    constructor: &ConstructorDeclarationId,
    fields: &[(String, &Expr, MagType)],
    substitution: &mut HashMap<String, MagType>,
    bindable: &HashSet<String>,
) -> Result<Vec<(String, CheckedExpr)>, MagError> {
    let mut checked_fields = Vec::with_capacity(fields.len());
    let mut waiting = fields.iter().collect::<Vec<_>>();
    let mut check_all = false;
    while !waiting.is_empty() {
        let mut still_waiting = Vec::new();
        let mut unchecked = false;
        let mut first_error = None;
        let before = checked_fields.len();
        for field in waiting {
            let (name, value, declared) = field;
            let field_expected = substitute_fully(declared, substitution);
            let lacks_parameter = matches!(&field_expected, MagType::Function(params, _)
                if params.iter().any(leaves_type_open));
            if !check_all && lacks_parameter && resulting_lambda(value).is_some() {
                unchecked = true;
                still_waiting.push(field);
                continue;
            }
            let compiled = compile_expr(env, scopes, value, Some(&field_expected))
                .and_then(|value| {
                    unify_payload(env, &value.ty, declared, substitution, bindable)?;
                    Ok(value)
                })
                .map_err(|error| match error {
                    MagError::Type(_) => field_error(constructor, name, error),
                    other => other,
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
        let progressed = checked_fields.len() > before;
        match first_error {
            Some(error) if !progressed && !unchecked => return Err(error),
            _ => check_all = !progressed,
        }
        waiting = still_waiting;
    }
    Ok(checked_fields)
}

/// Whether two types are uses of one declaration, whatever their type arguments.
pub(super) fn same_declaration(left: &MagType, right: &MagType) -> bool {
    matches!((left, right), (MagType::Named(left, _), MagType::Named(right, _)) if left == right)
}

pub(super) fn adt_constructors(
    env: &Env,
    owner: &MagType,
) -> Result<Vec<ConstructorDecl>, MagError> {
    let not_an_adt = || MagError::Type(format!("match expects an ADT value, got {owner}"));
    let MagType::Named(name, arguments) = owner else {
        return Err(not_an_adt());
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
    let TypeDeclBody::Adt(constructors) = &declaration.body else {
        return Err(not_an_adt());
    };
    let substitution = declaration.substitution(arguments);
    Ok(constructors
        .iter()
        .map(|constructor| constructor.substitute(&substitution))
        .collect())
}

/// The constructor of `owner` called `name`.
pub(super) fn member<'a>(
    constructors: &'a [ConstructorDecl],
    owner: &MagType,
    name: &str,
) -> Result<&'a ConstructorDecl, MagError> {
    let named = constructors
        .iter()
        .find(|constructor| constructor.id.name == name);
    named.ok_or_else(|| {
        let names = constructors
            .iter()
            .map(|constructor| constructor.id.name.as_str())
            .collect::<Vec<_>>();
        MagError::Type(format!(
            "constructor {name} is not a member of {owner}; available constructors: {}",
            names.join(", ")
        ))
    })
}
