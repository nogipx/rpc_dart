// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{Bytes, Metadata, RpcGrpcCompression, RpcSecurityPolicy, Status, wire::Frame};
use bytes::{BufMut, BytesMut};

pub struct RpcMessageFrame;
pub struct RpcConstants;
impl RpcConstants {
    pub const MESSAGE_PREFIX_SIZE: usize = 5;
    pub const COMPRESSION_FLAG_INDEX: usize = 0;
    pub const MESSAGE_LENGTH_INDEX: usize = 1;
    pub const NO_COMPRESSION: u8 = 0;
    pub const COMPRESSED: u8 = 1;
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RpcMessageHeader {
    pub is_compressed: bool,
    pub message_length: usize,
}
impl RpcMessageFrame {
    pub const PREFIX_SIZE: usize = RpcConstants::MESSAGE_PREFIX_SIZE;
    pub fn encode(bytes: &[u8], compressed: bool) -> Result<Bytes, Status> {
        let length =
            u32::try_from(bytes.len()).map_err(|_| Status::limit("RPC message too large"))?;
        let mut b = BytesMut::with_capacity(Self::PREFIX_SIZE + bytes.len());
        b.put_u8(u8::from(compressed));
        b.put_u32(length);
        b.extend_from_slice(bytes);
        Ok(b.freeze())
    }
    pub fn parse_header(bytes: &[u8]) -> Result<RpcMessageHeader, Status> {
        let header = bytes
            .get(..5)
            .ok_or_else(|| Status::invalid("Incomplete gRPC message header"))?;
        if header[0] > 1 {
            return Err(Status::invalid("Invalid gRPC compression flag"));
        }
        Ok(RpcMessageHeader {
            is_compressed: header[0] == 1,
            message_length: u32::from_be_bytes(header[1..5].try_into().unwrap()) as usize,
        })
    }
}
/// Incremental decoder for the five-byte gRPC message envelope.
pub struct RpcMessageParser {
    buffer: BytesMut,
    policy: RpcSecurityPolicy,
    encoding: Option<String>,
    emit_framed: bool,
}
impl RpcMessageParser {
    pub fn new(policy: RpcSecurityPolicy, encoding: Option<String>, emit_framed: bool) -> Self {
        Self {
            buffer: BytesMut::new(),
            policy,
            encoding,
            emit_framed,
        }
    }
    pub fn holds_partial_frame(&self) -> bool {
        !self.buffer.is_empty()
    }
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Bytes>, Status> {
        let result = self.parse(data);
        if result.is_err() {
            self.buffer = BytesMut::new();
        }
        result
    }
    fn parse(&mut self, data: &[u8]) -> Result<Vec<Bytes>, Status> {
        if self.buffer.len().saturating_add(data.len()) > self.policy.effective_max_buffered_bytes()
        {
            return Err(Status::limit("gRPC frame buffer overflow"));
        }
        self.buffer.extend_from_slice(data);
        let mut output = Vec::new();
        while self.buffer.len() >= 5 {
            let header = RpcMessageFrame::parse_header(&self.buffer)?;
            if header.message_length > self.policy.max_message_length_bytes {
                return Err(Status::limit("RPC message too large"));
            }
            let length = header
                .message_length
                .checked_add(5)
                .ok_or_else(|| Status::limit("RPC message too large"))?;
            if self.buffer.len() < length {
                break;
            }
            if output.len() >= self.policy.max_messages_per_chunk {
                return Err(Status::limit("Too many messages in one chunk"));
            }
            let frame = self.buffer.split_to(length).freeze();
            let bytes = if header.is_compressed {
                if let Some(encoding) = &self.encoding {
                    if RpcGrpcCompression::is_identity(Some(encoding)) {
                        return Err(Status::invalid("Compressed message with identity encoding"));
                    }
                    let body = RpcGrpcCompression::decompress(
                        &frame[5..],
                        encoding,
                        self.policy.max_message_length_bytes,
                    )?;
                    if self.emit_framed {
                        RpcMessageFrame::encode(&body, false)?
                    } else {
                        body.into()
                    }
                } else {
                    frame
                }
            } else if self.emit_framed {
                frame
            } else {
                frame.slice(5..)
            };
            output.push(bytes);
        }
        Ok(output)
    }
}

#[derive(Clone, Debug)]
pub struct RpcDecodedFrame {
    pub stream_id: u32,
    pub end_of_stream: bool,
    pub payload: Option<Bytes>,
    pub metadata: Option<Metadata>,
}
pub struct RpcChannelFrame;
impl RpcChannelFrame {
    pub const HEADER_SIZE: usize = 9;
    pub const FLAG_METADATA: u8 = 2;
    pub const PREFACE: &'static [u8; 8] = crate::wire::PREFACE;
    pub const PROTOCOL_VERSION: u8 = 1;
    pub fn encode_data(id: u32, payload: Bytes, end: bool) -> Result<Bytes, Status> {
        Self::encode(Frame::data(id, payload, end))
    }
    pub fn encode_end_of_stream(id: u32) -> Bytes {
        Self::encode_data(id, Bytes::new(), true).expect("empty payload fits")
    }
    pub fn encode_metadata(
        id: u32,
        metadata: &Metadata,
        end: bool,
        policy: &RpcSecurityPolicy,
    ) -> Result<Bytes, Status> {
        Self::encode(Frame::meta_with_policy(id, metadata, end, policy)?)
    }
    fn encode(frame: Frame) -> Result<Bytes, Status> {
        let length = u32::try_from(frame.payload.len())
            .map_err(|_| Status::limit("Channel frame too large"))?;
        let mut b = BytesMut::with_capacity(Self::HEADER_SIZE + frame.payload.len());
        b.put_u32(frame.id);
        b.put_u8(frame.flags);
        b.put_u32(length);
        b.extend_from_slice(&frame.payload);
        Ok(b.freeze())
    }
    fn parts(data: &Bytes, policy: &RpcSecurityPolicy) -> Result<Option<(Frame, usize)>, Status> {
        if data.len() < Self::HEADER_SIZE {
            return Ok(None);
        }
        let length = u32::from_be_bytes(data[5..9].try_into().unwrap()) as usize;
        let flags = data[4];
        if length > policy.effective_max_buffered_bytes()
            || (flags & Self::FLAG_METADATA != 0 && length > policy.max_metadata_bytes)
        {
            return Err(Status::limit("Channel frame too large"));
        }
        let end = length
            .checked_add(Self::HEADER_SIZE)
            .ok_or_else(|| Status::limit("Channel frame too large"))?;
        if end > data.len() {
            return Ok(None);
        }
        Ok(Some((
            Frame {
                id: u32::from_be_bytes(data[..4].try_into().unwrap()),
                flags,
                payload: data.slice(9..end),
            },
            end,
        )))
    }
    fn decoded(frame: Frame, policy: &RpcSecurityPolicy) -> Result<RpcDecodedFrame, Status> {
        let meta = frame.metadata(policy, false)?;
        Ok(RpcDecodedFrame {
            stream_id: frame.id,
            end_of_stream: frame.end(),
            payload: meta.is_none().then_some(frame.payload),
            metadata: meta,
        })
    }
    pub fn decode(
        data: &Bytes,
        policy: &RpcSecurityPolicy,
    ) -> Result<Option<RpcDecodedFrame>, Status> {
        Self::parts(data, policy)?
            .map(|(f, _)| Self::decoded(f, policy))
            .transpose()
    }
    pub fn decode_all(
        data: &Bytes,
        policy: &RpcSecurityPolicy,
        mut on_malformed_metadata: Option<&mut dyn FnMut(u32)>,
    ) -> Result<(Vec<RpcDecodedFrame>, usize), Status> {
        let mut count = 0;
        let mut out = Vec::new();
        while let Some((frame, n)) = Self::parts(&data.slice(count..), policy)? {
            let id = frame.id;
            match Self::decoded(frame, policy) {
                Ok(frame) => out.push(frame),
                Err(e) => {
                    if let Some(report) = &mut on_malformed_metadata {
                        report(id);
                    } else {
                        return Err(e);
                    }
                }
            }
            count += n;
        }
        Ok((out, count))
    }
}
