//! The limits of one evaluation: steps, and the depth of calls and expressions.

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
