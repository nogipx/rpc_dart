// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub type LogData = Map<String, Value>;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RpcLogLevel {
    Internal,
    Trace,
    #[default]
    Debug,
    Info,
    Warning,
    Error,
    Fatal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogSpanStatus {
    Ok,
    Error,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum LogRecordKind {
    Event,
    SpanStart,
    Span {
        status: LogSpanStatus,
        duration_micros: u64,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub struct LogRecord {
    pub kind: LogRecordKind,
    pub scope: String,
    pub message: String,
    pub level: RpcLogLevel,
    pub timestamp_micros: u64,
    pub tag: Option<String>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub parent_span_id: Option<String>,
    pub data: LogData,
    pub error: Option<String>,
    pub stack_trace: Option<String>,
    pub events: Vec<LogRecord>,
    pub links: Vec<String>,
}
impl LogRecord {
    pub fn to_json(&self) -> Value {
        let mut m = LogData::new();
        m.insert("scope".into(), self.scope.clone().into());
        for (k, v) in [
            ("traceId", &self.trace_id),
            ("spanId", &self.span_id),
            ("error", &self.error),
            ("stackTrace", &self.stack_trace),
        ] {
            if let Some(v) = v {
                m.insert(k.into(), v.clone().into());
            }
        }
        if !self.data.is_empty() {
            m.insert("data".into(), self.data.clone().into());
        }
        match self.kind {
            LogRecordKind::Event => {
                m.insert("type".into(), "event".into());
                m.insert("level".into(), serde_json::json!(self.level));
                m.insert("message".into(), self.message.clone().into());
                m.insert("timestamp".into(), (self.timestamp_micros / 1000).into());
                if let Some(tag) = &self.tag {
                    m.insert("tag".into(), tag.clone().into());
                }
                if let Some(id) = &self.request_id {
                    m.insert("requestId".into(), id.clone().into());
                }
            }
            LogRecordKind::SpanStart | LogRecordKind::Span { .. } => {
                m.insert("name".into(), self.message.clone().into());
                if let Some(id) = &self.parent_span_id {
                    m.insert("parentSpanId".into(), id.clone().into());
                }
                if let LogRecordKind::Span {
                    status,
                    duration_micros,
                } = self.kind
                {
                    m.insert("type".into(), "span".into());
                    m.insert("endTime".into(), (self.timestamp_micros / 1000).into());
                    m.insert(
                        "startTime".into(),
                        (self.timestamp_micros.saturating_sub(duration_micros) / 1000).into(),
                    );
                    m.insert("durationMs".into(), (duration_micros / 1000).into());
                    m.insert("status".into(), serde_json::json!(status));
                    if !self.events.is_empty() {
                        m.insert(
                            "events".into(),
                            self.events.iter().map(Self::to_json).collect(),
                        );
                    }
                } else {
                    m.insert("type".into(), "spanStart".into());
                    m.insert("timestamp".into(), (self.timestamp_micros / 1000).into());
                    if !self.links.is_empty() {
                        m.insert("links".into(), serde_json::json!(self.links));
                    }
                }
            }
        }
        Value::Object(m)
    }
}
impl From<LogRecord> for Value {
    fn from(r: LogRecord) -> Self {
        r.to_json()
    }
}
impl TryFrom<Value> for LogRecord {
    type Error = String;
    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let map = value.as_object().ok_or("Expected a log record")?;
        let string = |key: &str| map.get(key)?.as_str().map(str::to_owned);
        let millis = |key: &str| map.get(key).and_then(Value::as_u64).unwrap_or(0);
        let (kind, timestamp, message) = match map.get("type").and_then(Value::as_str) {
            Some("event") => (LogRecordKind::Event, millis("timestamp"), string("message")),
            Some("spanStart") => (
                LogRecordKind::SpanStart,
                millis("timestamp"),
                string("name"),
            ),
            Some("span") => {
                let end = millis("endTime");
                let duration = end.saturating_sub(millis("startTime")).saturating_mul(1000);
                let status = if map.get("status").and_then(Value::as_str) == Some("error") {
                    LogSpanStatus::Error
                } else {
                    LogSpanStatus::Ok
                };
                (
                    LogRecordKind::Span {
                        status,
                        duration_micros: duration,
                    },
                    end,
                    string("name"),
                )
            }
            _ => return Err("Unknown log record type".into()),
        };
        Ok(Self {
            kind,
            scope: string("scope").unwrap_or_default(),
            message: message.unwrap_or_default(),
            level: map
                .get("level")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(RpcLogLevel::Info),
            timestamp_micros: timestamp.saturating_mul(1000),
            tag: string("tag"),
            trace_id: string("traceId"),
            span_id: string("spanId"),
            parent_span_id: string("parentSpanId"),
            request_id: string("requestId"),
            data: map
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            error: string("error"),
            stack_trace: string("stackTrace"),
            events: map
                .get("events")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|v| Self::try_from(v.clone()))
                .collect::<Result<_, _>>()?,
            links: map
                .get("links")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
        })
    }
}
