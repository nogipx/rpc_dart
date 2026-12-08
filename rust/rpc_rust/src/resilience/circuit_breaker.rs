// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::{
    RpcCallInfo, RpcCallObserver, RpcCallObserverInterceptor, RpcCallOutcome, RpcInstant,
    RpcInterceptor, RpcInterceptorFuture, RpcNext, RpcPayload, RpcRetryPredicate, Status,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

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
            runtime::spawn(async move {
                runtime::sleep(timeout).await;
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
