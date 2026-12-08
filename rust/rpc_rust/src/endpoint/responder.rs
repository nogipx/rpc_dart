// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime::SystemTime;
use crate::{
    Call, Endpoint, Metadata, RpcCallDirection, RpcCallInfo, RpcContext, RpcInterceptors,
    RpcPayload, RpcResponderContract, RpcServiceRegistry, Status, contracts::responder::Method,
    rpc::streams::incoming_messages,
};
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use std::sync::Arc;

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
        (metrics.contract_keys, metrics.registered_methods) = self.methods.counts();
        metrics.registered_contracts = metrics.contract_keys.len();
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
            let mut call = tokio::select! {
                _ = running.next(), if !running.is_empty() => continue,
                incoming = endpoint.accept() => incoming?,
            };
            let path = call.metadata.path.as_deref();
            if path == Some(crate::RpcEndpointPingProtocol::METHOD_PATH) {
                let mut pong = Metadata::default();
                let now = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default();
                pong.push(
                    crate::RpcEndpointPingProtocol::TIMESTAMP,
                    now.as_micros().to_string(),
                );
                if let Some(label) = endpoint.client.0.debug_label.read().unwrap().as_deref() {
                    pong.push(
                        crate::RpcEndpointPingProtocol::ENDPOINT,
                        crate::core::status::encode_message(label),
                    );
                }
                let _ = call.sender.finish_with_trailers(Status::ok(), pong).await;
                continue;
            }
            let policy = endpoint.security_policy();
            if policy
                .max_concurrent_handlers
                .is_some_and(|max| running.len() >= max)
            {
                let _ = call
                    .sender
                    .finish(Status::at_capacity("Too many concurrent handlers"))
                    .await;
                continue;
            }
            let Some(method) = path.and_then(|path| self.methods.get(path)) else {
                let _ = call
                    .sender
                    .finish(Status::new(12, "Unknown RPC method"))
                    .await;
                continue;
            };
            let Some(active) = self.drain.admit() else {
                let _ = call
                    .sender
                    .finish(Status::new(14, "Endpoint is draining"))
                    .await;
                continue;
            };
            let log = endpoint.client.0.log.read().unwrap().clone();
            running.push(self.handle(method, call, policy.max_decoded_items, active, log));
        }
    }
    async fn handle(
        &self,
        method: Method,
        call: Call,
        limit: usize,
        _active: crate::contracts::call_scope::Active,
        log: crate::LogScope,
    ) {
        let mut ctx = RpcContext::incoming(&call);
        call.sender.bind();
        ctx.log = log
            .child(call.metadata.path.as_deref().unwrap_or("unknown"))
            .with_context(ctx.trace_id.clone(), Some(ctx.request_id.clone()));
        let scope =
            crate::RpcCallScope::from_context(&ctx, crate::RpcCallScope::DEFAULT_DISPOSER_TIMEOUT);
        let _cleanup = crate::contracts::call_scope::Cleanup(scope.clone());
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
            status = ctx.cancelled() => status,
            _ = self.drain.stopped() => Status::new(1, "Endpoint drain timed out"),
            result = std::panic::AssertUnwindSafe(dispatch).catch_unwind() => match result {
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
