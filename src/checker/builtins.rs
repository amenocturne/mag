//! The builtin functions: their names, types and calls.

use super::compatible::{common_type, compatible_static, compatible_with_bindable, settle};
use super::equality::require_equality_admissible;
use super::function::resulting_lambda;
use super::messages::written_type;
use super::names::CheckedScope;
use super::records::{field_type, named_field_types};
use super::resolve::resolve_type;
use super::variables::{inference_variables, leaves_type_open, substitute_fully};
use super::{checked, compile_expr};
use crate::authored::Expr;
use crate::checked::{BindingId, CheckedExpr, CheckedExprKind, Value};
use crate::env::Env;
use crate::error::MagError;
use crate::syntax::parse_type;
use crate::types::MagType;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

/// Every builtin function with the types it can be called with, one in a line. The
/// letters stand for any type, and `Never` is the type of a call that does not return.
/// `str` takes any number of arguments.
const BUILTINS: &str = "
__map_empty: fn(TypeTag<K>) -> Map<K, V>
__map_empty: fn(TypeTag<K>, TypeTag<V>) -> Map<K, V>
__map_insert: fn(Map<K, V>, K, V) -> Map<K, V>
__map_put: fn(Map<K, V>, K, V) -> Map<K, V>
__map_get: fn(Map<K, V>, K) -> V
__map_get_or: fn(Map<K, V>, K, V) -> V
__map_contains: fn(Map<K, V>, K) -> Bool
__map_count: fn(Map<K, V>) -> Int
__map_union_left: fn(Map<K, V>, Map<K, V>) -> Map<K, V>
__set_empty: fn(TypeTag<T>) -> Set<T>
__set_insert: fn(Set<T>, T) -> Set<T>
__set_contains: fn(Set<T>, T) -> Bool
__set_count: fn(Set<T>) -> Int

map: fn(fn(T) -> U, List<T>) -> List<U>
indexed_map: fn(fn(Int, T) -> U, List<T>) -> List<U>
flat_map: fn(fn(T) -> List<U>, List<T>) -> List<U>
filter: fn(fn(T) -> Bool, List<T>) -> List<T>
fold: fn(fn(S, T) -> S, S, List<T>) -> S
group_by: fn(fn(T) -> String, List<T>) -> Map<String, List<T>>
sort_by: fn(fn(T) -> String, List<T>) -> List<T>
first: fn(List<T>) -> T
remove_at: fn(List<T>, Int) -> List<T>
concat: fn(List<T>, List<T>) -> List<T>
concat: fn(String, String) -> String
count: fn(List<T>) -> Int
count: fn(String) -> Int

get: fn(JsonValue, String) -> JsonValue
assoc: fn(T, String, U) -> T
keys: fn(T) -> List<String>

=: fn(T, T) -> Bool
same_origin: fn(T, T) -> Bool
or: fn(T, T) -> T
not: fn(Bool) -> Bool
int_mul: fn(Int, Int) -> Int
int_gt: fn(Int, Int) -> Bool
str: fn(T) -> String
strip_margin: fn(String) -> String
replace: fn(String, String, String) -> String
canonical: fn(T) -> String
function_name: fn(fn(T) -> U) -> String

fail: fn(T) -> Never
artifact: fn(T) -> Artifact
read: fn(String) -> String
read: fn(String, T) -> String
read_json: fn(String) -> JsonValue
host_input: fn(String, TypeTag<T>) -> T

type_evidence: fn(TypeTag<T>) -> TypeDescriptor
type_schema: fn(TypeTag<T>) -> TypeSchema
type_id: fn(TypeDescriptor) -> SemanticTypeId
__type_shape: fn(TypeDescriptor, fn(String, TypeDescriptor) -> T, fn(String) -> U, fn(String, List<TypeDescriptor>, List<T>) -> U, fn(String, List<TypeDescriptor>, TypeDescriptor) -> U, fn(String, List<TypeDescriptor>, List<T>) -> U, fn(TypeDescriptor) -> U, fn(TypeDescriptor) -> U, fn(TypeDescriptor, TypeDescriptor) -> U, fn(List<TypeDescriptor>) -> U) -> U
__case_type: fn(TypeDescriptor, String) -> TypeDescriptor
list_type: fn(TypeDescriptor) -> TypeDescriptor
value_type_id: fn(T, TypeTag<T>) -> SemanticTypeId
value_type_id: fn(T, TypeDescriptor) -> SemanticTypeId
value_type_evidence: fn(T, TypeDescriptor) -> TypeDescriptor
conforms: fn(T, TypeDescriptor) -> Bool
descriptor_schema: fn(TypeDescriptor) -> TypeSchema
descriptor_accepts_value: fn(TypeDescriptor, TypeDescriptor) -> Bool
descriptor_input_covered_by: fn(TypeDescriptor, List<TypeDescriptor>) -> Bool
descriptor_input_assignments: fn(TypeDescriptor, List<TypeDescriptor>) -> List<Int>
descriptor_output_covered_by: fn(TypeDescriptor, List<TypeDescriptor>) -> Bool
descriptor_table: fn(List<TypeDescriptor>) -> Map<String, TypeDescriptor>

pack: fn(T) -> PackedValue
packed_empty_record: fn(PackedValue) -> Bool
packed_path_strings: fn(PackedValue, List<String>, Bool) -> List<String>
packed_record_has_only_key: fn(PackedValue, String) -> Bool
packed_record_has_only_keys: fn(PackedValue, List<String>) -> Bool
packed_field_conforms: fn(PackedValue, String, TypeDescriptor) -> Bool
";

fn builtins() -> impl Iterator<Item = (&'static str, &'static str)> {
    BUILTINS.lines().filter_map(|line| line.split_once(": "))
}

pub(crate) fn builtin_names() -> BTreeSet<&'static str> {
    builtins().map(|(name, _)| name).collect()
}

/// The types of a builtin, with inference variables for the letters.
pub(crate) fn builtin_types(name: &str) -> &'static [MagType] {
    static TYPES: LazyLock<HashMap<&str, Vec<MagType>>> = LazyLock::new(|| {
        let env = Env::new();
        let variables = ["K", "V", "S", "T", "U", "Never"].map(str::to_owned).into();
        let mut types = HashMap::<_, Vec<_>>::new();
        for (name, text) in builtins() {
            let ty = parse_type(text).and_then(|ty| resolve_type(&env, &ty, &variables));
            let ty = ty.unwrap_or_else(|error| unreachable!("the type {text}: {error}"));
            let ty = ty.replace_variables(&mut |name| {
                Some(match name {
                    "Never" => MagType::Never,
                    name => MagType::Var(format!("\0builtin.{name}")),
                })
            });
            types.entry(name).or_default().push(ty);
        }
        types
    });
    TYPES.get(name).map_or(&[], Vec::as_slice)
}

/// The result type of a builtin call, from the types of its arguments. A builtin
/// whose parameters are not all of a fixed type has a rule of its own here; the
/// others follow [`BUILTINS`].
pub(super) fn infer_builtin<E: From<MagError>>(
    env: &Env,
    name: &str,
    args: &[Expr],
    argument: impl Fn(usize) -> Result<MagType, E>,
) -> Result<MagType, E> {
    let exact = |expected| {
        if args.len() == expected {
            Ok(())
        } else {
            Err(MagError::Type(format!(
                "{name} expects {expected} arguments, got {}",
                args.len()
            )))
        }
    };
    let one_or_two = || {
        if matches!(args.len(), 1 | 2) {
            Ok(())
        } else {
            Err(MagError::Type(format!(
                "{name} expects 1-2 arguments, got {}",
                args.len()
            )))
        }
    };
    let fits = |actual: &MagType, expected: &MagType| {
        compatible_static(env, actual, expected, &mut HashMap::new()).map_err(MagError::Type)
    };
    let expects = |what: &str, actual: &MagType| {
        MagError::Type(format!("{name} expects {what}, got {actual}"))
    };
    let tagged = |what: &str, actual| match actual {
        MagType::TypeTag(ty) => Ok(*ty),
        actual => Err(expects(what, &actual)),
    };
    let map_of = |actual| {
        let MagType::Map(key, value) = actual else {
            return Err(expects("Map", &actual));
        };
        require_equality_admissible(env, &key)?;
        Ok((key, value))
    };
    let set_of = |actual| {
        let MagType::Set(item) = actual else {
            return Err(expects("Set", &actual));
        };
        require_equality_admissible(env, &item)?;
        Ok(item)
    };
    let list_of = |actual| match actual {
        MagType::List(item) => Ok(*item),
        _ => Err(MagError::Type(format!("{name} expects List"))),
    };
    let callback_of = |callback, given: &[&MagType]| {
        let MagType::Function(params, result) = callback else {
            return Err(MagError::Type(format!("{name} expects function")));
        };
        if params.len() != given.len() {
            return Err(MagError::Type(format!(
                "{name} callback expects {} parameter{}",
                given.len(),
                if given.len() == 1 { "" } else { "s" }
            )));
        }
        for (given, parameter) in given.iter().zip(&params) {
            fits(given, parameter)?;
        }
        Ok((params, *result))
    };
    match name {
        "__map_empty" => {
            one_or_two()?;
            let key = tagged("TypeTag keys", argument(0)?)?;
            require_equality_admissible(env, &key)?;
            let value = if args.len() == 2 {
                tagged("TypeTag values", argument(1)?)?
            } else {
                MagType::Var("\0builtin.value".into())
            };
            Ok(MagType::Map(Box::new(key), Box::new(value)))
        }
        "__map_get" | "__map_contains" => {
            exact(2)?;
            let (key, value) = map_of(argument(0)?)?;
            fits(&argument(1)?, &key)?;
            Ok(if name == "__map_get" {
                *value
            } else {
                MagType::Bool
            })
        }
        "__map_insert" | "__map_put" | "__map_get_or" => {
            exact(3)?;
            let (key, value) = map_of(argument(0)?)?;
            fits(&argument(1)?, &key)?;
            fits(&argument(2)?, &value)?;
            Ok(if name == "__map_get_or" {
                *value
            } else {
                MagType::Map(key, value)
            })
        }
        "__map_union_left" => {
            exact(2)?;
            let left = argument(0)?;
            fits(&argument(1)?, &left)?;
            let (key, value) = map_of(left)?;
            Ok(MagType::Map(key, value))
        }
        "__map_count" => {
            exact(1)?;
            map_of(argument(0)?)?;
            Ok(MagType::Int)
        }
        "__set_empty" => {
            exact(1)?;
            let item = tagged("TypeTag", argument(0)?)?;
            require_equality_admissible(env, &item)?;
            Ok(MagType::Set(Box::new(item)))
        }
        "__set_insert" | "__set_contains" => {
            exact(2)?;
            let item = set_of(argument(0)?)?;
            fits(&argument(1)?, &item)?;
            Ok(if name == "__set_insert" {
                MagType::Set(item)
            } else {
                MagType::Bool
            })
        }
        "__set_count" => {
            exact(1)?;
            set_of(argument(0)?)?;
            Ok(MagType::Int)
        }
        "get" => {
            exact(2)?;
            let target = argument(0)?;
            if target != MagType::JsonValue {
                let hint = match (named_field_types(env, &target), &args[1]) {
                    (Some(_), Expr::Str(field)) => format!("; write value.{field}"),
                    (Some(_), _) => "; write value.field".into(),
                    (None, _) => String::new(),
                };
                return Err(MagError::Type(format!(
                    "get reads a key of a JSON value, got {}{hint}",
                    written_type(&target)
                ))
                .into());
            }
            fits(&argument(1)?, &MagType::String)?;
            Ok(MagType::JsonValue)
        }
        "assoc" => {
            exact(3)?;
            let target = argument(0)?;
            if matches!(target, MagType::Map(_, _)) {
                return Err(MagError::Type("assoc expects a record".into()).into());
            }
            fits(&argument(1)?, &MagType::String)?;
            let key = match &args[1] {
                Expr::Str(key) => Some(key.as_str()),
                _ => None,
            };
            let expected = field_type(env, &target, key)
                .ok_or_else(|| MagError::Type(format!("cannot assoc {key:?} into {target}")))?;
            fits(&argument(2)?, &expected)?;
            Ok(target)
        }
        "count" => {
            exact(1)?;
            let actual = argument(0)?;
            if matches!(actual, MagType::List(_) | MagType::String)
                || named_field_types(env, &actual).is_some()
            {
                Ok(MagType::Int)
            } else {
                Err(expects("a collection", &actual).into())
            }
        }
        "keys" => {
            exact(1)?;
            let actual = argument(0)?;
            // A JSON value may be an object; its keys are checked when the
            // program runs, like every other use of JSON data.
            if named_field_types(env, &actual).is_some() || actual == MagType::JsonValue {
                Ok(MagType::List(Box::new(MagType::String)))
            } else {
                Err(expects("a named value", &actual).into())
            }
        }
        "same_origin" => {
            exact(2)?;
            let left = argument(0)?;
            fits(&argument(1)?, &left)?;
            if !matches!(left, MagType::Var(_)) && named_field_types(env, &left).is_none() {
                return Err(expects("a record", &left).into());
            }
            Ok(MagType::Bool)
        }
        "=" => {
            exact(2)?;
            let left = argument(0)?;
            let right = argument(1)?;
            fits(&left, &right)?;
            require_equality_admissible(env, &left)?;
            require_equality_admissible(env, &right)?;
            Ok(MagType::Bool)
        }
        "or" => {
            exact(2)?;
            let left = argument(0)?;
            let right = argument(1)?;
            fits(&left, &right).map_err(|_| {
                MagError::Type(format!(
                    "or operands must return one compatible type, got {left} and {right}"
                ))
            })?;
            Ok(right)
        }
        "concat" => {
            exact(2)?;
            let left = argument(0)?;
            fits(&left, &argument(1)?)?;
            Ok(left)
        }
        "host_input" => {
            exact(2)?;
            fits(&argument(0)?, &MagType::String)?;
            Ok(tagged("TypeTag", argument(1)?)?)
        }
        "type_evidence" => {
            exact(1)?;
            tagged("TypeTag", argument(0)?)?;
            Ok(MagType::TypeDescriptor)
        }
        "type_schema" => {
            exact(1)?;
            tagged("TypeTag", argument(0)?)?;
            Ok(MagType::TypeSchema)
        }
        "value_type_id" => {
            exact(2)?;
            let actual = argument(0)?;
            match argument(1)? {
                MagType::TypeTag(expected) => fits(&expected, &actual)?,
                MagType::TypeDescriptor => {}
                _ => {
                    return Err(MagError::Type(
                        "value_type_id expects TypeTag or TypeDescriptor evidence".into(),
                    )
                    .into())
                }
            }
            Ok(MagType::SemanticTypeId)
        }
        "str" => Ok(MagType::String),
        // Its argument can be data that has no type outside of an artifact.
        "artifact" => {
            exact(1)?;
            Ok(MagType::Artifact)
        }
        "function_name" => {
            exact(1)?;
            match argument(0)? {
                MagType::Function(_, _) => Ok(MagType::String),
                actual => Err(expects("a function", &actual).into()),
            }
        }
        "read" => {
            one_or_two()?;
            fits(&argument(0)?, &MagType::String)?;
            if args.len() == 2 {
                argument(1)?;
            }
            Ok(MagType::String)
        }
        "remove_at" => {
            exact(2)?;
            let collection = argument(0)?;
            fits(&argument(1)?, &MagType::Int)?;
            match collection {
                MagType::List(_) => Ok(collection),
                actual => Err(expects("List", &actual).into()),
            }
        }
        "first" => {
            exact(1)?;
            match argument(0)? {
                MagType::List(item) => Ok(*item),
                actual => Err(expects("List", &actual).into()),
            }
        }
        "map" | "indexed_map" | "filter" | "flat_map" | "sort_by" | "group_by" => {
            exact(2)?;
            let callback = argument(0)?;
            let item = list_of(argument(1)?)?;
            let given: &[&MagType] = if name == "indexed_map" {
                &[&MagType::Int, &item]
            } else {
                &[&item]
            };
            let (_, result) = callback_of(callback, given)?;
            let list = |item| MagType::List(Box::new(item));
            match name {
                "filter" => {
                    fits(&result, &MagType::Bool)?;
                    Ok(list(item))
                }
                "sort_by" => {
                    fits(&result, &MagType::String)?;
                    Ok(list(item))
                }
                "group_by" => {
                    fits(&result, &MagType::String)?;
                    Ok(MagType::Map(
                        Box::new(MagType::String),
                        Box::new(list(item)),
                    ))
                }
                "flat_map" if !matches!(result, MagType::List(_)) => Err(MagError::Type(format!(
                    "flat_map callback must return List, got {result}"
                ))
                .into()),
                "flat_map" => Ok(result),
                _ => Ok(list(result)),
            }
        }
        "fold" => {
            exact(3)?;
            let callback = argument(0)?;
            let initial = argument(1)?;
            let item = list_of(argument(2)?)?;
            let (params, result) = callback_of(callback, &[&initial, &item])?;
            fits(&result, &params[0])?;
            Ok(result)
        }
        _ => {
            let Some(MagType::Function(params, result)) = builtin_types(name).last() else {
                return Err(MagError::Type(format!("no type rule for builtin {name}")).into());
            };
            exact(params.len())?;
            let mut known = HashMap::new();
            for (index, parameter) in params.iter().enumerate() {
                let actual = argument(index)?;
                // A variable here takes a value of any type.
                if !matches!(parameter, MagType::Var(_)) {
                    compatible_static(env, &actual, parameter, &mut known)
                        .map_err(MagError::Type)?;
                }
            }
            Ok(substitute_fully(result, &known))
        }
    }
}

/// Whether a declaration can be called like a builtin of its name.
pub(super) fn collides_with_builtin(env: &Env, name: &str, candidate: &MagType) -> bool {
    let fits = |builtin: &MagType| {
        let bindable = inference_variables(builtin);
        compatible_with_bindable(env, candidate, builtin, &mut HashMap::new(), &bindable).is_ok()
    };
    match (name, candidate) {
        ("str", MagType::Function(params, _)) => fits(&MagType::Function(
            params.clone(),
            Box::new(MagType::String),
        )),
        _ => builtin_types(name).iter().any(fits),
    }
}

pub(super) fn builtin_id(env: &Env, name: &str) -> Option<BindingId> {
    env.lookup_candidate_ids(name).into_iter().find(
        |id| matches!(env.ready_binding(*id), Ok(Value::BuiltinFn(builtin)) if builtin == name),
    )
}

fn compile_artifact_expr(
    env: &Env,
    scopes: &[CheckedScope],
    expression: &Expr,
) -> Result<CheckedExpr, MagError> {
    match expression {
        Expr::Fields(fields) => {
            let mut names = HashSet::new();
            let mut checked_fields = Vec::with_capacity(fields.len());
            for (name, value) in fields {
                if !names.insert(name) {
                    return Err(MagError::Type(format!("duplicate artifact field {name}")));
                }
                checked_fields.push((name.clone(), compile_artifact_expr(env, scopes, value)?));
            }
            Ok(checked(
                MagType::JsonValue,
                CheckedExprKind::Fields(checked_fields),
            ))
        }
        Expr::Vector(items) => Ok(checked(
            MagType::JsonValue,
            CheckedExprKind::Vector(
                items
                    .iter()
                    .map(|item| compile_artifact_expr(env, scopes, item))
                    .collect::<Result<_, _>>()?,
            ),
        )),
        _ => compile_expr(env, scopes, expression, None),
    }
}

pub(super) fn compile_builtin_call(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    id: BindingId,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    match (name, expressions) {
        ("__map_empty", [key]) => {
            let Some(output @ MagType::Map(key_type, _)) = expected else {
                return Err(MagError::Type(
                    "one-argument __map_empty requires an expected Map type".into(),
                ));
            };
            require_equality_admissible(env, key_type)?;
            let key_type = MagType::TypeTag(key_type.clone());
            let key = compile_expr(env, scopes, key, Some(&key_type))?;
            return Ok(builtin_call(id, vec![key], output.clone()));
        }
        ("artifact", [data]) => {
            let data = compile_artifact_expr(env, scopes, data)?;
            return Ok(builtin_call(id, vec![data], MagType::Artifact));
        }
        ("canonical" | "artifact", _) if expressions.len() != 1 => {
            return Err(MagError::Arity {
                expected: 1,
                got: expressions.len(),
            });
        }
        ("map" | "filter" | "flat_map" | "sort_by" | "group_by" | "indexed_map", _) => {
            return compile_collection_builtin(env, scopes, name, id, expressions, expected);
        }
        ("fold", _) => return compile_fold_builtin(env, scopes, id, expressions, expected),
        ("__type_shape", _) => return compile_type_shape_builtin(env, scopes, id, expressions),
        _ => {}
    }
    let mut args = Vec::<CheckedExpr>::with_capacity(expressions.len());
    for expression in expressions {
        let field = match (name, args.as_slice(), expressions) {
            ("assoc", [record, _], [_, Expr::Str(field), _]) => {
                field_type(env, &record.ty, Some(field))
            }
            _ => None,
        };
        args.push(compile_expr(env, scopes, expression, field.as_ref())?);
    }
    if let ("=" | "or" | "concat", [left, right]) = (name, args.as_mut_slice()) {
        if let Ok(common) = common_type(env, &left.ty, &right.ty) {
            settle(env, left, &common);
            settle(env, right, &common);
        }
    }
    let result = infer_builtin(env, name, expressions, |index| {
        Ok::<_, MagError>(args[index].ty.clone())
    })?;
    Ok(builtin_call(id, args, result))
}

/// A call of the builtin `id`, which gets the type that this use of it has.
fn builtin_call(id: BindingId, args: Vec<CheckedExpr>, result: MagType) -> CheckedExpr {
    let params = args.iter().map(|argument| argument.ty.clone()).collect();
    let callee_type = MagType::Function(params, Box::new(result.clone()));
    checked(
        result,
        CheckedExprKind::Call {
            callee: Box::new(checked(callee_type, CheckedExprKind::BindingRef(id))),
            args,
            type_bindings: BTreeMap::new(),
        },
    )
}

fn compile_collection_builtin(
    env: &Env,
    scopes: &[CheckedScope],
    name: &str,
    id: BindingId,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if expressions.len() != 2 {
        return Err(MagError::Arity {
            expected: 2,
            got: expressions.len(),
        });
    }
    let mut collection = compile_expr(env, scopes, &expressions[1], None)?;
    let MagType::List(item) = &collection.ty else {
        return Err(MagError::Type(format!("{name} expects List")));
    };
    let callback_result = match name {
        "filter" => MagType::Bool,
        "sort_by" | "group_by" => MagType::String,
        "flat_map" => expected
            .cloned()
            .unwrap_or_else(|| MagType::List(Box::new(MagType::Var("\0builtin.result".into())))),
        _ => match expected {
            Some(MagType::List(result)) => (**result).clone(),
            _ => MagType::Var("\0builtin.result".into()),
        },
    };
    let callback_params = if name == "indexed_map" {
        vec![MagType::Int, (**item).clone()]
    } else {
        vec![(**item).clone()]
    };
    let callback_expected = MagType::Function(callback_params, Box::new(callback_result));
    let callback =
        compile_expr(env, scopes, &expressions[0], Some(&callback_expected)).map_err(|error| {
            match name {
                _ if matches!(error, MagError::Syntax(_)) => error,
                "sort_by" | "group_by" => {
                    MagError::Type(format!("{name} callback must return String: {error}"))
                }
                "filter" => MagError::Type(format!("filter callback must return Bool: {error}")),
                _ => error,
            }
        })?;
    let MagType::Function(params, result) = &callback.ty else {
        unreachable!("callback expectation guarantees a function")
    };
    if let Some(item) = params.last() {
        settle(env, &mut collection, &MagType::List(Box::new(item.clone())));
    }
    let output = match name {
        "filter" | "sort_by" => collection.ty.clone(),
        "group_by" => MagType::Map(Box::new(MagType::String), Box::new(collection.ty.clone())),
        "flat_map" => (**result).clone(),
        _ => MagType::List(result.clone()),
    };
    Ok(builtin_call(id, vec![callback, collection], output))
}

fn compile_fold_builtin(
    env: &Env,
    scopes: &[CheckedScope],
    id: BindingId,
    expressions: &[Expr],
    expected: Option<&MagType>,
) -> Result<CheckedExpr, MagError> {
    if expressions.len() != 3 {
        return Err(MagError::Arity {
            expected: 3,
            got: expressions.len(),
        });
    }
    let mut init = compile_expr(env, scopes, &expressions[1], None)?;
    if leaves_type_open(&init.ty) {
        // An initial `[]` is a state of the type the fold returns, or of the
        // type its callback takes.
        let state = match expected {
            Some(expected) if !leaves_type_open(expected) => Some(expected.clone()),
            _ if resulting_lambda(&expressions[0]).is_some() => None,
            _ => match compile_expr(env, scopes, &expressions[0], None)?.ty {
                MagType::Function(params, _) => params.into_iter().next(),
                _ => None,
            },
        };
        if let Some(state) = state {
            init = compile_expr(env, scopes, &expressions[1], Some(&state)).unwrap_or(init);
        }
    }
    let mut collection = compile_expr(env, scopes, &expressions[2], None)?;
    let MagType::List(item) = &collection.ty else {
        return Err(MagError::Type("fold expects List".into()));
    };
    let callback_expected = MagType::Function(
        vec![init.ty.clone(), (**item).clone()],
        Box::new(init.ty.clone()),
    );
    let callback = compile_expr(env, scopes, &expressions[0], Some(&callback_expected))?;
    if let MagType::Function(params, _) = &callback.ty {
        if let [state, item] = params.as_slice() {
            settle(env, &mut init, state);
            settle(env, &mut collection, &MagType::List(Box::new(item.clone())));
        }
    }
    let output = init.ty.clone();
    Ok(builtin_call(id, vec![callback, init, collection], output))
}

/// What the first function makes of a field or a constructor is what the ones after
/// it take, so each argument is checked with the types that those before it say.
fn compile_type_shape_builtin(
    env: &Env,
    scopes: &[CheckedScope],
    id: BindingId,
    expressions: &[Expr],
) -> Result<CheckedExpr, MagError> {
    let [MagType::Function(params, result)] = builtin_types("__type_shape") else {
        unreachable!("__type_shape has one type, of a function")
    };
    if expressions.len() != params.len() {
        return Err(MagError::Arity {
            expected: params.len(),
            got: expressions.len(),
        });
    }
    let mut known = HashMap::new();
    let mut args = Vec::with_capacity(params.len());
    for (expression, parameter) in expressions.iter().zip(params) {
        let parameter = substitute_fully(parameter, &known);
        let argument = compile_expr(env, scopes, expression, Some(&parameter))?;
        compatible_static(env, &argument.ty, &parameter, &mut known).map_err(MagError::Type)?;
        args.push(argument);
    }
    Ok(builtin_call(id, args, substitute_fully(result, &known)))
}
