// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::{Bytes, Status};
use bytes::BytesMut;
use futures_util::{Stream, StreamExt, stream};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
};

#[derive(Default)]
struct Batch {
    pending: Vec<Bytes>,
    bytes: usize,
    generation: u64,
    ready: std::collections::VecDeque<Bytes>,
    writing: bool,
}
/// Combines small writes produced in one turn, preserving the order of large writes.
pub struct RpcWriteCoalescer {
    batch: Mutex<Batch>,
    write: Box<dyn Fn(Bytes) + Send + Sync>,
    pub max_bytes: usize,
    pub direct_bytes: usize,
}
impl RpcWriteCoalescer {
    pub fn new(
        max_bytes: usize,
        direct_bytes: usize,
        write: impl Fn(Bytes) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            batch: Default::default(),
            write: Box::new(write),
            max_bytes,
            direct_bytes,
        })
    }
    fn take(batch: &mut Batch) -> Option<Bytes> {
        batch.generation = batch.generation.wrapping_add(1);
        let size = std::mem::take(&mut batch.bytes);
        if batch.pending.is_empty() {
            return None;
        }
        if batch.pending.len() == 1 {
            return batch.pending.pop();
        }
        let mut bytes = BytesMut::with_capacity(size);
        for b in batch.pending.drain(..) {
            bytes.extend_from_slice(&b);
        }
        Some(bytes.freeze())
    }
    pub fn add(self: &Arc<Self>, data: Bytes) {
        let mut batch = self.batch.lock().unwrap();
        if data.len() >= self.direct_bytes {
            if let Some(b) = Self::take(&mut batch) {
                batch.ready.push_back(b);
            }
            batch.ready.push_back(data);
            self.write_ready(batch);
            return;
        }
        let first = batch.pending.is_empty();
        batch.bytes += data.len();
        batch.pending.push(data);
        if batch.bytes >= self.max_bytes {
            if let Some(b) = Self::take(&mut batch) {
                batch.ready.push_back(b);
            }
            self.write_ready(batch);
        } else if first {
            let generation = batch.generation;
            drop(batch);
            let weak = Arc::downgrade(self);
            runtime::spawn(async move {
                tokio::task::yield_now().await;
                if let Some(writer) = weak.upgrade() {
                    writer.flush_generation(Some(generation));
                }
            });
        }
    }
    pub fn flush(&self) {
        self.flush_generation(None);
    }
    fn flush_generation(&self, generation: Option<u64>) {
        let mut batch = self.batch.lock().unwrap();
        if generation.is_some_and(|g| g != batch.generation) {
            return;
        }
        if let Some(b) = Self::take(&mut batch) {
            batch.ready.push_back(b);
        }
        self.write_ready(batch);
    }
    fn write_ready<'a>(&'a self, mut batch: std::sync::MutexGuard<'a, Batch>) {
        if batch.writing {
            return;
        }
        batch.writing = true;
        while let Some(bytes) = batch.ready.pop_front() {
            drop(batch);
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.write)(bytes)));
            batch = self.batch.lock().unwrap();
            if let Err(panic) = result {
                batch.writing = false;
                drop(batch);
                std::panic::resume_unwind(panic);
            }
        }
        batch.writing = false;
    }
    pub fn discard(&self) {
        let mut batch = self.batch.lock().unwrap();
        batch.pending.clear();
        batch.bytes = 0;
        batch.generation = batch.generation.wrapping_add(1);
    }
}

#[derive(Default, Clone, Copy)]
struct Backlog {
    bytes: usize,
    paused: bool,
}
#[derive(Clone)]
pub struct RpcWriteBacklog {
    limit: Option<usize>,
    state: watch::Sender<Backlog>,
}
impl RpcWriteBacklog {
    pub const DEFAULT_SERVER_MAX: usize = 1 << 20;
    pub fn new(max_unsent_bytes: Option<usize>) -> Self {
        Self {
            limit: max_unsent_bytes,
            state: watch::channel(Backlog::default()).0,
        }
    }
    pub fn unsent_bytes(&self) -> usize {
        self.state.borrow().bytes
    }
    pub async fn wait_for_read(&self) {
        let _ = self.state.subscribe().wait_for(|s| !s.paused).await;
    }
    pub fn reads<T: Send + 'static>(
        &self,
        source: impl Stream<Item = T> + Send + 'static,
    ) -> impl Stream<Item = T> + Send + 'static {
        let state = self.clone();
        stream::unfold(
            (Box::pin(source), state),
            |(mut source, backlog)| async move {
                backlog.wait_for_read().await;
                source.next().await.map(|item| (item, (source, backlog)))
            },
        )
    }
    pub async fn pipe(
        &self,
        source: impl Stream<Item = Result<Bytes, Status>>,
        mut writer: impl AsyncWrite + Unpin,
    ) -> Result<(), Status> {
        let Some(limit) = self.limit else {
            let mut source = std::pin::pin!(source);
            while let Some(bytes) = source.next().await {
                writer.write_all(&bytes?).await?;
            }
            writer.flush().await?;
            return Ok(());
        };
        // Each queued write owns its charge. Dropping either future releases
        // outstanding charges even when the pipe is cancelled mid-write.
        struct Charge(usize, usize, watch::Sender<Backlog>);
        impl Drop for Charge {
            fn drop(&mut self) {
                self.2.send_modify(|s| {
                    s.bytes = s.bytes.saturating_sub(self.0);
                    if s.bytes <= self.1 / 2 {
                        s.paused = false;
                    }
                });
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<(Bytes, Charge)>();
        let feed = async move {
            let mut source = std::pin::pin!(source);
            while let Some(bytes) = source.next().await {
                let bytes = bytes?;
                let n = bytes.len();
                self.state.send_modify(|s| {
                    s.bytes = s.bytes.saturating_add(n);
                    if s.bytes > limit {
                        s.paused = true;
                    }
                });
                tx.send((bytes, Charge(n, limit, self.state.clone())))
                    .map_err(|_| Status::closed())?;
                tokio::task::yield_now().await;
            }
            Ok::<(), Status>(())
        };
        let write = async move {
            while let Some((bytes, charge)) = rx.recv().await {
                writer.write_all(&bytes).await?;
                drop(charge);
            }
            writer.flush().await?;
            Ok::<(), Status>(())
        };
        tokio::try_join!(feed, write)?;
        Ok(())
    }
}
