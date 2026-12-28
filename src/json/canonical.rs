//! The text that `canonical` gives: that of `value_to_json`, with the keys of every
//! object sorted. It is written at once, without the JSON value in between, because
//! programs compare and look up types by it and the text of a type is long.

use super::{canonicalize_json, value_to_json};
use crate::checked::Value;
use crate::env::Env;
use crate::error::MagError;
use crate::types::{ConcreteNamedBody, ConcreteType, MagType};
use serde::Serialize;

pub(crate) fn canonical_text(env: &Env, value: &Value) -> Result<String, MagError> {
    let mut text = Text::default();
    text.value(env, value)?;
    Ok(String::from_utf8(text.0).unwrap_or_else(|_| unreachable!("JSON is UTF-8")))
}

#[derive(Default)]
struct Text(Vec<u8>);

impl Text {
    fn raw(&mut self, json: &str) {
        self.0.extend_from_slice(json.as_bytes());
    }

    fn json(&mut self, value: &(impl Serialize + ?Sized)) {
        serde_json::to_writer(&mut self.0, value)
            .unwrap_or_else(|_| unreachable!("JSON value serialization is infallible"));
    }

    fn comma(&mut self, index: usize) {
        if index > 0 {
            self.raw(",");
        }
    }

    fn value(&mut self, env: &Env, value: &Value) -> Result<(), MagError> {
        match value {
            Value::Str(value) => self.json(&**value),
            Value::TypeTag(ty) | Value::TypeDescriptor(ty) => self.ty(ty),
            Value::List(items) | Value::Product(items) => {
                self.raw("[");
                for (index, item) in items.iter().enumerate() {
                    self.comma(index);
                    self.value(env, item)?;
                }
                self.raw("]");
            }
            Value::Fields(fields, _) => {
                self.raw("{");
                for (index, (name, value)) in fields.iter().enumerate() {
                    self.comma(index);
                    self.json(name);
                    self.raw(":");
                    self.value(env, value)?;
                }
                self.raw("}");
            }
            Value::Adt {
                constructor,
                payload,
                ..
            } => {
                self.raw(r#"{"constructor":"#);
                self.json(&constructor.name);
                self.raw(r#","value":"#);
                self.value(env, payload)?;
                self.raw("}");
            }
            // How a map is written depends on its type.
            Value::Typed(value, ty) if !matches!(**ty, MagType::Map(_, _)) => {
                self.value(env, value)?;
            }
            other => self.json(&canonicalize_json(value_to_json(env, other)?)),
        }
        Ok(())
    }

    fn ty(&mut self, ty: &ConcreteType) {
        match ty {
            ConcreteType::JsonValue => self.primitive("JsonValue"),
            ConcreteType::Unit => self.primitive("Unit"),
            ConcreteType::Bool => self.primitive("Bool"),
            ConcreteType::Int => self.primitive("Int"),
            ConcreteType::Float => self.primitive("Float"),
            ConcreteType::String => self.primitive("String"),
            ConcreteType::Named {
                name,
                arguments,
                body,
            } => {
                self.raw(r#"{"arguments":"#);
                self.types(arguments);
                self.raw(r#","body":"#);
                match body {
                    ConcreteNamedBody::Alias { ty } => self.ty(ty),
                    ConcreteNamedBody::Fields { fields } => {
                        self.raw(r#"{"fields":"#);
                        self.members(fields, "type");
                        self.raw(r#","kind":"record"}"#);
                    }
                }
                self.raw(r#","kind":"named","name":"#);
                self.json(name);
                self.raw("}");
            }
            ConcreteType::Adt {
                name,
                arguments,
                constructors,
            } => {
                self.raw(r#"{"arguments":"#);
                self.types(arguments);
                self.raw(r#","constructors":"#);
                let members = constructors.iter();
                self.members(
                    members.map(|member| (&member.name, &member.payload)),
                    "payload",
                );
                self.raw(r#","kind":"adt","name":"#);
                self.json(name);
                self.raw("}");
            }
            ConcreteType::List { item } => {
                self.raw(r#"{"item":"#);
                self.ty(item);
                self.raw(r#","kind":"list"}"#);
            }
            ConcreteType::Set { item } => {
                self.raw(r#"{"item":"#);
                self.ty(item);
                self.raw(r#","kind":"set"}"#);
            }
            ConcreteType::Map { key, value } => {
                self.raw(r#"{"key":"#);
                self.ty(key);
                self.raw(r#","kind":"map","value":"#);
                self.ty(value);
                self.raw("}");
            }
            ConcreteType::Product { items } => {
                self.raw(r#"{"items":"#);
                self.types(items);
                self.raw(r#","kind":"product"}"#);
            }
        }
    }

    fn primitive(&mut self, name: &str) {
        self.raw(r#"{"kind":"primitive","name":""#);
        self.raw(name);
        self.raw(r#""}"#);
    }

    fn types(&mut self, types: &[ConcreteType]) {
        self.raw("[");
        for (index, ty) in types.iter().enumerate() {
            self.comma(index);
            self.ty(ty);
        }
        self.raw("]");
    }

    /// The fields or the constructors of a type, each with its type under `key`.
    fn members<'a>(
        &mut self,
        members: impl IntoIterator<Item = (&'a String, &'a ConcreteType)>,
        key: &str,
    ) {
        self.raw("[");
        for (index, (name, ty)) in members.into_iter().enumerate() {
            self.comma(index);
            self.raw(r#"{"name":"#);
            self.json(name);
            self.raw(r#",""#);
            self.raw(key);
            self.raw(r#"":"#);
            self.ty(ty);
            self.raw("}");
        }
        self.raw("]");
    }
}
