// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::{
    Bytes, Role, RpcDecodedFrame, RpcSecurityPolicy, Status,
    wire::{self, Frame},
};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub enum RpcChannelEvent {
    Message(RpcDecodedFrame),
    StreamError { stream_id: u32, status: Status },
    Discarded { stream_id: u32, bytes: usize },
}
/// Events supplied by an already negotiated frame transport.
pub enum FrameEvent {
    Frame(Frame),
    /// The transport rejected a stream without closing the connection.
    Refused(u32, Status),
    /// Bytes consumed while skipping the body of a refused data frame.
    Discarded(u32, usize),
}
/// Tracks partial reads across cancelled receives and never allocates a refused frame.
pub(crate) struct FrameReader<R> {
    reader: R,
    cap: usize,
    metadata_cap: usize,
    close_oversize: bool,
    header: [u8; 9],
    header_len: usize,
    body: Vec<u8>,
    body_len: usize,
    skip: usize,
    skip_id: u32,
    peak: usize,
}
impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(reader: R, policy: &RpcSecurityPolicy, close_oversize: bool) -> Self {
        Self {
            reader,
            cap: policy.effective_max_buffered_bytes(),
            metadata_cap: policy.max_metadata_bytes,
            close_oversize,
            header: [0; 9],
            header_len: 0,
            body: vec![],
            body_len: 0,
            skip: 0,
            skip_id: 0,
            peak: 0,
        }
    }
    pub async fn read(&mut self) -> Result<FrameEvent, Status> {
        if self.skip > 0 {
            let mut chunk = [0; 8192];
            let length = self.skip.min(chunk.len());
            let n = self.reader.read(&mut chunk[..length]).await?;
            if n == 0 {
                return Err(Status::closed());
            }
            self.skip -= n;
            return Ok(FrameEvent::Discarded(self.skip_id, n));
        }
        while self.header_len < 9 {
            let n = self
                .reader
                .read(&mut self.header[self.header_len..])
                .await?;
            if n == 0 {
                return Err(Status::closed());
            }
            self.header_len += n;
        }
        let id = u32::from_be_bytes(self.header[..4].try_into().unwrap());
        let flags = self.header[4];
        let len = u32::from_be_bytes(self.header[5..].try_into().unwrap()) as usize;
        if len > self.cap || (flags & 2 != 0 && len > self.metadata_cap) {
            let status = Status::limit("Channel frame exceeds size limit");
            if self.close_oversize {
                return Err(status);
            }
            self.skip = len;
            self.skip_id = id;
            self.header_len = 0;
            return Ok(FrameEvent::Refused(id, status));
        }
        // Grow only as data arrives. A five-byte prefix alone must not reserve
        // every byte that an incomplete frame declares.
        while self.body_len < len {
            let upto = self.body_len.saturating_add(16 * 1024).min(len);
            self.body.resize(upto, 0);
            let n = self
                .reader
                .read(&mut self.body[self.body_len..upto])
                .await?;
            if n == 0 {
                return Err(Status::closed());
            }
            self.body_len += n;
            self.peak = self.peak.max(9 + self.body_len);
        }
        self.header_len = 0;
        self.body_len = 0;
        Ok(FrameEvent::Frame(Frame {
            id,
            flags,
            payload: std::mem::take(&mut self.body).into(),
        }))
    }
}
/// A framed channel for transport authors. Connect completes the shared v1 preface.
pub struct RpcFrameMultiplexedChannel<R, W> {
    read: FrameReader<R>,
    writer: W,
    role: Role,
    policy: RpcSecurityPolicy,
    closed: bool,
}
impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> RpcFrameMultiplexedChannel<R, W> {
    pub async fn connect(
        mut reader: R,
        mut writer: W,
        role: Role,
        policy: RpcSecurityPolicy,
        close_on_oversized: Option<bool>,
        preface_timeout: Option<Duration>,
    ) -> Result<Self, Status> {
        policy.validate()?;
        let handshake = wire::handshake(&mut reader, &mut writer, role);
        if let Some(timeout) = preface_timeout {
            tokio::select! {
                result = handshake => result?,
                _ = runtime::sleep(timeout) => {
                    return Err(Status::new(14, "RPC preface timed out"));
                }
            }
        } else {
            handshake.await?;
        }
        Ok(Self {
            read: FrameReader::new(
                reader,
                &policy,
                close_on_oversized.unwrap_or(role == Role::Server),
            ),
            writer,
            role,
            policy,
            closed: false,
        })
    }
    pub fn peak_reassembly_bytes(&self) -> usize {
        self.read.peak
    }
    pub fn is_closed(&self) -> bool {
        self.closed
    }
    pub fn role(&self) -> Role {
        self.role
    }
    pub async fn close(&mut self) -> Result<(), Status> {
        self.closed = true;
        self.writer.shutdown().await?;
        Ok(())
    }
    pub async fn send(&mut self, message: RpcDecodedFrame) -> Result<(), Status> {
        if self.closed {
            return Err(Status::closed());
        }
        let frame = match (message.metadata, message.payload) {
            (Some(meta), None) => Frame::meta_with_policy(
                message.stream_id,
                &meta,
                message.end_of_stream,
                &self.policy,
            )?,
            (None, payload) => Frame::data(
                message.stream_id,
                payload.unwrap_or_default(),
                message.end_of_stream,
            ),
            _ => {
                return Err(Status::new(
                    3,
                    "Channel frame contains both metadata and data",
                ));
            }
        };
        let result = frame.write(&mut self.writer).await;
        if result.is_err() {
            self.closed = true;
        }
        result
    }
    pub async fn recv(&mut self) -> Result<RpcChannelEvent, Status> {
        if self.closed {
            return Err(Status::closed());
        }
        let event = match self.read.read().await {
            Ok(event) => event,
            Err(e) => {
                let _ = self.close().await;
                return Err(e);
            }
        };
        Ok(match event {
            FrameEvent::Refused(stream_id, status) => {
                RpcChannelEvent::StreamError { stream_id, status }
            }
            FrameEvent::Discarded(stream_id, bytes) => {
                RpcChannelEvent::Discarded { stream_id, bytes }
            }
            FrameEvent::Frame(f) => {
                let metadata = match f.metadata(&self.policy, self.role.owns(f.id)) {
                    Ok(meta) => meta,
                    Err(status) if !self.read.close_oversize => {
                        return Ok(RpcChannelEvent::StreamError {
                            stream_id: f.id,
                            status,
                        });
                    }
                    Err(status) => {
                        let _ = self.close().await;
                        return Err(status);
                    }
                };
                let end = f.end();
                let payload: Option<Bytes> = metadata.is_none().then_some(f.payload);
                RpcChannelEvent::Message(RpcDecodedFrame {
                    stream_id: f.id,
                    end_of_stream: end,
                    payload,
                    metadata,
                })
            }
        })
    }
}
