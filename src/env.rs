use crate::checked::{BindingId, CheckedExpr, FnValue, FrameId, TypeDecl, Value};
use crate::error::MagError;
use crate::profile::{CompileProfiler, Phase, ProfileTimer};
use crate::types::MagType;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const FRAME_COLLECTION_THRESHOLD: usize = 1_024;

// Compound MAG values are immutable shared allocations. Holding the Value in
// the key both keeps its allocation alive and lets repeated uses compare by
// identity without walking large graphs. Scalars compare by value because
// their identity is their value. Cache eviction changes cost, never semantics.
#[derive(Debug, Clone)]
struct MemoArg(Value);

impl MemoArg {
    fn new(value: &Value) -> Option<Self> {
        if matches!(
            value,
            Value::Artifact(_)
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
            (Value::Str(left), Value::Str(right))
            | (Value::BuiltinFn(left), Value::BuiltinFn(right)) => left == right,
            (Value::Int(left), Value::Int(right)) => left == right,
            (Value::Float(left), Value::Float(right)) => left.to_bits() == right.to_bits(),
            (Value::Bool(left), Value::Bool(right)) => left == right,
            (Value::List(left), Value::List(right))
            | (Value::Product(left), Value::Product(right))
            | (Value::Set(left), Value::Set(right)) => Arc::ptr_eq(left, right),
            (Value::Fields(left), Value::Fields(right)) => Arc::ptr_eq(left, right),
            (Value::Map(left), Value::Map(right)) => Arc::ptr_eq(left, right),
            (Value::Fn(left), Value::Fn(right)) => Arc::ptr_eq(left, right),
            (Value::Type(left), Value::Type(right)) => left == right,
            (Value::TypeTag(left), Value::TypeTag(right)) => left == right,
            (Value::TypeDecl(left), Value::TypeDecl(right)) => left == right,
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
            Value::Str(value) | Value::BuiltinFn(value) => value.hash(state),
            Value::Int(value) => value.hash(state),
            Value::Float(value) => value.to_bits().hash(state),
            Value::Bool(value) => value.hash(state),
            Value::List(value) | Value::Product(value) | Value::Set(value) => {
                Arc::as_ptr(value).hash(state)
            }
            Value::Fields(value) => Arc::as_ptr(value).hash(state),
            Value::Map(value) => Arc::as_ptr(value).hash(state),
            Value::Fn(value) => Arc::as_ptr(value).hash(state),
            Value::Type(value) => value.hash(state),
            Value::TypeTag(value) => value.hash(state),
            Value::TypeDecl(value) => value.hash(state),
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
            | Value::TypeDescriptor(_)
            | Value::TypeSchema(_)
            | Value::SemanticTypeId(_)
            | Value::PackedValue(_)
            | Value::JsonValue(_)
            | Value::HostInputs(_) => unreachable!("opaque values are not memoized arguments"),
        }
    }
}

/// Whether an import brings the value that is already there. This is not equality
/// of the language: a name can have values of several types with equal contents.
fn same_imported_value(left: &Value, right: &Value) -> bool {
    if MemoArg::new(left)
        .zip(MemoArg::new(right))
        .is_some_and(|(a, b)| a == b)
    {
        return true;
    }
    match (left, right) {
        (Value::TypeDescriptor(a), Value::TypeDescriptor(b)) => a == b,
        (Value::TypeSchema(a), Value::TypeSchema(b)) => a == b,
        (Value::SemanticTypeId(a), Value::SemanticTypeId(b)) => a == b,
        (Value::PackedValue(a), Value::PackedValue(b)) => Arc::ptr_eq(a, b),
        (Value::HostInputs(a), Value::HostInputs(b)) => Arc::ptr_eq(a, b) || a == b,
        (Value::Artifact(a), Value::Artifact(b)) => a == b,
        (Value::JsonValue(a), Value::JsonValue(b)) => crate::eval::json_equal(a, b),
        _ => false,
    }
}

/// The shared part of a value that may contain functions, without the types and
/// constructors around it. Scalars and opaque data contain none.
fn capturing_part(value: &Value) -> Option<&Value> {
    match value {
        Value::Typed(inner, _) | Value::PackedValue(inner) | Value::Adt { payload: inner, .. } => {
            capturing_part(inner)
        }
        Value::Fn(_)
        | Value::List(_)
        | Value::Product(_)
        | Value::Fields(_)
        | Value::Map(_)
        | Value::Set(_) => Some(value),
        _ => None,
    }
}

/// A call of a function, by what decides its result.
#[derive(Debug, Clone)]
pub(crate) struct MemoCall {
    function: Arc<FnValue>,
    resolved_signature: Option<MagType>,
    type_bindings: BTreeMap<String, MagType>,
    args: Vec<MemoArg>,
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
        Some(Self {
            function: function.clone(),
            resolved_signature: resolved_signature.cloned(),
            type_bindings: bindings
                .map(|(name, ty)| (name.clone(), ty.clone()))
                .collect(),
            args,
        })
    }
}

impl PartialEq for MemoCall {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.function, &other.function)
            && self.args == other.args
            && self.resolved_signature == other.resolved_signature
            && self.type_bindings == other.type_bindings
    }
}

impl Eq for MemoCall {}

impl Hash for MemoCall {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.function).hash(state);
        self.resolved_signature.hash(state);
        self.type_bindings.hash(state);
        self.args.hash(state);
    }
}

#[derive(Debug, Clone)]
pub enum BindingSlot {
    Uninitialized(Arc<CheckedExpr>),
    Initializing,
    Ready(Value),
}

/// The bindings of one activation of a block, a function or a match arm.
#[derive(Debug, Default)]
struct ScopeFrame {
    names: HashMap<String, Vec<BindingId>>,
    slots: HashMap<BindingId, BindingSlot>,
}

impl ScopeFrame {
    /// The values of a name, or `None` when this frame does not declare it.
    fn ready_values(&self, name: &str) -> Option<Vec<&Value>> {
        let ids = self.names.get(name)?.iter();
        let values = ids.filter_map(|id| match self.slots.get(id) {
            Some(BindingSlot::Ready(value)) => Some(value),
            _ => None,
        });
        Some(values.collect())
    }
}

#[derive(Debug)]
pub(crate) struct ModuleSource {
    pub(crate) path: PathBuf,
    pub(crate) text: String,
    pub(crate) parsed: crate::authored::Module,
}

/// What all environments of one compilation share.
#[derive(Debug, Default)]
struct CompilationState {
    limits: crate::CompilerLimits,
    next_binding_id: u64,
    next_frame_id: u64,
    frame_allocations_since_collection: usize,
    frame_collection_interval: usize,
    bindings: HashMap<BindingId, BindingMetadata>,
    equality_requirements: HashMap<BindingId, Vec<MagType>>,
    frames: HashMap<FrameId, ScopeFrame>,
    frame_roots: HashMap<FrameId, usize>,
    module_sources: HashMap<String, Arc<ModuleSource>>,
    loaded: HashMap<String, BTreeMap<String, Vec<Value>>>,
    semantic_types: HashMap<String, TypeDecl>,
    loading: Vec<String>,
    file_reads: HashMap<PathBuf, Result<String, String>>,
    memoized_calls: HashMap<MemoCall, Value>,
    /// Results the evaluator still holds, see [`Env::hold_result`].
    held: Vec<Value>,
}

impl CompilationState {
    fn allocate_frame(&mut self) -> FrameId {
        let id = FrameId(self.next_frame_id);
        self.next_frame_id += 1;
        self.frame_allocations_since_collection += 1;
        self.frames.insert(id, ScopeFrame::default());
        self.frame_roots.insert(id, 1);
        id
    }

    fn release_frame_root(&mut self, frame: FrameId) {
        if let Some(count) = self.frame_roots.get_mut(&frame) {
            *count -= 1;
            if *count == 0 {
                self.frame_roots.remove(&frame);
            }
        }
    }

    fn slot(&mut self, binding: ActiveBinding) -> Result<&mut BindingSlot, MagError> {
        self.frames
            .get_mut(&binding.frame)
            .ok_or_else(|| MagError::Eval("binding frame was reclaimed".into()))?
            .slots
            .get_mut(&binding.id)
            .ok_or_else(|| MagError::Unresolved(format!("binding#{}", binding.id.0)))
    }
}

fn lock(state: &Mutex<CompilationState>) -> MutexGuard<'_, CompilationState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone)]
pub struct BindingMetadata {
    pub name: String,
    pub ty: Option<MagType>,
}

/// A binding in the activation that holds its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveBinding {
    id: BindingId,
    frame: FrameId,
}

#[derive(Debug)]
pub enum BindingForce {
    Ready(Value),
    Initialize(Arc<CheckedExpr>),
}

/// Where a module's types are named `module.Type`, the program's own types are
/// named `<program>.Type`. No file can be imported as `<program>`: a module
/// name has only letters, digits, `_`, `-` and dots.
pub(crate) const PROGRAM: &str = "<program>";

/// The full name of a type. A local name with a dot of its own, such as the
/// inline payload `Decision.Rejected`, follows a colon: after a dot it would
/// read as the type `Rejected` of a module `module.Decision`.
fn type_name(module: &str, local: &str) -> String {
    let separator = if local.contains('.') { ':' } else { '.' };
    format!("{module}{separator}{local}")
}

/// The full name of the record a constructor declares inline.
pub(crate) fn inline_payload_name(owner: &str, constructor: &str) -> Option<String> {
    let (module, local) = match owner.split_once(':') {
        Some((module, local)) if local.contains('.') => (module, local),
        _ => owner.rsplit_once('.')?,
    };
    Some(type_name(module, &format!("{local}.{constructor}")))
}

#[derive(Debug)]
pub struct Env {
    observer: Option<crate::observation::Observer>,
    scopes: Vec<FrameId>,
    source_dir: PathBuf,
    module_roots: Vec<PathBuf>,
    module: String,
    state: Arc<Mutex<CompilationState>>,
    profiler: Option<CompileProfiler>,
    /// Import-collision diagnostics for names this module both imports and
    /// declares. Whether such a pair collides depends on the declaration's
    /// type, which only the checker knows.
    pending_import_collisions: Arc<BTreeMap<String, String>>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        for frame in &self.scopes {
            state.release_frame_root(*frame);
        }
    }
}

const BUILTIN_GENERIC_TYPES: &[(&str, &[&str])] =
    &[("List", &["T"]), ("Map", &["K", "V"]), ("Set", &["T"])];

const BUILTIN_TYPES: &[(&str, MagType)] = &[
    ("Artifact", MagType::Artifact),
    ("JsonValue", MagType::JsonValue),
    ("TypeDescriptor", MagType::TypeDescriptor),
    ("TypeSchema", MagType::TypeSchema),
    ("SemanticTypeId", MagType::SemanticTypeId),
    ("PackedValue", MagType::PackedValue),
    ("Unit", MagType::Unit),
    ("Bool", MagType::Bool),
    ("Int", MagType::Int),
    ("Float", MagType::Float),
    ("String", MagType::String),
];

impl Default for Env {
    fn default() -> Self {
        Self::new()
    }
}

impl Env {
    pub fn new() -> Self {
        Self::new_in(
            Path::new("."),
            vec![PathBuf::from(".")],
            PROGRAM,
            Arc::new(Mutex::new(CompilationState::default())),
            None,
        )
    }

    /// The names that every module starts with.
    pub(crate) fn builtin_names() -> impl Iterator<Item = &'static str> {
        let functions = crate::checker::BUILTIN_NAMES.iter().copied();
        let generic_types = BUILTIN_GENERIC_TYPES.iter().map(|(name, _)| *name);
        let types = BUILTIN_TYPES.iter().map(|(name, _)| *name);
        functions.chain(generic_types).chain(types)
    }

    fn new_in(
        source_dir: &Path,
        module_roots: Vec<PathBuf>,
        module: &str,
        state: Arc<Mutex<CompilationState>>,
        profiler: Option<CompileProfiler>,
    ) -> Self {
        let root = lock(&state).allocate_frame();
        let mut env = Self {
            observer: None,
            scopes: vec![root],
            source_dir: source_dir.into(),
            module_roots,
            module: module.into(),
            state,
            profiler,
            pending_import_collisions: Arc::default(),
        };
        for &name in crate::checker::BUILTIN_NAMES {
            env.define(name, Value::BuiltinFn(name.into()));
        }
        for (name, params) in BUILTIN_GENERIC_TYPES {
            env.define(
                name,
                Value::TypeDecl(TypeDecl {
                    name: format!("core.{name}"),
                    params: params.iter().map(|&name| name.to_owned()).collect(),
                    body: crate::checked::TypeDeclBody::Native,
                }),
            );
        }
        for (name, ty) in BUILTIN_TYPES {
            env.define(name, Value::Type(ty.clone()));
        }
        env
    }

    fn state(&self) -> MutexGuard<'_, CompilationState> {
        lock(&self.state)
    }

    pub(crate) fn for_program(
        path: &Path,
        module_roots: Vec<PathBuf>,
        profiler: Option<CompileProfiler>,
        limits: crate::CompilerLimits,
    ) -> Self {
        Self::new_in(
            path,
            module_roots,
            PROGRAM,
            Arc::new(Mutex::new(CompilationState {
                limits,
                ..CompilationState::default()
            })),
            profiler,
        )
    }

    pub(crate) fn compiler_limits(&self) -> crate::CompilerLimits {
        self.state().limits
    }

    pub fn source_dir(&self) -> &Path {
        &self.source_dir
    }

    pub fn module_roots(&self) -> &[PathBuf] {
        &self.module_roots
    }

    pub fn qualify(&self, local: &str) -> String {
        type_name(&self.module, local)
    }

    pub fn push_scope(&mut self) {
        let frame = self.state().allocate_frame();
        self.scopes.push(frame);
    }

    pub fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            if let Some(frame) = self.scopes.pop() {
                self.state().release_frame_root(frame);
            }
        }
    }

    pub fn allocate_binding_id(&self, name: &str, ty: Option<MagType>) -> BindingId {
        let mut state = self.state();
        let id = BindingId(state.next_binding_id);
        state.next_binding_id += 1;
        let name = name.to_owned();
        state.bindings.insert(id, BindingMetadata { name, ty });
        id
    }

    pub fn binding_metadata(&self, id: BindingId) -> Option<BindingMetadata> {
        self.state().bindings.get(&id).cloned()
    }

    pub fn set_binding_type(&self, id: BindingId, ty: MagType) {
        if let Some(binding) = self.state().bindings.get_mut(&id) {
            binding.ty = Some(ty);
        }
    }

    pub(crate) fn set_equality_requirements(&self, id: BindingId, requirements: Vec<MagType>) {
        let mut state = self.state();
        if requirements.is_empty() {
            state.equality_requirements.remove(&id);
        } else {
            state.equality_requirements.insert(id, requirements);
        }
    }

    pub(crate) fn equality_requirements(&self, id: BindingId) -> Vec<MagType> {
        self.state()
            .equality_requirements
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn declare_binding_slot(
        &mut self,
        id: BindingId,
        name: &str,
        initializer: Arc<CheckedExpr>,
    ) -> Result<(), MagError> {
        let frame = self
            .scopes
            .last()
            .ok_or_else(|| MagError::Eval("binding declaration requires a scope".into()))?;
        let mut state = self.state();
        let frame = state
            .frames
            .get_mut(frame)
            .ok_or_else(|| MagError::Eval("binding declaration frame was reclaimed".into()))?;
        if frame.slots.contains_key(&id) {
            return Err(MagError::Eval(format!(
                "binding slot {} is already declared",
                id.0
            )));
        }
        frame.names.entry(name.to_owned()).or_default().push(id);
        frame
            .slots
            .insert(id, BindingSlot::Uninitialized(initializer));
        drop(state);
        self.profile_counters(|counters| {
            counters.binding_slots_declared += 1;
        });
        Ok(())
    }

    pub fn define_ready(&mut self, id: BindingId, name: &str, value: Value) {
        if let Some(frame) = self.scopes.last() {
            let mut state = self.state();
            let Some(frame) = state.frames.get_mut(frame) else {
                return;
            };
            let ids = frame.names.entry(name.to_owned()).or_default();
            if !ids.contains(&id) {
                ids.push(id);
            }
            frame.slots.insert(id, BindingSlot::Ready(value));
        }
    }

    pub fn lookup_candidate_ids(&self, name: &str) -> Vec<BindingId> {
        let mut seen = HashSet::new();
        let state = self.state();
        self.scopes
            .iter()
            .rev()
            .filter_map(|scope| state.frames.get(scope)?.names.get(name))
            .flatten()
            .copied()
            .filter(|id| seen.insert(*id))
            .collect()
    }

    /// The binding in the innermost scope that has it.
    pub fn active_binding(&self, id: BindingId) -> Result<ActiveBinding, MagError> {
        let state = self.state();
        let has_binding = |frame: &&FrameId| {
            let frame = state.frames.get(frame);
            frame.is_some_and(|frame| frame.slots.contains_key(&id))
        };
        let frame = self.scopes.iter().rev().find(has_binding);
        let frame = *frame.ok_or_else(|| MagError::Unresolved(format!("binding#{}", id.0)))?;
        Ok(ActiveBinding { id, frame })
    }

    pub fn profile_force_cycle(&self) {
        self.profile_counters(|counters| {
            counters.binding_force_cycles += 1;
        });
    }

    /// The value of a binding, or the initializer that the caller evaluates and
    /// passes the result of to [`Env::end_force`].
    pub fn begin_force(&self, binding: ActiveBinding) -> Result<BindingForce, MagError> {
        let mut state = self.state();
        let slot = state.slot(binding)?;
        match slot {
            BindingSlot::Ready(value) => {
                let value = value.clone();
                self.profile_counters(|counters| {
                    counters.binding_force_ready_hits += 1;
                });
                Ok(BindingForce::Ready(value))
            }
            BindingSlot::Uninitialized(initializer) => {
                let initializer = initializer.clone();
                *slot = BindingSlot::Initializing;
                self.profile_counters(|counters| {
                    counters.binding_force_initializations += 1;
                });
                Ok(BindingForce::Initialize(initializer))
            }
            BindingSlot::Initializing => {
                self.profile_force_cycle();
                Err(MagError::Eval(format!(
                    "binding initialization cycle at binding#{}",
                    binding.id.0
                )))
            }
        }
    }

    /// Ends what [`Env::begin_force`] started: `Ready` with the value, or
    /// `Uninitialized` again when the initializer failed.
    pub fn end_force(&self, binding: ActiveBinding, end: BindingSlot) -> Result<(), MagError> {
        let mut state = self.state();
        match state.slot(binding)? {
            slot @ BindingSlot::Initializing => {
                *slot = end;
                Ok(())
            }
            _ => Err(MagError::Eval(format!(
                "binding#{} completed outside initialization",
                binding.id.0
            ))),
        }
    }

    pub fn ready_binding(&self, id: BindingId) -> Result<Value, MagError> {
        let binding = self.active_binding(id)?;
        match self.begin_force(binding)? {
            BindingForce::Ready(value) => Ok(value),
            BindingForce::Initialize(initializer) => {
                self.end_force(binding, BindingSlot::Uninitialized(initializer))?;
                Err(MagError::Eval(format!(
                    "binding#{} has not been initialized",
                    id.0
                )))
            }
        }
    }

    pub fn define(&mut self, name: &str, value: Value) {
        if let Value::TypeDecl(declaration) = &value {
            self.state()
                .semantic_types
                .entry(declaration.name.clone())
                .or_insert_with(|| declaration.clone());
        }
        let ty = crate::checker::value_type(&value);
        let id = self.allocate_binding_id(name, ty);
        self.define_ready(id, name, value);
    }

    pub fn lookup_candidates(&self, name: &str) -> Vec<Value> {
        let state = self.state();
        self.scopes
            .iter()
            .rev()
            .filter_map(|scope| state.frames.get(scope)?.ready_values(name))
            .flatten()
            .cloned()
            .collect()
    }

    /// What a name means in the innermost scope that declares it. A type gives way to
    /// other values, and functions to the only value that is no function.
    pub fn lookup(&self, name: &str) -> Result<Value, MagError> {
        let state = self.state();
        let mut candidates = self
            .scopes
            .iter()
            .rev()
            .find_map(|scope| state.frames.get(scope)?.ready_values(name))
            .ok_or_else(|| MagError::Unresolved(name.into()))?;
        if candidates
            .iter()
            .any(|value| !matches!(value, Value::Type(_)))
        {
            candidates.retain(|value| !matches!(value, Value::Type(_)));
        }
        crate::checker::prefer_only(&mut candidates, |value| {
            !matches!(value, Value::Fn(_) | Value::BuiltinFn(_))
        });
        match candidates.as_slice() {
            [] => Err(MagError::Unresolved(name.into())),
            [value] => Ok((*value).clone()),
            values => {
                let types = values.iter().copied();
                let types = types.filter_map(crate::checker::value_type);
                Err(crate::checker::ambiguous_overload(
                    name,
                    types.collect::<Vec<_>>().iter(),
                ))
            }
        }
    }

    pub fn lookup_by_type(&self, name: &str, expected: &MagType) -> Result<Value, MagError> {
        let matches = self
            .lookup_candidates(name)
            .into_iter()
            .filter(|value| crate::checker::value_type(value).as_ref() == Some(expected))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [value] => Ok(value.clone()),
            [] => Err(MagError::Type(format!(
                "no overload {name} matches {expected}"
            ))),
            _ => Err(MagError::Type(format!(
                "ambiguous overload {name} for {expected}"
            ))),
        }
    }

    /// A nominal declaration by its canonical name. The language allows one per
    /// compilation, so scopes play no part.
    pub fn type_decl(&self, canonical: &str) -> Option<TypeDecl> {
        self.state().semantic_types.get(canonical).cloned()
    }

    pub fn snapshot(&self) -> Vec<FrameId> {
        let snapshot = self.scopes.clone();
        self.profile_counters(|counters| {
            counters.environment_snapshots += 1;
            counters.environment_snapshot_bindings += snapshot.len() as u64;
        });
        snapshot
    }

    #[cfg(test)]
    fn live_frame_count(&self) -> usize {
        self.state().frames.len()
    }

    /// How many results the evaluator holds, for a later [`Env::hold_result`].
    pub(crate) fn held_results(&self) -> usize {
        self.state().held.len()
    }

    /// Keeps the frames that `result` captured while the evaluator holds it,
    /// and lets go of the results that went into it: those held after the first
    /// `base`. An evaluated argument waiting for the next one is in no frame,
    /// so without this a collection would take the bindings of its closures.
    pub(crate) fn hold_result(&self, base: usize, result: Option<&Value>) {
        let mut state = self.state();
        state.held.truncate(base);
        state.held.extend(result.and_then(capturing_part).cloned());
    }

    pub fn frame_collection_due(&self) -> bool {
        let state = self.state();
        state.frame_allocations_since_collection
            >= state
                .frame_collection_interval
                .max(FRAME_COLLECTION_THRESHOLD)
    }

    pub fn collect_frames(&self, extra_values: &[Value]) -> usize {
        let mut state = self.state();
        let collection_interval = state
            .frame_collection_interval
            .max(FRAME_COLLECTION_THRESHOLD);
        state.frame_allocations_since_collection = 0;
        let before = state.frames.len();
        let mut reachable = HashSet::new();
        let mut visited_values = HashSet::new();
        let mut pending_frames = state.frame_roots.keys().copied().collect::<Vec<_>>();
        let mut pending_values = extra_values.iter().collect::<Vec<_>>();
        pending_values.extend(state.held.iter());
        pending_values.extend(
            state
                .loaded
                .values()
                .flat_map(|module| module.values())
                .flatten(),
        );
        for (call, result) in &state.memoized_calls {
            if visited_values.insert(Arc::as_ptr(&call.function).cast::<()>()) {
                pending_frames.extend(call.function.closure.iter().copied());
            }
            pending_values.extend(call.args.iter().map(|argument| &argument.0));
            pending_values.push(result);
        }

        while !pending_frames.is_empty() || !pending_values.is_empty() {
            while let Some(value) = pending_values.pop() {
                match value {
                    Value::Fn(function)
                        if visited_values.insert(Arc::as_ptr(function).cast::<()>()) =>
                    {
                        pending_frames.extend(function.closure.iter().copied());
                    }
                    Value::List(values) | Value::Product(values) | Value::Set(values)
                        if visited_values.insert(Arc::as_ptr(values).cast::<()>()) =>
                    {
                        pending_values.extend(values.iter());
                    }
                    Value::Fields(values)
                        if visited_values.insert(Arc::as_ptr(values).cast::<()>()) =>
                    {
                        pending_values.extend(values.values());
                    }
                    Value::Map(values)
                        if visited_values.insert(Arc::as_ptr(values).cast::<()>()) =>
                    {
                        pending_values.extend(values.iter().flat_map(|(key, value)| [key, value]));
                    }
                    Value::Typed(value, _)
                    | Value::PackedValue(value)
                    | Value::Adt { payload: value, .. }
                        if visited_values.insert(Arc::as_ptr(value).cast::<()>()) =>
                    {
                        pending_values.push(value.as_ref());
                    }
                    _ => {}
                }
            }
            let Some(frame_id) = pending_frames.pop() else {
                continue;
            };
            if !reachable.insert(frame_id) {
                continue;
            }
            if let Some(frame) = state.frames.get(&frame_id) {
                pending_values.extend(frame.slots.values().filter_map(|slot| match slot {
                    BindingSlot::Ready(value) => Some(value),
                    BindingSlot::Uninitialized(_) | BindingSlot::Initializing => None,
                }));
            }
        }

        state.frames.retain(|id, _| reachable.contains(id));
        state.frame_roots.retain(|id, _| reachable.contains(id));
        let reclaimed = before.saturating_sub(state.frames.len());
        state.frame_collection_interval = if reclaimed < before / 4 {
            collection_interval.saturating_mul(2)
        } else {
            state.frames.len().max(FRAME_COLLECTION_THRESHOLD)
        };
        reclaimed
    }

    /// The environment of a call: a fresh frame on top of the scopes the
    /// function captured.
    pub fn child_for_call(&self, closure: &[FrameId]) -> Self {
        let mut scopes = closure.to_vec();
        let mut state = self.state();
        for frame in &scopes {
            *state.frame_roots.entry(*frame).or_default() += 1;
        }
        scopes.push(state.allocate_frame());
        drop(state);
        Self {
            observer: self.observer.clone(),
            scopes,
            source_dir: self.source_dir.clone(),
            module_roots: self.module_roots.clone(),
            module: self.module.clone(),
            state: self.state.clone(),
            profiler: self.profiler.clone(),
            pending_import_collisions: self.pending_import_collisions.clone(),
        }
    }

    pub(crate) fn set_pending_import_collisions(&mut self, collisions: BTreeMap<String, String>) {
        self.pending_import_collisions = Arc::new(collisions);
    }

    /// The import-collision diagnostic for `name` when this module imports a
    /// value under that name and also declares one.
    pub(crate) fn pending_import_collision(&self, name: &str) -> Option<&str> {
        self.pending_import_collisions.get(name).map(String::as_str)
    }

    /// The values of the given names that this module declares.
    pub fn user_defs(&self, names: &HashSet<String>) -> BTreeMap<String, Vec<Value>> {
        let state = self.state();
        let Some(frame) = self.scopes.first().and_then(|root| state.frames.get(root)) else {
            return BTreeMap::new();
        };
        let mut defs = BTreeMap::new();
        for name in names {
            let mut values = frame.ready_values(name).unwrap_or_default();
            values.retain(|value| !matches!(value, Value::BuiltinFn(_) | Value::Type(_)));
            if !values.is_empty() {
                defs.insert(name.clone(), values.into_iter().cloned().collect());
            }
        }
        defs
    }

    pub fn module_cached(&self, name: &str) -> Option<BTreeMap<String, Vec<Value>>> {
        let cached = self.state().loaded.get(name).cloned();
        self.profile_counters(|counters| {
            counters.module_requests += 1;
            if cached.is_some() {
                counters.module_cache_hits += 1;
            }
        });
        cached
    }

    pub fn begin_module(&self, name: &str) -> Result<(), MagError> {
        let mut m = self.state();
        if let Some(at) = m.loading.iter().position(|x| x == name) {
            let mut cycle = m.loading[at..].to_vec();
            cycle.push(name.into());
            return Err(MagError::Eval(format!(
                "circular import: {}",
                cycle.join(" -> ")
            )));
        }
        m.loading.push(name.into());
        Ok(())
    }

    pub fn finish_module(&mut self, name: &str, defs: BTreeMap<String, Vec<Value>>) {
        let mut m = self.state();
        m.loading.pop();
        m.loaded.insert(name.into(), defs.clone());
        drop(m);
        self.profile_counters(|counters| {
            counters.modules_loaded += 1;
        });
    }

    pub fn install_module(&mut self, name: &str, defs: BTreeMap<String, Vec<Value>>) {
        for (local, values) in defs {
            for value in values {
                let qualified = format!("{name}.{local}");
                if !self
                    .lookup_candidates(&qualified)
                    .iter()
                    .any(|existing| same_imported_value(existing, &value))
                {
                    self.define(&qualified, value);
                }
            }
        }
    }

    pub fn module_env(&self, name: &str) -> Self {
        let mut env = Self::new_in(
            &self.source_dir,
            self.module_roots.clone(),
            name,
            self.state.clone(),
            self.profiler.clone(),
        );
        env.observer = self.observer.clone();
        if let Ok(inputs) = self.lookup_by_type("inputs", &MagType::HostInputs) {
            env.define("inputs", inputs);
        }
        env
    }

    pub(crate) fn set_observer(&mut self, observer: Option<crate::observation::Observer>) {
        self.observer = observer;
    }

    pub(crate) fn observe(
        &self,
        query: impl FnOnce() -> crate::observation::Query,
        path: &Path,
        source: &str,
    ) {
        if let Some(observer) = &self.observer {
            observer.record(query(), path, source);
        }
    }

    /// A module's file. Every import of the module needs it.
    pub(crate) fn read_module(&self, name: &str) -> Result<Arc<ModuleSource>, MagError> {
        if let Some(source) = self.state().module_sources.get(name) {
            return Ok(source.clone());
        }
        let resolve_phase = self.profile_phase(Phase::ModuleResolve);
        let path = crate::resolver::resolve_module(self.module_roots(), name)?;
        drop(resolve_phase);
        let read_phase = self.profile_phase(Phase::ModuleRead);
        let text = std::fs::read_to_string(&path)
            .map_err(|error| MagError::Eval(format!("cannot read module {name}: {error}")))?;
        drop(read_phase);
        let parsed = crate::syntax::parse_source(
            &crate::diagnostic::SourceSnapshot::file(&path, &text),
            self.profiler.as_ref(),
            crate::syntax::SourceRole::Module,
        )?;
        let source = Arc::new(ModuleSource { path, text, parsed });
        let mut state = self.state();
        state.module_sources.insert(name.into(), source.clone());
        Ok(source)
    }

    pub fn read_file(&self, path: &Path, requested: &str) -> Result<String, MagError> {
        let key = path.to_path_buf();
        let mut state = self.state();
        let hit = state.file_reads.contains_key(&key);
        let phase = self.profile_phase(Phase::ModuleRead);
        let result = state.file_reads.entry(key.clone()).or_insert_with(|| {
            std::fs::read_to_string(&key)
                .map_err(|error| format!("cannot read {requested}: {error}"))
        });
        let result = result.clone().map_err(MagError::Eval);
        drop(state);
        drop(phase);
        self.profile_counters(|counters| {
            counters.file_read_requests += 1;
            if hit {
                counters.file_read_cache_hits += 1;
            } else {
                counters.file_read_cache_misses += 1;
            }
        });
        result
    }

    pub(crate) fn memoized_call(&self, call: &MemoCall) -> Option<Value> {
        let cached = self.state().memoized_calls.get(call).cloned();
        self.profile_counters(|counters| {
            let name = call.function.profile_name();
            if cached.is_some() {
                counters.memoized_call_hits += 1;
                *counters.memoized_call_hits_by_name.entry(name).or_default() += 1;
            } else {
                counters.memoized_call_misses += 1;
                *counters
                    .memoized_call_misses_by_name
                    .entry(name)
                    .or_default() += 1;
            }
        });
        cached
    }

    pub(crate) fn memoize_call(&self, call: MemoCall, result: &Value) {
        let mut state = self.state();
        let limit = state.limits.memoized_calls;
        if limit == 0 {
            return;
        }
        // Bound distinct memoized inputs within one compilation. Clearing only
        // forfeits prior work.
        if state.memoized_calls.len() >= limit {
            state.memoized_calls.clear();
        }
        state.memoized_calls.insert(call, result.clone());
        drop(state);
        self.profile_counters(|counters| counters.memoized_call_stores += 1);
    }

    pub(crate) fn profile_counters(
        &self,
        update: impl FnOnce(&mut crate::profile::OperationCounters),
    ) {
        if let Some(profiler) = &self.profiler {
            profiler.update_counters(update);
        }
    }

    pub(crate) fn profile_phase(&self, phase: Phase) -> Option<ProfileTimer> {
        self.profiler
            .as_ref()
            .map(|profiler| profiler.start_phase(phase))
    }
}

#[cfg(test)]
mod frame_arena_tests {
    fn declaration(name: &str) -> super::Value {
        super::Value::TypeDecl(super::TypeDecl {
            name: name.into(),
            params: vec![],
            body: crate::checked::TypeDeclBody::Alias(MagType::Int),
        })
    }

    #[test]
    fn a_declaration_is_found_by_its_canonical_name_from_any_scope() {
        let mut env = super::Env::new();
        env.push_scope();
        env.define("Local", declaration("main.Type"));
        env.pop_scope();
        assert_eq!(env.type_decl("main.Type").unwrap().name, "main.Type");
        assert!(env.type_decl("Local").is_none());
    }

    #[test]
    fn a_call_sees_the_declarations_of_its_caller_but_not_its_names() {
        let mut caller = super::Env::new();
        caller.define("Local", declaration("main.Local"));
        caller.define("data", super::Value::Int(1));
        let call = caller.child_for_call(&[]);
        assert!(call.type_decl("main.Local").is_some());
        assert!(call.lookup("Local").is_err());
        assert!(call.lookup("data").is_err());
    }

    use super::*;

    fn closure(captures: Vec<FrameId>) -> Value {
        Value::Fn(Arc::new(FnValue {
            param_types: vec![],
            return_type: MagType::Unit,
            checked: Arc::new(crate::checked::CheckedFn {
                name: None,
                type_params: vec![],
                equality_params: vec![],
                params: vec![],
                result: MagType::Unit,
                body: Arc::new(crate::checked::CheckedBlock {
                    bindings: vec![],
                    expressions: vec![],
                }),
            }),
            closure: captures,
        }))
    }

    #[test]
    fn self_referential_activation_is_reclaimed() {
        let mut env = Env::new();
        let baseline = env.live_frame_count();
        env.push_scope();
        let activation = *env.scopes.last().unwrap();
        env.define("recursive", closure(vec![activation]));
        env.pop_scope();

        assert_eq!(env.collect_frames(&[]), 1);
        assert_eq!(env.live_frame_count(), baseline);
    }

    #[test]
    fn escaped_closure_keeps_its_activation_until_the_external_root_is_gone() {
        let mut env = Env::new();
        let baseline = env.live_frame_count();
        env.push_scope();
        let activation = *env.scopes.last().unwrap();
        let escaped = closure(vec![activation]);
        env.define("recursive", escaped.clone());
        env.pop_scope();

        assert_eq!(env.collect_frames(std::slice::from_ref(&escaped)), 0);
        assert_eq!(env.live_frame_count(), baseline + 1);
        assert_eq!(env.collect_frames(&[]), 1);
        assert_eq!(env.live_frame_count(), baseline);
    }

    #[test]
    fn repeated_activations_do_not_accumulate_frames() {
        let mut env = Env::new();
        let baseline = env.live_frame_count();
        for _ in 0..128 {
            env.push_scope();
            let activation = *env.scopes.last().unwrap();
            env.define("recursive", closure(vec![activation]));
            env.pop_scope();
            env.collect_frames(&[]);
            assert_eq!(env.live_frame_count(), baseline);
        }
    }

    #[test]
    fn retained_frames_do_not_retrigger_collection_without_new_allocations() {
        let mut env = Env::new();
        let mut escaped = Vec::with_capacity(FRAME_COLLECTION_THRESHOLD);
        for _ in 0..FRAME_COLLECTION_THRESHOLD {
            env.push_scope();
            escaped.push(closure(vec![*env.scopes.last().unwrap()]));
            env.pop_scope();
        }

        assert!(env.frame_collection_due());
        assert_eq!(env.collect_frames(&escaped), 0);
        assert!(!env.frame_collection_due());

        for _ in 0..FRAME_COLLECTION_THRESHOLD {
            env.push_scope();
            env.pop_scope();
        }
        assert!(!env.frame_collection_due());

        for _ in 0..FRAME_COLLECTION_THRESHOLD {
            env.push_scope();
            env.pop_scope();
        }
        assert!(env.frame_collection_due());
    }

    #[test]
    fn shared_value_dags_do_not_expand_during_frame_collection() {
        let mut env = Env::new();
        let baseline = env.live_frame_count();
        env.push_scope();
        let mut shared = closure(vec![*env.scopes.last().unwrap()]);
        env.pop_scope();

        for _ in 0..24 {
            shared = Value::List(Arc::new(vec![shared.clone(), shared]));
        }

        assert_eq!(env.collect_frames(std::slice::from_ref(&shared)), 0);
        assert_eq!(env.live_frame_count(), baseline + 1);
        assert_eq!(env.collect_frames(&[]), 1);
    }
}
