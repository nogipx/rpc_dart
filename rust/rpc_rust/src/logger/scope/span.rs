// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use super::{LogScope, parse_traceparent};
use crate::logger::{LogData, LogRecord, LogRecordKind, LogSpanStatus, RpcLogLevel};

#[derive(Default)]
pub struct LogSpanHandle {
    pub(super) inner: Option<(LogScope, String, String, u64)>,
    pub(super) detached: Option<LogScope>,
    events: Vec<LogRecord>,
}
impl LogSpanHandle {
    pub fn is_ended(&self) -> bool {
        self.inner.is_none() && self.detached.is_none()
    }
    pub fn span_id(&self) -> Option<&str> {
        self.inner.as_ref().map(|(_, _, id, _)| id.as_str())
    }
    pub fn name(&self) -> Option<&str> {
        self.inner.as_ref().map(|(_, name, _, _)| name.as_str())
    }
    pub fn traceparent(&self) -> Option<String> {
        let (scope, _, id, _) = self.inner.as_ref()?;
        let parent = format!("00-{}-{id}-01", scope.trace.as_deref()?);
        parse_traceparent(&parent).is_some().then_some(parent)
    }
    pub fn start_span(&self, name: impl Into<String>) -> Self {
        if self.detached.is_some() {
            return Self {
                detached: self.detached.clone(),
                inner: None,
                events: Vec::new(),
            };
        }
        self.scope().start_span(name)
    }
    pub fn scope(&self) -> LogScope {
        self.inner
            .as_ref()
            .map(|(scope, _, id, _)| LogScope {
                parent: Some(id.clone()),
                ..scope.clone()
            })
            .or_else(|| self.detached.clone())
            .unwrap_or_default()
    }
    pub fn add_data(&mut self, data: LogData) {
        if let Some((scope, ..)) = &mut self.inner {
            scope.data.extend(data);
        }
    }
    pub fn end(&mut self, status: LogSpanStatus) {
        self.detached.take();
        if let Some((scope, name, id, start)) = self.inner.take() {
            let mut record = scope.record(
                RpcLogLevel::Info,
                name,
                LogRecordKind::Span {
                    status,
                    duration_micros: 0,
                },
                Some(id),
                scope.parent.clone(),
            );
            record.kind = LogRecordKind::Span {
                status,
                duration_micros: record.timestamp_micros.saturating_sub(start),
            };
            record.events = std::mem::take(&mut self.events);
            if let Some(c) = scope.controller {
                c.add(record);
            }
        }
    }
    pub fn is_enabled(&self, level: RpcLogLevel) -> bool {
        self.inner
            .as_ref()
            .map(|(scope, ..)| scope)
            .or(self.detached.as_ref())
            .is_some_and(|s| s.is_enabled(level))
    }
    pub fn event(&mut self, level: RpcLogLevel, message: impl FnOnce() -> String, data: LogData) {
        if !self.is_enabled(level) {
            return;
        }
        let scope = self
            .inner
            .as_ref()
            .map(|(scope, ..)| scope)
            .or(self.detached.as_ref())
            .unwrap();
        let mut record = scope.record(
            level,
            message(),
            LogRecordKind::Event,
            self.span_id().map(str::to_owned),
            None,
        );
        record.data = data;
        record.tag = None;
        record.request_id = None;
        record.error = None;
        record.stack_trace = None;
        if self.detached.is_some() {
            record.trace_id = None;
        }
        if self.inner.is_some() {
            self.events.push(record.clone());
        }
        if let Some(c) = &scope.controller {
            c.add(record);
        }
    }
    pub fn end_with_error(&mut self, error: impl Into<String>, stack_trace: Option<String>) {
        if let Some((scope, ..)) = &mut self.inner {
            scope.error = Some(error.into());
            scope.stack_trace = stack_trace;
        }
        self.end(LogSpanStatus::Error);
    }
}
impl Drop for LogSpanHandle {
    fn drop(&mut self) {
        self.end(if std::thread::panicking() {
            LogSpanStatus::Error
        } else {
            LogSpanStatus::Ok
        });
    }
}
