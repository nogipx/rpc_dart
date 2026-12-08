// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Client, MessageReceiver, RpcCallDirection, RpcCallInfo, RpcCodec, RpcContext, RpcInterceptors,
    RpcMethodType, RpcPayload, Status,
};
use futures_util::future::{AbortHandle, abortable};
use futures_util::{Stream, StreamExt, stream};
use serde::{Serialize, de::DeserializeOwned};
use std::{marker::PhantomData, pin::Pin, sync::Arc};

pub struct Unary;
pub struct ClientStreaming;
pub struct ServerStreaming;
pub struct Bidirectional;

/// The service/method path, call shape and codecs shared by both endpoints.
pub struct RpcMethod<Q, R, Shape, Path = &'static str> {
    pub path: Path,
    pub request: RpcCodec<Q>,
    pub response: RpcCodec<R>,
    shape: PhantomData<Shape>,
}
impl<Q, R, S, P: Copy> Copy for RpcMethod<Q, R, S, P> {}
impl<Q, R, S, P: Clone> Clone for RpcMethod<Q, R, S, P> {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            request: self.request,
            response: self.response,
            shape: PhantomData,
        }
    }
}
impl<Q, R, S, P> RpcMethod<Q, R, S, P> {
    pub const fn with_codecs(path: P, request: RpcCodec<Q>, response: RpcCodec<R>) -> Self {
        Self {
            path,
            request,
            response,
            shape: PhantomData,
        }
    }
}
impl<Q: Serialize + DeserializeOwned, R: Serialize + DeserializeOwned, S, P> RpcMethod<Q, R, S, P> {
    pub const fn new(path: P) -> Self {
        Self::with_codecs(path, RpcCodec::cbor(), RpcCodec::cbor())
    }
}

/// Declare a service's typed CBOR methods once for use by callers and responders.
///
/// ```
/// use rpc_rust::{rpc_contract, RpcResponderContract};
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize)]
/// struct Note { text: String }
///
/// rpc_contract! {
///     Notes("example.Notes") {
///         ECHO: Unary("Echo", Note) -> Note,
///     }
/// }
///
/// assert_eq!(Notes::ECHO.path, "/example.Notes/Echo");
/// let mut service = RpcResponderContract::new();
/// service.add_unary_method(Notes::ECHO, |note, _| async move { Ok(note) })?;
/// # Ok::<(), rpc_rust::Status>(())
/// ```
#[macro_export]
macro_rules! rpc_contract {
    ($vis:vis $service:ident ($name:literal) { $($method:ident : $shape:ident ($wire:literal, $req:ty) -> $resp:ty),* $(,)? }) => {
        $vis struct $service;
        impl $service {
            $($vis const $method: $crate::RpcMethod<$req,$resp,$crate::$shape> =
                $crate::RpcMethod::new(concat!("/",$name,"/",$wire));)*
        }
    };
}

pub type RpcStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;
struct Pump(AbortHandle);
impl Drop for Pump {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn incoming_messages(receiver: MessageReceiver) -> RpcStream<crate::RpcValue> {
    Box::pin(stream::try_unfold(receiver, |mut rx| async move {
        Ok(rx.recv().await?.map(|bytes| (bytes.into(), rx)))
    }))
}
pub(crate) fn decode<T>(codec: RpcCodec<T>, bytes: &[u8], limit: usize) -> Result<T, Status> {
    crate::cbor::with_limit(limit, || (codec.decode)(bytes))
}
pub(crate) fn decoded<T: Send + 'static>(
    s: RpcStream<crate::RpcValue>,
    codec: RpcCodec<T>,
    limit: usize,
) -> RpcStream<T> {
    Box::pin(s.map(move |value| value?.into_typed(codec, limit)))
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
                    _=closed.wait_for(Option::is_some)=>return,
                    result=send=>result,
                };
                if let Err(status) = result {
                    conn.terminate(id, &closed, status);
                }
            });
            crate::runtime::spawn(async move {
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
