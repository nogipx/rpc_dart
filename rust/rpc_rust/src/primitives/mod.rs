// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Wire-compatible primitive and list messages used by Dart contracts.

mod list;
mod num;

pub use list::RpcList;
pub use num::{RpcDouble, RpcInt, RpcNum, RpcNumber};

use crate::RpcCodec;
use ciborium::value::Value;
use serde::{Deserialize, Deserializer, Serialize, de::Error};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RpcPrimitiveMessage<T> {
    #[serde(rename = "v")]
    pub value: T,
}
impl<T> RpcPrimitiveMessage<T> {
    pub fn new(value: T) -> Self {
        Self { value }
    }
}
impl<T> From<T> for RpcPrimitiveMessage<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}
pub type RpcBool = RpcPrimitiveMessage<bool>;
pub type RpcString = RpcPrimitiveMessage<String>;

pub type RpcNull = RpcPrimitiveMessage<()>;

pub trait RpcPrimitive: Sized {
    fn from_field(v: Value) -> Option<Self>;
}
impl RpcPrimitive for () {
    fn from_field(_: Value) -> Option<Self> {
        Some(())
    }
}
impl RpcPrimitive for bool {
    fn from_field(v: Value) -> Option<Self> {
        match v {
            Value::Null => Some(false),
            Value::Bool(b) => Some(b),
            Value::Integer(i) => Some(i128::from(i) != 0),
            Value::Float(f) => Some(f != 0.),
            Value::Text(s) => match s.trim().to_ascii_lowercase().as_str() {
                "1" | "true" => Some(true),
                "0" | "false" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }
}
impl RpcPrimitive for String {
    fn from_field(v: Value) -> Option<Self> {
        match v {
            Value::Null => Some(String::new()),
            Value::Text(s) => Some(s),
            _ => None,
        }
    }
}

impl<'de, T: RpcPrimitive> Deserialize<'de> for RpcPrimitiveMessage<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Field {
            v: Option<Value>,
        }
        let value = Field::deserialize(d)?.v.unwrap_or(Value::Null);
        T::from_field(value)
            .map(Self::new)
            .ok_or_else(|| D::Error::custom("Invalid RPC primitive"))
    }
}
impl<T: RpcPrimitive + Serialize> RpcPrimitiveMessage<T> {
    pub const CODEC: RpcCodec<Self> = RpcCodec::cbor();
}
