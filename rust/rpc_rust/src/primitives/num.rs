// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use super::{RpcPrimitive, RpcPrimitiveMessage};
use ciborium::value::Value;
use serde::Serialize;

pub type RpcInt = RpcPrimitiveMessage<i64>;
pub type RpcDouble = RpcPrimitiveMessage<f64>;
pub type RpcNum = RpcPrimitiveMessage<RpcNumber>;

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
