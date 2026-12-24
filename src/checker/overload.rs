//! Calls of a name that can mean several functions, each with type parameters.

use super::call::{ambiguous_call, not_generic};
use super::compatible::{compatible_with_bindable, concrete_first, constrain_result};
use super::equality::{
    binding_requirements, check_equality_specialization, validate_equality_requirements,
};
use super::function::{lambda_error, resulting_lambda, suggested_lambda_type};
use super::messages::written_type;
use super::names::{prefer_only, CheckedCandidate, CheckedScope};
use super::rejection::{
    render_call_rejections, CallArgumentFailure, CallRejection, CallRejectionReason,
};
use super::resolve::resolve_type_in;
use super::variables::{
    has_inference_variables, has_type_variables, inference_variables, is_inference_variable,
    leaves_type_open, substitute_fully, type_variables, Instance,
};
use super::{checked, compile_expr, infer, resolve_checked_types};
use crate::authored::{Expr, TypeArgument};
use crate::checked::{CheckedExpr, CheckedExprKind};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// One use of a candidate, in a call.
#[derive(Clone, Copy)]
pub(super) struct CallCandidate<'a> {
    pub(super) candidate: &'a CheckedCandidate,
    pub(super) instance: Instance,
    pub(super) declaration_order: usize,
}

impl<'a> CallCandidate<'a> {
    fn reject(
        self,
        checked_arguments: usize,
        reason: CallRejectionReason,
    ) -> Box<CallRejection<'a>> {
        Box::new(CallRejection {
            origin: self,
            checked_arguments,
            reason,
        })
    }

    /// The type each type parameter has in this use, and the arguments written `_`.
    /// A parameter that no written argument says is a variable of this use.
    fn type_bindings(
        &self,
        env: &Env,
        scopes: &[CheckedScope],
        explicit_type_args: Option<&[TypeArgument]>,
    ) -> Result<(HashMap<String, MagType>, Vec<Hole>), MagError> {
        let mut bindings = self.instance.substitution(self.candidate);
        let mut holes = Vec::new();
        let written = explicit_type_args.unwrap_or_default();
        for (index, (binder, argument)) in self
            .candidate
            .generic_binders
            .iter()
            .zip(written)
            .enumerate()
        {
            match argument {
                TypeArgument::Explicit(ty) => {
                    bindings.insert(binder.clone(), resolve_type_in(env, scopes, ty)?);
                }
                TypeArgument::Infer => holes.push(Hole {
                    index,
                    binder: binder.clone(),
                    variable: self.instance.variable(index, binder),
                }),
            }
        }
        Ok((bindings, holes))
    }

    /// The types that must support equality in this use.
    fn equality_requirements(&self, env: &Env) -> Vec<MagType> {
        let substitution = self.instance.substitution(self.candidate);
        binding_requirements(env, self.candidate.id)
            .iter()
            .map(|requirement| requirement.substitute(&substitution))
            .collect()
    }
}

/// A type argument written `_`.
#[derive(Clone)]
pub(super) struct Hole {
    pub(super) index: usize,
    pub(super) binder: String,
    variable: String,
}

/// Checks a call of a name that `candidates` can mean. Every candidate gets its own
/// attempt; exactly one of them has to fit.
pub(super) fn compile_overloaded_call(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    candidates: &[CheckedCandidate],
    explicit_type_args: Option<&[TypeArgument]>,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let explicit_type_arity = explicit_type_args.map(<[TypeArgument]>::len);
    let candidates = match explicit_type_arity {
        Some(arity) => with_type_arity(name, candidates, arity)?,
        None => candidates.iter().collect(),
    };
    let mut attempts = Vec::new();
    let mut rejections = Vec::new();
    for (declaration_order, candidate) in candidates.into_iter().enumerate() {
        let origin = CallCandidate {
            candidate,
            instance: Instance::fresh(),
            declaration_order,
        };
        match CallSite::new(
            env,
            scopes,
            origin,
            explicit_type_args,
            expressions,
            expected,
        ) {
            Ok(site) => attempts.push(CallAttempt {
                started: StartedCall::new(&site),
                site,
            }),
            Err(reason) => rejections.push(origin.reject(0, reason)),
        }
    }
    choose_before_lambdas(name, expressions, &mut attempts)?;

    let mut matches = Vec::new();
    for attempt in attempts {
        let candidate = attempt.site.origin.candidate;
        match attempt.finish(name) {
            Ok(call) => matches.push((candidate, call)),
            Err(rejection) => rejections.push(rejection),
        }
    }
    prefer_only(&mut matches, |(candidate, _)| candidate.is_concrete());
    match matches.len() {
        1 => Ok(matches.remove(0).1),
        0 => Err(render_call_rejections(
            name,
            expressions.len(),
            explicit_type_arity,
            rejections,
        )),
        _ => Err(ambiguous_call(name)),
    }
}

/// The candidates that a call with `arity` written type arguments can mean.
fn with_type_arity<'a>(
    name: &str,
    candidates: &'a [CheckedCandidate],
    arity: usize,
) -> Result<Vec<&'a CheckedCandidate>, MagError> {
    if candidates.iter().all(CheckedCandidate::is_concrete) {
        return Err(not_generic(name));
    }
    let fitting = candidates
        .iter()
        .filter(|candidate| !candidate.is_concrete() && candidate.generic_binders.len() == arity)
        .collect::<Vec<_>>();
    if fitting.is_empty() {
        let arities = candidates
            .iter()
            .map(|candidate| candidate.generic_binders.len())
            .collect::<BTreeSet<_>>();
        let arities = arities.iter().map(usize::to_string).collect::<Vec<_>>();
        return Err(MagError::Type(format!(
            "generic call {name} has no overload with exactly {arity} type arguments; declared arities: {}",
            arities.join(", ")
        )));
    }
    Ok(fitting)
}

/// One call of one candidate: its arguments, and the signature of this use.
struct CallSite<'a> {
    context: (&'a Env, &'a [CheckedScope]),
    origin: CallCandidate<'a>,
    expressions: &'a [Expr],
    params: Vec<MagType>,
    result: MagType,
    expected: Option<&'a MagType>,
    type_bindings: HashMap<String, MagType>,
    /// The variables of this use.
    bindable: HashSet<String>,
    holes: Vec<Hole>,
}

/// The checked arguments of a call, and what its variables stand for.
type SolvedArgs = (Vec<CheckedExpr>, HashMap<String, MagType>);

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
            .any(|ty| leaves_type_open(ty) && !has_inference_variables(ty))
    }
}

impl<'a> CallSite<'a> {
    fn new(
        env: &'a Env,
        scopes: &'a [CheckedScope],
        origin: CallCandidate<'a>,
        explicit_type_args: Option<&[TypeArgument]>,
        expressions: &'a [Expr],
        expected: Option<&'a MagType>,
    ) -> Result<Self, CallRejectionReason> {
        let (type_bindings, holes) = origin
            .type_bindings(env, scopes, explicit_type_args)
            .map_err(|error| CallRejectionReason::TypeArguments(error.to_string()))?;
        let (params, result) = match origin.candidate.ty.substitute(&type_bindings) {
            MagType::Function(params, result) => (params, *result),
            ty => {
                return Err(CallRejectionReason::TypeArguments(format!(
                    "candidate is not callable: {ty}"
                )))
            }
        };
        if params.len() != expressions.len() {
            return Err(CallRejectionReason::ValueArity {
                expected: params.len(),
                actual: expressions.len(),
            });
        }
        Ok(Self {
            context: (env, scopes),
            origin,
            expressions,
            params,
            result,
            expected,
            bindable: type_bindings
                .values()
                .flat_map(inference_variables)
                .collect(),
            type_bindings,
            holes,
        })
    }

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
        let argument = match compile_expr(env, scopes, expression, Some(&parameter)) {
            Ok(argument) => argument,
            Err(error) => {
                let actual = infer(env, scopes, expression).ok();
                return Err(Box::new(CallArgumentFailure {
                    index,
                    name,
                    checked_arguments: call.checked_arguments,
                    expected: parameter,
                    conflicting_hole: actual.as_ref().and_then(|actual| {
                        self.conflicting_hole(index, actual, &call.substitution)
                    }),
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
                conflicting_hole: self.conflicting_hole(index, &argument.ty, &call.substitution),
                actual: Some(argument.ty),
                located: None,
                error,
            }));
        }
        call.args[index] = Some(argument);
        call.checked_arguments += 1;
        Ok(())
    }

    /// The type argument written `_` without which this argument would fit.
    fn conflicting_hole(
        &self,
        index: usize,
        actual: &MagType,
        substitution: &HashMap<String, MagType>,
    ) -> Option<Hole> {
        let (env, _) = self.context;
        let parameter = &self.params[index];
        let variables = type_variables(parameter);
        let relevant = self
            .holes
            .iter()
            .filter(|hole| {
                variables.contains(&hole.variable) && substitution.contains_key(&hole.variable)
            })
            .collect::<Vec<_>>();
        let first = relevant.first()?;
        let mut without_holes = substitution.clone();
        for hole in &relevant {
            without_holes.remove(&hole.variable);
        }
        compatible_with_bindable(env, actual, parameter, &mut without_holes, &self.bindable)
            .ok()?;
        Some((*first).clone())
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
        self.origin.candidate.parameter_name(index).cloned()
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
                Err(failure) if has_inference_variables(&failure.expected) => {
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
        let values = concrete_first(&self.params)
            .into_iter()
            .filter(|index| resulting_lambda(&self.expressions[*index]).is_none());
        self.check_all(values, &mut call)?;
        Ok(call)
    }

    /// Checks the lambdas, whose parameter types come from the other arguments
    /// and then from the expected result type, and completes the call.
    fn finish(&self, mut call: CallArgs) -> Result<SolvedArgs, Box<CallArgumentFailure>> {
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
            let expected = parameter.substitute(&substitution);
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
    site: CallSite<'a>,
    started: StartedCall,
}

/// The arguments of a call except its lambdas.
enum StartedCall {
    Fits(CallArgs),
    /// They fit only with what the expected result type says about the type
    /// arguments, and fail like this without it.
    FitsResult(CallArgs, Box<CallArgumentFailure>),
    Fails(Box<CallArgumentFailure>),
}

impl StartedCall {
    fn new(site: &CallSite<'_>) -> Self {
        // When the arguments alone leave a type argument undetermined, the
        // expected result type is one more constraint of the same call.
        let with_result = || site.seed().and_then(|seed| site.start(seed).ok());
        match site.start(HashMap::new()) {
            // An empty list has not said which list a lambda returns.
            Ok(args) if site.takes_lambda() && args.has_empty_list() => {
                Self::Fits(with_result().unwrap_or(args))
            }
            Ok(args) => Self::Fits(args),
            Err(failure) => match with_result() {
                Some(args) => Self::FitsResult(args, failure),
                None => Self::Fails(failure),
            },
        }
    }
}

impl<'a> CallAttempt<'a> {
    /// Checks the lambdas and gives the call its type.
    fn finish(self, name: &str) -> Result<CheckedExpr, Box<CallRejection<'a>>> {
        let Self { site, started } = self;
        let (env, _) = site.context;
        let origin = site.origin;
        let compiled = match started {
            StartedCall::Fits(args) => site.finish(args).or_else(|failure| {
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
            StartedCall::FitsResult(args, failure) => site.finish(args).map_err(|_| failure),
            StartedCall::Fails(failure) => Err(failure),
        };
        let (mut args, mut substitution) = compiled.map_err(|failure| {
            origin.reject(
                failure.checked_arguments,
                CallRejectionReason::Argument(failure),
            )
        })?;
        let reject = |reason| origin.reject(site.expressions.len(), reason);
        let output = site.result.substitute(&substitution);
        if let Some(expected) = site.expected {
            constrain_result(env, &output, expected, &mut substitution, &site.bindable).map_err(
                |error| {
                    reject(CallRejectionReason::Result {
                        expected: expected.clone(),
                        actual: output,
                        error: error.to_string(),
                    })
                },
            )?;
        }
        validate_inferred_holes(name, &site.holes, &substitution)
            .map_err(|error| reject(CallRejectionReason::Holes(error.to_string())))?;
        validate_equality_requirements(env, &origin.equality_requirements(env), &substitution)
            .map_err(|error| reject(CallRejectionReason::Equality(error.to_string())))?;
        let resolved = |ty: &MagType| substitute_fully(ty, &substitution);
        let result = resolved(&site.result);
        let callee_type = MagType::Function(
            site.params.iter().map(resolved).collect(),
            Box::new(result.clone()),
        );
        let type_bindings = site
            .type_bindings
            .iter()
            .map(|(name, ty)| (name.clone(), resolved(ty)))
            .collect::<BTreeMap<_, _>>();
        let callee = origin
            .candidate
            .reference(callee_type, type_bindings.clone());
        // An argument checked before the call was solved may still mention
        // the call's inference variables; it is evaluated at its final type.
        for argument in &mut args {
            resolve_checked_types(argument, &substitution);
        }
        Ok(checked(
            result,
            CheckedExprKind::Call {
                callee: Box::new(callee),
                args,
                type_bindings,
            },
        ))
    }

    /// Whether everything known before the lambdas are checked fits.
    fn may_match(&self, types: &mut BTreeMap<usize, Result<MagType, MagError>>) -> bool {
        let (StartedCall::Fits(call) | StartedCall::FitsResult(call, _)) = &self.started else {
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
                    open => is_inference_variable(&open),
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
    let is_generic = |attempt: &CallAttempt<'_>| !attempt.site.origin.candidate.is_concrete();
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
        .map(|attempt| written_type(&attempt.site.origin.candidate.ty))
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

fn validate_inferred_holes(
    name: &str,
    holes: &[Hole],
    substitution: &HashMap<String, MagType>,
) -> Result<(), MagError> {
    let unresolved = holes
        .iter()
        .filter(|hole| {
            let resolved = MagType::Var(hole.variable.clone()).substitute(substitution);
            has_inference_variables(&resolved)
        })
        .map(|hole| format!("position {} ({})", hole.index + 1, hole.binder))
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
