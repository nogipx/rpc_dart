// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Cross-platform gzip for rpc_rust. Register the codec once at application startup.
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use rpc_rust::{RpcCompressionCodec, RpcGrpcCompression, Status};
use std::{
    io::{Read, Write},
    sync::Arc,
};

pub struct RpcGzipCodec;
impl RpcGzipCodec {
    /// Register gzip for subsequent RPC calls and advertise it to peers.
    pub fn register() {
        RpcGrpcCompression::register("gzip", Arc::new(Self));
    }
}

impl RpcCompressionCodec for RpcGzipCodec {
    fn compress(&self, bytes: &[u8]) -> Result<Vec<u8>, Status> {
        let mut writer = GzEncoder::new(Vec::new(), Compression::default());
        writer.write_all(bytes)?;
        Ok(writer.finish()?)
    }
    fn decompress(&self, bytes: &[u8], limit: usize) -> Result<Vec<u8>, Status> {
        let mut output = Vec::new();
        MultiGzDecoder::new(bytes)
            .take((limit as u64).saturating_add(1))
            .read_to_end(&mut output)
            .map_err(|_| Status::new(13, "Invalid gzip payload"))?;
        if output.len() > limit {
            return Err(Status::new(8, "Decompressed message too large"));
        }
        Ok(output)
    }
}
