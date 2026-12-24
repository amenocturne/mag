//! The tokens of a source text.

use crate::diagnostic::{ByteSpan, SourceSnapshot, SyntaxDiagnostic};
use crate::error::MagError;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum TokenKind {
    Ident(String),
    Operator(String),
    String(String),
    Int(i64),
    Float(f64),
    Newline,
    Punct(char),
    Arrow,
    FatArrow,
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Token {
    pub(super) kind: TokenKind,
    pub(super) span: ByteSpan,
}

pub(super) struct Lexer<'a> {
    source: &'a SourceSnapshot,
    text: &'a str,
    cursor: usize,
}

impl<'a> Lexer<'a> {
    pub(super) fn new(source: &'a SourceSnapshot) -> Self {
        Self {
            source,
            text: &source.text,
            cursor: 0,
        }
    }

    pub(super) fn tokenize(mut self) -> Result<Vec<Token>, MagError> {
        let mut tokens = Vec::new();
        while self.cursor < self.text.len() {
            let start = self.cursor;
            let byte = self.text.as_bytes()[self.cursor];
            match byte {
                b' ' | b'\t' | b'\r' => self.cursor += 1,
                b'\n' => {
                    self.cursor += 1;
                    tokens.push(self.token(TokenKind::Newline, start));
                }
                b'/' if self.peek_byte(1) == Some(b'/') => {
                    self.skip_while(|byte| byte != b'\n');
                }
                b'"' => tokens.push(self.lex_string()?),
                b'`' => tokens.push(self.lex_backtick()?),
                b'0'..=b'9' => tokens.push(self.lex_number(false)?),
                b'-' if self.peek_byte(1).is_some_and(|next| next.is_ascii_digit())
                    && !tokens
                        .last()
                        .is_some_and(|token| token_can_end_expression(&token.kind)) =>
                {
                    tokens.push(self.lex_number(true)?)
                }
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => tokens.push(self.lex_ident()),
                b'-' if self.peek_byte(1) == Some(b'>') => {
                    self.cursor += 2;
                    tokens.push(self.token(TokenKind::Arrow, start));
                }
                b'=' if self.peek_byte(1) == Some(b'>') => {
                    self.cursor += 2;
                    tokens.push(self.token(TokenKind::FatArrow, start));
                }
                b'(' | b')' | b'[' | b']' | b'{' | b'}' | b',' | b':' | b'.' => {
                    self.cursor += 1;
                    tokens.push(self.token(TokenKind::Punct(byte as char), start));
                }
                _ if is_operator_byte(byte) => tokens.push(self.lex_operator()),
                _ => {
                    self.next_char();
                    return Err(self.error(
                        "MAG1001",
                        "unexpected character",
                        ByteSpan::new(start, self.cursor),
                    ));
                }
            }
        }
        tokens.push(self.token(TokenKind::Eof, self.cursor));
        Ok(tokens)
    }

    fn lex_string(&mut self) -> Result<Token, MagError> {
        let start = self.cursor;
        if self.text[self.cursor..].starts_with("\"\"\"") {
            self.cursor += 3;
            let body_start = self.cursor;
            if let Some(offset) = self.text[self.cursor..].find("\"\"\"") {
                let value = self.text[body_start..self.cursor + offset].to_owned();
                self.cursor += offset + 3;
                return Ok(self.token(TokenKind::String(value), start));
            }
            return Err(self.error(
                "MAG1002",
                "unterminated raw string",
                ByteSpan::new(start, self.text.len()),
            ));
        }
        self.cursor += 1;
        let mut value = String::new();
        while self.cursor < self.text.len() {
            let ch_start = self.cursor;
            let ch = self.next_char();
            match ch {
                '"' => return Ok(self.token(TokenKind::String(value), start)),
                '\n' => {
                    return Err(self.error(
                        "MAG1003",
                        "newline in quoted string",
                        ByteSpan::new(ch_start, self.cursor),
                    ))
                }
                '\\' => {
                    let escape_start = ch_start;
                    if self.cursor >= self.text.len() {
                        break;
                    }
                    let escaped = self.next_char();
                    match escaped {
                        'n' => value.push('\n'),
                        't' => value.push('\t'),
                        '\\' => value.push('\\'),
                        '"' => value.push('"'),
                        _ => {
                            return Err(self.error(
                                "MAG1004",
                                format!("unsupported string escape \\{escaped}"),
                                ByteSpan::new(escape_start, self.cursor),
                            ))
                        }
                    }
                }
                other => value.push(other),
            }
        }
        Err(self.error(
            "MAG1002",
            "unterminated string",
            ByteSpan::new(start, self.text.len()),
        ))
    }

    fn lex_backtick(&mut self) -> Result<Token, MagError> {
        let start = self.cursor;
        self.cursor += 1;
        let body = self.cursor;
        while self.cursor < self.text.len() && self.text.as_bytes()[self.cursor] != b'`' {
            if self.text.as_bytes()[self.cursor] == b'\n' {
                return Err(self.error(
                    "MAG1005",
                    "newline in backtick identifier",
                    ByteSpan::new(start, self.cursor),
                ));
            }
            self.next_char();
        }
        if self.cursor == self.text.len() {
            return Err(self.error(
                "MAG1005",
                "unterminated backtick identifier",
                ByteSpan::new(start, self.cursor),
            ));
        }
        if self.cursor == body {
            return Err(self.error(
                "MAG1005",
                "backtick identifier cannot be empty",
                ByteSpan::new(start, self.cursor + 1),
            ));
        }
        let value = self.text[body..self.cursor].to_owned();
        self.cursor += 1;
        Ok(self.token(TokenKind::Ident(value), start))
    }

    fn lex_number(&mut self, signed: bool) -> Result<Token, MagError> {
        let start = self.cursor;
        if signed {
            self.cursor += 1;
        }
        self.skip_while(|byte| byte.is_ascii_digit());
        let float = self.peek_byte(0) == Some(b'.')
            && self.peek_byte(1).is_some_and(|byte| byte.is_ascii_digit());
        if float {
            self.cursor += 1;
            self.skip_while(|byte| byte.is_ascii_digit());
        }
        let text = &self.text[start..self.cursor];
        let kind = if float {
            TokenKind::Float(text.parse().map_err(|_| {
                self.error(
                    "MAG1006",
                    "invalid float",
                    ByteSpan::new(start, self.cursor),
                )
            })?)
        } else {
            TokenKind::Int(text.parse().map_err(|_| {
                self.error(
                    "MAG1006",
                    "integer is outside the Int range",
                    ByteSpan::new(start, self.cursor),
                )
            })?)
        };
        Ok(self.token(kind, start))
    }

    fn lex_ident(&mut self) -> Token {
        let start = self.cursor;
        self.skip_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'\''));
        self.token(
            TokenKind::Ident(self.text[start..self.cursor].to_owned()),
            start,
        )
    }

    fn lex_operator(&mut self) -> Token {
        let start = self.cursor;
        while self.cursor < self.text.len() && is_operator_byte(self.text.as_bytes()[self.cursor]) {
            if self.text[self.cursor..].starts_with("//")
                || self.text[self.cursor..].starts_with("->")
                || self.text[self.cursor..].starts_with("=>")
            {
                break;
            }
            self.cursor += 1;
        }
        self.token(
            TokenKind::Operator(self.text[start..self.cursor].to_owned()),
            start,
        )
    }

    fn skip_while(&mut self, keep: impl Fn(u8) -> bool) {
        while self.peek_byte(0).is_some_and(&keep) {
            self.cursor += 1;
        }
    }
    fn next_char(&mut self) -> char {
        let ch = self.text[self.cursor..].chars().next().unwrap_or('\0');
        self.cursor += ch.len_utf8();
        ch
    }
    fn peek_byte(&self, offset: usize) -> Option<u8> {
        self.text.as_bytes().get(self.cursor + offset).copied()
    }
    fn token(&self, kind: TokenKind, start: usize) -> Token {
        Token {
            kind,
            span: ByteSpan::new(start, self.cursor),
        }
    }
    fn error(&self, code: &'static str, message: impl Into<String>, span: ByteSpan) -> MagError {
        MagError::Syntax(Box::new(SyntaxDiagnostic::new(
            code,
            "lexer",
            message.into(),
            self.source,
            span,
            None,
        )))
    }
}

fn token_can_end_expression(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_)
            | TokenKind::String(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::Punct(')' | ']' | '}')
    )
}

pub(super) fn is_infix_separator_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

pub(super) fn is_operator_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'*'
            | b'+'
            | b'-'
            | b'/'
            | b'<'
            | b'='
            | b'>'
            | b'?'
            | b'@'
            | b'\\'
            | b'^'
            | b'|'
            | b'~'
    )
}
