//! Scopes and bindings, and everything that one compilation keeps.

mod memo;
mod replay;

use crate::checked::{BindingId, CheckedExpr, FrameId, TypeDecl, TypeDeclBody, Value};
use crate::error::MagError;
use crate::profile::{CompileProfiler, Phase, ProfileTimer};
use crate::types::MagType;
use memo::MemoArg;
pub(crate) use memo::MemoCall;
use replay::MemoResult;
use std::cell::{RefCell, RefMut};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

const FRAME_COLLECTION_THRESHOLD: usize = 1_024;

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
        (Value::PackedValue(_, a), Value::PackedValue(_, b)) => a == b,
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
        Value::Typed(inner, _)
        | Value::PackedValue(inner, _)
        | Value::Adt { payload: inner, .. } => capturing_part(inner),
        Value::Fn(_)
        | Value::List(_)
        | Value::Product(_)
        | Value::Fields(_, _)
        | Value::Map(_)
        | Value::Set(_) => Some(value),
        _ => None,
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
    /// How many environments have it among their scopes.
    roots: usize,
    /// The names that the checker looks up. It has replaced those inside of
    /// functions with ids.
    names: HashMap<String, Vec<BindingId>>,
    /// What the type parameters of a call stand for.
    type_arguments: Arc<BTreeMap<String, MagType>>,
    /// Ordered by id.
    slots: Vec<(BindingId, BindingSlot)>,
}

impl ScopeFrame {
    /// Where the slot of a binding is, or where it would be.
    fn position(&self, id: BindingId) -> Result<usize, usize> {
        // A frame gets its bindings in the order of their ids, almost always.
        match self.slots.last() {
            Some((last, _)) if *last < id => Err(self.slots.len()),
            _ => self.slots.binary_search_by_key(&id, |(id, _)| *id),
        }
    }

    fn slot(&self, id: BindingId) -> Option<&BindingSlot> {
        Some(&self.slots[self.position(id).ok()?].1)
    }

    fn set_slot(&mut self, id: BindingId, slot: BindingSlot) {
        match self.position(id) {
            Ok(at) => self.slots[at].1 = slot,
            Err(at) => self.slots.insert(at, (id, slot)),
        }
    }

    /// The values of a name, or `None` when this frame does not declare it.
    fn ready_values(&self, name: &str) -> Option<Vec<&Value>> {
        let ids = self.names.get(name)?.iter();
        let values = ids.filter_map(|id| match self.slot(*id) {
            Some(BindingSlot::Ready(value)) => Some(value),
            _ => None,
        });
        Some(values.collect())
    }
}

#[derive(Debug)]
pub(crate) struct ModuleSource {
    pub(crate) location: crate::resolver::SourceLocation,
    pub(crate) text: String,
    pub(crate) parsed: crate::authored::Module,
}

/// Hashes faster than the standard hasher, which protects from keys that are chosen
/// to collide. The keys of a compilation are ids, addresses and long texts.
#[derive(Debug, Default)]
struct FastHasher(u64);

impl Hasher for FastHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks();
        for word in words {
            self.write_u64(u64::from_le_bytes(*word));
        }
        for byte in rest {
            self.write_u64((*byte).into());
        }
    }

    fn write_u64(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;
type FastSet<T> = HashSet<T, BuildHasherDefault<FastHasher>>;

/// What existed before a call could construct values or initialize a capture.
pub(crate) struct CallStart {
    origins: u64,
    external_forces: u64,
}

/// What all environments of one compilation share.
#[derive(Debug, Default)]
struct CompilationState {
    limits: crate::CompilerLimits,
    next_binding_id: u64,
    next_frame_id: u64,
    frame_allocations_since_collection: usize,
    /// How many new frames there are at the next collection: as many as the last one
    /// went through frames and values. So collecting costs no more than calling, and
    /// the frames no longer in use never outgrow what the program still holds.
    frame_collection_interval: usize,
    bindings: FastMap<BindingId, BindingMetadata>,
    frames: FastMap<FrameId, ScopeFrame>,
    module_sources: HashMap<String, Arc<ModuleSource>>,
    loaded: HashMap<String, BTreeMap<String, Vec<Value>>>,
    semantic_types: HashMap<String, Arc<TypeDecl>>,
    loading: Vec<String>,
    file_reads: HashMap<PathBuf, Result<String, String>>,
    memoized_calls: FastMap<MemoCall, MemoResult>,
    /// A record, function or packed value can be shared through a field.
    origins_created: u64,
    external_forces: u64,
    /// Results the evaluator still holds, see [`Env::hold_result`].
    held: Vec<Value>,
}

impl CompilationState {
    fn allocate_frame(&mut self) -> FrameId {
        let id = FrameId(self.next_frame_id);
        self.next_frame_id += 1;
        self.frame_allocations_since_collection += 1;
        let frame = ScopeFrame {
            roots: 1,
            ..ScopeFrame::default()
        };
        self.frames.insert(id, frame);
        id
    }

    fn release_frame_root(&mut self, frame: FrameId) {
        if let Some(frame) = self.frames.get_mut(&frame) {
            frame.roots -= 1;
        }
    }

    fn slot(&mut self, binding: ActiveBinding) -> Result<&mut BindingSlot, MagError> {
        let frame = self
            .frames
            .get_mut(&binding.frame)
            .ok_or_else(|| MagError::Eval("binding frame was reclaimed".into()))?;
        match frame.position(binding.id) {
            Ok(at) => Ok(&mut frame.slots[at].1),
            Err(_) => Err(unresolved(binding.id)),
        }
    }
}

fn unresolved(id: BindingId) -> MagError {
    MagError::Unresolved(format!("binding#{}", id.0))
}

#[derive(Debug)]
struct BindingMetadata {
    name: String,
    ty: Option<MagType>,
    /// The types inside its own that have to support equality.
    equality_requirements: Vec<MagType>,
}

/// A binding in the activation that holds its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveBinding {
    id: BindingId,
    frame: FrameId,
}

impl ActiveBinding {
    pub fn id(self) -> BindingId {
        self.id
    }
}

#[derive(Debug)]
pub enum BindingForce {
    Ready(Value),
    /// The caller evaluates this and passes the result to [`Env::end_force`].
    Initialize(ActiveBinding, Arc<CheckedExpr>),
    /// The binding is being initialized: it needs itself.
    Cycle(ActiveBinding),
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

/// What stays the same in all environments of one module.
#[derive(Debug)]
struct ModuleContext {
    name: String,
    source_dir: PathBuf,
    roots: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct Env {
    observer: Option<crate::observation::Observer>,
    scopes: Vec<FrameId>,
    module: Arc<ModuleContext>,
    state: Rc<RefCell<CompilationState>>,
    profiler: Option<CompileProfiler>,
    /// Import-collision diagnostics for names this module both imports and
    /// declares. Whether such a pair collides depends on the declaration's
    /// type, which only the checker knows.
    pending_import_collisions: Arc<BTreeMap<String, String>>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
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
            Rc::new(RefCell::new(CompilationState::default())),
            None,
        )
    }

    /// The names that every module starts with.
    pub(crate) fn builtin_names() -> impl Iterator<Item = &'static str> {
        let functions = crate::checker::builtin_names().into_iter();
        let generic_types = BUILTIN_GENERIC_TYPES.iter().map(|(name, _)| *name);
        let types = BUILTIN_TYPES.iter().map(|(name, _)| *name);
        functions.chain(generic_types).chain(types)
    }

    fn new_in(
        source_dir: &Path,
        module_roots: Vec<PathBuf>,
        module: &str,
        state: Rc<RefCell<CompilationState>>,
        profiler: Option<CompileProfiler>,
    ) -> Self {
        let root = state.borrow_mut().allocate_frame();
        let mut env = Self {
            observer: None,
            scopes: vec![root],
            module: Arc::new(ModuleContext {
                name: module.into(),
                source_dir: source_dir.into(),
                roots: module_roots,
            }),
            state,
            profiler,
            pending_import_collisions: Arc::default(),
        };
        for name in crate::checker::builtin_names() {
            env.define(name, Value::BuiltinFn(name));
        }
        for (name, params) in BUILTIN_GENERIC_TYPES {
            env.define(
                name,
                Value::TypeDecl(Arc::new(TypeDecl {
                    name: format!("core.{name}"),
                    params: params.iter().map(|&name| name.to_owned()).collect(),
                    body: crate::checked::TypeDeclBody::Native,
                })),
            );
        }
        for (name, ty) in BUILTIN_TYPES {
            env.define(name, Value::Type(ty.clone()));
        }
        env
    }

    fn state(&self) -> RefMut<'_, CompilationState> {
        self.state.borrow_mut()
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
            Rc::new(RefCell::new(CompilationState {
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
        &self.module.source_dir
    }

    pub fn module_roots(&self) -> &[PathBuf] {
        &self.module.roots
    }

    pub fn qualify(&self, local: &str) -> String {
        type_name(&self.module.name, local)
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
        let binding = BindingMetadata {
            name: name.to_owned(),
            ty,
            equality_requirements: vec![],
        };
        state.bindings.insert(id, binding);
        id
    }

    pub fn binding_name(&self, id: BindingId) -> Option<String> {
        Some(self.state().bindings.get(&id)?.name.clone())
    }

    pub fn binding_type(&self, id: BindingId) -> Option<MagType> {
        self.state().bindings.get(&id)?.ty.clone()
    }

    pub fn set_binding_type(&self, id: BindingId, ty: MagType) {
        if let Some(binding) = self.state().bindings.get_mut(&id) {
            binding.ty = Some(ty);
        }
    }

    pub(crate) fn set_equality_requirements(&self, id: BindingId, requirements: Vec<MagType>) {
        if let Some(binding) = self.state().bindings.get_mut(&id) {
            binding.equality_requirements = requirements;
        }
    }

    pub(crate) fn equality_requirements(&self, id: BindingId) -> Vec<MagType> {
        let state = self.state();
        let binding = state.bindings.get(&id);
        binding.map_or_else(Vec::new, |binding| binding.equality_requirements.clone())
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
        if frame.position(id).is_ok() {
            return Err(MagError::Eval(format!(
                "binding slot {} is already declared",
                id.0
            )));
        }
        frame.names.entry(name.to_owned()).or_default().push(id);
        frame.set_slot(id, BindingSlot::Uninitialized(initializer));
        drop(state);
        self.profile_counters(|counters| {
            counters.binding_slots_declared += 1;
        });
        Ok(())
    }

    fn update_frame(&mut self, update: impl FnOnce(&mut ScopeFrame)) {
        let mut state = self.state();
        let frame = self.scopes.last();
        if let Some(frame) = frame.and_then(|frame| state.frames.get_mut(frame)) {
            update(frame);
        }
    }

    /// Gives a parameter of a function or the payload of a match arm its value.
    pub fn define_ready(&mut self, id: BindingId, value: Value) {
        self.update_frame(|frame| frame.set_slot(id, BindingSlot::Ready(value)));
    }

    pub fn define_type_arguments(&mut self, arguments: Arc<BTreeMap<String, MagType>>) {
        // Errors show the ids of bindings, and each argument counts as one.
        self.state().next_binding_id += arguments.len() as u64;
        self.update_frame(|frame| frame.type_arguments = arguments);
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
    fn active_binding(&self, state: &CompilationState, id: BindingId) -> Option<ActiveBinding> {
        let has_binding = |frame: &&FrameId| {
            let frame = state.frames.get(frame);
            frame.is_some_and(|frame| frame.position(id).is_ok())
        };
        let frame = *self.scopes.iter().rev().find(has_binding)?;
        Some(ActiveBinding { id, frame })
    }

    /// Asks for the value of a binding.
    pub fn begin_force(&self, id: BindingId) -> Result<BindingForce, MagError> {
        let mut state = self.state();
        let binding = self.active_binding(&state, id);
        let binding = binding.ok_or_else(|| unresolved(id))?;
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
                // A captured forward reference belongs to its original scope,
                // even though this call happened to initialize it.
                if self.scopes.last() != Some(&binding.frame) {
                    state.external_forces += 1;
                }
                self.profile_counters(|counters| {
                    counters.binding_force_initializations += 1;
                });
                Ok(BindingForce::Initialize(binding, initializer))
            }
            BindingSlot::Initializing => {
                self.profile_counters(|counters| {
                    counters.binding_force_cycles += 1;
                });
                Ok(BindingForce::Cycle(binding))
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
        let mut state = self.state();
        let binding = self.active_binding(&state, id);
        let binding = binding.ok_or_else(|| unresolved(id))?;
        match state.slot(binding)? {
            BindingSlot::Ready(value) => Ok(value.clone()),
            _ => Err(MagError::Eval(format!(
                "binding#{} has not been initialized",
                id.0
            ))),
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
        self.update_frame(|frame| {
            frame.names.entry(name.to_owned()).or_default().push(id);
            frame.set_slot(id, BindingSlot::Ready(value));
        });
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

    /// What a type parameter stands for in the innermost call that has it.
    pub fn type_argument(&self, name: &str) -> Option<MagType> {
        let state = self.state();
        self.scopes.iter().rev().find_map(|scope| {
            let frame = state.frames.get(scope)?;
            frame.type_arguments.get(name).cloned()
        })
    }

    /// The value of a name in the innermost scope that declares it. Functions give way to
    /// the only value that is no function.
    pub fn lookup(&self, name: &str) -> Result<Value, MagError> {
        let state = self.state();
        let mut candidates = self
            .scopes
            .iter()
            .rev()
            .find_map(|scope| state.frames.get(scope)?.ready_values(name))
            .ok_or_else(|| MagError::Unresolved(name.into()))?;
        candidates.retain(|value| !value.is_type());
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
    pub fn type_decl(&self, canonical: &str) -> Option<Arc<TypeDecl>> {
        self.state().semantic_types.get(canonical).cloned()
    }

    /// A constructor used as a type is a nominal sum with just that
    /// constructor. Its tag still belongs to the original declaration.
    pub(crate) fn case_type(&self, owner: &MagType, member: &str) -> Option<MagType> {
        let MagType::Named(name, arguments) = owner else {
            return None;
        };
        let declaration = self.type_decl(name)?;
        let TypeDeclBody::Adt(members) = &declaration.body else {
            return None;
        };
        let constructor = members.iter().find(|it| it.id.name == member)?;
        if constructor.id.owner != *name {
            // Projecting the same case a second time adds no information.
            return Some(owner.clone());
        }
        // No module name can start with '<case>'. Escape dots in a quoted
        // constructor so the last separator is always unambiguous.
        let escaped = member.replace('%', "%25").replace('.', "%2E");
        let case = format!("<case>{name}.{escaped}");
        self.state()
            .semantic_types
            .entry(case.clone())
            .or_insert_with(|| {
                Arc::new(TypeDecl {
                    name: case.clone(),
                    params: declaration.params.clone(),
                    body: TypeDeclBody::Adt(vec![constructor.clone()]),
                })
            });
        Some(MagType::Named(case, arguments.clone()))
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
        state.frame_allocations_since_collection = 0;
        let before = state.frames.len();
        let mut reachable = FastSet::default();
        let mut visited_values = FastSet::default();
        let mut pending_frames = {
            let rooted = state.frames.iter().filter(|(_, frame)| frame.roots > 0);
            rooted.map(|(id, _)| *id).collect::<Vec<_>>()
        };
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
            pending_values.push(&result.value);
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
                    Value::Fields(values, _)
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
                    | Value::PackedValue(value, _)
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
                pending_values.extend(frame.slots.iter().filter_map(|(_, slot)| match slot {
                    BindingSlot::Ready(value) => Some(value),
                    BindingSlot::Uninitialized(_) | BindingSlot::Initializing => None,
                }));
            }
        }

        state.frames.retain(|id, _| reachable.contains(id));
        let reclaimed = before - state.frames.len();
        state.frame_collection_interval = reachable.len() + visited_values.len();
        reclaimed
    }

    /// The environment of a call: a fresh frame on top of the scopes the
    /// function captured.
    pub fn child_for_call(&self, closure: &[FrameId]) -> Self {
        let mut scopes = closure.to_vec();
        let mut state = self.state();
        for frame in &scopes {
            if let Some(frame) = state.frames.get_mut(frame) {
                frame.roots += 1;
            }
        }
        scopes.push(state.allocate_frame());
        drop(state);
        Self {
            observer: self.observer.clone(),
            scopes,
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
            self.source_dir(),
            self.module_roots().to_vec(),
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
        path: Option<&Path>,
        source: &str,
    ) {
        if let Some(observer) = &self.observer {
            observer.record(query(), path, source);
        }
    }

    /// Every import of one module shares its parsed source.
    pub(crate) fn read_module(&self, name: &str) -> Result<Arc<ModuleSource>, MagError> {
        if let Some(source) = self.state().module_sources.get(name) {
            return Ok(source.clone());
        }
        let resolve_phase = self.profile_phase(Phase::ModuleResolve);
        let location = crate::resolver::resolve_module(self.module_roots(), name)?;
        drop(resolve_phase);
        let read_phase = self.profile_phase(Phase::ModuleRead);
        let text = location
            .read()
            .map_err(|error| MagError::Eval(format!("cannot read module {name}: {error}")))?;
        drop(read_phase);
        let parsed = crate::syntax::parse_source(
            &location.snapshot(&text),
            self.profiler.as_ref(),
            crate::syntax::SourceRole::Module,
        )?;
        let source = Arc::new(ModuleSource {
            location,
            text,
            parsed,
        });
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

    pub(crate) fn fresh_origin(&self) -> u64 {
        let mut state = self.state();
        state.origins_created += 1;
        state.origins_created
    }

    pub(crate) fn call_start(&self) -> CallStart {
        let state = self.state();
        CallStart {
            origins: state.origins_created,
            external_forces: state.external_forces,
        }
    }

    pub(crate) fn memoized_call(&self, call: &MemoCall) -> Result<Option<Value>, MagError> {
        let (cached, replayed) = {
            let mut state = self.state();
            let CompilationState {
                memoized_calls,
                origins_created,
                ..
            } = &mut *state;
            let before = *origins_created;
            let cached = match memoized_calls.get_mut(call) {
                Some(result) => result.replay(origins_created)?,
                None => None,
            };
            (cached, *origins_created - before)
        };
        self.profile_counters(|counters| {
            counters.evaluator_steps += replayed;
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
        Ok(cached)
    }

    pub(crate) fn memoize_call(&self, call: MemoCall, result: &Value, start: CallStart) {
        let mut state = self.state();
        let limit = state.limits.memoized_calls;
        if limit == 0 || state.external_forces != start.external_forces {
            return;
        }
        let result = MemoResult::new(result, start.origins, state.origins_created);
        // Bound distinct memoized inputs within one compilation. Clearing only
        // forfeits prior work.
        if state.memoized_calls.len() >= limit {
            state.memoized_calls.clear();
        }
        state.memoized_calls.insert(call, result);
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
mod tests;
