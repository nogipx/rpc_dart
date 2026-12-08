// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
#[cfg(feature = "log-redaction")]
use super::LogRedactor;
use super::{LogData, LogEnricher, LogOutput, LogRecord, LogRecordKind, LogScope, RpcLogLevel};
use crate::RpcInstant;
use crate::core::runtime;
use crate::core::runtime::SystemTime;
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::sync::broadcast;

type AmbientParent = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LogConfig {
    pub min_level: RpcLogLevel,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub scope_levels: BTreeMap<String, RpcLogLevel>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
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
    #[cfg(feature = "log-redaction")]
    redactor: Option<Arc<LogRedactor>>,
    sampling: SamplingConfig,
    samples: BTreeMap<RpcLogLevel, usize>,
    window_start: Option<RpcInstant>,
    ambient_parent: Option<AmbientParent>,
    spans: bool,
}
struct Logger {
    pipeline: RwLock<Pipeline>,
    records: Mutex<Option<broadcast::Sender<LogRecord>>>,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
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
        Self::with_clock(config, SystemTime::now)
    }
    pub fn with_clock(
        config: LogConfig,
        clock: impl Fn() -> SystemTime + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Logger {
            clock: Arc::new(clock),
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
    #[cfg(feature = "log-redaction")]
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
    pub fn has_sinks(&self) -> bool {
        self.sinks_present(&self.0.pipeline.read().unwrap())
    }
    pub fn spans_enabled(&self) -> bool {
        self.0.pipeline.read().unwrap().spans
    }
    pub fn set_min_level(&self, level: RpcLogLevel) {
        self.0.pipeline.write().unwrap().config.min_level = level;
    }
    fn sinks_present(&self, p: &Pipeline) -> bool {
        self.0
            .records
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| !p.outputs.is_empty() || r.receiver_count() > 0)
    }
    pub fn accepts(&self, level: RpcLogLevel, scope: &str, tag: Option<&str>) -> bool {
        let p = self.0.pipeline.read().unwrap();
        self.sinks_present(&p) && level >= p.config.threshold(scope, tag)
    }
    pub fn scope(&self, name: impl Into<String>) -> LogScope {
        LogScope::new(self.clone(), name.into())
    }

    pub(super) fn now(&self) -> SystemTime {
        (self.0.clock)()
    }

    pub(super) fn span_settings(&self) -> Option<(bool, Option<AmbientParent>)> {
        let pipeline = self.0.pipeline.read().unwrap();
        self.sinks_present(&pipeline)
            .then(|| (pipeline.spans, pipeline.ambient_parent.clone()))
    }
    pub fn dispose(&self) {
        let outputs = {
            let mut p = self.0.pipeline.write().unwrap();
            if self.0.records.lock().unwrap().take().is_none() {
                return;
            }
            p.enrichers.clear();
            std::mem::take(&mut p.outputs)
        };
        for output in outputs {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| output.dispose()));
        }
    }
    pub fn add(&self, mut r: LogRecord) {
        #[cfg(feature = "log-redaction")]
        let redactor;
        let enrichers = {
            let mut p = self.0.pipeline.write().unwrap();
            if !self.sinks_present(&p) {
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
            #[cfg(feature = "log-redaction")]
            {
                redactor = p.redactor.clone();
            }
            p.enrichers.clone()
        };
        let mut extra = LogData::new();
        for e in enrichers {
            extra.extend(e.enrich(&r));
        }
        if !matches!(r.kind, LogRecordKind::SpanStart) {
            r.data.extend(extra);
        }
        #[cfg(feature = "log-redaction")]
        if let Some(redactor) = redactor {
            redactor.redact_record(&mut r);
        }
        let outputs = self.0.pipeline.read().unwrap().outputs.clone();
        for o in outputs {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if o.scope_filter().is_none_or(|s| r.scope.starts_with(s)) {
                    if let Some(task) = o.write_async(&r) {
                        runtime::spawn(async move {
                            let _ = std::panic::AssertUnwindSafe(task).catch_unwind().await;
                        });
                    } else {
                        o.write(&r);
                    }
                }
            }));
        }
        if let Some(s) = self.0.records.lock().unwrap().as_ref() {
            let _ = s.send(r);
        }
    }
}
