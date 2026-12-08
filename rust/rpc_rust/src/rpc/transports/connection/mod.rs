// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::{
    Call, Metadata, Role, RpcSecurityPolicy, Status, core::status::encode_message,
    rpc::streams::Packet, wire::Frame,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Notify, Semaphore, mpsc, watch};

mod flow_control;
mod inbound;

use flow_control::Window;

struct Slot {
    path: String,
    request_id: Option<String>,
    budget: Arc<Semaphore>,
    event_budget: Arc<Semaphore>,
    first_request: bool,
    bound: bool,
    events: mpsc::Sender<Packet>,
    stop: watch::Sender<Option<Status>>,
    bytes: Window,
    messages: Window,
    inbound_done: bool,
    status: Option<Status>,
}
#[derive(Default)]
struct State {
    violations: usize,
    stream_grant_seen: bool,
    grace_expired: bool,
    slots: HashMap<u32, Slot>,
    connection: Window,
    ids: crate::RpcStreamIdManager,
    closed: Option<Status>,
    consumed: HashMap<u32, (i64, i64)>,
}

pub(crate) struct Connection {
    pub listening: std::sync::atomic::AtomicBool,
    pub log: std::sync::RwLock<crate::LogScope>,
    pub debug_label: std::sync::RwLock<Option<String>>,
    pub interceptors: crate::RpcInterceptors,
    pub policy: RpcSecurityPolicy,
    pub compression: std::sync::atomic::AtomicBool,
    state: Mutex<State>,
    pub role: Role,
    pub output: mpsc::Sender<Frame>,
    credit: watch::Sender<()>,
    pub shutdown: watch::Sender<Option<Status>>,
    pub grants_due: Notify,
    budget: Arc<Semaphore>,
}
impl Connection {
    pub fn new(role: Role, output: mpsc::Sender<Frame>, policy: RpcSecurityPolicy) -> Arc<Self> {
        let total = policy
            .effective_connection_buffer_bytes()
            .unwrap_or(Semaphore::MAX_PERMITS);
        Arc::new(Self {
            listening: false.into(),
            log: Default::default(),
            debug_label: Default::default(),
            interceptors: Default::default(),
            policy,
            compression: false.into(),
            state: Mutex::new(State {
                ids: crate::RpcStreamIdManager::new(role),
                ..State::default()
            }),
            role,
            output,
            credit: watch::channel(()).0,
            shutdown: watch::channel(None).0,
            grants_due: Notify::new(),
            budget: Arc::new(Semaphore::new(total)),
        })
    }
    pub fn insert(
        self: &Arc<Self>,
        remote: Option<u32>,
        metadata: Metadata,
    ) -> Result<Call, Status> {
        if let Some(name) = metadata.get("grpc-encoding")
            && !crate::RpcGrpcCompression::is_supported(name)
        {
            return Err(Status::new(
                12,
                format!("Unsupported grpc-encoding: {name}"),
            ));
        }
        let mut state = self.state.lock().unwrap();
        if let Some(error) = &state.closed {
            return Err(error.clone());
        }
        if state.slots.len() >= self.policy.max_active_streams {
            return Err(Status::at_capacity("Too many active RPC calls"));
        }
        let id = match remote {
            Some(id)
                if id == 0
                    || id > 0x7fff_ffff
                    || self.role.owns(id)
                    || state.slots.contains_key(&id) =>
            {
                return Err(Status::invalid("Invalid opening stream ID"));
            }
            Some(id) => id,
            None => state.ids.generate_id()?,
        };
        let (events, rx) = mpsc::channel(self.policy.max_buffered_messages_per_stream + 4);
        let (stop, closed) = watch::channel(None);
        state.slots.insert(
            id,
            Slot {
                path: metadata.path.clone().unwrap_or_default(),
                request_id: metadata.get("x-request-id").map(str::to_owned),
                budget: Arc::new(Semaphore::new(self.policy.effective_stream_buffer_bytes())),
                event_budget: Arc::new(Semaphore::new(
                    self.policy.max_buffered_messages_per_stream,
                )),
                first_request: false,
                bound: false,
                events,
                stop,
                bytes: Window::default(),
                messages: Window::default(),
                inbound_done: false,
                status: None,
            },
        );
        drop(state);
        if remote.is_some()
            && let Some(timeout) = self.policy.half_open_stream_timeout
        {
            let weak = Arc::downgrade(self);
            let mut end = closed.clone();
            runtime::spawn(async move {
                tokio::select! {
                    _ = end.changed() => {}
                    _ = runtime::sleep(timeout) => if let Some(conn) = weak.upgrade() {
                        let timed_out = conn.state.lock().unwrap().slots.get(&id).is_some_and(|slot| {
                            !slot.first_request && end.same_channel(&slot.stop.subscribe())
                        });
                        if timed_out {
                            conn.terminate(id, &end, Status::new(4, "Half-open stream timed out"));
                        }
                    }
                }
            });
        }
        Ok(Call::new(self.clone(), id, metadata, rx, closed))
    }
    pub fn matching(
        &self,
        service: Option<&str>,
        method: Option<&str>,
        request: Option<&str>,
    ) -> Vec<(u32, watch::Receiver<Option<Status>>)> {
        let state = self.state.lock().unwrap();
        state
            .slots
            .iter()
            .filter_map(|(&id, slot)| {
                let (s, m) = slot.path.trim_start_matches('/').split_once('/')?;
                (self.role.owns(id)
                    && service.is_none_or(|v| v == s)
                    && method.is_none_or(|v| v == m)
                    && request.is_none_or(|v| Some(v) == slot.request_id.as_deref()))
                .then(|| (id, slot.stop.subscribe()))
            })
            .collect()
    }
    pub fn metrics(&self) -> crate::RpcEndpointMetrics {
        let state = self.state.lock().unwrap();
        let mut methods = std::collections::BTreeMap::new();
        let mut pending = 0;
        let mut buffered = 0;
        let mut incoming = 0;
        let mut pre_bind_buffers = 0;
        for (&id, slot) in &state.slots {
            if self.role.owns(id) {
                pending += 1;
                *methods.entry(slot.path.clone()).or_default() += 1;
            } else {
                incoming += 1;
                let queued = slot.events.capacity() != slot.events.max_capacity();
                buffered += usize::from(queued);
                pre_bind_buffers += usize::from(queued && !slot.bound);
            }
        }
        crate::RpcEndpointMetrics {
            is_active: state.closed.is_none(),
            transport_closed: state.closed.is_some(),
            debug_label: self.debug_label.read().unwrap().clone(),
            interceptor_count: self.interceptors.len(),
            open_streams: incoming,
            pending_requests: pending,
            transport_type: "RpcChannelTransport".into(),
            tracked_methods: methods.len(),
            active_method_keys: methods
                .keys()
                .map(|p| p.trim_start_matches('/').to_owned())
                .collect(),
            is_listening: self.listening.load(std::sync::atomic::Ordering::Acquire),
            metadata_streams: incoming,
            pre_bind_buffers,
            buffered_messages: buffered,
            active_methods: methods,
            ..Default::default()
        }
    }
    pub fn bind(&self, id: u32, owner: &watch::Receiver<Option<Status>>) {
        if let Some(slot) = self.state.lock().unwrap().slots.get_mut(&id)
            && owner.borrow().is_none()
        {
            slot.bound = true;
        }
    }
    pub fn end(
        &self,
        id: u32,
        status: Status,
        owner: Option<&watch::Receiver<Option<Status>>>,
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        if owner.is_some_and(|rx| rx.borrow().is_some()) {
            return false;
        }
        state.ids.release_id(id);
        state.consumed.remove(&id);
        if let Some(slot) = state.slots.remove(&id) {
            slot.stop.send_replace(Some(status));
            self.credit.send_replace(());
            return true;
        }
        false
    }
    pub fn close(&self, status: Status) {
        let mut s = self.state.lock().unwrap();
        if s.closed.is_some() {
            return;
        }
        s.closed = Some(status.clone());
        s.ids.release_all();
        for (_, slot) in s.slots.drain() {
            slot.stop.send_replace(Some(status.clone()));
        }
        self.shutdown.send_replace(Some(status));
        self.credit.send_replace(());
    }
    pub async fn emit(&self, frame: Frame) -> Result<(), Status> {
        self.output.send(frame).await.map_err(|_| Status::closed())
    }
    async fn reserve_output(
        &self,
        stop: &mut watch::Receiver<Option<Status>>,
    ) -> Result<mpsc::Permit<'_, Frame>, Status> {
        tokio::select! {
            biased;
            result = stop.wait_for(Option::is_some) => Err(result.ok()
                .and_then(|status| status.clone())
                .filter(|status| status.code != 0)
                .unwrap_or_else(Status::closed)),
            permit = self.output.reserve() => permit.map_err(|_| Status::closed()),
        }
    }
    /// Ordering with completion matters when the peer reuses a stream ID.
    pub async fn emit_live(
        &self,
        frame: Frame,
        owner: &watch::Receiver<Option<Status>>,
    ) -> Result<(), Status> {
        let permit = self.reserve_output(&mut owner.clone()).await?;
        let current = owner.borrow();
        if current.is_some() {
            return Err(Status::closed());
        }
        permit.send(frame);
        Ok(())
    }
    pub fn last_issued_id(&self) -> i64 {
        self.state.lock().unwrap().ids.last_issued_id()
    }
    pub fn resume_after(&self, id: i64) {
        self.state.lock().unwrap().ids.resume_after(id);
    }
    pub fn try_emit(&self, frame: Frame) {
        if self.output.try_send(frame).is_err() {
            self.close(Status::limit("RPC control queue exhausted"));
        }
    }
    pub fn terminate(
        &self,
        id: u32,
        owner: &watch::Receiver<Option<Status>>,
        status: Status,
    ) -> bool {
        if self.end(id, status.clone(), Some(owner)) {
            match self.terminal(id, &status) {
                Ok(frame) => self.try_emit(frame),
                Err(error) => self.close(error),
            }
            return true;
        }
        false
    }
    pub fn terminal(&self, id: u32, status: &Status) -> Result<Frame, Status> {
        let mut meta = Metadata::default();
        if self.role.owns(id) {
            meta.push("x-rpc-client-cancelled", "true");
            meta.push("x-rpc-cancellation-reason", encode_message(&status.message));
            meta.push("grpc-status", "1");
        } else {
            meta = status.trailers_with_limits(
                self.policy.max_header_value_bytes,
                self.policy.max_header_value_bytes,
            );
        }
        self.trailer_frame(id, &meta)
    }
    pub fn trailer_frame(&self, id: u32, meta: &Metadata) -> Result<Frame, Status> {
        let encode = |m: &Metadata| Frame::meta_with_policy(id, m, true, &self.policy);
        encode(meta).or_else(|original| {
            let mut minimal = self.policy.status_only(meta).ok_or(original)?;
            if self.role.owns(id) {
                minimal.push("x-rpc-client-cancelled", "true");
            }
            encode(&minimal).or_else(|_| {
                minimal.headers.retain(|(k, _)| k != "grpc-message");
                encode(&minimal)
            })
        })
    }
    pub fn deadline(
        self: &Arc<Self>,
        id: u32,
        mut closed: watch::Receiver<Option<Status>>,
        timeout: Duration,
    ) {
        let weak = Arc::downgrade(self);
        runtime::spawn(async move {
            tokio::select! {
                _ = closed.changed() => {},
                _ = runtime::sleep(timeout) => if let Some(conn) = weak.upgrade() {
                    conn.terminate(id, &closed, Status::new(4, "RPC deadline exceeded"));
                }
            }
        });
    }
}
