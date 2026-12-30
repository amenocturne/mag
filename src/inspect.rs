//! Stateless questions about MAG source. A query sees the files as they are
//! now. No handles to the evaluator or its bindings escape the call.

use crate::authored::{
    BindingPattern, BlockItem, Expr, Form, ImportExposure, Module, NamePath, Type,
    TypeDeclarationBody,
};
use crate::checked::Value;
use crate::env::Env;
use crate::error::MagError;
use crate::profile::{CompileProfiler, Phase};
use crate::{checker, eval, json, syntax, FileCompileRequest};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Query {
    /// Check the entry without evaluating its expressions. Imports still load
    /// as usual and may need host inputs or files.
    Type,
    /// Also compute the value of the last expression.
    Eval,
}

/// Returns the inferred types of top-level bindings and the final expression,
/// if present. Eval requires a final expression with a JSON representation.
pub fn file(
    request: FileCompileRequest<'_>,
    query: Query,
    profiler: Option<&CompileProfiler>,
) -> Result<serde_json::Value, MagError> {
    crate::with_file(request, profiler, None, |mut env, source, inputs| {
        env.define("inputs", Value::HostInputs(inputs.into()));
        let module = syntax::parse_source(source, profiler, syntax::SourceRole::Entry)?;
        let _phase = profiler.map(|p| p.start_phase(Phase::EntryEvaluate));
        let checked = eval::check_program(&mut env, &module)?;
        // Polymorphic values may also have a compiler-generated binding.
        // Prefix tests would discard legitimate operators like (?).
        let names = module
            .forms
            .iter()
            .flat_map(|form| match form {
                Form::Block(BlockItem::Let { pattern, .. }) => pattern.names(),
                _ => Vec::new(),
            })
            .collect::<HashSet<_>>();
        let bindings = checked
            .bindings
            .iter()
            .filter(|binding| names.contains(&binding.name))
            .map(
                |binding| json!({"name": binding.name, "type": checker::written_type(&binding.ty)}),
            )
            .collect::<Vec<_>>();
        let mut answer = json!({"bindings": bindings});
        if let Some(last) = checked.expressions.last() {
            answer["type"] = checker::written_type(&last.ty).into();
        } else if query == Query::Eval {
            return Err(MagError::Eval(
                "add a final expression to inspect its value".into(),
            ));
        }
        if query == Query::Eval {
            let value = eval::eval_program_body(&mut env, &checked)?;
            answer["value"] = json::value_to_json(&env, &value)?;
        }
        Ok(answer)
    })
}

/// Return the module's original text without parsing it or loading imports.
pub fn source(roots: &[PathBuf], module: &str) -> Result<String, MagError> {
    crate::resolver::resolve_module(roots, module)?.read_module(module)
}

/// Lists declarations as written. Types that need inference are available
/// through a file query. Browsing a module never evaluates its imports.
pub fn browse(roots: &[PathBuf], module: &str) -> Result<String, MagError> {
    let env = Env::for_program(Path::new("."), roots.to_vec(), None, Default::default());
    let source = env.read_module(module)?;
    let mut lines = Vec::new();
    for declaration in &source.parsed.declarations {
        let form = &source.parsed.forms[declaration.form];
        let end = match form {
            Form::Block(BlockItem::Let {
                value: Expr::Name(_),
                ..
            }) => declaration.span.end,
            _ => declaration.header_end,
        };
        lines.push(source.text[declaration.span.start..end].trim());
    }
    Ok(lines.join("\n"))
}

/// Show each overload's comments and source, following direct forwards such
/// as `let make = helpers.make` to where they are documented.
pub fn doc(roots: &[PathBuf], qualified: &str) -> Result<String, MagError> {
    let (module, name) = qualified
        .strip_suffix('`')
        .and_then(|quoted| quoted.rsplit_once(".`"))
        .or_else(|| qualified.rsplit_once('.'))
        .ok_or_else(|| MagError::Unresolved(format!("expected module.name, got {qualified}")))?;
    let env = Env::for_program(Path::new("."), roots.to_vec(), None, Default::default());
    let mut pending = vec![(module.to_owned(), name.to_owned())];
    let mut visited = HashSet::new();
    let mut sections = Vec::new();
    while let Some((module, name)) = pending.pop() {
        if !visited.insert((module.clone(), name.clone())) {
            continue;
        }
        let source = env.read_module(&module)?;
        let parsed = &source.parsed;
        let mut matches = Vec::new();
        for declaration in &parsed.declarations {
            let form = &parsed.forms[declaration.form];
            let path = match form {
                Form::Type(ty) if ty.name == name => match &ty.body {
                    TypeDeclarationBody::TransparentAlias(
                        Type::Name(path)
                        | Type::Apply {
                            constructor: path, ..
                        },
                    ) => Some(path),
                    _ => None,
                },
                Form::Block(BlockItem::Let { pattern, value })
                    if pattern.names().contains(&&name) =>
                {
                    match pattern {
                        BindingPattern::Name(_) => reference(value),
                        BindingPattern::Tuple(_) => None,
                    }
                }
                _ => continue,
            };
            let span = declaration.span;
            let start = with_comments(&source.text, span.start);
            matches.push(source.text[start..span.end].trim());
            if let Some(target) = path.and_then(|path| forward(&module, parsed, path)) {
                pending.push(target);
            }
        }
        if matches.is_empty() {
            // A name in a signature can be an import. Point to its declaration
            // without treating the import as an export of this module.
            if let Some((from, original)) = forward(&module, parsed, &NamePath::single(&name)) {
                if env.read_module(&from).is_ok_and(|src| {
                    src.parsed
                        .forms
                        .iter()
                        .any(|form| form.declared_names().contains(&&original))
                }) {
                    return Err(MagError::Unresolved(format!(
                        "{module}.{name}. {module} imports this name. Try mag doc {from}.{original}"
                    )));
                }
            }
            return Err(MagError::Unresolved(format!("{module}.{name}")));
        }
        sections.push(format!("{module}.{name}\n{}", matches.join("\n\n")));
    }
    Ok(sections.join("\n\n"))
}

fn with_comments(text: &str, start: usize) -> usize {
    let mut offset = text[..start].trim_end_matches([' ', '\t']).len();
    for line in text[..offset].split_inclusive('\n').rev() {
        if !line.trim_start().starts_with("//") {
            break;
        }
        offset -= line.len();
    }
    offset
}

fn reference(value: &Expr) -> Option<&NamePath> {
    match value {
        Expr::Name(path) => Some(path),
        Expr::Annotate { value, .. } => reference(value),
        _ => None,
    }
}

fn forward(here: &str, module: &Module, path: &NamePath) -> Option<(String, String)> {
    let owner = path.owner();
    for form in &module.forms {
        if owner.is_none()
            && form
                .declared_names()
                .into_iter()
                .any(|name| name == path.as_str())
        {
            return Some((here.into(), path.to_string()));
        }
        let Form::Import(import) = form else { continue };
        match (&import.exposure, &owner) {
            (ImportExposure::NamespaceAlias(alias), Some(prefix)) if prefix.as_str() == alias => {}
            (ImportExposure::NamespaceAlias(_), _) => continue,
            (_, Some(prefix)) if prefix.as_str() == import.module => {}
            (ImportExposure::Selective(items), None) => {
                if let Some(item) = items
                    .iter()
                    .find(|i| i.local.as_deref() == Some(path.as_str()))
                {
                    return Some((import.module.clone(), item.export.clone()));
                }
                continue;
            }
            _ => continue,
        }
        return Some((import.module.clone(), path.last().to_owned()));
    }
    None
}
