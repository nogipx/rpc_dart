// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Status,
    cbor::{self, Value},
};
use ciborium::value::Value as SerdeValue;
use serde::{Serialize, de::DeserializeOwned};

/// A typed request or response codec. Use the default Serde CBOR mapping or supply
/// the same binary representation as the corresponding Dart RpcBinaryCodec.
pub struct RpcCodec<T> {
    pub encode: fn(&T) -> Result<Vec<u8>, Status>,
    pub decode: fn(&[u8]) -> Result<T, Status>,
}
impl<T> Copy for RpcCodec<T> {}
impl<T> Clone for RpcCodec<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> RpcCodec<T> {
    pub(crate) fn decode_limited(&self, bytes: &[u8], limit: usize) -> Result<T, Status> {
        cbor::with_limit(limit, || (self.decode)(bytes))
    }

    pub const fn new(
        encode: fn(&T) -> Result<Vec<u8>, Status>,
        decode: fn(&[u8]) -> Result<T, Status>,
    ) -> Self {
        Self { encode, decode }
    }
}
impl<T: Serialize + DeserializeOwned> RpcCodec<T> {
    pub const fn cbor() -> Self {
        Self::new(encode, decode)
    }
}
fn encode<T: Serialize>(v: &T) -> Result<Vec<u8>, Status> {
    let value = SerdeValue::serialized(v).map_err(|e| Status::new(3, e.to_string()))?;
    let Value::Map(map) = from_serde(value)? else {
        return Err(Status::new(3, "An RPC document must be a map"));
    };
    cbor::encode(&map)
}
fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Status> {
    to_serde(Value::Map(cbor::decode(bytes)?))
        .deserialized()
        .map_err(|e| Status::new(3, e.to_string()))
}
fn from_serde(value: SerdeValue) -> Result<Value, Status> {
    Ok(match value {
        SerdeValue::Integer(i) => Value::Int(
            i.try_into()
                .map_err(|_| Status::new(3, "Integer outside the Dart range"))?,
        ),
        SerdeValue::Float(f) => Value::Float(f),
        SerdeValue::Text(s) => Value::Text(s),
        SerdeValue::Bytes(b) => Value::Bytes(b),
        SerdeValue::Bool(b) => Value::Bool(b),
        SerdeValue::Null => Value::Null,
        SerdeValue::Array(a) => {
            Value::Array(a.into_iter().map(from_serde).collect::<Result<_, _>>()?)
        }
        SerdeValue::Map(m) => Value::Map(
            m.into_iter()
                .map(|(k, v)| {
                    let SerdeValue::Text(k) = k else {
                        return Err(Status::new(3, "Expected a string map key"));
                    };
                    Ok((k, from_serde(v)?))
                })
                .collect::<Result<_, _>>()?,
        ),
        _ => return Err(Status::new(3, "Unsupported RPC document value")),
    })
}
fn to_serde(value: Value) -> SerdeValue {
    match value {
        Value::Int(i) => SerdeValue::Integer(i.into()),
        Value::Float(f) => SerdeValue::Float(f),
        Value::Text(s) => SerdeValue::Text(s),
        Value::Bytes(b) => SerdeValue::Bytes(b),
        Value::Bool(b) => SerdeValue::Bool(b),
        Value::Null => SerdeValue::Null,
        Value::Array(a) => SerdeValue::Array(a.into_iter().map(to_serde).collect()),
        Value::Map(m) => SerdeValue::Map(
            m.into_iter()
                .map(|(k, v)| (SerdeValue::Text(k), to_serde(v)))
                .collect(),
        ),
    }
}
