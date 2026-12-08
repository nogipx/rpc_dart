// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{Metadata, Status};
use std::time::Duration;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum RpcContentTypeValidation {
    #[default]
    Lenient,
    Strict,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RpcSecurityPolicy {
    pub max_message_length_bytes: usize,
    pub max_buffered_bytes: Option<usize>,
    pub max_messages_per_chunk: usize,
    pub max_decoded_items: usize,
    pub max_buffered_messages_per_stream: usize,
    pub max_active_streams: usize,
    pub max_concurrent_handlers: Option<usize>,
    pub max_metadata_bytes: usize,
    pub max_headers: usize,
    pub max_header_name_bytes: usize,
    pub max_header_value_bytes: usize,
    pub max_method_path_length: usize,
    pub close_on_protocol_error: bool,
    pub half_open_stream_timeout: Option<Duration>,
    pub flow_control_window_bytes: Option<usize>,
    pub flow_control_connection_window_bytes: Option<usize>,
    pub initial_send_window_bytes: Option<usize>,
    pub initial_send_window_grace: Option<Duration>,
    pub content_type_validation: RpcContentTypeValidation,
}
impl Default for RpcSecurityPolicy {
    fn default() -> Self {
        Self {
            max_message_length_bytes: 16 << 20,
            max_buffered_bytes: None,
            max_messages_per_chunk: 1024,
            max_decoded_items: 1 << 20,
            max_buffered_messages_per_stream: 8192,
            max_active_streams: 4096,
            max_concurrent_handlers: None,
            max_metadata_bytes: 64 << 10,
            max_headers: 128,
            max_header_name_bytes: 128,
            max_header_value_bytes: 8 << 10,
            max_method_path_length: 1024,
            close_on_protocol_error: false,
            half_open_stream_timeout: Some(Duration::from_secs(60)),
            flow_control_window_bytes: Some(4 << 20),
            flow_control_connection_window_bytes: Some(64 << 20),
            initial_send_window_bytes: Some(64 << 10),
            initial_send_window_grace: Some(Duration::from_secs(5)),
            content_type_validation: RpcContentTypeValidation::Lenient,
        }
    }
}
impl RpcSecurityPolicy {
    /// Portable policy representation shared with Dart isolate and transport configuration.
    pub fn to_map(&self) -> serde_json::Map<String, serde_json::Value> {
        let millis = |d: Option<Duration>| {
            d.unwrap_or_default()
                .as_nanos()
                .div_ceil(1_000_000)
                .min(u128::from(u64::MAX)) as u64
        };
        let mut map = serde_json::Map::from_iter([
            (
                "maxMessageLengthBytes".into(),
                self.max_message_length_bytes.into(),
            ),
            (
                "maxMessagesPerChunk".into(),
                self.max_messages_per_chunk.into(),
            ),
            ("maxDecodedItems".into(), self.max_decoded_items.into()),
            (
                "maxBufferedMessagesPerStream".into(),
                self.max_buffered_messages_per_stream.into(),
            ),
            ("maxActiveStreams".into(), self.max_active_streams.into()),
            ("maxMetadataBytes".into(), self.max_metadata_bytes.into()),
            ("maxHeaders".into(), self.max_headers.into()),
            (
                "maxHeaderNameBytes".into(),
                self.max_header_name_bytes.into(),
            ),
            (
                "maxHeaderValueBytes".into(),
                self.max_header_value_bytes.into(),
            ),
            (
                "maxMethodPathLength".into(),
                self.max_method_path_length.into(),
            ),
            (
                "flowControlWindowBytes".into(),
                self.flow_control_window_bytes.unwrap_or(0).into(),
            ),
            (
                "flowControlConnectionWindowBytes".into(),
                self.flow_control_connection_window_bytes
                    .unwrap_or(0)
                    .into(),
            ),
            (
                "initialSendWindowBytes".into(),
                self.initial_send_window_bytes.unwrap_or(0).into(),
            ),
            (
                "halfOpenStreamTimeoutMs".into(),
                millis(self.half_open_stream_timeout).into(),
            ),
            (
                "initialSendWindowGraceMs".into(),
                millis(self.initial_send_window_grace).into(),
            ),
            (
                "closeOnProtocolError".into(),
                self.close_on_protocol_error.into(),
            ),
            (
                "contentTypeValidation".into(),
                match self.content_type_validation {
                    RpcContentTypeValidation::Strict => "strict",
                    RpcContentTypeValidation::Lenient => "lenient",
                }
                .into(),
            ),
        ]);
        if let Some(value) = self.max_buffered_bytes {
            map.insert("maxBufferedBytes".into(), value.into());
        }
        if let Some(value) = self.max_concurrent_handlers {
            map.insert("maxConcurrentHandlers".into(), value.into());
        }
        map
    }
    pub fn from_map(map: &serde_json::Map<String, serde_json::Value>) -> Self {
        let defaults = Self::default();
        let positive = |key: &str| {
            map.get(key)?
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n > 0)
        };
        let optional = |key: &str, fallback| match map.get(key) {
            Some(n) if n.is_i64() || n.is_u64() => positive(key),
            _ => fallback,
        };
        let duration = |key: &str, fallback| match map.get(key) {
            Some(n) if n.is_i64() || n.is_u64() => {
                n.as_u64().filter(|n| *n > 0).map(Duration::from_millis)
            }
            _ => fallback,
        };
        Self {
            max_message_length_bytes: positive("maxMessageLengthBytes")
                .unwrap_or(defaults.max_message_length_bytes),
            max_messages_per_chunk: positive("maxMessagesPerChunk")
                .unwrap_or(defaults.max_messages_per_chunk),
            max_decoded_items: positive("maxDecodedItems").unwrap_or(defaults.max_decoded_items),
            max_buffered_messages_per_stream: positive("maxBufferedMessagesPerStream")
                .unwrap_or(defaults.max_buffered_messages_per_stream),
            max_active_streams: positive("maxActiveStreams").unwrap_or(defaults.max_active_streams),
            max_metadata_bytes: positive("maxMetadataBytes").unwrap_or(defaults.max_metadata_bytes),
            max_headers: positive("maxHeaders").unwrap_or(defaults.max_headers),
            max_header_name_bytes: positive("maxHeaderNameBytes")
                .unwrap_or(defaults.max_header_name_bytes),
            max_header_value_bytes: positive("maxHeaderValueBytes")
                .unwrap_or(defaults.max_header_value_bytes),
            max_method_path_length: positive("maxMethodPathLength")
                .unwrap_or(defaults.max_method_path_length),
            max_buffered_bytes: positive("maxBufferedBytes"),
            max_concurrent_handlers: positive("maxConcurrentHandlers"),
            flow_control_window_bytes: optional(
                "flowControlWindowBytes",
                defaults.flow_control_window_bytes,
            ),
            flow_control_connection_window_bytes: optional(
                "flowControlConnectionWindowBytes",
                defaults.flow_control_connection_window_bytes,
            ),
            initial_send_window_bytes: optional(
                "initialSendWindowBytes",
                defaults.initial_send_window_bytes,
            ),
            half_open_stream_timeout: duration(
                "halfOpenStreamTimeoutMs",
                defaults.half_open_stream_timeout,
            ),
            initial_send_window_grace: duration(
                "initialSendWindowGraceMs",
                defaults.initial_send_window_grace,
            ),
            close_on_protocol_error: map
                .get("closeOnProtocolError")
                .and_then(|v| v.as_bool())
                .unwrap_or(defaults.close_on_protocol_error),
            content_type_validation: if map.get("contentTypeValidation").and_then(|v| v.as_str())
                == Some("strict")
            {
                RpcContentTypeValidation::Strict
            } else {
                RpcContentTypeValidation::Lenient
            },
        }
    }
    pub const MAX_POLICY_VIOLATIONS: usize = 256;
    pub fn max_framed_message_bytes(&self) -> usize {
        self.max_message_length_bytes.saturating_add(5)
    }
    pub fn effective_max_buffered_bytes(&self) -> usize {
        self.max_buffered_bytes
            .unwrap_or_else(|| self.max_framed_message_bytes())
    }
    pub fn max_channel_frame_bytes(&self) -> usize {
        self.effective_max_buffered_bytes().saturating_add(9)
    }
    pub fn effective_stream_buffer_bytes(&self) -> usize {
        self.max_buffered_bytes.unwrap_or_else(|| {
            self.flow_control_window_bytes.map_or_else(
                || self.max_framed_message_bytes(),
                |w| {
                    w.saturating_add(self.max_framed_message_bytes())
                        .saturating_add(self.max_metadata_bytes)
                },
            )
        })
    }
    pub fn effective_connection_buffer_bytes(&self) -> Option<usize> {
        self.flow_control_connection_window_bytes.map(|w| {
            w.saturating_add(w.min(self.max_framed_message_bytes()))
                .saturating_add(self.max_metadata_bytes)
        })
    }
    pub fn advertised_window_bytes(&self) -> Option<usize> {
        let w = self.flow_control_window_bytes?;
        let buffer = self.effective_stream_buffer_bytes();
        Some(
            w.min(
                (buffer / 2).max(
                    buffer
                        .saturating_sub(self.max_framed_message_bytes())
                        .saturating_sub(self.max_metadata_bytes),
                ),
            )
            .max(1),
        )
    }
    pub fn parse_method_path<'a>(&self, path: &'a str) -> Option<(&'a str, &'a str)> {
        let (s, m) = path.strip_prefix('/')?.split_once('/')?;
        let token = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
        (path.len() <= self.max_method_path_length
            && !s.is_empty()
            && !m.is_empty()
            && s.bytes().all(|b| token(b) || b == b'.')
            && m.bytes().all(token))
        .then_some((s, m))
    }
    pub fn is_valid_header_name(&self, name: &str) -> bool {
        !name.is_empty()
            && name.encode_utf16().count() <= self.max_header_name_bytes
            && !name.chars().any(|c| c <= ' ' || c == '\u{7f}')
    }
    pub fn is_valid_header_value(&self, value: &str) -> bool {
        value.len() <= self.max_header_value_bytes && value.bytes().all(|b| (32..=126).contains(&b))
    }
    pub fn is_acceptable_content_type(&self, value: Option<&str>) -> bool {
        value.map_or(
            self.content_type_validation == RpcContentTypeValidation::Lenient,
            |s| {
                s.get(..16)
                    .is_some_and(|p| p.eq_ignore_ascii_case("application/grpc"))
            },
        )
    }
    pub fn validate_metadata(&self, m: &Metadata) -> Result<(), Status> {
        if m.headers.len() > self.max_headers {
            return Err(Status::new(3, "Too many metadata headers"));
        }
        if m.path
            .as_ref()
            .is_some_and(|p| self.parse_method_path(p).is_none())
        {
            return Err(Status::new(3, "Invalid RPC method path"));
        }
        let mut total = 0usize;
        for (k, v) in &m.headers {
            if !self.is_valid_header_name(k) || !self.is_valid_header_value(v) {
                return Err(Status::new(3, "Invalid RPC header"));
            }
            total = total.saturating_add(k.len()).saturating_add(v.len());
        }
        if total > self.max_metadata_bytes {
            return Err(Status::new(3, "Metadata too large"));
        }
        Ok(())
    }
    pub fn status_only(&self, m: &Metadata) -> Option<Metadata> {
        let code = m
            .get("grpc-status")
            .filter(|s| self.is_valid_header_value(s))?;
        let mut out = Metadata::default();
        out.push("grpc-status", code);
        if let Some(msg) = m
            .get("grpc-message")
            .filter(|s| self.is_valid_header_value(s))
        {
            out.push("grpc-message", msg);
        }
        Some(out)
    }
    pub(crate) fn validate(&self) -> Result<(), Status> {
        let max = tokio::sync::Semaphore::MAX_PERMITS.min(u32::MAX as usize);
        if self.max_active_streams == 0
            || self.max_active_streams > max
            || self.max_buffered_messages_per_stream == 0
            || self.max_buffered_messages_per_stream > max.saturating_sub(4)
            || self.effective_stream_buffer_bytes() > max
            || self
                .effective_connection_buffer_bytes()
                .is_some_and(|n| n > max)
            || self.max_metadata_bytes > max
            || self.max_framed_message_bytes() > max
        {
            return Err(Status::new(
                3,
                "RPC policy limits exceed the platform capacity",
            ));
        }
        Ok(())
    }
}
