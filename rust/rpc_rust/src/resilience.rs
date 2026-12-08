// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    RpcCallDirection, RpcCallInfo, RpcCallObserver, RpcCallObserverInterceptor, RpcCallOutcome,
    RpcInstant, RpcInterceptor, RpcInterceptorFuture, RpcMethodType, RpcNext, RpcPayload, Status,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

pub trait RpcBackoffPolicy: Send + Sync {
    fn delay_for(&self, attempt: u32) -> Duration;
}
pub struct RpcFixedBackoff(pub Duration);
impl RpcBackoffPolicy for RpcFixedBackoff {
    fn delay_for(&self, _: u32) -> Duration {
        self.0
    }
}
pub struct RpcExponentialBackoff {
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub jitter: bool,
}
impl Default for RpcExponentialBackoff {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(60),
            jitter: true,
        }
    }
}
impl RpcBackoffPolicy for RpcExponentialBackoff {
    fn delay_for(&self, attempt: u32) -> Duration {
        let capped = self
            .base_delay
            .saturating_mul(1 << attempt.min(30))
            .min(self.max_delay);
        if self.jitter {
            capped.mul_f64(fastrand::f64())
        } else {
            capped
        }
    }
}
pub type RpcRetryPredicate = Arc<dyn Fn(&Status) -> bool + Send + Sync>;
pub struct RpcRetryInterceptor {
    pub max_attempts: std::num::NonZeroU32,
    pub backoff: Arc<dyn RpcBackoffPolicy>,
    pub retry_on: RpcRetryPredicate,
}
impl Default for RpcRetryInterceptor {
    fn default() -> Self {
        Self {
            max_attempts: 3.try_into().unwrap(),
            backoff: Arc::new(RpcExponentialBackoff {
                base_delay: Duration::from_millis(200),
                max_delay: Duration::from_secs(5),
                jitter: true,
            }),
            retry_on: Arc::new(|e| e.code == 14 || e.is_pushback()),
        }
    }
}
impl RpcInterceptor for RpcRetryInterceptor {
    fn intercept(
        &self,
        call: RpcCallInfo,
        input: RpcPayload,
        next: RpcNext,
    ) -> RpcInterceptorFuture {
        if call.method_type != RpcMethodType::Unary || call.direction != RpcCallDirection::Outbound
        {
            return next(call, input);
        }
        let max = self.max_attempts.get();
        let backoff = self.backoff.clone();
        let retry_on = self.retry_on.clone();
        Box::pin(async move {
            let mut request = input.into_one().await?;
            for attempt in 0..max {
                let retry = if attempt + 1 < max {
                    request.try_clone()
                } else {
                    None
                };
                let result = next(call.clone(), RpcPayload::One(request)).await;
                let err = match result {
                    Ok(value) => return Ok(value),
                    Err(e) => e,
                };
                let Some(next_request) = retry.filter(|_| retry_on(&err)) else {
                    return Err(err);
                };
                request = next_request;
                let delay = err
                    .retry_info()
                    .filter(|d| d.delay_micros > 0)
                    .map(|d| Duration::from_micros(d.delay_micros as u64))
                    .unwrap_or_else(|| backoff.delay_for(attempt));
                if call.context.remaining_time().is_some_and(|t| t <= delay) {
                    return Err(err);
                }
                tokio::select! { _=crate::runtime::sleep(delay)=>{}, e=call.context.cancelled()=>return Err(e) }
                if err.code == 14
                    && let Some(connection) = &call.context.reconnect
                {
                    let deadline = async {
                        if let Some(duration) = call.context.remaining_time() {
                            crate::runtime::sleep(duration).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    };
                    tokio::select! {
                        _=connection.await_reconnect()=>{},
                        e=call.context.cancelled()=>return Err(e),
                        _=deadline=>return Err(Status::new(4,"RPC deadline exceeded")),
                    }
                }
            }
            unreachable!("at least one attempt")
        })
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RpcCircuitBreakerState {
    Closed,
    Open,
    HalfOpen,
}
struct Circuit {
    state: RpcCircuitBreakerState,
    failures: u32,
    generation: u64,
    next_probe: Option<RpcInstant>,
    probe: bool,
}
impl Default for Circuit {
    fn default() -> Self {
        Self {
            state: RpcCircuitBreakerState::Closed,
            failures: 0,
            generation: 0,
            next_probe: None,
            probe: false,
        }
    }
}
#[derive(Clone)]
pub struct RpcCircuitBreakerInterceptor {
    circuit: Arc<Mutex<Circuit>>,
    pub failure_threshold: u32,
    pub reset_timeout: Duration,
    pub probe_abandon_timeout: Duration,
    pub failure_on: RpcRetryPredicate,
}
impl Default for RpcCircuitBreakerInterceptor {
    fn default() -> Self {
        Self {
            circuit: Default::default(),
            failure_threshold: 5,
            reset_timeout: Duration::from_secs(30),
            probe_abandon_timeout: Duration::from_secs(30),
            failure_on: Arc::new(|s| matches!(s.code, 2 | 4 | 13 | 14) || s.is_pushback()),
        }
    }
}
impl RpcCircuitBreakerInterceptor {
    pub fn new(failure_threshold: u32, reset_timeout: Duration) -> Self {
        Self {
            failure_threshold,
            reset_timeout,
            ..Self::default()
        }
    }
    pub fn state(&self) -> RpcCircuitBreakerState {
        self.circuit.lock().unwrap().state
    }
    pub fn failure_count(&self) -> u32 {
        self.circuit.lock().unwrap().failures
    }
    pub fn reset(&self) {
        let mut c = self.circuit.lock().unwrap();
        *c = Circuit {
            generation: c.generation.wrapping_add(1),
            ..Default::default()
        };
    }
    fn admit(&self) -> Result<Admission, Status> {
        let mut c = self.circuit.lock().unwrap();
        if c.state == RpcCircuitBreakerState::Open {
            if c.next_probe.is_some_and(|t| t > RpcInstant::now()) {
                return Err(Status::new(14, "Circuit breaker is open"));
            }
            c.state = RpcCircuitBreakerState::HalfOpen;
        }
        let probe = c.state == RpcCircuitBreakerState::HalfOpen;
        if probe {
            if c.probe {
                return Err(Status::new(14, "Circuit breaker probe in flight"));
            }
            c.probe = true;
            c.generation = c.generation.wrapping_add(1);
        }
        Ok(Admission {
            generation: c.generation,
            probe,
        })
    }
    fn resolve(&self, a: Admission, outcome: RpcCallOutcome) {
        let counts = matches!(&outcome,RpcCallOutcome::Failed(err) if (self.failure_on)(err));
        let mut c = self.circuit.lock().unwrap();
        if a.generation != c.generation {
            return;
        }
        if a.probe {
            c.probe = false;
        }
        if counts {
            c.failures = c.failures.saturating_add(1);
            if a.probe || c.failures >= self.failure_threshold {
                c.state = RpcCircuitBreakerState::Open;
                c.next_probe = RpcInstant::now().checked_add(self.reset_timeout);
                c.generation = c.generation.wrapping_add(1);
            }
        } else if matches!(outcome, RpcCallOutcome::Succeeded) {
            c.state = RpcCircuitBreakerState::Closed;
            c.failures = 0;
        }
    }
}
#[derive(Clone, Copy)]
struct Admission {
    generation: u64,
    probe: bool,
}
struct CircuitObserver {
    breaker: RpcCircuitBreakerInterceptor,
    admission: Admission,
}
impl RpcCallObserver for CircuitObserver {
    type State = Admission;
    fn on_call_start(&self, _: &RpcCallInfo) -> Admission {
        self.admission
    }
    fn on_response_message(&self, state: &mut Admission) {
        if state.probe {
            self.breaker.resolve(*state, RpcCallOutcome::Succeeded);
            state.probe = false;
        }
    }
    fn on_call_end(&self, state: Admission, outcome: RpcCallOutcome, _: Duration) {
        self.breaker.resolve(state, outcome);
    }
}
impl RpcInterceptor for RpcCircuitBreakerInterceptor {
    fn intercept(
        &self,
        call: RpcCallInfo,
        input: RpcPayload,
        next: RpcNext,
    ) -> RpcInterceptorFuture {
        let admission = match self.admit() {
            Ok(a) => a,
            Err(e) => return Box::pin(async { Err(e) }),
        };
        if admission.probe && call.method_type.streams_responses() {
            let circuit = Arc::downgrade(&self.circuit);
            let timeout = self.probe_abandon_timeout;
            crate::runtime::spawn(async move {
                crate::runtime::sleep(timeout).await;
                if let Some(circuit) = circuit.upgrade() {
                    let mut c = circuit.lock().unwrap();
                    if c.generation == admission.generation && c.probe {
                        c.generation = c.generation.wrapping_add(1);
                        c.probe = false;
                    }
                }
            });
        }
        RpcCallObserverInterceptor(Arc::new(CircuitObserver {
            breaker: self.clone(),
            admission,
        }))
        .intercept(call, input, next)
    }
}
