use super::builtins::{builtin_names, builtin_types, collides_with_builtin};
use super::compatible::compatible_in;
use crate::env::Env;
use crate::types::MagType;
use std::collections::{HashMap, HashSet};

#[test]
fn a_declaration_with_the_type_of_a_builtin_collides_with_it() {
    let env = Env::new();
    for name in builtin_names() {
        for ty in builtin_types(name) {
            assert!(collides_with_builtin(&env, name, ty), "{name}: {ty}");
        }
    }
    let show = MagType::Function(vec![MagType::Int; 3], Box::new(MagType::String));
    assert!(collides_with_builtin(&env, "str", &show));
    let measure = MagType::Function(vec![MagType::Int; 3], Box::new(MagType::Int));
    assert!(!collides_with_builtin(&env, "str", &measure));
}

#[test]
fn visible_word_builtins_use_canonical_snake_case() {
    for name in builtin_names() {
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
