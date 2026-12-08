// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    RpcCallInfo, RpcErrorDetail, RpcInstant, RpcInterceptor, RpcInterceptorFuture, RpcMethodType,
    RpcNext, RpcPayload, RpcRetryInfo, Status,
};
use futures_util::StreamExt;
use futures_util::stream;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Copy)]
pub enum RpcRateLimit {
    SlidingWindow {
        max: u32,
        window: Duration,
    },
    TokenBucket {
        max: u32,
        window: Duration,
        burst: u32,
    },
}
impl RpcRateLimit {
    fn validate(self) -> Result<(), Status> {
        let valid = match self {
            Self::SlidingWindow { max, window } => max > 0 && !window.is_zero(),
            Self::TokenBucket { max, window, burst } => max > 0 && burst > 0 && !window.is_zero(),
        };
        if valid {
            Ok(())
        } else {
            Err(Status::new(3, "Rate limit and window must be positive"))
        }
    }
}
#[derive(Clone)]
struct Counter {
    start: RpcInstant,
    previous: u32,
    current: u32,
    tokens: f64,
}
impl Counter {
    fn new(now: RpcInstant, spec: RpcRateLimit) -> Self {
        Self {
            start: now,
            previous: 0,
            current: 0,
            tokens: match spec {
                RpcRateLimit::TokenBucket { burst, .. } => burst.into(),
                _ => 0.,
            },
        }
    }
    fn charge(&mut self, now: RpcInstant, spec: RpcRateLimit) -> Result<(), Status> {
        let elapsed = now.saturating_duration_since(self.start);
        let delay = match spec {
            RpcRateLimit::SlidingWindow { max, window } => {
                let periods = elapsed.as_nanos() / window.as_nanos();
                let within =
                    (elapsed.as_nanos() % window.as_nanos()) as f64 / window.as_nanos() as f64;
                if periods > 0 {
                    self.previous = if periods == 1 { self.current } else { 0 };
                    self.current = 0;
                    self.start = now - window.mul_f64(within);
                }
                if self
                    .current
                    .saturating_add(((1. - within) * f64::from(self.previous)).floor() as u32)
                    < max
                {
                    self.current += 1;
                    return Ok(());
                }
                let ratio = if self.current >= max {
                    1. - within + (1. - f64::from(max) / f64::from(self.current))
                } else {
                    1. - f64::from(max - self.current) / f64::from(self.previous) - within
                };
                window.mul_f64(ratio.clamp(0., 1.))
            }
            RpcRateLimit::TokenBucket { max, window, burst } => {
                self.tokens = (self.tokens
                    + elapsed.as_secs_f64() * f64::from(max) / window.as_secs_f64())
                .min(burst.into());
                self.start = now;
                if self.tokens >= 1. {
                    self.tokens -= 1.;
                    return Ok(());
                }
                window.mul_f64((1. - self.tokens) / f64::from(max))
            }
        };
        let retry = delay.saturating_add(Duration::from_micros(1));
        Err(Status::new(8, "Rate limit exceeded")
            .with_details(vec![RpcErrorDetail::RetryInfo(RpcRetryInfo::from(retry))]))
    }
}
pub type RpcRateKey = Arc<dyn Fn(&RpcCallInfo) -> Option<String> + Send + Sync>;
pub struct RpcRateLimitOptions {
    pub global: Option<RpcRateLimit>,
    pub per_service: HashMap<String, RpcRateLimit>,
    pub per_method: HashMap<String, RpcRateLimit>,
    pub per_key_fallback: Option<RpcRateLimit>,
    pub key_extractor: Option<RpcRateKey>,
    pub max_tracked_keys: usize,
    pub cleanup_interval: Duration,
    pub meter_server_stream_messages: bool,
    pub clock: Arc<dyn Fn() -> RpcInstant + Send + Sync>,
}
impl Default for RpcRateLimitOptions {
    fn default() -> Self {
        Self {
            global: None,
            per_service: Default::default(),
            per_method: Default::default(),
            per_key_fallback: None,
            key_extractor: None,
            max_tracked_keys: 100_000,
            cleanup_interval: Duration::from_secs(300),
            meter_server_stream_messages: false,
            clock: Arc::new(RpcInstant::now),
        }
    }
}
type SlotKey = (Option<String>, String);
#[derive(Default)]
struct Limits {
    disposed: bool,
    global: Option<Counter>,
    slots: HashMap<SlotKey, (Counter, RpcInstant)>,
    ages: BTreeSet<(RpcInstant, SlotKey)>,
}
#[derive(Clone)]
pub struct RpcRateLimitInterceptor {
    options: Arc<RpcRateLimitOptions>,
    limits: Arc<Mutex<Limits>>,
}
impl RpcRateLimitInterceptor {
    pub fn new(options: RpcRateLimitOptions) -> Result<Self, Status> {
        if options.max_tracked_keys == 0 {
            return Err(Status::new(3, "max_tracked_keys must be positive"));
        }
        for spec in options
            .global
            .iter()
            .chain(options.per_service.values())
            .chain(options.per_method.values())
            .chain(options.per_key_fallback.iter())
        {
            spec.validate()?;
        }
        let global = options.global.map(|s| Counter::new((options.clock)(), s));
        Ok(Self {
            options: Arc::new(options),
            limits: Arc::new(Mutex::new(Limits {
                global,
                ..Default::default()
            })),
        })
    }
    pub fn dispose(&self) {
        *self.limits.lock().unwrap() = Limits {
            disposed: true,
            ..Default::default()
        };
    }
    fn charge(&self, call: &RpcCallInfo) -> Result<(), Status> {
        let user = self.options.key_extractor.as_ref().and_then(|f| f(call));
        let method = format!("{}.{}", call.service_name(), call.method_name());
        let slot = self
            .options
            .per_method
            .get(&method)
            .map(|s| (method.clone(), *s))
            .or_else(|| {
                self.options
                    .per_service
                    .get(call.service_name())
                    .map(|s| (call.service_name().into(), *s))
            })
            .or_else(|| {
                user.as_ref()
                    .and(self.options.per_key_fallback)
                    .map(|s| (method, s))
            });
        let now = (self.options.clock)();
        let mut state = self.limits.lock().unwrap();
        if state.disposed {
            return Ok(());
        }
        // Preview the specific charge. Commit it only after the global counter also admits.
        let mut pending = None;
        if (self.options.key_extractor.is_none() || user.is_some())
            && let Some((name, spec)) = slot
        {
            let key = (user, name);
            let mut counter = state
                .slots
                .get(&key)
                .map(|e| e.0.clone())
                .unwrap_or_else(|| Counter::new(now, spec));
            counter.charge(now, spec)?;
            pending = Some((key, counter));
        }
        if let (Some(c), Some(spec)) = (&mut state.global, self.options.global) {
            c.charge(now, spec)?;
        }
        if let Some((key, counter)) = pending {
            if let Some((_, old)) = state.slots.insert(key.clone(), (counter, now)) {
                state.ages.remove(&(old, key.clone()));
            }
            if key.0.is_some() {
                state.ages.insert((now, key));
                while let Some((old, _)) = state.ages.first() {
                    if state.ages.len() <= self.options.max_tracked_keys
                        && now.saturating_duration_since(*old) <= self.options.cleanup_interval
                    {
                        break;
                    }
                    if let Some((_, key)) = state.ages.pop_first() {
                        state.slots.remove(&key);
                    }
                }
            }
        }
        Ok(())
    }
    fn meter(&self, input: RpcPayload, call: RpcCallInfo) -> RpcPayload {
        let limit = self.clone();
        let source = stream::try_unfold(
            (input.into_stream(), true, call, limit),
            |(mut source, prepaid, call, limit)| async move {
                match source.next().await.transpose()? {
                    Some(b) => {
                        if !prepaid {
                            limit.charge(&call)?;
                        }
                        Ok(Some((b, (source, false, call, limit))))
                    }
                    None => Ok(None),
                }
            },
        );
        RpcPayload::Stream(Box::pin(source))
    }
}
impl RpcInterceptor for RpcRateLimitInterceptor {
    fn intercept(
        &self,
        call: RpcCallInfo,
        input: RpcPayload,
        next: RpcNext,
    ) -> RpcInterceptorFuture {
        if let Err(e) = self.charge(&call) {
            return Box::pin(async move { Err(e) });
        }
        let input = if call.method_type.streams_requests() {
            self.meter(input, call.clone())
        } else {
            input
        };
        if call.method_type == RpcMethodType::ServerStreaming
            && self.options.meter_server_stream_messages
        {
            let limit = self.clone();
            Box::pin(async move { Ok(limit.meter(next(call.clone(), input).await?, call)) })
        } else {
            next(call, input)
        }
    }
}
