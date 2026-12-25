use super::*;

#[test]
fn strict_nested_validation_reports_precise_paths() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Fields {
            fields: vec![SchemaField {
                name: "tasks".into(),
                schema: SchemaType::List {
                    item: Box::new(SchemaType::Fields {
                        fields: vec![SchemaField {
                            name: "description".into(),
                            schema: SchemaType::String,
                        }],
                    }),
                },
            }],
        },
    };
    let result = schema.validate_json(r#"{"tasks":[{"description":4,"extra":true}]}"#);
    assert!(!result.ok);
    assert!(result
        .violations
        .iter()
        .any(|v| v.path == "$.tasks[0].description"));
    assert!(result
        .violations
        .iter()
        .any(|v| v.path == "$.tasks[0].extra"));
}

#[test]
fn fenced_json_is_not_bare_json() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::String,
    };
    let result = schema.validate_json("```json\n\"x\"\n```");
    assert_eq!(result.error.unwrap().kind, "malformed_json");
}

#[test]
fn validates_maps_unions_and_missing_fields() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Fields {
            fields: vec![
                SchemaField {
                    name: "labels".into(),
                    schema: SchemaType::Map {
                        key: Box::new(SchemaType::String),
                        value: Box::new(SchemaType::Int),
                    },
                },
                SchemaField {
                    name: "choice".into(),
                    schema: SchemaType::Union {
                        variants: vec![
                            SchemaVariant {
                                tag: "sha256:text".into(),
                                schema: SchemaType::String,
                            },
                            SchemaVariant {
                                tag: "sha256:flag".into(),
                                schema: SchemaType::Bool,
                            },
                        ],
                    },
                },
            ],
        },
    };
    assert!(
        schema
            .validate_json(r#"{"labels":{"a":1},"choice":{"type":"sha256:flag","value":true}}"#)
            .ok
    );
    let invalid = schema.validate_json(r#"{"labels":{"a":"one"}}"#);
    assert!(invalid.violations.iter().any(|v| v.path == "$.labels.a"));
    assert!(invalid
        .violations
        .iter()
        .any(|v| v.path == "$.choice" && v.code == "missing_field"));
}

#[test]
fn nominal_adts_require_exact_constructor_envelopes_and_decode_providers() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Adt {
            name: "main.Result".into(),
            owner_id: "sha256:owner".into(),
            constructors: vec![
                SchemaConstructor {
                    name: "Error".into(),
                    schema: SchemaType::String,
                },
                SchemaConstructor {
                    name: "Ok".into(),
                    schema: SchemaType::Int,
                },
            ],
        },
    };
    assert!(
        schema
            .validate_json(r#"{"constructor":"Ok","value":42}"#)
            .ok
    );
    for invalid in [
        r#"{"constructor":"Ok"}"#,
        r#"{"constructor":"Ok","value":42,"extra":true}"#,
        r#"{"constructor":"Other","value":42}"#,
        r#"{"constructor":"Ok","value":"wrong"}"#,
    ] {
        assert!(!schema.validate_json(invalid).ok, "{invalid}");
    }
    let provider = schema.to_provider_schema().unwrap();
    assert_eq!(
        provider.schema["properties"]["value"]["anyOf"][1]["properties"]["constructor"]["enum"],
        serde_json::json!(["Ok"])
    );
    let decoded = schema.validate_provider_json(r#"{"value":{"constructor":"Ok","value":42.0}}"#);
    assert!(decoded.ok, "{:?}", decoded.violations);
    assert_eq!(
        decoded.value.unwrap(),
        serde_json::json!({"constructor":"Ok","value":42})
    );

    let old = TypeSchema {
        version: 1,
        root: SchemaType::String,
    };
    assert_eq!(
        old.validate_json(r#""value""#).error.unwrap().kind,
        "unsupported_schema_version"
    );
}

#[test]
fn unresolved_variables_cannot_cross_the_schema_boundary() {
    let error = TypeSchema::reify(&Env::new(), &MagType::Var("T".into()))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("nothing says what the type parameter T is"),
        "{error}"
    );
}

#[test]
fn provider_json_schema_preserves_records_lists_and_nominal_identity() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Named {
            name: "TaskPlan".into(),
            body: Box::new(SchemaType::Fields {
                fields: vec![SchemaField {
                    name: "steps".into(),
                    schema: SchemaType::List {
                        item: Box::new(SchemaType::String),
                    },
                }],
            }),
        },
    };
    let json = schema.to_json_schema();
    assert_eq!(json["title"], "TaskPlan");
    assert_eq!(json["properties"]["steps"]["type"], "array");
    assert_eq!(json["properties"]["steps"]["items"]["type"], "string");
    assert_eq!(json["required"], serde_json::json!(["steps"]));
    assert_eq!(json["additionalProperties"], false);
}

#[test]
fn unit_empty_collections_and_float_are_strict() {
    let unit = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Unit,
    };
    assert!(unit.validate_json("null").ok);
    assert!(!unit.validate_json("false").ok);

    let empty_record = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Fields { fields: vec![] },
    };
    assert!(empty_record.validate_json("{}").ok);
    assert!(!empty_record.validate_json(r#"{"extra":1}"#).ok);

    let list = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::List {
            item: Box::new(SchemaType::String),
        },
    };
    assert!(list.validate_json("[]").ok);

    let float = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Float,
    };
    assert!(float.validate_json("1.5").ok);
    assert!(float.validate_json("1").ok);
}

#[test]
fn tagged_sums_require_exact_envelopes_and_selected_payloads() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Union {
            variants: vec![
                SchemaVariant {
                    tag: "sha256:x".into(),
                    schema: SchemaType::Fields {
                        fields: vec![SchemaField {
                            name: "value".into(),
                            schema: SchemaType::Int,
                        }],
                    },
                },
                SchemaVariant {
                    tag: "sha256:y".into(),
                    schema: SchemaType::Fields {
                        fields: vec![SchemaField {
                            name: "value".into(),
                            schema: SchemaType::Int,
                        }],
                    },
                },
            ],
        },
    };
    assert!(
        schema
            .validate_json(r#"{"type":"sha256:y","value":{"value":1}}"#)
            .ok
    );
    for invalid in [
        r#"{"value":{"value":1}}"#,
        r#"{"type":"sha256:y"}"#,
        r#"{"type":"sha256:y","value":{"value":1},"extra":true}"#,
        r#"{"type":"sha256:forged","value":{"value":1}}"#,
        r#"{"type":"sha256:y","value":{"value":"wrong"}}"#,
        r#"{"value":1}"#,
    ] {
        assert!(!schema.validate_json(invalid).ok, "{invalid}");
    }
    let provider = schema.to_json_schema();
    assert_eq!(
        provider["oneOf"][1]["properties"]["type"]["const"],
        "sha256:y"
    );
    assert_eq!(provider["oneOf"][1]["additionalProperties"], false);
}

#[test]
fn provider_schema_wraps_union_roots_and_decodes_without_semantic_loss() {
    let union = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Union {
            variants: vec![SchemaVariant {
                tag: "sha256:answer".into(),
                schema: SchemaType::Named {
                    name: "TextAnswer".into(),
                    body: Box::new(SchemaType::Fields {
                        fields: vec![SchemaField {
                            name: "content".into(),
                            schema: SchemaType::String,
                        }],
                    }),
                },
            }],
        },
    };
    let provider = union.to_provider_schema().unwrap();
    assert_eq!(provider.schema["type"], "object");
    assert_eq!(provider.schema["required"], serde_json::json!(["value"]));
    assert_eq!(provider.schema["additionalProperties"], false);
    assert_eq!(
        provider.schema["properties"]["value"]["anyOf"][0]["properties"]["type"]["enum"],
        serde_json::json!(["sha256:answer"])
    );
    let decoded = union
        .validate_provider_json(r#"{"value":{"type":"sha256:answer","value":{"content":"done"}}}"#);
    assert!(decoded.ok, "{:?}", decoded.violations);
    assert_eq!(decoded.value.unwrap()["value"]["content"], "done");
}

#[test]
fn provider_schema_wraps_records_once_even_when_the_record_has_a_value_field() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Named {
            name: "ValueRecord".into(),
            body: Box::new(SchemaType::Fields {
                fields: vec![SchemaField {
                    name: "value".into(),
                    schema: SchemaType::String,
                }],
            }),
        },
    };
    let authored_schema = schema.clone();

    let provider = schema.to_provider_schema().unwrap();
    assert_eq!(schema, authored_schema);
    assert_eq!(schema.version, SCHEMA_VERSION);
    assert_eq!(provider.schema["required"], serde_json::json!(["value"]));
    assert_eq!(
        provider.schema["properties"]["value"]["required"],
        serde_json::json!(["value"])
    );
    assert_eq!(
        provider.schema["properties"]["value"]["properties"]["value"]["type"],
        "string"
    );

    let decoded = schema.validate_provider_json(r#"{"value":{"value":"nested"}}"#);
    assert!(decoded.ok, "{:?}", decoded.violations);
    assert_eq!(decoded.value, Some(serde_json::json!({"value": "nested"})));
}

#[test]
fn provider_envelope_is_exact_and_inner_errors_use_semantic_root_paths() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Fields {
            fields: vec![SchemaField {
                name: "name".into(),
                schema: SchemaType::String,
            }],
        },
    };

    for source in [
        r#"{"name":"direct"}"#,
        r#"{"value":{"name":"nested"},"extra":true}"#,
        r#"[]"#,
        r#"null"#,
    ] {
        let validation = schema.validate_provider_json(source);
        assert_eq!(validation.violations.len(), 1, "{source}: {validation:?}");
        let violation = &validation.violations[0];
        assert_eq!(violation.path, "$", "{source}");
        assert_eq!(violation.code, "invalid_provider_envelope", "{source}");
    }

    let inner = schema.validate_provider_json(r#"{"value":{"name":42}}"#);
    assert_eq!(inner.violations.len(), 1, "{inner:?}");
    assert_eq!(inner.violations[0].path, "$.name");
    assert_eq!(inner.violations[0].code, "wrong_type");
}

#[test]
fn provider_schema_wraps_unit_and_removes_exactly_one_envelope() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Unit,
    };
    let provider = schema.to_provider_schema().unwrap();
    assert_eq!(provider.schema["properties"]["value"]["type"], "null");
    assert_eq!(
        schema.validate_provider_json(r#"{"value":null}"#).value,
        Some(Value::Null)
    );
    assert!(!schema.validate_provider_json("null").ok);
    assert!(
        !schema
            .validate_provider_json(r#"{"value":{"value":null}}"#)
            .ok
    );
}

#[test]
fn provider_schema_covers_nested_records_products_lists_and_option_sums() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Named {
            name: "Envelope".into(),
            body: Box::new(SchemaType::Fields {
                fields: vec![
                    SchemaField {
                        name: "items".into(),
                        schema: SchemaType::List {
                            item: Box::new(SchemaType::Product {
                                components: vec![SchemaType::String, SchemaType::Int],
                            }),
                        },
                    },
                    SchemaField {
                        name: "optional".into(),
                        schema: SchemaType::Union {
                            variants: vec![
                                SchemaVariant {
                                    tag: "Some".into(),
                                    schema: SchemaType::Named {
                                        name: "Some".into(),
                                        body: Box::new(SchemaType::String),
                                    },
                                },
                                SchemaVariant {
                                    tag: "None".into(),
                                    schema: SchemaType::Named {
                                        name: "None".into(),
                                        body: Box::new(SchemaType::Unit),
                                    },
                                },
                            ],
                        },
                    },
                ],
            }),
        },
    };
    let provider = schema.to_provider_schema().unwrap();
    assert_eq!(provider.schema["type"], "object");
    assert_eq!(provider.schema["additionalProperties"], false);
    assert_eq!(provider.schema["required"], serde_json::json!(["value"]));
    let record = &provider.schema["properties"]["value"];
    assert_eq!(record["required"], serde_json::json!(["items", "optional"]));
    assert_eq!(
        record["properties"]["items"]["items"]["properties"]["1"]["type"],
        "integer"
    );
    assert_eq!(
        record["properties"]["optional"]["anyOf"][1]["properties"]["value"]["type"],
        "null"
    );
}

#[test]
fn provider_schema_lowers_maps_products_and_rejects_unconstrained_json() {
    let map = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Map {
            key: Box::new(SchemaType::String),
            value: Box::new(SchemaType::Int),
        },
    };
    let provider = map.to_provider_schema().unwrap();
    assert_eq!(provider.schema["properties"]["value"]["type"], "array");
    assert_eq!(
        provider.schema["properties"]["value"]["items"]["additionalProperties"],
        false
    );
    let decoded = map
        .validate_provider_json(r#"{"value":[{"key":"one","value":1},{"key":"two","value":2}]}"#);
    assert!(decoded.ok, "{:?}", decoded.violations);
    assert_eq!(
        decoded.value.unwrap(),
        serde_json::json!({"one": 1, "two": 2})
    );
    assert!(
        !map.validate_provider_json(
            r#"{"value":[{"key":"same","value":1},{"key":"same","value":2}]}"#,
        )
        .ok
    );

    let product = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Product {
            components: vec![SchemaType::String, SchemaType::Bool],
        },
    };
    let provider = product.to_provider_schema().unwrap();
    assert_eq!(provider.schema["properties"]["value"]["type"], "object");
    assert_eq!(
        provider.schema["properties"]["value"]["required"],
        serde_json::json!(["0", "1"])
    );
    let decoded = product.validate_provider_json(r#"{"value":{"0":"x","1":true}}"#);
    assert_eq!(decoded.value.unwrap(), serde_json::json!(["x", true]));

    let json = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::JsonValue,
    };
    assert!(json
        .to_provider_schema()
        .unwrap_err()
        .to_string()
        .contains("no faithful"));
}

#[test]
fn provider_schema_error_reports_nested_semantic_path() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Named {
            name: "example.api.AgentError".into(),
            body: Box::new(SchemaType::Fields {
                fields: vec![SchemaField {
                    name: "last_output".into(),
                    schema: SchemaType::JsonValue,
                }],
            }),
        },
    };
    let error = schema.to_provider_schema().unwrap_err().to_string();
    assert!(
        error.contains("$(example.api.AgentError).last_output"),
        "{error}"
    );
}

#[test]
fn provider_schema_int_bounds_and_float_validation_match_decoder() {
    let int = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Int,
    };
    let provider = int.to_provider_schema().unwrap();
    assert_eq!(provider.schema["properties"]["value"]["minimum"], i64::MIN);
    assert_eq!(provider.schema["properties"]["value"]["maximum"], i64::MAX);
    for (source, expected) in [
        (r#"{"value":1.0}"#, Some(serde_json::json!(1))),
        (
            r#"{"value":-9223372036854775808}"#,
            Some(serde_json::json!(i64::MIN)),
        ),
        (
            r#"{"value":9223372036854775807}"#,
            Some(serde_json::json!(i64::MAX)),
        ),
        (r#"{"value":1.5}"#, None),
        (r#"{"value":9223372036854775808}"#, None),
    ] {
        let validation = int.validate_provider_json(source);
        assert_eq!(validation.value, expected, "{source}: {validation:?}");
    }

    let float = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Float,
    };
    let provider = float.to_provider_schema().unwrap();
    assert_eq!(provider.schema["properties"]["value"]["minimum"], f64::MIN);
    assert_eq!(provider.schema["properties"]["value"]["maximum"], f64::MAX);
    for value in [0.0, 1.0, f64::MIN, f64::MAX] {
        let source = serde_json::json!({"value": value}).to_string();
        assert!(
            float.validate_provider_json(&source).ok,
            "provider-valid boundary must decode: {source}"
        );
    }
}

#[test]
fn recursive_types_are_rejected_before_schema_reification() {
    let mut env = Env::new();
    env.define(
        "main.Node",
        crate::checked::Value::TypeDecl(std::sync::Arc::new(crate::checked::TypeDecl {
            name: "main.Node".into(),
            params: vec![],
            body: crate::checked::TypeDeclBody::Alias(MagType::Named("main.Node".into(), vec![])),
        })),
    );
    let error = TypeSchema::reify(&env, &MagType::Named("main.Node".into(), vec![]))
        .unwrap_err()
        .to_string();
    assert!(error.contains("recursive semantic type main.Node is unsupported"));
}

#[test]
fn arbitrary_maps_and_sets_validate_exact_envelopes_and_uniqueness() {
    let map = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Map {
            key: Box::new(SchemaType::Int),
            value: Box::new(SchemaType::String),
        },
    };
    assert!(
        map.validate_json(r#"{"$mag":"map","entries":[[1,"a"],[2,"b"]]}"#)
            .ok
    );
    let duplicate = map.validate_json(r#"{"$mag":"map","entries":[[1,"a"],[1,"b"]]}"#);
    assert!(duplicate
        .violations
        .iter()
        .any(|violation| violation.code == "duplicate_map_key"));

    let set = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Set {
            item: Box::new(SchemaType::Int),
        },
    };
    assert!(set.validate_json(r#"{"$mag":"set","items":[1,2]}"#).ok);
    assert!(set
        .validate_json(r#"{"$mag":"set","items":[1,1]}"#)
        .violations
        .iter()
        .any(|violation| violation.code == "duplicate_set_item"));
}

#[test]
fn products_are_exact_positional_tuples() {
    let schema = TypeSchema {
        version: SCHEMA_VERSION,
        root: SchemaType::Product {
            components: vec![SchemaType::String, SchemaType::Int, SchemaType::String],
        },
    };
    assert!(schema.validate_json(r#"["left",1,"right"]"#).ok);

    let short = schema.validate_json(r#"["left",1]"#);
    assert!(short.violations.iter().any(|v| v.code == "wrong_arity"));

    let swapped = schema.validate_json(r#"[1,"left","right"]"#);
    assert!(swapped.violations.iter().any(|v| v.path == "$[0]"));
    assert!(swapped.violations.iter().any(|v| v.path == "$[1]"));

    let old_intersection = schema.validate_json(r#"{"name":"x","count":1}"#);
    assert!(!old_intersection.ok);
    assert!(old_intersection
        .violations
        .iter()
        .any(|v| v.code == "wrong_type"));
}
