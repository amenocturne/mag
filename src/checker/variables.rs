//! Type variables: the parameters that a program declares, and the variables that
//! inference makes up, whose names start with `\0`.

use super::names::CheckedCandidate;
use crate::types::MagType;
use std::collections::{HashMap, HashSet};

/// Whether a type leaves something for its context to say: an undetermined
/// type argument, or the element type of an empty list.
pub(super) fn leaves_type_open(ty: &MagType) -> bool {
    ty.any(&|ty| *ty == MagType::EmptyList || is_inference_variable(ty))
}

const OPEN_VARIABLE_PREFIX: &str = "\0open.";

pub(super) fn fresh_open_variable() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{OPEN_VARIABLE_PREFIX}{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

pub(super) fn has_open_variables(ty: &MagType) -> bool {
    ty.any(&|ty| matches!(ty, MagType::Var(name) if name.starts_with(OPEN_VARIABLE_PREFIX)))
}

/// Applies a substitution until no bound variable remains; inference binds
/// variables to types that may themselves mention bound variables.
pub(super) fn substitute_fully(ty: &MagType, substitution: &HashMap<String, MagType>) -> MagType {
    let mut current = ty.clone();
    for _ in 0..64 {
        let next = current.substitute(substitution);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

pub(super) fn fresh_lambda_variable() -> MagType {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    MagType::Var(format!(
        "\0lambda{}.",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

pub(super) fn with_fresh_variables(ty: &MagType) -> MagType {
    let variables = inference_variables(ty)
        .into_iter()
        .map(|name| (name, fresh_lambda_variable()))
        .collect();
    ty.substitute(&variables)
}

pub(super) fn has_type_variables(ty: &MagType) -> bool {
    ty.any(&|ty| matches!(ty, MagType::Var(_)))
}

/// Whether a type is a variable that inference made up. A type parameter has the
/// name it is declared with, which never starts with `\0`.
pub(super) fn is_inference_variable(ty: &MagType) -> bool {
    matches!(ty, MagType::Var(name) if name.starts_with('\0'))
}

pub(super) fn has_inference_variables(ty: &MagType) -> bool {
    ty.any(&is_inference_variable)
}

/// One use of a generic binding. Its type parameters become inference variables
/// of that use alone, so a call inside an argument of the same function never
/// shares a variable with the call around it.
#[derive(Clone, Copy)]
pub(super) struct Instance(u64);

impl Instance {
    pub(super) fn fresh() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    pub(super) fn variable(&self, index: usize, binder: &str) -> String {
        // The closing dot keeps one name from being a prefix of another.
        format!("\0use{}.{index}.{binder}.", self.0)
    }

    /// The name a variable's parameter has in the declaration.
    pub(super) fn binder(variable: &str) -> Option<&str> {
        let mut parts = variable.strip_prefix("\0use")?.splitn(3, '.');
        parts.nth(2)?.strip_suffix('.')
    }

    /// The type parameters of `candidate` paired with this use's variables.
    pub(super) fn substitution(&self, candidate: &CheckedCandidate) -> HashMap<String, MagType> {
        candidate
            .generic_binders
            .iter()
            .enumerate()
            .map(|(index, binder)| (binder.clone(), MagType::Var(self.variable(index, binder))))
            .collect()
    }

    /// Writes this use's variables under the names their parameters have in
    /// the declaration.
    pub(super) fn name_variables(&self, candidate: &CheckedCandidate, message: &str) -> String {
        candidate
            .generic_binders
            .iter()
            .enumerate()
            .fold(message.to_owned(), |message, (index, binder)| {
                message.replace(&self.variable(index, binder), binder)
            })
    }
}

pub(super) fn inference_variables(ty: &MagType) -> HashSet<String> {
    let mut variables = type_variables(ty);
    variables.retain(|name| name.starts_with('\0'));
    variables
}

pub(super) fn type_variables(ty: &MagType) -> HashSet<String> {
    let mut variables = HashSet::new();
    ty.collect_variables(&mut variables);
    variables
}

/// How a type reads with its variables numbered. Two overloads of one name
/// must differ in it.
pub(super) fn canonical_type(ty: &MagType) -> String {
    let mut numbers = HashMap::new();
    ty.replace_variables(&mut |name| {
        let next = numbers.len();
        let number = numbers.entry(name.to_owned()).or_insert(next);
        Some(MagType::Var(format!("${number}")))
    })
    .to_string()
}
