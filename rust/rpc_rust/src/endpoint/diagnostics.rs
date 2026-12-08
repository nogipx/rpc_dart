// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::core::runtime::SystemTime;
use crate::{Metadata, RpcCallerEndpoint, RpcContext, RpcInstant, Status};
use std::{collections::BTreeMap, time::Duration};
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum RpcHealthLevel {
    Healthy,
    Reconnecting,
    Degraded,
    Unhealthy,
    Closed,
}
impl RpcHealthLevel {
    pub fn severity(self) -> u8 {
        self as u8
    }
}
#[derive(Clone, Debug)]
pub struct RpcHealthStatus {
    pub component: String,
    pub level: RpcHealthLevel,
    pub message: String,
    pub timestamp: SystemTime,
    pub details: serde_json::Map<String, serde_json::Value>,
}
impl RpcHealthStatus {
    pub fn new(
        component: impl Into<String>,
        level: RpcHealthLevel,
        message: impl Into<String>,
    ) -> Self {
        Self {
            component: component.into(),
            level,
            message: message.into(),
            timestamp: SystemTime::now(),
            details: Default::default(),
        }
    }
    pub fn is_healthy(&self) -> bool {
        self.level == RpcHealthLevel::Healthy
    }
}
#[derive(Clone, Debug)]
pub struct RpcEndpointHealth {
    pub timestamp: SystemTime,
    pub endpoint_status: RpcHealthStatus,
    pub transport_status: RpcHealthStatus,
}
impl RpcEndpointHealth {
    pub fn is_healthy(&self) -> bool {
        self.endpoint_status.is_healthy() && self.transport_status.is_healthy()
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RpcEndpointMetricsRole {
    Base,
    #[default]
    Caller,
    Responder,
    Peer,
}
#[derive(Clone, Debug, Default)]
pub struct RpcEndpointMetrics {
    pub role: RpcEndpointMetricsRole,
    pub is_active: bool,
    pub transport_closed: bool,
    pub transport_type: String,
    pub interceptor_count: usize,
    pub debug_label: Option<String>,
    pub pending_requests: usize,
    pub open_streams: usize,
    pub buffered_messages: usize,
    pub active_methods: BTreeMap<String, usize>,
    pub tracked_methods: usize,
    pub active_method_keys: Vec<String>,
    pub metadata_streams: usize,
    pub pre_bind_buffers: usize,
    pub pre_method_buffered_bytes: usize,
    pub registered_contracts: usize,
    pub registered_methods: usize,
    pub contract_keys: Vec<String>,
    pub is_draining: bool,
    pub is_listening: bool,
    pub active_responders: usize,
}
pub type RpcCallerEndpointMetrics = RpcEndpointMetrics;
pub type RpcResponderEndpointMetrics = RpcEndpointMetrics;
pub type RpcPeerEndpointMetrics = RpcEndpointMetrics;
impl RpcEndpointMetrics {
    pub fn to_json(&self) -> serde_json::Value {
        use RpcEndpointMetricsRole as Role;
        let mut map = serde_json::json!({
            "isActive":self.is_active, "interceptorCount": self.interceptor_count,
            "transportClosed":self.transport_closed,"transportType":self.transport_type
        });
        if let Some(label) = &self.debug_label {
            map["debugLabel"] = serde_json::json!(label);
        }
        if matches!(self.role, Role::Caller | Role::Peer) {
            map["pendingRequests"] = self.pending_requests.into();
            map["trackedMethods"] = self.tracked_methods.into();
            if !self.active_method_keys.is_empty() {
                map["activeMethodKeys"] = serde_json::json!(self.active_method_keys);
            }
        }
        if matches!(self.role, Role::Responder | Role::Peer) {
            map["isDraining"] = self.is_draining.into();
            map["isListening"] = self.is_listening.into();
            for (key, n) in [
                ("registeredContracts", self.registered_contracts),
                ("registeredMethods", self.registered_methods),
                ("openStreams", self.open_streams),
                ("preMethodBufferedBytes", self.pre_method_buffered_bytes),
                ("metadataStreams", self.metadata_streams),
                ("bufferedMessages", self.buffered_messages),
                ("preBindBuffers", self.pre_bind_buffers),
                ("activeResponders", self.active_responders),
            ] {
                map[key] = n.into();
            }
            if !self.contract_keys.is_empty() {
                map["contractKeys"] = serde_json::json!(self.contract_keys);
            }
        }
        map
    }
}
impl serde::Serialize for RpcEndpointMetrics {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}
pub struct RpcEndpointPingProtocol;
impl RpcEndpointPingProtocol {
    pub const SERVICE_NAME: &'static str = "_rpc.System";
    pub const METHOD_NAME: &'static str = "Ping";
    pub const METHOD_KEY: &'static str = "_rpc.System.Ping";
    pub const METHOD_PATH: &'static str = "/_rpc.System/Ping";
    pub const TIMESTAMP: &'static str = "x-rpc-pong-timestamp";
    pub const ENDPOINT: &'static str = "x-rpc-pong-endpoint";
}
#[derive(Clone, Debug)]
pub struct RpcEndpointPingResult {
    pub sent_at: SystemTime,
    pub received_at: SystemTime,
    pub round_trip: Duration,
    pub responder_timestamp: Option<SystemTime>,
    pub responder_debug_label: Option<String>,
    pub response_headers: Metadata,
}
impl RpcCallerEndpoint {
    pub fn metrics(&self) -> RpcEndpointMetrics {
        let mut metrics = self.client().map_or_else(
            |_| RpcEndpointMetrics {
                transport_closed: true,
                ..Default::default()
            },
            |c| c.0.metrics(),
        );
        metrics.interceptor_count = self.interceptors().len();
        metrics
    }
    pub fn health(&self) -> RpcEndpointHealth {
        let metrics = self.metrics();
        let component = |name: &str| RpcHealthStatus {
            component: name.into(),
            level: if metrics.transport_closed {
                RpcHealthLevel::Closed
            } else {
                RpcHealthLevel::Healthy
            },
            message: if metrics.transport_closed {
                "Closed".into()
            } else {
                "Healthy".into()
            },
            timestamp: SystemTime::now(),
            details: Default::default(),
        };
        let mut endpoint_status = component("endpoint");
        if let serde_json::Value::Object(details) = metrics.to_json() {
            endpoint_status.details = details;
        }
        RpcEndpointHealth {
            timestamp: SystemTime::now(),
            endpoint_status,
            transport_status: component("transport"),
        }
    }
    pub fn active_call_count(&self, service: &str, method: &str) -> usize {
        self.client()
            .map_or(0, |c| c.0.matching(Some(service), Some(method), None).len())
    }
    fn cancel(
        &self,
        service: Option<&str>,
        method: Option<&str>,
        request: Option<&str>,
        reason: &str,
    ) -> usize {
        let Ok(client) = self.client() else {
            return 0;
        };
        client
            .0
            .matching(service, method, request)
            .into_iter()
            .filter(|(id, token)| client.0.terminate(*id, token, Status::new(1, reason)))
            .count()
    }
    pub fn cancel_all(&self, reason: &str) -> usize {
        self.cancel(None, None, None, reason)
    }
    pub fn cancel_service(&self, service: &str, reason: &str) -> usize {
        self.cancel(Some(service), None, None, reason)
    }
    pub fn cancel_method(&self, service: &str, method: &str, reason: &str) -> usize {
        self.cancel(Some(service), Some(method), None, reason)
    }
    pub fn cancel_request(&self, service: &str, method: &str, request: &str, reason: &str) -> bool {
        self.cancel(Some(service), Some(method), Some(request), reason) > 0
    }
    pub async fn ping(&self, ctx: RpcContext) -> Result<RpcEndpointPingResult, Status> {
        let start = RpcInstant::now();
        let sent_at = SystemTime::now();
        let ping = async {
            let mut call = ctx
                .open_with_end(&self.client()?, RpcEndpointPingProtocol::METHOD_PATH, true)
                .await?;
            while call.receiver.recv().await?.is_some() {}
            let headers = call.receiver.trailers.unwrap_or_default();
            let responder_timestamp = headers
                .get(RpcEndpointPingProtocol::TIMESTAMP)
                .and_then(|v| v.parse().ok())
                .and_then(|n| SystemTime::UNIX_EPOCH.checked_add(Duration::from_micros(n)));
            Ok(RpcEndpointPingResult {
                sent_at,
                received_at: SystemTime::now(),
                round_trip: start.elapsed(),
                responder_timestamp,
                responder_debug_label: headers
                    .get(RpcEndpointPingProtocol::ENDPOINT)
                    .map(crate::core::status::decode_message),
                response_headers: headers,
            })
        };
        let timeout = ctx.remaining_time().unwrap_or(Duration::from_secs(5));
        tokio::select! {
            result = ping => result,
            error = ctx.cancelled() => Err(error),
            _ = runtime::sleep(timeout) => Err(Status::new(4, "RPC ping timed out")),
        }
    }
}
