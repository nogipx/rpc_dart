// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Metadata, Role, RpcSecurityPolicy, Status,
    call::{Call, Packet},
    status::encode_message,
    wire::Frame,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Notify, Semaphore, mpsc, watch};

const CONN: &str = "x-rpc-conn-window-update";
const STREAM: &str = "x-rpc-window-update";
const MESSAGES: &str = "x-rpc-window-update-messages";

// Before the first advertisement the sender may already have spent credit.
// The first grant adds to that debt. After negotiation, one message can overdraw a window.
#[derive(Default)]
struct Window {
    advertised: bool,
    balance: i64,
}
impl Window {
    fn grant(&mut self, n: i64, cap: i64) {
        self.advertised = true;
        self.balance = self.balance.saturating_add(n).min(cap);
    }
    fn available(&self, seed: Option<usize>) -> bool {
        if self.advertised {
            self.balance > 0
        } else {
            seed.is_none_or(|n| self.balance.saturating_add(n as i64) > 0)
        }
    }
    fn spend(&mut self, n: i64) {
        self.balance = self.balance.saturating_sub(n);
    }
}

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
            crate::runtime::spawn(async move {
                tokio::select! {
                    _=end.changed()=>{},
                    _=crate::runtime::sleep(timeout)=>if let Some(c)=weak.upgrade() {
                        let timed_out=c.state.lock().unwrap().slots.get(&id).is_some_and(|s| !s.first_request && end.same_channel(&s.stop.subscribe()));
                        if timed_out { c.terminate(id,&end,Status::new(4,"Half-open stream timed out")); }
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
    /// Ordering with completion matters when the peer reuses a stream ID.
    pub async fn emit_live(
        &self,
        frame: Frame,
        owner: &watch::Receiver<Option<Status>>,
    ) -> Result<(), Status> {
        let mut stop = owner.clone();
        let permit = tokio::select! {
            biased;
            result = stop.wait_for(Option::is_some) => return Err(result.ok().and_then(|s| s.clone()).filter(|s|s.code != 0).unwrap_or_else(Status::closed)),
            permit = self.output.reserve()=>permit.map_err(|_|Status::closed())?,
        };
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
        crate::runtime::spawn(async move {
            tokio::select! {
                _ = closed.changed() => {},
                _ = crate::runtime::sleep(timeout) => if let Some(conn) = weak.upgrade() {
                    conn.terminate(id,&closed,Status::new(4,"RPC deadline exceeded"));
                }
            }
        });
    }
    pub async fn data(
        &self,
        frame: Frame,
        mut closed: watch::Receiver<Option<Status>>,
    ) -> Result<(), Status> {
        let mut changed = self.credit.subscribe();
        let mut grace = None;
        loop {
            // Reserve queue space first. Dropping this future before it enqueues
            // a frame must neither debit credit nor write a partial message.
            let permit = tokio::select! {
                biased;
                state=closed.wait_for(Option::is_some)=>return Err(state.ok().and_then(|s|s.clone()).filter(|s|s.code!=0).unwrap_or_else(Status::closed)),
                permit=self.output.reserve()=>permit.map_err(|_|Status::closed())?
            };
            {
                let mut state = self.state.lock().unwrap();
                if closed.borrow().is_some() {
                    return Err(Status::closed());
                }
                let seed = self.policy.initial_send_window_bytes;
                let pool_seed = if state.grace_expired && !state.connection.advertised {
                    None
                } else {
                    seed
                };
                let stream_seed = if state.grace_expired && !state.stream_grant_seen {
                    None
                } else {
                    seed
                };
                let pool_ready = self.policy.flow_control_connection_window_bytes.is_none()
                    || state.connection.available(pool_seed);
                let window_enabled = self.policy.flow_control_window_bytes.is_some();
                let slot = state.slots.get_mut(&frame.id).ok_or_else(Status::closed)?;
                if pool_ready
                    && (!window_enabled
                        || (slot.bytes.available(stream_seed)
                            && slot.messages.available(
                                stream_seed.map(|_| self.policy.max_buffered_messages_per_stream),
                            )))
                {
                    let n = frame.payload.len() as i64;
                    slot.bytes.spend(n);
                    slot.messages.spend(1);
                    state.connection.spend(n);
                    permit.send(frame);
                    return Ok(());
                }
            }
            drop(permit);
            if let Some(duration) = self.policy.initial_send_window_grace
                && !self.state.lock().unwrap().grace_expired
            {
                let deadline = *grace.get_or_insert_with(|| crate::RpcInstant::now() + duration);
                tokio::select! {
                    _=crate::runtime::sleep(deadline.saturating_duration_since(crate::RpcInstant::now()))=>{
                        let mut s=self.state.lock().unwrap();
                        s.grace_expired=true;self.credit.send_replace(());
                    }
                    r=changed.changed()=>r.map_err(|_|Status::closed())?,
                }
            } else {
                changed.changed().await.map_err(|_| Status::closed())?;
            }
        }
    }
    fn handle_grant(&self, id: u32, meta: &Metadata) -> bool {
        if meta.path.is_some() {
            return false;
        }
        fn amount(meta: &Metadata, key: &str) -> Option<i64> {
            meta.get(key)?.parse::<i64>().ok().filter(|n| *n >= 0)
        }
        let mut state = self.state.lock().unwrap();
        if id == 0 && meta.get(CONN).is_some() {
            if let Some(n) = amount(meta, CONN) {
                state.connection.grant(
                    n,
                    self.policy
                        .flow_control_connection_window_bytes
                        .unwrap_or(i32::MAX as usize) as i64,
                );
            }
        } else if id != 0 && meta.get(STREAM).is_some() {
            state.stream_grant_seen = true;
            if let Some(slot) = state.slots.get_mut(&id) {
                if let Some(n) = amount(meta, STREAM) {
                    slot.bytes.grant(
                        n,
                        self.policy
                            .flow_control_window_bytes
                            .unwrap_or(i32::MAX as usize) as i64,
                    );
                }
                if let Some(n) = amount(meta, MESSAGES) {
                    slot.messages
                        .grant(n, self.policy.max_buffered_messages_per_stream as i64);
                }
            }
        } else {
            return false;
        }
        self.credit.send_replace(());
        true
    }
    pub fn grant(id: u32, bytes: i64, messages: i64) -> Frame {
        let mut meta = Metadata::default();
        if id == 0 {
            meta.push(CONN, bytes.to_string());
        } else {
            meta.push(STREAM, bytes.to_string());
            meta.push(MESSAGES, messages.to_string());
        }
        Frame::meta(id, &meta, false).unwrap()
    }
    pub fn advertise(&self, id: u32) -> Option<Frame> {
        if id == 0 {
            self.policy
                .flow_control_connection_window_bytes
                .map(|n| Self::grant(0, n as i64, 0))
        } else {
            self.policy.advertised_window_bytes().map(|n| {
                Self::grant(
                    id,
                    n as i64,
                    self.policy.max_buffered_messages_per_stream as i64,
                )
            })
        }
    }
    pub fn consumed(&self, id: u32, bytes: usize, end: bool, owner: Option<&Arc<Semaphore>>) {
        if bytes == 0 {
            return;
        }
        let mut s = self.state.lock().unwrap();
        if s.closed.is_some() {
            return;
        }
        if self.policy.flow_control_connection_window_bytes.is_some() {
            s.consumed.entry(0).or_default().0 += bytes as i64;
        }
        if !end
            && owner.is_some_and(|owner| {
                s.slots
                    .get(&id)
                    .is_some_and(|slot| Arc::ptr_eq(&slot.event_budget, owner))
            })
            && self.policy.flow_control_window_bytes.is_some()
        {
            let (n, messages) = s.consumed.entry(id).or_default();
            *n += bytes as i64;
            *messages += 1;
        }
        self.grants_due.notify_one();
    }
    pub fn take_grants(&self) -> Vec<Frame> {
        self.state
            .lock()
            .unwrap()
            .consumed
            .drain()
            .map(|(id, (n, m))| Self::grant(id, n, m))
            .collect()
    }

    pub async fn route(
        self: &Arc<Self>,
        frame: Frame,
        incoming: &mpsc::Sender<Call>,
    ) -> Result<(), Status> {
        let id = frame.id;
        let mut metadata = match frame.metadata(&self.policy, self.role.owns(id)) {
            Ok(m) => m,
            Err(error) => {
                let close = {
                    let mut state = self.state.lock().unwrap();
                    state.violations += 1;
                    self.policy.close_on_protocol_error
                        || state.violations >= RpcSecurityPolicy::MAX_POLICY_VIOLATIONS
                };
                if close {
                    return Err(error);
                }
                self.reject(id, error).await?;
                return Ok(());
            }
        };
        let end = frame.end();
        if let Some(meta) = &metadata {
            if self.handle_grant(id, meta) {
                return Ok(());
            }
            if meta.path.is_some() {
                if !self
                    .policy
                    .is_acceptable_content_type(meta.get("content-type"))
                {
                    self.reject(id, Status::new(3, "Invalid request content-type"))
                        .await?;
                    return Ok(());
                }
                let call = match self.insert(Some(id), meta.clone()) {
                    Ok(call) => call,
                    Err(error) => {
                        self.reject(id, error).await?;
                        return Ok(());
                    }
                };
                if let Some(timeout) = meta
                    .get("grpc-timeout")
                    .and_then(crate::call::parse_timeout)
                {
                    self.deadline(id, call.receiver.closed.clone(), timeout);
                }
                if !end && let Some(frame) = self.advertise(id) {
                    self.emit(frame).await?;
                }
                if incoming.try_send(call).is_err() {
                    return Ok(());
                }
                if !end {
                    return Ok(());
                }
                metadata = None;
            } else if meta.get("x-rpc-client-cancelled") == Some("true") && !self.role.owns(id) {
                self.end(
                    id,
                    Status::new(
                        1,
                        crate::status::decode_message(
                            meta.get("x-rpc-cancellation-reason").unwrap_or(""),
                        ),
                    ),
                    None,
                );
                return Ok(());
            }
        }
        let destination = {
            let mut s = self.state.lock().unwrap();
            s.slots
                .get_mut(&id)
                .filter(|slot| !slot.inbound_done)
                .map(|slot| {
                    if let Some(status) = metadata.as_ref().and_then(crate::call::read_status) {
                        slot.status = Some(status);
                    }
                    slot.inbound_done = end;
                    if frame.flags & 2 == 0 || end {
                        slot.first_request = true;
                    }
                    (
                        slot.events.clone(),
                        slot.status.clone(),
                        slot.budget.clone(),
                        slot.event_budget.clone(),
                    )
                })
        };
        let is_data = frame.flags & 2 == 0;
        let wire_bytes = if is_data { frame.payload.len() } else { 0 };
        let Some((sink, terminal, stream_budget, events)) = destination else {
            if wire_bytes > 0 && self.policy.flow_control_connection_window_bytes.is_some() {
                self.emit(Self::grant(0, wire_bytes as i64, 0)).await?;
            }
            return Ok(());
        };
        let cost = metadata.as_ref().map_or(frame.payload.len(), |meta| {
            meta.headers
                .iter()
                .map(|(k, v)| 64 + k.encode_utf16().count() + v.encode_utf16().count())
                .sum::<usize>()
                .max(frame.payload.len())
        });
        let payload = if is_data {
            frame.payload
        } else {
            bytes::Bytes::new()
        };
        let permits = (
            self.budget
                .clone()
                .try_acquire_many_owned(u32::try_from(cost).unwrap_or(u32::MAX)),
            stream_budget.try_acquire_many_owned(u32::try_from(cost).unwrap_or(u32::MAX)),
            events.try_acquire_many_owned(u32::from(wire_bytes > 0)),
        );
        let (Ok(budget), Ok(stream_permit), Ok(event_permit)) = permits else {
            self.reject(id, Status::limit("RPC receive buffer full"))
                .await?;
            if wire_bytes > 0 && self.policy.flow_control_connection_window_bytes.is_some() {
                self.emit(Self::grant(0, wire_bytes as i64, 0)).await?;
            }
            return Ok(());
        };
        let packet = Packet::new(
            self,
            id,
            payload,
            metadata,
            end,
            (budget, stream_permit),
            event_permit,
        );
        if sink.try_send(packet).is_err() {
            self.reject(id, Status::limit("Call buffer full")).await?;
        } else if self.role.owns(id) && end {
            self.end(
                id,
                terminal.unwrap_or_else(|| Status::invalid("Response ended without grpc-status")),
                None,
            );
        }
        Ok(())
    }
    pub(crate) async fn reject(&self, id: u32, status: Status) -> Result<(), Status> {
        self.end(id, status.clone(), None);
        if id != 0 {
            self.emit(self.terminal(id, &status)?).await?;
        }
        Ok(())
    }
}
