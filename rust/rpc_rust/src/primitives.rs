// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Wire-compatible primitive and list messages used by Dart contracts.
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
pub type RpcInt = RpcPrimitiveMessage<i64>;
pub type RpcDouble = RpcPrimitiveMessage<f64>;
pub type RpcNum = RpcPrimitiveMessage<RpcNumber>;
pub type RpcNull = RpcPrimitiveMessage<()>;
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum RpcNumber {
    Int(i64),
    Double(f64),
}
impl Default for RpcNumber {
    fn default() -> Self {
        Self::Int(0)
    }
}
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
impl RpcPrimitive for RpcNumber {
    fn from_field(v: Value) -> Option<Self> {
        match v {
            Value::Null => Some(Self::Int(0)),
            Value::Integer(i) => i.try_into().ok().map(Self::Int),
            Value::Float(f) => Some(Self::Double(f)),
            Value::Text(s) => {
                let s = s.trim();
                s.parse::<i64>()
                    .ok()
                    .or_else(|| {
                        s.strip_prefix("0x")
                            .and_then(|hex| i64::from_str_radix(hex, 16).ok())
                    })
                    .map(Self::Int)
                    .or_else(|| s.parse().ok().map(Self::Double))
            }
            _ => None,
        }
    }
}
impl RpcPrimitive for i64 {
    fn from_field(v: Value) -> Option<Self> {
        match RpcNumber::from_field(v)? {
            RpcNumber::Int(i) => Some(i),
            RpcNumber::Double(f) if f.is_finite() && f.fract() == 0. => Some(f as i64),
            _ => None,
        }
    }
}
impl RpcPrimitive for f64 {
    fn from_field(v: Value) -> Option<Self> {
        match v {
            Value::Text(s) => s.trim().parse().ok(),
            v => Some(match RpcNumber::from_field(v)? {
                RpcNumber::Int(i) => i as f64,
                RpcNumber::Double(f) => f,
            }),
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
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RpcList<T> {
    pub items: Vec<T>,
}
impl<'de, T: Deserialize<'de>> Deserialize<'de> for RpcList<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct List<T> {
            items: Option<Vec<T>>,
        }
        Ok(Self {
            items: List::deserialize(d)?.items.unwrap_or_default(),
        })
    }
}
impl<T> std::ops::Deref for RpcList<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Vec<T> {
        &self.items
    }
}
impl<T> std::ops::DerefMut for RpcList<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.items
    }
}
impl<T> From<Vec<T>> for RpcList<T> {
    fn from(items: Vec<T>) -> Self {
        Self { items }
    }
}
