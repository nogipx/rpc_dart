// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    RpcCallInfo, RpcContext, RpcInstant, RpcInterceptor, RpcInterceptorFuture, RpcNext, RpcPayload,
    RpcStream, RpcValue, Status,
};
use futures_util::Stream;
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RpcCallOutcome {
    Succeeded,
    Failed(Status),
    Cancelled,
}
impl RpcCallOutcome {
    fn from_error(error: &Status) -> Self {
        if error.code == 1 {
            Self::Cancelled
        } else {
            Self::Failed(error.clone())
        }
    }
}
pub trait RpcCallObserver: Send + Sync + 'static {
    type State: Send + 'static;
    fn observes(&self, _: &RpcCallInfo) -> bool {
        true
    }
    fn on_call_start(&self, call: &RpcCallInfo) -> Self::State;
    fn context_for(&self, _: &Self::State, ctx: RpcContext) -> RpcContext {
        ctx
    }
    fn run_call(
        &self,
        _: &Self::State,
        call: crate::RpcInterceptorFuture,
    ) -> crate::RpcInterceptorFuture {
        call
    }
    fn on_response_message(&self, _: &mut Self::State) {}
    fn on_response_error(&self, _: &mut Self::State, _: &Status) {}
    fn on_call_end(&self, state: Self::State, outcome: RpcCallOutcome, duration: Duration);
}
pub struct RpcCallObserverInterceptor<O: RpcCallObserver>(pub Arc<O>);
struct Observation<O: RpcCallObserver> {
    observer: Arc<O>,
    state: Option<O::State>,
    start: RpcInstant,
    last_error: Option<RpcCallOutcome>,
}
impl<O: RpcCallObserver> Observation<O> {
    fn message(&mut self) {
        if let Some(s) = &mut self.state {
            self.observer.on_response_message(s);
        }
    }
    fn end(&mut self, outcome: RpcCallOutcome) {
        if let Some(s) = self.state.take() {
            self.observer.on_call_end(
                s,
                self.last_error.take().unwrap_or(outcome),
                self.start.elapsed(),
            );
        }
    }
    fn stream_error(&mut self, e: &Status) {
        if let Some(s) = &mut self.state {
            self.observer.on_response_error(s, e);
            self.last_error = Some(RpcCallOutcome::from_error(e));
        }
    }
}
impl<O: RpcCallObserver> Drop for Observation<O> {
    fn drop(&mut self) {
        self.end(RpcCallOutcome::Cancelled);
    }
}
struct Observed<O: RpcCallObserver> {
    source: RpcStream<RpcValue>,
    observation: Observation<O>,
}
impl<O: RpcCallObserver> Unpin for Observed<O> {}
impl<O: RpcCallObserver> Stream for Observed<O> {
    type Item = Result<RpcValue, Status>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = self.source.as_mut().poll_next(cx);
        match &next {
            Poll::Ready(Some(Ok(_))) => self.observation.message(),
            Poll::Ready(Some(Err(e))) => self.observation.stream_error(e),
            Poll::Ready(None) => self.observation.end(RpcCallOutcome::Succeeded),
            Poll::Pending => {}
        }
        next
    }
}
impl<O: RpcCallObserver> RpcInterceptor for RpcCallObserverInterceptor<O> {
    fn intercept(
        &self,
        mut info: RpcCallInfo,
        input: RpcPayload,
        next: RpcNext,
    ) -> RpcInterceptorFuture {
        if !self.0.observes(&info) {
            return next(info, input);
        }
        let observer = self.0.clone();
        let state = observer.on_call_start(&info);
        info.context = observer.context_for(&state, info.context);
        let future = observer.run_call(&state, Box::pin(async move { next(info, input).await }));
        let mut observation = Observation {
            observer,
            state: Some(state),
            start: RpcInstant::now(),
            last_error: None,
        };
        Box::pin(async move {
            match future.await {
                Ok(RpcPayload::One(b)) => {
                    observation.end(RpcCallOutcome::Succeeded);
                    Ok(RpcPayload::One(b))
                }
                Ok(RpcPayload::Stream(source)) => Ok(RpcPayload::Stream(Box::pin(Observed {
                    source,
                    observation,
                }))),
                Err(e) => {
                    observation.end(RpcCallOutcome::from_error(&e));
                    Err(e)
                }
            }
        })
    }
}
