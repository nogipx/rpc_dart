// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
mod span;
use crate::core::runtime::SystemTime;
pub use span::LogSpanHandle;

use super::{LogController, LogData, LogRecord, LogRecordKind, RpcLogLevel};

#[derive(Clone, Default)]
pub struct LogScope {
    controller: Option<LogController>,
    pub name: String,
    pub tag: Option<String>,
    trace: Option<String>,
    request: Option<String>,
    parent: Option<String>,
    data: LogData,
    links: Vec<String>,
    error: Option<String>,
    stack_trace: Option<String>,
}
impl LogScope {
    pub(super) fn new(controller: LogController, name: String) -> Self {
        Self {
            controller: Some(controller),
            name,
            ..Default::default()
        }
    }

    pub fn noop() -> Self {
        Self::default()
    }
    pub fn child(&self, name: &str) -> Self {
        Self {
            name: if self.name.is_empty() {
                name.into()
            } else {
                format!("{}.{}", self.name, name)
            },
            ..self.clone()
        }
    }
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }
    pub fn with_context(mut self, trace: Option<String>, request: Option<String>) -> Self {
        self.trace = trace;
        self.request = request;
        self
    }
    pub fn with_data(mut self, data: LogData) -> Self {
        self.data.extend(data);
        self
    }
    pub fn is_enabled(&self, level: RpcLogLevel) -> bool {
        self.controller
            .as_ref()
            .is_some_and(|c| c.accepts(level, &self.name, self.tag.as_deref()))
    }
    pub fn is_internal(&self) -> bool {
        self.is_enabled(RpcLogLevel::Internal)
    }
    pub fn is_trace(&self) -> bool {
        self.is_enabled(RpcLogLevel::Trace)
    }
    pub fn is_debug(&self) -> bool {
        self.is_enabled(RpcLogLevel::Debug)
    }
    pub fn internal(&self, message: impl Into<String>) {
        self.log(RpcLogLevel::Internal, || message.into());
    }
    pub fn trace(&self, message: impl Into<String>) {
        self.log(RpcLogLevel::Trace, || message.into());
    }
    pub fn debug(&self, message: impl Into<String>) {
        self.log(RpcLogLevel::Debug, || message.into());
    }
    pub fn info(&self, message: impl Into<String>) {
        self.log(RpcLogLevel::Info, || message.into());
    }
    pub fn warning(&self, message: impl Into<String>) {
        self.log(RpcLogLevel::Warning, || message.into());
    }
    pub fn error(&self, message: impl Into<String>) {
        self.log(RpcLogLevel::Error, || message.into());
    }
    pub fn fatal(&self, message: impl Into<String>) {
        self.log(RpcLogLevel::Fatal, || message.into());
    }
    pub fn log(&self, level: RpcLogLevel, message: impl FnOnce() -> String) {
        if self.is_enabled(level) {
            self.emit(
                level,
                message(),
                LogRecordKind::Event,
                self.parent.clone(),
                None,
            );
        }
    }
    pub fn with_error(mut self, error: impl Into<String>, stack_trace: Option<String>) -> Self {
        self.error = Some(error.into());
        self.stack_trace = stack_trace;
        self
    }
    fn emit(
        &self,
        level: RpcLogLevel,
        message: String,
        kind: LogRecordKind,
        span_id: Option<String>,
        parent: Option<String>,
    ) {
        if let Some(c) = &self.controller {
            c.add(self.record(level, message, kind, span_id, parent));
        }
    }
    fn record(
        &self,
        level: RpcLogLevel,
        message: String,
        kind: LogRecordKind,
        span_id: Option<String>,
        parent: Option<String>,
    ) -> LogRecord {
        let is_event = matches!(kind, LogRecordKind::Event);
        let is_start = matches!(kind, LogRecordKind::SpanStart);
        LogRecord {
            kind,
            scope: self.name.clone(),
            message,
            level,
            tag: if is_event { self.tag.clone() } else { None },
            request_id: if is_event { self.request.clone() } else { None },
            trace_id: self.trace.clone(),
            span_id,
            parent_span_id: parent,
            timestamp_micros: self
                .controller
                .as_ref()
                .map_or_else(SystemTime::now, LogController::now)
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros() as u64,
            data: if is_start {
                LogData::new()
            } else {
                self.data.clone()
            },
            error: if is_start { None } else { self.error.clone() },
            stack_trace: if is_start {
                None
            } else {
                self.stack_trace.clone()
            },
            links: self.links.clone(),
            events: Vec::new(),
        }
    }
    pub fn start_span(&self, name: impl Into<String>) -> LogSpanHandle {
        self.start_span_with_parent(name, None, &[])
    }
    pub fn start_span_with_parent(
        &self,
        name: impl Into<String>,
        parent: Option<&str>,
        links: &[String],
    ) -> LogSpanHandle {
        let state = self
            .controller
            .as_ref()
            .and_then(LogController::span_settings);
        let mut handle = LogSpanHandle::default();
        if let Some((spans, ambient)) = state {
            if !spans {
                handle.detached = Some(self.clone());
                return handle;
            }
            let mut scope = self.clone();
            let ambient = if parent.is_none() && scope.trace.is_none() && scope.parent.is_none() {
                ambient.and_then(|get| get())
            } else {
                None
            };
            if let Some((trace, span)) = parent.or(ambient.as_deref()).and_then(parse_traceparent) {
                scope.trace = Some(trace.into());
                scope.parent = Some(span.into());
            }
            scope
                .trace
                .get_or_insert_with(|| format!("{:032x}", fastrand::u128(1..)));
            scope.links = links
                .iter()
                .filter(|l| parse_traceparent(l).is_some())
                .cloned()
                .collect();
            let name = name.into();
            let id = format!("{:016x}", fastrand::u64(1..));
            let record = scope.record(
                RpcLogLevel::Info,
                name.clone(),
                LogRecordKind::SpanStart,
                Some(id.clone()),
                scope.parent.clone(),
            );
            let started = record.timestamp_micros;
            if let Some(c) = &scope.controller {
                c.add(record);
            }
            handle.inner = Some((scope, name, id, started));
        }
        handle
    }
    pub async fn with_span<T, E: std::fmt::Display>(
        &self,
        name: &str,
        body: impl AsyncFnOnce(&mut LogSpanHandle) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut span = self.start_span(name);
        let result = body(&mut span).await;
        if let Err(e) = &result {
            span.end_with_error(e.to_string(), None);
        }
        result
    }
    pub fn with_span_sync<T, E: std::fmt::Display>(
        &self,
        name: &str,
        body: impl FnOnce(&mut LogSpanHandle) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut span = self.start_span(name);
        let result = body(&mut span);
        if let Err(e) = &result {
            span.end_with_error(e.to_string(), None);
        }
        result
    }
}
fn parse_traceparent(value: &str) -> Option<(&str, &str)> {
    let mut parts = value.split('-');
    let (version, trace, span, flags) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let hex = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    };
    (parts.next().is_none()
        && version == "00"
        && trace.len() == 32
        && span.len() == 16
        && flags.len() == 2
        && hex(trace)
        && hex(span)
        && hex(flags)
        && trace.bytes().any(|b| b != b'0')
        && span.bytes().any(|b| b != b'0'))
    .then_some((trace, span))
}
