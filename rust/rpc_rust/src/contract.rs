// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{Call, Client, MessageReceiver, Metadata, RpcCodec, Status};
use futures_util::future::{AbortHandle, abortable};
use futures_util::{Stream, StreamExt, stream};
use serde::{Serialize, de::DeserializeOwned};
use std::{marker::PhantomData, pin::Pin, time::Duration};
use tokio::sync::watch;

pub struct Unary;
pub struct ClientStreaming;
pub struct ServerStreaming;
pub struct Bidirectional;

/// The service/method path, call shape and codecs shared by both endpoints.
pub struct RpcMethod<Q, R, Shape> {
    pub path: &'static str,
    pub request: RpcCodec<Q>,
    pub response: RpcCodec<R>,
    shape: PhantomData<Shape>,
}
impl<Q, R, S> Copy for RpcMethod<Q, R, S> {}
impl<Q, R, S> Clone for RpcMethod<Q, R, S> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<Q, R, S> RpcMethod<Q, R, S> {
    pub const fn with_codecs(
        path: &'static str,
        request: RpcCodec<Q>,
        response: RpcCodec<R>,
    ) -> Self {
        Self {
            path,
            request,
            response,
            shape: PhantomData,
        }
    }
}
impl<Q: Serialize + DeserializeOwned, R: Serialize + DeserializeOwned, S> RpcMethod<Q, R, S> {
    pub const fn new(path: &'static str) -> Self {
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

/// User metadata, deadline, and the lifetime of an incoming call.
#[derive(Clone, Default)]
pub struct RpcContext {
    pub metadata: Metadata,
    closed: Option<watch::Receiver<Option<Status>>>,
}
impl RpcContext {
    pub(crate) fn incoming(call: &Call) -> Self {
        Self {
            metadata: call.metadata.clone(),
            closed: Some(call.receiver.closed.clone()),
        }
    }
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        let micros = timeout.as_micros();
        let (n, suffix) = [
            (micros, "u"),
            (timeout.as_millis(), "m"),
            (timeout.as_secs() as u128, "S"),
            (u128::from(timeout.as_secs() / 60), "M"),
            (u128::from(timeout.as_secs() / 3600), "H"),
        ]
        .into_iter()
        .find(|(n, _)| *n < 100_000_000)
        .unwrap_or((99_999_999, "H"));
        self.metadata.headers.retain(|(k, _)| k != "grpc-timeout");
        self.metadata.push("grpc-timeout", format!("{n}{suffix}"));
        self
    }
    /// Resolves when the peer cancels, the deadline expires or the connection closes.
    pub async fn cancelled(&self) -> Status {
        let Some(mut closed) = self.closed.clone() else {
            return std::future::pending().await;
        };
        let status = closed.wait_for(Option::is_some).await;
        status
            .ok()
            .and_then(|v| v.clone())
            .unwrap_or_else(Status::closed)
    }
}

pub type RpcStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;
struct Pump(AbortHandle);
impl Drop for Pump {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn messages<T: Send + 'static>(
    receiver: MessageReceiver,
    codec: RpcCodec<T>,
    pump: Option<Pump>,
) -> RpcStream<T> {
    Box::pin(stream::try_unfold(
        (receiver, pump),
        move |(mut rx, pump)| async move {
            Ok(match rx.recv().await? {
                Some(b) => Some(((codec.decode)(&b)?, (rx, pump))),
                None => None,
            })
        },
    ))
}
pub(crate) fn requests<T: Send + 'static>(rx: MessageReceiver, codec: RpcCodec<T>) -> RpcStream<T> {
    messages(rx, codec, None)
}

/// Typed caller for all four RPC shapes on an established endpoint.
#[derive(Clone)]
pub struct RpcCallerEndpoint(pub(crate) Client);
impl RpcCallerEndpoint {
    pub async fn call_unary<Q, R>(
        &self,
        m: RpcMethod<Q, R, Unary>,
        request: &Q,
        ctx: RpcContext,
    ) -> Result<R, Status> {
        (m.response.decode)(
            &self
                .0
                .unary(m.path, &(m.request.encode)(request)?, ctx.metadata)
                .await?,
        )
    }
    pub async fn call_server_stream<Q, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, ServerStreaming>,
        request: &Q,
        ctx: RpcContext,
    ) -> Result<RpcStream<R>, Status> {
        let mut call = self.0.open(m.path, ctx.metadata).await?;
        call.sender.send_last(&(m.request.encode)(request)?).await?;
        Ok(messages(call.receiver, m.response, None))
    }
    pub async fn call_client_stream<Q: Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, ClientStreaming>,
        requests: impl Stream<Item = Q> + Send + 'static,
        ctx: RpcContext,
    ) -> Result<R, Status> {
        let mut replies = self.streaming(m, requests, ctx).await?;
        let reply = replies
            .next()
            .await
            .transpose()?
            .ok_or_else(|| Status::invalid("Expected one response"))?;
        if replies.next().await.transpose()?.is_some() {
            return Err(Status::invalid("Expected only one response"));
        }
        Ok(reply)
    }
    pub async fn call_bidirectional_stream<Q: Send + 'static, R: Send + 'static>(
        &self,
        m: RpcMethod<Q, R, Bidirectional>,
        requests: impl Stream<Item = Q> + Send + 'static,
        ctx: RpcContext,
    ) -> Result<RpcStream<R>, Status> {
        self.streaming(m, requests, ctx).await
    }
    async fn streaming<Q: Send + 'static, R: Send + 'static, S>(
        &self,
        m: RpcMethod<Q, R, S>,
        requests: impl Stream<Item = Q> + Send + 'static,
        ctx: RpcContext,
    ) -> Result<RpcStream<R>, Status> {
        let call = self.0.open(m.path, ctx.metadata).await?;
        let conn = self.0.0.clone();
        let mut closed = call.receiver.closed.clone();
        let mut sender = call.sender;
        let id = sender.id;
        let encode = m.request.encode;
        let (task, abort) = abortable(async move {
            let pump = async {
                tokio::pin!(requests);
                while let Some(q) = requests.next().await {
                    sender.send(&encode(&q)?).await?;
                }
                sender.half_close().await
            };
            tokio::select! {
                _=closed.wait_for(Option::is_some)=>{},
                result=pump=>if let Err(status)=result {conn.terminate(id,status);}
            }
        });
        crate::runtime::spawn(async move {
            let _ = task.await;
        });
        Ok(messages(call.receiver, m.response, Some(Pump(abort))))
    }
}
