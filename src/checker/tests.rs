use super::builtins::{builtin_overload_types, collides_with_builtin, BUILTIN_NAMES};
use super::compatible::compatible_in;
use crate::env::Env;
use crate::types::MagType;
use std::collections::{HashMap, HashSet};

#[test]
fn every_visible_builtin_has_collision_signatures() {
    let env = Env::new();
    for &name in BUILTIN_NAMES {
        let signatures = if name == "str" {
            let representative = MagType::Function(vec![MagType::Int], Box::new(MagType::String));
            builtin_overload_types(name, Some(&representative))
        } else {
            builtin_overload_types(name, None)
        };
        assert!(
            !signatures.is_empty(),
            "visible builtin {name} has no signature inventory"
        );
        for signature in signatures {
            assert!(
                collides_with_builtin(&env, name, &signature),
                "visible builtin {name} does not recognize signature {signature}"
            );
        }
    }
}

#[test]
fn visible_word_builtins_use_canonical_snake_case() {
    for &name in BUILTIN_NAMES {
        if name.chars().any(char::is_alphanumeric) {
            assert!(
                !name.contains('-') && !name.contains('?'),
                "noncanonical builtin {name}"
            );
        }
    }
}

#[test]
fn generic_product_components_are_inferred_positionally() {
    let env = Env::new();
    let actual = MagType::Product(vec![MagType::String, MagType::String]);
    let expected = MagType::Product(vec![MagType::Var("A".into()), MagType::Var("B".into())]);
    let bindable = HashSet::from(["A".into(), "B".into()]);
    let mut substitution = HashMap::new();
    compatible_in(&env, &actual, &expected, &mut substitution, Some(&bindable))
        .expect("a product should infer each generic occurrence");
    assert_eq!(substitution.get("A"), Some(&MagType::String));
    assert_eq!(substitution.get("B"), Some(&MagType::String));
}
