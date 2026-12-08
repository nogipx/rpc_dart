// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Bytes, RpcCallInfo, RpcContext, RpcInstant, RpcInterceptor, RpcInterceptorFuture, RpcNext,
    RpcPayload, RpcStream, Status,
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
pub trait RpcCallObserver: Send + Sync + 'static {
    type State: Send + 'static;
    fn observes(&self, _: &RpcCallInfo) -> bool {
        true
    }
    fn on_call_start(&self, call: &RpcCallInfo) -> Self::State;
    fn context_for(&self, _: &Self::State, ctx: RpcContext) -> RpcContext {
        ctx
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
}
impl<O: RpcCallObserver> Observation<O> {
    fn message(&mut self) {
        if let Some(s) = &mut self.state {
            self.observer.on_response_message(s);
        }
    }
    fn end(&mut self, outcome: RpcCallOutcome) {
        if let Some(mut s) = self.state.take() {
            if let RpcCallOutcome::Failed(err) = &outcome {
                self.observer.on_response_error(&mut s, err);
            }
            self.observer.on_call_end(s, outcome, self.start.elapsed());
        }
    }
}
impl<O: RpcCallObserver> Drop for Observation<O> {
    fn drop(&mut self) {
        self.end(RpcCallOutcome::Cancelled);
    }
}
struct Observed<O: RpcCallObserver> {
    source: RpcStream<Bytes>,
    observation: Observation<O>,
}
impl<O: RpcCallObserver> Unpin for Observed<O> {}
impl<O: RpcCallObserver> Stream for Observed<O> {
    type Item = Result<Bytes, Status>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = self.source.as_mut().poll_next(cx);
        match &next {
            Poll::Ready(Some(Ok(_))) => self.observation.message(),
            Poll::Ready(Some(Err(e))) => self.observation.end(RpcCallOutcome::Failed(e.clone())),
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
        let mut observation = Observation {
            observer,
            state: Some(state),
            start: RpcInstant::now(),
        };
        Box::pin(async move {
            match next(info, input).await {
                Ok(RpcPayload::One(b)) => {
                    observation.message();
                    observation.end(RpcCallOutcome::Succeeded);
                    Ok(RpcPayload::One(b))
                }
                Ok(RpcPayload::Stream(source)) => Ok(RpcPayload::Stream(Box::pin(Observed {
                    source,
                    observation,
                }))),
                Err(e) => {
                    observation.end(RpcCallOutcome::Failed(e.clone()));
                    Err(e)
                }
            }
        })
    }
}
