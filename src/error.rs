use crate::diagnostic::SyntaxDiagnostic;
use crate::types::declared_parameter;

#[derive(Debug, thiserror::Error)]
pub enum MagError {
    #[error("{0}")]
    Syntax(Box<SyntaxDiagnostic>),
    #[error("eval: {0}")]
    Eval(String),
    #[error("evaluation budget exceeded: {0}")]
    Budget(String),
    #[error("type error: {0}")]
    Type(String),
    /// The program asks for a type that a call left open. `within` says how it got there.
    #[error("type error: {within}nothing says what the type parameter {} is", declared_parameter(.variable).unwrap_or(.variable))]
    OpenType { variable: String, within: String },
    #[error("unresolved symbol: {0}")]
    Unresolved(String),
    #[error("arity: expected {expected}, got {got}")]
    Arity { expected: usize, got: usize },
}
