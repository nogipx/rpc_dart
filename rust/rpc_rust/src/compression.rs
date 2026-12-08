// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::Status;
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use std::{
    borrow::Cow,
    io::{Read, Write},
    sync::{Arc, LazyLock, RwLock},
};

pub trait RpcCompressionCodec: Send + Sync {
    fn compress(&self, bytes: &[u8]) -> Result<Vec<u8>, Status>;
    fn decompress(&self, bytes: &[u8], max_output_bytes: usize) -> Result<Vec<u8>, Status>;
}
pub struct RpcGzipCodec;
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
            .map_err(|_| Status::invalid("Invalid gzip payload"))?;
        if output.len() > limit {
            return Err(Status::limit("Decompressed message too large"));
        }
        Ok(output)
    }
}
type Registry = Vec<(String, Arc<dyn RpcCompressionCodec>)>;
static CODECS: LazyLock<RwLock<Registry>> =
    LazyLock::new(|| RwLock::new(vec![("gzip".into(), Arc::new(RpcGzipCodec))]));
pub struct RpcGrpcCompression;
impl RpcGrpcCompression {
    pub fn register(name: &str, codec: Arc<dyn RpcCompressionCodec>) {
        let name = name.trim().to_ascii_lowercase();
        let mut codecs = CODECS.write().unwrap();
        if let Some((_, current)) = codecs.iter_mut().find(|(k, _)| k == &name) {
            *current = codec;
        } else {
            codecs.push((name, codec));
        }
    }
    pub fn unregister(name: &str) {
        CODECS
            .write()
            .unwrap()
            .retain(|(k, _)| !name.trim().eq_ignore_ascii_case(k));
    }
    pub fn supported_encodings() -> Vec<String> {
        std::iter::once("identity".into())
            .chain(CODECS.read().unwrap().iter().map(|(k, _)| k.clone()))
            .collect()
    }
    pub fn accept_encoding_header() -> String {
        Self::supported_encodings().join(",")
    }
    pub fn request_encoding() -> Option<String> {
        let codecs = CODECS.read().unwrap();
        codecs
            .iter()
            .find(|(k, _)| k == "gzip")
            .or_else(|| codecs.first())
            .map(|(k, _)| k.clone())
    }
    fn lookup(name: &str) -> Result<Arc<dyn RpcCompressionCodec>, Status> {
        CODECS
            .read()
            .unwrap()
            .iter()
            .find(|(k, _)| name.trim().eq_ignore_ascii_case(k))
            .map(|(_, c)| c.clone())
            .ok_or_else(|| Status::new(12, format!("Unsupported grpc-encoding: {name}")))
    }
    pub fn is_identity(name: Option<&str>) -> bool {
        name.is_none_or(|v| v.trim().eq_ignore_ascii_case("identity"))
    }
    pub fn is_supported(name: &str) -> bool {
        Self::is_identity(Some(name)) || Self::lookup(name).is_ok()
    }
    pub fn select_response_encoding(header: Option<&str>) -> Option<String> {
        header?
            .split(',')
            .map(str::trim)
            .find(|v| !Self::is_identity(Some(v)) && Self::is_supported(v))
            .map(str::to_ascii_lowercase)
    }
    pub fn compress_if_smaller<'a>(
        bytes: &'a [u8],
        name: Option<&str>,
    ) -> Result<Cow<'a, [u8]>, Status> {
        if Self::is_identity(name) {
            return Ok(Cow::Borrowed(bytes));
        }
        let name = name.unwrap();
        let codec = Self::lookup(name)?;
        if bytes.len() <= 20 && name.trim().eq_ignore_ascii_case("gzip") {
            return Ok(Cow::Borrowed(bytes));
        }
        let encoded = codec.compress(bytes)?;
        if encoded.len() < bytes.len() {
            Ok(Cow::Owned(encoded))
        } else {
            Ok(Cow::Borrowed(bytes))
        }
    }
    pub fn decompress(bytes: &[u8], name: &str, limit: usize) -> Result<Vec<u8>, Status> {
        let output = if Self::is_identity(Some(name)) {
            if bytes.len() > limit {
                return Err(Status::limit("Message too large"));
            }
            bytes.to_vec()
        } else {
            Self::lookup(name)?.decompress(bytes, limit)?
        };
        if output.len() > limit {
            return Err(Status::limit("Decompressed message too large"));
        }
        Ok(output)
    }
}
