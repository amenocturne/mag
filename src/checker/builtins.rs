//! The builtin functions: their names, types and calls.

use super::compatible::{common_type, compatible, compatible_with_bindable, settle};
use super::equality::require_equality_admissible;
use super::function::resulting_lambda;
use super::messages::written_type;
use super::names::CheckedScope;
use super::records::{field_type, named_field_types};
use super::variables::{inference_variables, leaves_type_open};
use super::{checked, compile_expr};
use crate::authored::Expr;
use crate::checked::{BindingId, CheckedExpr, CheckedExprKind, Value};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The result type of a builtin call, from the types of its arguments. A builtin
/// whose parameters are not all of a fixed type has a rule of its own here; the
/// others follow [`builtin_overload_types`].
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
        compatible(env, actual, expected, &mut HashMap::new()).map_err(MagError::Type)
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
            let signature = builtin_overload_types(name, None).pop();
            let Some(MagType::Function(params, result)) = signature else {
                return Err(MagError::Type(format!("no type rule for builtin {name}")).into());
            };
            exact(params.len())?;
            for (index, parameter) in params.iter().enumerate() {
                let actual = argument(index)?;
                // A variable here takes a value of any type.
                if !matches!(parameter, MagType::Var(_)) {
                    fits(&actual, parameter)?;
                }
            }
            Ok(*result)
        }
    }
}

pub(crate) const BUILTIN_NAMES: &[&str] = &[
    "__map_empty",
    "__map_insert",
    "__map_put",
    "__map_get",
    "__map_get_or",
    "__map_contains",
    "__map_count",
    "__map_union_left",
    "__set_empty",
    "__set_insert",
    "__set_contains",
    "__set_count",
    "str",
    "strip_margin",
    "replace",
    "map",
    "group_by",
    "indexed_map",
    "filter",
    "flat_map",
    "fold",
    "concat",
    "get",
    "assoc",
    "keys",
    "count",
    "first",
    "canonical",
    "function_name",
    "sort_by",
    "remove_at",
    "conforms",
    "or",
    "not",
    "int_mul",
    "int_gt",
    "=",
    "fail",
    "type_evidence",
    "read",
    "read_json",
    "artifact",
    "type_schema",
    "type_constructor",
    "adt_constructor_payload",
    "type_arguments",
    "type_components",
    "list_type",
    "descriptor_schema",
    "type_id",
    "value_type_id",
    "value_type_evidence",
    "pack",
    "packed_empty_record",
    "packed_path_strings",
    "packed_record_has_only_key",
    "packed_record_has_only_keys",
    "packed_field_conforms",
    "descriptor_accepts",
    "descriptor_accepts_value",
    "descriptor_input_covered_by",
    "descriptor_input_assignments",
    "descriptor_output_covered_by",
    "descriptor_table",
    "host_input",
];

/// The types a builtin can be called with, against which declarations of its name
/// are compared. `str` takes any number of arguments and returns text, so it has
/// the type of `candidate`.
pub(super) fn builtin_overload_types(name: &str, candidate: Option<&MagType>) -> Vec<MagType> {
    use MagType::{Bool, Int, JsonValue, PackedValue, TypeDescriptor};
    let var = |name: &str| MagType::Var(format!("\0builtin.{name}"));
    let function =
        |params: Vec<MagType>, result: MagType| MagType::Function(params, Box::new(result));
    let list = |item: MagType| MagType::List(Box::new(item));
    let set = || MagType::Set(Box::new(var("item")));
    let map = || MagType::Map(Box::new(var("key")), Box::new(var("value")));
    let tag = |name: &str| MagType::TypeTag(Box::new(var(name)));
    let string = || MagType::String;
    let items = || list(var("item"));
    let results = || list(var("result"));
    let signature = |params, result| vec![function(params, result)];
    let over_items = |callback_result, result| {
        vec![function(
            vec![function(vec![var("item")], callback_result), items()],
            result,
        )]
    };
    match name {
        "__map_empty" => vec![
            function(vec![tag("key")], map()),
            function(vec![tag("key"), tag("value")], map()),
        ],
        "__map_insert" | "__map_put" => signature(vec![map(), var("key"), var("value")], map()),
        "__map_get_or" => signature(vec![map(), var("key"), var("value")], var("value")),
        "__map_get" => signature(vec![map(), var("key")], var("value")),
        "__map_contains" => signature(vec![map(), var("key")], Bool),
        "__map_count" => signature(vec![map()], Int),
        "__map_union_left" => signature(vec![map(), map()], map()),
        "__set_empty" => signature(vec![tag("item")], set()),
        "__set_insert" => signature(vec![set(), var("item")], set()),
        "__set_contains" => signature(vec![set(), var("item")], Bool),
        "__set_count" => signature(vec![set()], Int),
        "str" => match candidate {
            Some(MagType::Function(params, _)) => signature(params.clone(), string()),
            _ => vec![],
        },
        "strip_margin" => signature(vec![string()], string()),
        "replace" => signature(vec![string(), string(), string()], string()),
        "count" => vec![function(vec![items()], Int), function(vec![string()], Int)],
        "first" => signature(vec![items()], var("item")),
        "remove_at" => signature(vec![items(), Int], items()),
        "concat" => vec![
            function(vec![items(), items()], items()),
            function(vec![string(), string()], string()),
        ],
        "not" => signature(vec![Bool], Bool),
        "int_mul" => signature(vec![Int, Int], Int),
        "int_gt" => signature(vec![Int, Int], Bool),
        "=" => signature(vec![var("value"), var("value")], Bool),
        "or" => {
            let mut signatures = signature(vec![var("value"), var("value")], var("value"));
            if let Some(MagType::Function(params, _)) = candidate {
                if params.len() == 2 && params[0] == params[1] {
                    signatures.push(function(params.clone(), params[0].clone()));
                }
            }
            signatures
        }
        "host_input" => signature(vec![string(), tag("value")], var("value")),
        "type_evidence" => signature(vec![tag("value")], TypeDescriptor),
        "type_schema" => signature(vec![tag("value")], MagType::TypeSchema),
        "type_constructor" => signature(vec![TypeDescriptor], string()),
        "adt_constructor_payload" => signature(vec![TypeDescriptor, string()], TypeDescriptor),
        "type_arguments" | "type_components" => {
            signature(vec![TypeDescriptor], list(TypeDescriptor))
        }
        "list_type" => signature(vec![TypeDescriptor], TypeDescriptor),
        "descriptor_schema" => signature(vec![TypeDescriptor], MagType::TypeSchema),
        "type_id" => signature(vec![TypeDescriptor], MagType::SemanticTypeId),
        "value_type_id" => vec![
            function(vec![var("value"), tag("value")], MagType::SemanticTypeId),
            function(vec![var("value"), TypeDescriptor], MagType::SemanticTypeId),
        ],
        "value_type_evidence" => signature(vec![var("value"), TypeDescriptor], TypeDescriptor),
        "canonical" => signature(vec![var("value")], string()),
        "function_name" => signature(vec![function(vec![var("input")], var("output"))], string()),
        "conforms" => signature(vec![var("value"), TypeDescriptor], Bool),
        "fail" => signature(vec![var("value")], MagType::Never),
        "pack" => signature(vec![var("value")], PackedValue),
        "packed_empty_record" => signature(vec![PackedValue], Bool),
        "packed_path_strings" => signature(vec![PackedValue, list(string()), Bool], list(string())),
        "packed_record_has_only_key" => signature(vec![PackedValue, string()], Bool),
        "packed_record_has_only_keys" => signature(vec![PackedValue, list(string())], Bool),
        "packed_field_conforms" => signature(vec![PackedValue, string(), TypeDescriptor], Bool),
        "descriptor_accepts" | "descriptor_accepts_value" => {
            signature(vec![TypeDescriptor, TypeDescriptor], Bool)
        }
        "descriptor_input_covered_by" | "descriptor_output_covered_by" => {
            signature(vec![TypeDescriptor, list(TypeDescriptor)], Bool)
        }
        "descriptor_input_assignments" => {
            signature(vec![TypeDescriptor, list(TypeDescriptor)], list(Int))
        }
        "descriptor_table" => signature(
            vec![list(TypeDescriptor)],
            MagType::Map(Box::new(string()), Box::new(TypeDescriptor)),
        ),
        "read" => vec![
            function(vec![string()], string()),
            function(vec![string(), var("fallback")], string()),
        ],
        "read_json" => signature(vec![string()], JsonValue),
        "artifact" => signature(vec![var("value")], MagType::Artifact),
        "keys" => signature(vec![var("named")], list(string())),
        "get" => signature(vec![JsonValue, string()], JsonValue),
        "assoc" => signature(vec![var("named"), string(), var("field")], var("named")),
        "map" => over_items(var("result"), results()),
        "flat_map" => over_items(results(), results()),
        "filter" => over_items(Bool, items()),
        "sort_by" => over_items(string(), items()),
        "group_by" => over_items(
            string(),
            MagType::Map(Box::new(string()), Box::new(items())),
        ),
        "indexed_map" => signature(
            vec![function(vec![Int, var("item")], var("result")), items()],
            results(),
        ),
        "fold" => signature(
            vec![
                function(vec![var("state"), var("item")], var("state")),
                var("state"),
                items(),
            ],
            var("state"),
        ),
        _ => vec![],
    }
}

pub(super) fn collides_with_builtin(env: &Env, name: &str, candidate: &MagType) -> bool {
    builtin_overload_types(name, Some(candidate))
        .iter()
        .any(|builtin| {
            let bindable = inference_variables(builtin);
            compatible_with_bindable(env, candidate, builtin, &mut HashMap::new(), &bindable)
                .is_ok()
        })
}

pub(super) fn builtin_id(env: &Env, name: &str) -> Option<BindingId> {
    env.lookup_candidate_ids(name).into_iter().find(
        |id| matches!(env.ready_binding(*id), Ok(Value::BuiltinFn(ref builtin)) if builtin == name),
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
