// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Bytes, Call, LogScope, Metadata, RpcCallerEndpoint, RpcGrpcCompression, RpcSecurityPolicy,
    RpcTransportFrameEvent, RpcWireFrame, Status,
    core::runtime,
    rpc::{
        streams,
        transports::{connection::Connection, frame_multiplexed_channel as channel},
    },
    wire::{self, Frame},
};
use futures_util::{Sink, SinkExt, Stream, StreamExt, sink, stream};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
};

/// The transport initiator uses odd stream IDs. Either end can start an RPC.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Client,
    Server,
}
impl Role {
    pub(crate) fn owns(self, id: u32) -> bool {
        (id % 2 == 1) == (self == Self::Client)
    }
}

/// A framed byte-stream connection. Retain the endpoint while its calls run.
pub struct Endpoint {
    pub(super) client: Client,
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
            result = wire::handshake(&mut reader, &mut writer, role) => result?,
            _ = runtime::sleep(Duration::from_secs(10)) => {
                return Err(Status::new(14, "RPC preface timed out"));
            }
        }
        let reader = channel::FrameReader::new(reader, &policy, role == Role::Server);
        let input = stream::try_unfold(reader, |mut reader| async move {
            let event = reader.read().await?;
            Ok(Some((event, reader)))
        });
        let output = sink::unfold(writer, |mut writer, frame: Frame| async move {
            frame.write(&mut writer).await?;
            Ok(writer)
        });
        Self::from_frames(input, output, role, policy)
    }

    /// Attach an already negotiated multiplexed transport. It owns the preface and
    /// frame boundaries. Both directions use the same RPC routing and lifetime
    /// rules as byte-stream connections. An input error closes all pending calls.
    pub fn from_frames(
        input: impl Stream<Item = Result<RpcTransportFrameEvent, Status>> + Send + 'static,
        output: impl Sink<RpcWireFrame, Error = Status> + Send + 'static,
        role: Role,
        policy: RpcSecurityPolicy,
    ) -> Result<Self, Status> {
        policy.validate()?;
        let (queue, mut frames) = mpsc::channel::<Frame>(128);
        let (calls, incoming) = mpsc::channel(policy.max_active_streams);
        let conn = Connection::new(role, queue, policy);
        let mut closed = conn.shutdown.subscribe();
        let driver = conn.clone();
        runtime::spawn(async move {
            let read = async {
                futures_util::pin_mut!(input);
                while let Some(event) = input.next().await {
                    match event? {
                        channel::FrameEvent::Frame(frame) => {
                            let len = frame.payload.len();
                            if len > driver.policy.effective_max_buffered_bytes()
                                || (frame.flags & 2 != 0 && len > driver.policy.max_metadata_bytes)
                            {
                                let status = Status::limit("Channel frame exceeds size limit");
                                if role == Role::Server {
                                    return Err(status);
                                }
                                driver.reject(frame.id, status).await?;
                                if frame.flags & 2 == 0 {
                                    driver.consumed(0, len, true, None);
                                }
                            } else {
                                driver.route(frame, &calls).await?;
                            }
                        }
                        channel::FrameEvent::Refused(id, status) => {
                            driver.reject(id, status).await?
                        }
                        channel::FrameEvent::Discarded(_, n) => driver.consumed(0, n, true, None),
                    }
                }
                Err(Status::closed())
            };
            let write = async {
                futures_util::pin_mut!(output);
                if let Some(frame) = driver.advertise(0) {
                    output.send(frame).await?;
                }
                loop {
                    tokio::select! {
                        frame = frames.recv() => match frame {
                            Some(frame) => output.send(frame).await?,
                            None => break,
                        },
                        _ = driver.grants_due.notified() => {
                            for grant in driver.take_grants() {
                                output.send(grant).await?;
                            }
                        }
                    }
                }
                Ok::<(), Status>(())
            };
            let result = tokio::select! {
                result = read => result,
                result = write => result,
                _ = closed.changed() => Ok(()),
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
pub struct Client(pub(crate) Arc<Connection>);
impl Client {
    /// Propagate a terminal transport failure to every pending call before closing its I/O.
    pub fn close_with_status(&self, cause: Status) {
        self.0.close(cause);
    }
    /// Open a call. A grpc-timeout header applies to the whole call in both runtimes.
    pub async fn open(&self, path: &str, metadata: Metadata) -> Result<Call, Status> {
        self.open_inner(path, metadata, false).await
    }
    pub(crate) async fn open_inner(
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
            .emit_live(
                Frame::meta_with_policy(id, &call.metadata, end, &self.0.policy)?,
                &call.receiver.closed,
            )
            .await?;
        if let Some(frame) = self.0.advertise(id)
            && let Err(error) = self.0.emit_live(frame, &call.receiver.closed).await
            && call.receiver.closed.borrow().is_none()
        {
            return Err(error);
        }
        if let Some(timeout) = call
            .metadata
            .get("grpc-timeout")
            .and_then(streams::parse_timeout)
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
