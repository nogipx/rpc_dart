// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Metadata, Status,
    connection::Connection,
    status::decode_message,
    wire::{Frame, MAX_MESSAGE, message},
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
    budget: Option<OwnedSemaphorePermit>,
}
impl Packet {
    pub fn new(
        conn: &Arc<Connection>,
        id: u32,
        data: Bytes,
        metadata: Option<Metadata>,
        end: bool,
        budget: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            connection: Arc::downgrade(conn),
            id,
            credit: data.len(),
            data,
            metadata,
            end,
            budget: Some(budget),
        }
    }
}
impl Drop for Packet {
    fn drop(&mut self) {
        if self.credit > 0
            && let Some(conn) = self.connection.upgrade()
        {
            conn.consumed(self.id, self.credit, self.end);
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
        });
        Self {
            metadata,
            sender: MessageSender {
                connection,
                id,
                ended: false,
                closed: closed.clone(),
                _guard: guard.clone(),
            },
            receiver: MessageReceiver {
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
        self.sender
            .connection
            .terminate(self.sender.id, Status::new(1, "Call cancelled"));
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
}
impl Drop for CallGuard {
    fn drop(&mut self) {
        self.connection
            .terminate(self.id, Status::new(1, "Call dropped"));
    }
}

/// Outbound request or response messages, in send order.
pub struct MessageSender {
    connection: Arc<Connection>,
    pub(crate) id: u32,
    ended: bool,
    closed: watch::Receiver<Option<Status>>,
    _guard: Arc<CallGuard>,
}
impl MessageSender {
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
        self.connection
            .data(
                Frame::data(self.id, message(bytes)?, false),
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
                Frame::data(self.id, message(bytes)?, true),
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
            .emit(Frame::data(self.id, Bytes::new(), true))
            .await?;
        self.ended = true;
        Ok(())
    }
    /// Send initial response metadata.
    pub async fn headers(&mut self, headers: Metadata) -> Result<(), Status> {
        self.live()?;
        if self.connection.role.owns(self.id)
            || headers.path.is_some()
            || headers.get("grpc-status").is_some()
        {
            return Err(Status::new(3, "Expected response headers"));
        }
        self.connection
            .emit(Frame::meta(self.id, &headers, false)?)
            .await
    }
    /// Finish the responder's stream with its gRPC status.
    pub async fn finish(&mut self, status: Status) -> Result<(), Status> {
        self.live()?;
        if self.connection.role.owns(self.id) {
            return Err(Status::new(9, "Only a responder sends trailers"));
        }
        let permit = self
            .connection
            .output
            .reserve()
            .await
            .map_err(|_| Status::closed())?;
        if !self.connection.end(self.id, status.clone()) {
            return Err(Status::closed());
        }
        permit.send(self.connection.terminal(self.id, &status));
        self.ended = true;
        Ok(())
    }
}

/// Reassembles gRPC messages even when the channel splits or batches them.
pub struct MessageReceiver {
    rx: mpsc::Receiver<Packet>,
    pub(crate) closed: watch::Receiver<Option<Status>>,
    _guard: Arc<CallGuard>,
    buffer: BytesMut,
    buffer_budget: Option<OwnedSemaphorePermit>,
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
                match self.buffer[0] {
                    0 => {}
                    1 => return Err(Status::new(12, "Compressed messages are unsupported")),
                    _ => return Err(Status::invalid("Invalid gRPC compression flag")),
                }
                let len = u32::from_be_bytes(self.buffer[1..5].try_into().unwrap()) as usize;
                if len > MAX_MESSAGE {
                    return Err(Status::limit("RPC message too large"));
                }
                if self.buffer.len() >= 5 + len {
                    self.buffer.advance(5);
                    if let Some(budget) = &mut self.buffer_budget {
                        drop(budget.split(5 + len));
                    }
                    return Ok(Some(self.buffer.split_to(len).freeze()));
                }
            }
            if self.ended {
                if !self.buffer.is_empty() {
                    return Err(Status::invalid("Stream ended within a gRPC message"));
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
                    self.initial = Some(meta);
                }
            }
            if !packet.data.is_empty() {
                let permit = packet
                    .budget
                    .take()
                    .expect("data packet holds a buffer permit");
                if let Some(budget) = &mut self.buffer_budget {
                    budget.merge(permit);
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
    let raw = meta.get("grpc-status")?;
    Some(Status::new(
        raw.parse().unwrap_or(2),
        decode_message(meta.get("grpc-message").unwrap_or("")),
    ))
}
pub(crate) fn parse_timeout(s: &str) -> Option<Duration> {
    let (unit, n) = s.as_bytes().split_last()?;
    if n.is_empty() || n.len() > 8 || !n.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let n: u64 = std::str::from_utf8(n).ok()?.parse().ok()?;
    Some(match unit {
        b'n' => Duration::from_nanos(n),
        b'u' => Duration::from_micros(n),
        b'm' => Duration::from_millis(n),
        b'S' => Duration::from_secs(n),
        b'M' => Duration::from_secs(60 * n),
        b'H' => Duration::from_secs(3600 * n),
        _ => return None,
    })
}
