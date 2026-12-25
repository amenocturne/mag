use crate::checked::{FieldTypes, TypeDecl, TypeDeclBody};
use crate::env::Env;
use crate::error::MagError;
use crate::json::json_object;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MagType {
    Artifact,
    JsonValue,
    TypeDescriptor,
    TypeSchema,
    SemanticTypeId,
    PackedValue,
    HostInputs,
    Never,
    Unit,
    Bool,
    Int,
    Float,
    String,
    Var(String),
    Named(String, Vec<MagType>),
    TypeTag(Box<MagType>),
    List(Box<MagType>),
    Set(Box<MagType>),
    EmptyList,
    Map(Box<MagType>, Box<MagType>),
    Product(Vec<MagType>),
    Function(Vec<MagType>, Box<MagType>),
}

/// How the name of a variable starts that stands for a type nothing says. No type
/// parameter of a program has such a name.
pub(crate) const UNKNOWN_PREFIX: char = '?';

/// The type parameter that a variable made up for one use of its function stands
/// for, or that an unknown one stood for: `\0use5.0.T.`.
pub(crate) fn declared_parameter(variable: &str) -> Option<&str> {
    let variable = variable.strip_prefix(['\0', UNKNOWN_PREFIX])?;
    let mut parts = variable.strip_prefix("use")?.splitn(3, '.');
    parts.nth(2)?.strip_suffix(['.', UNKNOWN_PREFIX])
}

/// A variable in the text of an error, with `_` for what nothing says.
fn written_variable(name: &str) -> &str {
    let is_unknown = name.starts_with(UNKNOWN_PREFIX) || name.ends_with(UNKNOWN_PREFIX);
    match declared_parameter(name) {
        Some(parameter) if !is_unknown => parameter,
        None if !name.starts_with('\0') && !is_unknown => name,
        _ => "_",
    }
}

impl MagType {
    /// The types that this one is directly made of.
    fn parts(&self) -> impl Iterator<Item = &MagType> {
        let (many, one, other): (&[MagType], Option<&MagType>, Option<&MagType>) = match self {
            Self::Named(_, items) | Self::Product(items) => (items, None, None),
            Self::Function(params, result) => (params, Some(result), None),
            Self::Map(key, value) => (&[], Some(key), Some(value)),
            Self::List(item) | Self::Set(item) | Self::TypeTag(item) => (&[], Some(item), None),
            _ => (&[], None, None),
        };
        many.iter().chain(one).chain(other)
    }

    /// Whether this type or one inside it passes `test`.
    pub(crate) fn any(&self, test: &impl Fn(&MagType) -> bool) -> bool {
        test(self) || self.parts().any(|part| part.any(test))
    }

    pub(crate) fn collect_variables(&self, variables: &mut HashSet<String>) {
        if let Self::Var(name) = self {
            variables.insert(name.clone());
        }
        for part in self.parts() {
            part.collect_variables(variables);
        }
    }

    /// The type with each variable replaced by what `replace` has for its name.
    pub(crate) fn replace_variables(
        &self,
        replace: &mut impl FnMut(&str) -> Option<MagType>,
    ) -> MagType {
        let mut boxed = |ty: &MagType| Box::new(ty.replace_variables(replace));
        match self {
            Self::List(item) => Self::List(boxed(item)),
            Self::Set(item) => Self::Set(boxed(item)),
            Self::TypeTag(item) => Self::TypeTag(boxed(item)),
            Self::Map(key, value) => Self::Map(boxed(key), boxed(value)),
            Self::Var(name) => replace(name).unwrap_or_else(|| self.clone()),
            Self::Named(name, items) => {
                Self::Named(name.clone(), replace_all_variables(items, replace))
            }
            Self::Product(items) => Self::Product(replace_all_variables(items, replace)),
            Self::Function(params, result) => {
                let params = replace_all_variables(params, replace);
                Self::Function(params, Box::new(result.replace_variables(replace)))
            }
            _ => self.clone(),
        }
    }

    pub(crate) fn substitute(&self, substitution: &HashMap<String, MagType>) -> MagType {
        self.replace_variables(&mut |name| substitution.get(name).cloned())
    }
}

fn replace_all_variables(
    types: &[MagType],
    replace: &mut impl FnMut(&str) -> Option<MagType>,
) -> Vec<MagType> {
    types
        .iter()
        .map(|ty| ty.replace_variables(replace))
        .collect()
}

/// The single runtime-safe semantic type representation. Unlike `MagType`,
/// this cannot contain inference variables, placeholders, or executable types.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConcreteType {
    JsonValue,
    Unit,
    Bool,
    Int,
    Float,
    String,
    Named {
        name: String,
        arguments: Vec<ConcreteType>,
        body: ConcreteNamedBody,
    },
    Adt {
        name: String,
        arguments: Vec<ConcreteType>,
        constructors: Vec<ConcreteConstructor>,
    },
    List {
        item: Box<ConcreteType>,
    },
    Set {
        item: Box<ConcreteType>,
    },
    Map {
        key: Box<ConcreteType>,
        value: Box<ConcreteType>,
    },
    Product {
        items: Vec<ConcreteType>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConcreteNamedBody {
    Fields {
        fields: BTreeMap<String, ConcreteType>,
    },
    Alias {
        ty: Box<ConcreteType>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ConcreteConstructor {
    pub name: String,
    pub payload: ConcreteType,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SemanticTypeId(String);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SemanticConstructorId(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputAssignmentError {
    IncompleteCoverage,
    AmbiguousCoverage,
}

impl fmt::Display for InputAssignmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompleteCoverage => {
                write!(f, "incoming edge types do not completely cover the input")
            }
            Self::AmbiguousCoverage => {
                write!(
                    f,
                    "incoming edge types ambiguously cover distinct input positions"
                )
            }
        }
    }
}

impl SemanticTypeId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl SemanticConstructorId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SemanticTypeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl ConcreteType {
    pub(crate) fn resolve(env: &Env, ty: &MagType) -> Result<Self, MagError> {
        env.profile_counters(|counters| {
            counters.concrete_type_resolution_requests += 1;
        });
        resolve(env, ty, None)
    }

    /// The types that this one is directly made of: type arguments first, then
    /// what the declaration says.
    pub(crate) fn parts(&self) -> Vec<&ConcreteType> {
        match self {
            Self::Named {
                arguments, body, ..
            } => match body {
                ConcreteNamedBody::Fields { fields } => {
                    arguments.iter().chain(fields.values()).collect()
                }
                ConcreteNamedBody::Alias { ty } => arguments.iter().chain([ty.as_ref()]).collect(),
            },
            Self::Adt {
                arguments,
                constructors,
                ..
            } => {
                let payloads = constructors.iter().map(|constructor| &constructor.payload);
                arguments.iter().chain(payloads).collect()
            }
            Self::List { item } | Self::Set { item } => vec![item],
            Self::Map { key, value } => vec![key, value],
            Self::Product { items } => items.iter().collect(),
            Self::JsonValue | Self::Unit | Self::Bool | Self::Int | Self::Float | Self::String => {
                vec![]
            }
        }
    }

    pub fn to_mag_type(&self) -> MagType {
        match self {
            Self::JsonValue => MagType::JsonValue,
            Self::Unit => MagType::Unit,
            Self::Bool => MagType::Bool,
            Self::Int => MagType::Int,
            Self::Float => MagType::Float,
            Self::String => MagType::String,
            Self::Named {
                name, arguments, ..
            }
            | Self::Adt {
                name, arguments, ..
            } => MagType::Named(
                name.clone(),
                arguments.iter().map(Self::to_mag_type).collect(),
            ),
            Self::List { item } => MagType::List(Box::new(item.to_mag_type())),
            Self::Set { item } => MagType::Set(Box::new(item.to_mag_type())),
            Self::Map { key, value } => {
                MagType::Map(Box::new(key.to_mag_type()), Box::new(value.to_mag_type()))
            }
            Self::Product { items } => {
                MagType::Product(items.iter().map(Self::to_mag_type).collect())
            }
        }
    }

    pub fn stable_id(&self) -> SemanticTypeId {
        // Keep the established bytes for descriptors expressible before the v2
        // algebra; only identities using new forms enter the namespaced format.
        let identity = legacy_identity_json(self).unwrap_or_else(|| {
            let descriptor = crate::json::concrete_type_to_json(self)
                .unwrap_or_else(|_| unreachable!("ConcreteType serialization is infallible"));
            json_object([
                ("domain", "mag.type.v2".into()),
                ("version", 2.into()),
                ("descriptor", descriptor),
            ])
        });
        let bytes = serde_json::to_vec(&identity)
            .unwrap_or_else(|_| unreachable!("semantic descriptor serialization is infallible"));
        SemanticTypeId(format!("sha256:{:x}", Sha256::digest(bytes)))
    }

    pub fn constructor_id(&self, name: &str) -> Result<SemanticConstructorId, MagError> {
        let Self::Adt { constructors, .. } = self else {
            return Err(MagError::Type(
                "constructor identity requires an ADT owner".into(),
            ));
        };
        if !constructors
            .iter()
            .any(|constructor| constructor.name == name)
        {
            return Err(MagError::Type(format!(
                "constructor {name} is not a member of this ADT"
            )));
        }
        let bytes = serde_json::to_vec(&serde_json::json!({
            "domain": "mag.constructor.v2",
            "owner": self.stable_id().as_str(),
            "name": name,
        }))
        .unwrap_or_else(|_| unreachable!("constructor identity serialization is infallible"));
        Ok(SemanticConstructorId(format!(
            "sha256:{:x}",
            Sha256::digest(bytes)
        )))
    }

    pub fn declarations(&self) -> Result<BTreeMap<String, ConcreteType>, MagError> {
        let mut declarations = BTreeMap::new();
        self.collect_declarations(&mut declarations)?;
        Ok(declarations)
    }

    fn collect_declarations(
        &self,
        declarations: &mut BTreeMap<String, ConcreteType>,
    ) -> Result<(), MagError> {
        let id = self.stable_id().to_string();
        if let Some(existing) = declarations.get(&id) {
            if existing != self {
                return Err(MagError::Type(format!(
                    "semantic type identity collision at {id}"
                )));
            }
            return Ok(());
        }
        declarations.insert(id, self.clone());
        for part in self.parts() {
            part.collect_declarations(declarations)?;
        }
        Ok(())
    }

    pub fn accepts(&self, actual: &Self) -> bool {
        if self == actual {
            return true;
        }
        match (self, actual) {
            (Self::List { item: expected }, Self::List { item: actual })
            | (Self::Set { item: expected }, Self::Set { item: actual }) => {
                expected.accepts(actual)
            }
            (
                Self::Map {
                    key: expected_key,
                    value: expected_value,
                },
                Self::Map {
                    key: actual_key,
                    value: actual_value,
                },
            ) => expected_key.accepts(actual_key) && expected_value.accepts(actual_value),
            (Self::Product { items: expected }, Self::Product { items: actual })
                if expected.len() == actual.len() =>
            {
                expected
                    .iter()
                    .zip(actual)
                    .all(|(expected, actual)| expected.accepts(actual))
            }
            _ => false,
        }
    }

    /// Compatibility for one graph edge. A product consumer may receive the
    /// complete tuple or one source statically assigned to a component
    /// occurrence. A sum source may route the alternatives accepted by this
    /// destination; exhaustive handling of every source arm is checked across
    /// all outgoing edges separately.
    pub fn accepts_edge_source(&self, actual: &Self) -> bool {
        self.accepts(actual)
            || matches!(self, Self::Product { items } if items.iter().any(|item| item.accepts_edge_source(actual)))
    }

    /// Whether incoming edge types completely supply this input. Ordinary
    /// inputs need no aggregate coverage check. Product inputs accept either
    /// one whole-product edge or one compatible edge per ordered occurrence.
    ///
    /// Retaining the successful occurrence assignment is a lowering concern;
    /// this predicate owns only the compatibility-backed coverage decision.
    pub fn input_is_covered_by(&self, sources: &[Self]) -> bool {
        self.assign_input_sources(sources).is_ok()
    }

    /// Assign every component edge to one ordered product occurrence. `None`
    /// identifies a whole-value edge; `Some(position)` identifies a component
    /// queue. Equal repeated components are assigned by source order, while
    /// more than one assignment across distinct component descriptors is an
    /// ambiguity.
    pub fn assign_input_sources(
        &self,
        sources: &[Self],
    ) -> Result<Vec<Option<usize>>, InputAssignmentError> {
        if sources.is_empty() {
            return Err(InputAssignmentError::IncompleteCoverage);
        }
        let Self::Product { items } = self else {
            return sources
                .iter()
                .all(|source| self.accepts_edge_source(source))
                .then(|| vec![None; sources.len()])
                .ok_or(InputAssignmentError::IncompleteCoverage);
        };

        let mut result = vec![None; sources.len()];
        let component_sources = sources
            .iter()
            .enumerate()
            .filter(|(_, source)| !self.accepts(source))
            .collect::<Vec<_>>();
        if component_sources.is_empty() {
            return sources
                .iter()
                .all(|source| self.accepts(source))
                .then_some(result)
                .ok_or(InputAssignmentError::IncompleteCoverage);
        }
        if component_sources.len() != items.len() {
            return Err(InputAssignmentError::IncompleteCoverage);
        }

        let mut capacities = BTreeMap::<ConcreteType, usize>::new();
        for item in items {
            *capacities.entry(item.clone()).or_default() += 1;
        }
        let mut semantic_assignments = BTreeSet::new();
        collect_component_assignments(
            &component_sources,
            0,
            &mut capacities,
            &mut Vec::new(),
            &mut semantic_assignments,
        );
        let mut assignments = semantic_assignments.into_iter();
        let assignment = assignments
            .next()
            .ok_or(InputAssignmentError::IncompleteCoverage)?;
        if assignments.next().is_some() {
            return Err(InputAssignmentError::AmbiguousCoverage);
        }

        let mut positions = BTreeMap::<ConcreteType, VecDeque<usize>>::new();
        for (position, item) in items.iter().enumerate() {
            positions
                .entry(item.clone())
                .or_default()
                .push_back(position);
        }
        for ((source_index, _), component) in component_sources.into_iter().zip(assignment) {
            result[source_index] = positions
                .get_mut(&component)
                .and_then(VecDeque::pop_front)
                .map(Some)
                .ok_or(InputAssignmentError::IncompleteCoverage)?;
        }
        Ok(result)
    }

    pub fn output_is_covered_by(&self, handlers: &[Self]) -> bool {
        handlers
            .iter()
            .any(|handler| handler.accepts_edge_source(self))
    }
}

fn legacy_identity_json(ty: &ConcreteType) -> Option<serde_json::Value> {
    let primitive = |kind: &str| json_object([("kind", kind.to_owned().into())]);
    Some(match ty {
        ConcreteType::JsonValue => primitive("json_value"),
        ConcreteType::Unit => primitive("unit"),
        ConcreteType::Bool => primitive("bool"),
        ConcreteType::Int => primitive("int"),
        ConcreteType::Float => primitive("float"),
        ConcreteType::String => primitive("string"),
        ConcreteType::Named {
            name,
            arguments,
            body,
        } => {
            let arguments = arguments
                .iter()
                .map(legacy_identity_json)
                .collect::<Option<Vec<_>>>()?;
            let body = match body {
                ConcreteNamedBody::Fields { fields } => json_object([
                    ("kind", "record".into()),
                    (
                        "fields",
                        serde_json::Value::Object(
                            fields
                                .iter()
                                .map(|(name, ty)| Some((name.clone(), legacy_identity_json(ty)?)))
                                .collect::<Option<_>>()?,
                        ),
                    ),
                ]),
                ConcreteNamedBody::Alias { ty } => legacy_identity_json(ty)?,
            };
            json_object([
                ("kind", "named".into()),
                ("name", name.clone().into()),
                ("arguments", serde_json::Value::Array(arguments)),
                ("body", body),
            ])
        }
        ConcreteType::Adt { .. } | ConcreteType::Set { .. } => return None,
        ConcreteType::List { item } => json_object([
            ("kind", "list".into()),
            ("item", legacy_identity_json(item)?),
        ]),
        ConcreteType::Map { key, value } => json_object([
            ("kind", "map".into()),
            ("key", legacy_identity_json(key)?),
            ("value", legacy_identity_json(value)?),
        ]),
        ConcreteType::Product { items } => json_object([
            ("kind", "product".into()),
            (
                "items",
                serde_json::Value::Array(
                    items
                        .iter()
                        .map(legacy_identity_json)
                        .collect::<Option<_>>()?,
                ),
            ),
        ]),
    })
}

fn collect_component_assignments(
    sources: &[(usize, &ConcreteType)],
    source_index: usize,
    capacities: &mut BTreeMap<ConcreteType, usize>,
    current: &mut Vec<ConcreteType>,
    assignments: &mut BTreeSet<Vec<ConcreteType>>,
) {
    if assignments.len() > 1 {
        return;
    }
    let Some((_, source)) = sources.get(source_index) else {
        assignments.insert(current.clone());
        return;
    };
    let candidates = capacities
        .iter()
        .filter(|(component, remaining)| **remaining > 0 && component.accepts(source))
        .map(|(component, _)| component.clone())
        .collect::<Vec<_>>();
    for component in candidates {
        let Some(remaining) = capacities.get_mut(&component) else {
            continue;
        };
        *remaining -= 1;
        current.push(component.clone());
        collect_component_assignments(sources, source_index + 1, capacities, current, assignments);
        current.pop();
        if let Some(remaining) = capacities.get_mut(&component) {
            *remaining += 1;
        }
    }
}

/// The declaration of a nominal type whose body is being resolved, and those around it.
struct Resolving<'a> {
    declaration: &'a TypeDecl,
    arguments: &'a [ConcreteType],
    outer: Option<&'a Resolving<'a>>,
}

impl Resolving<'_> {
    fn is_same(&self, declaration: &TypeDecl, arguments: &[ConcreteType]) -> bool {
        self.declaration.name == declaration.name && self.arguments == arguments
    }

    /// What a type parameter of the declaration stands for.
    fn argument(&self, parameter: &str) -> Option<&ConcreteType> {
        let parameters = &self.declaration.params;
        let index = parameters.iter().rposition(|name| name == parameter)?;
        self.arguments.get(index)
    }
}

fn resolve(
    env: &Env,
    ty: &MagType,
    within: Option<&Resolving<'_>>,
) -> Result<ConcreteType, MagError> {
    let part = |ty: &MagType| resolve(env, ty, within);
    let parts = |types: &[MagType]| types.iter().map(part).collect::<Result<Vec<_>, _>>();
    Ok(match ty {
        MagType::JsonValue => ConcreteType::JsonValue,
        MagType::Unit => ConcreteType::Unit,
        MagType::Bool => ConcreteType::Bool,
        MagType::Int => ConcreteType::Int,
        MagType::Float => ConcreteType::Float,
        MagType::String => ConcreteType::String,
        MagType::List(item) => ConcreteType::List {
            item: Box::new(part(item)?),
        },
        MagType::Set(item) => ConcreteType::Set {
            item: Box::new(part(item)?),
        },
        MagType::Map(key, value) => ConcreteType::Map {
            key: Box::new(part(key)?),
            value: Box::new(part(value)?),
        },
        // Products deliberately retain authored arity, repetition, order,
        // and every nested Product node.
        MagType::Product(items) => ConcreteType::Product {
            items: parts(items)?,
        },
        MagType::Named(name, args) => {
            let decl = env
                .type_decl(name)
                .ok_or_else(|| MagError::Type(format!("unknown nominal type {name}")))?;
            if decl.params.len() != args.len() {
                return Err(MagError::Type(format!(
                    "{name} expects {} type arguments, got {}",
                    decl.params.len(),
                    args.len()
                )));
            }
            let arguments = parts(args)?;
            let mut around = within;
            while let Some(resolving) = around {
                if resolving.is_same(&decl, &arguments) {
                    return Err(MagError::Type(format!(
                        "recursive semantic type {name} is unsupported"
                    )));
                }
                around = resolving.outer;
            }
            let resolving = Resolving {
                declaration: &decl,
                arguments: &arguments,
                outer: within,
            };
            let inside = |ty: &MagType| resolve(env, ty, Some(&resolving));
            let body = match &decl.body {
                TypeDeclBody::Fields(FieldTypes { types: fields, .. }) => {
                    ConcreteNamedBody::Fields {
                        fields: fields
                            .iter()
                            .map(|(field, ty)| Ok((field.clone(), inside(ty)?)))
                            .collect::<Result<_, MagError>>()?,
                    }
                }
                TypeDeclBody::TransparentAlias(body) => return inside(body),
                TypeDeclBody::Alias(body) => ConcreteNamedBody::Alias {
                    ty: Box::new(inside(body)?),
                },
                TypeDeclBody::Adt(constructors) => {
                    let mut constructors = constructors.iter().collect::<Vec<_>>();
                    constructors.sort_by_key(|constructor| &constructor.id.name);
                    let constructors = constructors
                        .into_iter()
                        .map(|constructor| {
                            Ok(ConcreteConstructor {
                                name: constructor.id.name.clone(),
                                payload: inside(&constructor.payload)?,
                            })
                        })
                        .collect::<Result<Vec<_>, MagError>>()?;
                    return Ok(ConcreteType::Adt {
                        name: name.clone(),
                        arguments,
                        constructors,
                    });
                }
                TypeDeclBody::Native => {
                    return Err(MagError::Type(format!(
                        "native type {} did not lower to its concrete representation",
                        decl.name
                    )))
                }
            };
            ConcreteType::Named {
                name: name.clone(),
                arguments,
                body,
            }
        }
        MagType::Var(name) => match within.and_then(|resolving| resolving.argument(name)) {
            Some(argument) => argument.clone(),
            None => {
                return Err(MagError::OpenType {
                    variable: name.clone(),
                    within: String::new(),
                })
            }
        },
        MagType::EmptyList => {
            return Err(MagError::Type(
                "untyped empty-list placeholder cannot enter a concrete descriptor".into(),
            ))
        }
        MagType::Artifact => return unsupported("Artifact"),
        MagType::TypeDescriptor => return unsupported("TypeDescriptor"),
        MagType::TypeSchema => return unsupported("TypeSchema"),
        MagType::SemanticTypeId => return unsupported("SemanticTypeId"),
        MagType::PackedValue => return unsupported("PackedValue"),
        MagType::HostInputs => return unsupported("HostInputs"),
        MagType::Never => return unsupported("Never"),
        MagType::TypeTag(_) => return unsupported("TypeTag"),
        MagType::Function(_, _) => return unsupported("Fn"),
    })
}

fn unsupported<T>(name: &str) -> Result<T, MagError> {
    Err(MagError::Type(format!(
        "{name} cannot enter a concrete semantic descriptor"
    )))
}

impl fmt::Display for MagType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Artifact => write!(f, "Artifact"),
            Self::JsonValue => write!(f, "JsonValue"),
            Self::TypeDescriptor => write!(f, "TypeDescriptor"),
            Self::TypeSchema => write!(f, "TypeSchema"),
            Self::SemanticTypeId => write!(f, "SemanticTypeId"),
            Self::PackedValue => write!(f, "PackedValue"),
            Self::HostInputs => write!(f, "HostInputs"),
            Self::Never => write!(f, "Never"),
            Self::Unit => write!(f, "Unit"),
            Self::Bool => write!(f, "Bool"),
            Self::Int => write!(f, "Int"),
            Self::Float => write!(f, "Float"),
            Self::String => write!(f, "String"),
            Self::Var(name) => write!(f, "{}", written_variable(name)),
            Self::Named(name, args) if args.is_empty() => write!(f, "{name}"),
            Self::Named(name, args) => write!(f, "({name} {})", join(args)),
            Self::TypeTag(ty) => write!(f, "(TypeTag {ty})"),
            Self::List(item) => write!(f, "(List {item})"),
            Self::Set(item) => write!(f, "(Set {item})"),
            Self::EmptyList => write!(f, "(List _)"),
            Self::Map(key, value) => write!(f, "(Map {key} {value})"),
            Self::Product(types) => write!(
                f,
                "({})",
                types
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" + ")
            ),
            Self::Function(params, result) => {
                let mut parts = params.iter().map(ToString::to_string).collect::<Vec<_>>();
                parts.push(result.to_string());
                write!(f, "(Fn {})", parts.join(" "))
            }
        }
    }
}

fn join(types: &[MagType]) -> String {
    types
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests;
