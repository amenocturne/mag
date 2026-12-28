//! A memo hit can share data but must repeat the constructions of the call.
//! The plan is a DAG in child-first order. One slot per changed value preserves
//! aliases, including repeated uses of one result inside a larger result.

use super::FastMap;
use crate::checked::Value;
use crate::error::MagError;
use crate::eval::fuel;
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct MemoResult {
    pub value: Value,
    // Inspect the result only if this call is repeated.
    pending: Option<u64>,
    changes: Vec<Change>,
}

#[derive(Debug)]
struct Change {
    original: Value,
    // Index in the original's children, then index of the replacement slot.
    edits: Vec<(usize, usize)>,
}

impl MemoResult {
    pub fn new(value: &Value, before: u64, after: u64) -> Self {
        Self {
            value: value.clone(),
            pending: (before != after).then_some(before),
            changes: Vec::new(),
        }
    }

    pub fn replay(&mut self, origins: &mut u64) -> Result<Option<Value>, MagError> {
        if let Some(before) = self.pending {
            let mut plan = Plan {
                before,
                visited: FastMap::default(),
                changes: Vec::new(),
            };
            if plan.visit(&self.value, 0).is_err() {
                return Ok(None);
            }
            self.pending = None;
            self.changes = plan.changes;
        }
        let mut slots = Vec::with_capacity(self.changes.len());
        for change in &self.changes {
            let mut value = change.original.clone();
            if let Value::Fields(_, origin) | Value::PackedValue(_, origin) = &mut value {
                fuel::step()?;
                *origins += 1;
                *origin = *origins;
            }
            if !change.edits.is_empty() {
                change.patch(&mut value, &slots);
            }
            slots.push(value);
        }
        Ok(Some(slots.pop().unwrap_or_else(|| self.value.clone())))
    }
}

impl Change {
    // Only copy an enclosing allocation when it has a changed child.
    fn patch(&self, value: &mut Value, slots: &[Value]) {
        match value {
            Value::Fields(fields, _) => {
                let mut edits = self.edits.iter().peekable();
                for (i, field) in Arc::make_mut(fields).values_mut().enumerate() {
                    if let Some((_, slot)) = edits.next_if(|(at, _)| *at == i) {
                        *field = slots[*slot].clone();
                    }
                }
            }
            Value::List(items) | Value::Set(items) | Value::Product(items) => {
                let items = Arc::make_mut(items);
                for &(i, slot) in &self.edits {
                    items[i] = slots[slot].clone();
                }
            }
            Value::Map(entries) => {
                let entries = Arc::make_mut(entries);
                for &(i, slot) in &self.edits {
                    let (key, item) = &mut entries[i / 2];
                    let target = if i % 2 == 0 { key } else { item };
                    *target = slots[slot].clone();
                }
            }
            Value::Typed(child, _)
            | Value::PackedValue(child, _)
            | Value::Adt { payload: child, .. } => {
                *child = Arc::new(slots[self.edits[0].1].clone());
            }
            _ => unreachable!("only containers have child edits"),
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum Key {
    Origin(u64),
    List(usize),
    Product(usize),
    Set(usize),
    Map(usize),
    Typed(usize, usize),
    Adt(usize, usize, usize),
}

struct Plan {
    before: u64,
    visited: FastMap<Key, Option<usize>>,
    changes: Vec<Change>,
}

impl Plan {
    fn visit(&mut self, value: &Value, depth: usize) -> Result<Option<usize>, ()> {
        // Decline caching very deep data rather than recurse without a bound.
        if depth >= 128 {
            return Err(());
        }
        let key = match value {
            Value::Fields(_, id) | Value::PackedValue(_, id) => {
                if *id <= self.before {
                    return Ok(None);
                }
                Key::Origin(*id)
            }
            // A new closure can capture a local record in an evaluator frame.
            Value::Fn(f) if f.origin > self.before => return Err(()),
            Value::List(v) => Key::List(Arc::as_ptr(v) as usize),
            Value::Product(v) => Key::Product(Arc::as_ptr(v) as usize),
            Value::Set(v) => Key::Set(Arc::as_ptr(v) as usize),
            Value::Map(v) => Key::Map(Arc::as_ptr(v) as usize),
            Value::Typed(v, t) => Key::Typed(Arc::as_ptr(v) as usize, Arc::as_ptr(t) as usize),
            Value::Adt {
                owner,
                constructor,
                payload,
            } => Key::Adt(
                Arc::as_ptr(payload) as usize,
                Arc::as_ptr(owner) as usize,
                Arc::as_ptr(constructor) as usize,
            ),
            _ => return Ok(None),
        };
        if let Some(slot) = self.visited.get(&key) {
            return Ok(*slot);
        }
        let mut edits = Vec::new();
        let mut child = |index, item: &Value| {
            if let Some(slot) = self.visit(item, depth + 1)? {
                edits.push((index, slot));
            }
            Ok(())
        };
        match value {
            Value::Fields(fields, _) => {
                for (i, field) in fields.values().enumerate() {
                    child(i, field)?;
                }
            }
            Value::List(items) | Value::Set(items) | Value::Product(items) => {
                for (i, item) in items.iter().enumerate() {
                    child(i, item)?;
                }
            }
            Value::Map(entries) => {
                for (i, (k, v)) in entries.iter().enumerate() {
                    child(2 * i, k)?;
                    child(2 * i + 1, v)?;
                }
            }
            Value::Typed(v, _) | Value::PackedValue(v, _) | Value::Adt { payload: v, .. } => {
                child(0, v)?
            }
            _ => unreachable!(),
        }
        let slot = (matches!(key, Key::Origin(_)) || !edits.is_empty()).then(|| {
            self.changes.push(Change {
                original: value.clone(),
                edits,
            });
            self.changes.len() - 1
        });
        self.visited.insert(key, slot);
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_visits_a_shared_subtree_only_once() {
        let _fuel = fuel::install(1);
        let mut origins = 1;
        let mut value = Value::Fields(Arc::default(), origins);
        for _ in 0..40 {
            value = Value::List(Arc::new(vec![value.clone(), value]));
        }
        let mut entry = MemoResult::new(&value, 0, origins);
        assert!(entry.changes.is_empty());
        let mut copy = entry.replay(&mut origins).unwrap().unwrap();
        assert_eq!(entry.changes.len(), 41);
        assert_eq!(origins, 2);
        for _ in 0..39 {
            let Value::List(pair) = copy else {
                panic!("missing pair")
            };
            let (Value::List(left), Value::List(right)) = (&pair[0], &pair[1]) else {
                panic!("missing nested pair")
            };
            assert!(Arc::ptr_eq(left, right));
            copy = pair[0].clone();
        }
    }
}
