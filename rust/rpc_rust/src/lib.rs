// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
//! Native Rust endpoints for the rpc_dart channel protocol.
mod call;
mod codec;
mod contract;
mod responder;
pub use responder::{RpcResponderContract, RpcResponderEndpoint};
pub mod cbor;
mod connection;
mod runtime;
mod status;
pub mod wire;

pub use bytes::Bytes;
pub use call::{Call, MessageReceiver, MessageSender};
pub use codec::RpcCodec;
use connection::Connection;
pub use contract::{
    Bidirectional, ClientStreaming, RpcCallerEndpoint, RpcContext, RpcMethod, RpcStream,
    ServerStreaming, Unary,
};
pub use status::Status;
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
    pub async fn connect<R, W>(mut reader: R, mut writer: W, role: Role) -> Result<Self, Status>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        tokio::select! {
            done=wire::handshake(&mut reader,&mut writer,role)=>done?,
            _=runtime::sleep(Duration::from_secs(10))=>return Err(Status::new(14,"RPC preface timed out")),
        }
        let (output, mut frames) = mpsc::channel::<Frame>(128);
        let conn = Connection::new(role, output);
        let (calls, incoming) = mpsc::channel(128);
        let mut closed = conn.shutdown.subscribe();
        let driver = conn.clone();
        runtime::spawn(async move {
            let read = async {
                loop {
                    driver
                        .route(Frame::read(&mut reader).await?, &calls)
                        .await?;
                }
            };
            let write = async {
                Connection::advertise(0).write(&mut writer).await?;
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
    /// Obtain the service-contract API on the same connection.
    pub fn caller(&self) -> RpcCallerEndpoint {
        RpcCallerEndpoint(self.client())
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
    pub async fn open(&self, path: &str, mut metadata: Metadata) -> Result<Call, Status> {
        metadata.path = Some(path.to_owned());
        if metadata.get("content-type").is_none() {
            metadata.push("content-type", "application/grpc");
        }
        metadata.validate()?;
        let call = self.0.insert(None, metadata)?;
        let id = call.sender.id;
        self.0.emit(Frame::meta(id, &call.metadata, false)?).await?;
        self.0.emit(Connection::advertise(id)).await?;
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
