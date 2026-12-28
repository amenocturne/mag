mod canonical;

use crate::checked::{FieldTypes, TypeDeclBody, Value};
use crate::env::Env;
use crate::error::MagError;
use crate::types::MagType;
pub(crate) use canonical::canonical_text;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The `Int` a JSON number stands for: `3.0` is 3, while a fraction or a number
/// outside the range of `Int` is none.
pub fn json_number_to_i64(number: &serde_json::Number) -> Option<i64> {
    number.as_i64().or_else(|| {
        number
            .as_f64()
            .filter(|value| {
                value.fract() == 0.0
                    && *value >= i64::MIN as f64
                    && *value < 9_223_372_036_854_775_808.0
            })
            .map(|value| value as i64)
    })
}

pub(crate) fn value_to_json(env: &Env, value: &Value) -> Result<serde_json::Value, MagError> {
    match value {
        Value::Unit => Ok(serde_json::Value::Null),
        Value::Str(v) => Ok(v.as_ref().into()),
        Value::Int(v) => Ok((*v).into()),
        Value::Float(v) if v.is_finite() => Ok(serde_json::json!(v)),
        Value::Float(v) => Err(MagError::Eval(format!(
            "cannot serialize non-finite Float {v} to JSON"
        ))),
        Value::Bool(v) => Ok((*v).into()),
        Value::TypeTag(ty) => concrete_type_to_json(ty),
        Value::TypeDescriptor(ty) => concrete_type_to_json(ty),
        Value::TypeSchema(schema) => serde_json::to_value(&**schema)
            .map_err(|e| MagError::Eval(format!("serialize type schema: {e}"))),
        Value::SemanticTypeId(id) => Ok(id.as_str().into()),
        Value::PackedValue(value) => Ok(json_object([
            ("$mag", "packed-value".into()),
            ("value", value_to_json(env, value)?),
        ])),
        Value::JsonValue(value) => Ok(canonicalize_json(value.as_ref().clone())),
        Value::HostInputs(_) => Err(MagError::Eval(
            "compiler host inputs cannot enter an artifact".into(),
        )),
        Value::List(v) | Value::Product(v) => Ok(serde_json::Value::Array(
            v.iter()
                .map(|value| value_to_json(env, value))
                .collect::<Result<_, _>>()?,
        )),
        Value::Set(v) => {
            let mut items = v
                .iter()
                .map(|value| value_to_json(env, value))
                .collect::<Result<Vec<_>, _>>()?;
            sort_canonical_json(&mut items);
            Ok(json_object([
                ("$mag", "set".into()),
                ("items", serde_json::Value::Array(items)),
            ]))
        }
        Value::Adt {
            constructor,
            payload,
            ..
        } => Ok(json_object([
            ("constructor", constructor.name.clone().into()),
            ("value", value_to_json(env, payload)?),
        ])),
        Value::Fields(v) => Ok(serde_json::Value::Object(
            v.iter()
                .map(|(key, value)| Ok((key.clone(), value_to_json(env, value)?)))
                .collect::<Result<_, MagError>>()?,
        )),
        Value::Map(entries) => map_to_json(
            env,
            entries,
            !entries.is_empty() && entries.iter().all(|(key, _)| matches!(key, Value::Str(_))),
        ),
        Value::Artifact(v) => Ok(v.as_ref().clone()),
        Value::Typed(value, ty) => {
            if let MagType::Map(key, _) = &**ty {
                let mut unwrapped = value.as_ref();
                while let Value::Typed(inner, _) = unwrapped {
                    unwrapped = inner;
                }
                if let Value::Map(entries) = unwrapped {
                    return map_to_json(env, entries, key.as_ref() == &MagType::String);
                }
            }
            value_to_json(env, value)
        }
        other => Err(MagError::Eval(format!(
            "cannot serialize {} to JSON",
            other.type_name()
        ))),
    }
}

fn map_to_json(
    env: &Env,
    entries: &[(Value, Value)],
    string_keys: bool,
) -> Result<serde_json::Value, MagError> {
    if string_keys {
        let object = entries
            .iter()
            .map(|(key, value)| {
                let key = key
                    .as_str()
                    .ok_or_else(|| MagError::Type("Map String key is not a String".into()))?;
                Ok((key.to_owned(), value_to_json(env, value)?))
            })
            .collect::<Result<BTreeMap<_, _>, MagError>>()?;
        Ok(serde_json::Value::Object(object.into_iter().collect()))
    } else {
        let mut entries = entries
            .iter()
            .map(|(key, value)| {
                let entry = vec![value_to_json(env, key)?, value_to_json(env, value)?];
                Ok(serde_json::Value::Array(entry))
            })
            .collect::<Result<Vec<_>, MagError>>()?;
        sort_canonical_json(&mut entries);
        Ok(json_object([
            ("$mag", "map".into()),
            ("entries", serde_json::Value::Array(entries)),
        ]))
    }
}

fn canonicalize_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json).collect())
        }
        serde_json::Value::Object(fields) => serde_json::Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, canonicalize_json(value)))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        scalar => scalar,
    }
}

/// `value.to_string()`, but faster: that one goes through a `Formatter` for every piece of text.
pub(crate) fn json_text(value: &serde_json::Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| unreachable!("JSON value serialization is infallible"))
}

fn sort_canonical_json(values: &mut [serde_json::Value]) {
    values.sort_by_cached_key(json_text);
}

fn exact_envelope<'a>(
    value: &'a serde_json::Value,
    tag: &str,
    payload: &str,
    ty: &MagType,
) -> Result<&'a serde_json::Map<String, serde_json::Value>, MagError> {
    let object = value
        .as_object()
        .ok_or_else(|| MagError::Type(format!("expected {tag} envelope for {ty}")))?;
    if object.len() != 2
        || object.get("$mag").and_then(serde_json::Value::as_str) != Some(tag)
        || !object.contains_key(payload)
    {
        return Err(MagError::Type(format!(
            "expected exact {tag} envelope {{$mag, {payload}}} for {ty}"
        )));
    }
    Ok(object)
}

fn reject_duplicate_values(env: &Env, values: &[Value], label: &str) -> Result<(), MagError> {
    for (index, value) in values.iter().enumerate() {
        if values[..index]
            .iter()
            .any(|previous| crate::eval::equal(env, previous, value))
        {
            return Err(MagError::Type(format!(
                "duplicate {label} at position {index}"
            )));
        }
    }
    Ok(())
}

fn reject_duplicate_map_keys(env: &Env, entries: &[(Value, Value)]) -> Result<(), MagError> {
    for (index, (key, _)) in entries.iter().enumerate() {
        if entries[..index]
            .iter()
            .any(|(previous, _)| crate::eval::equal(env, previous, key))
        {
            return Err(MagError::Type(format!(
                "duplicate map key at position {index}"
            )));
        }
    }
    Ok(())
}

/// An object of finished parts. `serde_json::json!` would copy each of them.
pub(crate) fn json_object<const N: usize>(
    fields: [(&str, serde_json::Value); N],
) -> serde_json::Value {
    let mut object = serde_json::Map::with_capacity(N);
    for (name, value) in fields {
        object.insert(name.to_owned(), value);
    }
    serde_json::Value::Object(object)
}

fn concrete_named_body_to_json(
    body: &crate::types::ConcreteNamedBody,
) -> Result<serde_json::Value, MagError> {
    match body {
        crate::types::ConcreteNamedBody::Fields { fields } => Ok(json_object([
            ("kind", "record".into()),
            (
                "fields",
                serde_json::Value::Array(
                    fields
                        .iter()
                        .map(|(name, ty)| {
                            Ok(json_object([
                                ("name", name.clone().into()),
                                ("type", concrete_type_to_json(ty)?),
                            ]))
                        })
                        .collect::<Result<_, MagError>>()?,
                ),
            ),
        ])),
        crate::types::ConcreteNamedBody::Alias { ty } => concrete_type_to_json(ty),
    }
}

pub fn concrete_type_to_json(
    ty: &crate::types::ConcreteType,
) -> Result<serde_json::Value, MagError> {
    use crate::types::ConcreteType;
    let primitive = |name: &str| {
        json_object([
            ("kind", "primitive".into()),
            ("name", name.to_owned().into()),
        ])
    };
    Ok(match ty {
        ConcreteType::JsonValue => primitive("JsonValue"),
        ConcreteType::Unit => primitive("Unit"),
        ConcreteType::Bool => primitive("Bool"),
        ConcreteType::Int => primitive("Int"),
        ConcreteType::Float => primitive("Float"),
        ConcreteType::String => primitive("String"),
        ConcreteType::Named {
            name,
            arguments,
            body,
        } => json_object([
            ("kind", "named".into()),
            ("name", name.clone().into()),
            (
                "arguments",
                serde_json::Value::Array(
                    arguments
                        .iter()
                        .map(concrete_type_to_json)
                        .collect::<Result<_, _>>()?,
                ),
            ),
            ("body", concrete_named_body_to_json(body)?),
        ]),
        ConcreteType::Adt {
            name,
            arguments,
            constructors,
        } => json_object([
            ("kind", "adt".into()),
            ("name", name.clone().into()),
            (
                "arguments",
                serde_json::Value::Array(
                    arguments
                        .iter()
                        .map(concrete_type_to_json)
                        .collect::<Result<_, _>>()?,
                ),
            ),
            (
                "constructors",
                serde_json::Value::Array(
                    constructors
                        .iter()
                        .map(|constructor| {
                            Ok(json_object([
                                ("name", constructor.name.clone().into()),
                                ("payload", concrete_type_to_json(&constructor.payload)?),
                            ]))
                        })
                        .collect::<Result<_, MagError>>()?,
                ),
            ),
        ]),
        ConcreteType::List { item } => json_object([
            ("kind", "list".into()),
            ("item", concrete_type_to_json(item)?),
        ]),
        ConcreteType::Set { item } => json_object([
            ("kind", "set".into()),
            ("item", concrete_type_to_json(item)?),
        ]),
        ConcreteType::Map { key, value } => json_object([
            ("kind", "map".into()),
            ("key", concrete_type_to_json(key)?),
            ("value", concrete_type_to_json(value)?),
        ]),
        ConcreteType::Product { items } => json_object([
            ("kind", "product".into()),
            (
                "items",
                serde_json::Value::Array(
                    items
                        .iter()
                        .map(concrete_type_to_json)
                        .collect::<Result<_, _>>()?,
                ),
            ),
        ]),
    })
}

fn concrete_named_body_from_json(
    value: &serde_json::Value,
) -> Result<crate::types::ConcreteNamedBody, MagError> {
    let Some(object) = value.as_object() else {
        return Ok(crate::types::ConcreteNamedBody::Alias {
            ty: Box::new(concrete_type_from_json(value)?),
        });
    };
    if object.get("kind").and_then(serde_json::Value::as_str) != Some("record") {
        return Ok(crate::types::ConcreteNamedBody::Alias {
            ty: Box::new(concrete_type_from_json(value)?),
        });
    }
    let entries = object
        .get("fields")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| MagError::Type("named record body needs fields".into()))?;
    let mut fields = BTreeMap::new();
    let mut previous: Option<&str> = None;
    for field in entries {
        let field = field
            .as_object()
            .ok_or_else(|| MagError::Type("named field descriptor must be an object".into()))?;
        let name = string_field(field, "name")?;
        if previous.is_some_and(|previous| previous >= name) {
            return Err(MagError::Type(
                "named descriptor fields must be uniquely sorted".into(),
            ));
        }
        previous = Some(name);
        let ty = concrete_type_from_json(
            field
                .get("type")
                .ok_or_else(|| MagError::Type("named descriptor field needs type".into()))?,
        )?;
        fields.insert(name.to_owned(), ty);
    }
    Ok(crate::types::ConcreteNamedBody::Fields { fields })
}

/// Decode the canonical descriptor representation emitted into MAG artifacts.
/// Runtime callers use this before applying the compiler's compatibility
/// relation, so arbitrary Lua tables never become semantic authority.
pub fn concrete_type_from_json(
    value: &serde_json::Value,
) -> Result<crate::types::ConcreteType, MagError> {
    use crate::types::ConcreteType;

    let object = value
        .as_object()
        .ok_or_else(|| MagError::Type("semantic descriptor must be an object".into()))?;
    let kind = string_field(object, "kind")?;
    let descriptor = match kind {
        "primitive" => match string_field(object, "name")? {
            "JsonValue" => ConcreteType::JsonValue,
            "Unit" => ConcreteType::Unit,
            "Bool" => ConcreteType::Bool,
            "Int" => ConcreteType::Int,
            "Float" => ConcreteType::Float,
            "String" => ConcreteType::String,
            name => {
                return Err(MagError::Type(format!(
                    "unknown semantic primitive {name:?}"
                )))
            }
        },
        "named" => ConcreteType::Named {
            name: string_field(object, "name")?.to_owned(),
            arguments: descriptor_list(object, "arguments")?,
            // Compiler artifacts include the body. Separately-owned Lua
            // declarations and direct kernel fixtures name nominal
            // constructors without embedding MAG definitions; those nodes
            // are usable for nominal compatibility but not stable identity.
            body: match object.get("body") {
                Some(body) => concrete_named_body_from_json(body)?,
                None => crate::types::ConcreteNamedBody::Alias {
                    ty: Box::new(ConcreteType::Unit),
                },
            },
        },
        "adt" => {
            let constructors = object
                .get("constructors")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    MagError::Type("ADT semantic descriptor needs constructors".into())
                })?;
            let mut previous: Option<&str> = None;
            let constructors = constructors
                .iter()
                .map(|constructor| {
                    let constructor = constructor.as_object().ok_or_else(|| {
                        MagError::Type("ADT constructor descriptor must be an object".into())
                    })?;
                    let name = string_field(constructor, "name")?;
                    if previous.is_some_and(|previous| previous >= name) {
                        return Err(MagError::Type(
                            "ADT constructors must be uniquely sorted by name".into(),
                        ));
                    }
                    previous = Some(name);
                    Ok(crate::types::ConcreteConstructor {
                        name: name.to_owned(),
                        payload: concrete_type_from_json(constructor.get("payload").ok_or_else(
                            || MagError::Type("ADT constructor descriptor needs payload".into()),
                        )?)?,
                    })
                })
                .collect::<Result<Vec<_>, MagError>>()?;
            if constructors.is_empty() {
                return Err(MagError::Type("ADT descriptor needs constructors".into()));
            }
            ConcreteType::Adt {
                name: string_field(object, "name")?.to_owned(),
                arguments: descriptor_list(object, "arguments")?,
                constructors,
            }
        }
        "list" => ConcreteType::List {
            item: Box::new(concrete_type_from_json(object.get("item").ok_or_else(
                || MagError::Type("list semantic descriptor needs item".into()),
            )?)?),
        },
        "set" => ConcreteType::Set {
            item: Box::new(concrete_type_from_json(object.get("item").ok_or_else(
                || MagError::Type("set semantic descriptor needs item".into()),
            )?)?),
        },
        "map" => ConcreteType::Map {
            key: Box::new(concrete_type_from_json(object.get("key").ok_or_else(
                || MagError::Type("map semantic descriptor needs key".into()),
            )?)?),
            value: Box::new(concrete_type_from_json(object.get("value").ok_or_else(
                || MagError::Type("map semantic descriptor needs value".into()),
            )?)?),
        },
        "record" => {
            return Err(MagError::Type(
                "standalone record semantic descriptors are unsupported".into(),
            ));
        }
        "union" => {
            return Err(MagError::Type(
                "structural union semantic descriptors are unsupported; declare an ADT".into(),
            ));
        }
        "product" => ConcreteType::Product {
            items: descriptor_list(object, "items")?,
        },
        other => {
            return Err(MagError::Type(format!(
                "unknown semantic descriptor kind {other:?}"
            )))
        }
    };
    let canonical = concrete_type_to_json(&descriptor)?;
    if canonical != fill_missing_named_bodies(value) {
        return Err(MagError::Type(
            "semantic descriptor is not in canonical compiler form".into(),
        ));
    }
    Ok(descriptor)
}

fn fill_missing_named_bodies(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(fill_missing_named_bodies).collect())
        }
        serde_json::Value::Object(object) => {
            let mut object = object
                .iter()
                .map(|(key, value)| (key.clone(), fill_missing_named_bodies(value)))
                .collect::<serde_json::Map<_, _>>();
            if object.get("kind").and_then(serde_json::Value::as_str) == Some("named")
                && !object.contains_key("body")
            {
                object.insert(
                    "body".into(),
                    serde_json::json!({"kind":"primitive","name":"Unit"}),
                );
            }
            serde_json::Value::Object(object)
        }
        scalar => scalar.clone(),
    }
}

fn string_field<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<&'a str, MagError> {
    object
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| MagError::Type(format!("semantic descriptor needs string {field}")))
}

fn descriptor_list(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<Vec<crate::types::ConcreteType>, MagError> {
    object
        .get(field)
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| MagError::Type(format!("semantic descriptor needs list {field}")))?
        .iter()
        .map(concrete_type_from_json)
        .collect()
}

pub(crate) fn project_json_value(value: &serde_json::Value) -> Value {
    match value {
        serde_json::Value::Null => Value::Unit,
        serde_json::Value::Bool(value) => Value::Bool(*value),
        serde_json::Value::Number(value) => value
            .as_i64()
            .map(Value::Int)
            .or_else(|| value.as_f64().map(Value::Float))
            .unwrap_or_else(|| {
                Value::JsonValue(Arc::new(serde_json::Value::Number(value.clone())))
            }),
        serde_json::Value::String(value) => Value::Str(value.as_str().into()),
        serde_json::Value::Array(values) => {
            Value::List(Arc::new(values.iter().map(project_json_value).collect()))
        }
        serde_json::Value::Object(_) => Value::JsonValue(Arc::new(value.clone())),
    }
}

fn decode_field_values(
    env: &Env,
    value: &serde_json::Value,
    fields: &BTreeMap<String, MagType>,
    owner: &MagType,
) -> Result<Value, MagError> {
    let object = value
        .as_object()
        .ok_or_else(|| MagError::Type(format!("expected {owner}")))?;
    Ok(env.fresh(Value::Fields(Arc::new(
        fields
            .iter()
            .map(|(key, field_type)| {
                let field = object
                    .get(key)
                    .ok_or_else(|| MagError::Type(format!("missing field {key} for {owner}")))?;
                Ok((key.clone(), decode_typed_value(env, field, field_type)?))
            })
            .collect::<Result<BTreeMap<_, _>, MagError>>()?,
    ))))
}

/// Reads JSON data as a value of type `ty`. Fields that a record type doesn't
/// have are left out.
pub(crate) fn decode_typed_value(
    env: &Env,
    value: &serde_json::Value,
    ty: &MagType,
) -> Result<Value, MagError> {
    let decoded = match ty {
        MagType::Named(name, args) => {
            let decl = env
                .type_decl(name)
                .ok_or_else(|| MagError::Type(format!("unknown nominal type {name}")))?;
            let substitution = decl.substitution(args);
            match &decl.body {
                TypeDeclBody::Fields(FieldTypes { types: fields, .. }) => Value::Typed(
                    std::sync::Arc::new(decode_field_values(
                        env,
                        value,
                        &fields
                            .iter()
                            .map(|(name, field)| (name.clone(), field.substitute(&substitution)))
                            .collect(),
                        ty,
                    )?),
                    Arc::new(ty.clone()),
                ),
                TypeDeclBody::TransparentAlias(body) | TypeDeclBody::Alias(body) => Value::Typed(
                    std::sync::Arc::new(decode_typed_value(
                        env,
                        value,
                        &body.substitute(&substitution),
                    )?),
                    Arc::new(ty.clone()),
                ),
                TypeDeclBody::Adt(constructors) => {
                    let object = value
                        .as_object()
                        .ok_or_else(|| MagError::Type(format!("expected ADT envelope for {ty}")))?;
                    if object.len() != 2
                        || !object.contains_key("constructor")
                        || !object.contains_key("value")
                    {
                        return Err(MagError::Type(format!(
                            "expected exact ADT envelope {{constructor, value}} for {ty}"
                        )));
                    }
                    let constructor_name = object
                        .get("constructor")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| MagError::Type("ADT constructor must be a string".into()))?;
                    let constructor = constructors
                        .iter()
                        .find(|constructor| constructor.id.name == constructor_name)
                        .ok_or_else(|| {
                            MagError::Type(format!(
                                "constructor {constructor_name} is not a member of {ty}"
                            ))
                        })?;
                    let payload_type = constructor.payload.substitute(&substitution);
                    Value::Adt {
                        owner: Arc::new(ty.clone()),
                        constructor: Arc::new(constructor.id.clone()),
                        payload: std::sync::Arc::new(decode_typed_value(
                            env,
                            object
                                .get("value")
                                .ok_or_else(|| MagError::Type("ADT envelope needs value".into()))?,
                            &payload_type,
                        )?),
                    }
                }
                TypeDeclBody::Native => {
                    return Err(MagError::Type(format!(
                        "native type {name} cannot be decoded as a nominal value"
                    )))
                }
            }
        }
        MagType::List(item) => Value::List(Arc::new(
            value
                .as_array()
                .ok_or_else(|| MagError::Type(format!("expected {ty}")))?
                .iter()
                .map(|entry| decode_typed_value(env, entry, item))
                .collect::<Result<_, _>>()?,
        )),
        MagType::Set(item) => {
            let object = exact_envelope(value, "set", "items", ty)?;
            let values = object
                .get("items")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| MagError::Type(format!("set items must be an array for {ty}")))?;
            let decoded = values
                .iter()
                .map(|entry| decode_typed_value(env, entry, item))
                .collect::<Result<Vec<_>, _>>()?;
            reject_duplicate_values(env, &decoded, "set item")?;
            Value::Set(Arc::new(decoded))
        }
        MagType::Map(key, item) if key.as_ref() == &MagType::String => Value::Map(Arc::new(
            value
                .as_object()
                .ok_or_else(|| MagError::Type(format!("expected {ty}")))?
                .iter()
                .map(|(key, entry)| {
                    Ok((
                        Value::Str(key.as_str().into()),
                        decode_typed_value(env, entry, item)?,
                    ))
                })
                .collect::<Result<Vec<_>, MagError>>()?,
        )),
        MagType::Map(key, item) => {
            let object = exact_envelope(value, "map", "entries", ty)?;
            let entries = object
                .get("entries")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| MagError::Type(format!("map entries must be an array for {ty}")))?;
            let decoded = entries
                .iter()
                .map(|entry| {
                    let pair =
                        entry
                            .as_array()
                            .filter(|pair| pair.len() == 2)
                            .ok_or_else(|| {
                                MagError::Type(format!("map entry must be [key, value] for {ty}"))
                            })?;
                    Ok((
                        decode_typed_value(env, &pair[0], key)?,
                        decode_typed_value(env, &pair[1], item)?,
                    ))
                })
                .collect::<Result<Vec<_>, MagError>>()?;
            reject_duplicate_map_keys(env, &decoded)?;
            Value::Map(Arc::new(decoded))
        }
        MagType::Product(components) => {
            let values = value
                .as_array()
                .ok_or_else(|| MagError::Type(format!("expected ordered tuple {ty}")))?;
            if values.len() != components.len() {
                return Err(MagError::Type(format!(
                    "expected {} tuple positions for {ty}, got {}",
                    components.len(),
                    values.len()
                )));
            }
            Value::Product(std::sync::Arc::new(
                values
                    .iter()
                    .zip(components)
                    .map(|(position, component)| decode_typed_value(env, position, component))
                    .collect::<Result<_, _>>()?,
            ))
        }
        MagType::JsonValue => Value::JsonValue(Arc::new(value.clone())),
        MagType::Float => Value::Float(
            value
                .as_f64()
                .ok_or_else(|| MagError::Type(format!("expected {ty}")))?,
        ),
        MagType::Int => Value::Int(
            value
                .as_number()
                .and_then(json_number_to_i64)
                .ok_or_else(|| MagError::Type(format!("expected {ty}")))?,
        ),
        MagType::Unit => {
            if !value.is_null() {
                return Err(MagError::Type(format!("expected {ty}")));
            }
            Value::Unit
        }
        MagType::Bool => Value::Bool(
            value
                .as_bool()
                .ok_or_else(|| MagError::Type(format!("expected {ty}")))?,
        ),
        MagType::String => Value::Str(
            value
                .as_str()
                .map(Into::into)
                .ok_or_else(|| MagError::Type(format!("expected {ty}")))?,
        ),
        unsupported => {
            return Err(MagError::Type(format!(
                "{unsupported} is not representable as typed runtime JSON"
            )))
        }
    };
    Ok(if matches!(ty, MagType::Map(_, _) | MagType::Set(_)) {
        Value::Typed(Arc::new(decoded), Arc::new(ty.clone()))
    } else {
        decoded
    })
}

#[cfg(test)]
mod tests;
