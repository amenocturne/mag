//! Imports, type declarations and `let`.

use super::cursor::Closer;
use super::lexer::{Token, TokenKind};
use super::{Parser, TypeParameter, ANYTHING_ELSE};
use crate::authored::{self, BindingPattern};
use crate::diagnostic::ByteSpan;
use crate::error::MagError;
use std::collections::HashSet;

impl<'a> Parser<'a> {
    pub(super) fn parse_import(&mut self) -> Result<(), MagError> {
        self.expect_word("import")?;
        let mut path_segments = vec![self.expect_name()?];
        while self.at_punct('.') && !matches!(self.peek_n(1).kind, TokenKind::Punct('{')) {
            self.bump();
            if self.at_operator("*") {
                return Err(self.here("wildcard imports are unsupported"));
            }
            path_segments.push(self.expect_name()?);
        }
        let path = authored::NamePath::from_segments(path_segments);

        let exposure = if self.eat_word("as") {
            let alias = self.expect_binding_name()?;
            if alias == "_" {
                return Err(self.here("'_' is only valid after 'as' in an import selector"));
            }
            authored::ImportExposure::NamespaceAlias(alias)
        } else if self.eat_punct('.') {
            self.expect_punct('{')?;
            let selectors =
                self.comma_separated(Closer::Punct('}'), "import selector", |parser| {
                    let export = parser.expect_name()?;
                    let local = if parser.eat_word("as") {
                        let name = parser.expect_binding_name()?;
                        (name != "_").then_some(name)
                    } else {
                        Some(export.clone())
                    };
                    Ok(authored::ImportSelector { export, local })
                })?;
            if selectors.is_empty() {
                authored::ImportExposure::Qualified
            } else {
                authored::ImportExposure::Selective(selectors)
            }
        } else {
            authored::ImportExposure::Open
        };
        self.imports.push(authored::Import {
            module: path.to_string(),
            exposure,
        });
        Ok(())
    }

    // An expression can still start with an ordinary binding called alias.
    pub(super) fn at_alias_declaration(&self) -> bool {
        self.at_word("alias")
            && matches!(self.peek_n(1).kind, TokenKind::Ident(_))
            && matches!(&self.peek_n(2).kind, TokenKind::Operator(op) if op == "=" || op == "<")
    }

    pub(super) fn parse_type_declaration(
        &mut self,
    ) -> Result<(Vec<authored::Form>, usize), MagError> {
        let keyword = self.expect_name()?;
        let name = self.expect_name()?;
        let params = self
            .parse_generic_names()?
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        let mut header_end = self.tokens[self.cursor - 1].span.end;
        let body = if keyword == "type" {
            if !self.at_punct('{') {
                self.expect_operator("=")?;
                self.newlines();
            }
            if !self.at_punct('{') {
                return Ok((self.parse_adt_declaration(name, params)?, header_end));
            }
            self.parse_record_type()?
        } else {
            self.expect_operator("=")?;
            self.newlines();
            if self.at_punct('{') || self.at_operator("|") {
                return Err(self.here(format!(
                    "{keyword} requires '= TypeExpr' and declares no constructors"
                )));
            }
            let target = self.parse_type()?;
            header_end = self.tokens[self.cursor - 1].span.end;
            if self.at_punct('(') || self.at_punct('{') {
                return Err(self.here(format!("{keyword} declares no constructors")));
            }
            if keyword == "alias" {
                authored::TypeDeclarationBody::TransparentAlias(target)
            } else {
                authored::TypeDeclarationBody::Newtype(target)
            }
        };
        Ok((
            vec![authored::Form::Type(authored::TypeDeclaration {
                name,
                params,
                body,
            })],
            header_end,
        ))
    }

    fn parse_record_type(&mut self) -> Result<authored::TypeDeclarationBody, MagError> {
        self.expect_punct('{')?;
        Ok(authored::TypeDeclarationBody::Fields(
            self.parse_fields(Self::parse_type)?,
        ))
    }

    /// Parses the alternatives of a type. An inline record payload becomes a
    /// record type of its own, `Type.Constructor`.
    fn parse_adt_declaration(
        &mut self,
        name: String,
        params: Vec<String>,
    ) -> Result<Vec<authored::Form>, MagError> {
        let mut variants = Vec::new();
        let mut helper_forms = Vec::new();
        loop {
            self.eat_operator("|");
            self.newlines();
            let start = self.peek().span;
            let constructor = self.expect_name()?;
            if constructor == ANYTHING_ELSE {
                return Err(self.parse_error(
                    "a constructor cannot be called _; in a match, case _ is for all constructors without a case of their own",
                    start,
                ));
            }
            let mut payloadless = false;
            let payload = if self.eat_punct('(') {
                let items = self.parse_type_list()?;
                match items.as_slice() {
                    [] => {
                        return Err(self.here(format!(
                            "constructor {constructor}() declares no payload; write it as the bare name {constructor}"
                        )))
                    }
                    [item] => item.clone(),
                    _ => authored::Type::Product(items),
                }
            } else if self.eat_punct('{') {
                let fields = self.parse_fields(Self::parse_type)?;
                let helper = format!("{name}.{constructor}");
                helper_forms.push(authored::Form::Type(authored::TypeDeclaration {
                    name: helper.clone(),
                    params: params.clone(),
                    body: authored::TypeDeclarationBody::Fields(fields),
                }));
                let arguments = params
                    .iter()
                    .cloned()
                    .map(|name| authored::Type::Name(name.into()))
                    .collect::<Vec<_>>();
                if arguments.is_empty() {
                    authored::Type::Name(helper.into())
                } else {
                    authored::Type::Apply {
                        constructor: helper.into(),
                        arguments,
                    }
                }
            } else {
                payloadless = true;
                authored::Type::Name("Unit".into())
            };
            variants.push(authored::ConstructorDeclaration {
                name: constructor,
                payload,
                payloadless,
            });
            let separator = self.cursor;
            self.newlines();
            if !self.at_operator("|") {
                self.cursor = separator;
                break;
            }
        }
        helper_forms.push(authored::Form::Type(authored::TypeDeclaration {
            name,
            params,
            body: authored::TypeDeclarationBody::Adt(variants),
        }));
        Ok(helper_forms)
    }

    /// Parses `name: value` pairs through the closing brace; a comma or a line
    /// break ends each. The value of a field is a type in a declaration and an
    /// expression in a construction.
    pub(super) fn parse_fields<T>(
        &mut self,
        mut parse_value: impl FnMut(&mut Self) -> Result<T, MagError>,
    ) -> Result<Vec<(String, T)>, MagError> {
        let mut fields = Vec::new();
        self.newlines();
        while !self.eat_punct('}') {
            let name = self.expect_name()?;
            self.expect_punct(':')?;
            fields.push((name, parse_value(self)?));
            if self.eat_punct('}') {
                break;
            }
            if !self.eat_punct(',') && !self.at_newline() {
                return Err(self.here("expected ',' or newline between fields"));
            }
            self.newlines();
        }
        Ok(fields)
    }

    pub(super) fn parse_binding_pattern(&mut self) -> Result<BindingPattern, MagError> {
        self.pattern_item(&mut HashSet::new())
    }

    fn pattern_item(&mut self, seen: &mut HashSet<String>) -> Result<BindingPattern, MagError> {
        if !self.eat_punct('(') {
            let span = self.peek().span;
            let name = self.expect_name()?;
            if !seen.insert(name.clone()) {
                return Err(
                    self.parse_error(format!("duplicate binding '{name}' in tuple pattern"), span)
                );
            }
            return Ok(BindingPattern::Name(name));
        }
        self.newlines();
        let first = self.pattern_item(seen)?;
        self.newlines();
        self.expect_punct(',')?;
        let mut items = vec![first];
        items.extend(self.comma_separated(
            Closer::Punct(')'),
            "tuple pattern element",
            |parser| parser.pattern_item(seen),
        )?);
        Ok(BindingPattern::Tuple(items))
    }

    pub(super) fn parse_let(&mut self) -> Result<authored::BlockItem, MagError> {
        Ok(self.parse_let_declaration()?.0)
    }

    pub(super) fn parse_let_declaration(
        &mut self,
    ) -> Result<(authored::BlockItem, usize), MagError> {
        self.expect_word("let")?;
        // A parenthesized operator (or identifier) remains a single let name.
        let pattern = if self.at_punct('(')
            && matches!(
                self.tokens.get(self.cursor + 2).map(|t| &t.kind),
                Some(TokenKind::Punct(')'))
            ) {
            BindingPattern::Name(self.expect_binding_name()?)
        } else {
            self.parse_binding_pattern()?
        };
        if let Some(scope) = self.bound_names.last_mut() {
            scope.extend(pattern.names().into_iter().cloned());
        }
        let outer_type_params = self.outer_type_params.len();
        let type_params = match &pattern {
            BindingPattern::Name(name) => self.parse_binding_type_params(name)?,
            BindingPattern::Tuple(_) => Vec::new(),
        };
        let expected = if self.eat_punct(':') {
            Some(self.parse_type()?)
        } else {
            None
        };
        let header_end = self.peek().span.start;
        self.expect_operator("=")?;
        let mut value = self.parse_expr(expected.as_ref())?;
        self.outer_type_params.truncate(outer_type_params);
        let declares_generics = !type_params.is_empty();
        if let Some(target) = expected {
            let generic_function = if let authored::Expr::Function(function) = &mut value {
                function.type_params = type_params;
                !function.type_params.is_empty()
            } else {
                false
            };
            if declares_generics && matches!(value, authored::Expr::Lambda(_)) {
                return Err(self.here(
                    "generic let parameters require a type written as fn(...) -> ..., not the name of a function type",
                ));
            }
            if !generic_function && declares_generics {
                return Err(self.here(
                    "generic let parameters require a function literal as the value; wrap the value in a lambda",
                ));
            }
            if !generic_function {
                value = authored::Expr::Annotate {
                    target,
                    value: Box::new(value),
                };
            }
        } else if !type_params.is_empty() {
            return Err(self.here("generic let parameters require a complete type annotation"));
        }
        Ok((authored::BlockItem::Let { pattern, value }, header_end))
    }

    /// Parses the type parameters of `binding` and keeps them for the bindings
    /// inside its value. An inner parameter with the name of an outer one is
    /// rejected: types name their variables, so the two would be one type.
    fn parse_binding_type_params(&mut self, binding: &str) -> Result<Vec<String>, MagError> {
        let mut names = Vec::new();
        for (name, span) in self.parse_generic_names()? {
            if let Some(outer) = self
                .outer_type_params
                .iter()
                .find(|outer| outer.name == name)
            {
                return Err(self.error(
                    "MAG2013",
                    format!(
                        "type parameter {name} of {binding} reuses the name of a type parameter of {}; rename one of them",
                        outer.binding
                    ),
                    span,
                    Some((
                        format!("{name} of {} declared here", outer.binding),
                        outer.span,
                    )),
                ));
            }
            names.push(name.clone());
            self.outer_type_params.push(TypeParameter {
                name,
                binding: binding.to_owned(),
                span,
            });
        }
        Ok(names)
    }

    fn parse_generic_names(&mut self) -> Result<Vec<(String, ByteSpan)>, MagError> {
        if !self.eat_operator("<") {
            return Ok(vec![]);
        }
        let names = self.comma_separated(Closer::Operator(">"), "generic parameter", |parser| {
            let span = parser.peek().span;
            Ok((parser.expect_name()?, span))
        })?;
        let mut seen = HashSet::new();
        if let Some((duplicate, _)) = names.iter().find(|(name, _)| !seen.insert(name.clone())) {
            return Err(self.here(format!("duplicate generic parameter {duplicate}")));
        }
        Ok(names)
    }
}

/// The names that `let` binds directly in the block, or the program, that the
/// tokens from `cursor` on are in.
pub(super) fn scan_lets(tokens: &[Token], cursor: usize) -> HashSet<String> {
    let mut names = HashSet::new();
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(cursor) {
        match &token.kind {
            TokenKind::Punct('}') if depth == 0 => break,
            TokenKind::Punct('(' | '[' | '{') => depth += 1,
            TokenKind::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
            TokenKind::Ident(word) if word == "let" && depth == 0 => {
                // Scan only the pattern, stopping before any type parameters or annotation.
                let mut nesting = 0;
                for next in &tokens[index + 1..] {
                    match &next.kind {
                        TokenKind::Punct('(') => nesting += 1,
                        TokenKind::Punct(')') if nesting > 0 => nesting -= 1,
                        TokenKind::Newline | TokenKind::Punct(',') if nesting > 0 => (),
                        TokenKind::Ident(name) | TokenKind::Operator(name) => {
                            names.insert(name.clone());
                        }
                        TokenKind::Arrow => {
                            names.insert("->".into());
                        }
                        TokenKind::FatArrow => {
                            names.insert("=>".into());
                        }
                        _ => break,
                    }
                    if nesting == 0 {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    names
}
