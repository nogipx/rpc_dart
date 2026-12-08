// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Standard protobuf grpc.health.v1.Health service.
use crate::{RpcCodec, RpcMethod, RpcResponderContract, RpcStream, ServerStreaming, Status, Unary};
use futures_util::{StreamExt, stream};
use prost::Message;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::mpsc;

#[derive(Clone, Copy, PartialEq, Eq, Debug, prost::Enumeration)]
#[repr(i32)]
pub enum GrpcServingStatus {
    Unknown = 0,
    Serving = 1,
    NotServing = 2,
    ServiceUnknown = 3,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct GrpcHealthCheckRequest {
    #[prost(string, tag = "1")]
    pub service: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GrpcHealthCheckResponse {
    pub status: GrpcServingStatus,
}
#[derive(Clone, PartialEq, Message)]
struct HealthResponse {
    #[prost(int32, tag = "1")]
    status: i32,
}

impl GrpcHealthCheckRequest {
    pub const CODEC: RpcCodec<Self> = RpcCodec::new(
        |r| Ok(r.encode_to_vec()),
        |b| Self::decode(b).map_err(invalid),
    );
}
fn invalid(e: prost::DecodeError) -> Status {
    Status::new(3, e.to_string())
}
impl GrpcHealthCheckResponse {
    pub const CODEC: RpcCodec<Self> = RpcCodec::new(
        |r| {
            Ok(HealthResponse {
                status: r.status as i32,
            }
            .encode_to_vec())
        },
        |b| {
            Ok(Self {
                status: GrpcServingStatus::try_from(
                    HealthResponse::decode(b).map_err(invalid)?.status,
                )
                .unwrap_or_default(),
            })
        },
    );
}

type Change = (String, GrpcServingStatus);
#[derive(Default)]
struct Store {
    statuses: HashMap<String, GrpcServingStatus>,
    listeners: HashMap<u64, mpsc::UnboundedSender<Change>>,
    next: u64,
    closed: bool,
}
impl Store {
    fn notify(&self, service: &str, status: GrpcServingStatus) {
        for listener in self.listeners.values() {
            let _ = listener.send((service.to_owned(), status));
        }
    }
}
struct Subscription {
    id: u64,
    store: Weak<Mutex<Store>>,
    receiver: mpsc::UnboundedReceiver<Change>,
}
impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(store) = self.store.upgrade() {
            store.lock().unwrap().listeners.remove(&self.id);
        }
    }
}
#[derive(Clone, Default)]
pub struct GrpcHealthServiceStatus(Arc<Mutex<Store>>);
impl GrpcHealthServiceStatus {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn get_status(&self, service: &str) -> Option<GrpcServingStatus> {
        self.0.lock().unwrap().statuses.get(service).copied()
    }
    pub fn set_status(&self, service: impl Into<String>, status: GrpcServingStatus) {
        let service = service.into();
        let mut store = self.0.lock().unwrap();
        store.statuses.insert(service.clone(), status);
        store.notify(&service, status);
    }
    pub fn clear_status(&self, service: &str) {
        let mut store = self.0.lock().unwrap();
        store.statuses.remove(service);
        store.notify(service, GrpcServingStatus::ServiceUnknown);
    }
    pub fn clear_all(&self) {
        let mut store = self.0.lock().unwrap();
        for name in std::mem::take(&mut store.statuses).keys() {
            store.notify(name, GrpcServingStatus::ServiceUnknown);
        }
    }
    pub fn dispose(&self) {
        let mut store = self.0.lock().unwrap();
        store.closed = true;
        store.listeners.clear();
    }
    fn subscribe(&self, store: &mut Store) -> Subscription {
        let (sender, receiver) = mpsc::unbounded_channel();
        let id = store.next;
        store.next += 1;
        if !store.closed {
            store.listeners.insert(id, sender);
        }
        Subscription {
            id,
            store: Arc::downgrade(&self.0),
            receiver,
        }
    }
    pub fn changes(&self) -> impl futures_util::Stream<Item = Change> + Send + 'static {
        let subscription = self.subscribe(&mut self.0.lock().unwrap());
        stream::unfold(subscription, |mut sub| async {
            sub.receiver.recv().await.map(|c| (c, sub))
        })
    }
    pub fn watch(&self, service: String) -> RpcStream<GrpcHealthCheckResponse> {
        let (first, sub) = {
            let mut store = self.0.lock().unwrap();
            let current = *store
                .statuses
                .get(&service)
                .unwrap_or(&GrpcServingStatus::ServiceUnknown);
            (current, self.subscribe(&mut store))
        };
        let changes = stream::unfold(
            (sub, service, first),
            |(mut sub, service, last)| async move {
                while let Some((name, status)) = sub.receiver.recv().await {
                    if name == service && status != last {
                        return Some((
                            Ok(GrpcHealthCheckResponse { status }),
                            (sub, service, status),
                        ));
                    }
                }
                None
            },
        );
        Box::pin(stream::iter([Ok(GrpcHealthCheckResponse { status: first })]).chain(changes))
    }
}
pub struct GrpcHealthCheckContract;
impl GrpcHealthCheckContract {
    pub const CHECK: RpcMethod<GrpcHealthCheckRequest, GrpcHealthCheckResponse, Unary> =
        RpcMethod::with_codecs(
            "/grpc.health.v1.Health/Check",
            GrpcHealthCheckRequest::CODEC,
            GrpcHealthCheckResponse::CODEC,
        );
    pub const WATCH: RpcMethod<GrpcHealthCheckRequest, GrpcHealthCheckResponse, ServerStreaming> =
        RpcMethod::with_codecs(
            "/grpc.health.v1.Health/Watch",
            GrpcHealthCheckRequest::CODEC,
            GrpcHealthCheckResponse::CODEC,
        );
    pub fn contract(store: GrpcHealthServiceStatus) -> RpcResponderContract {
        let mut contract = RpcResponderContract::new();
        let checks = store.clone();
        contract
            .add_unary_method(Self::CHECK, move |q, _| {
                let status = checks.get_status(&q.service);
                async move {
                    status
                        .map(|status| GrpcHealthCheckResponse { status })
                        .ok_or_else(|| Status::new(5, format!("Unknown service: {}", q.service)))
                }
            })
            .expect("distinct health method");
        contract
            .add_server_stream_method(Self::WATCH, move |q, _| store.watch(q.service))
            .expect("distinct health method");
        contract
    }
}
