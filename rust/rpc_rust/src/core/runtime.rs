// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Task spawning and timers for native Tokio and JavaScript-hosted WebAssembly.
use std::{future::Future, time::Duration};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use std::time::SystemTime;
#[cfg(target_arch = "wasm32")]
pub(crate) use web_time::SystemTime;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn spawn(task: impl Future<Output = ()> + Send + 'static) {
    tokio::spawn(task);
}
#[cfg(target_arch = "wasm32")]
pub(crate) fn spawn(task: impl Future<Output = ()> + 'static) {
    js_sys::futures::spawn_local(task);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}
#[cfg(target_arch = "wasm32")]
pub(crate) async fn sleep(duration: Duration) {
    // Keep the JavaScript timer on its event loop. The receiver can also be
    // used by middleware shared with the native runtime.
    let (mut done, wake) = tokio::sync::oneshot::channel();
    spawn(async move {
        tokio::select! {
            _ = done.closed() => {}
            _ = local_sleep(duration) => { let _ = done.send(()); }
        }
    });
    let _ = wake.await;
}

#[cfg(target_arch = "wasm32")]
async fn local_sleep(duration: Duration) {
    let mut ms =
        duration.as_millis() + u128::from(!duration.subsec_nanos().is_multiple_of(1_000_000));
    while ms > 0 {
        let chunk = ms.min(i32::MAX as u128) as u32;
        gloo_timers::future::TimeoutFuture::new(chunk).await;
        ms -= u128::from(chunk);
    }
}
