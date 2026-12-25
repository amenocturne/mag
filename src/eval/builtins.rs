//! What the builtin functions do.

use super::call::apply;
use super::conformance::validate_value;
use super::descriptors::{descriptor_table, input_assignments};
use super::values::{equal, raw, truthy, value_string};
use crate::checked::Value;
use crate::env::Env;
use crate::error::MagError;
use crate::profile::OperationCounters;
use crate::resolver::resolve_workspace_path;
use crate::types::{ConcreteType, MagType};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Runs a builtin on evaluated arguments. The checker has made sure of their number
/// and types.
pub(super) fn builtin(env: &Env, name: &str, args: &[Value]) -> Result<Value, MagError> {
    env.profile_counters(|counters| profile_builtin(counters, name, args));
    let get = |entries: &[(Value, Value)], key: &Value| {
        entries.iter().position(|(other, _)| equal(env, other, key))
    };
    match (name, args) {
        ("__map_empty", [_] | [_, _]) => Ok(Value::Map(Arc::default())),
        ("__map_insert", [map, key, value]) => {
            let entries = map_entries(name, map)?;
            if get(entries, key).is_some() {
                return Err(MagError::Eval("duplicate Map key".into()));
            }
            let mut entries = entries.clone();
            entries.push((key.clone(), value.clone()));
            Ok(Value::Map(Arc::new(entries)))
        }
        ("__map_put", [map, key, value]) => {
            let mut entries = map_entries(name, map)?.clone();
            match get(&entries, key) {
                Some(at) => entries[at].1 = value.clone(),
                None => entries.push((key.clone(), value.clone())),
            }
            Ok(Value::Map(Arc::new(entries)))
        }
        ("__map_get", [map, key]) => {
            let entries = map_entries(name, map)?;
            let at = get(entries, key).ok_or_else(|| MagError::Eval("Map key not found".into()))?;
            Ok(entries[at].1.clone())
        }
        ("__map_get_or", [map, key, fallback]) => {
            let entries = map_entries(name, map)?;
            Ok(get(entries, key)
                .map_or(fallback, |at| &entries[at].1)
                .clone())
        }
        ("__map_contains", [map, key]) => {
            Ok(Value::Bool(get(map_entries(name, map)?, key).is_some()))
        }
        ("__map_union_left", [left, right]) => {
            let (Value::Map(left), Value::Map(right)) = (raw(left), raw(right)) else {
                return Err(expects(name, "Map arguments"));
            };
            let mut entries = left.as_ref().clone();
            for (key, value) in right.iter() {
                if get(&entries, key).is_none() {
                    entries.push((key.clone(), value.clone()));
                }
            }
            Ok(Value::Map(Arc::new(entries)))
        }
        ("__map_count" | "__set_count", [collection]) => match (name, raw(collection)) {
            ("__map_count", Value::Map(entries)) => Ok(count(entries.len())),
            ("__set_count", Value::Set(items)) => Ok(count(items.len())),
            _ => Err(MagError::Type(format!("invalid collection for {name}"))),
        },
        ("__set_empty", [_]) => Ok(Value::Set(Arc::default())),
        ("__set_insert", [set, item]) => {
            let items = set_items(name, set)?;
            if items.iter().any(|other| equal(env, other, item)) {
                return Err(MagError::Eval("duplicate Set member".into()));
            }
            let mut items = items.clone();
            items.push(item.clone());
            Ok(Value::Set(Arc::new(items)))
        }
        ("__set_contains", [set, item]) => {
            let mut items = set_items(name, set)?.iter();
            Ok(Value::Bool(items.any(|other| equal(env, other, item))))
        }

        ("map", [function, items]) => {
            let results = collection(name, items)?
                .iter()
                .map(|item| apply(env, function, std::slice::from_ref(item)));
            Ok(Value::List(Arc::new(results.collect::<Result<_, _>>()?)))
        }
        ("indexed_map", [function, items]) => {
            let results = collection(name, items)?
                .iter()
                .enumerate()
                .map(|(index, item)| apply(env, function, &[count(index), item.clone()]));
            Ok(Value::List(Arc::new(results.collect::<Result<_, _>>()?)))
        }
        ("filter", [function, items]) => {
            let mut kept = vec![];
            for item in collection(name, items)? {
                if truthy(&apply(env, function, std::slice::from_ref(item))?) {
                    kept.push(item.clone());
                }
            }
            Ok(Value::List(Arc::new(kept)))
        }
        ("flat_map", [function, items]) => {
            let mut results = vec![];
            for item in collection(name, items)? {
                let result = apply(env, function, std::slice::from_ref(item))?;
                results.extend_from_slice(collection(name, &result)?);
            }
            Ok(Value::List(Arc::new(results)))
        }
        ("fold", [function, initial, items]) => {
            let mut accumulator = initial.clone();
            let held = env.held_results();
            for item in collection(name, items)? {
                accumulator = apply(env, function, &[accumulator, item.clone()])?;
                // Only the last accumulator is needed, unlike a map's results.
                env.hold_result(held, Some(&accumulator));
            }
            Ok(accumulator)
        }
        ("group_by", [function, items]) => {
            let mut groups = BTreeMap::<String, Vec<Value>>::new();
            for (key, item) in keyed(env, name, function, items)? {
                groups.entry(key).or_default().push(item);
            }
            let groups = groups
                .into_iter()
                .map(|(key, items)| (Value::Str(key.into()), Value::List(Arc::new(items))));
            Ok(Value::Map(Arc::new(groups.collect())))
        }
        ("sort_by", [function, items]) => {
            let mut items = keyed(env, name, function, items)?;
            items.sort_by(|(left, _), (right, _)| left.cmp(right));
            Ok(list(items.into_iter().map(|(_, item)| item)))
        }
        ("first", [items]) => {
            let Value::List(items) = raw(items) else {
                return Err(MagError::Eval("first expects a List".into()));
            };
            let first = items.first().cloned();
            first.ok_or_else(|| MagError::Eval("first expects a non-empty List".into()))
        }
        ("remove_at", [items, index]) => {
            let Value::List(items) = raw(items) else {
                return Err(MagError::Eval("remove_at expects List".into()));
            };
            let mut items = items.as_ref().clone();
            let index = match raw(index) {
                Value::Int(index) if *index >= 0 => *index as usize,
                _ => {
                    return Err(MagError::Eval(
                        "remove_at index must be non-negative Int".into(),
                    ))
                }
            };
            if index >= items.len() {
                return Err(MagError::Eval(format!(
                    "remove_at index {index} is out of bounds for {} values",
                    items.len()
                )));
            }
            items.remove(index);
            Ok(Value::List(Arc::new(items)))
        }
        ("concat", [left, right]) => match (raw(left), raw(right)) {
            (Value::Str(left), Value::Str(right)) => {
                Ok(Value::Str(format!("{left}{right}").into()))
            }
            (Value::List(left), Value::List(right)) => {
                Ok(list(left.iter().chain(right.iter()).cloned()))
            }
            _ => Err(MagError::Eval(
                "concat expects matching strings or collections".into(),
            )),
        },
        ("count", [collection]) => match raw(collection) {
            Value::List(items) => Ok(count(items.len())),
            Value::Fields(fields) => Ok(count(fields.len())),
            Value::Str(text) => Ok(count(text.chars().count())),
            _ => Err(MagError::Eval("count expects a collection".into())),
        },
        ("get", [value, key]) => {
            let fields = match raw(value) {
                Value::JsonValue(json) => json.as_object(),
                _ => None,
            };
            let fields =
                fields.ok_or_else(|| MagError::Eval("get expects a JSON object".into()))?;
            let value = fields.get(&value_string(key));
            Ok(crate::json::project_json_value(
                value.unwrap_or(&serde_json::Value::Null),
            ))
        }
        ("assoc", [record, key, value]) => {
            let Value::Fields(fields) = raw(record) else {
                return Err(MagError::Eval("assoc expects a map".into()));
            };
            let mut fields = fields.as_ref().clone();
            let key = value_string(key);
            fields.insert(key.trim_start_matches(':').into(), value.clone());
            Ok(Value::Fields(Arc::new(fields)))
        }
        ("keys", [value]) => {
            let written = |key: &String| Value::Str(key.as_str().into());
            match raw(value) {
                Value::Fields(fields) => Ok(list(fields.keys().map(written))),
                Value::JsonValue(json) => {
                    let fields = json.as_object().ok_or_else(|| {
                        MagError::Eval("keys expects a JSON object, got another JSON value".into())
                    })?;
                    Ok(list(fields.keys().map(written)))
                }
                _ => Err(MagError::Eval("keys expects a map".into())),
            }
        }

        ("=", [left, right]) => Ok(Value::Bool(equal(env, left, right))),
        ("not", [value]) => Ok(Value::Bool(!truthy(value))),
        ("or", [left, right]) => Ok(if truthy(left) { left } else { right }.clone()),
        ("int_mul", [left, right]) => {
            let (left, right) = (int(name, left)?, int(name, right)?);
            left.checked_mul(right)
                .map(Value::Int)
                .ok_or_else(|| MagError::Eval(format!("int_mul overflow: {left} * {right}")))
        }
        ("int_gt", [left, right]) => Ok(Value::Bool(int(name, left)? > int(name, right)?)),
        ("str", _) => Ok(Value::Str(
            args.iter().map(value_string).collect::<String>().into(),
        )),
        ("strip_margin", [value]) => {
            let value = text(value, "strip_margin expects a String")?;
            Ok(Value::Str(strip_margin(value).into()))
        }
        ("replace", [value, from, to]) => {
            let value = text(value, "replace expects a String")?;
            let from = text(from, "replace expects a String pattern")?;
            let to = text(to, "replace expects a String replacement")?;
            Ok(Value::Str(value.replace(from, to).into()))
        }
        ("canonical", [value]) => {
            let text = crate::json::canonical_text(env, value)?;
            env.profile_counters(|counters| {
                counters.canonicalization_serialized_bytes += text.len() as u64;
            });
            Ok(Value::Str(text.into()))
        }
        ("artifact", [value]) => {
            let json = crate::json::value_to_json(env, value)?;
            Ok(Value::Artifact(Arc::new(json)))
        }
        ("fail", [value]) => {
            let diagnostic = crate::json::value_to_json(env, value)?;
            Err(MagError::Eval(format!("validation failed: {diagnostic}")))
        }
        ("function_name", [function]) => {
            let Value::Fn(function) = raw(function) else {
                return Err(expects(name, "a function"));
            };
            let name = function.checked.name.as_deref();
            name.map(|name| Value::Str(name.into())).ok_or_else(|| {
                MagError::Eval(
                    "function_name requires a function bound by let; anonymous closures have no authored identity"
                        .into(),
                )
            })
        }
        ("read" | "read_json", [path, values @ ..]) => {
            let path = path
                .as_str()
                .ok_or_else(|| MagError::Eval(format!("{name} path must be a string")))?;
            if name == "read" {
                read_text(env, path, values.first())
            } else {
                read_json(env, path)
            }
        }
        ("host_input", [key, expected]) => {
            let key = text(key, "host_input key must be a String")?;
            let Value::TypeTag(expected) = raw(expected) else {
                return Err(expects(name, "a TypeTag"));
            };
            host_input(env, key, expected)
        }

        ("type_evidence" | "type_schema", [ty]) => {
            let Value::TypeTag(ty) = raw(ty) else {
                let what = format!("TypeTag, got {}", raw(ty).type_name());
                return Err(expects(name, &what));
            };
            if name == "type_evidence" {
                return Ok(Value::TypeDescriptor(ty.clone()));
            }
            let schema = crate::schema::TypeSchema::reify(env, &ty.to_mag_type())?;
            Ok(Value::TypeSchema(Arc::new(schema)))
        }
        ("descriptor_schema", [ty]) => {
            let schema = crate::schema::TypeSchema::from_concrete(descriptor(name, ty)?)?;
            Ok(Value::TypeSchema(Arc::new(schema)))
        }
        ("type_id", [ty]) => Ok(Value::SemanticTypeId(descriptor(name, ty)?.stable_id())),
        ("value_type_id", [_, ty]) => match raw(ty) {
            Value::TypeTag(ty) | Value::TypeDescriptor(ty) => {
                Ok(Value::SemanticTypeId(ty.stable_id()))
            }
            _ => Err(MagError::Type(
                "value type evidence must be TypeTag or TypeDescriptor".into(),
            )),
        },
        ("value_type_evidence", [_, ty]) => {
            Ok(Value::TypeDescriptor(descriptor(name, ty)?.clone()))
        }
        ("type_constructor", [ty]) => Ok(Value::Str(match &**descriptor(name, ty)? {
            ConcreteType::Named { name, .. } | ConcreteType::Adt { name, .. } => {
                name.as_str().into()
            }
            _ => "".into(),
        })),
        ("type_arguments", [ty]) => Ok(descriptors(match &**descriptor(name, ty)? {
            ConcreteType::Named { arguments, .. } | ConcreteType::Adt { arguments, .. } => {
                arguments.as_slice()
            }
            _ => &[],
        })),
        ("type_components", [ty]) => Ok(descriptors(descriptor(name, ty)?.parts())),
        ("list_type", [ty]) => {
            let item = Box::new(descriptor(name, ty)?.as_ref().clone());
            Ok(Value::TypeDescriptor(Arc::new(ConcreteType::List { item })))
        }
        ("adt_constructor_payload", [ty, constructor]) => {
            let ty = descriptor(name, ty)?;
            let constructor = text(
                constructor,
                "adt_constructor_payload expects a constructor name",
            )?;
            let ConcreteType::Adt { constructors, .. } = &**ty else {
                return Err(MagError::Type(
                    "adt_constructor_payload requires an ADT owner".into(),
                ));
            };
            let member = constructors
                .iter()
                .find(|member| member.name == constructor);
            let member = member.ok_or_else(|| {
                MagError::Type(format!(
                    "constructor {constructor} is not a member of this ADT"
                ))
            })?;
            Ok(Value::TypeDescriptor(Arc::new(member.payload.clone())))
        }
        ("conforms", [value, ty]) => {
            let ty = descriptor(name, ty)?.to_mag_type();
            let Ok(schema) = crate::schema::TypeSchema::reify(env, &ty) else {
                return Ok(Value::Bool(false));
            };
            let value = crate::json::json_text(&crate::json::value_to_json(env, value)?);
            Ok(Value::Bool(schema.validate_json(&value).ok))
        }
        ("descriptor_accepts" | "descriptor_accepts_value", [target, source]) => {
            let (Value::TypeDescriptor(target), Value::TypeDescriptor(source)) =
                (raw(target), raw(source))
            else {
                return Err(expects(name, "TypeDescriptor arguments"));
            };
            Ok(Value::Bool(if name == "descriptor_accepts_value" {
                target.accepts(source)
            } else {
                target.accepts_edge_source(source)
            }))
        }
        (
            "descriptor_input_covered_by"
            | "descriptor_output_covered_by"
            | "descriptor_input_assignments",
            [target, others],
        ) => {
            let Value::TypeDescriptor(target) = raw(target) else {
                return Err(expects(name, "a TypeDescriptor target"));
            };
            let others = descriptor_list(name, others)?;
            match name {
                "descriptor_input_covered_by" => {
                    Ok(Value::Bool(target.input_is_covered_by(&others)))
                }
                "descriptor_output_covered_by" => {
                    Ok(Value::Bool(target.output_is_covered_by(&others)))
                }
                _ => input_assignments(env, target, &others),
            }
        }
        ("descriptor_table", [types]) => descriptor_table(env, &descriptor_list(name, types)?),

        ("pack", [value]) => Ok(Value::PackedValue(Arc::new(value.clone()))),
        ("packed_empty_record", [value]) => {
            let fields = packed_fields(name, value)?;
            Ok(Value::Bool(fields.is_some_and(BTreeMap::is_empty)))
        }
        ("packed_record_has_only_key", [value, key]) => {
            let fields = packed_fields(name, value)?;
            let key = text(key, "packed record key must be String")?;
            Ok(Value::Bool(fields.is_some_and(|fields| {
                fields.len() == 1 && fields.contains_key(key)
            })))
        }
        ("packed_record_has_only_keys", [value, keys]) => {
            let fields = packed_fields(name, value)?;
            let keys = texts(keys, "packed_record_has_only_keys expects a String list")?;
            let keys = keys.into_iter().collect::<BTreeSet<_>>();
            Ok(Value::Bool(fields.is_some_and(|fields| {
                fields.keys().map(String::as_str).eq(keys)
            })))
        }
        ("packed_field_conforms", [value, key, ty]) => {
            let fields = packed_fields(name, value)?;
            let key = text(key, "packed record key must be String")?;
            let Value::TypeDescriptor(ty) = raw(ty) else {
                return Err(expects(name, "TypeDescriptor"));
            };
            let field = fields.and_then(|fields| fields.get(key));
            Ok(Value::Bool(field.is_some_and(|field| {
                validate_value(env, field, &ty.to_mag_type()).is_ok()
            })))
        }
        ("packed_path_strings", [value, path, expect_list]) => {
            let value = packed(name, value)?;
            let path = texts(path, "packed_path_strings expects a String path")?;
            let Value::Bool(expect_list) = raw(expect_list) else {
                return Err(expects(name, "Bool as its third argument"));
            };
            packed_path_strings(value, &path, *expect_list)
        }
        _ => Err(MagError::Eval(format!(
            "no builtin {name} with {} arguments",
            args.len()
        ))),
    }
}

/// The counters of one builtin call: the items it goes through and copies.
fn profile_builtin(counters: &mut OperationCounters, name: &str, args: &[Value]) {
    let items = |index: usize| match args.get(index).map(raw) {
        Some(Value::List(items) | Value::Product(items)) => items.len() as u64,
        Some(Value::Fields(fields)) => fields.len() as u64,
        _ => 0,
    };
    let count = |counters: &mut BTreeMap<String, u64>, items: u64| {
        *counters.entry(name.to_owned()).or_default() += items;
    };
    count(&mut counters.builtin_calls_by_name, 1);
    let input = match name {
        "remove_at" | "descriptor_table" => items(0),
        "map"
        | "group_by"
        | "indexed_map"
        | "filter"
        | "flat_map"
        | "sort_by"
        | "descriptor_input_assignments" => items(1),
        "fold" => items(2),
        "concat" => items(0) + items(1),
        _ => return,
    };
    count(&mut counters.builtin_input_items_by_name, input);
    if name == "concat" {
        count(&mut counters.builtin_copied_items_by_name, input);
    } else if name == "remove_at" {
        count(&mut counters.builtin_cloned_items_by_name, input);
        let shifted = match args.get(1).map(raw) {
            Some(Value::Int(index)) if *index >= 0 => input.saturating_sub(*index as u64 + 1),
            _ => 0,
        };
        count(&mut counters.builtin_shifted_items_by_name, shifted);
    }
}

fn expects(name: &str, what: &str) -> MagError {
    MagError::Type(format!("{name} expects {what}"))
}

fn map_entries<'a>(name: &str, value: &'a Value) -> Result<&'a Vec<(Value, Value)>, MagError> {
    match raw(value) {
        Value::Map(entries) => Ok(entries),
        _ => Err(expects(name, "Map")),
    }
}

fn set_items<'a>(name: &str, value: &'a Value) -> Result<&'a Vec<Value>, MagError> {
    match raw(value) {
        Value::Set(items) => Ok(items),
        _ => Err(expects(name, "Set")),
    }
}

pub(super) fn collection<'a>(name: &str, value: &'a Value) -> Result<&'a Vec<Value>, MagError> {
    match raw(value) {
        Value::List(items) => Ok(items),
        _ => Err(MagError::Eval(format!("{name} expects a collection"))),
    }
}

fn int(name: &str, value: &Value) -> Result<i64, MagError> {
    match raw(value) {
        Value::Int(value) => Ok(*value),
        _ => Err(expects(name, "Int arguments")),
    }
}

fn text<'a>(value: &'a Value, error: &str) -> Result<&'a str, MagError> {
    value.as_str().ok_or_else(|| MagError::Type(error.into()))
}

fn texts<'a>(value: &'a Value, error: &str) -> Result<Vec<&'a str>, MagError> {
    match raw(value) {
        Value::List(items) => items.iter().map(|item| text(item, error)).collect(),
        _ => Err(MagError::Type(error.into())),
    }
}

fn descriptor<'a>(name: &str, value: &'a Value) -> Result<&'a Arc<ConcreteType>, MagError> {
    match raw(value) {
        Value::TypeDescriptor(ty) => Ok(ty),
        _ => Err(expects(name, "a TypeDescriptor")),
    }
}

fn descriptor_list(name: &str, value: &Value) -> Result<Vec<ConcreteType>, MagError> {
    let types = match raw(value) {
        Value::List(items) => items
            .iter()
            .map(|item| Some(descriptor(name, item).ok()?.as_ref().clone()))
            .collect::<Option<_>>(),
        _ => None,
    };
    types.ok_or_else(|| expects(name, "a descriptor list"))
}

pub(super) fn list(items: impl Iterator<Item = Value>) -> Value {
    Value::List(Arc::new(items.collect()))
}

fn descriptors<'a>(types: impl IntoIterator<Item = &'a ConcreteType>) -> Value {
    list(
        types
            .into_iter()
            .map(|ty| Value::TypeDescriptor(Arc::new(ty.clone()))),
    )
}

fn count(items: usize) -> Value {
    Value::Int(items as i64)
}

/// The items of a list, each with the text that a callback has for it.
fn keyed(
    env: &Env,
    name: &str,
    function: &Value,
    items: &Value,
) -> Result<Vec<(String, Value)>, MagError> {
    collection(name, items)?
        .iter()
        .map(|item| {
            let key = apply(env, function, std::slice::from_ref(item))?;
            let key = key
                .as_str()
                .ok_or_else(|| MagError::Eval(format!("{name} callback must return String")))?;
            Ok((key.to_owned(), item.clone()))
        })
        .collect()
}

/// A file of the program, with `{{name}}` replaced by the fields of `values`.
fn read_text(env: &Env, path: &str, values: Option<&Value>) -> Result<Value, MagError> {
    let full = resolve_workspace_path(env.source_dir(), path)?;
    let mut text = env.read_file(&full, path)?;
    env.observe(
        || crate::observation::Query::read(env.source_dir(), path),
        &full,
        &text,
    );
    if let Some(Value::Fields(values)) = values {
        for (name, value) in values.iter() {
            text = text.replace(&format!("{{{{{name}}}}}"), &value_string(value));
        }
    }
    Ok(Value::Str(text.into()))
}

fn read_json(env: &Env, path: &str) -> Result<Value, MagError> {
    let roots = std::iter::once(env.source_dir().to_path_buf())
        .chain(env.module_roots().iter().cloned())
        .collect::<Vec<_>>();
    let full = crate::resolver::resolve_json(&roots, path)?;
    let source = env.read_file(&full, path)?;
    env.observe(
        || crate::observation::Query::json(roots, path),
        &full,
        &source,
    );
    let value: serde_json::Value = serde_json::from_str(&source)
        .map_err(|error| MagError::Eval(format!("cannot parse JSON {path}: {error}")))?;
    Ok(Value::JsonValue(Arc::new(value)))
}

/// A value that the caller of the compiler passed in.
fn host_input(env: &Env, key: &str, expected: &ConcreteType) -> Result<Value, MagError> {
    let host_inputs = env.lookup_by_type("inputs", &MagType::HostInputs)?;
    let Value::HostInputs(inputs) = raw(&host_inputs) else {
        return Err(MagError::Type(
            "host_input requires compiler host inputs".into(),
        ));
    };
    let value = inputs
        .get(key)
        .ok_or_else(|| MagError::Type(format!("host input {key:?} is not present")))?;
    crate::json::decode_typed_value(env, value, &expected.to_mag_type())
        .map_err(|error| MagError::Type(format!("host input {key:?}: {error}")))
}

fn packed<'a>(name: &str, value: &'a Value) -> Result<&'a Value, MagError> {
    match raw(value) {
        Value::PackedValue(value) => Ok(value),
        _ => Err(expects(name, "PackedValue")),
    }
}

/// The fields of a packed value, if it is a record.
fn packed_fields<'a>(
    name: &str,
    value: &'a Value,
) -> Result<Option<&'a BTreeMap<String, Value>>, MagError> {
    Ok(match raw(packed(name, value)?) {
        Value::Fields(fields) => Some(fields),
        _ => None,
    })
}

/// The text, or the list of texts, that a packed record has at `path`.
fn packed_path_strings(value: &Value, path: &[&str], expect_list: bool) -> Result<Value, MagError> {
    let written = |path: &[&str]| match path {
        [] => "<root>".to_owned(),
        path => path.join("."),
    };
    let mut selected = value;
    for (index, segment) in path.iter().enumerate() {
        let Value::Fields(fields) = raw(selected) else {
            return Err(MagError::Eval(format!(
                "packed_path_strings cannot traverse {}: expected record, got {}",
                written(&path[..index]),
                raw(selected).type_name()
            )));
        };
        selected = fields.get(*segment).ok_or_else(|| {
            MagError::Eval(format!(
                "packed_path_strings path {} has no field {segment:?}",
                written(&path[..index])
            ))
        })?;
    }
    let mismatch = |expected: &str, got: String| {
        MagError::Eval(format!(
            "packed_path_strings expected {expected} at {}, got {got}",
            written(path)
        ))
    };
    let strings = if expect_list {
        let Value::List(values) = raw(selected) else {
            return Err(mismatch("List<String>", raw(selected).type_name().into()));
        };
        values
            .iter()
            .map(|value| {
                value.as_str().ok_or_else(|| {
                    let got = format!("list containing {}", raw(value).type_name());
                    mismatch("List<String>", got)
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let text = selected.as_str();
        vec![text.ok_or_else(|| mismatch("String", raw(selected).type_name().into()))?]
    };
    Ok(list(
        strings.into_iter().map(|text| Value::Str(text.into())),
    ))
}

fn strip_margin(value: &str) -> String {
    value
        .split_inclusive('\n')
        .map(|line| {
            let margin = line.char_indices().find_map(|(index, character)| {
                if character == '|' {
                    Some(Some(index + character.len_utf8()))
                } else if character.is_whitespace() {
                    None
                } else {
                    Some(None)
                }
            });
            match margin.flatten() {
                Some(content_start) => &line[content_start..],
                None => line,
            }
        })
        .collect()
}
