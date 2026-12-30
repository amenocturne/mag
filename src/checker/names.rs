//! What a name means: the bindings in scope, and dotted paths.

use super::builtins::collides_with_builtin;
use super::compatible::{compatible, compatible_with_bindable};
use super::constructors::{
    constructor_owner, infer_construct, ConstructionOwner, WrittenArguments,
};
use super::records::record_field;
use super::values::value_type;
use super::variables::{canonical_type, inference_variables, Instance};
use super::{checked, InferError};
use crate::authored::NamePath;
use crate::checked::{BindingId, CheckedExpr, CheckedExprKind, Value};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// Of several matches, keeps the only one that is `preferred`, if it is the only one.
pub(crate) fn prefer_only<T>(matches: &mut Vec<T>, preferred: impl Fn(&T) -> bool) {
    if matches.iter().filter(|found| preferred(found)).count() == 1 {
        matches.retain(preferred);
    }
}

pub(super) fn is_function(ty: &MagType) -> bool {
    matches!(ty, MagType::Function(_, _))
}

pub(crate) fn ambiguous_overload<'a>(
    name: &str,
    types: impl Iterator<Item = &'a MagType>,
) -> MagError {
    MagError::Type(format!(
        "ambiguous overload {name}; candidates: {}",
        types
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

pub(super) fn duplicate_overload(name: &str, ty: &MagType) -> MagError {
    MagError::Type(format!("duplicate visible overload {name}: {ty}"))
}

pub(super) fn infer_name(
    env: &Env,
    locals: &[CheckedScope],
    name: &NamePath,
) -> Result<MagType, InferError> {
    let mut candidates = local_candidates(locals, name);
    if !candidates.is_empty() {
        prefer_only(&mut candidates, |candidate| !is_function(&candidate.ty));
        return match candidates.as_slice() {
            [candidate] if !candidate.generic_binders.is_empty() => Err(InferError::NeedsChecking),
            [candidate] => Ok(candidate.ty.clone()),
            _ => {
                let types = candidates.iter().map(|candidate| &candidate.ty);
                Err(ambiguous_overload(name, types).into())
            }
        };
    }
    let value = env.lookup(name).ok();
    if matches!(&value, Some(Value::Fn(function)) if !function.checked.type_params.is_empty()) {
        return Err(InferError::NeedsChecking);
    }
    if let Some(ty) = value.and_then(|value| value_type(&value)) {
        return Ok(ty);
    }
    let names_value = |path: &str| {
        !local_candidates(locals, path).is_empty()
            || !env.lookup_candidates(path).iter().all(Value::is_type)
    };
    match dotted_reference(env, &mentioned_type_variables(locals), name, names_value) {
        Some(DottedReference::Constructor(owner)) => {
            infer_construct(env, locals, owner, name.last(), WrittenArguments::Bare)
        }
        Some(DottedReference::Field { value, fields }) => {
            let ty = infer_name(env, locals, &value)?;
            Ok(fields
                .iter()
                .try_fold(ty, |ty, field| record_field(env, &ty, field, None))?)
        }
        None => Err(InferError::Unbound {
            name: name.to_string(),
            error: no_value(env, locals, name),
        }),
    }
}

/// The error for a name that no value has.
fn no_value(env: &Env, scopes: &[CheckedScope], name: &str) -> MagError {
    if visible_type_variables(scopes).contains(name)
        || env.lookup_candidates(name).iter().any(Value::is_type)
    {
        return MagError::Type(format!("{name} is a type, but a value is expected here"));
    }
    MagError::Unresolved(name.into())
}

/// Of the values of one name, an ascription takes the one that fits its type.
pub(super) fn check_ascribed_overload(
    env: &Env,
    locals: &[CheckedScope],
    name: &NamePath,
    target: &MagType,
) -> Result<(), MagError> {
    let candidates = local_candidates(locals, name);
    if candidates.len() > 1 {
        let matches = candidates
            .iter()
            .filter(|candidate| compatible(env, &candidate.ty, target, &mut HashMap::new()).is_ok())
            .count();
        return match matches {
            1 => Ok(()),
            0 => Err(MagError::Type(format!(
                "no overload {name} matches {target}"
            ))),
            _ => Err(MagError::Type(format!(
                "ambiguous overload {name} for {target}"
            ))),
        };
    }
    if env.lookup_candidates(name).len() > 1 {
        env.lookup_by_type(name, target)?;
    }
    Ok(())
}

/// What a dotted path that names no value refers to.
pub(super) enum DottedReference<'a> {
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
pub(super) fn dotted_reference<'a>(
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

/// One of the bindings that a name can mean.
#[derive(Clone)]
pub(super) struct CheckedCandidate {
    pub(super) id: BindingId,
    pub(super) ty: MagType,
    pub(super) generic_binders: Vec<String>,
    pub(super) parameter_names: Option<Vec<String>>,
    /// For a binding whose type leaves the variables in `generic_binders` open: a
    /// function without parameters that evaluates the initializer. A use of the
    /// binding calls it with its own types for them.
    pub(super) open_value: Option<OpenValue>,
}

#[derive(Clone)]
pub(super) enum OpenValue {
    Function(BindingId),
    /// A projection from a call to the tuple's open value function.
    Projection(Arc<CheckedExpr>),
}

impl CheckedCandidate {
    /// A binding that is no function declared with a name and type parameters.
    pub(super) fn value(id: BindingId, ty: MagType) -> Self {
        Self {
            id,
            ty,
            generic_binders: vec![],
            parameter_names: None,
            open_value: None,
        }
    }

    /// Whether this is no function declared with type parameters.
    pub(super) fn is_concrete(&self) -> bool {
        self.generic_binders.is_empty() || self.open_value.is_some()
    }

    /// A use with the type `ty`, where `types` says the type arguments.
    pub(super) fn reference(&self, ty: MagType, types: BTreeMap<String, MagType>) -> CheckedExpr {
        let function = match &self.open_value {
            None => return checked(ty, CheckedExprKind::BindingRef(self.id)),
            Some(OpenValue::Function(id)) => *id,
            Some(OpenValue::Projection(template)) => {
                let mut projection = template.as_ref().clone();
                super::resolve_checked_types(&mut projection, &types.into_iter().collect());
                return projection;
            }
        };
        let callee = checked(
            MagType::Function(vec![], Box::new(ty.clone())),
            CheckedExprKind::BindingRef(function),
        );
        checked(
            ty,
            CheckedExprKind::Call {
                callee: Box::new(callee),
                args: vec![],
                type_bindings: types,
            },
        )
    }

    pub(super) fn parameter_name(&self, index: usize) -> Option<&String> {
        self.parameter_names.as_ref()?.get(index)
    }

    /// `name<A, B>(first: A, second: B) -> A`.
    pub(super) fn written_signature(&self, name: &str) -> String {
        let MagType::Function(params, result) = &self.ty else {
            return format!("{name}: {}", self.ty);
        };
        let params = params
            .iter()
            .enumerate()
            .map(|(index, ty)| match self.parameter_name(index) {
                Some(parameter) => format!("{parameter}: {ty}"),
                None => ty.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let binders = if self.is_concrete() {
            String::new()
        } else {
            format!("<{}>", self.generic_binders.join(", "))
        };
        format!("{name}{binders}({params}) -> {result}")
    }
}

/// What a function, a block or a match arm adds to the scopes around it.
#[derive(Clone, Default)]
pub(super) struct ScopeNames {
    pub(super) bindings: HashMap<String, Vec<CheckedCandidate>>,
    pub(super) type_params: Vec<String>,
}

/// Everything nested holds the scopes around it, so they are shared rather than
/// copied.
pub(super) type CheckedScope = Arc<ScopeNames>;

pub(super) fn insert_checked_candidate(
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
        return Err(duplicate_overload(name, &candidate.ty));
    }
    env.set_binding_type(candidate.id, candidate.ty.clone());
    Arc::make_mut(current)
        .bindings
        .entry(name.to_owned())
        .or_default()
        .push(candidate);
    Ok(())
}

/// The values of a name outside of the block that is being checked. A type has the name
/// too, but it is no value and its binding has no type.
fn env_candidates(env: &Env, name: &str) -> Vec<CheckedCandidate> {
    env.lookup_candidate_ids(name)
        .into_iter()
        .filter_map(|id| {
            env.binding_type(id).map(|ty| {
                let (generic_binders, parameter_names) = match env.ready_binding(id) {
                    Ok(Value::Fn(function)) => (
                        function.checked.type_params.clone(),
                        Some(
                            function
                                .checked
                                .params
                                .iter()
                                .map(|parameter| parameter.name.clone())
                                .collect(),
                        ),
                    ),
                    _ => (vec![], None),
                };
                CheckedCandidate {
                    id,
                    ty,
                    generic_binders,
                    parameter_names,
                    open_value: None,
                }
            })
        })
        .collect()
}

fn visible_candidates(
    env: &Env,
    scopes: &[CheckedScope],
    current: &CheckedScope,
    name: &str,
) -> Vec<CheckedCandidate> {
    let mut candidates = scopes
        .iter()
        .flat_map(|scope| scope.bindings.get(name).into_iter().flatten().cloned())
        .chain(current.bindings.get(name).into_iter().flatten().cloned())
        .chain(env_candidates(env, name))
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.id));
    candidates
}

pub(super) fn all_candidates(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
) -> Vec<CheckedCandidate> {
    visible_candidates(env, scopes, &CheckedScope::default(), name)
}

pub(super) fn local_candidates<'a>(
    locals: &'a [CheckedScope],
    name: &str,
) -> Vec<&'a CheckedCandidate> {
    locals
        .iter()
        .filter_map(|scope| scope.bindings.get(name))
        .flatten()
        .collect()
}

pub(super) fn compile_symbol(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let candidates = all_candidates(env, scopes, name);
    let mut matches = candidates
        .iter()
        .filter_map(|candidate| {
            let instance = Instance::fresh();
            let (mut ty, mut bindable) = instantiate_candidate(candidate, instance);
            let mut substitution = HashMap::new();
            if let Some(expected) = expected {
                bindable.extend(inference_variables(expected));
                // The expected type says what the type parameters of this use are.
                let (actual, wanted) = if candidate.is_concrete() {
                    (&ty, expected)
                } else {
                    (expected, &ty)
                };
                compatible_with_bindable(env, actual, wanted, &mut substitution, &bindable).ok()?;
                if !candidate.generic_binders.is_empty() {
                    ty = ty.substitute(&substitution);
                }
            }
            let types = instance.substitution(candidate).into_iter();
            let types = types.map(|(name, ty)| (name, ty.substitute(&substitution)));
            Some((candidate, candidate.reference(ty, types.collect())))
        })
        .collect::<Vec<_>>();
    prefer_only(&mut matches, |(candidate, _)| candidate.is_concrete());
    if expected.is_none() {
        prefer_only(&mut matches, |(_, value)| !is_function(&value.ty));
    }
    match matches.as_slice() {
        [(_, value)] => Ok(value.clone()),
        [] if candidates.is_empty() => Err(no_value(env, scopes, name)),
        [] => Err(MagError::Type(format!(
            "no overload {name} matches {}",
            expected
                .map(ToString::to_string)
                .unwrap_or_else(|| "context".into())
        ))),
        _ => Err(ambiguous_overload(
            name,
            matches.iter().map(|(candidate, _)| &candidate.ty),
        )),
    }
}

pub(super) fn visible_type_variables(scopes: &[CheckedScope]) -> HashSet<String> {
    let parameters = scopes.iter().flat_map(|scope| &scope.type_params);
    parameters.cloned().collect()
}

/// The type variables that inference accepts in a type written here: also those
/// that only the type of a binding mentions. The checking pass goes by
/// [`visible_type_variables`] and reports the others.
pub(super) fn mentioned_type_variables(scopes: &[CheckedScope]) -> HashSet<String> {
    let mut variables = visible_type_variables(scopes);
    let bindings = scopes.iter().flat_map(|scope| scope.bindings.values());
    for candidate in bindings.flatten() {
        candidate.ty.collect_variables(&mut variables);
    }
    variables
}

/// The type of a candidate in one use, and the variables of that use.
pub(super) fn instantiate_candidate(
    candidate: &CheckedCandidate,
    instance: Instance,
) -> (MagType, HashSet<String>) {
    let substitution = instance.substitution(candidate);
    let variables = substitution.values().flat_map(inference_variables);
    (candidate.ty.substitute(&substitution), variables.collect())
}
