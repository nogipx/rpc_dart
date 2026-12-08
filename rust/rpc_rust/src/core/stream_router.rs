// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{Bytes, Metadata, RpcBufferBudget, Status};
use futures_util::{Stream, StreamExt};
use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::sync::{mpsc, watch};

#[derive(Clone)]
pub enum RpcTransportPayload {
    Serialized(Bytes),
    Direct(Arc<dyn Any + Send + Sync>),
}
#[derive(Clone)]
pub struct RpcTransportMessage {
    pub stream_id: u32,
    pub payload: Option<RpcTransportPayload>,
    pub metadata: Option<Metadata>,
    pub is_end_of_stream: bool,
    pub method_path: Option<String>,
}
impl RpcTransportMessage {
    pub fn buffered_bytes(&self) -> usize {
        let payload = if let Some(RpcTransportPayload::Serialized(b)) = &self.payload {
            b.len()
        } else {
            0
        };
        self.metadata
            .iter()
            .flat_map(|m| &m.headers)
            .fold(payload, |sum, (k, v)| {
                sum.saturating_add(64 + k.encode_utf16().count() + v.encode_utf16().count())
            })
    }
    pub fn is_direct(&self) -> bool {
        matches!(self.payload, Some(RpcTransportPayload::Direct(_)))
    }
    pub fn is_serialized(&self) -> bool {
        matches!(self.payload, Some(RpcTransportPayload::Serialized(_)))
    }
    pub fn is_metadata_only(&self) -> bool {
        self.metadata.is_some() && self.payload.is_none()
    }
}
/// Dropping the consumer immediately releases its entry in the source.
pub struct RpcSubscription<T> {
    rx: mpsc::UnboundedReceiver<Result<T, Status>>,
    release: Option<Box<dyn FnOnce() + Send>>,
}
impl<T> Drop for RpcSubscription<T> {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}
impl<T> Stream for RpcSubscription<T> {
    type Item = Result<T, Status>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}
type MessageSink<T> = mpsc::UnboundedSender<Result<T, Status>>;
#[derive(Default, Clone)]
pub struct RpcStreamRouter(Arc<Mutex<HashMap<u32, MessageSink<RpcTransportMessage>>>>);
impl RpcStreamRouter {
    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn contains(&self, id: u32) -> bool {
        self.0.lock().unwrap().contains_key(&id)
    }
    pub fn subscribe(&self, id: u32) -> Result<RpcSubscription<RpcTransportMessage>, Status> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut routes = self.0.lock().unwrap();
        if routes.contains_key(&id) {
            return Err(Status::new(9, "Stream already has a subscriber"));
        }
        routes.insert(id, tx.clone());
        let channel = tx.downgrade();
        let router = Arc::downgrade(&self.0);
        Ok(RpcSubscription {
            rx,
            release: Some(Box::new(move || {
                if let Some(router) = router.upgrade() {
                    let mut routes = router.lock().unwrap();
                    if let Some(tx) = channel.upgrade()
                        && routes.get(&id).is_some_and(|s| s.same_channel(&tx))
                    {
                        routes.remove(&id);
                    }
                }
            })),
        })
    }
    pub fn add(&self, msg: RpcTransportMessage) {
        let mut routes = self.0.lock().unwrap();
        let id = msg.stream_id;
        if let Some(tx) = routes.get(&id) {
            let end = msg.is_end_of_stream;
            let _ = tx.send(Ok(msg));
            if end {
                routes.remove(&id);
            }
        }
    }
    pub fn add_error(&self, id: u32, error: Status) {
        if let Some(tx) = self.0.lock().unwrap().get(&id) {
            let _ = tx.send(Err(error));
        }
    }
    pub fn remove(
        &self,
        id: u32,
    ) -> Option<mpsc::UnboundedSender<Result<RpcTransportMessage, Status>>> {
        self.0.lock().unwrap().remove(&id)
    }
    pub fn close_all(&self, mut error: impl FnMut(u32) -> Option<Status>) {
        let routes = std::mem::take(&mut *self.0.lock().unwrap());
        for (id, tx) in routes {
            if let Some(e) = error(id) {
                let _ = tx.send(Err(e));
            }
        }
    }
}

struct Broadcast<T> {
    pending: VecDeque<Result<T, Status>>,
    budget: RpcBufferBudget,
    dropped: usize,
    subscribers: HashMap<u64, MessageSink<T>>,
    next: u64,
    closed: bool,
}
type Weigh<T> = Arc<dyn Fn(&T) -> usize + Send + Sync>;
#[derive(Clone)]
pub struct RpcBufferedBroadcastController<T> {
    state: Arc<Mutex<Broadcast<T>>>,
    weigh: Weigh<T>,
    overflow: Option<Arc<dyn Fn() + Send + Sync>>,
    done: watch::Sender<bool>,
}
impl<T: Clone + Send + 'static> Default for RpcBufferedBroadcastController<T> {
    fn default() -> Self {
        Self::new(4096, 16 << 20, |_| 0, None)
    }
}
impl<T: Clone + Send + 'static> RpcBufferedBroadcastController<T> {
    pub fn new(
        max_pending_events: usize,
        max_pending_bytes: usize,
        weigh: impl Fn(&T) -> usize + Send + Sync + 'static,
        on_overflow: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(Broadcast {
                pending: VecDeque::new(),
                budget: RpcBufferBudget::new(Some(max_pending_bytes), Some(max_pending_events)),
                dropped: 0,
                subscribers: HashMap::new(),
                next: 0,
                closed: false,
            })),
            weigh: Arc::new(weigh),
            overflow: on_overflow,
            done: watch::channel(false).0,
        }
    }
    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }
    pub fn has_listener(&self) -> bool {
        !self.state.lock().unwrap().subscribers.is_empty()
    }
    pub fn pending_count(&self) -> usize {
        self.state.lock().unwrap().pending.len()
    }
    pub fn add(&self, event: T) {
        let bytes = (self.weigh)(&event);
        self.send(Ok(event), bytes);
    }
    pub fn add_error(&self, error: Status) {
        self.send(Err(error), 0);
    }
    fn send(&self, event: Result<T, Status>, bytes: usize) {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return;
        }
        if !state.subscribers.is_empty() {
            state
                .subscribers
                .retain(|_, tx| tx.send(event.clone()).is_ok());
            if !state.subscribers.is_empty() {
                return;
            }
        }
        if state.budget.admit(bytes, 1) {
            state.pending.push_back(event);
            return;
        }
        state.dropped = state.dropped.saturating_add(1);
        let first = state.dropped == 1;
        drop(state);
        if first && let Some(f) = &self.overflow {
            f();
        }
    }
    pub fn subscribe(&self) -> RpcSubscription<T> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return RpcSubscription { rx, release: None };
        }
        for item in state.pending.drain(..) {
            let _ = tx.send(item);
        }
        state.budget.clear();
        if state.dropped > 0 {
            let _ = tx.send(Err(Status::new(
                15,
                format!("Dropped {} buffered event(s)", state.dropped),
            )));
            state.closed = true;
            self.done.send_replace(true);
            return RpcSubscription { rx, release: None };
        }
        let id = state.next;
        state.next = state.next.wrapping_add(1);
        state.subscribers.insert(id, tx);
        let weak = Arc::downgrade(&self.state);
        RpcSubscription {
            rx,
            release: Some(Box::new(move || {
                if let Some(state) = weak.upgrade() {
                    state.lock().unwrap().subscribers.remove(&id);
                }
            })),
        }
    }
    pub async fn add_stream(
        &self,
        source: impl Stream<Item = Result<T, Status>>,
        cancel_on_error: bool,
    ) {
        let mut source = std::pin::pin!(source);
        let mut done = self.done.subscribe();
        loop {
            tokio::select! {
                _ = done.wait_for(|closed| *closed) => break,
                item = source.next() => match item {
                    Some(Ok(value)) => self.add(value),
                    Some(Err(error)) => {
                        self.add_error(error);
                        if cancel_on_error {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
    }
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.subscribers.clear();
        state.pending.clear();
        state.budget.clear();
        self.done.send_replace(true);
    }
    pub async fn done(&self) {
        let _ = self.done.subscribe().wait_for(|b| *b).await;
    }
}
