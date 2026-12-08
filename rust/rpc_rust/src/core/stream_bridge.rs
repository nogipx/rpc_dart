// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::{RpcBufferBudget, Status};
use futures_util::{FutureExt, Stream, StreamExt, task::AtomicWaker};
use std::{
    collections::VecDeque,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::sync::watch;

#[derive(Default, Debug, Clone, Copy)]
pub struct StreamBufferLimits {
    pub items: Option<usize>,
    pub bytes: Option<usize>,
    pub element_bytes: Option<usize>,
}
#[derive(Default, Debug, Clone, Copy)]
pub struct StreamBridgeStats {
    pub items: usize,
    pub bytes: usize,
    pub delivered: usize,
    pub pending_items: usize,
    pub pending_bytes: usize,
    pub peak_items: usize,
    pub peak_bytes: usize,
    pub paused: bool,
    pub closed: bool,
    pub source_done: bool,
    pub cancelled: bool,
}
struct Buffer<T> {
    queue: VecDeque<(T, usize)>,
    budget: RpcBufferBudget,
    stats: StreamBridgeStats,
    error: Option<Status>,
}
struct Shared<T> {
    buffer: Mutex<Buffer<T>>,
    consumer: AtomicWaker,
    changes: watch::Sender<()>,
}
impl<T> Shared<T> {
    fn finish(&self, error: Option<Status>, cancelled: bool) {
        let mut b = self.buffer.lock().unwrap();
        if b.stats.closed {
            return;
        }
        b.queue.clear();
        b.budget.clear();
        b.error = error;
        b.stats.closed = true;
        b.stats.cancelled = cancelled;
        b.stats.paused = false;
        b.stats.pending_items = 0;
        b.stats.pending_bytes = 0;
        drop(b);
        self.wake();
    }
    fn wake(&self) {
        self.changes.send_replace(());
        self.consumer.wake();
    }
}
/// Clonable control handle for a single-consumer stream.
pub struct StreamBridgeHandle<T>(Arc<Shared<T>>);
impl<T> Clone for StreamBridgeHandle<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T> StreamBridgeHandle<T> {
    pub fn close(&self) {
        self.0.finish(None, false);
    }
    pub fn fail(&self, error: Status) {
        self.0.finish(Some(error), false);
    }
    pub fn stats(&self) -> StreamBridgeStats {
        self.0.buffer.lock().unwrap().stats
    }
    pub fn pause(&self) {
        self.0.buffer.lock().unwrap().stats.paused = true;
        self.0.wake();
    }
    pub fn resume(&self) {
        self.0.buffer.lock().unwrap().stats.paused = false;
        self.0.wake();
    }
}
pub struct BoundedStreamBridge<T> {
    shared: Arc<Shared<T>>,
    start: Option<Box<dyn FnOnce() + Send>>,
}
impl<T: Send + 'static> BoundedStreamBridge<T> {
    pub fn new<S, F, W>(source: F, weigh: W, limits: StreamBufferLimits, pause_source: bool) -> Self
    where
        S: Stream<Item = Result<T, Status>> + Send + 'static,
        F: FnOnce() -> S + Send + 'static,
        W: Fn(&T) -> usize + Send + Sync + 'static,
    {
        let shared = Arc::new(Shared {
            buffer: Mutex::new(Buffer {
                queue: Default::default(),
                budget: RpcBufferBudget::new(limits.bytes, limits.items),
                stats: Default::default(),
                error: None,
            }),
            consumer: Default::default(),
            changes: watch::channel(()).0,
        });
        let task = shared.clone();
        let start = Box::new(move || {
            runtime::spawn(async move {
                let run = async {
                    let mut source = std::pin::pin!(source());
                    let mut changes = task.changes.subscribe();
                    loop {
                        let can_read = {
                            let b = task.buffer.lock().unwrap();
                            if b.stats.closed {
                                return;
                            }
                            !pause_source || b.queue.is_empty()
                        };
                        let next = tokio::select! {
                            _ = changes.changed() => continue,
                            next = source.next(), if can_read => next,
                        };
                        match next {
                            None => {
                                let mut b = task.buffer.lock().unwrap();
                                b.stats.source_done = true;
                                if b.queue.is_empty() {
                                    b.stats.closed = true;
                                }
                                drop(b);
                                task.wake();
                                return;
                            }
                            Some(Err(e)) => {
                                task.finish(Some(e), false);
                                return;
                            }
                            Some(Ok(item)) => {
                                let weight = weigh(&item);
                                let mut b = task.buffer.lock().unwrap();
                                if b.stats.closed {
                                    return;
                                }
                                if limits.element_bytes.is_some_and(|max| weight > max)
                                    || !b.budget.admit(weight, 1)
                                {
                                    drop(b);
                                    task.finish(
                                        Some(Status::limit("Stream buffer limit exceeded")),
                                        false,
                                    );
                                    return;
                                }
                                b.queue.push_back((item, weight));
                                b.stats.items += 1;
                                b.stats.bytes = b.stats.bytes.saturating_add(weight);
                                b.stats.pending_items = b.budget.events();
                                b.stats.pending_bytes = b.budget.bytes();
                                b.stats.peak_items = b.stats.peak_items.max(b.stats.pending_items);
                                b.stats.peak_bytes = b.stats.peak_bytes.max(b.stats.pending_bytes);
                                drop(b);
                                task.consumer.wake();
                            }
                        }
                    }
                };
                if AssertUnwindSafe(run).catch_unwind().await.is_err() {
                    task.finish(Some(Status::new(13, "Stream source panicked")), false);
                }
            })
        });
        Self {
            shared,
            start: Some(start),
        }
    }
    pub fn start(&mut self) {
        if let Some(start) = self.start.take()
            && !self.shared.buffer.lock().unwrap().stats.closed
        {
            start();
        }
    }
    pub fn handle(&self) -> StreamBridgeHandle<T> {
        StreamBridgeHandle(self.shared.clone())
    }
}
impl<T: Send + 'static> Stream for BoundedStreamBridge<T> {
    type Item = Result<T, Status>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.start();
        self.shared.consumer.register(cx.waker());
        let mut b = self.shared.buffer.lock().unwrap();
        if b.stats.closed {
            return Poll::Ready(b.error.take().map(Err));
        }
        if b.stats.paused {
            return Poll::Pending;
        }
        if let Some((item, weight)) = b.queue.pop_front() {
            b.budget.release(weight, 1);
            b.stats.pending_bytes = b.budget.bytes();
            b.stats.pending_items = b.budget.events();
            b.stats.delivered += 1;
            if b.queue.is_empty() && b.stats.source_done {
                b.stats.closed = true;
            }
            drop(b);
            self.shared.changes.send_replace(());
            return Poll::Ready(Some(Ok(item)));
        }
        Poll::Pending
    }
}
impl<T> Drop for BoundedStreamBridge<T> {
    fn drop(&mut self) {
        self.shared.finish(None, true);
    }
}
/// A demand-driven bridge without application queue limits.
pub fn stream_bridge<T: Send + 'static>(
    source: impl Stream<Item = Result<T, Status>> + Send + 'static,
) -> BoundedStreamBridge<T> {
    BoundedStreamBridge::new(move || source, |_| 0, Default::default(), true)
}
