// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{Bytes, RpcContext, RpcStream, Status};
use futures_util::{StreamExt, future::BoxFuture, stream};
use std::sync::{Arc, RwLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RpcCallDirection {
    Outbound,
    Inbound,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RpcMethodType {
    Unary,
    ClientStreaming,
    ServerStreaming,
    Bidirectional,
}
impl RpcMethodType {
    pub fn streams_requests(self) -> bool {
        matches!(self, Self::ClientStreaming | Self::Bidirectional)
    }
    pub fn streams_responses(self) -> bool {
        matches!(self, Self::ServerStreaming | Self::Bidirectional)
    }
}
#[derive(Clone)]
pub struct RpcCallInfo {
    pub path: String,
    pub method_type: RpcMethodType,
    pub direction: RpcCallDirection,
    pub context: RpcContext,
}
impl RpcCallInfo {
    pub fn service_name(&self) -> &str {
        self.path
            .trim_start_matches('/')
            .split_once('/')
            .map_or("", |p| p.0)
    }
    pub fn method_name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or("")
    }
}
pub struct RpcDirectObject {
    value: Box<dyn std::any::Any + Send>,
    duplicate: Option<fn(&RpcDirectObject) -> RpcDirectObject>,
}
pub enum RpcValue {
    Encoded(Bytes),
    /// Bytes received under a particular connection's decode budget.
    Received {
        bytes: Bytes,
        max_decoded_items: usize,
    },
    Direct(RpcDirectObject),
}
impl From<Bytes> for RpcValue {
    fn from(bytes: Bytes) -> Self {
        Self::Encoded(bytes)
    }
}
impl From<Vec<u8>> for RpcValue {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Encoded(bytes.into())
    }
}
impl RpcValue {
    pub fn direct<T: Send + 'static>(value: T) -> Self {
        Self::Direct(RpcDirectObject {
            value: Box::new(value),
            duplicate: None,
        })
    }
    pub fn replayable<T: Clone + Send + 'static>(value: T) -> Self {
        fn duplicate<T: Clone + Send + 'static>(v: &RpcDirectObject) -> RpcDirectObject {
            RpcDirectObject {
                value: Box::new(v.value.downcast_ref::<T>().unwrap().clone()),
                duplicate: Some(duplicate::<T>),
            }
        }
        Self::Direct(RpcDirectObject {
            value: Box::new(value),
            duplicate: Some(duplicate::<T>),
        })
    }
    pub fn try_clone(&self) -> Option<Self> {
        match self {
            Self::Encoded(b) => Some(Self::Encoded(b.clone())),
            Self::Received {
                bytes,
                max_decoded_items,
            } => Some(Self::Received {
                bytes: bytes.clone(),
                max_decoded_items: *max_decoded_items,
            }),
            Self::Direct(v) => v.duplicate.map(|f| Self::Direct(f(v))),
        }
    }
    pub fn into_bytes(self) -> Result<Bytes, Status> {
        match self {
            Self::Encoded(b) | Self::Received { bytes: b, .. } => Ok(b),
            Self::Direct(_) => Err(Status::new(9, "Direct object requires an in-memory peer")),
        }
    }
    pub fn into_typed<T: Send + 'static>(
        self,
        codec: crate::RpcCodec<T>,
        limit: usize,
    ) -> Result<T, Status> {
        match self {
            Self::Encoded(b) => crate::contract::decode(codec, &b, limit),
            Self::Received {
                bytes,
                max_decoded_items,
            } => crate::contract::decode(codec, &bytes, max_decoded_items),
            Self::Direct(v) => v
                .value
                .downcast::<T>()
                .map(|v| *v)
                .map_err(|_| Status::new(3, "RPC direct object type differs from contract")),
        }
    }
    pub(crate) fn decode_wire<T>(
        self,
        codec: crate::RpcCodec<T>,
        fallback: usize,
    ) -> Result<T, Status> {
        match self {
            Self::Received {
                bytes,
                max_decoded_items,
            } => crate::contract::decode(codec, &bytes, max_decoded_items),
            value => crate::contract::decode(codec, &value.into_bytes()?, fallback),
        }
    }
    pub(crate) fn reply<T: Send + 'static>(
        value: T,
        codec: crate::RpcCodec<T>,
        direct: bool,
    ) -> Result<Self, Status> {
        if direct {
            Ok(Self::direct(value))
        } else {
            (codec.encode)(&value).map(Self::from)
        }
    }
}
pub enum RpcPayload {
    One(RpcValue),
    Stream(RpcStream<RpcValue>),
}
impl RpcPayload {
    pub fn into_stream(self) -> RpcStream<RpcValue> {
        match self {
            Self::One(b) => Box::pin(stream::iter([Ok(b)])),
            Self::Stream(s) => s,
        }
    }
    pub async fn into_one(self) -> Result<RpcValue, Status> {
        match self {
            Self::One(b) => Ok(b),
            Self::Stream(mut s) => {
                let first = s
                    .next()
                    .await
                    .transpose()?
                    .ok_or_else(|| Status::invalid("Expected one message"))?;
                if s.next().await.transpose()?.is_some() {
                    return Err(Status::invalid("Expected only one message"));
                }
                Ok(first)
            }
        }
    }
}
pub type RpcInterceptorFuture = BoxFuture<'static, Result<RpcPayload, Status>>;
pub type RpcNext = Arc<dyn Fn(RpcCallInfo, RpcPayload) -> RpcInterceptorFuture + Send + Sync>;
pub trait RpcInterceptor: Send + Sync + 'static {
    fn check(&self, _call: &RpcCallInfo) -> Result<(), Status> {
        Ok(())
    }
    fn intercept(
        &self,
        call: RpcCallInfo,
        requests: RpcPayload,
        next: RpcNext,
    ) -> RpcInterceptorFuture {
        next(call, requests)
    }
}
#[derive(Default, Clone)]
pub struct RpcInterceptors(Arc<RwLock<Vec<Arc<dyn RpcInterceptor>>>>);
impl RpcInterceptors {
    pub fn add(&self, interceptor: Arc<dyn RpcInterceptor>) {
        self.0.write().unwrap().push(interceptor);
    }
    pub fn len(&self) -> usize {
        self.0.read().unwrap().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn clear(&self) {
        self.0.write().unwrap().clear();
    }
    pub fn remove(&self, interceptor: &Arc<dyn RpcInterceptor>) {
        self.0
            .write()
            .unwrap()
            .retain(|v| !Arc::ptr_eq(v, interceptor));
    }
    pub(crate) fn run(
        &self,
        call: RpcCallInfo,
        requests: RpcPayload,
        mut next: RpcNext,
    ) -> RpcInterceptorFuture {
        let interceptors = self.0.read().unwrap().clone();
        for i in &interceptors {
            if let Err(e) = i.check(&call) {
                return Box::pin(async move { Err(e) });
            }
        }
        for i in interceptors.into_iter().rev() {
            let downstream = next;
            next = Arc::new(move |info, input| i.intercept(info, input, downstream.clone()));
        }
        next(call, requests)
    }
}
