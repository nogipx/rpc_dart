// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    RpcCallerEndpoint, RpcCodec, RpcDataTransferMode, RpcMethod, RpcResponderContract,
    RpcResponderEndpoint, RpcSecurityPolicy, Status,
};
use serde::{Serialize, de::DeserializeOwned};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum RpcServiceKind {
    #[default]
    Unidirectional,
    Peer,
}
#[derive(Clone, Debug)]
pub struct RpcService {
    pub name: String,
    pub kind: RpcServiceKind,
    pub transfer_mode: RpcDataTransferMode,
    pub description: Option<String>,
}
impl RpcService {
    pub fn new(name: impl Into<String>) -> Result<Self, Status> {
        let name = name.into();
        if RpcSecurityPolicy::default()
            .parse_method_path(&format!("/{name}/Method"))
            .is_none()
        {
            return Err(Status::new(3, "Invalid RPC service name"));
        }
        Ok(Self {
            name,
            kind: Default::default(),
            transfer_mode: Default::default(),
            description: None,
        })
    }
    pub fn method_with_codecs<Q, R, S>(
        &self,
        name: &str,
        request: RpcCodec<Q>,
        response: RpcCodec<R>,
    ) -> Result<RpcMethod<Q, R, S, String>, Status> {
        let path = format!("/{}/{name}", self.name);
        if RpcSecurityPolicy::default()
            .parse_method_path(&path)
            .is_none()
        {
            return Err(Status::new(3, "Invalid RPC method path"));
        }
        Ok(RpcMethod::with_codecs(path, request, response))
    }
    pub fn method<Q: Serialize + DeserializeOwned, R: Serialize + DeserializeOwned, S>(
        &self,
        name: &str,
    ) -> Result<RpcMethod<Q, R, S, String>, Status> {
        self.method_with_codecs(name, RpcCodec::cbor(), RpcCodec::cbor())
    }
}
/// Binds service names resolved at runtime to a caller. The typed macro is the static equivalent.
#[derive(Clone)]
pub struct RpcCallerContract {
    pub service: RpcService,
    pub endpoint: RpcCallerEndpoint,
}
impl RpcCallerContract {
    fn wire_method<Q: Serialize + DeserializeOwned, R: Serialize + DeserializeOwned, S>(
        &self,
        name: &str,
    ) -> Result<RpcMethod<Q, R, S, String>, Status> {
        if self.service.transfer_mode == RpcDataTransferMode::ZeroCopy {
            return Err(Status::new(9, "Zero-copy calls require an in-memory peer"));
        }
        self.service.method(name)
    }
    pub fn new(
        service_name: impl Into<String>,
        endpoint: RpcCallerEndpoint,
    ) -> Result<Self, Status> {
        Ok(Self {
            service: RpcService::new(service_name)?,
            endpoint,
        })
    }
    pub async fn call_unary<Q: Serialize + DeserializeOwned, R: Serialize + DeserializeOwned>(
        &self,
        method: &str,
        request: &Q,
        ctx: crate::RpcContext,
    ) -> Result<R, Status> {
        self.endpoint
            .call_unary(self.wire_method(method)?, request, ctx)
            .await
    }
    pub async fn call_server_stream<
        Q: Serialize + DeserializeOwned,
        R: Serialize + DeserializeOwned + Send + 'static,
    >(
        &self,
        method: &str,
        request: &Q,
        ctx: crate::RpcContext,
    ) -> Result<crate::RpcStream<R>, Status> {
        self.endpoint
            .call_server_stream(self.wire_method(method)?, request, ctx)
            .await
    }
    pub async fn call_client_stream<
        Q: Serialize + DeserializeOwned + Send + 'static,
        R: Serialize + DeserializeOwned + Send + 'static,
    >(
        &self,
        method: &str,
        requests: impl futures_util::Stream<Item = Q> + Send + 'static,
        ctx: crate::RpcContext,
    ) -> Result<R, Status> {
        self.endpoint
            .call_client_stream(self.wire_method(method)?, requests, ctx)
            .await
    }
    pub async fn call_bidirectional_stream<
        Q: Serialize + DeserializeOwned + Send + 'static,
        R: Serialize + DeserializeOwned + Send + 'static,
    >(
        &self,
        method: &str,
        requests: impl futures_util::Stream<Item = Q> + Send + 'static,
        ctx: crate::RpcContext,
    ) -> Result<crate::RpcStream<R>, Status> {
        self.endpoint
            .call_bidirectional_stream(self.wire_method(method)?, requests, ctx)
            .await
    }
}
pub struct RpcPeerContract {
    pub caller: RpcCallerContract,
    pub responder: RpcResponderContract,
}
impl RpcPeerContract {
    pub fn new(
        service_name: impl Into<String>,
        endpoint: RpcCallerEndpoint,
    ) -> Result<Self, Status> {
        let mut caller = RpcCallerContract::new(service_name, endpoint)?;
        caller.service.kind = RpcServiceKind::Peer;
        let responder = RpcResponderContract::named(caller.service.name.clone())?;
        Ok(Self { caller, responder })
    }
    pub fn register(
        self,
        endpoint: &mut RpcResponderEndpoint,
    ) -> Result<RpcCallerContract, Status> {
        endpoint.register_service_contract(self.responder)?;
        Ok(self.caller)
    }
}
