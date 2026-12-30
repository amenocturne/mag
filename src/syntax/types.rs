//! Types as a program writes them.

use super::cursor::Closer;
use super::Parser;
use crate::authored;
use crate::error::MagError;

impl<'a> Parser<'a> {
    pub(super) fn parse_type(&mut self) -> Result<authored::Type, MagError> {
        let left = self.parse_type_atom()?;
        if self.at_operator("|") || self.at_operator("+") {
            return Err(
                self.here("infix sum and product types are unsupported; use an ADT or tuple type")
            );
        }
        if self.eat_arrow() {
            let result = self.parse_type()?;
            let params = if matches!(&left, authored::Type::Product(items) if items.is_empty()) {
                Vec::new()
            } else {
                vec![left]
            };
            Ok(authored::Type::Function {
                params,
                result: Box::new(result),
            })
        } else {
            Ok(left)
        }
    }

    fn parse_type_atom(&mut self) -> Result<authored::Type, MagError> {
        self.newlines();
        if self.eat_word("fn") {
            self.expect_punct('(')?;
            let params = self.parse_type_list()?;
            self.expect_arrow()?;
            return Ok(authored::Type::Function {
                params,
                result: Box::new(self.parse_type()?),
            });
        }
        if self.eat_punct('(') {
            self.newlines();
            if self.eat_punct(')') {
                return Ok(authored::Type::Product(Vec::new()));
            }
            let first = self.parse_type()?;
            let after_first = self.cursor;
            self.newlines();
            if self.eat_punct(')') {
                return Ok(first);
            }
            self.cursor = after_first;
            let mut params = vec![first];
            while self.sequence_continues(Closer::Punct(')'), "type")? {
                params.push(self.parse_type()?);
            }
            return Ok(authored::Type::Product(params));
        }
        let name = self.expect_name_path()?;
        if self.eat_operator("<") {
            let mut arguments = self.parse_type_arguments()?;
            if name.as_str() == "TypeTag" && arguments.len() == 1 {
                return Ok(authored::Type::Tag(Box::new(arguments.remove(0))));
            }
            Ok(authored::Type::Apply {
                constructor: name,
                arguments,
            })
        } else {
            Ok(authored::Type::Name(name))
        }
    }

    pub(super) fn parse_call_type_arguments(
        &mut self,
    ) -> Result<Vec<authored::TypeArgument>, MagError> {
        self.comma_separated(Closer::Operator(">"), "type argument", |parser| {
            if parser.at_word("_") {
                parser.bump();
                Ok(authored::TypeArgument::Infer)
            } else {
                Ok(authored::TypeArgument::Explicit(parser.parse_type()?))
            }
        })
    }

    fn parse_type_arguments(&mut self) -> Result<Vec<authored::Type>, MagError> {
        self.comma_separated(Closer::Operator(">"), "type argument", Self::parse_type)
    }

    pub(super) fn parse_type_list(&mut self) -> Result<Vec<authored::Type>, MagError> {
        self.comma_separated(Closer::Punct(')'), "type", Self::parse_type)
    }
}
