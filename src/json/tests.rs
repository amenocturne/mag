use super::*;
use crate::types::{ConcreteNamedBody, ConcreteType};

fn env_with_fields(name: &str, fields: BTreeMap<String, MagType>) -> Env {
    let mut env = Env::new();
    env.define(
        name,
        Value::TypeDecl(Arc::new(crate::checked::TypeDecl {
            name: format!("main.{name}"),
            params: vec![],
            body: TypeDeclBody::Fields(FieldTypes::sorted(fields)),
        })),
    );
    env
}

#[test]
fn typed_int_accepts_provider_integer_notation_and_rejects_non_ints() {
    let env = Env::new();
    assert!(matches!(
        decode_typed_value(&env, &serde_json::json!(1.0), &MagType::Int).unwrap(),
        Value::Int(1)
    ));
    for value in [
        serde_json::json!(1.5),
        serde_json::from_str::<serde_json::Value>("9223372036854775808.0").unwrap(),
    ] {
        assert!(decode_typed_value(&env, &value, &MagType::Int).is_err());
    }
}

#[test]
fn typed_int_canonicalizes_provider_integer_notation_recursively() {
    let env = env_with_fields("Item", BTreeMap::from([("value".into(), MagType::Int)]));
    let ty = MagType::List(Box::new(MagType::Named("main.Item".into(), vec![])));
    let value = serde_json::json!([{"value": 1.0}]);
    let decoded = decode_typed_value(&env, &value, &ty).unwrap();
    let Value::List(items) = decoded else {
        panic!("expected typed list");
    };
    let Value::Typed(value, _) = &items[0] else {
        panic!("expected named value");
    };
    let Value::Fields(fields, _) = value.as_ref() else {
        panic!("expected named fields");
    };
    assert!(matches!(fields.get("value"), Some(Value::Int(1))));
}

#[test]
fn typed_primitives_reject_wrong_json_shapes_recursively() {
    let env = Env::new();
    for (value, ty) in [
        (serde_json::json!("true"), MagType::Bool),
        (serde_json::json!(true), MagType::String),
        (serde_json::json!({}), MagType::Unit),
    ] {
        assert!(decode_typed_value(&env, &value, &ty).is_err());
    }

    let env = env_with_fields(
        "Nested",
        BTreeMap::from([
            ("enabled".into(), MagType::Bool),
            ("label".into(), MagType::String),
            ("marker".into(), MagType::Unit),
        ]),
    );
    let nested = MagType::List(Box::new(MagType::Named("main.Nested".into(), vec![])));
    for value in [
        serde_json::json!([{"enabled":"true","label":"ok","marker":null}]),
        serde_json::json!([{"enabled":true,"label":7,"marker":null}]),
        serde_json::json!([{"enabled":true,"label":"ok","marker":false}]),
    ] {
        assert!(decode_typed_value(&env, &value, &nested).is_err());
    }
}

#[test]
fn json_values_are_canonicalized_recursively_at_artifact_serialization() {
    let env = Env::new();
    let first = serde_json::from_str(r#"{"z":{"b":2,"a":1},"a":0}"#).unwrap();
    let second = serde_json::from_str(r#"{"a":0,"z":{"a":1,"b":2}}"#).unwrap();
    let first = value_to_json(&env, &Value::JsonValue(Arc::new(first))).unwrap();
    let second = value_to_json(&env, &Value::JsonValue(Arc::new(second))).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.to_string(), r#"{"a":0,"z":{"a":1,"b":2}}"#);
}

#[test]
fn non_finite_floats_are_rejected_before_json_serialization() {
    let env = Env::new();
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let error = value_to_json(&env, &Value::Float(value)).unwrap_err();
        assert!(error.to_string().contains("non-finite Float"));
    }
    assert_eq!(
        value_to_json(&env, &Value::Float(f64::MAX)).unwrap(),
        serde_json::json!(f64::MAX)
    );
}

#[test]
fn canonical_semantic_descriptors_round_trip_and_reject_forged_shape() {
    let descriptor = ConcreteType::Named {
        name: "main.Payload".into(),
        arguments: vec![],
        body: ConcreteNamedBody::Fields {
            fields: BTreeMap::from([("value".into(), ConcreteType::Int)]),
        },
    };
    let encoded = concrete_type_to_json(&descriptor).unwrap();
    assert_eq!(concrete_type_from_json(&encoded).unwrap(), descriptor);

    let mut forged = encoded;
    forged
        .as_object_mut()
        .unwrap()
        .insert("wire".into(), serde_json::json!("not-semantic"));
    assert!(concrete_type_from_json(&forged).is_err());
    let structural_union = serde_json::json!({
        "kind": "union",
        "items": [
            {"kind":"primitive","name":"Int"},
            {"kind":"primitive","name":"String"}
        ]
    });
    let error = concrete_type_from_json(&structural_union)
        .unwrap_err()
        .to_string();
    assert!(error.contains("structural union semantic descriptors are unsupported"));

    let standalone_record = serde_json::json!({
        "kind": "record",
        "fields": [{
            "name": "value",
            "type": {"kind":"primitive","name":"Int"}
        }]
    });
    let error = concrete_type_from_json(&standalone_record)
        .unwrap_err()
        .to_string();
    assert!(error.contains("standalone record semantic descriptors are unsupported"));
}

#[test]
fn semantic_descriptor_json_preserves_the_canonical_wire_order() {
    let descriptor = ConcreteType::Named {
        name: "<program>.Score".into(),
        arguments: vec![],
        body: ConcreteNamedBody::Fields {
            fields: BTreeMap::from([
                ("accepted".into(), ConcreteType::Bool),
                ("label".into(), ConcreteType::String),
            ]),
        },
    };

    assert_eq!(
        concrete_type_to_json(&descriptor).unwrap().to_string(),
        r#"{"kind":"named","name":"<program>.Score","arguments":[],"body":{"kind":"record","fields":[{"name":"accepted","type":{"kind":"primitive","name":"Bool"}},{"name":"label","type":{"kind":"primitive","name":"String"}}]}}"#
    );
    assert_eq!(
        descriptor.stable_id().as_str(),
        "sha256:9cc547989ecbe7d3ee62126b96c367890bd40c4939f5b22735a68121632513ac"
    );
}

#[test]
fn collection_wire_forms_are_canonical_and_reject_duplicates() {
    let env = Env::new();
    let map = Value::Map(Arc::new(vec![
        (Value::Int(2), Value::Str("b".into())),
        (Value::Int(1), Value::Str("a".into())),
    ]));
    assert_eq!(
        value_to_json(&env, &map).unwrap(),
        serde_json::json!({"$mag":"map","entries":[[1,"a"],[2,"b"]]})
    );
    let set = Value::Set(Arc::new(vec![Value::Int(2), Value::Int(1)]));
    assert_eq!(
        value_to_json(&env, &set).unwrap(),
        serde_json::json!({"$mag":"set","items":[1,2]})
    );

    let duplicate_map = serde_json::json!({"$mag":"map","entries":[[1,"a"],[1,"b"]]});
    assert!(decode_typed_value(
        &env,
        &duplicate_map,
        &MagType::Map(Box::new(MagType::Int), Box::new(MagType::String))
    )
    .is_err());
    let duplicate_set = serde_json::json!({"$mag":"set","items":[1,1]});
    assert!(
        decode_typed_value(&env, &duplicate_set, &MagType::Set(Box::new(MagType::Int))).is_err()
    );
}

#[test]
fn fields_that_a_record_type_lacks_are_left_out() {
    let env = env_with_fields("Payload", BTreeMap::from([("value".into(), MagType::Int)]));
    let ty = MagType::Named("main.Payload".into(), vec![]);
    let decoded =
        decode_typed_value(&env, &serde_json::json!({"value": 1, "extra": 2}), &ty).unwrap();
    assert_eq!(
        value_to_json(&env, &decoded).unwrap(),
        serde_json::json!({"value": 1})
    );
}

#[test]
fn native_collection_wire_and_schema_agree_recursively() {
    let env = Env::new();
    let cases = [
        (
            MagType::Map(Box::new(MagType::Int), Box::new(MagType::String)),
            serde_json::json!({"$mag":"map","entries":[]}),
        ),
        (
            MagType::Map(Box::new(MagType::String), Box::new(MagType::Int)),
            serde_json::json!({}),
        ),
        (
            MagType::Set(Box::new(MagType::Int)),
            serde_json::json!({"$mag":"set","items":[]}),
        ),
        (
            MagType::Map(
                Box::new(MagType::Set(Box::new(MagType::Int))),
                Box::new(MagType::Bool),
            ),
            serde_json::json!({"$mag":"map","entries":[[{"$mag":"set","items":[1,2]},true]]}),
        ),
    ];
    for (ty, wire) in cases {
        let schema = crate::schema::TypeSchema::reify(&env, &ty).unwrap();
        assert!(schema.validate_json(&wire.to_string()).ok, "{ty}: {wire}");
        let value = decode_typed_value(&env, &wire, &ty).unwrap();
        assert_eq!(value_to_json(&env, &value).unwrap(), wire, "{ty}");
    }
    for (ty, wire) in [
        (
            MagType::Set(Box::new(MagType::Set(Box::new(MagType::Int)))),
            serde_json::json!({"$mag":"set","items":[{"$mag":"set","items":[1,2]},{"$mag":"set","items":[2,1]}]}),
        ),
        (
            MagType::Map(
                Box::new(MagType::Set(Box::new(MagType::Int))),
                Box::new(MagType::Bool),
            ),
            serde_json::json!({"$mag":"map","entries":[[{"$mag":"set","items":[1,2]},true],[{"$mag":"set","items":[2,1]},false]]}),
        ),
        (
            MagType::Set(Box::new(MagType::Float)),
            serde_json::json!({"$mag":"set","items":[1,1.0]}),
        ),
    ] {
        assert!(
            decode_typed_value(&env, &wire, &ty).is_err(),
            "decoder accepted {wire}"
        );
        assert!(
            !crate::schema::TypeSchema::reify(&env, &ty)
                .unwrap()
                .validate_json(&wire.to_string())
                .ok,
            "schema accepted {wire}"
        );
    }
    let signed_zeros = serde_json::json!({"$mag":"set","items":[0.0,-0.0]});
    let ty = MagType::Set(Box::new(MagType::Float));
    assert!(decode_typed_value(&env, &signed_zeros, &ty).is_ok());
    assert!(
        crate::schema::TypeSchema::reify(&env, &ty)
            .unwrap()
            .validate_json(&signed_zeros.to_string())
            .ok
    );
}

#[test]
fn canonical_text_is_the_json_of_a_value_with_sorted_keys() {
    let env = Env::new();
    let named = |name: &str, body| ConcreteType::Named {
        name: name.into(),
        arguments: vec![ConcreteType::Int, ConcreteType::JsonValue],
        body,
    };
    let list = |item| ConcreteType::List {
        item: Box::new(item),
    };
    let record = named(
        "a \"quoted\" name",
        ConcreteNamedBody::Fields {
            fields: BTreeMap::from([
                ("first".into(), ConcreteType::Bool),
                ("second".into(), list(ConcreteType::Float)),
            ]),
        },
    );
    let alias = named(
        "main.Alias",
        ConcreteNamedBody::Alias {
            ty: Box::new(ConcreteType::Map {
                key: Box::new(ConcreteType::String),
                value: Box::new(ConcreteType::Set {
                    item: Box::new(ConcreteType::Unit),
                }),
            }),
        },
    );
    let member = |name: &str, payload| crate::types::ConcreteConstructor {
        name: name.into(),
        payload,
    };
    let adt = ConcreteType::Adt {
        name: "main.Choice".into(),
        arguments: vec![],
        constructors: vec![
            member("One", record.clone()),
            member(
                "Two",
                ConcreteType::Product {
                    items: vec![record.clone(), alias],
                },
            ),
        ],
    };
    let schema = crate::schema::TypeSchema::from_concrete(&record).unwrap();
    let descriptor = Value::TypeDescriptor(Arc::new(adt));
    let map = Value::Map(Arc::new(vec![
        (Value::Str("b".into()), Value::Unit),
        (Value::Str("a".into()), descriptor.clone()),
    ]));
    let map_type = MagType::Map(Box::new(MagType::Int), Box::new(MagType::Unit));
    let fields = BTreeMap::from([
        (
            "empty".into(),
            Value::Fields(Arc::default(), env.fresh_origin()),
        ),
        ("floats".into(), {
            let items = vec![Value::Float(1.0), Value::Float(-0.0), Value::Int(-3)];
            Value::List(Arc::new(items))
        }),
        ("json".into(), {
            let json = serde_json::json!({"z": [{"y": 1, "x": 2}], "a": null});
            Value::JsonValue(Arc::new(json))
        }),
        ("map".into(), map.clone()),
        ("nothing".into(), Value::List(Arc::default())),
        (
            "packed".into(),
            Value::PackedValue(Arc::new(map), env.fresh_origin()),
        ),
        ("schema".into(), Value::TypeSchema(Arc::new(schema))),
        ("set".into(), {
            let items = vec![descriptor, Value::TypeTag(Arc::new(ConcreteType::Int))];
            Value::Set(Arc::new(items))
        }),
        ("text".into(), Value::Str("\"é\\\n\u{1}".into())),
        ("typed".into(), {
            Value::Typed(Arc::new(Value::Map(Arc::default())), Arc::new(map_type))
        }),
        ("variant".into(), {
            Value::Adt {
                owner: Arc::new(MagType::Unit),
                constructor: Arc::new(crate::checked::ConstructorDeclarationId {
                    owner: "main.Choice".into(),
                    name: "One".into(),
                }),
                payload: Arc::new(Value::Bool(true)),
            }
        }),
    ]);
    let value = Value::Fields(Arc::new(fields), env.fresh_origin());
    let json = canonicalize_json(value_to_json(&env, &value).unwrap());
    assert_eq!(canonical_text(&env, &value).unwrap(), json.to_string());
}
