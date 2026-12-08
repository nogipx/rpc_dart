// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::RpcInstant;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::sync::broadcast;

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
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LogConfig {
    pub min_level: RpcLogLevel,
    pub scope_levels: BTreeMap<String, RpcLogLevel>,
    pub tag_levels: BTreeMap<String, RpcLogLevel>,
}
impl LogConfig {
    fn threshold(&self, scope: &str, tag: Option<&str>) -> RpcLogLevel {
        tag.and_then(|t| self.tag_levels.get(t))
            .or_else(|| {
                self.scope_levels
                    .iter()
                    .filter(|(k, _)| scope.starts_with(k.as_str()))
                    .max_by_key(|(k, _)| k.len())
                    .map(|(_, v)| v)
            })
            .copied()
            .unwrap_or(self.min_level)
    }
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
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LogFilter {
    pub min_level: Option<RpcLogLevel>,
    pub scopes: BTreeSet<String>,
    pub tags: BTreeSet<String>,
    pub trace_id: Option<String>,
    pub request_id: Option<String>,
}
impl LogFilter {
    pub fn matches(&self, r: &LogRecord) -> bool {
        self.min_level.is_none_or(|v| r.level >= v)
            && (self.scopes.is_empty() || self.scopes.iter().any(|s| r.scope.starts_with(s)))
            && (self.tags.is_empty() || r.tag.as_ref().is_some_and(|t| self.tags.contains(t)))
            && self
                .trace_id
                .as_ref()
                .is_none_or(|s| Some(s) == r.trace_id.as_ref())
            && self
                .request_id
                .as_ref()
                .is_none_or(|s| Some(s) == r.request_id.as_ref())
    }
}
pub trait LogOutput: Send + Sync {
    fn write(&self, record: &LogRecord);
    fn scope_filter(&self) -> Option<&str> {
        None
    }
}
pub trait LogEnricher: Send + Sync {
    fn enrich(&self, record: &LogRecord) -> LogData;
}
pub struct RingBufferOutput {
    max_entries: usize,
    records: Mutex<VecDeque<LogRecord>>,
}
impl RingBufferOutput {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            records: Mutex::new(VecDeque::new()),
        }
    }
    pub fn entries(&self) -> Vec<LogRecord> {
        self.records.lock().unwrap().iter().cloned().collect()
    }
    pub fn clear(&self) {
        self.records.lock().unwrap().clear();
    }
    pub fn query(&self, filter: &LogFilter, limit: usize) -> Vec<LogRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .rev()
            .filter(|r| filter.matches(r))
            .take(limit)
            .cloned()
            .collect()
    }
}
impl LogOutput for RingBufferOutput {
    fn write(&self, r: &LogRecord) {
        if self.max_entries == 0 {
            return;
        }
        let mut records = self.records.lock().unwrap();
        if records.len() == self.max_entries {
            records.pop_front();
        }
        records.push_back(r.clone());
    }
}
#[derive(Clone, Copy)]
pub enum ConsoleFormat {
    Compact,
    Pretty,
    Json,
}
pub struct ConsoleOutput(pub ConsoleFormat);
impl LogOutput for ConsoleOutput {
    fn write(&self, r: &LogRecord) {
        match self.0 {
            ConsoleFormat::Json => {
                if let Ok(line) = serde_json::to_string(r) {
                    eprintln!("{line}");
                }
            }
            ConsoleFormat::Compact => eprintln!(
                "[{:?}] {} {}",
                r.level,
                r.scope.escape_debug(),
                r.message.escape_debug()
            ),
            ConsoleFormat::Pretty => eprintln!(
                "{} [{:?}] {} {} {:?}",
                r.timestamp_micros,
                r.level,
                r.scope.escape_debug(),
                r.message.escape_debug(),
                r.data
            ),
        }
    }
}
pub struct LogRedactor {
    fields: BTreeSet<String>,
    replacement: String,
    pattern: Option<Regex>,
}
impl LogRedactor {
    pub fn new(
        fields: impl IntoIterator<Item = String>,
        replacement: impl Into<String>,
    ) -> Result<Self, regex::Error> {
        let fields: BTreeSet<_> = fields.into_iter().map(|s| s.to_ascii_lowercase()).collect();
        let pattern = if fields.is_empty() {
            None
        } else {
            let names = fields
                .iter()
                .map(|s| regex::escape(s))
                .collect::<Vec<_>>()
                .join("|");
            let expr = format!(
                r#"(?i)(^|[^a-z0-9_\-])((?:"(?:{names})"|'(?:{names})'|(?:{names}))\s*[=:]\s*)("[^"]*"|'[^']*'|(?:(?:bearer|basic|digest|negotiate|token)\s+)?[^\s,;&"'\x7d\]]+)"#
            );
            Some(Regex::new(&expr)?)
        };
        Ok(Self {
            fields,
            replacement: replacement.into(),
            pattern,
        })
    }
    pub fn redact_string(&self, s: &str) -> String {
        let Some(pattern) = &self.pattern else {
            return s.into();
        };
        pattern
            .replace_all(s, |c: &regex::Captures<'_>| {
                let value = &c[3];
                let quote = if value.starts_with('"') {
                    "\""
                } else if value.starts_with('\'') {
                    "'"
                } else {
                    ""
                };
                format!("{}{}{quote}{}{quote}", &c[1], &c[2], self.replacement)
            })
            .into_owned()
    }
    pub fn redact(&self, data: &mut LogData) {
        for (k, v) in data {
            if self.fields.contains(&k.to_ascii_lowercase()) {
                *v = Value::String(self.replacement.clone());
            } else {
                self.redact_value(v);
            }
        }
    }
    fn redact_value(&self, v: &mut Value) {
        match v {
            Value::Object(o) => self.redact(o),
            Value::Array(a) => a.iter_mut().for_each(|v| self.redact_value(v)),
            _ => {}
        }
    }
    fn redact_record(&self, record: &mut LogRecord) {
        self.redact(&mut record.data);
        record.message = self.redact_string(&record.message);
        for field in [&mut record.error, &mut record.stack_trace]
            .into_iter()
            .flatten()
        {
            *field = self.redact_string(field);
        }
        for event in &mut record.events {
            self.redact_record(event);
        }
    }
}
#[derive(Clone)]
pub struct SamplingConfig {
    pub interval: Duration,
    pub max_per_interval: BTreeMap<RpcLogLevel, usize>,
}
impl Default for SamplingConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            max_per_interval: Default::default(),
        }
    }
}
#[derive(Default)]
struct Pipeline {
    config: LogConfig,
    outputs: Vec<Arc<dyn LogOutput>>,
    enrichers: Vec<Arc<dyn LogEnricher>>,
    redactor: Option<Arc<LogRedactor>>,
    sampling: SamplingConfig,
    samples: BTreeMap<RpcLogLevel, usize>,
    window_start: Option<RpcInstant>,
    ambient_parent: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    spans: bool,
}
struct Logger {
    pipeline: RwLock<Pipeline>,
    records: Mutex<Option<broadcast::Sender<LogRecord>>>,
}
#[derive(Clone)]
pub struct LogController(Arc<Logger>);
impl Default for LogController {
    fn default() -> Self {
        Self::new(LogConfig::default())
    }
}
impl LogController {
    pub fn new(config: LogConfig) -> Self {
        Self(Arc::new(Logger {
            pipeline: RwLock::new(Pipeline {
                config,
                spans: true,
                ..Default::default()
            }),
            records: Mutex::new(Some(broadcast::channel(1024).0)),
        }))
    }
    pub fn set_config(&self, config: LogConfig) {
        self.0.pipeline.write().unwrap().config = config;
    }
    pub fn config(&self) -> LogConfig {
        self.0.pipeline.read().unwrap().config.clone()
    }
    pub fn set_ambient_parent(
        &self,
        parent: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    ) {
        self.0.pipeline.write().unwrap().ambient_parent = parent;
    }
    pub fn set_scope_level(&self, name: impl Into<String>, level: RpcLogLevel) {
        self.0
            .pipeline
            .write()
            .unwrap()
            .config
            .scope_levels
            .insert(name.into(), level);
    }
    pub fn clear_scope_level(&self, name: &str) {
        self.0
            .pipeline
            .write()
            .unwrap()
            .config
            .scope_levels
            .remove(name);
    }
    pub fn set_tag_level(&self, name: impl Into<String>, level: RpcLogLevel) {
        self.0
            .pipeline
            .write()
            .unwrap()
            .config
            .tag_levels
            .insert(name.into(), level);
    }
    pub fn clear_tag_level(&self, name: &str) {
        self.0
            .pipeline
            .write()
            .unwrap()
            .config
            .tag_levels
            .remove(name);
    }
    pub fn set_spans_enabled(&self, v: bool) {
        self.0.pipeline.write().unwrap().spans = v;
    }
    pub fn set_sampling(&self, s: SamplingConfig) {
        let mut p = self.0.pipeline.write().unwrap();
        p.sampling = s;
        p.samples.clear();
        p.window_start = Some(RpcInstant::now());
    }
    pub fn add_output(&self, output: Arc<dyn LogOutput>) {
        self.0.pipeline.write().unwrap().outputs.push(output);
    }
    pub fn remove_output(&self, output: &Arc<dyn LogOutput>) {
        self.0
            .pipeline
            .write()
            .unwrap()
            .outputs
            .retain(|v| !Arc::ptr_eq(v, output));
    }
    pub fn add_enricher(&self, e: Arc<dyn LogEnricher>) {
        self.0.pipeline.write().unwrap().enrichers.push(e);
    }
    pub fn remove_enricher(&self, e: &Arc<dyn LogEnricher>) {
        self.0
            .pipeline
            .write()
            .unwrap()
            .enrichers
            .retain(|v| !Arc::ptr_eq(v, e));
    }
    pub fn set_redactor(&self, r: Option<Arc<LogRedactor>>) {
        self.0.pipeline.write().unwrap().redactor = r;
    }
    pub fn stream(&self) -> Option<broadcast::Receiver<LogRecord>> {
        self.0
            .records
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.subscribe())
    }
    fn has_sinks(&self, p: &Pipeline) -> bool {
        self.0
            .records
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| !p.outputs.is_empty() || r.receiver_count() > 0)
    }
    pub fn accepts(&self, level: RpcLogLevel, scope: &str, tag: Option<&str>) -> bool {
        let p = self.0.pipeline.read().unwrap();
        self.has_sinks(&p) && level >= p.config.threshold(scope, tag)
    }
    pub fn scope(&self, name: impl Into<String>) -> LogScope {
        LogScope {
            controller: Some(self.clone()),
            name: name.into(),
            ..Default::default()
        }
    }
    pub fn dispose(&self) {
        self.0.records.lock().unwrap().take();
        let mut p = self.0.pipeline.write().unwrap();
        p.outputs.clear();
        p.enrichers.clear();
    }
    pub fn add(&self, mut r: LogRecord) {
        let (outputs, enrichers, redactor) = {
            let mut p = self.0.pipeline.write().unwrap();
            if !self.has_sinks(&p) {
                return;
            }
            if matches!(r.kind, LogRecordKind::Event) {
                if r.level < p.config.threshold(&r.scope, r.tag.as_deref()) {
                    return;
                }
                if let Some(max) = p.sampling.max_per_interval.get(&r.level).copied() {
                    let interval = p.sampling.interval;
                    let now = RpcInstant::now();
                    if p.window_start
                        .is_none_or(|start| now.duration_since(start) >= interval)
                    {
                        p.window_start = Some(now);
                        p.samples.clear();
                    }
                    let count = p.samples.entry(r.level).or_default();
                    if *count >= max {
                        return;
                    }
                    *count += 1;
                }
            } else if !p.spans {
                return;
            }
            (p.outputs.clone(), p.enrichers.clone(), p.redactor.clone())
        };
        for e in enrichers {
            let extra = e.enrich(&r);
            for (k, v) in extra {
                r.data.entry(k).or_insert(v);
            }
        }
        if let Some(redactor) = redactor {
            redactor.redact_record(&mut r);
        }
        for o in outputs {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if o.scope_filter().is_none_or(|s| r.scope.starts_with(s)) {
                    o.write(&r);
                }
            }));
        }
        if let Some(s) = self.0.records.lock().unwrap().as_ref() {
            let _ = s.send(r);
        }
    }
}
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
        LogRecord {
            kind,
            scope: self.name.clone(),
            message,
            level,
            tag: self.tag.clone(),
            request_id: self.request.clone(),
            trace_id: self.trace.clone(),
            span_id,
            parent_span_id: parent,
            timestamp_micros: web_time::SystemTime::now()
                .duration_since(web_time::SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros() as u64,
            data: self.data.clone(),
            error: self.error.clone(),
            stack_trace: self.stack_trace.clone(),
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
        let state = self.controller.as_ref().and_then(|c| {
            let p = c.0.pipeline.read().unwrap();
            c.has_sinks(&p).then(|| (p.spans, p.ambient_parent.clone()))
        });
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
            scope.emit(
                RpcLogLevel::Info,
                name.clone(),
                LogRecordKind::SpanStart,
                Some(id.clone()),
                scope.parent.clone(),
            );
            handle.inner = Some((scope, name, id, RpcInstant::now()));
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
#[derive(Default)]
pub struct LogSpanHandle {
    inner: Option<(LogScope, String, String, RpcInstant)>,
    detached: Option<LogScope>,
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
                    duration_micros: start.elapsed().as_micros() as u64,
                },
                Some(id),
                scope.parent.clone(),
            );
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
