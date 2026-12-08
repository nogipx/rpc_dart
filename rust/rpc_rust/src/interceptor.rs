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
pub enum RpcPayload {
    One(Bytes),
    Stream(RpcStream<Bytes>),
}
impl RpcPayload {
    pub fn into_stream(self) -> RpcStream<Bytes> {
        match self {
            Self::One(b) => Box::pin(stream::iter([Ok(b)])),
            Self::Stream(s) => s,
        }
    }
    pub async fn into_one(self) -> Result<Bytes, Status> {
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
