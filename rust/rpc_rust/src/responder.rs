// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Bidirectional, Bytes, Call, ClientStreaming, Endpoint, Metadata, RpcCallDirection, RpcCallInfo,
    RpcCodec, RpcContext, RpcInterceptorFuture, RpcInterceptors, RpcMethod, RpcMethodType,
    RpcPayload, RpcStream, ServerStreaming, Status, Unary,
    contract::{decode, decoded, incoming_messages},
};
use futures_util::{FutureExt, Stream, StreamExt, stream::FuturesUnordered};
use std::{collections::HashMap, future::Future, sync::Arc};

type Handler = Arc<dyn Fn(RpcPayload, RpcContext, usize) -> RpcInterceptorFuture + Send + Sync>;
#[derive(Clone)]
struct Method {
    kind: RpcMethodType,
    invoke: Handler,
}
#[derive(Default)]
pub struct RpcResponderContract {
    methods: HashMap<&'static str, Method>,
}
impl RpcResponderContract {
    pub fn new() -> Self {
        Self::default()
    }
    fn register(
        &mut self,
        path: &'static str,
        kind: RpcMethodType,
        invoke: Handler,
    ) -> Result<(), Status> {
        let std::collections::hash_map::Entry::Vacant(slot) = self.methods.entry(path) else {
            return Err(Status::new(6, format!("Duplicate RPC method {path}")));
        };
        slot.insert(Method { kind, invoke });
        Ok(())
    }
    pub fn add_unary_method<Q: Send + 'static, R: Send + 'static, F, Fut>(
        &mut self,
        m: RpcMethod<Q, R, Unary>,
        handler: F,
    ) -> Result<(), Status>
    where
        F: Fn(Q, RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Status>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register(
            m.path,
            RpcMethodType::Unary,
            Arc::new(move |input, ctx, limit| {
                let handler = handler.clone();
                async move {
                    let q = decode(m.request, &input.into_one().await?, limit)?;
                    let r = handler(q, ctx).await?;
                    Ok(RpcPayload::One((m.response.encode)(&r)?.into()))
                }
                .boxed()
            }),
        )
    }
    pub fn add_client_stream_method<Q: Send + 'static, R: Send + 'static, F, Fut>(
        &mut self,
        m: RpcMethod<Q, R, ClientStreaming>,
        handler: F,
    ) -> Result<(), Status>
    where
        F: Fn(RpcStream<Q>, RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Status>> + Send + 'static,
    {
        self.register(
            m.path,
            RpcMethodType::ClientStreaming,
            Arc::new(move |input, ctx, limit| {
                let result = handler(decoded(input.into_stream(), m.request, limit), ctx);
                async move { Ok(RpcPayload::One((m.response.encode)(&result.await?)?.into())) }
                    .boxed()
            }),
        )
    }
    pub fn add_server_stream_method<Q: Send + 'static, R: Send + 'static, F, S>(
        &mut self,
        m: RpcMethod<Q, R, ServerStreaming>,
        handler: F,
    ) -> Result<(), Status>
    where
        F: Fn(Q, RpcContext) -> S + Send + Sync + 'static,
        S: Stream<Item = Result<R, Status>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register(
            m.path,
            RpcMethodType::ServerStreaming,
            Arc::new(move |input, ctx, limit| {
                let handler = handler.clone();
                async move {
                    let q = decode(m.request, &input.into_one().await?, limit)?;
                    Ok(encode_stream(handler(q, ctx), m.response))
                }
                .boxed()
            }),
        )
    }
    pub fn add_bidirectional_method<Q: Send + 'static, R: Send + 'static, F, S>(
        &mut self,
        m: RpcMethod<Q, R, Bidirectional>,
        handler: F,
    ) -> Result<(), Status>
    where
        F: Fn(RpcStream<Q>, RpcContext) -> S + Send + Sync + 'static,
        S: Stream<Item = Result<R, Status>> + Send + 'static,
    {
        self.register(
            m.path,
            RpcMethodType::Bidirectional,
            Arc::new(move |input, ctx, limit| {
                let stream = handler(decoded(input.into_stream(), m.request, limit), ctx);
                async move { Ok(encode_stream(stream, m.response)) }.boxed()
            }),
        )
    }
}
fn encode_stream<R: 'static>(
    s: impl Stream<Item = Result<R, Status>> + Send + 'static,
    codec: RpcCodec<R>,
) -> RpcPayload {
    RpcPayload::Stream(Box::pin(
        s.map(move |r| (codec.encode)(&r?).map(Bytes::from)),
    ))
}
#[derive(Default)]
pub struct RpcResponderEndpoint {
    drain: crate::RpcDrainHandle,
    methods: HashMap<&'static str, Method>,
    interceptors: RpcInterceptors,
}
impl RpcResponderEndpoint {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn interceptors(&self) -> &RpcInterceptors {
        &self.interceptors
    }
    pub fn drain_handle(&self) -> crate::RpcDrainHandle {
        self.drain.clone()
    }
    pub fn register_service_contract(
        &mut self,
        contract: RpcResponderContract,
    ) -> Result<(), Status> {
        if let Some(path) = contract
            .methods
            .keys()
            .find(|k| self.methods.contains_key(**k))
        {
            return Err(Status::new(6, format!("Duplicate RPC method {path}")));
        }
        self.methods.extend(contract.methods);
        Ok(())
    }
    pub fn unregister_service_contract(&mut self, service: &str) {
        self.methods.retain(|p, _| {
            p.trim_start_matches('/')
                .split_once('/')
                .is_none_or(|(s, _)| s != service)
        });
    }
    pub fn method_paths(&self) -> impl Iterator<Item = &&'static str> {
        self.methods.keys()
    }
    pub async fn serve(&self, endpoint: &mut Endpoint) -> Result<(), Status> {
        let mut running = FuturesUnordered::new();
        loop {
            tokio::select! {
                _=running.next(),if !running.is_empty()=>{},
                incoming=endpoint.accept()=>{
                    let mut call=incoming?;
                    if call.metadata.path.as_deref()==Some(crate::RpcEndpointPingProtocol::METHOD_PATH){
                        let mut pong=Metadata::default();
                        let now=web_time::SystemTime::now().duration_since(web_time::SystemTime::UNIX_EPOCH).unwrap_or_default();
                        pong.push(crate::RpcEndpointPingProtocol::TIMESTAMP,now.as_micros().to_string());
                        if let Some(label)=endpoint.client.0.debug_label.read().unwrap().as_deref(){pong.push(crate::RpcEndpointPingProtocol::ENDPOINT,crate::status::encode_message(label));}
                        let _=call.sender.finish_with_trailers(Status::ok(),pong).await;
                    }else if endpoint.security_policy().max_concurrent_handlers.is_some_and(|n| running.len()>=n){
                        let _=call.sender.finish(Status::at_capacity("Too many concurrent handlers")).await;
                    }else if let Some(method)=call.metadata.path.as_deref().and_then(|p|self.methods.get(p)){
                        if let Some(active)=self.drain.admit(){
                            let log=endpoint.client.0.log.read().unwrap().clone();
                            running.push(self.handle(method,call,endpoint.security_policy().max_decoded_items,active,log));
                        }else{let _=call.sender.finish(Status::new(14,"Endpoint is draining")).await;}
                    }else{
                        let _=call.sender.finish(Status::new(12,"Unknown RPC method")).await;
                    }
                }
            }
        }
    }
    async fn handle(
        &self,
        method: &Method,
        call: Call,
        limit: usize,
        _active: crate::scope::Active,
        log: crate::LogScope,
    ) {
        let mut ctx = RpcContext::incoming(&call);
        ctx.log = log
            .child(call.metadata.path.as_deref().unwrap_or("unknown"))
            .with_context(ctx.trace_id.clone(), Some(ctx.request_id.clone()));
        let scope = crate::RpcCallScope::new(std::time::Duration::from_secs(5), ctx.log.clone());
        let _cleanup = crate::scope::Cleanup(scope.clone());
        ctx.call_scope = Some(scope.clone());
        let info = RpcCallInfo {
            path: call.metadata.path.unwrap_or_default(),
            direction: RpcCallDirection::Inbound,
            method_type: method.kind,
            context: ctx.clone(),
        };
        let mut sender = call.sender;
        let mut initial = Metadata::default();
        initial.push("content-type", "application/grpc");
        if sender.headers(initial).await.is_err() {
            return;
        }
        let handler = method.invoke.clone();
        let dispatch = async {
            let input = RpcPayload::Stream(incoming_messages(call.receiver));
            let input = if method.kind.streams_requests() {
                input
            } else {
                RpcPayload::One(input.into_one().await?)
            };
            let next =
                Arc::new(move |info: RpcCallInfo, requests| handler(requests, info.context, limit));
            match self.interceptors.run(info, input, next).await? {
                RpcPayload::One(bytes) => sender.send(&bytes).await?,
                RpcPayload::Stream(mut response) => {
                    while let Some(bytes) = response.next().await {
                        sender.send(&bytes?).await?;
                    }
                }
            }
            Ok::<(), Status>(())
        };
        let status = tokio::select! {
            status=ctx.cancelled()=>status,
            _=self.drain.stopped()=>Status::new(1,"Endpoint drain timed out"),
            result=std::panic::AssertUnwindSafe(dispatch).catch_unwind()=>match result {
                Ok(result) => result.err().unwrap_or_else(Status::ok),
                Err(_) => {
                    ctx.log.log(crate::RpcLogLevel::Error, || "RPC handler panicked".into());
                    Status::new(13, "Internal server error")
                }
            },
        };
        let _ = sender.finish(status).await;
        scope.close().await;
    }
}
