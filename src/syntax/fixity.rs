//! Infix operators: their declarations, and how a chain of them groups.

use super::lexer::{is_infix_separator_byte, is_operator_byte, Token, TokenKind};
use super::{parser_error, Parser};
use crate::authored;
use crate::diagnostic::{ByteSpan, SourceSnapshot};
use crate::error::MagError;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Associativity {
    Left,
    Right,
    None,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Fixity {
    precedence: u8,
    associativity: Associativity,
    span: ByteSpan,
}

impl<'a> Parser<'a> {
    pub(super) fn skip_fixity(&mut self) -> Result<(), MagError> {
        while !self.at_newline() && !self.at_eof() {
            self.bump();
        }
        Ok(())
    }

    /// Turns `a + b * c` into calls, as the fixities of the operators say.
    pub(super) fn reassociate(
        &self,
        operands: Vec<authored::Expr>,
        operators: Vec<(String, ByteSpan)>,
    ) -> Result<authored::Expr, MagError> {
        let internal = |what: &str| self.here(format!("internal parser error: {what}"));
        let mut operands = operands.into_iter();
        let mut operand = || operands.next().ok_or_else(|| internal("missing operand"));
        let mut values = vec![operand()?];
        let mut stack: Vec<(String, Fixity)> = Vec::new();
        for (operator, span) in operators {
            let fixity = self.fixities.get(&operator).copied().unwrap_or(Fixity {
                precedence: 9,
                associativity: Associativity::Left,
                span,
            });
            while let Some((top_name, top)) = stack.last() {
                if top.precedence == fixity.precedence
                    && (top.associativity != fixity.associativity
                        || top.associativity == Associativity::None)
                {
                    return Err(self.error(
                        "MAG2010",
                        format!(
                            "conflicting fixities for '{top_name}' and '{operator}' at precedence {}",
                            fixity.precedence
                        ),
                        span,
                        Some((format!("'{top_name}' fixity declared here"), top.span)),
                    ));
                }
                let reduce = top.precedence > fixity.precedence
                    || (top.precedence == fixity.precedence
                        && fixity.associativity == Associativity::Left);
                if !reduce {
                    break;
                }
                reduce_operator(&mut values, &mut stack);
            }
            stack.push((operator, fixity));
            values.push(operand()?);
        }
        while !stack.is_empty() {
            reduce_operator(&mut values, &mut stack);
        }
        values.pop().ok_or_else(|| internal("no value"))
    }

    pub(super) fn take_infix_operator(&mut self) -> Result<Option<(String, ByteSpan)>, MagError> {
        let token = self.peek().clone();
        let (name, symbolic) = match &token.kind {
            TokenKind::Operator(op) if !matches!(op.as_str(), "=" | "|" | ">" | "<") => {
                (op.clone(), true)
            }
            TokenKind::Arrow => ("->".to_owned(), true),
            // A name directly before a closing delimiter, a comma or a colon
            // has no right operand, so it is the next element of a sequence
            // that lacks its separator, not an infix operator.
            TokenKind::Ident(name)
                if !matches!(
                    name.as_str(),
                    "then" | "else" | "case" | "let" | "type" | "import" | "as"
                ) && !matches!(
                    self.peek_n(1).kind,
                    TokenKind::Punct(')' | ']' | '}' | ',' | ':') | TokenKind::Eof
                ) =>
            {
                (name.clone(), name.bytes().all(is_operator_byte))
            }
            _ => return Ok(None),
        };
        if symbolic {
            self.require_symbolic_infix_spacing(&token)?;
        }
        self.bump();
        Ok(Some((name, token.span)))
    }

    fn require_symbolic_infix_spacing(&self, token: &Token) -> Result<(), MagError> {
        let separated_left = token.span.start > 0
            && is_infix_separator_byte(self.source.text.as_bytes()[token.span.start - 1]);
        let separated_right = token.span.end < self.source.text.len()
            && is_infix_separator_byte(self.source.text.as_bytes()[token.span.end]);
        if separated_left && separated_right {
            return Ok(());
        }
        let side = match (separated_left, separated_right) {
            (false, false) => "before and after",
            (false, true) => "before",
            (true, false) => "after",
            (true, true) => unreachable!(),
        };
        let operator = &self.source.text[token.span.start..token.span.end];
        Err(self.error(
            "MAG2012",
            format!(
                "symbolic infix operator '{operator}' requires whitespace {side} it; write infix operators with spaces on both sides"
            ),
            token.span,
            None,
        ))
    }
}

/// Applies the last operator to the last two values.
fn reduce_operator(values: &mut Vec<authored::Expr>, operators: &mut Vec<(String, Fixity)>) {
    if let (Some((operator, _)), Some(right), Some(left)) =
        (operators.pop(), values.pop(), values.pop())
    {
        values.push(authored::Expr::Call {
            callee: Box::new(authored::Expr::Name(operator.into())),
            type_args: None,
            args: vec![left, right],
        });
    }
}

fn fixity_name_at(tokens: &[Token], cursor: usize) -> Option<(String, ByteSpan, usize)> {
    let token = tokens.get(cursor)?;
    match &token.kind {
        TokenKind::Ident(name) | TokenKind::Operator(name) => {
            Some((name.clone(), token.span, cursor + 1))
        }
        TokenKind::Punct('(') => {
            let name_token = tokens.get(cursor + 1)?;
            let name = match &name_token.kind {
                TokenKind::Ident(name) | TokenKind::Operator(name) => name.clone(),
                TokenKind::Arrow => "->".into(),
                TokenKind::FatArrow => "=>".into(),
                _ => return None,
            };
            matches!(tokens.get(cursor + 2)?.kind, TokenKind::Punct(')')).then_some((
                name,
                name_token.span,
                cursor + 3,
            ))
        }
        _ => None,
    }
}

pub(super) fn scan_fixities(
    source: &SourceSnapshot,
    tokens: &[Token],
) -> Result<HashMap<String, Fixity>, MagError> {
    let invalid = |message: &str, span| parser_error(source, "MAG2002", message, span, None);
    let mut fixities = HashMap::new();
    let mut index = 0;
    while index < tokens.len() {
        while matches!(tokens[index].kind, TokenKind::Newline) {
            index += 1;
        }
        let start = tokens.get(index).map_or(
            ByteSpan::new(source.text.len(), source.text.len()),
            |token| token.span,
        );
        let (associativity, mut cursor) = match tokens.get(index).map(|token| &token.kind) {
            Some(TokenKind::Ident(word)) if word == "infixl" => (Associativity::Left, index + 1),
            Some(TokenKind::Ident(word)) if word == "infixr" => (Associativity::Right, index + 1),
            Some(TokenKind::Ident(word)) if word == "infix" => (Associativity::None, index + 1),
            Some(TokenKind::Ident(word)) if word == "fixity" => {
                let assoc = match tokens.get(index + 1).map(|token| &token.kind) {
                    Some(TokenKind::Ident(word)) if word == "left" => Associativity::Left,
                    Some(TokenKind::Ident(word)) if word == "right" => Associativity::Right,
                    Some(TokenKind::Ident(word)) if word == "none" => Associativity::None,
                    _ => {
                        index += 1;
                        continue;
                    }
                };
                (assoc, index + 2)
            }
            _ => {
                while !matches!(tokens[index].kind, TokenKind::Newline | TokenKind::Eof) {
                    index += 1;
                }
                if matches!(tokens[index].kind, TokenKind::Eof) {
                    break;
                }
                continue;
            }
        };
        let Some(Token {
            kind: TokenKind::Int(precedence),
            ..
        }) = tokens.get(cursor)
        else {
            return Err(invalid(
                "fixity declaration requires precedence 0..9",
                start,
            ));
        };
        let precedence = u8::try_from(*precedence)
            .ok()
            .filter(|value| *value <= 9)
            .ok_or_else(|| invalid("fixity precedence must be 0..9", tokens[cursor].span))?;
        cursor += 1;
        loop {
            let (operator, span, next) = fixity_name_at(tokens, cursor).ok_or_else(|| {
                let span = tokens.get(cursor).map_or(start, |token| token.span);
                invalid("fixity declaration requires a term name", span)
            })?;
            let fixity = Fixity {
                precedence,
                associativity,
                span,
            };
            if let Some(previous) = fixities.insert(operator.clone(), fixity) {
                return Err(parser_error(
                    source,
                    "MAG2003",
                    format!("duplicate fixity declaration for '{operator}'"),
                    span,
                    Some(("previous declaration".into(), previous.span)),
                ));
            }
            cursor = next;
            if tokens
                .get(cursor)
                .is_some_and(|token| token.kind == TokenKind::Punct(','))
            {
                cursor += 1;
                continue;
            }
            index = cursor;
            break;
        }
    }
    Ok(fixities)
}
