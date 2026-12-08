// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Bidirectional, Call, ClientStreaming, Endpoint, Metadata, RpcCallDirection, RpcCallInfo,
    RpcCodec, RpcContext, RpcInterceptorFuture, RpcInterceptors, RpcMethod, RpcMethodType,
    RpcPayload, RpcStream, RpcValue, ServerStreaming, Status, Unary,
    contract::{decoded, incoming_messages},
};
use futures_util::{FutureExt, Stream, StreamExt, stream::FuturesUnordered};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, RwLock},
};

type Handler = Arc<dyn Fn(RpcPayload, RpcContext, usize) -> RpcInterceptorFuture + Send + Sync>;
#[derive(Clone)]
struct Method {
    kind: RpcMethodType,
    invoke: Handler,
}
#[derive(Clone, Default)]
pub struct RpcResponderContract {
    service_name: Option<String>,
    methods: HashMap<String, Method>,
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
#[derive(Default)]
struct RegisteredServices {
    names: Vec<String>,
    methods: HashMap<String, Method>,
}
/// A live registry. Replacing a service affects calls admitted after the change.
#[derive(Clone, Default)]
pub struct RpcServiceRegistry(Arc<RwLock<RegisteredServices>>);
impl RpcServiceRegistry {
    pub fn register(&self, contract: RpcResponderContract) -> Result<(), Status> {
        let names = match contract.service_name {
            Some(name) => vec![name],
            None => {
                let mut names: Vec<_> = contract
                    .methods
                    .keys()
                    .filter_map(|path| {
                        path.strip_prefix('/')?
                            .split_once('/')
                            .map(|(name, _)| name.to_owned())
                    })
                    .collect();
                names.sort();
                names.dedup();
                names
            }
        };
        let mut registry = self.0.write().unwrap();
        if let Some(name) = names.iter().find(|name| registry.names.contains(name)) {
            return Err(Status::new(
                13,
                format!("Service {name} is already registered"),
            ));
        }
        registry.names.extend(names);
        registry.methods.extend(contract.methods);
        Ok(())
    }
    pub fn unregister(&self, service: &str) {
        let mut registry = self.0.write().unwrap();
        registry.names.retain(|name| name != service);
        registry.methods.retain(|p, _| {
            p.trim_start_matches('/')
                .split_once('/')
                .is_none_or(|(s, _)| s != service)
        });
    }
    fn get(&self, path: &str) -> Option<Method> {
        self.0.read().unwrap().methods.get(path).cloned()
    }
    pub fn method_paths(&self) -> Vec<String> {
        let mut paths: Vec<_> = self.0.read().unwrap().methods.keys().cloned().collect();
        paths.sort();
        paths
    }
}
#[derive(Default)]
pub struct RpcResponderEndpoint {
    drain: crate::RpcDrainHandle,
    methods: RpcServiceRegistry,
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
    pub fn registry(&self) -> RpcServiceRegistry {
        self.methods.clone()
    }
    pub(crate) async fn dispatch(
        &self,
        info: RpcCallInfo,
        input: RpcPayload,
        limit: usize,
    ) -> Result<RpcPayload, Status> {
        let method = self
            .methods
            .get(info.path.as_str())
            .ok_or_else(|| Status::new(12, "Unknown RPC method"))?;
        if info.method_type != method.kind {
            return Err(Status::new(3, "Call shape differs from contract"));
        }
        let handler = method.invoke;
        self.interceptors
            .run(
                info,
                input,
                Arc::new(move |info, requests| handler(requests, info.context, limit)),
            )
            .await
    }
    pub fn register_service_contract(
        &mut self,
        contract: RpcResponderContract,
    ) -> Result<(), Status> {
        self.methods.register(contract)
    }
    pub fn unregister_service_contract(&mut self, service: &str) {
        self.methods.unregister(service);
    }
    pub fn method_paths(&self) -> impl Iterator<Item = String> {
        self.methods.method_paths().into_iter()
    }
    pub fn metrics(&self, caller: &crate::RpcCallerEndpoint) -> crate::RpcPeerEndpointMetrics {
        let mut metrics = caller.metrics();
        metrics.role = crate::RpcEndpointMetricsRole::Peer;
        let registry = self.methods.0.read().unwrap();
        metrics.registered_methods = registry.methods.len();
        metrics.registered_contracts = registry.names.len();
        metrics.contract_keys = registry.names.clone();
        metrics.is_draining = self.drain.is_draining();
        metrics.active_responders = self.drain.active_count();
        metrics.interceptor_count += self.interceptors.len();
        metrics
    }
    pub fn responder_metrics(
        &self,
        caller: &crate::RpcCallerEndpoint,
    ) -> crate::RpcResponderEndpointMetrics {
        let mut metrics = self.metrics(caller);
        metrics.role = crate::RpcEndpointMetricsRole::Responder;
        metrics.interceptor_count = self.interceptors.len();
        metrics
    }
    pub async fn serve(&self, endpoint: &mut Endpoint) -> Result<(), Status> {
        struct Listening(crate::Client);
        impl Drop for Listening {
            fn drop(&mut self) {
                self.0
                    .0
                    .listening
                    .store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _listening = Listening(endpoint.client());
        endpoint
            .client
            .0
            .listening
            .store(true, std::sync::atomic::Ordering::Release);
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
        method: Method,
        call: Call,
        limit: usize,
        _active: crate::scope::Active,
        log: crate::LogScope,
    ) {
        let mut ctx = RpcContext::incoming(&call);
        call.sender.bind();
        ctx.log = log
            .child(call.metadata.path.as_deref().unwrap_or("unknown"))
            .with_context(ctx.trace_id.clone(), Some(ctx.request_id.clone()));
        let scope =
            crate::RpcCallScope::from_context(&ctx, crate::RpcCallScope::DEFAULT_DISPOSER_TIMEOUT);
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
        let handler = method.invoke;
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
                RpcPayload::One(bytes) => sender.send(&bytes.into_bytes()?).await?,
                RpcPayload::Stream(mut response) => {
                    while let Some(bytes) = response.next().await {
                        sender.send(&bytes?.into_bytes()?).await?;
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
