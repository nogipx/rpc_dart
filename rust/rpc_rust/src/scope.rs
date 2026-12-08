// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{LogScope, RpcLogLevel};
use futures_util::{FutureExt, future::BoxFuture};
use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

type Disposer = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;
struct Scope {
    callbacks: Mutex<Option<Vec<Disposer>>>,
    closed: watch::Sender<bool>,
    timeout: Duration,
    log: LogScope,
}
#[derive(Clone)]
pub struct RpcCallScope(Arc<Scope>);
impl RpcCallScope {
    pub fn new(timeout: Duration, log: LogScope) -> Self {
        Self(Arc::new(Scope {
            callbacks: Mutex::new(Some(Vec::new())),
            closed: watch::channel(false).0,
            timeout,
            log,
        }))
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
        crate::runtime::spawn(async move {
            scope.run(cb).await;
        });
    }
    async fn run(&self, cb: Disposer) {
        let task = AssertUnwindSafe(async { cb().await }).catch_unwind();
        tokio::select! {
            r=task=>if r.is_err(){self.0.log.log(RpcLogLevel::Error,||"Call scope disposer panicked".into());},
            _=crate::runtime::sleep(self.0.timeout)=>self.0.log.log(RpcLogLevel::Warning,||"Call scope disposer timed out".into())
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
        crate::runtime::spawn(async move {
            for cb in list.into_iter().rev() {
                scope.run(cb).await;
            }
            scope.0.closed.send_replace(true);
        });
    }
    pub async fn close(&self) {
        self.start_close();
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
        let accepted = self.state.send_if_modified(|s| {
            if s.draining {
                false
            } else {
                s.active += 1;
                true
            }
        });
        accepted.then(|| Active(self.clone()))
    }
    pub async fn drain(&self, timeout: Duration) {
        self.mark_draining();
        let mut state = self.state.subscribe();
        tokio::select! {
            _=state.wait_for(|s|s.active==0)=>{},
            _=crate::runtime::sleep(timeout)=>{self.stop.send_replace(true);}
        }
    }
    pub(crate) async fn stopped(&self) {
        let mut stop = self.stop.subscribe();
        let _ = stop.wait_for(|b| *b).await;
    }
}
