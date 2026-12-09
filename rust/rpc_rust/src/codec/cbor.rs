// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! The string-keyed CBOR dialect used by Dart's RpcCodec and generated contracts.
use crate::Status;
use std::collections::BTreeMap;
use std::mem::DropGuard;

pub type Document = BTreeMap<String, Value>;
const MAX_INTEGER: u64 = (1 << 53) - 1;
const MAX_DEPTH: usize = 256;
/// Values supported by RpcCborCodec. Bytes and arrays have separate wire types.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    Map(Document),
}

/// Encode a document with UTF-8 lexical key order and 64-bit floats as on the Dart VM.
pub fn encode(doc: &Document) -> Result<Vec<u8>, Status> {
    let mut out = Vec::new();
    put_map(&mut out, doc, 0)?;
    Ok(out)
}
/// Encode any supported CBOR value, including a scalar or an array at the root.
pub fn encode_value(value: &Value) -> Result<Vec<u8>, Status> {
    let mut bytes = Vec::new();
    put(&mut bytes, value, 0)?;
    Ok(bytes)
}
fn head(out: &mut Vec<u8>, kind: u8, n: u64) {
    let base = kind << 5;
    match n {
        0..=23 => out.push(base | n as u8),
        24..=255 => out.extend([base | 24, n as u8]),
        256..=65535 => {
            out.push(base | 25);
            out.extend((n as u16).to_be_bytes());
        }
        65536..=0xffff_ffff => {
            out.push(base | 26);
            out.extend((n as u32).to_be_bytes());
        }
        _ => {
            out.push(base | 27);
            out.extend(n.to_be_bytes());
        }
    }
}
fn string(out: &mut Vec<u8>, kind: u8, s: &[u8]) {
    head(out, kind, s.len() as u64);
    out.extend(s);
}
fn put_map(out: &mut Vec<u8>, map: &Document, depth: usize) -> Result<(), Status> {
    head(out, 5, map.len() as u64);
    for (key, value) in map {
        string(out, 3, key.as_bytes());
        put(out, value, depth + 1)?;
    }
    Ok(())
}
fn put(out: &mut Vec<u8>, v: &Value, depth: usize) -> Result<(), Status> {
    if depth > MAX_DEPTH + 1 {
        return Err(Status::limit("CBOR nesting limit exceeded"));
    }
    match v {
        Value::Null => out.push(0xf6),
        Value::Bool(v) => out.push(if *v { 0xf5 } else { 0xf4 }),
        Value::Int(v) => {
            let n = if *v < 0 { !*v as u64 } else { *v as u64 };
            if n > MAX_INTEGER {
                return Err(Status::new(
                    3,
                    "CBOR integer outside the Dart portable range",
                ));
            }
            head(out, u8::from(*v < 0), n);
        }
        Value::Float(v) => {
            out.push(0xfb);
            out.extend(v.to_be_bytes());
        }
        Value::Bytes(b) => string(out, 2, b),
        Value::Text(s) => string(out, 3, s.as_bytes()),
        Value::Map(map) => put_map(out, map, depth)?,
        Value::Array(values) => {
            head(out, 4, values.len() as u64);
            for v in values {
                put(out, v, depth + 1)?;
            }
        }
    }
    Ok(())
}

/// Decode exactly one map with the same default item budget as Dart.
pub fn decode(bytes: &[u8]) -> Result<Document, Status> {
    decode_with_limit(bytes, ITEM_LIMIT.get())
}
pub const DEFAULT_MAX_ITEMS: usize = 1024 * 1024;
thread_local! { static ITEM_LIMIT: std::cell::Cell<usize> = const {std::cell::Cell::new(DEFAULT_MAX_ITEMS)}; }
pub(crate) fn with_limit<R>(limit: usize, f: impl FnOnce() -> R) -> R {
    let _reset = DropGuard::new(ITEM_LIMIT.replace(limit), |previous| {
        ITEM_LIMIT.set(previous)
    });
    f()
}
/// Decode using a caller-supplied maximum count of containers, keys, and values.
pub fn decode_with_limit(bytes: &[u8], items: usize) -> Result<Document, Status> {
    if bytes.first().map(|b| b >> 5) != Some(5) {
        return Err(invalid());
    }
    let Value::Map(doc) = decode_value(bytes, Some(items))? else {
        return Err(invalid());
    };
    Ok(doc)
}
pub fn decode_value(bytes: &[u8], max_items: Option<usize>) -> Result<Value, Status> {
    let mut r = Reader {
        bytes,
        items: max_items.unwrap_or_else(|| ITEM_LIMIT.get()),
    };
    let value = r.value(0)?;
    if !r.bytes.is_empty() {
        return Err(invalid());
    }
    Ok(value)
}
fn invalid() -> Status {
    Status::new(3, "Invalid CBOR document")
}
struct Reader<'a> {
    bytes: &'a [u8],
    items: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Status> {
        let (part, rest) = self.bytes.split_at_checked(n).ok_or_else(invalid)?;
        self.bytes = rest;
        Ok(part)
    }
    fn byte(&mut self) -> Result<u8, Status> {
        Ok(self.take(1)?[0])
    }
    fn argument(&mut self, info: u8) -> Result<u64, Status> {
        Ok(match info {
            0..=23 => info as u64,
            24 => self.byte()? as u64,
            25 => u16::from_be_bytes(self.take(2)?.try_into().unwrap()) as u64,
            26 => u32::from_be_bytes(self.take(4)?.try_into().unwrap()) as u64,
            27 => u64::from_be_bytes(self.take(8)?.try_into().unwrap()),
            _ => return Err(invalid()),
        })
    }
    fn count(&mut self, info: u8) -> Result<Option<u64>, Status> {
        if info == 31 {
            Ok(None)
        } else {
            Ok(Some(self.argument(info)?))
        }
    }
    fn more(&mut self, left: &mut Option<u64>) -> Result<bool, Status> {
        match left {
            Some(0) => Ok(false),
            Some(n) => {
                *n -= 1;
                Ok(true)
            }
            None => match self.bytes.first() {
                Some(0xff) => {
                    self.byte()?;
                    Ok(false)
                }
                Some(_) => Ok(true),
                None => Err(invalid()),
            },
        }
    }
    fn charge(&mut self) -> Result<(), Status> {
        self.items = self
            .items
            .checked_sub(1)
            .ok_or_else(|| Status::limit("CBOR item budget exceeded"))?;
        Ok(())
    }
    fn string(&mut self, kind: u8, info: u8) -> Result<Vec<u8>, Status> {
        let mut out = Vec::new();
        let mut chunk = |this: &mut Self, info| -> Result<(), Status> {
            let n = usize::try_from(this.argument(info)?).map_err(|_| invalid())?;
            let mut part = this.take(n)?;
            if kind == 3 {
                std::str::from_utf8(part).map_err(|_| invalid())?;
                part = part.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(part);
            }
            out.extend_from_slice(part);
            Ok(())
        };
        if info != 31 {
            chunk(self, info)?;
        } else {
            while self.more(&mut None)? {
                let b = self.byte()?;
                if b >> 5 != kind || b & 31 == 31 {
                    return Err(invalid());
                }
                chunk(self, b & 31)?;
            }
        }
        Ok(out)
    }
    fn value(&mut self, depth: usize) -> Result<Value, Status> {
        self.charge()?;
        let b = self.byte()?;
        let kind = b >> 5;
        let info = b & 31;
        if matches!(kind, 4..=6) && depth > MAX_DEPTH {
            return Err(Status::limit("CBOR nesting limit exceeded"));
        }
        Ok(match kind {
            0 | 1 => {
                let n = self.argument(info)?;
                if n > MAX_INTEGER {
                    return Err(invalid());
                }
                Value::Int(if kind == 0 { n as i64 } else { !(n as i64) })
            }
            2 => Value::Bytes(self.string(2, info)?),
            3 => Value::Text(String::from_utf8(self.string(3, info)?).map_err(|_| invalid())?),
            4 => {
                let mut n = self.count(info)?;
                let mut values = Vec::new();
                while self.more(&mut n)? {
                    values.push(self.value(depth + 1)?);
                }
                Value::Array(values)
            }
            5 => {
                let mut n = self.count(info)?;
                let mut map = Document::new();
                while self.more(&mut n)? {
                    self.charge()?;
                    let b = self.byte()?;
                    if b >> 5 != 3 {
                        return Err(invalid());
                    }
                    let k = String::from_utf8(self.string(3, b & 31)?).map_err(|_| invalid())?;
                    map.insert(k, self.value(depth + 1)?);
                }
                Value::Map(map)
            }
            6 => {
                if self.argument(info)? > MAX_INTEGER {
                    return Err(invalid());
                }
                self.value(depth + 1)?
            }
            7 => match info {
                20 => Value::Bool(false),
                21 => Value::Bool(true),
                22 | 23 => Value::Null,
                25 => {
                    let bits = self.argument(info)? as u16;
                    let exponent = (bits >> 10) & 31;
                    let fraction = (bits & 1023) as f64;
                    let v = match exponent {
                        0 => fraction * 2f64.powi(-24),
                        31 if fraction == 0.0 => f64::INFINITY,
                        31 => f64::NAN,
                        _ => (1.0 + fraction / 1024.0) * 2f64.powi(i32::from(exponent) - 15),
                    };
                    Value::Float(if bits >> 15 == 0 { v } else { -v })
                }
                26 => Value::Float(f32::from_bits(self.argument(info)? as u32) as f64),
                27 => Value::Float(f64::from_bits(self.argument(info)?)),
                _ => return Err(invalid()),
            },
            _ => unreachable!(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{decode, with_limit};

    #[test]
    fn nested_decode_restores_the_item_limit_after_return_and_unwind() {
        let empty_map = [0xa0];
        with_limit(0, || {
            assert!(with_limit(1, || decode(&empty_map)).is_ok());
            assert_eq!(decode(&empty_map).unwrap_err().code, 8);

            let result = std::panic::catch_unwind(|| with_limit(1, || panic!("decoder panicked")));
            assert!(result.is_err());
            assert_eq!(decode(&empty_map).unwrap_err().code, 8);
        });
        assert!(decode(&empty_map).is_ok());
    }
}
