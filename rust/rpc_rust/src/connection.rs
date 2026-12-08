// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Metadata, Role, Status,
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

const STREAM_BYTES: i64 = 4 * 1024 * 1024;
const CONNECTION_BYTES: i64 = 64 * 1024 * 1024;
const STREAM_MESSAGES: i64 = 32;
const MAX_CALLS: usize = 4096;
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
    fn available(&self) -> bool {
        !self.advertised || self.balance > 0
    }
    fn spend(&mut self, n: i64) {
        self.balance = self.balance.saturating_sub(n);
    }
}

struct Slot {
    events: mpsc::Sender<Packet>,
    stop: watch::Sender<Option<Status>>,
    bytes: Window,
    messages: Window,
    inbound_done: bool,
    status: Option<Status>,
}
#[derive(Default)]
struct State {
    slots: HashMap<u32, Slot>,
    connection: Window,
    next: u32,
    closed: Option<Status>,
    consumed: HashMap<u32, (i64, i64)>,
}

pub(crate) struct Connection {
    state: Mutex<State>,
    pub role: Role,
    pub output: mpsc::Sender<Frame>,
    credit: watch::Sender<()>,
    pub shutdown: watch::Sender<Option<Status>>,
    pub grants_due: Notify,
    budget: Arc<Semaphore>,
}
impl Connection {
    pub fn new(role: Role, output: mpsc::Sender<Frame>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                next: if role == Role::Client { 1 } else { 2 },
                ..State::default()
            }),
            role,
            output,
            credit: watch::channel(()).0,
            shutdown: watch::channel(None).0,
            grants_due: Notify::new(),
            budget: Arc::new(Semaphore::new(
                (CONNECTION_BYTES + crate::wire::MAX_MESSAGE as i64 + 5) as usize,
            )),
        })
    }
    pub fn insert(
        self: &Arc<Self>,
        remote: Option<u32>,
        metadata: Metadata,
    ) -> Result<Call, Status> {
        let mut state = self.state.lock().unwrap();
        if let Some(error) = &state.closed {
            return Err(error.clone());
        }
        if state.slots.len() >= MAX_CALLS {
            return Err(Status::limit("Too many active RPC calls"));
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
            None => loop {
                let id = state.next;
                state.next = if id >= 0x7fff_fffe {
                    if self.role == Role::Client { 1 } else { 2 }
                } else {
                    id + 2
                };
                if !state.slots.contains_key(&id) {
                    break id;
                }
            },
        };
        let (events, rx) = mpsc::channel(128);
        let (stop, closed) = watch::channel(None);
        state.slots.insert(
            id,
            Slot {
                events,
                stop,
                bytes: Window::default(),
                messages: Window::default(),
                inbound_done: false,
                status: None,
            },
        );
        Ok(Call::new(self.clone(), id, metadata, rx, closed))
    }
    pub fn end(&self, id: u32, status: Status) -> bool {
        let mut state = self.state.lock().unwrap();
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
        for (_, slot) in s.slots.drain() {
            slot.stop.send_replace(Some(status.clone()));
        }
        self.shutdown.send_replace(Some(status));
        self.credit.send_replace(());
    }
    pub async fn emit(&self, frame: Frame) -> Result<(), Status> {
        self.output.send(frame).await.map_err(|_| Status::closed())
    }
    pub fn try_emit(&self, frame: Frame) {
        if self.output.try_send(frame).is_err() {
            self.close(Status::limit("RPC control queue exhausted"));
        }
    }
    pub fn terminate(&self, id: u32, status: Status) {
        if self.end(id, status.clone()) {
            self.try_emit(self.terminal(id, &status));
        }
    }
    pub fn terminal(&self, id: u32, status: &Status) -> Frame {
        let mut meta = Metadata::default();
        if self.role.owns(id) {
            meta.push("x-rpc-client-cancelled", "true");
            meta.push("x-rpc-cancellation-reason", encode_message(&status.message));
            meta.push("grpc-status", "1");
        } else {
            meta.push("grpc-status", status.code.to_string());
            if !status.message.is_empty() {
                meta.push("grpc-message", encode_message(&status.message));
            }
        }
        Frame::meta(id, &meta, true).expect("bounded ASCII status")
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
                    conn.terminate(id,Status::new(4,"RPC deadline exceeded"));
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
                let pool_ready = state.connection.available();
                let slot = state.slots.get_mut(&frame.id).ok_or_else(Status::closed)?;
                if pool_ready && slot.bytes.available() && slot.messages.available() {
                    let n = frame.payload.len() as i64;
                    slot.bytes.spend(n);
                    slot.messages.spend(1);
                    state.connection.spend(n);
                    permit.send(frame);
                    return Ok(());
                }
            }
            drop(permit);
            changed.changed().await.map_err(|_| Status::closed())?;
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
                state.connection.grant(n, CONNECTION_BYTES);
            }
        } else if id != 0 && meta.get(STREAM).is_some() {
            if let Some(slot) = state.slots.get_mut(&id) {
                if let Some(n) = amount(meta, STREAM) {
                    slot.bytes.grant(n, STREAM_BYTES);
                }
                if let Some(n) = amount(meta, MESSAGES) {
                    slot.messages.grant(n, 8192);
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
    pub fn advertise(id: u32) -> Frame {
        if id == 0 {
            Self::grant(0, CONNECTION_BYTES, 0)
        } else {
            Self::grant(id, STREAM_BYTES, STREAM_MESSAGES)
        }
    }
    pub fn consumed(&self, id: u32, bytes: usize, end: bool) {
        if bytes == 0 {
            return;
        }
        let mut s = self.state.lock().unwrap();
        if s.closed.is_some() {
            return;
        }
        s.consumed.entry(0).or_default().0 += bytes as i64;
        if !end && s.slots.contains_key(&id) {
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
        let mut metadata = match frame.metadata() {
            Ok(m) => m,
            Err(error) => {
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
                if !end {
                    self.emit(Self::advertise(id)).await?;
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
                    (slot.events.clone(), slot.status.clone())
                })
        };
        let is_data = frame.flags & 2 == 0;
        let wire_bytes = if is_data { frame.payload.len() } else { 0 };
        let Some((sink, terminal)) = destination else {
            if wire_bytes > 0 {
                self.emit(Self::grant(0, wire_bytes as i64, 0)).await?;
            }
            return Ok(());
        };
        let cost = frame.payload.len();
        let payload = if is_data {
            frame.payload
        } else {
            bytes::Bytes::new()
        };
        let Ok(budget) = self.budget.clone().try_acquire_many_owned(cost as u32) else {
            self.reject(id, Status::limit("Connection buffer full"))
                .await?;
            if wire_bytes > 0 {
                self.emit(Self::grant(0, wire_bytes as i64, 0)).await?;
            }
            return Ok(());
        };
        let packet = Packet::new(self, id, payload, metadata, end, budget);
        if sink.try_send(packet).is_err() {
            self.reject(id, Status::limit("Call buffer full")).await?;
        } else if self.role.owns(id) && end {
            self.end(
                id,
                terminal.unwrap_or_else(|| Status::invalid("Response ended without grpc-status")),
            );
        }
        Ok(())
    }
    async fn reject(&self, id: u32, status: Status) -> Result<(), Status> {
        self.end(id, status.clone());
        if id != 0 {
            self.emit(self.terminal(id, &status)).await?;
        }
        Ok(())
    }
}
