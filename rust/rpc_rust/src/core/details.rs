// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! google.rpc.Status and the detail types exposed by rpc_dart.
use crate::Status;
use prost::Message;
use std::{collections::BTreeMap, time::Duration};

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RpcFieldViolation {
    #[prost(string, tag = "1")]
    pub field: String,
    #[prost(string, tag = "2")]
    pub description: String,
}
#[derive(Clone, PartialEq, Eq, Message)]
pub struct RpcBadRequest {
    #[prost(message, repeated, tag = "1")]
    pub violations: Vec<RpcFieldViolation>,
}
#[derive(Clone, PartialEq, Eq, Message)]
pub struct RpcDebugInfo {
    #[prost(string, repeated, tag = "1")]
    pub stack_entries: Vec<String>,
    #[prost(string, tag = "2")]
    pub detail: String,
}
#[derive(Clone, PartialEq, Eq, Message)]
pub struct RpcErrorInfo {
    #[prost(string, tag = "1")]
    pub reason: String,
    #[prost(string, tag = "2")]
    pub domain: String,
    #[prost(btree_map = "string,string", tag = "3")]
    pub metadata: BTreeMap<String, String>,
}
#[derive(Clone, PartialEq, Eq, Message)]
pub struct RpcRawErrorDetail {
    #[prost(string, tag = "1")]
    pub type_url: String,
    #[prost(bytes = "vec", tag = "2")]
    pub value: Vec<u8>,
}
#[derive(Clone, PartialEq, Eq, Message)]
struct ProtoDuration {
    #[prost(int64, tag = "1")]
    seconds: i64,
    #[prost(int32, tag = "2")]
    nanos: i32,
}
#[derive(Clone, PartialEq, Eq, Message)]
struct RetryMessage {
    #[prost(message, optional, tag = "1")]
    delay: Option<ProtoDuration>,
}
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RpcRetryInfo {
    /// Signed like Dart Duration. gRPC retry-after calculations clamp negative delays to zero.
    pub delay_micros: i64,
}
impl From<Duration> for RpcRetryInfo {
    fn from(delay: Duration) -> Self {
        Self {
            delay_micros: delay.as_micros().min(i64::MAX as u128) as i64,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcErrorDetail {
    BadRequest(RpcBadRequest),
    RetryInfo(RpcRetryInfo),
    DebugInfo(RpcDebugInfo),
    ErrorInfo(RpcErrorInfo),
    Raw(RpcRawErrorDetail),
}
impl RpcErrorDetail {
    fn as_any(&self) -> RpcRawErrorDetail {
        let (name, value) = match self {
            Self::Raw(raw) => return raw.clone(),
            Self::BadRequest(v) => ("BadRequest", v.encode_to_vec()),
            Self::DebugInfo(v) => ("DebugInfo", v.encode_to_vec()),
            Self::ErrorInfo(v) => ("ErrorInfo", v.encode_to_vec()),
            Self::RetryInfo(v) => (
                "RetryInfo",
                RetryMessage {
                    delay: Some(ProtoDuration {
                        seconds: v.delay_micros / 1_000_000,
                        nanos: (v.delay_micros % 1_000_000) as i32 * 1000,
                    }),
                }
                .encode_to_vec(),
            ),
        };
        RpcRawErrorDetail {
            type_url: format!("type.googleapis.com/google.rpc.{name}"),
            value,
        }
    }
    fn from_any(raw: RpcRawErrorDetail) -> Result<Self, prost::DecodeError> {
        let data = raw.value.as_slice();
        Ok(match raw.type_url.as_str() {
            "type.googleapis.com/google.rpc.BadRequest" => {
                Self::BadRequest(RpcBadRequest::decode(data)?)
            }
            "type.googleapis.com/google.rpc.ErrorInfo" => {
                Self::ErrorInfo(RpcErrorInfo::decode(data)?)
            }
            "type.googleapis.com/google.rpc.DebugInfo" => {
                Self::DebugInfo(RpcDebugInfo::decode(data)?)
            }
            "type.googleapis.com/google.rpc.RetryInfo" => {
                let d = RetryMessage::decode(data)?.delay.unwrap_or_default();
                Self::RetryInfo(RpcRetryInfo {
                    delay_micros: d
                        .seconds
                        .saturating_mul(1_000_000)
                        .saturating_add(i64::from(d.nanos / 1000)),
                })
            }
            _ => Self::Raw(raw),
        })
    }
    pub fn encode_as_any(&self) -> Vec<u8> {
        self.as_any().encode_to_vec()
    }
    pub fn decode_any(data: &[u8]) -> Result<Self, prost::DecodeError> {
        Self::from_any(RpcRawErrorDetail::decode(data)?)
    }
}
#[derive(Clone, PartialEq, Message)]
struct StatusMessage {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
    #[prost(message, repeated, tag = "3")]
    details: Vec<RpcRawErrorDetail>,
}
pub fn encode_rpc_status(status: &Status) -> Vec<u8> {
    StatusMessage {
        code: i32::from(status.code),
        message: status.message.clone(),
        details: status.details.iter().map(RpcErrorDetail::as_any).collect(),
    }
    .encode_to_vec()
}
pub fn decode_rpc_status(bytes: &[u8]) -> Result<Status, prost::DecodeError> {
    let s = StatusMessage::decode(bytes)?;
    Ok(
        Status::new(s.code.try_into().unwrap_or(2), s.message).with_details(
            s.details
                .into_iter()
                .map(RpcErrorDetail::from_any)
                .collect::<Result<_, _>>()?,
        ),
    )
}
