// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::rpc::streams::{RpcStream, decoded, incoming_messages};
use crate::{
    Bidirectional, Client, ClientStreaming, RpcCallDirection, RpcCallInfo, RpcContext,
    RpcInterceptors, RpcMethod, RpcMethodType, RpcPayload, ServerStreaming, Status, Unary,
};
use futures_util::future::{AbortHandle, abortable};
use futures_util::{Stream, StreamExt};
use std::sync::Arc;

struct Pump(AbortHandle);
impl Drop for Pump {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
enum ClientSource {
    Fixed(Client),
    Managed(tokio::sync::watch::Receiver<Option<Client>>),
}
#[derive(Clone)]
pub struct RpcCallerEndpoint {
    source: ClientSource,
    interceptors: RpcInterceptors,
    reconnect: Option<crate::RpcReconnectOutcome>,
}
impl RpcCallerEndpoint {
    pub(crate) fn fixed(client: Client) -> Self {
        Self {
            interceptors: client.0.interceptors.clone(),
            source: ClientSource::Fixed(client),
            reconnect: None,
        }
    }
    pub(crate) fn managed(
        client: tokio::sync::watch::Receiver<Option<Client>>,
        metrics: tokio::sync::watch::Receiver<crate::RpcClientConnectionMetrics>,
    ) -> Self {
        Self {
            reconnect: Some(crate::RpcReconnectOutcome::new(metrics, client.clone())),
            interceptors: RpcInterceptors::default(),
            source: ClientSource::Managed(client),
        }
    }
    pub(crate) fn client(&self) -> Result<Client, Status> {
        match &self.source {
            ClientSource::Fixed(client) => Ok(client.clone()),
            ClientSource::Managed(rx) => rx
                .borrow()
                .clone()
                .ok_or_else(|| Status::new(14, "No active connection")),
        }
    }
    pub fn interceptors(&self) -> &RpcInterceptors {
        &self.interceptors
    }
    pub fn reconnect_outcome(&self) -> Option<&crate::RpcReconnectOutcome> {
        self.reconnect.as_ref()
    }
    fn limit(&self) -> usize {
        self.client().map_or_else(
            |_| crate::RpcSecurityPolicy::default().max_decoded_items,
            |c| c.0.policy.max_decoded_items,
        )
    }
    async fn dispatch(
        &self,
        path: &str,
        kind: RpcMethodType,
        mut ctx: RpcContext,
        input: RpcPayload,
    ) -> Result<RpcPayload, Status> {
        let endpoint = self.clone();
        ctx.reconnect = self.reconnect.clone();
        let call = RpcCallInfo {
            path: path.into(),
            direction: RpcCallDirection::Outbound,
            method_type: kind,
            context: ctx,
        };
        self.interceptors()
            .run(
                call,
                input,
                Arc::new(move |info, input| {
                    let client = endpoint.client();
                    Box::pin(async move { transport_call(client?, info, input).await })
                }),
            )
            .await
    }
    pub async fn call_unary<Q, R>(
        &self,
        m: RpcMethod<Q, R, Unary, impl AsRef<str> + Send + Sync>,
        request: &Q,
        ctx: RpcContext,
    ) -> Result<R, Status> {
        let response = self
            .dispatch(
                m.path.as_ref(),
                RpcMethodType::Unary,
                ctx,
                RpcPayload::One((m.request.encode)(request)?.into()),
            )
            .await?
            .into_one()
            .await?;
        response.decode_wire(m.response, self.limit())
    }
    pub async fn call_server_stream<Q, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, ServerStreaming, impl AsRef<str> + Send + Sync>,
        request: &Q,
        ctx: RpcContext,
    ) -> Result<RpcStream<R>, Status> {
        let response = self
            .dispatch(
                m.path.as_ref(),
                RpcMethodType::ServerStreaming,
                ctx,
                RpcPayload::One((m.request.encode)(request)?.into()),
            )
            .await?;
        Ok(decoded(response.into_stream(), m.response, self.limit()))
    }
    pub async fn call_client_stream<Q: Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, ClientStreaming, impl AsRef<str> + Send + Sync>,
        requests: impl Stream<Item = Q> + Send + 'static,
        ctx: RpcContext,
    ) -> Result<R, Status> {
        let requests = RpcPayload::Stream(Box::pin(
            requests.map(move |q| (m.request.encode)(&q).map(crate::RpcValue::from)),
        ));
        let response = self
            .dispatch(
                m.path.as_ref(),
                RpcMethodType::ClientStreaming,
                ctx,
                requests,
            )
            .await?
            .into_one()
            .await?;
        response.decode_wire(m.response, self.limit())
    }
    pub async fn call_bidirectional_stream<Q: Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, Bidirectional, impl AsRef<str> + Send + Sync>,
        requests: impl Stream<Item = Q> + Send + 'static,
        ctx: RpcContext,
    ) -> Result<RpcStream<R>, Status> {
        let requests = RpcPayload::Stream(Box::pin(
            requests.map(move |q| (m.request.encode)(&q).map(crate::RpcValue::from)),
        ));
        let response = self
            .dispatch(m.path.as_ref(), RpcMethodType::Bidirectional, ctx, requests)
            .await?;
        Ok(decoded(response.into_stream(), m.response, self.limit()))
    }
}
async fn transport_call(
    client: Client,
    info: RpcCallInfo,
    input: RpcPayload,
) -> Result<RpcPayload, Status> {
    let mut call = info.context.open(&client, &info.path).await?;
    let pump = match input {
        RpcPayload::One(bytes) => {
            call.sender.send_last(&bytes.into_bytes()?).await?;
            None
        }
        RpcPayload::Stream(mut requests) => {
            let conn = client.0.clone();
            let mut closed = call.receiver.closed.clone();
            let mut sender = call.sender;
            let id = sender.id;
            let (task, abort) = abortable(async move {
                let send = async {
                    while let Some(bytes) = requests.next().await {
                        sender.send(&bytes?.into_bytes()?).await?;
                    }
                    sender.half_close().await
                };
                let result = tokio::select! {
                    _ = closed.wait_for(Option::is_some) => return,
                    result = send => result,
                };
                if let Err(status) = result {
                    conn.terminate(id, &closed, status);
                }
            });
            runtime::spawn(async move {
                let _ = task.await;
            });
            Some(Pump(abort))
        }
    };
    let max_decoded_items = client.0.policy.max_decoded_items;
    let received = move |bytes| crate::RpcValue::Received {
        bytes,
        max_decoded_items,
    };
    if !info.method_type.streams_responses() {
        return Ok(RpcPayload::One(received(call.receiver.unary().await?)));
    }
    let stream = incoming_messages(call.receiver).map(move |message| {
        let _keep_alive = &pump;
        Ok(received(message?.into_bytes()?))
    });
    Ok(RpcPayload::Stream(Box::pin(stream)))
}
