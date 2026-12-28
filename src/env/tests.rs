fn declaration(name: &str) -> super::Value {
    super::Value::TypeDecl(std::sync::Arc::new(super::TypeDecl {
        name: name.into(),
        params: vec![],
        body: crate::checked::TypeDeclBody::Alias(MagType::Int),
    }))
}

#[test]
fn a_declaration_is_found_by_its_canonical_name_from_any_scope() {
    let mut env = super::Env::new();
    env.push_scope();
    env.define("Local", declaration("main.Type"));
    env.pop_scope();
    assert_eq!(env.type_decl("main.Type").unwrap().name, "main.Type");
    assert!(env.type_decl("Local").is_none());
}

#[test]
fn a_call_sees_the_declarations_of_its_caller_but_not_its_names() {
    let mut caller = super::Env::new();
    caller.define("Local", declaration("main.Local"));
    caller.define("data", super::Value::Int(1));
    let call = caller.child_for_call(&[]);
    assert!(call.type_decl("main.Local").is_some());
    assert!(call.lookup("Local").is_err());
    assert!(call.lookup("data").is_err());
}

use super::*;
use crate::checked::FnValue;

fn closure(captures: Vec<FrameId>) -> Value {
    Value::Fn(Arc::new(FnValue {
        origin: 0,
        param_types: vec![],
        return_type: MagType::Unit,
        checked: Arc::new(crate::checked::CheckedFn {
            name: None,
            type_params: vec![],
            equality_params: vec![],
            params: vec![],
            result: MagType::Unit,
            body: Arc::new(crate::checked::CheckedBlock {
                bindings: vec![],
                expressions: vec![],
            }),
        }),
        closure: captures,
    }))
}

#[test]
fn self_referential_activation_is_reclaimed() {
    let mut env = Env::new();
    let baseline = env.live_frame_count();
    env.push_scope();
    let activation = *env.scopes.last().unwrap();
    env.define("recursive", closure(vec![activation]));
    env.pop_scope();

    assert_eq!(env.collect_frames(&[]), 1);
    assert_eq!(env.live_frame_count(), baseline);
}

#[test]
fn escaped_closure_keeps_its_activation_until_the_external_root_is_gone() {
    let mut env = Env::new();
    let baseline = env.live_frame_count();
    env.push_scope();
    let activation = *env.scopes.last().unwrap();
    let escaped = closure(vec![activation]);
    env.define("recursive", escaped.clone());
    env.pop_scope();

    assert_eq!(env.collect_frames(std::slice::from_ref(&escaped)), 0);
    assert_eq!(env.live_frame_count(), baseline + 1);
    assert_eq!(env.collect_frames(&[]), 1);
    assert_eq!(env.live_frame_count(), baseline);
}

#[test]
fn repeated_activations_do_not_accumulate_frames() {
    let mut env = Env::new();
    let baseline = env.live_frame_count();
    for _ in 0..128 {
        env.push_scope();
        let activation = *env.scopes.last().unwrap();
        env.define("recursive", closure(vec![activation]));
        env.pop_scope();
        env.collect_frames(&[]);
        assert_eq!(env.live_frame_count(), baseline);
    }
}

fn allocate_frames(env: &mut Env, count: usize) {
    for _ in 0..count {
        env.push_scope();
        env.pop_scope();
    }
}

#[test]
fn the_next_collection_waits_for_as_many_frames_as_the_last_one_went_through() {
    let mut env = Env::new();
    let escaped = (0..FRAME_COLLECTION_THRESHOLD)
        .map(|_| {
            env.push_scope();
            let escaped = closure(vec![*env.scopes.last().unwrap()]);
            env.pop_scope();
            escaped
        })
        .collect::<Vec<_>>();
    assert!(env.frame_collection_due());

    assert_eq!(env.collect_frames(&escaped), 0);
    let visited = escaped.len() + env.live_frame_count();
    allocate_frames(&mut env, visited - 1);
    assert!(!env.frame_collection_due());
    allocate_frames(&mut env, 1);
    assert!(env.frame_collection_due());
}

#[test]
fn collections_with_nothing_to_reclaim_do_not_put_off_the_next_one() {
    let mut env = Env::new();
    for _ in 0..8 {
        env.push_scope();
    }
    for _ in 0..8 {
        assert_eq!(env.collect_frames(&[]), 0);
    }
    allocate_frames(&mut env, FRAME_COLLECTION_THRESHOLD);
    assert!(env.frame_collection_due());
}

#[test]
fn shared_value_dags_do_not_expand_during_frame_collection() {
    let mut env = Env::new();
    let baseline = env.live_frame_count();
    env.push_scope();
    let mut shared = closure(vec![*env.scopes.last().unwrap()]);
    env.pop_scope();

    for _ in 0..24 {
        shared = Value::List(Arc::new(vec![shared.clone(), shared]));
    }

    assert_eq!(env.collect_frames(std::slice::from_ref(&shared)), 0);
    assert_eq!(env.live_frame_count(), baseline + 1);
    assert_eq!(env.collect_frames(&[]), 1);
}
