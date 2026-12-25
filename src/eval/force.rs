//! The bindings under evaluation, for the error about a binding that needs itself.

use crate::checked::BindingId;
use crate::env::{ActiveBinding, Env};
use crate::error::MagError;
use std::cell::RefCell;

enum ForceEntry {
    /// The binding is being initialized.
    Initializes(ActiveBinding),
    /// The function that the binding holds is being called.
    Calls(BindingId),
}

thread_local! {
    /// The bindings under evaluation, for the names in the error about a cycle.
    static FORCE_STACK: RefCell<Vec<ForceEntry>> = const { RefCell::new(Vec::new()) };
}

pub(super) struct ForceStackGuard;

impl Drop for ForceStackGuard {
    fn drop(&mut self) {
        FORCE_STACK.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

fn enter(entry: ForceEntry) -> ForceStackGuard {
    FORCE_STACK.with(|stack| stack.borrow_mut().push(entry));
    ForceStackGuard
}

pub(super) fn enter_force(binding: ActiveBinding) -> ForceStackGuard {
    enter(ForceEntry::Initializes(binding))
}

pub(super) fn enter_call_binding(id: BindingId) -> ForceStackGuard {
    enter(ForceEntry::Calls(id))
}

pub(super) fn force_stack_active() -> bool {
    FORCE_STACK.with(|stack| !stack.borrow().is_empty())
}

/// The error when `binding` is needed while it is being initialized.
pub(super) fn cycle_error(env: &Env, binding: ActiveBinding) -> MagError {
    let name = |id: BindingId| {
        let name = env.binding_name(id);
        name.unwrap_or_else(|| format!("binding#{}", id.0))
    };
    let mut cycle = FORCE_STACK.with(|stack| {
        let stack = stack.borrow();
        let starts = |entry: &ForceEntry| {
            matches!(entry, ForceEntry::Initializes(other) if *other == binding)
        };
        let start = stack.iter().position(starts).unwrap_or(stack.len());
        let entries = stack[start..].iter().map(|entry| match entry {
            ForceEntry::Initializes(binding) => name(binding.id()),
            ForceEntry::Calls(id) => name(*id),
        });
        entries.collect::<Vec<_>>()
    });
    cycle.push(name(binding.id()));
    MagError::Eval(format!(
        "binding initialization cycle: {}",
        cycle.join(" -> ")
    ))
}
