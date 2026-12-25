//! The builtins that a graph of agents is checked and built with.

use super::builtins::list;
use super::call::apply;
use crate::checked::Value;
use crate::env::Env;
use crate::error::MagError;
use crate::types::{ConcreteNamedBody, ConcreteType, InputAssignmentError};
use std::collections::BTreeMap;
use std::sync::Arc;

/// One layer of a type, by the functions a program gives for it: `makers` are one for
/// a field or a constructor, and one for each kind of type, as [`ConcreteType`] has
/// them. So the type of the result is declared in MAG.
pub(super) fn type_shape(
    env: &Env,
    ty: &ConcreteType,
    makers: &[Value],
) -> Result<Value, MagError> {
    let [member, primitive, record, newtype, sum, list_of, set_of, map_of, product] = makers else {
        return Err(MagError::Eval("no maker for each kind of type".into()));
    };
    let text = |text: &str| Value::Str(text.into());
    let part = |ty: &ConcreteType| Value::TypeDescriptor(Arc::new(ty.clone()));
    let parts = |types: &[ConcreteType]| list(types.iter().map(part));
    let member = |name: &str, ty: &ConcreteType| apply(env, member, &[text(name), part(ty)]);
    let (maker, arguments) = match ty {
        ConcreteType::JsonValue => (primitive, vec![text("JsonValue")]),
        ConcreteType::Unit => (primitive, vec![text("Unit")]),
        ConcreteType::Bool => (primitive, vec![text("Bool")]),
        ConcreteType::Int => (primitive, vec![text("Int")]),
        ConcreteType::Float => (primitive, vec![text("Float")]),
        ConcreteType::String => (primitive, vec![text("String")]),
        ConcreteType::Named {
            name,
            arguments,
            body: ConcreteNamedBody::Fields { fields },
        } => {
            let fields = fields.iter().map(|(name, ty)| member(name, ty));
            let fields = list(fields.collect::<Result<Vec<_>, _>>()?.into_iter());
            (record, vec![text(name), parts(arguments), fields])
        }
        ConcreteType::Named {
            name,
            arguments,
            body: ConcreteNamedBody::Alias { ty },
        } => (newtype, vec![text(name), parts(arguments), part(ty)]),
        ConcreteType::Adt {
            name,
            arguments,
            constructors,
        } => {
            let members = constructors.iter().map(|it| member(&it.name, &it.payload));
            let members = list(members.collect::<Result<Vec<_>, _>>()?.into_iter());
            (sum, vec![text(name), parts(arguments), members])
        }
        ConcreteType::List { item } => (list_of, vec![part(item)]),
        ConcreteType::Set { item } => (set_of, vec![part(item)]),
        ConcreteType::Map { key, value } => (map_of, vec![part(key), part(value)]),
        ConcreteType::Product { items } => (product, vec![parts(items)]),
    };
    apply(env, maker, &arguments)
}

/// For each source, the position in the product `target` that it feeds, or -1 when
/// it feeds the whole input.
pub(super) fn input_assignments(
    env: &Env,
    target: &ConcreteType,
    sources: &[ConcreteType],
) -> Result<Value, MagError> {
    let result = target.assign_input_sources(sources);
    env.profile_counters(|counters| {
        let (checks, branches) = descriptor_assignment_search_profile(target, sources);
        counters.descriptor_assignment_compatibility_checks += checks;
        counters.descriptor_assignment_search_branches += branches;
        counters.descriptor_assignment_sources_examined += sources.len() as u64;
        if let ConcreteType::Product { items } = target {
            counters.descriptor_assignment_target_product_occurrences += items.len() as u64;
        }
        match &result {
            Ok(assignments) => {
                counters.descriptor_assignment_assignments_produced += assignments.len() as u64;
            }
            Err(InputAssignmentError::IncompleteCoverage) => {
                counters.descriptor_assignment_incomplete_outcomes += 1;
            }
            Err(InputAssignmentError::AmbiguousCoverage) => {
                counters.descriptor_assignment_ambiguous_outcomes += 1;
            }
        }
    });
    let positions = result.map_err(|error| MagError::Type(error.to_string()))?;
    Ok(list(positions.into_iter().map(|position| {
        Value::Int(position.map_or(-1, |position| position as i64))
    })))
}

/// The declarations of the given types and of the types inside them, by their ids.
pub(super) fn descriptor_table(env: &Env, types: &[ConcreteType]) -> Result<Value, MagError> {
    let mut declarations = BTreeMap::new();
    let mut duplicates = 0_u64;
    for ty in types {
        for (id, declaration) in ty.declarations()? {
            if let Some(existing) = declarations.insert(id.clone(), declaration.clone()) {
                duplicates += 1;
                if existing != declaration {
                    return Err(MagError::Type(format!(
                        "semantic type identity collision at {id}"
                    )));
                }
            }
        }
    }
    env.profile_counters(|counters| {
        let nodes = types.iter().map(descriptor_node_count).sum::<u64>();
        counters.descriptor_table_top_level_descriptors += types.len() as u64;
        counters.descriptor_table_recursive_nodes += nodes;
        counters.descriptor_table_declaration_inserts += declarations.len() as u64;
        counters.descriptor_table_duplicate_declaration_hits += duplicates;
        counters.descriptor_table_stable_id_invocations += nodes;
        counters.descriptor_table_hashed_bytes +=
            types.iter().map(descriptor_hashed_bytes).sum::<u64>();
    });
    let entries = declarations
        .into_iter()
        .map(|(id, ty)| (Value::Str(id.into()), Value::TypeDescriptor(Arc::new(ty))));
    Ok(Value::Map(Arc::new(entries.collect())))
}

fn descriptor_assignment_search_profile(
    target: &ConcreteType,
    sources: &[ConcreteType],
) -> (u64, u64) {
    let ConcreteType::Product { items } = target else {
        let mut checks = 0_u64;
        for source in sources {
            checks = checks.saturating_add(1);
            if !target.accepts_edge_source(source) {
                break;
            }
        }
        return (checks, 0);
    };
    let mut checks = 0_u64;
    let component_sources = sources
        .iter()
        .filter(|source| {
            checks = checks.saturating_add(1);
            !target.accepts(source)
        })
        .collect::<Vec<_>>();
    if component_sources.is_empty() {
        for source in sources {
            checks = checks.saturating_add(1);
            if !target.accepts(source) {
                break;
            }
        }
        return (checks, 0);
    }
    if component_sources.len() != items.len() {
        return (checks, 0);
    }
    let mut capacities = BTreeMap::<ConcreteType, usize>::new();
    for item in items {
        *capacities.entry(item.clone()).or_default() += 1;
    }
    fn walk(
        sources: &[&ConcreteType],
        index: usize,
        capacities: &mut BTreeMap<ConcreteType, usize>,
        checks: &mut u64,
        branches: &mut u64,
    ) {
        let Some(source) = sources.get(index) else {
            return;
        };
        let candidates = capacities
            .iter()
            .filter(|(component, remaining)| {
                if **remaining == 0 {
                    return false;
                }
                *checks = checks.saturating_add(1);
                component.accepts(source)
            })
            .map(|(component, _)| component.clone())
            .collect::<Vec<_>>();
        for component in candidates {
            *branches = branches.saturating_add(1);
            if let Some(remaining) = capacities.get_mut(&component) {
                *remaining -= 1;
            }
            walk(sources, index + 1, capacities, checks, branches);
            if let Some(remaining) = capacities.get_mut(&component) {
                *remaining += 1;
            }
        }
    }
    let mut branches = 0_u64;
    walk(
        &component_sources,
        0,
        &mut capacities,
        &mut checks,
        &mut branches,
    );
    (checks, branches)
}

fn descriptor_node_count(ty: &ConcreteType) -> u64 {
    let parts = ty.parts().into_iter();
    1 + parts.map(descriptor_node_count).sum::<u64>()
}

fn descriptor_hashed_bytes(ty: &ConcreteType) -> u64 {
    let own = serde_json::to_vec(ty).map_or(0, |bytes| bytes.len() as u64);
    let parts = ty.parts().into_iter();
    own + parts.map(descriptor_hashed_bytes).sum::<u64>()
}
