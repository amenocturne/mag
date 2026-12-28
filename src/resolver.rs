use crate::diagnostic::SourceSnapshot;
use crate::error::MagError;
use std::path::{Component, Path, PathBuf};

// These are ordinary MAG modules. An explicit root can supply a development
// copy. Only a name absent from every root uses the source shipped here.
const CORE: &[(&str, &str)] = &[
    ("core.map", include_str!("../lib/core/map.mag")),
    ("core.set", include_str!("../lib/core/set.mag")),
    (
        "core.type_shape",
        include_str!("../lib/core/type_shape.mag"),
    ),
    ("core.types", include_str!("../lib/core/types.mag")),
    ("core.validated", include_str!("../lib/core/validated.mag")),
];

#[derive(Debug)]
pub(crate) enum SourceLocation {
    File(PathBuf),
    Bundled {
        name: &'static str,
        text: &'static str,
    },
}

impl SourceLocation {
    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::File(path) => Some(path),
            Self::Bundled { .. } => None,
        }
    }

    pub(crate) fn read(&self) -> std::io::Result<String> {
        match self {
            Self::File(path) => std::fs::read_to_string(path),
            Self::Bundled { text, .. } => Ok((*text).to_owned()),
        }
    }

    pub(crate) fn snapshot(&self, text: &str) -> SourceSnapshot {
        match self {
            Self::File(path) => SourceSnapshot::file(path, text),
            Self::Bundled { name, .. } => SourceSnapshot::named(*name, text),
        }
    }
}

pub(crate) fn resolve_workspace_path(root: &Path, relative: &str) -> Result<PathBuf, MagError> {
    let p = Path::new(relative);
    if p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(MagError::Eval(format!(
            "path escapes workspace: {relative}"
        )));
    }
    let joined = root.join(p);
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.into());
    if let Some(parent) = joined.parent() {
        let canonical_parent = parent.canonicalize().unwrap_or_else(|_| parent.into());
        if !canonical_parent.starts_with(canonical_root) {
            return Err(MagError::Eval(format!(
                "path escapes workspace: {relative}"
            )));
        }
    }
    Ok(joined)
}

/// A MAG source path is a file name followed by `.mag`. A path whose last
/// component is only the suffix (`.mag`, `dir/.mag`) ends in the right letters
/// but names no file, and says so.
pub(crate) fn check_source_path(path: &str) -> Result<(), MagError> {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    match file_name.strip_suffix(".mag") {
        None => Err(MagError::Eval(format!(
            "MAG source path must end in .mag: {path}"
        ))),
        Some("") => Err(MagError::Eval(format!(
            "MAG source path must name a file, like inspect.mag; this one has no name before the extension: {path}"
        ))),
        Some(_) => Ok(()),
    }
}

fn module_stem(name: &str) -> Result<String, MagError> {
    if name.split('.').any(|part| {
        part.is_empty()
            || !part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }) {
        return Err(MagError::Eval(format!("invalid module name: {name}")));
    }
    Ok(name.replace('.', "/"))
}

pub(crate) fn resolve_module(roots: &[PathBuf], name: &str) -> Result<SourceLocation, MagError> {
    let relative = format!("{}.mag", module_stem(name)?);
    let mut matches = roots
        .iter()
        // Most roots don't have the module, and asking that is cheaper than
        // resolving the path.
        .filter(|root| root.join(&relative).is_file())
        .filter_map(|root| resolve_workspace_path(root, &relative).ok())
        .map(|path| path.canonicalize().unwrap_or(path))
        .collect::<Vec<_>>();
    matches.sort();
    matches.dedup();
    match matches.as_slice() {
        [path] => Ok(SourceLocation::File(path.clone())),
        [] => CORE
            .iter()
            .find(|(module, _)| *module == name)
            .map(|&(name, text)| SourceLocation::Bundled { name, text })
            .ok_or_else(|| MagError::Eval(format!("cannot find module {name} in search roots"))),
        paths => Err(MagError::Eval(format!(
            "module {name} is ambiguous across search roots: {}",
            paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

pub(crate) fn resolve_json(roots: &[PathBuf], path: &str) -> Result<PathBuf, MagError> {
    let mut matches = roots
        .iter()
        .map(PathBuf::as_path)
        .filter_map(|root| {
            let candidate = resolve_workspace_path(root, path).ok()?;
            candidate
                .is_file()
                .then(|| candidate.canonicalize().unwrap_or(candidate))
        })
        .collect::<Vec<_>>();
    matches.sort();
    matches.dedup();
    let full = match matches.as_slice() {
        [path] => path,
        [] => {
            return Err(MagError::Eval(format!(
                "cannot find JSON data {path} in source or module roots"
            )))
        }
        paths => {
            return Err(MagError::Eval(format!(
                "JSON data {path} is ambiguous across source and module roots: {}",
                paths
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )))
        }
    };
    Ok(full.clone())
}

/// Statically indexes direct declarations for advisory unresolved-name diagnostics.
/// Candidate modules are parsed but never evaluated, imported, observed, or recursed into.
pub(crate) fn import_suggestions(roots: &[PathBuf], unresolved: &str) -> Vec<String> {
    let mut identities =
        std::collections::BTreeSet::from_iter(CORE.iter().map(|(name, _)| name.to_string()));
    for root in roots {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
        collect_module_identities(
            root,
            root,
            &canonical_root,
            &mut Vec::new(),
            &mut identities,
        );
    }

    let qualified = unresolved.rsplit_once('.');
    let mut suggestions = std::collections::BTreeSet::new();
    for identity in identities {
        if qualified.is_some_and(|(module, _)| module != identity) {
            continue;
        }
        let Ok(location) = resolve_module(roots, &identity) else {
            continue;
        };
        let Ok(source) = location.read() else {
            continue;
        };
        let snapshot = location.snapshot(&source);
        let Ok(module) =
            crate::syntax::parse_source(&snapshot, None, crate::syntax::SourceRole::Module)
        else {
            continue;
        };
        let export = qualified.map_or(unresolved, |(_, export)| export);
        let directly_declares = module.forms.iter().any(|form| match form {
            crate::authored::Form::Type(declaration) => {
                declaration.name == export && !declaration.name.contains('.')
            }
            crate::authored::Form::Block(crate::authored::BlockItem::Let { name, .. }) => {
                name == export
            }
            _ => false,
        });
        if directly_declares {
            suggestions.insert(if qualified.is_some() {
                format!("import {identity}.{{}}")
            } else {
                format!("import {identity}.{{{unresolved}}}")
            });
        }
    }
    suggestions.into_iter().collect()
}

fn collect_module_identities(
    root: &Path,
    directory: &Path,
    canonical_root: &Path,
    ancestry: &mut Vec<PathBuf>,
    out: &mut std::collections::BTreeSet<String>,
) {
    let Ok(canonical_directory) = directory.canonicalize() else {
        return;
    };
    if !canonical_directory.starts_with(canonical_root) || ancestry.contains(&canonical_directory) {
        return;
    }
    ancestry.push(canonical_directory);
    let Ok(entries) = std::fs::read_dir(directory) else {
        ancestry.pop();
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() || file_type.is_symlink() && path.is_dir() {
            collect_module_identities(root, &path, canonical_root, ancestry, out);
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "mag") {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let identity = relative
            .with_extension("")
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, ".");
        if !identity.is_empty() && module_stem(&identity).is_ok() {
            out.insert(identity);
        }
    }
    ancestry.pop();
}

#[cfg(test)]
mod tests;
