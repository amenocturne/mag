//! `if` and `match`.

use super::compatible::{common_shape, common_type, settle};
use super::constructors::{adt_constructors, member, same_declaration};
use super::names::{
    duplicate_overload, insert_checked_candidate, local_candidates, mentioned_type_variables,
    visible_type_variables, CheckedCandidate, CheckedScope, ScopeNames,
};
use super::resolve::resolve_type;
use super::variables::leaves_type_open;
use super::{checked, compile_expr, infer, InferError};
use crate::authored::{Expr, MatchArm, Type};
use crate::checked::{
    BindingId, CheckedExpr, CheckedExprKind, CheckedMatchArm, CheckedParam, ConstructorDecl,
    ConstructorDeclarationId,
};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(super) fn branches_differ(then_branch: &MagType, else_branch: &MagType) -> MagError {
    MagError::Type(format!(
        "if branches must return one compatible type, got {then_branch} and {else_branch}"
    ))
}

fn arms_differ(before: &MagType, arm: &MagType) -> MagError {
    MagError::Type(format!(
        "match arms must return one compatible type, got {before} and {arm}"
    ))
}

pub(super) fn infer_match(
    env: &Env,
    locals: &[CheckedScope],
    value: &Expr,
    arms: &[MatchArm],
) -> Result<MagType, InferError> {
    let owner = infer(env, locals, value)?;
    let vars = mentioned_type_variables(locals);
    let mut patterns = Patterns::new(env, &owner)?;
    let mut result = None;
    for arm in arms {
        let payload_type = patterns.constructor(env, &vars, arm)?.payload;
        let mut arm_locals = locals.to_vec();
        if let Some(binding) = &arm.binding {
            if local_candidates(locals, binding)
                .iter()
                .any(|candidate| candidate.ty == payload_type)
            {
                return Err(duplicate_overload(binding, &payload_type).into());
            }
            // Inference reads types only; the checking pass allocates the binding.
            let candidate = CheckedCandidate::value(BindingId(u64::MAX), payload_type);
            arm_locals.push(Arc::new(ScopeNames {
                bindings: HashMap::from([(binding.clone(), vec![candidate])]),
                type_params: vec![],
            }));
        }
        let ty = infer(env, &arm_locals, &arm.body)?;
        result = Some(match &result {
            Some(before) if *before != MagType::Never || ty == MagType::Never => {
                common_shape(env, &ty, before).map_err(|_| arms_differ(before, &ty))?
            }
            _ => ty,
        });
    }
    patterns.check_exhaustive()?;
    Ok(result.unwrap_or(MagType::Unit))
}

pub(super) fn compile_match(
    env: &Env,
    scopes: &[CheckedScope],
    value_expression: &Expr,
    arm_expressions: &[MatchArm],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    let value = compile_expr(env, scopes, value_expression, None)?;
    let vars = visible_type_variables(scopes);
    let mut patterns = Patterns::new(env, &value.ty)?;
    let mut arms = Vec::with_capacity(arm_expressions.len());
    let mut result = expected.cloned();
    for arm in arm_expressions {
        let constructor = patterns.constructor(env, &vars, arm)?;
        // A pattern without a binding still receives the (Unit) payload at
        // evaluation; its slot has no name the arm could refer to.
        let name = arm.binding.clone().unwrap_or_default();
        let ty = constructor.payload;
        let id = env.allocate_binding_id(&name, Some(ty.clone()));
        let mut arm_scope = CheckedScope::default();
        if arm.binding.is_some() {
            let candidate = CheckedCandidate::value(id, ty.clone());
            insert_checked_candidate(env, scopes, &mut arm_scope, &name, candidate)?;
        }
        let mut arm_scopes = scopes.to_vec();
        arm_scopes.push(arm_scope);
        let arm_expected = result.as_ref().filter(|ty| **ty != MagType::Never);
        let body = match compile_expr(env, &arm_scopes, &arm.body, arm_expected) {
            // The arms before may say less than this one: `[]`, then `[1]`.
            Err(error)
                if arm_expected != expected && arm_expected.is_some_and(leaves_type_open) =>
            {
                compile_expr(env, &arm_scopes, &arm.body, expected).map_err(|_| error)?
            }
            body => body?,
        };
        result = Some(match &result {
            Some(before) if *before != MagType::Never || body.ty == MagType::Never => {
                common_type(env, &body.ty, before).map_err(|_| arms_differ(before, &body.ty))?
            }
            _ => body.ty.clone(),
        });
        arms.push(CheckedMatchArm {
            constructor: constructor.id,
            binding: CheckedParam { id, name, ty },
            body: Box::new(body),
        });
    }
    patterns.check_exhaustive()?;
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

/// The patterns of a `match`, read one after another.
struct Patterns<'a> {
    /// The type of the value being matched.
    owner: &'a MagType,
    constructors: Vec<ConstructorDecl>,
    seen: HashSet<ConstructorDeclarationId>,
}

impl<'a> Patterns<'a> {
    fn new(env: &Env, owner: &'a MagType) -> Result<Self, MagError> {
        Ok(Self {
            owner,
            constructors: adt_constructors(env, owner)?,
            seen: HashSet::new(),
        })
    }

    /// The constructor that an arm matches.
    fn constructor(
        &mut self,
        env: &Env,
        vars: &HashSet<String>,
        arm: &MatchArm,
    ) -> Result<ConstructorDecl, MagError> {
        let (pattern, owner) = (&arm.pattern, self.owner);
        if let Some(pattern_owner) = pattern.owner() {
            let pattern_owner = resolve_type(env, &Type::Name(pattern_owner), vars)?;
            if !same_declaration(owner, &pattern_owner) {
                return Err(MagError::Type(format!(
                    "pattern owner {pattern_owner} does not match scrutinee owner {owner}"
                )));
            }
        }
        let constructor = member(&self.constructors, owner, pattern.last())?;
        check_pattern_spelling(constructor, arm.binding.as_deref())?;
        if !self.seen.insert(constructor.id.clone()) {
            return Err(MagError::Type(format!("duplicate match arm for {pattern}")));
        }
        Ok(constructor.clone())
    }

    fn check_exhaustive(&self) -> Result<(), MagError> {
        let missing = self
            .constructors
            .iter()
            .filter(|constructor| !self.seen.contains(&constructor.id))
            .map(|constructor| constructor.id.name.as_str())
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

pub(super) fn compile_if(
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
        common_type(env, &then_branch.ty, &else_branch.ty)
            .map_err(|_| branches_differ(&then_branch.ty, &else_branch.ty))?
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
