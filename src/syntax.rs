//! Reads the text of a module into the forms of `authored.rs`.

mod cursor;
mod declarations;
mod expressions;
mod fixity;
mod lexer;
#[cfg(test)]
mod tests;
mod types;

use crate::authored;
use crate::diagnostic::{ByteSpan, SourceSnapshot, SyntaxDiagnostic};
use crate::error::MagError;
use declarations::scan_lets;
use fixity::{scan_fixities, Fixity};
use lexer::{Lexer, Token};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Which profile phases a source counts towards.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SourceRole {
    Entry,
    Module,
}

pub(crate) fn parse_source(
    source: &SourceSnapshot,
    profiler: Option<&crate::profile::CompileProfiler>,
    role: SourceRole,
) -> Result<authored::Module, MagError> {
    let (lex, parse) = match role {
        SourceRole::Entry => (
            crate::profile::Phase::EntryLex,
            crate::profile::Phase::EntryParse,
        ),
        SourceRole::Module => (
            crate::profile::Phase::ModuleLex,
            crate::profile::Phase::ModuleParse,
        ),
    };
    let phase = profiler.map(|profiler| profiler.start_phase(lex));
    let tokens = Lexer::new(source).tokenize()?;
    drop(phase);
    let _phase = profiler.map(|profiler| profiler.start_phase(parse));
    Parser::new(source, tokens)?.parse_module()
}

pub(crate) fn parse_type(text: &str) -> Result<authored::Type, MagError> {
    let source = SourceSnapshot::named("<type>", text);
    let tokens = Lexer::new(&source).tokenize()?;
    Parser::new(&source, tokens)?.parse_type()
}

struct Parser<'a> {
    source: &'a SourceSnapshot,
    /// The same source, for the forms the checker may report errors about.
    shared_source: Arc<SourceSnapshot>,
    tokens: Vec<Token>,
    cursor: usize,
    fixities: HashMap<String, Fixity>,
    imports: Vec<authored::Import>,
    /// Names bound around the cursor, one set per enclosing scope.
    bound_names: Vec<HashSet<String>>,
    /// Type parameters of the bindings around the cursor, outermost first.
    outer_type_params: Vec<TypeParameter>,
    allow_brace_construct: bool,
}

/// The pattern that stands for all constructors without a case of their own.
const ANYTHING_ELSE: &str = "_";

/// A type parameter where a binding declares it.
struct TypeParameter {
    name: String,
    binding: String,
    span: ByteSpan,
}

impl<'a> Parser<'a> {
    fn new(source: &'a SourceSnapshot, tokens: Vec<Token>) -> Result<Self, MagError> {
        let fixities = scan_fixities(source, &tokens)?;
        let bound_names = vec![scan_lets(&tokens, 0)];
        let parser = Self {
            source,
            shared_source: Arc::new(source.clone()),
            tokens,
            cursor: 0,
            fixities,
            imports: Vec::new(),
            bound_names,
            outer_type_params: Vec::new(),
            allow_brace_construct: true,
        };
        Ok(parser)
    }

    fn parse_module(mut self) -> Result<authored::Module, MagError> {
        let mut forms = Vec::new();
        self.newlines();
        while !self.at_eof() {
            if self.at_word("import") {
                self.parse_import()?;
            } else if self.at_word("fixity")
                || self.at_word("infixl")
                || self.at_word("infixr")
                || self.at_word("infix")
            {
                self.skip_fixity()?;
            } else if self.at_word("type") || self.at_word("newtype") || self.at_alias_declaration()
            {
                forms.extend(self.parse_type_declaration()?);
            } else if self.at_word("let") {
                forms.push(authored::Form::Block(self.parse_let()?));
            } else {
                forms.push(authored::Form::Block(authored::BlockItem::Expr(
                    self.parse_expr(None)?,
                )));
            }
            self.require_separator()?;
        }
        let mut result = self
            .imports
            .into_iter()
            .map(authored::Form::Import)
            .collect::<Vec<_>>();
        result.extend(forms);
        Ok(authored::Module { forms: result })
    }
}

fn parser_error(
    source: &SourceSnapshot,
    code: &'static str,
    message: impl Into<String>,
    span: ByteSpan,
    related: Option<(String, ByteSpan)>,
) -> MagError {
    MagError::Syntax(Box::new(SyntaxDiagnostic::new(
        code,
        "parser",
        message.into(),
        source,
        span,
        related,
    )))
}
