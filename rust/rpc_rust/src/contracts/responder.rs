// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Bidirectional, ClientStreaming, RpcCodec, RpcContext, RpcInterceptorFuture, RpcMethod,
    RpcMethodType, RpcPayload, RpcStream, RpcValue, ServerStreaming, Status, Unary,
    rpc::streams::decoded,
};
use futures_util::{FutureExt, Stream, StreamExt};
use std::{collections::HashMap, future::Future, sync::Arc};

type Handler = Arc<dyn Fn(RpcPayload, RpcContext, usize) -> RpcInterceptorFuture + Send + Sync>;
#[derive(Clone)]
pub(crate) struct Method {
    pub(crate) kind: RpcMethodType,
    pub(crate) invoke: Handler,
}
#[derive(Clone, Default)]
pub struct RpcResponderContract {
    pub(crate) service_name: Option<String>,
    pub(crate) methods: HashMap<String, Method>,
}
impl RpcResponderContract {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn named(service: impl Into<String>) -> Result<Self, Status> {
        let service = crate::RpcService::new(service).map_err(|e| Status::new(13, e.message))?;
        Ok(Self {
            service_name: Some(service.name),
            methods: Default::default(),
        })
    }
    pub fn service_name(&self) -> Option<&str> {
        self.service_name.as_deref()
    }
    fn register(&mut self, path: &str, kind: RpcMethodType, invoke: Handler) -> Result<(), Status> {
        let (service, _) = crate::RpcSecurityPolicy::default()
            .parse_method_path(path)
            .ok_or_else(|| Status::new(13, format!("Invalid RPC method path {path}")))?;
        if self.service_name.as_deref().is_some_and(|s| s != service) {
            return Err(Status::new(
                13,
                format!("Method outside the registered service: {path}"),
            ));
        }
        let std::collections::hash_map::Entry::Vacant(slot) = self.methods.entry(path.to_owned())
        else {
            return Err(Status::new(13, format!("Duplicate RPC method {path}")));
        };
        slot.insert(Method { kind, invoke });
        Ok(())
    }
    pub fn add_unary_method<Q: Send + 'static, R: Send + 'static, F, Fut>(
        &mut self,
        m: RpcMethod<Q, R, Unary, impl AsRef<str> + Send + Sync>,
        handler: F,
    ) -> Result<(), Status>
    where
        F: Fn(Q, RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Status>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register(
            m.path.as_ref(),
            RpcMethodType::Unary,
            Arc::new(move |input, ctx, limit| {
                let handler = handler.clone();
                async move {
                    let direct = ctx.direct;
                    let q = input.into_one().await?.into_typed(m.request, limit)?;
                    let r = handler(q, ctx).await?;
                    Ok(RpcPayload::One(RpcValue::reply(r, m.response, direct)?))
                }
                .boxed()
            }),
        )
    }
    pub fn add_client_stream_method<Q: Send + 'static, R: Send + 'static, F, Fut>(
        &mut self,
        m: RpcMethod<Q, R, ClientStreaming, impl AsRef<str> + Send + Sync>,
        handler: F,
    ) -> Result<(), Status>
    where
        F: Fn(RpcStream<Q>, RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Status>> + Send + 'static,
    {
        self.register(
            m.path.as_ref(),
            RpcMethodType::ClientStreaming,
            Arc::new(move |input, ctx, limit| {
                let direct = ctx.direct;
                let result = handler(decoded(input.into_stream(), m.request, limit), ctx);
                async move {
                    Ok(RpcPayload::One(RpcValue::reply(
                        result.await?,
                        m.response,
                        direct,
                    )?))
                }
                .boxed()
            }),
        )
    }
    pub fn add_server_stream_method<Q: Send + 'static, R: Send + 'static, F, S>(
        &mut self,
        m: RpcMethod<Q, R, ServerStreaming, impl AsRef<str> + Send + Sync>,
        handler: F,
    ) -> Result<(), Status>
    where
        F: Fn(Q, RpcContext) -> S + Send + Sync + 'static,
        S: Stream<Item = Result<R, Status>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register(
            m.path.as_ref(),
            RpcMethodType::ServerStreaming,
            Arc::new(move |input, ctx, limit| {
                let handler = handler.clone();
                async move {
                    let direct = ctx.direct;
                    let q = input.into_one().await?.into_typed(m.request, limit)?;
                    Ok(encode_stream(handler(q, ctx), m.response, direct))
                }
                .boxed()
            }),
        )
    }
    pub fn add_bidirectional_method<Q: Send + 'static, R: Send + 'static, F, S>(
        &mut self,
        m: RpcMethod<Q, R, Bidirectional, impl AsRef<str> + Send + Sync>,
        handler: F,
    ) -> Result<(), Status>
    where
        F: Fn(RpcStream<Q>, RpcContext) -> S + Send + Sync + 'static,
        S: Stream<Item = Result<R, Status>> + Send + 'static,
    {
        self.register(
            m.path.as_ref(),
            RpcMethodType::Bidirectional,
            Arc::new(move |input, ctx, limit| {
                let direct = ctx.direct;
                let stream = handler(decoded(input.into_stream(), m.request, limit), ctx);
                async move { Ok(encode_stream(stream, m.response, direct)) }.boxed()
            }),
        )
    }
}
fn encode_stream<R: Send + 'static>(
    s: impl Stream<Item = Result<R, Status>> + Send + 'static,
    codec: RpcCodec<R>,
    direct: bool,
) -> RpcPayload {
    RpcPayload::Stream(Box::pin(s.map(move |r| RpcValue::reply(r?, codec, direct))))
}
