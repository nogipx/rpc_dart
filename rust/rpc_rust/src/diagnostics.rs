// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{Metadata, RpcCallerEndpoint, RpcContext, RpcInstant, Status};
use std::{collections::BTreeMap, time::Duration};
use web_time::SystemTime;
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum RpcHealthLevel {
    Healthy,
    Reconnecting,
    Degraded,
    Unhealthy,
    Closed,
}
#[derive(Clone, Debug)]
pub struct RpcHealthStatus {
    pub component: String,
    pub level: RpcHealthLevel,
    pub message: String,
    pub timestamp: SystemTime,
}
impl RpcHealthStatus {
    pub fn is_healthy(&self) -> bool {
        self.level == RpcHealthLevel::Healthy
    }
}
#[derive(Clone, Debug)]
pub struct RpcEndpointHealth {
    pub endpoint_status: RpcHealthStatus,
    pub transport_status: RpcHealthStatus,
}
impl RpcEndpointHealth {
    pub fn is_healthy(&self) -> bool {
        self.endpoint_status.is_healthy() && self.transport_status.is_healthy()
    }
}
#[derive(Clone, Debug, Default)]
pub struct RpcEndpointMetrics {
    pub is_active: bool,
    pub transport_closed: bool,
    pub interceptor_count: usize,
    pub debug_label: Option<String>,
    pub pending_requests: usize,
    pub open_streams: usize,
    pub buffered_messages: usize,
    pub active_methods: BTreeMap<String, usize>,
}
pub struct RpcEndpointPingProtocol;
impl RpcEndpointPingProtocol {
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
        };
        RpcEndpointHealth {
            endpoint_status: component("endpoint"),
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
            .filter(|(id, token)| {
                if token.borrow().is_some() {
                    return false;
                }
                client.0.terminate(*id, Status::new(1, reason));
                true
            })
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
                    .map(crate::status::decode_message),
                response_headers: headers,
            })
        };
        tokio::select! { result=ping=>result, e=ctx.cancelled()=>Err(e), _=crate::runtime::sleep(ctx.remaining_time().unwrap_or(Duration::from_secs(5)))=>Err(Status::new(4,"RPC ping timed out")) }
    }
}
