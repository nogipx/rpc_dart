// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
//! Native Rust endpoints for the rpc_dart channel protocol.
mod accounting;
mod call;
pub use accounting::*;
mod framing;
pub use framing::*;
mod codec;
mod compression;
pub use compression::{RpcCompressionCodec, RpcGrpcCompression, RpcGzipCodec};
mod contract;
mod interceptor;
mod observer;
pub use observer::*;
mod rate_limit;
mod reconnect;
mod resilience;
pub use reconnect::*;
mod host;
pub use host::*;
pub use interceptor::*;
pub use rate_limit::*;
pub use resilience::*;
mod context;
mod diagnostics;
mod logging;
pub use context::{RpcCancellationToken, RpcContext, RpcContextKey, RpcInstant};
pub use diagnostics::*;
pub use logging::*;
mod responder;
pub use responder::{RpcResponderContract, RpcResponderEndpoint};
pub mod cbor;
mod connection;
mod policy;
mod primitives;
pub use primitives::*;
mod runtime;
mod scope;
pub use policy::{RpcContentTypeValidation, RpcSecurityPolicy};
pub use scope::{RpcCallScope, RpcDrainHandle};
pub mod details;
pub mod health;
mod status;
pub use health::{
    GrpcHealthCheckContract, GrpcHealthCheckRequest, GrpcHealthCheckResponse,
    GrpcHealthServiceStatus, GrpcServingStatus,
};
pub mod protobuf;
pub use details::*;
pub use protobuf::{RpcProtoReader, RpcProtoWireType, RpcProtoWriter};
pub mod wire;

pub use bytes::Bytes;
pub use call::{Call, MessageReceiver, MessageSender};
pub use codec::RpcCodec;
use connection::Connection;
pub use contract::{
    Bidirectional, ClientStreaming, RpcCallerEndpoint, RpcMethod, RpcStream, ServerStreaming, Unary,
};
pub use status::{RpcStatus, Status};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
};
use wire::Frame;
pub use wire::Metadata;

/// The transport initiator uses odd stream IDs. Either end can start an RPC.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Client,
    Server,
}
impl Role {
    fn owns(self, id: u32) -> bool {
        (id % 2 == 1) == (self == Self::Client)
    }
}

/// A framed byte-stream connection. Retain the endpoint while its calls run.
pub struct Endpoint {
    client: Client,
    incoming: mpsc::Receiver<Call>,
}
/// A channel endpoint that can issue and respond to RPCs on the same connection.
pub use Endpoint as RpcPeerEndpoint;
impl Endpoint {
    /// Negotiate channel protocol v1 and start multiplexing over the supplied I/O.
    pub async fn connect<R, W>(reader: R, writer: W, role: Role) -> Result<Self, Status>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_with_policy(reader, writer, role, RpcSecurityPolicy::default()).await
    }
    pub async fn connect_with_policy<R, W>(
        mut reader: R,
        mut writer: W,
        role: Role,
        policy: RpcSecurityPolicy,
    ) -> Result<Self, Status>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        policy.validate()?;
        tokio::select! {
            done=wire::handshake(&mut reader,&mut writer,role)=>done?,
            _=runtime::sleep(Duration::from_secs(10))=>return Err(Status::new(14,"RPC preface timed out")),
        }
        let (output, mut frames) = mpsc::channel::<Frame>(128);
        let (calls, incoming) = mpsc::channel(policy.max_active_streams);
        let conn = Connection::new(role, output, policy);
        let mut closed = conn.shutdown.subscribe();
        let driver = conn.clone();
        runtime::spawn(async move {
            let read = async {
                loop {
                    driver
                        .route(Frame::read(&mut reader, &driver.policy).await?, &calls)
                        .await?;
                }
            };
            let write = async {
                if let Some(frame) = driver.advertise(0) {
                    frame.write(&mut writer).await?;
                }
                loop {
                    tokio::select! {
                        frame=frames.recv()=>match frame {Some(frame)=>frame.write(&mut writer).await?,None=>break},
                        _=driver.grants_due.notified()=>for grant in driver.take_grants() {grant.write(&mut writer).await?;}
                    }
                }
                Ok::<(), Status>(())
            };
            let result = tokio::select! {
                result=read=>result, result=write=>result, _=closed.changed()=>Ok(())
            };
            driver.close(result.err().unwrap_or_else(Status::closed));
        });
        Ok(Self {
            client: Client(conn),
            incoming,
        })
    }
    /// Clone a caller for initiating concurrent RPCs on this endpoint.
    pub fn client(&self) -> Client {
        self.client.clone()
    }
    pub fn security_policy(&self) -> &RpcSecurityPolicy {
        &self.client.0.policy
    }
    pub fn set_logger(&self, log: LogScope) {
        *self.client.0.log.write().unwrap() = log;
    }
    pub fn set_debug_label(&self, label: Option<String>) {
        *self.client.0.debug_label.write().unwrap() = label;
    }
    pub fn close(&self) {
        self.client.0.close(Status::new(9, "Endpoint is closed"));
    }
    pub async fn pair(policy: RpcSecurityPolicy) -> Result<(Self, Self), Status> {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        tokio::try_join!(
            Self::connect_with_policy(ar, aw, Role::Client, policy.clone()),
            Self::connect_with_policy(br, bw, Role::Server, policy)
        )
    }
    /// Obtain the service-contract API on the same connection.
    pub fn caller(&self) -> RpcCallerEndpoint {
        RpcCallerEndpoint::fixed(self.client())
    }
    /// Compress outgoing calls and negotiate response compression for incoming calls.
    pub fn set_compression_enabled(&self, enabled: bool) {
        self.client
            .0
            .compression
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }
    /// Accept a peer-initiated call, or return the connection's terminal error.
    pub async fn accept(&mut self) -> Result<Call, Status> {
        self.incoming.recv().await.ok_or_else(|| {
            self.client
                .0
                .shutdown
                .borrow()
                .clone()
                .unwrap_or_else(Status::closed)
        })
    }
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        self.client.0.close(Status::closed());
    }
}

/// Cloneable handle for opening unary and streaming calls.
#[derive(Clone)]
pub struct Client(Arc<Connection>);
impl Client {
    /// Open a call. A grpc-timeout header applies to the whole call in both runtimes.
    pub async fn open(&self, path: &str, metadata: Metadata) -> Result<Call, Status> {
        self.open_inner(path, metadata, false).await
    }
    async fn open_inner(
        &self,
        path: &str,
        mut metadata: Metadata,
        end: bool,
    ) -> Result<Call, Status> {
        metadata.path = Some(path.to_owned());
        if metadata.get("grpc-accept-encoding").is_none() {
            metadata.push(
                "grpc-accept-encoding",
                RpcGrpcCompression::accept_encoding_header(),
            );
        }
        if metadata.get("grpc-encoding").is_none()
            && self
                .0
                .compression
                .load(std::sync::atomic::Ordering::Relaxed)
            && let Some(enc) = RpcGrpcCompression::request_encoding()
        {
            metadata.push("grpc-encoding", enc);
        }
        if metadata.get("content-type").is_none() {
            metadata.push("content-type", "application/grpc");
        }
        self.0.policy.validate_metadata(&metadata)?;
        let call = self.0.insert(None, metadata)?;
        let id = call.sender.id;
        self.0
            .emit(Frame::meta_with_policy(
                id,
                &call.metadata,
                end,
                &self.0.policy,
            )?)
            .await?;
        if let Some(frame) = self.0.advertise(id) {
            self.0.emit(frame).await?;
        }
        if let Some(timeout) = call
            .metadata
            .get("grpc-timeout")
            .and_then(call::parse_timeout)
        {
            self.0.deadline(id, call.receiver.closed.clone(), timeout);
        }
        Ok(call)
    }
    /// Send one request and await exactly one response and its final status.
    pub async fn unary(
        &self,
        path: &str,
        request: &[u8],
        metadata: Metadata,
    ) -> Result<Bytes, Status> {
        let mut call = self.open(path, metadata).await?;
        call.sender.send_last(request).await?;
        call.receiver.unary().await
    }
}
