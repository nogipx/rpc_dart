// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{Role, Status};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

pub struct RpcRecentIds {
    capacity: usize,
    order: VecDeque<(u32, u64)>,
    members: HashMap<u32, u64>,
    sequence: u64,
}
impl RpcRecentIds {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: Default::default(),
            members: Default::default(),
            sequence: 0,
        }
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    pub fn len(&self) -> usize {
        self.members.len()
    }
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }
    pub fn contains(&self, id: u32) -> bool {
        self.members.contains_key(&id)
    }
    pub fn add(&mut self, id: u32) -> bool {
        if self.contains(id) {
            return false;
        }
        self.sequence = self.sequence.wrapping_add(1);
        self.members.insert(id, self.sequence);
        self.order.push_back((id, self.sequence));
        if self.order.len() > self.capacity
            && let Some((old, seq)) = self.order.pop_front()
            && self.members.get(&old) == Some(&seq)
        {
            self.members.remove(&old);
        }
        true
    }
    pub fn remove(&mut self, id: u32) {
        self.members.remove(&id);
    }
    pub fn clear(&mut self) {
        self.order.clear();
        self.members.clear();
    }
}

pub struct RpcStreamIdManager {
    role: Role,
    max: u32,
    cursor: i64,
    last_issued: i64,
    active: BTreeSet<u32>,
}
impl Default for RpcStreamIdManager {
    fn default() -> Self {
        Self::new(Role::Client)
    }
}
impl RpcStreamIdManager {
    pub const MAX_ID: u32 = 0x7fff_ffff;
    pub fn new(role: Role) -> Self {
        Self::with_range(role, Self::MAX_ID, None).expect("valid stream ID range")
    }
    pub fn with_range(role: Role, max_id: u32, resume_after: Option<i64>) -> Result<Self, Status> {
        let first = if role == Role::Client { 1 } else { 2 };
        if !(first..=Self::MAX_ID).contains(&max_id) {
            return Err(Status::invalid("Invalid stream ID range"));
        }
        let max = if role.owns(max_id) {
            max_id
        } else {
            max_id - 1
        };
        let cursor = i64::from(first) - 2;
        let mut ids = Self {
            role,
            max,
            cursor,
            last_issued: cursor,
            active: BTreeSet::new(),
        };
        if let Some(after) = resume_after {
            ids.resume_after(after);
        }
        Ok(ids)
    }
    pub fn role(&self) -> Role {
        self.role
    }
    pub fn resume_after(&mut self, id: i64) {
        if id > self.cursor {
            let aligned = if (id % 2 == 1) == (self.role == Role::Client) {
                id
            } else {
                id.saturating_add(1)
            };
            self.cursor = aligned.min(i64::from(self.max));
            self.last_issued = self.cursor;
        }
    }
    pub fn generate_id(&mut self) -> Result<u32, Status> {
        let next = self.cursor + 2;
        let id = if next <= i64::from(self.max) {
            self.cursor = next;
            next as u32
        } else {
            let mut candidate = if self.role == Role::Client { 1 } else { 2 };
            for &used in &self.active {
                if candidate != used {
                    break;
                }
                candidate += 2;
            }
            if candidate > self.max {
                return Err(Status::at_capacity("All stream IDs are in use"));
            }
            if self.active.is_empty() {
                self.cursor = i64::from(candidate);
            }
            candidate
        };
        self.active.insert(id);
        self.last_issued = i64::from(id);
        Ok(id)
    }
    pub fn last_issued_id(&self) -> i64 {
        self.last_issued
    }
    pub fn active_count(&self) -> usize {
        self.active.len()
    }
    pub fn is_active(&self, id: u32) -> bool {
        self.active.contains(&id)
    }
    pub fn release_id(&mut self, id: u32) -> bool {
        self.active.remove(&id)
    }
    pub fn release_all(&mut self) {
        self.active.clear();
    }
}

#[derive(Clone, Debug, Default)]
pub struct RpcBufferBudget {
    limit_bytes: Option<usize>,
    limit_events: Option<usize>,
    bytes: usize,
    events: usize,
}
impl RpcBufferBudget {
    pub fn new(limit_bytes: Option<usize>, limit_events: Option<usize>) -> Self {
        Self {
            limit_bytes,
            limit_events,
            ..Default::default()
        }
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn events(&self) -> usize {
        self.events
    }
    pub fn limit_bytes(&self) -> Option<usize> {
        self.limit_bytes
    }
    pub fn limit_events(&self) -> Option<usize> {
        self.limit_events
    }
    pub fn admit(&mut self, bytes: usize, events: usize) -> bool {
        let (Some(b), Some(e)) = (
            self.bytes.checked_add(bytes),
            self.events.checked_add(events),
        ) else {
            return false;
        };
        if self.limit_bytes.is_some_and(|n| b > n) || self.limit_events.is_some_and(|n| e > n) {
            return false;
        }
        self.bytes = b;
        self.events = e;
        true
    }
    pub fn release(&mut self, bytes: usize, events: usize) {
        self.bytes = self.bytes.saturating_sub(bytes);
        self.events = self.events.saturating_sub(events);
    }
    pub fn clear(&mut self) {
        self.bytes = 0;
        self.events = 0;
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RpcBufferAdmission {
    Admitted,
    Overflowed,
    OverflowedConnection,
    Refused,
}
pub struct RpcStreamBufferLedger {
    pub limit_bytes: usize,
    pub limit_events: usize,
    total: RpcBufferBudget,
    queues: HashMap<u32, RpcBufferBudget>,
    failed: HashSet<u32>,
}
impl RpcStreamBufferLedger {
    pub fn new(limit_bytes: usize, limit_events: usize, limit_total_bytes: Option<usize>) -> Self {
        Self {
            limit_bytes,
            limit_events,
            total: RpcBufferBudget::new(limit_total_bytes, None),
            queues: Default::default(),
            failed: Default::default(),
        }
    }
    pub fn total_bytes(&self) -> usize {
        self.total.bytes
    }
    pub fn limit_total_bytes(&self) -> Option<usize> {
        self.total.limit_bytes
    }
    pub fn tracked_streams(&self) -> usize {
        self.queues.len()
    }
    pub fn held_for(&self, id: u32) -> usize {
        self.queues.get(&id).map_or(0, |q| q.bytes)
    }
    pub fn events_for(&self, id: u32) -> usize {
        self.queues.get(&id).map_or(0, |q| q.events)
    }
    pub fn charge_total(&mut self, bytes: usize) -> bool {
        self.total.admit(bytes, 0)
    }
    pub fn release_total(&mut self, bytes: usize) {
        self.total.release(bytes, 0);
    }
    pub fn admit(&mut self, id: u32, bytes: usize, events: usize) -> RpcBufferAdmission {
        if self.failed.contains(&id) {
            return RpcBufferAdmission::Refused;
        }
        let mut queue = self.queues.get(&id).cloned().unwrap_or_else(|| {
            RpcBufferBudget::new(Some(self.limit_bytes), Some(self.limit_events))
        });
        if !queue.admit(bytes, events) {
            self.failed.insert(id);
            return RpcBufferAdmission::Overflowed;
        }
        if !self.charge_total(bytes) {
            self.failed.insert(id);
            return RpcBufferAdmission::OverflowedConnection;
        }
        self.queues.insert(id, queue);
        RpcBufferAdmission::Admitted
    }
    pub fn release(&mut self, id: u32, bytes: usize, events: usize) {
        if let Some(q) = self.queues.get_mut(&id) {
            let held = q.bytes;
            q.release(bytes, events);
            self.total.release(held - q.bytes, 0);
            if q.bytes == 0 && q.events == 0 {
                self.queues.remove(&id);
            }
        }
    }
    pub fn forget(&mut self, id: u32) {
        if let Some(q) = self.queues.remove(&id) {
            self.release_total(q.bytes);
        }
        self.failed.remove(&id);
    }
    pub fn clear(&mut self) {
        self.queues.clear();
        self.failed.clear();
        self.total.clear();
    }
}
