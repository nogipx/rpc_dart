// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::{
    Bidirectional, ClientStreaming, RpcCallDirection, RpcCallInfo, RpcCallScope,
    RpcCancellationToken, RpcContext, RpcDrainHandle, RpcInterceptors, RpcMethod, RpcMethodType,
    RpcPayload, RpcResponderEndpoint, RpcSecurityPolicy, RpcStream, RpcValue, ServerStreaming,
    Status, Unary,
};
use futures_util::{FutureExt, Stream, StreamExt, stream};
use std::{
    panic::AssertUnwindSafe,
    sync::{Arc, Weak},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RpcDataTransferMode {
    #[default]
    Auto,
    Codec,
    ZeroCopy,
}
struct Side {
    responder: Arc<RpcResponderEndpoint>,
    interceptors: RpcInterceptors,
    closed: RpcCancellationToken,
}
impl Drop for Side {
    fn drop(&mut self) {
        self.closed.cancel("In-memory endpoint closed");
    }
}
struct LocalCall {
    child: RpcCancellationToken,
    context: RpcContext,
    caller: RpcCancellationToken,
    peer: RpcCancellationToken,
    drain: RpcDrainHandle,
    _active: crate::contracts::call_scope::Active,
    _cleanup: crate::contracts::call_scope::Cleanup,
}
impl LocalCall {
    async fn interrupted(&self) -> Status {
        let deadline = async {
            if let Some(duration) = self.context.remaining_time() {
                runtime::sleep(duration).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = self.caller.cancelled() => Status::closed(),
            _ = self.peer.cancelled() => Status::closed(),
            s = self.context.cancelled() => s,
            s = self.child.cancelled() => s,
            _ = deadline => Status::new(4,"RPC deadline exceeded"),
            _ = self.drain.stopped() => Status::new(1,"Endpoint drain timed out"),
        }
    }
}
impl Drop for LocalCall {
    fn drop(&mut self) {
        self.child.cancel("Call completed");
    }
}
/// A bidirectional in-process pair. Auto transfers owned Rust values directly.
/// Codec mode exercises the service's wire representation with the same handlers.
#[derive(Clone)]
pub struct RpcInMemoryPeer {
    side: Arc<Side>,
    peer: Weak<Side>,
    policy: RpcSecurityPolicy,
    pub mode: RpcDataTransferMode,
}
impl RpcInMemoryPeer {
    pub fn pair(
        first: RpcResponderEndpoint,
        second: RpcResponderEndpoint,
        policy: RpcSecurityPolicy,
    ) -> Result<(Self, Self), Status> {
        policy.validate()?;
        let side = |r| {
            Arc::new(Side {
                responder: Arc::new(r),
                interceptors: Default::default(),
                closed: Default::default(),
            })
        };
        let a = side(first);
        let b = side(second);
        Ok((
            Self {
                side: a.clone(),
                peer: Arc::downgrade(&b),
                policy: policy.clone(),
                mode: Default::default(),
            },
            Self {
                side: b,
                peer: Arc::downgrade(&a),
                policy,
                mode: Default::default(),
            },
        ))
    }
    pub fn close(&self) {
        self.side.closed.cancel("In-memory endpoint closed");
    }
    pub fn interceptors(&self) -> &RpcInterceptors {
        &self.side.interceptors
    }
    pub fn drain_handle(&self) -> RpcDrainHandle {
        self.side.responder.drain_handle()
    }
    fn direct(&self) -> bool {
        self.mode != RpcDataTransferMode::Codec
    }
    async fn call(
        &self,
        path: &str,
        kind: RpcMethodType,
        context: RpcContext,
        input: RpcPayload,
    ) -> Result<RpcPayload, Status> {
        let info = RpcCallInfo {
            path: path.into(),
            direction: RpcCallDirection::Outbound,
            method_type: kind,
            context,
        };
        let endpoint = self.clone();
        let next = Arc::new(move |info, input| {
            let endpoint = endpoint.clone();
            async move { endpoint.deliver(info, input).await }.boxed()
        });
        self.interceptors().run(info, input, next).await
    }
    async fn deliver(
        &self,
        mut info: RpcCallInfo,
        input: RpcPayload,
    ) -> Result<RpcPayload, Status> {
        let (responder, closed) = self
            .peer
            .upgrade()
            .map(|p| (p.responder.clone(), p.closed.clone()))
            .ok_or_else(Status::closed)?;
        if self.side.closed.is_cancelled() || closed.is_cancelled() {
            return Err(Status::closed());
        }
        let mut headers = info.context.outgoing_metadata()?;
        headers.path = Some(info.path.clone());
        self.policy.validate_metadata(&headers)?;
        let drain = responder.drain_handle();
        let limit = self
            .policy
            .max_concurrent_handlers
            .unwrap_or(usize::MAX)
            .min(self.policy.max_active_streams);
        let active = drain.admit_limited(limit)?;
        let caller_context = info.context;
        let child = RpcCancellationToken::new();
        info.context = RpcContext::from_metadata(&headers, child.clone());
        info.direction = RpcCallDirection::Inbound;
        info.context.direct = self.direct();
        let scope =
            RpcCallScope::from_context(&info.context, RpcCallScope::DEFAULT_DISPOSER_TIMEOUT);
        info.context.call_scope = Some(scope.clone());
        let call = LocalCall {
            context: caller_context,
            caller: self.side.closed.clone(),
            peer: closed,
            child,
            drain,
            _active: active,
            _cleanup: crate::contracts::call_scope::Cleanup(scope),
        };
        let run = AssertUnwindSafe(responder.dispatch(info, input, self.policy.max_decoded_items))
            .catch_unwind();
        let response = tokio::select! {
            biased;
            error = call.interrupted() => {call.child.cancel_with(error.clone()); return Err(error);}
            result = run => result.map_err(|_|Status::new(13,"Internal server error"))??,
        };
        match response {
            RpcPayload::One(value) => Ok(RpcPayload::One(value)),
            RpcPayload::Stream(source) => {
                let output = stream::try_unfold((source, call), |(mut source, call)| async move {
                    let item = tokio::select! {
                        biased;
                        error = call.interrupted() => {call.child.cancel_with(error.clone()); return Err(error);}
                        result = AssertUnwindSafe(source.next()).catch_unwind() => result.map_err(|_|Status::new(13,"Internal server error"))?.transpose()?,
                    };
                    Ok(item.map(|v| (v, (source, call))))
                });
                Ok(RpcPayload::Stream(Box::pin(output)))
            }
        }
    }
    /// Move the request. A non-cloneable request is delivered exactly once.
    pub async fn call_unary<Q: Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, Unary, impl AsRef<str> + Send + Sync>,
        request: Q,
        ctx: RpcContext,
    ) -> Result<R, Status> {
        let input = RpcValue::reply(request, m.request, self.direct())?;
        self.call(
            m.path.as_ref(),
            RpcMethodType::Unary,
            ctx,
            RpcPayload::One(input),
        )
        .await?
        .into_one()
        .await?
        .into_typed(m.response, self.policy.max_decoded_items)
    }
    /// Allows retry middleware to duplicate a local request when replaying it.
    pub async fn call_unary_replayable<Q: Clone + Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, Unary, impl AsRef<str> + Send + Sync>,
        request: Q,
        ctx: RpcContext,
    ) -> Result<R, Status> {
        let input = if self.direct() {
            RpcValue::replayable(request)
        } else {
            RpcValue::reply(request, m.request, false)?
        };
        self.call(
            m.path.as_ref(),
            RpcMethodType::Unary,
            ctx,
            RpcPayload::One(input),
        )
        .await?
        .into_one()
        .await?
        .into_typed(m.response, self.policy.max_decoded_items)
    }
    pub async fn call_server_stream<Q: Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, ServerStreaming, impl AsRef<str> + Send + Sync>,
        request: Q,
        ctx: RpcContext,
    ) -> Result<RpcStream<R>, Status> {
        let input = RpcValue::reply(request, m.request, self.direct())?;
        let output = self
            .call(
                m.path.as_ref(),
                RpcMethodType::ServerStreaming,
                ctx,
                RpcPayload::One(input),
            )
            .await?;
        Ok(crate::rpc::streams::decoded(
            output.into_stream(),
            m.response,
            self.policy.max_decoded_items,
        ))
    }
    pub async fn call_client_stream<Q: Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, ClientStreaming, impl AsRef<str> + Send + Sync>,
        requests: impl Stream<Item = Q> + Send + 'static,
        ctx: RpcContext,
    ) -> Result<R, Status> {
        let direct = self.direct();
        let input = RpcPayload::Stream(Box::pin(
            requests.map(move |q| RpcValue::reply(q, m.request, direct)),
        ));
        self.call(m.path.as_ref(), RpcMethodType::ClientStreaming, ctx, input)
            .await?
            .into_one()
            .await?
            .into_typed(m.response, self.policy.max_decoded_items)
    }
    pub async fn call_bidirectional_stream<Q: Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, Bidirectional, impl AsRef<str> + Send + Sync>,
        requests: impl Stream<Item = Q> + Send + 'static,
        ctx: RpcContext,
    ) -> Result<RpcStream<R>, Status> {
        let direct = self.direct();
        let input = RpcPayload::Stream(Box::pin(
            requests.map(move |q| RpcValue::reply(q, m.request, direct)),
        ));
        let output = self
            .call(m.path.as_ref(), RpcMethodType::Bidirectional, ctx, input)
            .await?;
        Ok(crate::rpc::streams::decoded(
            output.into_stream(),
            m.response,
            self.policy.max_decoded_items,
        ))
    }
}
