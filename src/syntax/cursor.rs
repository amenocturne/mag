//! Reading one token after another, and errors about the token that is there.

use super::lexer::{Token, TokenKind};
use super::{parser_error, Parser};
use crate::authored;
use crate::diagnostic::ByteSpan;
use crate::error::MagError;

impl<'a> Parser<'a> {
    /// Parses the elements of a comma-separated sequence whose opening
    /// delimiter is already consumed, through its closing delimiter. Every
    /// such form shares these rules: line breaks around elements and commas
    /// are insignificant, and a comma after the last element is optional.
    pub(super) fn comma_separated<T>(
        &mut self,
        closer: Closer,
        element: &str,
        mut parse_element: impl FnMut(&mut Self) -> Result<T, MagError>,
    ) -> Result<Vec<T>, MagError> {
        let mut elements = Vec::new();
        self.newlines();
        if self.eat_closer(closer) {
            return Ok(elements);
        }
        loop {
            elements.push(parse_element(self)?);
            if !self.sequence_continues(closer, element)? {
                return Ok(elements);
            }
        }
    }

    /// Consumes what follows one element of a comma-separated sequence and
    /// reports whether another element follows. A missing comma is reported
    /// at the end of the element it should follow, so the diagnostic points at
    /// the gap rather than at whatever token comes next, possibly lines later.
    pub(super) fn sequence_continues(
        &mut self,
        closer: Closer,
        element: &str,
    ) -> Result<bool, MagError> {
        let element_end = self.tokens[self.cursor.saturating_sub(1)].span.end;
        self.newlines();
        if self.eat_closer(closer) {
            return Ok(false);
        }
        if !self.eat_punct(',') {
            return Err(self.parse_error(
                format!("expected ',' or '{closer}' after {element}"),
                ByteSpan::new(element_end, element_end),
            ));
        }
        self.newlines();
        Ok(!self.eat_closer(closer))
    }

    fn eat_closer(&mut self, closer: Closer) -> bool {
        match closer {
            Closer::Punct(punct) => self.eat_punct(punct),
            Closer::Operator(operator) => self.eat_operator(operator),
        }
    }

    pub(super) fn expect_name_path(&mut self) -> Result<authored::NamePath, MagError> {
        let mut segments = vec![self.expect_name()?];
        while self.eat_punct('.') {
            segments.push(self.expect_name()?);
        }
        Ok(authored::NamePath::from_segments(segments))
    }

    pub(super) fn require_separator(&mut self) -> Result<(), MagError> {
        if self.at_newline() {
            self.newlines();
            return Ok(());
        }
        if self.at_eof() || self.at_punct('}') {
            return Ok(());
        }
        Err(self.here("expected newline"))
    }

    pub(super) fn newlines(&mut self) {
        while self.at_newline() {
            self.bump();
        }
    }

    pub(super) fn at_newline(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Newline)
    }

    pub(super) fn at_eof(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }

    pub(super) fn at_word(&self, word: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Ident(value) if value == word)
    }

    pub(super) fn eat_word(&mut self, word: &str) -> bool {
        if self.at_word(word) {
            self.bump();
            true
        } else {
            false
        }
    }

    pub(super) fn expect_word(&mut self, word: &str) -> Result<(), MagError> {
        if self.eat_word(word) {
            Ok(())
        } else {
            Err(self.here(format!("expected '{word}'")))
        }
    }

    pub(super) fn at_operator(&self, operator: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Operator(value) if value == operator)
    }

    pub(super) fn eat_operator(&mut self, operator: &str) -> bool {
        if self.at_operator(operator) {
            self.bump();
            return true;
        }
        if operator == ">" {
            let token = self.peek().clone();
            if let TokenKind::Operator(value) = &token.kind {
                if let Some(rest) = value.strip_prefix('>') {
                    if rest.is_empty() {
                        self.bump();
                    } else {
                        self.tokens[self.cursor] = Token {
                            kind: TokenKind::Operator(rest.to_owned()),
                            span: ByteSpan::new(token.span.start + 1, token.span.end),
                        };
                    }
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn expect_operator(&mut self, operator: &str) -> Result<(), MagError> {
        if self.eat_operator(operator) {
            Ok(())
        } else {
            Err(self.here(format!("expected '{operator}'")))
        }
    }

    pub(super) fn eat_arrow(&mut self) -> bool {
        if matches!(self.peek().kind, TokenKind::Arrow) {
            self.bump();
            true
        } else {
            false
        }
    }

    pub(super) fn expect_arrow(&mut self) -> Result<(), MagError> {
        if self.eat_arrow() {
            Ok(())
        } else {
            Err(self.here("expected '->'"))
        }
    }

    pub(super) fn expect_fat_arrow(&mut self) -> Result<(), MagError> {
        if matches!(self.peek().kind, TokenKind::FatArrow) {
            self.bump();
            Ok(())
        } else {
            Err(self.here("expected '=>'"))
        }
    }

    pub(super) fn at_punct(&self, punct: char) -> bool {
        self.peek().kind == TokenKind::Punct(punct)
    }

    pub(super) fn eat_punct(&mut self, punct: char) -> bool {
        if self.at_punct(punct) {
            self.bump();
            true
        } else {
            false
        }
    }

    pub(super) fn expect_punct(&mut self, punct: char) -> Result<(), MagError> {
        if self.eat_punct(punct) {
            Ok(())
        } else {
            Err(self.here(format!("expected '{punct}'")))
        }
    }

    pub(super) fn expect_binding_name(&mut self) -> Result<String, MagError> {
        if self.eat_punct('(') {
            let token = self.bump().clone();
            let name = match token.kind {
                TokenKind::Ident(name) | TokenKind::Operator(name) => name,
                TokenKind::Arrow => "->".into(),
                TokenKind::FatArrow => "=>".into(),
                _ => return Err(self.parse_error("expected operator binding name", token.span)),
            };
            self.expect_punct(')')?;
            Ok(name)
        } else {
            self.expect_name()
        }
    }

    pub(super) fn expect_name(&mut self) -> Result<String, MagError> {
        let token = self.bump().clone();
        match token.kind {
            TokenKind::Ident(name) | TokenKind::Operator(name) => Ok(name),
            _ => Err(self.parse_error("expected name", token.span)),
        }
    }

    pub(super) fn peek(&self) -> &Token {
        &self.tokens[self.cursor]
    }

    pub(super) fn peek_n(&self, offset: usize) -> &Token {
        let last = self.tokens.len().saturating_sub(1);
        &self.tokens[(self.cursor + offset).min(last)]
    }

    pub(super) fn bump(&mut self) -> &Token {
        let index = self.cursor;
        if !self.at_eof() {
            self.cursor += 1;
        }
        &self.tokens[index]
    }

    pub(super) fn here(&self, message: impl Into<String>) -> MagError {
        self.parse_error(message, self.peek().span)
    }

    pub(super) fn parse_error(&self, message: impl Into<String>, span: ByteSpan) -> MagError {
        self.error("MAG2001", message, span, None)
    }

    pub(super) fn error(
        &self,
        code: &'static str,
        message: impl Into<String>,
        span: ByteSpan,
        related: Option<(String, ByteSpan)>,
    ) -> MagError {
        parser_error(self.source, code, message, span, related)
    }
}

/// The token that closes a comma-separated sequence.
#[derive(Debug, Clone, Copy)]
pub(super) enum Closer {
    Punct(char),
    Operator(&'static str),
}

impl std::fmt::Display for Closer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Punct(punct) => write!(formatter, "{punct}"),
            Self::Operator(operator) => formatter.write_str(operator),
        }
    }
}
