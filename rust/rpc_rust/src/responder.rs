// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Bidirectional, Call, ClientStreaming, Endpoint, MessageReceiver, MessageSender, Metadata,
    RpcCodec, RpcContext, RpcMethod, RpcStream, ServerStreaming, Status, Unary, contract::requests,
};
use futures_util::stream::FuturesUnordered;
use futures_util::{Stream, StreamExt};
use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

type Handler = Arc<dyn Fn(Call) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// A service's registered implementations. Register a descriptor of the same
/// shape on both sides to check request and response types at compile time.
#[derive(Default)]
pub struct RpcResponderContract {
    methods: HashMap<&'static str, Handler>,
}
impl RpcResponderContract {
    pub fn new() -> Self {
        Self::default()
    }
    fn register<F, Fut>(&mut self, path: &'static str, f: F) -> Result<(), Status>
    where
        F: Fn(MessageReceiver, MessageSender, RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let entry = match self.methods.entry(path) {
            std::collections::hash_map::Entry::Vacant(e) => e,
            _ => return Err(Status::new(6, format!("Duplicate RPC method {path}"))),
        };
        let f = Arc::new(f);
        entry.insert(Arc::new(move |call| {
            let ctx = RpcContext::incoming(&call);
            let f = f.clone();
            Box::pin(async move {
                let mut sender = call.sender;
                let mut initial = Metadata::default();
                initial.push("content-type", "application/grpc");
                if sender.headers(initial).await.is_err() {
                    return;
                }
                tokio::select! {
                    _=ctx.cancelled()=>{},
                    _=f(call.receiver,sender,ctx.clone())=>{}
                }
            })
        }));
        Ok(())
    }

    pub fn add_unary_method<Q, R, F, Fut>(
        &mut self,
        m: RpcMethod<Q, R, Unary>,
        handler: F,
    ) -> Result<(), Status>
    where
        Q: Send + 'static,
        R: Send + 'static,
        F: Fn(Q, RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Status>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register(m.path, move |mut rx, mut tx, ctx| {
            let handler = handler.clone();
            async move {
                let result = async {
                    let q = (m.request.decode)(&rx.unary().await?)?;
                    let r = handler(q, ctx).await?;
                    tx.send(&(m.response.encode)(&r)?).await
                }
                .await;
                finish(&mut tx, result).await;
            }
        })
    }
    pub fn add_client_stream_method<Q, R, F, Fut>(
        &mut self,
        m: RpcMethod<Q, R, ClientStreaming>,
        handler: F,
    ) -> Result<(), Status>
    where
        Q: Send + 'static,
        R: Send + 'static,
        F: Fn(RpcStream<Q>, RpcContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, Status>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register(m.path, move |rx, mut tx, ctx| {
            let result = handler(requests(rx, m.request), ctx);
            async move {
                let outcome = async {
                    let r = result.await?;
                    tx.send(&(m.response.encode)(&r)?).await
                }
                .await;
                finish(&mut tx, outcome).await;
            }
        })
    }
    pub fn add_server_stream_method<Q, R, F, S>(
        &mut self,
        m: RpcMethod<Q, R, ServerStreaming>,
        handler: F,
    ) -> Result<(), Status>
    where
        Q: Send + 'static,
        R: Send + 'static,
        F: Fn(Q, RpcContext) -> S + Send + Sync + 'static,
        S: Stream<Item = Result<R, Status>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register(m.path, move |mut rx, mut tx, ctx| {
            let handler = handler.clone();
            async move {
                let result = async {
                    let q = (m.request.decode)(&rx.unary().await?)?;
                    send_stream(&mut tx, m.response, handler(q, ctx)).await
                }
                .await;
                finish(&mut tx, result).await;
            }
        })
    }
    pub fn add_bidirectional_method<Q, R, F, S>(
        &mut self,
        m: RpcMethod<Q, R, Bidirectional>,
        handler: F,
    ) -> Result<(), Status>
    where
        Q: Send + 'static,
        R: Send + 'static,
        F: Fn(RpcStream<Q>, RpcContext) -> S + Send + Sync + 'static,
        S: Stream<Item = Result<R, Status>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.register(m.path, move |rx, mut tx, ctx| {
            let responses = handler(requests(rx, m.request), ctx);
            async move {
                let result = send_stream(&mut tx, m.response, responses).await;
                finish(&mut tx, result).await;
            }
        })
    }
}
async fn send_stream<R: Send>(
    tx: &mut MessageSender,
    codec: RpcCodec<R>,
    s: impl Stream<Item = Result<R, Status>> + Send,
) -> Result<(), Status> {
    tokio::pin!(s);
    while let Some(r) = s.next().await {
        tx.send(&(codec.encode)(&r?)?).await?;
    }
    Ok(())
}
async fn finish(tx: &mut MessageSender, result: Result<(), Status>) {
    let _ = tx.finish(result.err().unwrap_or_else(Status::ok)).await;
}

/// Routes concurrent inbound calls by the registered service/method path.
#[derive(Default)]
pub struct RpcResponderEndpoint {
    methods: HashMap<&'static str, Handler>,
}
impl RpcResponderEndpoint {
    pub fn new() -> Self {
        Self::default()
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
    /// Serve one connection until it closes. Dropping this future cancels its handlers.
    pub async fn serve(&self, endpoint: &mut Endpoint) -> Result<(), Status> {
        let mut running = FuturesUnordered::new();
        loop {
            tokio::select! {
                _=running.next(), if !running.is_empty()=>{},
                call=endpoint.accept()=>{
                    let mut call=call?;
                    if let Some(handler)=call.metadata.path.as_deref().and_then(|p|self.methods.get(p)){
                        running.push(handler(call));
                    } else {call.sender.finish(Status::new(12,"Unknown RPC method")).await?;}
                }
            }
        }
    }
}
