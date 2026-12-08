// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::{LogScope, RpcLogLevel};
use futures_util::{
    FutureExt, Stream, StreamExt,
    future::{AbortHandle, BoxFuture, abortable},
};
use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

pub fn notify_without_dying(what: &str, log: &LogScope, notify: impl FnOnce()) {
    if std::panic::catch_unwind(AssertUnwindSafe(notify)).is_err() {
        log.log(RpcLogLevel::Error, || {
            format!("User callback {what} panicked")
        });
    }
}

/// Poll externally owned work until idle or the monotonic shutdown budget expires.
pub async fn drain_until_idle<F: Future<Output = usize>>(
    mut pending: impl FnMut() -> F,
    budget: Duration,
    unit: &str,
    log: &LogScope,
) -> usize {
    let start = crate::RpcInstant::now();
    let mut count = pending().await;
    if count == 0 {
        return 0;
    }
    log.log(RpcLogLevel::Info, || {
        format!("Draining {count} in-flight {unit}(s) before shutdown")
    });
    while count > 0 && start.elapsed() < budget {
        runtime::sleep(
            budget
                .saturating_sub(start.elapsed())
                .min(Duration::from_millis(25)),
        )
        .await;
        count = pending().await;
    }
    if count == 0 {
        log.log(RpcLogLevel::Info, || {
            format!("Drain complete; no {unit} is in flight")
        });
    } else {
        log.log(RpcLogLevel::Warning, || {
            format!("Drain budget expired with {count} {unit}(s) still in flight")
        });
    }
    count
}

type Disposer = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;
struct Scope {
    callbacks: Mutex<Option<Vec<Disposer>>>,
    closed: watch::Sender<bool>,
    timeout: Duration,
    log: LogScope,
    context: Option<crate::RpcContext>,
}
#[derive(Clone)]
pub struct RpcCallScope(Arc<Scope>);
impl RpcCallScope {
    pub const DEFAULT_DISPOSER_TIMEOUT: Duration = Duration::from_secs(5);
    pub fn new(timeout: Duration, log: LogScope) -> Self {
        Self::build(timeout, log, None)
    }
    fn build(timeout: Duration, log: LogScope, context: Option<crate::RpcContext>) -> Self {
        Self(Arc::new(Scope {
            callbacks: Mutex::new(Some(Vec::new())),
            closed: watch::channel(false).0,
            timeout,
            log,
            context,
        }))
    }
    /// Also close when the originating context expires or is cancelled.
    pub fn from_context(context: &crate::RpcContext, timeout: Duration) -> Self {
        let mut context = context.clone();
        context.call_scope = None;
        let token = context.cancellation_token.clone();
        let remaining = context.remaining_time();
        let scope = Self::build(timeout, context.log.clone(), Some(context));
        if token.is_some() || remaining.is_some() {
            let weak = Arc::downgrade(&scope.0);
            let mut closed = scope.0.closed.subscribe();
            runtime::spawn(async move {
                let cancelled = async {
                    if let Some(t) = token {
                        t.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                };
                let deadline = async {
                    if let Some(d) = remaining {
                        runtime::sleep(d).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                };
                tokio::select! {
                    _ = closed.wait_for(|closed| *closed) => return,
                    _ = cancelled => {}
                    _ = deadline => {}
                }
                if let Some(scope) = weak.upgrade() {
                    Self(scope).start_close();
                }
            });
        }
        scope
    }
    pub fn remaining(&self) -> Option<Duration> {
        self.0
            .context
            .as_ref()
            .and_then(crate::RpcContext::remaining_time)
    }
    pub fn disposer_timeout(&self) -> Duration {
        self.0.timeout
    }
    pub fn cancellation_token(&self) -> Option<&crate::RpcCancellationToken> {
        self.0.context.as_ref()?.cancellation_token.as_ref()
    }
    pub fn use_resource<T, F, Fut>(&self, resource: Arc<T>, dispose: F) -> Arc<T>
    where
        T: Send + Sync + 'static,
        F: FnOnce(Arc<T>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let owned = resource.clone();
        self.on_dispose(move || dispose(owned));
        resource
    }
    pub fn track<T: Send + 'static>(
        &self,
        source: impl Stream<Item = Result<T, crate::Status>> + Send + 'static,
    ) -> crate::BoundedStreamBridge<T> {
        let bridge = crate::stream_bridge(source);
        let handle = bridge.handle();
        if self.is_closed() {
            handle.close();
        } else {
            self.on_dispose(move || async move {
                handle.close();
            });
        }
        bridge
    }
    pub fn listen<T: Send + 'static>(
        &self,
        source: impl Stream<Item = T> + Send + 'static,
        mut on_item: impl FnMut(T) + Send + 'static,
    ) -> AbortHandle {
        let (reading, handle) = abortable(async move {
            futures_util::pin_mut!(source);
            while let Some(item) = source.next().await {
                on_item(item);
            }
        });
        if self.is_closed() {
            handle.abort();
            return handle;
        }
        let stop = handle.clone();
        self.on_dispose(move || async move {
            stop.abort();
        });
        runtime::spawn(async move {
            let _ = reading.await;
        });
        handle
    }
    pub fn on_dispose<F, Fut>(&self, callback: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let cb: Disposer = Box::new(|| Box::pin(callback()));
        let mut callbacks = self.0.callbacks.lock().unwrap();
        if let Some(list) = callbacks.as_mut() {
            list.push(cb);
            return;
        }
        drop(callbacks);
        let scope = self.clone();
        runtime::spawn(async move {
            scope.run(cb).await;
        });
    }
    async fn run(&self, cb: Disposer) {
        let task = AssertUnwindSafe(async { cb().await }).catch_unwind();
        tokio::select! {
            result = task => {
                if result.is_err() {
                    self.0.log.error("Call scope disposer panicked");
                }
            }
            _ = runtime::sleep(self.0.timeout) => {
                self.0.log.warning("Call scope disposer timed out");
            }
        }
    }
    fn start_close(&self) {
        let Some(list) = self.0.callbacks.lock().unwrap().take() else {
            return;
        };
        if list.is_empty() {
            self.0.closed.send_replace(true);
            return;
        }
        let scope = self.clone();
        runtime::spawn(async move {
            for cb in list.into_iter().rev() {
                scope.run(cb).await;
            }
            scope.0.closed.send_replace(true);
        });
    }
    pub async fn close(&self) {
        self.start_close();
        self.done().await;
    }
    pub async fn done(&self) {
        let mut closed = self.0.closed.subscribe();
        let _ = closed.wait_for(|b| *b).await;
    }
    pub fn is_closed(&self) -> bool {
        self.0.callbacks.lock().unwrap().is_none()
    }
}
pub(crate) struct Cleanup(pub RpcCallScope);
impl Drop for Cleanup {
    fn drop(&mut self) {
        self.0.start_close();
    }
}

#[derive(Clone, Copy, Default)]
struct Activity {
    draining: bool,
    active: usize,
}
#[derive(Clone)]
pub struct RpcDrainHandle {
    state: watch::Sender<Activity>,
    stop: watch::Sender<bool>,
}
impl Default for RpcDrainHandle {
    fn default() -> Self {
        Self {
            state: watch::channel(Activity::default()).0,
            stop: watch::channel(false).0,
        }
    }
}
pub(crate) struct Active(RpcDrainHandle);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.state.send_modify(|s| s.active -= 1);
    }
}
impl RpcDrainHandle {
    pub fn mark_draining(&self) {
        self.state.send_modify(|s| s.draining = true);
    }
    pub fn active_count(&self) -> usize {
        self.state.borrow().active
    }
    pub fn is_draining(&self) -> bool {
        self.state.borrow().draining
    }
    pub(crate) fn admit(&self) -> Option<Active> {
        self.admit_limited(usize::MAX).ok()
    }
    pub(crate) fn admit_limited(&self, max: usize) -> Result<Active, crate::Status> {
        let mut draining = false;
        let accepted = self.state.send_if_modified(|s| {
            draining = s.draining;
            if s.draining || s.active >= max {
                false
            } else {
                s.active += 1;
                true
            }
        });
        if accepted {
            Ok(Active(self.clone()))
        } else if draining {
            Err(crate::Status::new(14, "Endpoint is draining"))
        } else {
            Err(crate::Status::at_capacity("Too many concurrent handlers"))
        }
    }
    pub async fn drain(&self, timeout: Duration) {
        self.mark_draining();
        let mut state = self.state.subscribe();
        tokio::select! {
            _ = state.wait_for(|state| state.active == 0) => {}
            _ = runtime::sleep(timeout) => {
                self.stop.send_replace(true);
            }
        }
    }
    pub(crate) async fn stopped(&self) {
        let mut stop = self.stop.subscribe();
        let _ = stop.wait_for(|b| *b).await;
    }
}
