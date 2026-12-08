// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use std::{fmt, io};

/// gRPC status sent in the final metadata of a call. A successful response has code 0.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Status {
    pub code: u8,
    pub message: String,
}

impl Status {
    pub fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code: if code <= 16 { code } else { 2 },
            message: message.into(),
        }
    }

    pub fn ok() -> Self {
        Self::new(0, "")
    }
    pub(crate) fn invalid(message: &str) -> Self {
        Self::new(13, message)
    }
    pub(crate) fn limit(message: &str) -> Self {
        Self::new(8, message)
    }
    pub(crate) fn closed() -> Self {
        Self::new(14, "RPC connection closed")
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RPC status {}: {}", self.code, self.message)
    }
}
impl std::error::Error for Status {}
impl From<io::Error> for Status {
    fn from(error: io::Error) -> Self {
        Self::new(14, error.to_string())
    }
}

pub(crate) fn encode_message(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for ch in text.chars() {
        let start = out.len();
        for b in ch.encode_utf8(&mut [0; 4]).bytes() {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                out.push(char::from(b));
            } else {
                write!(out, "%{b:02X}").unwrap();
            }
        }
        if out.len() > 1024 {
            out.truncate(start);
            break;
        }
    }
    out
}

pub(crate) fn decode_message(text: &str) -> String {
    let mut input = text.as_bytes();
    let mut out = Vec::new();
    while let Some((&first, rest)) = input.split_first() {
        if first == b'%'
            && let Some(hex) = rest.get(..2)
            && hex.iter().all(u8::is_ascii_hexdigit)
        {
            out.push(u8::from_str_radix(std::str::from_utf8(hex).unwrap(), 16).unwrap());
            input = &rest[2..];
        } else {
            out.push(first);
            input = rest;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
