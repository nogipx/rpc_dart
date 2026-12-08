// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Metadata, RpcErrorDetail, RpcRetryInfo, RpcSecurityPolicy, decode_rpc_status, encode_rpc_status,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use std::{fmt, io};

#[derive(Clone, Copy, PartialEq, Eq, Debug, prost::Enumeration)]
#[repr(i32)]
pub enum RpcStatus {
    Ok = 0,
    Cancelled = 1,
    Unknown = 2,
    InvalidArgument = 3,
    DeadlineExceeded = 4,
    NotFound = 5,
    AlreadyExists = 6,
    PermissionDenied = 7,
    ResourceExhausted = 8,
    FailedPrecondition = 9,
    Aborted = 10,
    OutOfRange = 11,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    DataLoss = 15,
    Unauthenticated = 16,
}
impl RpcStatus {
    pub fn grpc_name(self) -> &'static str {
        [
            "OK",
            "CANCELLED",
            "UNKNOWN",
            "INVALID_ARGUMENT",
            "DEADLINE_EXCEEDED",
            "NOT_FOUND",
            "ALREADY_EXISTS",
            "PERMISSION_DENIED",
            "RESOURCE_EXHAUSTED",
            "FAILED_PRECONDITION",
            "ABORTED",
            "OUT_OF_RANGE",
            "UNIMPLEMENTED",
            "INTERNAL",
            "UNAVAILABLE",
            "DATA_LOSS",
            "UNAUTHENTICATED",
        ][self as usize]
    }
    pub fn from_code(code: i32) -> Self {
        Self::try_from(code).unwrap_or(Self::Unknown)
    }
    pub fn is_fault(self) -> bool {
        matches!(
            self,
            Self::Unknown | Self::Internal | Self::Unavailable | Self::DataLoss
        )
    }
    pub fn from_http_status(code: u16) -> Self {
        match code {
            400 => Self::Internal,
            401 => Self::Unauthenticated,
            403 => Self::PermissionDenied,
            404 => Self::Unimplemented,
            408 | 429 | 502 | 503 | 504 => Self::Unavailable,
            413 => Self::ResourceExhausted,
            499 => Self::Cancelled,
            _ => Self::Unknown,
        }
    }
}

/// gRPC status sent in the final metadata of a call. A successful response has code 0.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Status {
    pub code: u8,
    pub message: String,
    pub details: Vec<RpcErrorDetail>,
    peer_fault: bool,
}

impl Status {
    pub fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code: if code <= 16 { code } else { 2 },
            message: message.into(),
            details: Vec::new(),
            peer_fault: false,
        }
    }

    pub fn status_code(&self) -> RpcStatus {
        RpcStatus::from_code(self.code.into())
    }
    pub fn is_fault(&self) -> bool {
        !self.peer_fault && self.status_code().is_fault()
    }
    pub fn from_peer_input(mut self) -> Self {
        self.peer_fault = true;
        self
    }
    pub fn with_details(mut self, details: Vec<RpcErrorDetail>) -> Self {
        self.details = details;
        self
    }
    pub fn retry_info(&self) -> Option<&RpcRetryInfo> {
        self.details.iter().find_map(|d| {
            if let RpcErrorDetail::RetryInfo(info) = d {
                Some(info)
            } else {
                None
            }
        })
    }
    pub fn is_pushback(&self) -> bool {
        self.code == 8 && self.retry_info().is_some()
    }
    pub fn at_capacity(message: impl Into<String>) -> Self {
        Self::new(8, message).with_details(vec![RpcErrorDetail::RetryInfo(RpcRetryInfo {
            delay_micros: 0,
        })])
    }
    pub fn trailers(&self) -> Metadata {
        self.trailers_with_limit(1024)
    }
    pub fn trailers_with_limit(&self, message_limit: usize) -> Metadata {
        self.trailers_with_limits(
            message_limit,
            RpcSecurityPolicy::default().max_header_value_bytes,
        )
    }
    pub(crate) fn trailers_with_limits(
        &self,
        message_limit: usize,
        details_limit: usize,
    ) -> Metadata {
        let mut m = Metadata::default();
        m.push("grpc-status", self.code.to_string());
        if !self.message.is_empty() {
            m.push(
                "grpc-message",
                encode_message_with_limit(&self.message, message_limit),
            );
        }
        if !self.details.is_empty() {
            let value = STANDARD.encode(encode_rpc_status(self));
            if value.len() <= details_limit {
                m.push("grpc-status-details-bin", value);
            }
        }
        m
    }
    pub fn from_trailers(meta: &Metadata) -> Option<Self> {
        let code = meta.get("grpc-status")?.parse().unwrap_or(2);
        let message = decode_message(meta.get("grpc-message").unwrap_or(""));
        let mut status = Self::new(code, message);
        if let Some(bytes) = meta.status_details_bin()
            && let Ok(decoded) = decode_rpc_status(&bytes)
        {
            status.details = decoded.details;
            if status.message.is_empty() {
                status.message = decoded.message;
            }
        }
        if status.code != 0 && status.message.is_empty() {
            status.message = "Unknown error".into();
        }
        Some(status)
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
pub const INTERNAL_ERROR_WIRE_MESSAGE: &str = "Internal server error";
pub fn is_fault_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error.downcast_ref::<Status>().is_none_or(Status::is_fault)
}
pub fn wire_status_for(error: &(dyn std::error::Error + 'static)) -> Status {
    error
        .downcast_ref::<Status>()
        .cloned()
        .unwrap_or_else(|| Status::new(13, INTERNAL_ERROR_WIRE_MESSAGE))
}
pub fn request_ended_mid_message() -> Status {
    Status::invalid("Request stream closed mid-message: the last gRPC frame is incomplete")
        .from_peer_input()
}
pub fn response_ended_mid_message() -> Status {
    Status::invalid("Response stream ended mid-message: the last gRPC frame is incomplete")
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
    encode_message_with_limit(text, 1024)
}
pub(crate) fn encode_message_with_limit(text: &str, limit: usize) -> String {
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
        if out.len() > limit.min(1024) {
            out.truncate(start);
            break;
        }
    }
    out
}

pub(crate) fn decode_message(text: &str) -> String {
    decode_message_with_limit(text, 1024)
}
pub(crate) fn decode_message_with_limit(text: &str, limit: usize) -> String {
    let mut bytes = text.as_bytes();
    if bytes.len() > limit {
        bytes = &bytes[..text.floor_char_boundary(limit)];
        if bytes.ends_with(b"%") {
            bytes = &bytes[..bytes.len() - 1];
        } else if bytes.len() >= 2
            && bytes[bytes.len() - 2] == b'%'
            && bytes[bytes.len() - 1].is_ascii_hexdigit()
        {
            bytes = &bytes[..bytes.len() - 2];
        }
    }
    let mut input = bytes;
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
impl Metadata {
    pub fn status_details_bin(&self) -> Option<Vec<u8>> {
        let value = self
            .get("grpc-status-details-bin")?
            .split(',')
            .map(str::trim)
            .find(|s| !s.is_empty())?;
        STANDARD
            .decode(value)
            .or_else(|_| STANDARD_NO_PAD.decode(value))
            .ok()
    }
}
