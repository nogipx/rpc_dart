// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{Metadata, RpcGrpcCompression, RpcSecurityPolicy, RpcStatus, Status};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{fmt::Write, time::Duration};

pub type RpcMetadata = Metadata;
pub type RpcHeader = (String, String);
pub struct RpcHeaders;
impl RpcHeaders {
    pub const CONTENT_TYPE: &'static str = "content-type";
    pub const CONTENT_TYPE_GRPC: &'static str = "application/grpc";
    pub const GRPC_ENCODING: &'static str = "grpc-encoding";
    pub const GRPC_ACCEPT_ENCODING: &'static str = "grpc-accept-encoding";
    pub const GRPC_TIMEOUT: &'static str = "grpc-timeout";
    pub const GRPC_STATUS: &'static str = "grpc-status";
    pub const GRPC_MESSAGE: &'static str = "grpc-message";
    pub const GRPC_STATUS_DETAILS: &'static str = "grpc-status-details-bin";
    pub const TE: &'static str = "te";
    pub const USER_AGENT: &'static str = "user-agent";
    pub const TRACE_ID: &'static str = "x-trace-id";
    pub const REQUEST_ID: &'static str = "x-request-id";
    pub const CLIENT_CANCELLED: &'static str = "x-rpc-client-cancelled";
    pub const CANCELLATION_REASON: &'static str = "x-rpc-cancellation-reason";
    pub const WINDOW_UPDATE: &'static str = "x-rpc-window-update";
    pub const WINDOW_UPDATE_MESSAGES: &'static str = "x-rpc-window-update-messages";
    pub const CONN_WINDOW_UPDATE: &'static str = "x-rpc-conn-window-update";
    pub const RESERVED_PREFIX: &'static str = "x-rpc-";
    pub const RESERVED: [&'static str; 4] = [
        Self::CONTENT_TYPE,
        Self::TE,
        Self::USER_AGENT,
        Self::GRPC_TIMEOUT,
    ];
    pub const CONNECTION_SPECIFIC: [&'static str; 5] = [
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
    ];
    pub fn is_reserved(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        Self::RESERVED.contains(&lower.as_str()) || lower.starts_with(Self::RESERVED_PREFIX)
    }
    pub fn is_hidden_from_handler(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower.starts_with("grpc-")
            && !matches!(
                lower.as_str(),
                Self::GRPC_TIMEOUT | Self::GRPC_ENCODING | Self::GRPC_ACCEPT_ENCODING
            )
    }
    pub fn check_user_header(name: &str, value: &str) -> Result<(), Status> {
        if Self::CONNECTION_SPECIFIC
            .iter()
            .any(|k| k.eq_ignore_ascii_case(name))
            || value.starts_with([' ', '\t'])
            || value.ends_with([' ', '\t'])
        {
            Err(Status::new(
                3,
                format!(
                    "Invalid user metadata header {}",
                    rpc_peer_text(name, true, Some(128))
                ),
            ))
        } else {
            Ok(())
        }
    }
}
impl Metadata {
    pub fn for_client_request(service: &str, method: &str) -> Result<Self, Status> {
        let path = format!("/{service}/{method}");
        if RpcSecurityPolicy::default()
            .parse_method_path(&path)
            .is_none()
        {
            return Err(Status::new(3, "Invalid RPC method path"));
        }
        let mut m = Self {
            path: Some(path),
            ..Default::default()
        };
        m.push(RpcHeaders::CONTENT_TYPE, RpcHeaders::CONTENT_TYPE_GRPC);
        m.push(
            RpcHeaders::GRPC_ACCEPT_ENCODING,
            RpcGrpcCompression::accept_encoding_header(),
        );
        Ok(m)
    }
    pub fn for_server_initial_response(encoding: Option<&str>) -> Self {
        let mut m = Self::default();
        m.push(RpcHeaders::CONTENT_TYPE, RpcHeaders::CONTENT_TYPE_GRPC);
        if let Some(name) = encoding.filter(|s| !RpcGrpcCompression::is_identity(Some(s))) {
            m.push(RpcHeaders::GRPC_ENCODING, name);
        }
        m
    }
    pub fn encode_grpc_timeout(d: Duration) -> String {
        crate::contracts::context::timeout_header(d)
    }
    pub fn parse_grpc_timeout(value: &str) -> Option<Duration> {
        crate::rpc::streams::parse_timeout(value)
    }
    pub fn encode_grpc_message(text: &str, max_length: usize) -> String {
        crate::core::status::encode_message_with_limit(text, max_length)
    }
    pub fn decode_grpc_message(text: &str, max_length: usize) -> String {
        crate::core::status::decode_message_with_limit(text, max_length)
    }
}
pub struct RpcTrailers;
impl RpcTrailers {
    pub fn status(
        code: RpcStatus,
        message: &str,
        details: Option<&[u8]>,
        limit: usize,
    ) -> Metadata {
        let mut m = Metadata::default();
        m.push(RpcHeaders::GRPC_STATUS, (code as u8).to_string());
        let encoded = Metadata::encode_grpc_message(message, limit);
        if !encoded.is_empty() {
            m.push(RpcHeaders::GRPC_MESSAGE, encoded);
        }
        if let Some(bytes) = details.filter(|b| !b.is_empty()) {
            m.push(RpcHeaders::GRPC_STATUS_DETAILS, STANDARD.encode(bytes));
        }
        m
    }
    pub fn cancelled(reason: &str) -> Metadata {
        let mut m = Metadata::default();
        m.push(RpcHeaders::CLIENT_CANCELLED, "true");
        m.push(
            RpcHeaders::CANCELLATION_REASON,
            Metadata::encode_grpc_message(reason, 1024),
        );
        m.push(RpcHeaders::GRPC_STATUS, "1");
        m
    }
    pub fn from_http_status(code: u16, detail: Option<&str>, limit: usize) -> Metadata {
        let mut msg = format!("HTTP {code}");
        if let Some(detail) = detail {
            msg.push(' ');
            msg.push_str(detail);
        }
        Self::status(RpcStatus::from_http_status(code), &msg, None, limit)
    }
    pub fn unexpected_content_type(value: Option<&str>, limit: usize) -> Metadata {
        Self::status(
            RpcStatus::Internal,
            &format!(
                "Invalid content-type for gRPC: \"{}\"",
                value.unwrap_or("null")
            ),
            None,
            limit,
        )
    }
    pub fn for_error(error: &(dyn std::error::Error + 'static), limit: usize) -> Metadata {
        crate::wire_status_for(error).trailers_with_limit(limit)
    }
}
pub fn rpc_method_path_from_key(key: &str) -> String {
    match key.rsplit_once('.') {
        Some((s, m)) if !s.is_empty() && !m.is_empty() => format!("/{s}/{m}"),
        _ => "/UnknownService/UnknownMethod".into(),
    }
}
pub fn approx_json_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::Null => 0,
        Value::String(s) => s.encode_utf16().count(),
        Value::Array(items) => items.iter().map(approx_json_bytes).sum(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| k.encode_utf16().count() + approx_json_bytes(v))
            .sum(),
        _ => 8,
    }
}
pub fn rpc_peer_text(text: &str, ascii_only: bool, max_runes: Option<usize>) -> String {
    let mut out = String::new();
    for (i, c) in text.chars().enumerate() {
        if Some(i) == max_runes {
            out.push_str("...");
            break;
        }
        let n = c as u32;
        match c {
            '\\' => out.push_str("\\\\"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' if ascii_only => out.push_str("\\t"),
            _ if (n < 32 && c != '\t')
                || matches!(n,0x7f..=0x9f|0x61c|0x200e|0x200f|0x2028..=0x202e|0x2066..=0x2069)
                || (ascii_only && n > 126) =>
            {
                write!(out, "\\u{{{n:x}}}").unwrap();
            }
            _ => out.push(c),
        }
    }
    out
}
