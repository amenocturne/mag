//! Why a call does not fit the functions that its name can mean.

use super::function::LAMBDA_CONTEXT_CODE;
use super::overload::{CallCandidate, Hole};
use crate::diagnostic::SyntaxDiagnostic;
use crate::error::MagError;
use crate::types::MagType;

pub(super) struct CallRejection<'a> {
    pub(super) origin: CallCandidate<'a>,
    pub(super) checked_arguments: usize,
    pub(super) reason: CallRejectionReason,
}

pub(super) enum CallRejectionReason {
    TypeArguments(String),
    ValueArity {
        expected: usize,
        actual: usize,
    },
    Argument(Box<CallArgumentFailure>),
    Result {
        expected: MagType,
        actual: MagType,
        error: String,
    },
    Holes(String),
    Equality(String),
}

impl CallRejection<'_> {
    /// How far the call got with this candidate.
    fn closeness(&self) -> (usize, usize, usize) {
        let stage = match self.reason {
            CallRejectionReason::TypeArguments(_) => 0,
            CallRejectionReason::ValueArity { .. } => 1,
            CallRejectionReason::Argument(_) => 2,
            CallRejectionReason::Result { .. } => 3,
            CallRejectionReason::Holes(_) => 4,
            CallRejectionReason::Equality(_) => 5,
        };
        (
            self.checked_arguments,
            stage,
            usize::MAX - self.origin.declaration_order,
        )
    }

    /// The reason, for a call of `name`.
    fn message(&self, name: &str) -> String {
        let message = match &self.reason {
            CallRejectionReason::TypeArguments(error)
            | CallRejectionReason::Holes(error)
            | CallRejectionReason::Equality(error) => error.clone(),
            CallRejectionReason::ValueArity { expected, actual } => {
                format!("expects {expected} value arguments, got {actual}")
            }
            CallRejectionReason::Argument(failure) => failure.message(name),
            CallRejectionReason::Result {
                expected,
                actual,
                error,
            } => format!("result expected {expected}, got {actual}: {error}"),
        };
        let CallCandidate {
            instance,
            candidate,
            ..
        } = self.origin;
        instance.name_variables(candidate, &message)
    }
}

pub(super) fn render_call_rejections(
    name: &str,
    value_arity: usize,
    explicit_type_arity: Option<usize>,
    mut rejections: Vec<Box<CallRejection<'_>>>,
) -> MagError {
    rejections.sort_by_key(|rejection| std::cmp::Reverse(rejection.closeness()));
    if let Some(CallRejectionReason::Argument(failure)) =
        rejections.first().map(|rejection| &rejection.reason)
    {
        if let Some(diagnostic) = &failure.located {
            return MagError::Syntax(diagnostic.clone());
        }
    }
    let type_arity = explicit_type_arity.map_or_else(
        || "type args inferred".into(),
        |arity| format!("{arity} explicit type args"),
    );
    let mut lines = vec![format!(
        "no overload {name} matches call; closest candidates:"
    )];
    for rejection in rejections {
        let candidate = rejection.origin.candidate;
        lines.push(format!(
            "- {} [candidate #{}; {value_arity} value args; {type_arity}]: {}",
            candidate.written_signature(name),
            candidate.id.0,
            rejection.message(name),
        ));
    }
    MagError::Type(lines.join("\n"))
}

pub(super) struct CallArgumentFailure {
    pub(super) index: usize,
    pub(super) name: Option<String>,
    pub(super) checked_arguments: usize,
    pub(super) expected: MagType,
    pub(super) actual: Option<MagType>,
    /// A `_` for which the other arguments say something else than this one.
    pub(super) conflicting_hole: Option<Hole>,
    /// The error, when it knows its place in the source.
    pub(super) located: Option<Box<SyntaxDiagnostic>>,
    pub(super) error: String,
}

impl CallArgumentFailure {
    /// Whether the context doesn't say the type of a lambda.
    pub(super) fn needs_context(&self) -> bool {
        self.located
            .as_ref()
            .is_some_and(|diagnostic| diagnostic.code == LAMBDA_CONTEXT_CODE)
    }

    /// The reason, for a call of `function`.
    fn message(&self, function: &str) -> String {
        if let Some(diagnostic) = &self.located {
            return diagnostic.message.clone();
        }
        let position = self.index + 1;
        let name = self.name.as_ref();
        let name = name.map_or_else(String::new, |name| format!(" '{name}'"));
        let actual = self.actual.as_ref();
        let actual = actual.map_or_else(String::new, |actual| format!(", got {actual}"));
        let conflict = self.conflicting_hole.as_ref();
        let conflict = conflict.map_or_else(String::new, |hole| {
            format!(
                "conflicting inference for explicit type argument hole in {function} at position {} ({}): ",
                hole.index + 1,
                hole.binder
            )
        });
        format!(
            "argument {position}{name} expected {}{actual}: {conflict}{}",
            self.expected, self.error
        )
    }
}
