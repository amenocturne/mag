//! Expressions, blocks and lambdas.

use super::cursor::Closer;
use super::declarations::scan_lets;
use super::lexer::TokenKind;
use super::{Parser, ANYTHING_ELSE};
use crate::authored;
use crate::diagnostic::ByteSpan;
use crate::error::MagError;

impl<'a> Parser<'a> {
    pub(super) fn parse_expr(
        &mut self,
        expected: Option<&authored::Type>,
    ) -> Result<authored::Expr, MagError> {
        let first = self.parse_ascription(expected.filter(|_| !self.at_bracketed_operand()))?;
        let mut operands = vec![first];
        let mut operators = Vec::new();
        while let Some((operator, span)) = self.take_infix_operator()? {
            self.newlines();
            operators.push((operator, span));
            operands.push(self.parse_ascription(None)?);
        }
        self.reassociate(operands, operators)
    }

    /// Whether the brackets that start here are called, read a field of, or are
    /// the left operand of an operator, so that the type expected of the whole
    /// expression is not theirs: `(|n| => n) >>> show`.
    fn at_bracketed_operand(&self) -> bool {
        let mut depth = 0usize;
        for (index, token) in self.tokens.iter().enumerate().skip(self.cursor) {
            match token.kind {
                TokenKind::Punct('(' | '[' | '{') => depth += 1,
                TokenKind::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
                TokenKind::Eof => return false,
                _ => {}
            }
            if depth == 0 {
                return index > self.cursor
                    && match self.tokens.get(index + 1).map(|token| &token.kind) {
                        Some(TokenKind::Punct('(' | '.') | TokenKind::Arrow) => true,
                        Some(TokenKind::Operator(name)) => {
                            !matches!(name.as_str(), "=" | "|" | ">" | "<")
                        }
                        Some(TokenKind::Ident(name)) => !matches!(
                            name.as_str(),
                            "then" | "else" | "case" | "let" | "type" | "import" | "as"
                        ),
                        _ => false,
                    };
            }
        }
        false
    }

    fn parse_ascription(
        &mut self,
        expected: Option<&authored::Type>,
    ) -> Result<authored::Expr, MagError> {
        let mut value = self.parse_postfix(expected)?;
        if self.eat_punct(':') {
            let target = self.parse_type()?;
            value = authored::Expr::Ascribe {
                target,
                value: Box::new(value),
            };
        }
        Ok(value)
    }

    fn parse_postfix(
        &mut self,
        expected: Option<&authored::Type>,
    ) -> Result<authored::Expr, MagError> {
        let mut value = self.parse_primary(expected)?;
        loop {
            if self.eat_operator("<") {
                let authored::Expr::Name(owner) = value else {
                    return Err(self.here("generic application requires a callable name"));
                };
                let arguments = self.parse_call_type_arguments()?;
                if self.eat_punct('(') {
                    let args = self.parse_arguments()?;
                    if args.iter().any(|(label, _)| label.is_some()) {
                        return Err(self.here(MISPLACED_LABEL));
                    }
                    value = authored::Expr::Call {
                        callee: Box::new(authored::Expr::Name(owner)),
                        type_args: Some(arguments),
                        args: args.into_iter().map(|(_, value)| value).collect(),
                    };
                } else {
                    let concrete = arguments
                        .into_iter()
                        .map(|argument| match argument {
                            authored::TypeArgument::Explicit(ty) => Ok(ty),
                            authored::TypeArgument::Infer => Err(self.here(
                                "'_' inference holes are only valid in explicit function calls",
                            )),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let owner_type = authored::Type::Apply {
                        constructor: owner.clone(),
                        arguments: concrete,
                    };
                    if self.eat_punct('.') {
                        let constructor = self.expect_name()?;
                        let arguments = if self.eat_punct('(') {
                            let args = self.parse_arguments()?;
                            self.constructor_arguments(args)?
                        } else if self.allow_brace_construct && self.eat_punct('{') {
                            authored::ConstructorArguments::Named(
                                self.parse_fields(|parser| parser.parse_expr(None))?,
                            )
                        } else {
                            authored::ConstructorArguments::Bare
                        };
                        value = authored::Expr::Construct {
                            owner: owner_type,
                            constructor,
                            arguments,
                        };
                    } else if self.allow_brace_construct && self.eat_punct('{') {
                        value = authored::Expr::Ascribe {
                            target: owner_type,
                            value: Box::new(authored::Expr::Fields(
                                self.parse_fields(|parser| parser.parse_expr(None))?,
                            )),
                        };
                    } else {
                        return Err(self.here(
                            "explicit type arguments must be followed by a call or constructor",
                        ));
                    }
                }
            } else if self.eat_punct('(') {
                let args = self.parse_arguments()?;
                value = self.lower_call(value, args)?;
            } else if self.eat_punct('.') {
                let place = self.place(self.peek().span);
                value = authored::Expr::Field {
                    value: Box::new(value),
                    field: self.expect_name()?,
                    place,
                };
            } else if self.allow_brace_construct && self.at_punct('{') {
                let owner = match &value {
                    authored::Expr::Name(name) => name.clone(),
                    _ => return Err(self.here("only a named type can construct braced fields")),
                };
                self.bump();
                let fields = self.parse_fields(|parser| parser.parse_expr(None))?;
                value = if owner == "artifact" {
                    authored::Expr::Call {
                        callee: Box::new(authored::Expr::Name(owner)),
                        type_args: None,
                        args: vec![authored::Expr::Fields(fields)],
                    }
                } else {
                    authored::Expr::Ascribe {
                        target: authored::Type::Name(owner),
                        value: Box::new(authored::Expr::Fields(fields)),
                    }
                };
            } else {
                break;
            }
        }
        Ok(value)
    }

    fn parse_primary(
        &mut self,
        expected: Option<&authored::Type>,
    ) -> Result<authored::Expr, MagError> {
        self.newlines();
        let token = self.bump().clone();
        match token.kind {
            TokenKind::String(value) => Ok(authored::Expr::Str(value)),
            TokenKind::Int(value) => Ok(authored::Expr::Int(value)),
            TokenKind::Float(value) => Ok(authored::Expr::Float(value)),
            TokenKind::Ident(word) if word == "nil" => Ok(authored::Expr::Unit),
            TokenKind::Ident(word) if word == "true" => Ok(authored::Expr::Bool(true)),
            TokenKind::Ident(word) if word == "false" => Ok(authored::Expr::Bool(false)),
            TokenKind::Ident(word) if word == "if" => self.parse_if(expected),
            TokenKind::Ident(word) if word == "match" => self.parse_match(expected),
            TokenKind::Ident(word) if word == "type_tag" => self.parse_type_tag(),
            TokenKind::Ident(word) => self.parse_name_expression(word),
            TokenKind::Operator(word) if word == "|" => self.parse_lambda(expected, token.span),
            TokenKind::Operator(word) => Ok(authored::Expr::Name(word.into())),
            TokenKind::Punct('[') => self.parse_list(),
            TokenKind::Punct('{') => self.parse_block_after_open(expected),
            TokenKind::Punct('(') => self.parse_parens(expected),
            _ => Err(self.parse_error("expected expression", token.span)),
        }
    }

    fn parse_name_expression(&mut self, word: String) -> Result<authored::Expr, MagError> {
        // A dot after a name bound here reads a field. Any other dotted path is
        // kept whole: after imports the checker decides whether it names a
        // value, a field of a value, or a constructor.
        let bound = self.bound_names.iter().any(|scope| scope.contains(&word));
        let mut segments = vec![word];
        if !bound {
            while self.eat_punct('.') {
                segments.push(self.expect_name()?);
            }
        }
        Ok(authored::Expr::Name(authored::NamePath::from_segments(
            segments,
        )))
    }

    fn parse_lambda(
        &mut self,
        expected: Option<&authored::Type>,
        start: ByteSpan,
    ) -> Result<authored::Expr, MagError> {
        let params = self.comma_separated(Closer::Operator("|"), "lambda parameter", |parser| {
            let start = parser.peek().span.start;
            let pattern = parser.parse_binding_pattern()?;
            let span = ByteSpan::new(start, parser.tokens[parser.cursor - 1].span.end);
            Ok(authored::LambdaParameter { pattern, span })
        })?;
        // Any other type here is an alias, which only the checker can resolve.
        let written = match expected {
            Some(authored::Type::Function { params, result }) => Some((params, result)),
            _ => None,
        };
        if let Some((types, _)) = written {
            if params.len() != types.len() {
                return Err(self.parse_error(
                    format!(
                        "lambda has {} parameters but its expected type has {}",
                        params.len(),
                        types.len()
                    ),
                    start,
                ));
            }
        }
        self.expect_fat_arrow()?;
        self.bound_names.push(
            params
                .iter()
                .flat_map(|param| param.pattern.names())
                .cloned()
                .collect(),
        );
        let body_result = if self.eat_punct('{') {
            self.parse_function_block()
        } else {
            self.parse_expr(written.map(|(_, result)| result.as_ref()))
                .map(|value| vec![authored::BlockItem::Expr(value)])
        };
        self.bound_names.pop();
        let body = body_result?;
        Ok(match written {
            Some((types, result)) => authored::Expr::Function(authored::Function {
                type_params: vec![],
                params: params
                    .into_iter()
                    .zip(types.iter().cloned())
                    .map(|(param, ty)| authored::Parameter {
                        pattern: param.pattern,
                        ty,
                    })
                    .collect(),
                result: result.as_ref().clone(),
                body,
            }),
            None => authored::Expr::Lambda(authored::Lambda {
                params,
                body,
                place: self.place(start),
            }),
        })
    }

    fn place(&self, span: ByteSpan) -> authored::Place {
        authored::Place {
            source: self.shared_source.clone(),
            span,
        }
    }

    fn parse_function_block(&mut self) -> Result<Vec<authored::BlockItem>, MagError> {
        self.bound_names.push(scan_lets(&self.tokens, self.cursor));
        let mut items = Vec::new();
        self.newlines();
        while !self.eat_punct('}') {
            items.push(if self.at_word("let") {
                self.parse_let()?
            } else {
                authored::BlockItem::Expr(self.parse_expr(None)?)
            });
            if !self.at_punct('}') {
                self.require_separator()?;
            }
        }
        if items.is_empty() {
            items.push(authored::BlockItem::Expr(authored::Expr::Unit));
        }
        self.bound_names.pop();
        Ok(items)
    }

    fn parse_if(&mut self, expected: Option<&authored::Type>) -> Result<authored::Expr, MagError> {
        let condition = self.parse_expr(None)?;
        self.expect_word("then")?;
        self.newlines();
        let then_branch = self.parse_expr(expected)?;
        self.expect_word("else")?;
        self.newlines();
        let else_branch = self.parse_expr(expected)?;
        Ok(authored::Expr::If {
            condition: Box::new(condition),
            then_branch: Box::new(then_branch),
            else_branch: Box::new(else_branch),
        })
    }

    fn parse_expr_before_block(&mut self) -> Result<authored::Expr, MagError> {
        let previous = self.allow_brace_construct;
        self.allow_brace_construct = false;
        let result = self.parse_expr(None);
        self.allow_brace_construct = previous;
        result
    }

    fn parse_block_after_open(
        &mut self,
        expected: Option<&authored::Type>,
    ) -> Result<authored::Expr, MagError> {
        let start = self.tokens[self.cursor.saturating_sub(1)].span;
        self.bound_names.push(scan_lets(&self.tokens, self.cursor));
        let mut body = Vec::new();
        self.newlines();
        while self.at_word("let") {
            body.push(self.parse_let()?);
            self.require_separator()?;
        }
        if self.at_punct('}') {
            return Err(self.here("empty block is invalid; write { () }"));
        }
        let result = self.parse_expr(expected)?;
        self.newlines();
        self.expect_punct('}')?;
        self.bound_names.pop();
        if body.is_empty() {
            return Ok(result);
        }
        let result_type = expected.cloned().or_else(|| obvious_expr_type(&result));
        body.push(authored::BlockItem::Expr(result));
        let block = match result_type {
            Some(result) => authored::Expr::Function(authored::Function {
                type_params: Vec::new(),
                params: Vec::new(),
                result,
                body,
            }),
            None => authored::Expr::Lambda(authored::Lambda {
                params: Vec::new(),
                body,
                place: self.place(start),
            }),
        };
        Ok(authored::Expr::Call {
            callee: Box::new(block),
            type_args: None,
            args: Vec::new(),
        })
    }

    fn parse_match(
        &mut self,
        expected: Option<&authored::Type>,
    ) -> Result<authored::Expr, MagError> {
        let value = self.parse_expr_before_block()?;
        self.expect_punct('{')?;
        self.newlines();
        let mut arms = Vec::new();
        while !self.eat_punct('}') {
            let start = self.peek().span;
            self.expect_word("case")?;
            let is_anything_else =
                |arm: &authored::MatchArm| arm.pattern == authored::Pattern::AnythingElse;
            if arms.last().is_some_and(is_anything_else) {
                return Err(self.parse_error(
                    "case _ takes everything that is left, so it has to be the last case",
                    start,
                ));
            }
            let pattern = self.parse_pattern()?;
            self.expect_fat_arrow()?;
            let bound = pattern.binding().map(str::to_owned);
            self.bound_names.push(bound.into_iter().collect());
            let body = self.parse_expr(expected);
            self.bound_names.pop();
            arms.push(authored::MatchArm {
                pattern,
                body: Box::new(body?),
            });
            if self.eat_punct(',') {
                self.newlines();
            } else if !self.at_punct('}') {
                self.require_separator()?;
            }
        }
        if arms.is_empty() {
            return Err(self.here("match requires at least one arm"));
        }
        Ok(authored::Expr::Match {
            value: Box::new(value),
            arms,
        })
    }

    fn parse_pattern(&mut self) -> Result<authored::Pattern, MagError> {
        // A bare pattern names a constructor of the scrutinee's type, which
        // lives in that type's scope; only a qualifying owner is a
        // module-scope name that import aliases may rewrite.
        let start = self.peek().span;
        let name = if self.peek_n(1).kind == TokenKind::Punct('.') {
            self.expect_name_path()?
        } else {
            authored::NamePath::single(self.expect_name()?)
        };
        if name.last() == ANYTHING_ELSE {
            if name.owner().is_some() || self.at_punct('(') {
                return Err(self.parse_error(
                    "case _ is for all constructors without a case of their own, so it names no type and binds no payload; write case _ =>",
                    start,
                ));
            }
            return Ok(authored::Pattern::AnythingElse);
        }
        let binding = if self.eat_punct('(') {
            if self.at_punct(')') {
                return Err(self.here(
                    "a case binds its payload as Constructor(name); a constructor without a payload is matched as the bare name",
                ));
            }
            let binding = self.expect_name()?;
            self.expect_punct(')')?;
            Some(binding)
        } else {
            None
        };
        Ok(authored::Pattern::Constructor { name, binding })
    }

    fn parse_type_tag(&mut self) -> Result<authored::Expr, MagError> {
        self.expect_operator("<")?;
        let ty = self.parse_type()?;
        self.expect_operator(">")?;
        self.expect_punct('(')?;
        self.expect_punct(')')?;
        Ok(authored::Expr::TypeTag(ty))
    }

    fn parse_list(&mut self) -> Result<authored::Expr, MagError> {
        let items = self.comma_separated(Closer::Punct(']'), "list element", |parser| {
            parser.parse_expr(None)
        })?;
        Ok(authored::Expr::Vector(items))
    }

    fn parse_parens(
        &mut self,
        expected: Option<&authored::Type>,
    ) -> Result<authored::Expr, MagError> {
        self.newlines();
        if self.eat_punct(')') {
            return Ok(authored::Expr::Unit);
        }
        if self.peek_n(1).kind == TokenKind::Punct(')') {
            let name = match self.peek().kind.clone() {
                TokenKind::Operator(name) => Some(name),
                TokenKind::Arrow => Some("->".into()),
                TokenKind::FatArrow => Some("=>".into()),
                _ => None,
            };
            if let Some(name) = name {
                self.bump();
                self.bump();
                return Ok(authored::Expr::Name(name.into()));
            }
        }
        let first = if self.at_operator("|") {
            self.parse_primary(expected)?
        } else {
            self.parse_expr(None)?
        };
        // Only a comma makes a tuple: `(value)` on one line or several is grouping.
        let after_first = self.cursor;
        self.newlines();
        if self.eat_punct(')') {
            return Ok(first);
        }
        self.cursor = after_first;
        let mut items = vec![first];
        while self.sequence_continues(Closer::Punct(')'), "parenthesized expression")? {
            items.push(self.parse_expr(None)?);
        }
        // An expected type is checked where the tuple is used, an ascription only
        // when the program runs.
        let target = match expected {
            Some(_) => None,
            None => items
                .iter()
                .map(obvious_expr_type)
                .collect::<Option<Vec<_>>>()
                .map(authored::Type::Product),
        };
        Ok(match target {
            Some(target) => authored::Expr::Ascribe {
                target,
                value: Box::new(authored::Expr::Vector(items)),
            },
            None => authored::Expr::Tuple(items),
        })
    }

    /// Parses the arguments of a call, each with the label it has as a
    /// constructor argument: `C(label: value)`.
    fn parse_arguments(&mut self) -> Result<Vec<Argument>, MagError> {
        self.comma_separated(Closer::Punct(')'), "argument", |parser| {
            let labelled = matches!(parser.peek().kind, TokenKind::Ident(_))
                && parser.peek_n(1).kind == TokenKind::Punct(':');
            let label = if labelled {
                let name = parser.expect_name()?;
                parser.expect_punct(':')?;
                Some(name)
            } else {
                None
            };
            Ok((label, parser.parse_expr(None)?))
        })
    }

    /// Lowers `callee(args)`. Labelled arguments exist only for constructors, so
    /// they select a construction syntactically. A positional dotted call stays
    /// a call: only the checker knows, after imports, whether its path names a
    /// function or a constructor.
    fn lower_call(
        &self,
        callee: authored::Expr,
        args: Vec<Argument>,
    ) -> Result<authored::Expr, MagError> {
        if args.iter().all(|(label, _)| label.is_none()) {
            return Ok(authored::Expr::Call {
                callee: Box::new(callee),
                type_args: None,
                args: args.into_iter().map(|(_, value)| value).collect(),
            });
        }
        let owner = match &callee {
            authored::Expr::Name(path) => path.owner().map(|owner| (owner, path.last().to_owned())),
            _ => None,
        };
        let Some((owner, constructor)) = owner else {
            return Err(self.here(MISPLACED_LABEL));
        };
        Ok(authored::Expr::Construct {
            owner: authored::Type::Name(owner),
            constructor,
            arguments: self.constructor_arguments(args)?,
        })
    }

    fn constructor_arguments(
        &self,
        args: Vec<Argument>,
    ) -> Result<authored::ConstructorArguments, MagError> {
        let mut positional = Vec::new();
        let mut named = Vec::new();
        for (label, value) in args {
            match label {
                None => positional.push(value),
                Some(name) => named.push((name, value)),
            }
        }
        match (positional.is_empty(), named.is_empty()) {
            (_, true) => Ok(authored::ConstructorArguments::Positional(positional)),
            (true, false) => Ok(authored::ConstructorArguments::Named(named)),
            (false, false) => {
                Err(self.here("constructor arguments must be either all positional or all named"))
            }
        }
    }
}

/// An argument with its label, if it has one.
type Argument = (Option<String>, authored::Expr);

const MISPLACED_LABEL: &str = "named arguments are only valid for named constructor payloads";

fn obvious_expr_type(expression: &authored::Expr) -> Option<authored::Type> {
    match expression {
        authored::Expr::Unit => Some(authored::Type::Name("Unit".into())),
        authored::Expr::Str(_) => Some(authored::Type::Name("String".into())),
        authored::Expr::Int(_) => Some(authored::Type::Name("Int".into())),
        authored::Expr::Float(_) => Some(authored::Type::Name("Float".into())),
        authored::Expr::Bool(_) => Some(authored::Type::Name("Bool".into())),
        authored::Expr::Ascribe { target, .. } => Some(target.clone()),
        _ => None,
    }
}
