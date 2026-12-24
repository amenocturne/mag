//! The bindings under evaluation, for the error about a binding that needs itself.

use crate::checked::BindingId;
use crate::env::{ActiveBinding, Env};
use crate::error::MagError;
use std::cell::RefCell;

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

pub(super) struct ForceStackGuard;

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

pub(super) fn enter_force(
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

pub(super) fn enter_call_binding(env: &Env, id: BindingId) -> Result<ForceStackGuard, MagError> {
    let entry = ForceEntry {
        binding: env.active_binding(id)?,
        name: binding_name(env, id),
        initializing: false,
    };
    FORCE_STACK.with(|stack| stack.borrow_mut().push(entry));
    Ok(ForceStackGuard)
}

pub(super) fn force_stack_active() -> bool {
    FORCE_STACK.with(|stack| !stack.borrow().is_empty())
}
