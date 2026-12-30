//! Parts of error messages.

use super::variables::is_inference_variable;
use crate::authored::Place;
use crate::diagnostic::{ByteSpan, SyntaxDiagnostic};
use crate::error::MagError;
use crate::types::MagType;

pub(super) fn located_error(
    code: &'static str,
    place: &Place,
    span: ByteSpan,
    message: String,
) -> MagError {
    MagError::Syntax(Box::new(SyntaxDiagnostic::new(
        code,
        "typecheck",
        message,
        &place.source,
        span,
        None,
    )))
}

/// A type as a program writes it, with `_` for what is not known.
pub(crate) fn written_type(ty: &MagType) -> String {
    let list = |types: &[MagType]| {
        types
            .iter()
            .map(written_type)
            .collect::<Vec<_>>()
            .join(", ")
    };
    match ty {
        MagType::Var(_) if is_inference_variable(ty) => "_".into(),
        MagType::EmptyList => "List<_>".into(),
        MagType::Named(name, arguments) => {
            let own = format!("{}.", crate::env::PROGRAM);
            let name = name.strip_prefix(&own).unwrap_or(name);
            if arguments.is_empty() {
                name.into()
            } else {
                format!("{name}<{}>", list(arguments))
            }
        }
        MagType::TypeTag(item) => format!("TypeTag<{}>", written_type(item)),
        MagType::List(item) => format!("List<{}>", written_type(item)),
        MagType::Set(item) => format!("Set<{}>", written_type(item)),
        MagType::Map(key, value) => format!("Map<{}, {}>", written_type(key), written_type(value)),
        MagType::Product(items) if items.len() == 1 => format!("({},)", list(items)),
        MagType::Product(items) => format!("({})", list(items)),
        MagType::Function(params, result) => {
            format!("fn({}) -> {}", list(params), written_type(result))
        }
        _ => ty.to_string(),
    }
}
