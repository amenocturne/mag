use super::*;
use crate::checked::{TypeDecl, Value};

fn env_with_types() -> Env {
    let mut env = Env::new();
    for (local, fields) in [
        ("X", BTreeMap::from([("value".into(), MagType::Int)])),
        ("Y", BTreeMap::from([("value".into(), MagType::Int)])),
        ("Z", BTreeMap::from([("value".into(), MagType::String)])),
    ] {
        env.define(
            local,
            Value::TypeDecl(std::sync::Arc::new(TypeDecl {
                name: format!("main.{local}"),
                params: vec![],
                body: TypeDeclBody::Fields(FieldTypes::sorted(fields)),
            })),
        );
    }
    env
}

#[test]
fn products_preserve_order_grouping_arity_and_repetition() {
    let env = env_with_types();
    let x = MagType::Named("main.X".into(), vec![]);
    let y = MagType::Named("main.Y".into(), vec![]);
    let left = ConcreteType::resolve(
        &env,
        &MagType::Product(vec![
            MagType::Product(vec![x.clone(), y.clone()]),
            x.clone(),
        ]),
    )
    .unwrap();
    let right = ConcreteType::resolve(
        &env,
        &MagType::Product(vec![x.clone(), MagType::Product(vec![y, x.clone()])]),
    )
    .unwrap();
    let flat = ConcreteType::resolve(&env, &MagType::Product(vec![x.clone(), x])).unwrap();
    assert_ne!(left, right);
    let ConcreteType::Product { items } = flat else {
        panic!("product expected")
    };
    assert_eq!(items.len(), 2);
    assert_eq!(items[0], items[1]);
}

#[test]
fn graph_edges_use_central_compatibility_and_products_require_occurrences() {
    let text =
        ConcreteType::resolve(&env_with_types(), &MagType::Named("main.Z".into(), vec![])).unwrap();
    let int =
        ConcreteType::resolve(&env_with_types(), &MagType::Named("main.X".into(), vec![])).unwrap();
    let pair = ConcreteType::Product {
        items: vec![text.clone(), text.clone()],
    };
    assert!(pair.accepts_edge_source(&text));
    assert!(!pair.accepts_edge_source(&int));
    assert!(pair.input_is_covered_by(std::slice::from_ref(&pair)));
    assert!(pair.input_is_covered_by(&[text.clone(), text.clone()]));
    assert!(!pair.input_is_covered_by(std::slice::from_ref(&text)));
    assert!(!pair.input_is_covered_by(&[text, int]));
    assert!(!pair.input_is_covered_by(&[]));
}

#[test]
fn product_assignments_preserve_wholes_and_order_equal_occurrences() {
    let text =
        ConcreteType::resolve(&env_with_types(), &MagType::Named("main.Z".into(), vec![])).unwrap();
    let pair = ConcreteType::Product {
        items: vec![text.clone(), text.clone()],
    };
    assert_eq!(
        pair.assign_input_sources(&[text.clone(), pair.clone(), text])
            .unwrap(),
        vec![Some(0), None, Some(1)]
    );
}

#[test]
fn stable_ids_match_across_independent_environments() {
    let first =
        ConcreteType::resolve(&env_with_types(), &MagType::Named("main.X".into(), vec![])).unwrap();
    let second =
        ConcreteType::resolve(&env_with_types(), &MagType::Named("main.X".into(), vec![])).unwrap();
    assert_eq!(first.stable_id(), second.stable_id());
    assert!(first.stable_id().as_str().starts_with("sha256:"));
}

#[test]
fn adt_and_constructor_ids_are_nominal_and_instantiation_sensitive() {
    let constructors = vec![
        ConcreteConstructor {
            name: "Err".into(),
            payload: ConcreteType::String,
        },
        ConcreteConstructor {
            name: "Ok".into(),
            payload: ConcreteType::Int,
        },
    ];
    let first = ConcreteType::Adt {
        name: "main.Result".into(),
        arguments: vec![ConcreteType::String, ConcreteType::Int],
        constructors: constructors.clone(),
    };
    let phantom = ConcreteType::Adt {
        name: "main.Result".into(),
        arguments: vec![ConcreteType::Bool, ConcreteType::Int],
        constructors: constructors.clone(),
    };
    let other = ConcreteType::Adt {
        name: "main.Other".into(),
        arguments: vec![ConcreteType::String, ConcreteType::Int],
        constructors,
    };

    assert_eq!(
        first.stable_id().as_str(),
        "sha256:b0fb26fdf5d68d7852b5cded5f51f6f226f9351809f8128112241b724dd82176"
    );
    assert_eq!(
        first.constructor_id("Ok").unwrap().as_str(),
        "sha256:5945fa2b4a925d868c3e575bbb4326689bd890a7458b8b590cf8d071aa99aa98"
    );
    assert_ne!(first.stable_id(), phantom.stable_id());
    assert_ne!(first.stable_id(), other.stable_id());
    assert_ne!(
        first.constructor_id("Ok").unwrap(),
        phantom.constructor_id("Ok").unwrap()
    );
    assert_ne!(
        first.constructor_id("Ok").unwrap(),
        other.constructor_id("Ok").unwrap()
    );
}

#[test]
fn sets_resolve_round_trip_and_use_item_compatibility() {
    let env = Env::new();
    let concrete = ConcreteType::resolve(&env, &MagType::Set(Box::new(MagType::Int))).unwrap();
    assert_eq!(
        concrete,
        ConcreteType::Set {
            item: Box::new(ConcreteType::Int)
        }
    );
    assert_eq!(concrete.to_mag_type(), MagType::Set(Box::new(MagType::Int)));
    assert!(concrete.accepts(&ConcreteType::Set {
        item: Box::new(ConcreteType::Int)
    }));
    assert!(!concrete.accepts(&ConcreteType::Set {
        item: Box::new(ConcreteType::String)
    }));
    assert_eq!(concrete.stable_id(), concrete.clone().stable_id());
}

#[test]
fn open_and_non_runtime_types_cannot_be_descriptors() {
    let env = env_with_types();
    for ty in [
        MagType::Var("T".into()),
        MagType::EmptyList,
        MagType::Artifact,
        MagType::Function(vec![MagType::Int], Box::new(MagType::Int)),
    ] {
        assert!(ConcreteType::resolve(&env, &ty).is_err(), "{ty}");
    }
}
