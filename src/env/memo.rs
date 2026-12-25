//! Which calls of a function are the same call, so that its result can be used again.

use super::FastHasher;
use crate::checked::{FnValue, Value};
use crate::types::MagType;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

// Compound MAG values are immutable shared allocations. Holding the Value in
// the key both keeps its allocation alive and lets repeated uses compare by
// identity without walking large graphs. Scalars compare by value because
// their identity is their value. Cache eviction changes cost, never semantics.
#[derive(Debug, Clone)]
pub(super) struct MemoArg(pub(super) Value);

impl MemoArg {
    pub(super) fn new(value: &Value) -> Option<Self> {
        if matches!(
            value,
            Value::Artifact(_)
                | Value::Type(_)
                | Value::TypeDecl(_)
                | Value::TypeDescriptor(_)
                | Value::TypeSchema(_)
                | Value::SemanticTypeId(_)
                | Value::PackedValue(_)
                | Value::JsonValue(_)
                | Value::HostInputs(_)
        ) {
            None
        } else {
            Some(Self(value.clone()))
        }
    }
}

impl PartialEq for MemoArg {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Value::Unit, Value::Unit) => true,
            (Value::Str(left), Value::Str(right)) => left == right,
            (Value::BuiltinFn(left), Value::BuiltinFn(right)) => left == right,
            (Value::Int(left), Value::Int(right)) => left == right,
            (Value::Float(left), Value::Float(right)) => left.to_bits() == right.to_bits(),
            (Value::Bool(left), Value::Bool(right)) => left == right,
            (Value::List(left), Value::List(right))
            | (Value::Product(left), Value::Product(right))
            | (Value::Set(left), Value::Set(right)) => Arc::ptr_eq(left, right),
            (Value::Fields(left), Value::Fields(right)) => Arc::ptr_eq(left, right),
            (Value::Map(left), Value::Map(right)) => Arc::ptr_eq(left, right),
            (Value::Fn(left), Value::Fn(right)) => Arc::ptr_eq(left, right),
            (Value::TypeTag(left), Value::TypeTag(right)) => left == right,
            (
                Value::Adt {
                    owner: left_owner,
                    constructor: left_constructor,
                    payload: left,
                },
                Value::Adt {
                    owner: right_owner,
                    constructor: right_constructor,
                    payload: right,
                },
            ) => {
                left_owner == right_owner
                    && left_constructor == right_constructor
                    && Arc::ptr_eq(left, right)
            }
            (Value::Typed(left, left_type), Value::Typed(right, right_type)) => {
                left_type == right_type && Arc::ptr_eq(left, right)
            }
            _ => false,
        }
    }
}

impl Eq for MemoArg {}

impl Hash for MemoArg {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(&self.0).hash(state);
        match &self.0 {
            Value::Unit => {}
            Value::Str(value) => value.hash(state),
            Value::BuiltinFn(value) => value.hash(state),
            Value::Int(value) => value.hash(state),
            Value::Float(value) => value.to_bits().hash(state),
            Value::Bool(value) => value.hash(state),
            Value::List(value) | Value::Product(value) | Value::Set(value) => {
                Arc::as_ptr(value).hash(state)
            }
            Value::Fields(value) => Arc::as_ptr(value).hash(state),
            Value::Map(value) => Arc::as_ptr(value).hash(state),
            Value::Fn(value) => Arc::as_ptr(value).hash(state),
            Value::TypeTag(value) => value.hash(state),
            Value::Adt {
                owner,
                constructor,
                payload,
            } => {
                owner.hash(state);
                constructor.hash(state);
                Arc::as_ptr(payload).hash(state);
            }
            Value::Typed(value, ty) => {
                Arc::as_ptr(value).hash(state);
                ty.hash(state);
            }
            Value::Artifact(_)
            | Value::Type(_)
            | Value::TypeDecl(_)
            | Value::TypeDescriptor(_)
            | Value::TypeSchema(_)
            | Value::SemanticTypeId(_)
            | Value::PackedValue(_)
            | Value::JsonValue(_)
            | Value::HostInputs(_) => unreachable!("opaque values are not memoized arguments"),
        }
    }
}

/// A call of a function, by what decides its result.
#[derive(Debug, Clone)]
pub(crate) struct MemoCall {
    pub(super) function: Arc<FnValue>,
    resolved_signature: Option<MagType>,
    type_bindings: BTreeMap<String, MagType>,
    pub(super) args: Vec<MemoArg>,
    /// Of all of the above. An argument can be a long text.
    hash: u64,
}

impl MemoCall {
    /// `None` when an argument is of a kind that is not remembered.
    pub(crate) fn new(
        function: &Arc<FnValue>,
        resolved_signature: Option<&MagType>,
        type_bindings: &HashMap<String, MagType>,
        args: &[Value],
    ) -> Option<Self> {
        let args = args.iter().map(MemoArg::new).collect::<Option<_>>()?;
        let bindings = type_bindings.iter();
        let mut call = Self {
            function: function.clone(),
            resolved_signature: resolved_signature.cloned(),
            type_bindings: bindings
                .map(|(name, ty)| (name.clone(), ty.clone()))
                .collect(),
            args,
            hash: 0,
        };
        let mut hasher = FastHasher::default();
        Arc::as_ptr(&call.function).hash(&mut hasher);
        call.resolved_signature.hash(&mut hasher);
        call.type_bindings.hash(&mut hasher);
        call.args.hash(&mut hasher);
        call.hash = hasher.finish();
        Some(call)
    }
}

impl PartialEq for MemoCall {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
            && Arc::ptr_eq(&self.function, &other.function)
            && self.args == other.args
            && self.resolved_signature == other.resolved_signature
            && self.type_bindings == other.type_bindings
    }
}

impl Eq for MemoCall {}

impl Hash for MemoCall {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash.hash(state);
    }
}
