//! What the checker produces and the evaluator runs: checked code, type
//! declarations and values. The syntax tree is in `authored.rs`.

use crate::types::{ConcreteType, MagType};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BindingId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameId(pub u64);

#[derive(Debug, Clone)]
pub struct CheckedExpr {
    pub ty: MagType,
    pub kind: CheckedExprKind,
}

#[derive(Debug, Clone)]
pub enum CheckedExprKind {
    Unit,
    Str(Arc<str>),
    Int(i64),
    Float(f64),
    Bool(bool),
    BindingRef(BindingId),
    /// A binding pattern reads a component of an already shared product.
    Project {
        value: Box<CheckedExpr>,
        index: usize,
    },
    Vector(Vec<CheckedExpr>),
    Fields(Vec<(String, CheckedExpr)>),
    /// Reads a field of a record that is known to have it.
    Field {
        value: Box<CheckedExpr>,
        field: String,
    },
    If {
        condition: Box<CheckedExpr>,
        then_branch: Box<CheckedExpr>,
        else_branch: Box<CheckedExpr>,
    },
    Construct {
        owner: MagType,
        constructor: Arc<ConstructorDeclarationId>,
        payload: Box<CheckedExpr>,
    },
    Match {
        value: Box<CheckedExpr>,
        arms: Vec<CheckedMatchArm>,
    },
    Call {
        callee: Box<CheckedExpr>,
        args: Vec<CheckedExpr>,
        type_bindings: BTreeMap<String, MagType>,
    },
    Function(Arc<CheckedFn>),
    Ascribe {
        target: MagType,
        value: Box<CheckedExpr>,
    },
    TypeTag(MagType),
}

#[derive(Debug, Clone)]
pub struct CheckedMatchArm {
    pub pattern: CheckedPattern,
    pub body: Box<CheckedExpr>,
}

#[derive(Debug, Clone)]
pub enum CheckedPattern {
    Constructor {
        id: ConstructorDeclarationId,
        binding: CheckedParam,
    },
    AnythingElse,
}

#[derive(Debug, Clone)]
pub struct CheckedBlock {
    pub bindings: Vec<CheckedBinding>,
    pub expressions: Vec<CheckedExpr>,
}

#[derive(Debug, Clone)]
pub struct CheckedBinding {
    pub id: BindingId,
    pub name: String,
    pub ty: MagType,
    pub initializer: Arc<CheckedExpr>,
}

#[derive(Debug, Clone)]
pub struct CheckedParam {
    pub id: BindingId,
    pub name: String,
    pub ty: MagType,
}

#[derive(Debug, Clone)]
pub struct CheckedFn {
    pub name: Option<String>,
    pub type_params: Vec<String>,
    pub equality_params: Vec<String>,
    pub params: Vec<CheckedParam>,
    pub result: MagType,
    pub body: Arc<CheckedBlock>,
}

#[derive(Debug, Clone)]
pub struct FnValue {
    pub origin: u64,
    pub param_types: Vec<MagType>,
    pub return_type: MagType,
    pub checked: Arc<CheckedFn>,
    pub closure: Vec<FrameId>,
}

impl CheckedBlock {
    /// The type of the value a block returns.
    pub fn result_type(&self) -> MagType {
        let returned = self.expressions.last();
        returned.map_or(MagType::Unit, |expression| expression.ty.clone())
    }
}

impl TypeDecl {
    /// The type parameters, each with the argument it has in a use of the type.
    pub fn substitution(&self, arguments: &[MagType]) -> HashMap<String, MagType> {
        let parameters = self.params.iter().cloned();
        parameters.zip(arguments.iter().cloned()).collect()
    }
}

impl CheckedExpr {
    /// Visits the expressions that this one is directly made of.
    pub fn for_each_part(&self, visit: &mut dyn FnMut(&CheckedExpr)) {
        match &self.kind {
            CheckedExprKind::Unit
            | CheckedExprKind::Str(_)
            | CheckedExprKind::Int(_)
            | CheckedExprKind::Float(_)
            | CheckedExprKind::Bool(_)
            | CheckedExprKind::BindingRef(_)
            | CheckedExprKind::TypeTag(_) => {}
            CheckedExprKind::Vector(items) => items.iter().for_each(visit),
            CheckedExprKind::Fields(fields) => fields.iter().for_each(|(_, value)| visit(value)),
            CheckedExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                visit(condition);
                visit(then_branch);
                visit(else_branch);
            }
            CheckedExprKind::Project { value, .. }
            | CheckedExprKind::Field { value, .. }
            | CheckedExprKind::Ascribe { value, .. }
            | CheckedExprKind::Construct { payload: value, .. } => visit(value),
            CheckedExprKind::Match { value, arms } => {
                visit(value);
                arms.iter().for_each(|arm| visit(&arm.body));
            }
            CheckedExprKind::Call { callee, args, .. } => {
                visit(callee);
                args.iter().for_each(visit);
            }
            CheckedExprKind::Function(function) => {
                for binding in &function.body.bindings {
                    visit(&binding.initializer);
                }
                function.body.expressions.iter().for_each(visit);
            }
        }
    }
}

impl FnValue {
    /// The name in the profile.
    pub fn profile_name(&self) -> String {
        let name = self.checked.name.as_deref();
        name.unwrap_or("<anonymous>").to_owned()
    }

    /// The type parameters that must support equality.
    pub fn equality_requirements(&self) -> Vec<MagType> {
        let parameters = self.checked.equality_params.iter().cloned();
        parameters.map(MagType::Var).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConstructorDeclarationId {
    pub owner: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConstructorDecl {
    pub id: ConstructorDeclarationId,
    pub payload: MagType,
    /// Declared without a payload. Type and constructor identity are derived
    /// from `id` and `payload` (which is `Unit` here), never from this flag.
    pub payloadless: bool,
}

impl ConstructorDecl {
    /// The constructor for the type arguments of one use of its type.
    pub fn substitute(&self, substitution: &HashMap<String, MagType>) -> Self {
        Self {
            id: self.id.clone(),
            payload: self.payload.substitute(substitution),
            payloadless: self.payloadless,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldTypes {
    /// Field types by name. The sorted map is what type identity, schemas and
    /// serialization are derived from.
    pub types: BTreeMap<String, MagType>,
    /// Field names in declaration order, for positional constructor arguments.
    // TODO: represent record fields as one list in declared order and sort
    // only when computing the type id and when serializing, so the order is
    // not stored twice.
    pub declared_order: Vec<String>,
}

impl FieldTypes {
    /// Fields whose declared order is their name order.
    #[cfg(test)]
    pub fn sorted(types: BTreeMap<String, MagType>) -> Self {
        Self {
            declared_order: types.keys().cloned().collect(),
            types,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeDeclBody {
    Fields(FieldTypes),
    TransparentAlias(MagType),
    Alias(MagType),
    Adt(Vec<ConstructorDecl>),
    Native,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TypeDecl {
    pub name: String,
    pub params: Vec<String>,
    pub body: TypeDeclBody,
}

#[derive(Debug, Clone)]
#[allow(clippy::enum_variant_names)] // `JsonValue` and `PackedValue` are types of the language
pub enum Value {
    Unit,
    Str(Arc<str>),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Arc<Vec<Value>>),
    /// A checked ordered product. Unlike a List, every position retains its
    /// own trusted type and constructor evidence.
    Product(Arc<Vec<Value>>),
    /// Shared immutable payload and its private construction origin.
    Fields(Arc<BTreeMap<String, Value>>, u64),
    Map(Arc<Vec<(Value, Value)>>),
    Set(Arc<Vec<Value>>),
    Fn(Arc<FnValue>),
    BuiltinFn(&'static str),
    Type(MagType),
    TypeDecl(Arc<TypeDecl>),
    TypeTag(Arc<ConcreteType>),
    TypeDescriptor(Arc<ConcreteType>),
    TypeSchema(Arc<crate::schema::TypeSchema>),
    SemanticTypeId(crate::types::SemanticTypeId),
    PackedValue(Arc<Value>, u64),
    JsonValue(Arc<serde_json::Value>),
    HostInputs(Arc<serde_json::Value>),
    Artifact(Arc<serde_json::Value>),
    Adt {
        owner: Arc<MagType>,
        constructor: Arc<ConstructorDeclarationId>,
        payload: Arc<Value>,
    },
    Typed(Arc<Value>, Arc<MagType>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            Self::Typed(value, _) => value.as_str(),
            _ => None,
        }
    }

    /// Whether this is what a name of a type stands for. No expression has such a value.
    pub fn is_type(&self) -> bool {
        matches!(self, Self::Type(_) | Self::TypeDecl(_))
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Unit => "unit",
            Self::Str(_) => "string",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Bool(_) => "bool",
            Self::List(_) => "list",
            Self::Product(_) => "product",
            Self::Fields(..) => "named-fields",
            Self::Map(_) => "map",
            Self::Set(_) => "set",
            Self::Fn(_) => "fn",
            Self::BuiltinFn(_) => "builtin-fn",
            Self::Type(_) | Self::TypeDecl(_) => "type",
            Self::TypeTag(_) => "type-tag",
            Self::TypeDescriptor(_) => "type-descriptor",
            Self::TypeSchema(_) => "type_schema",
            Self::SemanticTypeId(_) => "semantic_type_id",
            Self::PackedValue(..) => "packed-value",
            Self::JsonValue(_) => "json-value",
            Self::HostInputs(_) => "host_inputs",
            Self::Artifact(_) => "artifact",
            Self::Adt { .. } => "adt",
            Self::Typed(value, _) => value.type_name(),
        }
    }
}
