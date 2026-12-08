// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Metadata, RpcGrpcCompression, Status,
    rpc::transports::connection::Connection,
    wire::{Frame, message},
};
use bytes::{Buf, Bytes, BytesMut};
use std::{
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};

pub(crate) struct Packet {
    connection: Weak<Connection>,
    id: u32,
    data: Bytes,
    metadata: Option<Metadata>,
    end: bool,
    credit: usize,
    budget: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
    events: OwnedSemaphorePermit,
}
impl Packet {
    pub fn new(
        conn: &Arc<Connection>,
        id: u32,
        data: Bytes,
        metadata: Option<Metadata>,
        end: bool,
        budget: (OwnedSemaphorePermit, OwnedSemaphorePermit),
        events: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            connection: Arc::downgrade(conn),
            id,
            credit: data.len(),
            data,
            metadata,
            end,
            budget: Some(budget),
            events,
        }
    }
}
impl Drop for Packet {
    fn drop(&mut self) {
        if self.credit > 0
            && let Some(conn) = self.connection.upgrade()
        {
            conn.consumed(
                self.id,
                self.credit,
                self.end,
                Some(self.events.semaphore()),
            );
        }
    }
}

/// One multiplexed call. Borrow the two halves separately for full-duplex streaming.
/// Dropping an unfinished call notifies its peer.
pub struct Call {
    /// Opening request metadata, including the method path.
    pub metadata: Metadata,
    pub sender: MessageSender,
    pub receiver: MessageReceiver,
}
impl Call {
    pub(crate) fn new(
        connection: Arc<Connection>,
        id: u32,
        metadata: Metadata,
        rx: mpsc::Receiver<Packet>,
        closed: watch::Receiver<Option<Status>>,
    ) -> Self {
        let guard = Arc::new(CallGuard {
            connection: connection.clone(),
            id,
            closed: closed.clone(),
        });
        let request_encoding = metadata.get("grpc-encoding").map(str::to_owned);
        let (send_encoding, receive_encoding) = if connection.role.owns(id) {
            (request_encoding, None)
        } else {
            let response = connection
                .compression
                .load(std::sync::atomic::Ordering::Relaxed)
                .then(|| {
                    RpcGrpcCompression::select_response_encoding(
                        metadata.get("grpc-accept-encoding"),
                    )
                })
                .flatten();
            (response, request_encoding)
        };
        Self {
            metadata,
            sender: MessageSender {
                encoding: send_encoding,
                headers_sent: false,
                connection,
                id,
                ended: false,
                closed: closed.clone(),
                _guard: guard.clone(),
            },
            receiver: MessageReceiver {
                chunks_read: 0,
                encoding: receive_encoding,
                rx,
                closed,
                buffer: BytesMut::new(),
                buffer_budget: None,
                ended: false,
                initial: None,
                trailers: None,
                _guard: guard,
            },
        }
    }
    /// End both halves immediately and signal the peer.
    pub fn cancel(&self) {
        self.sender.connection.terminate(
            self.sender.id,
            &self.sender.closed,
            Status::new(1, "Call cancelled"),
        );
    }
    /// Wait for cancellation, deadline, disconnection, or final status even after a request half-close.
    pub async fn closed(&self) -> Status {
        let mut closed = self.receiver.closed.clone();
        let result = closed.wait_for(Option::is_some).await;
        result
            .ok()
            .and_then(|v| v.clone())
            .unwrap_or_else(Status::closed)
    }
}
struct CallGuard {
    connection: Arc<Connection>,
    id: u32,
    closed: watch::Receiver<Option<Status>>,
}
impl Drop for CallGuard {
    fn drop(&mut self) {
        self.connection
            .terminate(self.id, &self.closed, Status::new(1, "Call dropped"));
    }
}

/// Outbound request or response messages, in send order.
pub struct MessageSender {
    encoding: Option<String>,
    headers_sent: bool,
    connection: Arc<Connection>,
    pub(crate) id: u32,
    ended: bool,
    closed: watch::Receiver<Option<Status>>,
    _guard: Arc<CallGuard>,
}
impl MessageSender {
    pub(crate) fn bind(&self) {
        self.connection.bind(self.id, &self.closed);
    }
    fn live(&self) -> Result<(), Status> {
        if self.ended {
            return Err(Status::new(9, "Send half already closed"));
        }
        if let Some(status) = self.closed.borrow().as_ref() {
            return Err(if status.code == 0 {
                Status::new(9, "Call already completed")
            } else {
                status.clone()
            });
        }
        Ok(())
    }
    /// Send one binary RPC message. The contract chooses the payload codec.
    pub async fn send(&mut self, bytes: &[u8]) -> Result<(), Status> {
        self.live()?;
        if !self.connection.role.owns(self.id) && !self.headers_sent && self.encoding.is_some() {
            let mut metadata = Metadata::default();
            metadata.push("content-type", "application/grpc");
            self.headers(metadata).await?;
        }
        self.connection
            .data(
                Frame::data(
                    self.id,
                    message(
                        bytes,
                        self.encoding.as_deref(),
                        self.connection.policy.max_message_length_bytes,
                    )?,
                    false,
                ),
                self.closed.clone(),
            )
            .await
    }
    /// Send the final request in the same frame as the caller's half-close.
    pub async fn send_last(&mut self, bytes: &[u8]) -> Result<(), Status> {
        self.live()?;
        if !self.connection.role.owns(self.id) {
            return Err(Status::new(9, "A responder finishes with trailers"));
        }
        self.connection
            .data(
                Frame::data(
                    self.id,
                    message(
                        bytes,
                        self.encoding.as_deref(),
                        self.connection.policy.max_message_length_bytes,
                    )?,
                    true,
                ),
                self.closed.clone(),
            )
            .await?;
        self.ended = true;
        Ok(())
    }
    /// Close a request stream without sending another message.
    pub async fn half_close(&mut self) -> Result<(), Status> {
        self.live()?;
        if !self.connection.role.owns(self.id) {
            return Err(Status::new(9, "A responder finishes with trailers"));
        }
        self.connection
            .emit_live(Frame::data(self.id, Bytes::new(), true), &self.closed)
            .await?;
        self.ended = true;
        Ok(())
    }
    /// Send initial response metadata.
    pub async fn headers(&mut self, mut headers: Metadata) -> Result<(), Status> {
        self.live()?;
        if self.headers_sent
            || self.connection.role.owns(self.id)
            || headers.path.is_some()
            || headers.get("grpc-status").is_some()
        {
            return Err(Status::new(3, "Expected response headers"));
        }
        if let Some(name) = headers.get("grpc-encoding") {
            if !RpcGrpcCompression::is_supported(name) {
                return Err(Status::new(12, "Unsupported response grpc-encoding"));
            }
            self.encoding = Some(name.into());
        } else if let Some(name) = &self.encoding {
            headers.push("grpc-encoding", name);
        }
        self.connection
            .emit_live(
                Frame::meta_with_policy(self.id, &headers, false, &self.connection.policy)?,
                &self.closed,
            )
            .await?;
        self.headers_sent = true;
        Ok(())
    }
    /// Finish the responder's stream with its gRPC status.
    pub async fn finish(&mut self, status: Status) -> Result<(), Status> {
        self.finish_with_trailers(status, Metadata::default()).await
    }
    pub async fn finish_with_trailers(
        &mut self,
        status: Status,
        mut trailers: Metadata,
    ) -> Result<(), Status> {
        self.live()?;
        if self.connection.role.owns(self.id) {
            return Err(Status::new(9, "Only a responder sends trailers"));
        }
        let limit = self.connection.policy.max_header_value_bytes;
        let mut meta = status.trailers_with_limits(limit, limit);
        trailers.headers.retain(|(k, _)| {
            !matches!(
                k.as_str(),
                "grpc-status" | "grpc-message" | "grpc-status-details-bin"
            )
        });
        meta.headers.extend(trailers.headers);
        let frame = self.connection.trailer_frame(self.id, &meta)?;
        let permit = self
            .connection
            .output
            .reserve()
            .await
            .map_err(|_| Status::closed())?;
        if !self
            .connection
            .end(self.id, status.clone(), Some(&self.closed))
        {
            return Err(Status::closed());
        }
        permit.send(frame);
        self.ended = true;
        Ok(())
    }
}

/// Reassembles gRPC messages even when the channel splits or batches them.
pub struct MessageReceiver {
    chunks_read: usize,
    encoding: Option<String>,
    rx: mpsc::Receiver<Packet>,
    pub(crate) closed: watch::Receiver<Option<Status>>,
    _guard: Arc<CallGuard>,
    buffer: BytesMut,
    buffer_budget: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
    ended: bool,
    /// Most recently received initial metadata.
    pub initial: Option<Metadata>,
    /// Terminal metadata, including grpc-status-details-bin when supplied by the peer.
    pub trailers: Option<Metadata>,
}
impl MessageReceiver {
    /// Receive the next complete message. A terminal nonzero status is returned as an error.
    pub async fn recv(&mut self) -> Result<Option<Bytes>, Status> {
        loop {
            if self.buffer.len() >= 5 {
                let header = crate::RpcMessageFrame::parse_header(&self.buffer)?;
                let len = header.message_length;
                let policy = &self._guard.connection.policy;
                if len > policy.max_message_length_bytes {
                    return Err(Status::limit("RPC message too large"));
                }
                if self.buffer.len() >= 5 + len {
                    self.chunks_read += 1;
                    if self.chunks_read > policy.max_messages_per_chunk {
                        return Err(Status::limit("Too many messages in one chunk"));
                    }
                    self.buffer.advance(5);
                    if let Some(budget) = &mut self.buffer_budget {
                        drop(budget.0.split(5 + len));
                        drop(budget.1.split(5 + len));
                    }
                    let bytes = self.buffer.split_to(len).freeze();
                    if header.is_compressed {
                        if RpcGrpcCompression::is_identity(self.encoding.as_deref()) {
                            return Err(Status::invalid(
                                "Compressed gRPC payload received without grpc-encoding",
                            ));
                        }
                        return Ok(Some(
                            RpcGrpcCompression::decompress(
                                &bytes,
                                self.encoding.as_deref().unwrap(),
                                policy.max_message_length_bytes,
                            )?
                            .into(),
                        ));
                    }
                    return Ok(Some(bytes));
                }
            }
            if self.ended {
                if !self.buffer.is_empty() {
                    return Err(if self._guard.connection.role.owns(self._guard.id) {
                        crate::response_ended_mid_message()
                    } else {
                        crate::request_ended_mid_message()
                    });
                }
                if let Some(error) = self.closed.borrow().as_ref().filter(|s| s.code != 0) {
                    return Err(error.clone());
                }
                if let Some(error) = self
                    .trailers
                    .as_ref()
                    .and_then(read_status)
                    .filter(|s| s.code != 0)
                {
                    return Err(error);
                }
                return Ok(None);
            }
            let Some(mut packet) = self.rx.recv().await else {
                return Err(self
                    .closed
                    .borrow()
                    .clone()
                    .filter(|s| s.code != 0)
                    .unwrap_or_else(Status::closed));
            };
            if let Some(meta) = packet.metadata.take() {
                if meta.get("grpc-status").is_some() {
                    self.trailers = Some(meta);
                } else {
                    if let Some(name) = meta.get("grpc-encoding") {
                        self.encoding = Some(name.into());
                    }
                    self.initial = Some(meta);
                }
            }
            if !packet.data.is_empty() {
                self.chunks_read = 0;
                let permit = packet
                    .budget
                    .take()
                    .expect("data packet holds a buffer permit");
                if let Some(budget) = &mut self.buffer_budget {
                    budget.0.merge(permit.0);
                    budget.1.merge(permit.1);
                } else {
                    self.buffer_budget = Some(permit);
                }
                self.buffer.extend_from_slice(&packet.data);
            }
            self.ended = packet.end;
        }
    }
    /// A unary half must deliver exactly one complete message and end successfully.
    pub async fn unary(&mut self) -> Result<Bytes, Status> {
        let first = self
            .recv()
            .await?
            .ok_or_else(|| Status::invalid("Expected one message"))?;
        if self.recv().await?.is_some() {
            return Err(Status::invalid("Expected only one message"));
        }
        Ok(first)
    }
}

pub(crate) fn read_status(meta: &Metadata) -> Option<Status> {
    Status::from_trailers(meta)
}
pub(crate) fn parse_timeout(s: &str) -> Option<Duration> {
    let (unit, n) = s.trim().as_bytes().split_last()?;
    if n.is_empty() || n.len() > 8 || !n.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let n: u64 = std::str::from_utf8(n).ok()?.parse().ok()?;
    Some(match unit {
        b'n' => Duration::from_micros((n / 1000).max(u64::from(n > 0))),
        b'u' => Duration::from_micros(n),
        b'm' => Duration::from_millis(n),
        b'S' => Duration::from_secs(n),
        b'M' => Duration::from_secs(60 * n),
        b'H' => Duration::from_secs(3600 * n),
        _ => return None,
    })
}
