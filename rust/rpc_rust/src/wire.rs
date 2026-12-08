// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Framing for channel transports (stdio, sockets, and binary WebSocket messages).
use crate::{Role, RpcSecurityPolicy, Status};
use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PREFACE: &[u8; 8] = b"rpcdart\x01";
pub const MAX_MESSAGE: usize = 16 * 1024 * 1024;

/// Headers preserve their order and may repeat. The opening path has a separate wire field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub path: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl Metadata {
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.headers.retain(|(k, _)| k != name);
        self.push(name, value);
    }
    pub fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    pub fn push(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.headers.push((name.into(), value.into()));
    }
    fn encode(&self, policy: &RpcSecurityPolicy) -> Result<Bytes, Status> {
        policy.validate_metadata(self)?;
        let mut b = Vec::new();
        match &self.path {
            Some(p) => {
                varint(&mut b, p.len() + 1);
                b.extend(p.bytes());
            }
            None => b.push(0),
        }
        varint(&mut b, self.headers.len());
        for (k, v) in &self.headers {
            for s in [k, v] {
                varint(&mut b, s.len());
                b.extend(s.bytes());
            }
        }
        if b.len() > policy.max_metadata_bytes {
            return Err(Status::limit("Metadata too large"));
        }
        Ok(b.into())
    }
    fn decode(mut b: &[u8], policy: &RpcSecurityPolicy, response: bool) -> Result<Self, Status> {
        let len = take_varint(&mut b)?;
        let path = if len == 0 {
            None
        } else {
            Some(take_string(&mut b, len - 1)?)
        };
        let count = take_varint(&mut b)?;
        if count > policy.max_headers && !response {
            return Err(Status::limit("Too many headers"));
        }
        let mut metadata = Self {
            path,
            headers: Vec::new(),
        };
        for _ in 0..count {
            let len = take_varint(&mut b)?;
            let name = take_string(&mut b, len)?;
            let len = take_varint(&mut b)?;
            metadata.push(name, take_string(&mut b, len)?);
        }
        if !b.is_empty() {
            return Err(Status::invalid("Trailing metadata bytes"));
        }
        if let Err(err) = policy.validate_metadata(&metadata) {
            if response && let Some(status) = policy.status_only(&metadata) {
                return Ok(status);
            }
            return Err(err);
        }
        Ok(metadata)
    }
}

fn varint(out: &mut Vec<u8>, mut n: usize) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}
fn take_varint(b: &mut &[u8]) -> Result<usize, Status> {
    let mut value = 0u32;
    for shift in [0, 7, 14, 21, 28] {
        let (&first, rest) = b
            .split_first()
            .ok_or_else(|| Status::invalid("Missing metadata length"))?;
        if shift == 28 && first > 15 {
            break;
        }
        *b = rest;
        value |= u32::from(first & 127) << shift;
        if first < 128 {
            return Ok(value as usize);
        }
    }
    Err(Status::invalid("Invalid metadata length"))
}
fn take_string(b: &mut &[u8], n: usize) -> Result<String, Status> {
    let (s, rest) = b
        .split_at_checked(n)
        .ok_or_else(|| Status::invalid("Truncated metadata"))?;
    *b = rest;
    let s = std::str::from_utf8(s).map_err(|_| Status::invalid("Invalid UTF-8 metadata"))?;
    Ok(s.strip_prefix('\u{feff}').unwrap_or(s).to_owned())
}

pub(crate) struct Frame {
    pub id: u32,
    pub flags: u8,
    pub payload: Bytes,
}

impl Frame {
    pub fn data(id: u32, payload: Bytes, end: bool) -> Self {
        Self {
            id,
            flags: u8::from(end),
            payload,
        }
    }
    pub fn meta(id: u32, metadata: &Metadata, end: bool) -> Result<Self, Status> {
        Self::meta_with_policy(id, metadata, end, &RpcSecurityPolicy::default())
    }
    pub fn meta_with_policy(
        id: u32,
        metadata: &Metadata,
        end: bool,
        policy: &RpcSecurityPolicy,
    ) -> Result<Self, Status> {
        Ok(Self {
            id,
            flags: 2 | u8::from(end),
            payload: metadata.encode(policy)?,
        })
    }
    pub fn metadata(
        &self,
        policy: &RpcSecurityPolicy,
        response: bool,
    ) -> Result<Option<Metadata>, Status> {
        (self.flags & 2 != 0)
            .then(|| Metadata::decode(&self.payload, policy, response))
            .transpose()
    }
    pub fn end(&self) -> bool {
        self.flags & 1 != 0
    }
    pub async fn read(
        r: &mut (impl AsyncRead + Unpin),
        policy: &RpcSecurityPolicy,
    ) -> Result<Self, Status> {
        let mut h = [0; 9];
        r.read_exact(&mut h).await?;
        let len = u32::from_be_bytes(h[5..9].try_into().unwrap()) as usize;
        let limit = if h[4] & 2 != 0 {
            policy.max_metadata_bytes
        } else {
            policy.effective_max_buffered_bytes()
        };
        if len > limit {
            return Err(Status::limit("Channel frame exceeds size limit"));
        }
        let mut payload = vec![0; len];
        r.read_exact(&mut payload).await?;
        Ok(Self {
            id: u32::from_be_bytes(h[..4].try_into().unwrap()),
            flags: h[4],
            payload: payload.into(),
        })
    }
    pub async fn write(&self, w: &mut (impl AsyncWrite + Unpin)) -> Result<(), Status> {
        let mut h = [0; 9];
        h[..4].copy_from_slice(&self.id.to_be_bytes());
        h[4] = self.flags;
        h[5..].copy_from_slice(&(self.payload.len() as u32).to_be_bytes());
        w.write_all(&h).await?;
        w.write_all(&self.payload).await?;
        w.flush().await?;
        Ok(())
    }
}

pub(crate) fn message(bytes: &[u8], encoding: Option<&str>, limit: usize) -> Result<Bytes, Status> {
    if bytes.len() > limit {
        return Err(Status::limit("RPC message too large"));
    }
    let bytes = crate::RpcGrpcCompression::compress_if_smaller(bytes, encoding)?;
    crate::RpcMessageFrame::encode(&bytes, matches!(bytes, std::borrow::Cow::Owned(_)))
}

pub(crate) async fn handshake(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    role: Role,
) -> Result<(), Status> {
    if role == Role::Client {
        w.write_all(PREFACE).await?;
        w.flush().await?;
    }
    let mut peer = [0; 8];
    r.read_exact(&mut peer).await?;
    if peer[..7] != PREFACE[..7] {
        return Err(Status::new(2, "Unexpected channel preface"));
    }
    if peer[7] != PREFACE[7] {
        return Err(Status::new(9, "Incompatible channel version"));
    }
    if role == Role::Server {
        w.write_all(PREFACE).await?;
        w.flush().await?;
    }
    Ok(())
}
