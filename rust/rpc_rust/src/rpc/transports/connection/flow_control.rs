// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use super::Connection;
use crate::core::runtime;
use crate::{Metadata, Status, wire::Frame};
use std::sync::Arc;
use tokio::sync::{Semaphore, watch};

const CONN: &str = "x-rpc-conn-window-update";
const STREAM: &str = "x-rpc-window-update";
const MESSAGES: &str = "x-rpc-window-update-messages";

// Before the first advertisement the sender may already have spent credit.
// The first grant adds to that debt. After negotiation, one message can overdraw a window.
#[derive(Default)]
pub(super) struct Window {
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

impl Connection {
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
            let permit = self.reserve_output(&mut closed).await?;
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
                    _ = runtime::sleep(deadline.saturating_duration_since(crate::RpcInstant::now())) => {
                        let mut state = self.state.lock().unwrap();
                        state.grace_expired = true;
                        self.credit.send_replace(());
                    }
                    result = changed.changed() => result.map_err(|_| Status::closed())?,
                }
            } else {
                changed.changed().await.map_err(|_| Status::closed())?;
            }
        }
    }
    pub(super) fn handle_grant(&self, id: u32, meta: &Metadata) -> bool {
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
}
