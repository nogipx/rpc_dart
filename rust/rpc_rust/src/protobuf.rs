// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Low-level protobuf fields shared by binary RPC contracts.
use crate::Status;
use prost::encoding::{decode_varint, encode_varint};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RpcProtoWireType {
    Varint = 0,
    Fixed64 = 1,
    LengthDelimited = 2,
    Fixed32 = 5,
}

pub struct RpcProtoReader<'a> {
    input: &'a [u8],
}
impl<'a> RpcProtoReader<'a> {
    pub fn new(input: &'a [u8]) -> Self {
        Self { input }
    }
    pub fn at_end(&self) -> bool {
        self.input.is_empty()
    }
    pub fn read_varint(&mut self) -> Result<i64, Status> {
        decode_varint(&mut self.input)
            .map(|v| v as i64)
            .map_err(|e| Status::new(13, e.to_string()))
    }
    pub fn read_tag(&mut self) -> Result<(u32, RpcProtoWireType), Status> {
        let tag = u32::try_from(self.read_varint()?)
            .map_err(|_| Status::invalid("Invalid protobuf tag"))?;
        let kind = match tag & 7 {
            0 => RpcProtoWireType::Varint,
            1 => RpcProtoWireType::Fixed64,
            2 => RpcProtoWireType::LengthDelimited,
            5 => RpcProtoWireType::Fixed32,
            _ => return Err(Status::invalid("Unsupported protobuf wire type")),
        };
        Ok((tag >> 3, kind))
    }
    fn take(&mut self, length: usize) -> Result<&'a [u8], Status> {
        let (field, rest) = self
            .input
            .split_at_checked(length)
            .ok_or_else(|| Status::invalid("Truncated protobuf field"))?;
        self.input = rest;
        Ok(field)
    }
    pub fn read_bytes(&mut self) -> Result<&'a [u8], Status> {
        let length = usize::try_from(self.read_varint()?)
            .map_err(|_| Status::invalid("Invalid protobuf field length"))?;
        self.take(length)
    }
    pub fn read_string(&mut self) -> Result<&'a str, Status> {
        std::str::from_utf8(self.read_bytes()?)
            .map_err(|_| Status::invalid("Invalid protobuf UTF-8"))
    }
    pub fn skip(&mut self, wire: RpcProtoWireType) -> Result<(), Status> {
        match wire {
            RpcProtoWireType::Varint => {
                self.read_varint()?;
            }
            RpcProtoWireType::Fixed64 => {
                self.take(8)?;
            }
            RpcProtoWireType::LengthDelimited => {
                self.read_bytes()?;
            }
            RpcProtoWireType::Fixed32 => {
                self.take(4)?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct RpcProtoWriter(Vec<u8>);
impl RpcProtoWriter {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn write_tag(&mut self, field: u32, kind: RpcProtoWireType) {
        encode_varint(u64::from(field) << 3 | kind as u64, &mut self.0);
    }
    pub fn write_varint(&mut self, value: i64) {
        encode_varint(value as u64, &mut self.0);
    }
    pub fn write_varint_field(&mut self, field: u32, value: i64) {
        self.write_tag(field, RpcProtoWireType::Varint);
        self.write_varint(value);
    }
    pub fn write_bytes_field(&mut self, field: u32, bytes: &[u8]) {
        self.write_tag(field, RpcProtoWireType::LengthDelimited);
        encode_varint(bytes.len() as u64, &mut self.0);
        self.0.extend_from_slice(bytes);
    }
    pub fn write_string_field(&mut self, field: u32, value: &str) {
        self.write_bytes_field(field, value.as_bytes());
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}
