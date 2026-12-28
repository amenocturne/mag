//! Imports: what they bring into a module, and what of it collides.

use super::eval_program;
use crate::authored::{BlockItem, Form, Import, ImportExposure, Module};
use crate::checked::{TypeDecl, Value};
use crate::checker;
use crate::env::{Env, ModuleSource};
use crate::error::MagError;
use crate::profile::Phase;
use crate::types::MagType;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn is_type_declaration(form: &Form) -> bool {
    matches!(form, Form::Type(_))
}

/// The name a form declares. The record that a constructor declares inline has a
/// name with a dot, which no import reaches.
fn declared_name(form: &Form) -> Option<&String> {
    match form {
        Form::Type(declaration) if !declaration.name.contains('.') => Some(&declaration.name),
        Form::Block(BlockItem::Let { name, .. }) => Some(name),
        _ => None,
    }
}

/// What a module declares, by name.
type ModuleValues = BTreeMap<String, Vec<Value>>;

fn eval_module(env: &mut Env, name: &str) -> Result<ModuleValues, MagError> {
    if let Some(values) = env.module_cached(name) {
        return Ok(values);
    }
    env.begin_module(name)?;
    let ModuleSource {
        location,
        text,
        parsed,
    } = &*env.read_module(name)?;
    env.observe(
        || crate::observation::Query::module(env.module_roots(), name),
        location.path(),
        text,
    );
    let mut module = env.module_env(name);
    let eval_phase = env.profile_phase(Phase::ModuleEvaluate);
    eval_program(&mut module, parsed)?;
    drop(eval_phase);
    let names = parsed.forms.iter().filter_map(declared_name);
    let values = module.user_defs(&names.cloned().collect());
    env.finish_module(name, values.clone());
    Ok(values)
}

/// A declaration of an imported module.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Export {
    module: String,
    name: String,
}

/// Something that a name in a module can mean. Ordered by its description.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Meaning {
    description: String,
    kind: MeaningKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MeaningKind {
    Builtin,
    LocalType,
    LocalValue,
    /// The first part of the names of imported modules.
    Namespace,
    ImportedType,
    ImportedValue,
}

/// The imports of one module.
struct Imports<'a> {
    imports: Vec<&'a Import>,
    /// The names each imported module declares, and whether as a type.
    exports: BTreeMap<String, BTreeMap<String, bool>>,
    /// The modules whose declarations can be used by their full names.
    qualified: BTreeSet<String>,
    aliases: BTreeMap<String, BTreeSet<String>>,
    /// The declarations that names without a module stand for. One declaration can
    /// come in several times, and overloads of a name are one declaration here.
    opened: BTreeMap<String, BTreeSet<Export>>,
}

impl<'a> Imports<'a> {
    fn read(env: &Env, module: &'a Module) -> Result<Self, MagError> {
        let imports = module
            .forms
            .iter()
            .filter_map(|form| match form {
                Form::Import(import) => Some(import),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut exports = BTreeMap::new();
        for import in &imports {
            if !exports.contains_key(&import.module) {
                let mut names = BTreeMap::new();
                for form in &env.read_module(&import.module)?.parsed.forms {
                    if let Some(name) = declared_name(form) {
                        *names.entry(name.clone()).or_insert(false) |= is_type_declaration(form);
                    }
                }
                exports.insert(import.module.clone(), names);
            }
        }
        let mut imports = Self {
            imports,
            exports,
            qualified: BTreeSet::new(),
            aliases: BTreeMap::new(),
            opened: BTreeMap::new(),
        };
        imports.expose()?;
        Ok(imports)
    }

    /// Reads what each import makes visible, and under which name.
    fn expose(&mut self) -> Result<(), MagError> {
        let mut open = BTreeSet::new();
        let mut hidden = BTreeSet::new();
        for import in &self.imports {
            let module = &import.module;
            match &import.exposure {
                ImportExposure::NamespaceAlias(alias) => {
                    let modules = self.aliases.entry(alias.clone()).or_default();
                    modules.insert(module.clone());
                    continue;
                }
                ImportExposure::Open => {
                    open.insert(module);
                }
                ImportExposure::Qualified => {}
                ImportExposure::Selective(selectors) => {
                    for selector in selectors {
                        if !self.exports[module].contains_key(&selector.export) {
                            return Err(MagError::Unresolved(format!(
                                "{module}.{} (import selector)",
                                selector.export
                            )));
                        }
                        let export = Export {
                            module: module.clone(),
                            name: selector.export.clone(),
                        };
                        match &selector.local {
                            Some(local) => {
                                let exports = self.opened.entry(local.clone()).or_default();
                                exports.insert(export);
                            }
                            None => {
                                hidden.insert(export);
                            }
                        }
                    }
                }
            }
            self.qualified.insert(module.clone());
        }
        for module in open {
            for name in self.exports[module].keys() {
                let export = Export {
                    module: module.clone(),
                    name: name.clone(),
                };
                if !hidden.contains(&export) {
                    self.opened.entry(name.clone()).or_default().insert(export);
                }
            }
        }
        Ok(())
    }

    fn is_type(&self, export: &Export) -> bool {
        self.exports[&export.module][&export.name]
    }

    /// Everything that each name in the module can mean.
    fn meanings(&self, module: &Module) -> BTreeMap<String, BTreeSet<Meaning>> {
        let mut meanings = BTreeMap::<String, BTreeSet<Meaning>>::new();
        let mut add = |name: &str, kind, description| {
            let meaning = Meaning { description, kind };
            meanings.entry(name.to_owned()).or_default().insert(meaning);
        };
        for form in &module.forms {
            if let Some(name) = declared_name(form) {
                if is_type_declaration(form) {
                    add(name, MeaningKind::LocalType, format!("local type {name}"));
                } else {
                    add(name, MeaningKind::LocalValue, format!("local let {name}"));
                }
            }
        }
        for name in Env::builtin_names() {
            add(name, MeaningKind::Builtin, format!("builtin {name}"));
        }
        for module in &self.qualified {
            let root = module.split('.').next().unwrap_or(module);
            add(
                root,
                MeaningKind::Namespace,
                format!("canonical namespace {root}"),
            );
        }
        for (alias, modules) in &self.aliases {
            for module in modules {
                add(
                    alias,
                    MeaningKind::Namespace,
                    format!("namespace alias {alias} for {module}"),
                );
            }
        }
        let imported = |export: &Export| {
            let kind = if self.is_type(export) {
                MeaningKind::ImportedType
            } else {
                MeaningKind::ImportedValue
            };
            (
                kind,
                format!("imported export {}.{}", export.module, export.name),
            )
        };
        for (local, exports) in &self.opened {
            for export in exports {
                let (kind, description) = imported(export);
                add(local, kind, description);
            }
        }
        // `a.b` can be the module `a.b` and the export `b` of the module `a`.
        for module in &self.qualified {
            for (at, _) in module.match_indices('.') {
                let (prefix, rest) = (&module[..at], &module[at + 1..]);
                let name = rest.split('.').next().unwrap_or(rest);
                let exports = self.exports.get(prefix);
                if self.qualified.contains(prefix)
                    && exports.is_some_and(|exports| exports.contains_key(name))
                {
                    let full_name = format!("{prefix}.{name}");
                    let (kind, description) = imported(&Export {
                        module: prefix.into(),
                        name: name.into(),
                    });
                    add(&full_name, kind, description);
                    let namespace = format!("canonical namespace {full_name}");
                    add(&full_name, MeaningKind::Namespace, namespace);
                }
            }
        }
        meanings
    }

    fn collision(&self, name: &str, meanings: &BTreeSet<Meaning>, detail: &str) -> String {
        let mut repairs = BTreeSet::new();
        for import in &self.imports {
            let module = &import.module;
            match &import.exposure {
                ImportExposure::Open if self.exports[module].contains_key(name) => {
                    repairs.insert(format!(
                        "replace `import {module}` with `import {module}.{{}}`, or add `import {module}.{{{name} as _}}`"
                    ));
                }
                ImportExposure::Selective(selectors) => {
                    for selector in selectors {
                        if selector.local.as_deref() == Some(name) {
                            repairs.insert(format!(
                                "remove or rename selector `{module}.{{{}}}`",
                                selector.export
                            ));
                        }
                    }
                }
                ImportExposure::Qualified if module.split('.').next() == Some(name) => {
                    repairs.insert(format!(
                        "replace `import {module}.{{}}` with `import {module} as alias` and qualify its uses through `alias`"
                    ));
                }
                _ => {}
            }
        }
        let repairs = repairs.into_iter().collect::<Vec<_>>().join("; ");
        let candidates = meanings
            .iter()
            .map(|meaning| meaning.description.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "import collision at '{name}'; candidates: {candidates}{detail}{}{repairs}",
            if repairs.is_empty() {
                ""
            } else {
                "; repairs: "
            }
        )
    }
}

/// Whether two meanings of one name collide whatever they are. Values are
/// overloadable: two of them collide only when they have the same type, which is
/// known after the modules are evaluated and, for a local `let`, after it is checked.
/// Types are not, but several imports can bring the same type to a name, directly
/// and through transparent aliases; that too is known only after evaluation.
fn collides_by_name(meanings: &BTreeSet<Meaning>) -> bool {
    use MeaningKind::{Builtin, ImportedType, ImportedValue, LocalType, LocalValue};
    let all = |test: fn(MeaningKind) -> bool| meanings.iter().all(|meaning| test(meaning.kind));
    meanings.len() > 1
        && !all(|kind| matches!(kind, LocalValue | ImportedValue))
        && !all(|kind| matches!(kind, ImportedType))
        && !all(|kind| matches!(kind, Builtin | LocalType | LocalValue))
}

pub(super) fn eval_imports(env: &mut Env, module: &Module) -> Result<(), MagError> {
    let imports = Imports::read(env, module)?;
    let meanings = imports.meanings(module);
    if let Some((name, meanings)) = meanings
        .iter()
        .find(|(_, meanings)| collides_by_name(meanings))
    {
        return Err(MagError::Type(imports.collision(name, meanings, "")));
    }

    let mut modules = BTreeMap::new();
    for import in &imports.imports {
        if !modules.contains_key(&import.module) {
            modules.insert(import.module.clone(), eval_module(env, &import.module)?);
        }
    }
    for module in &imports.qualified {
        env.install_module(module, modules[module].clone());
    }
    for (alias, targets) in &imports.aliases {
        if let Some(module) = targets.first() {
            env.install_module(alias, modules[module].clone());
        }
    }
    let mut pending = BTreeMap::new();
    for (local, exports) in &imports.opened {
        let meanings = &meanings[local];
        let collision = |detail: &str| MagError::Type(imports.collision(local, meanings, detail));
        if exports.len() > 1 && exports.iter().all(|export| imports.is_type(export)) {
            let types = exports
                .iter()
                .filter_map(
                    |export| match modules[&export.module].get(&export.name)?.first()? {
                        Value::TypeDecl(declaration) => Some(declaration),
                        _ => None,
                    },
                )
                .collect::<Vec<_>>();
            let declaration = one_type(env, &types, collision)?.clone();
            env.define(local, Value::TypeDecl(declaration));
            continue;
        }
        // One name may gather values from several declarations. They form an
        // overload set unless two of them have the same type.
        let mut installed = Vec::<(&Export, &Value)>::new();
        for export in exports {
            for value in modules[&export.module]
                .get(&export.name)
                .into_iter()
                .flatten()
            {
                let ty = checker::canonical_value_type(value);
                if installed.iter().any(|(source, existing)| {
                    *source != export && checker::canonical_value_type(existing) == ty
                }) {
                    let ty = checker::value_type(value);
                    let ty = ty.map_or_else(|| "value".into(), |ty| ty.to_string());
                    return Err(collision(&format!("; same type {ty}")));
                }
                installed.push((export, value));
            }
        }
        let is_local = |meaning: &Meaning| meaning.kind == MeaningKind::LocalValue;
        if !installed.is_empty() && meanings.iter().any(is_local) {
            pending.insert(
                local.clone(),
                imports.collision(local, meanings, "; same type"),
            );
        }
        for (_, value) in installed {
            env.define(local, value.clone());
        }
    }
    env.set_pending_import_collisions(pending);
    Ok(())
}

/// The type that several imports bring to one name. The same type is one binding,
/// however it was reached; two different types are a collision.
fn one_type<'a>(
    env: &Env,
    types: &[&'a Arc<TypeDecl>],
    collision: impl Fn(&str) -> MagError,
) -> Result<&'a Arc<TypeDecl>, MagError> {
    let identities = types
        .iter()
        .map(|declaration| checker::declared_type_identity(env, declaration))
        .collect::<Result<Vec<_>, _>>()?;
    if identities.iter().any(|identity| *identity != identities[0]) {
        let distinct = identities.iter().map(ToString::to_string);
        let distinct = distinct.collect::<BTreeSet<_>>();
        let distinct = distinct.into_iter().collect::<Vec<_>>().join(", ");
        return Err(collision(&format!("; distinct types {distinct}")));
    }
    // Bind the nominal declaration itself when it is among them.
    let nominal = types.iter().zip(&identities).find(|(declaration, identity)| {
        matches!(identity, MagType::Named(name, _) if *name == declaration.name)
    });
    Ok(nominal.map_or(types[0], |(declaration, _)| declaration))
}
