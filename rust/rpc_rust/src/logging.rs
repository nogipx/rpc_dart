// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::RpcInstant;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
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
#[serde(rename_all = "camelCase")]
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
#[serde(rename_all = "camelCase")]
pub struct LogRecord {
    #[serde(flatten)]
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
}
#[derive(Clone, Default)]
pub struct SamplingConfig {
    pub interval: Duration,
    pub max_per_interval: BTreeMap<RpcLogLevel, usize>,
}
#[derive(Default)]
struct Pipeline {
    config: LogConfig,
    outputs: Vec<Arc<dyn LogOutput>>,
    enrichers: Vec<Arc<dyn LogEnricher>>,
    redactor: Option<Arc<LogRedactor>>,
    sampling: SamplingConfig,
    samples: BTreeMap<RpcLogLevel, (RpcInstant, usize)>,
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
    pub fn set_spans_enabled(&self, v: bool) {
        self.0.pipeline.write().unwrap().spans = v;
    }
    pub fn set_sampling(&self, s: SamplingConfig) {
        let mut p = self.0.pipeline.write().unwrap();
        p.sampling = s;
        p.samples.clear();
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
                    let bucket = p.samples.entry(r.level).or_insert((now, 0));
                    if now.duration_since(bucket.0) >= interval {
                        *bucket = (now, 0);
                    }
                    if bucket.1 >= max {
                        return;
                    }
                    bucket.1 += 1;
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
            redactor.redact(&mut r.data);
            r.message = redactor.redact_string(&r.message);
        }
        for o in outputs {
            if o.scope_filter().is_none_or(|s| r.scope.starts_with(s)) {
                o.write(&r);
            }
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
    fn emit(
        &self,
        level: RpcLogLevel,
        message: String,
        kind: LogRecordKind,
        span_id: Option<String>,
        parent: Option<String>,
    ) {
        if let Some(c) = &self.controller {
            c.add(LogRecord {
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
            });
        }
    }
    pub fn start_span(&self, name: impl Into<String>) -> LogSpanHandle {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let active = self.controller.as_ref().is_some_and(|c| {
            let p = c.0.pipeline.read().unwrap();
            p.spans && c.has_sinks(&p)
        });
        let inner = active.then(|| {
            let name = name.into();
            let id = format!("{:016x}", NEXT.fetch_add(1, Ordering::Relaxed));
            self.emit(
                RpcLogLevel::Info,
                name.clone(),
                LogRecordKind::SpanStart,
                Some(id.clone()),
                self.parent.clone(),
            );
            (self.clone(), name, id, RpcInstant::now())
        });
        LogSpanHandle { inner }
    }
}
pub struct LogSpanHandle {
    inner: Option<(LogScope, String, String, RpcInstant)>,
}
impl LogSpanHandle {
    pub fn scope(&self) -> LogScope {
        self.inner
            .as_ref()
            .map(|(scope, _, id, _)| LogScope {
                parent: Some(id.clone()),
                ..scope.clone()
            })
            .unwrap_or_default()
    }
    pub fn add_data(&mut self, data: LogData) {
        if let Some((scope, ..)) = &mut self.inner {
            scope.data.extend(data);
        }
    }
    pub fn end(&mut self, status: LogSpanStatus) {
        if let Some((scope, name, id, start)) = self.inner.take() {
            scope.emit(
                RpcLogLevel::Info,
                name,
                LogRecordKind::Span {
                    status,
                    duration_micros: start.elapsed().as_micros() as u64,
                },
                Some(id),
                scope.parent.clone(),
            );
        }
    }
}
impl Drop for LogSpanHandle {
    fn drop(&mut self) {
        self.end(LogSpanStatus::Ok);
    }
}
