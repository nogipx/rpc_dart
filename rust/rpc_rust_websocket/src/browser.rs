// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use rpc_rust::{Client, Endpoint, Role, RpcSecurityPolicy, Status};
use std::{cell::RefCell, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Semaphore, mpsc, oneshot, watch},
};
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{BinaryType, CloseEvent, MessageEvent, WebSocket};

struct BrowserSocket {
    socket: WebSocket,
    _open: Closure<dyn FnMut()>,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _close: Closure<dyn FnMut(CloseEvent)>,
}
impl Drop for BrowserSocket {
    fn drop(&mut self) {
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onclose(None);
        let _ = self.socket.close();
    }
}

/// Open the host runtime's WebSocket API, then negotiate the RPC channel.
pub async fn connect(url: &str) -> Result<Endpoint, Status> {
    connect_with_policy(url, Default::default()).await
}
pub async fn connect_with_policy(url: &str, policy: RpcSecurityPolicy) -> Result<Endpoint, Status> {
    policy.validate()?;
    let socket = WebSocket::new(url).map_err(|_| Status::new(14, "Could not open WebSocket"))?;
    socket.set_binary_type(BinaryType::Arraybuffer);
    let (opened, ready) = oneshot::channel();
    let opened = RefCell::new(Some(opened));
    let open = Closure::wrap(Box::new(move || {
        if let Some(tx) = opened.borrow_mut().take() {
            let _ = tx.send(());
        }
    }) as Box<dyn FnMut()>);
    let (closed, mut status) = watch::channel(None);
    let exit = closed.clone();
    let close = Closure::wrap(Box::new(move |e: CloseEvent| {
        exit.send_if_modified(|s| {
            if s.is_some() {
                return false;
            }
            *s = Some(crate::close_status(Some((e.code(), &e.reason()))));
            true
        });
    }) as Box<dyn FnMut(CloseEvent)>);
    let cap = policy.max_channel_frame_bytes();
    let (tx, mut rx) = mpsc::channel(256);
    let space = Arc::new(Semaphore::new(
        policy
            .effective_connection_buffer_bytes()
            .unwrap_or(Semaphore::MAX_PERMITS),
    ));
    let message = Closure::wrap(Box::new(move |e: MessageEvent| {
        let Ok(buffer) = e.data().dyn_into::<js_sys::ArrayBuffer>() else {
            return;
        };
        let bytes = js_sys::Uint8Array::new(&buffer);
        let len = bytes.length();
        if (len as usize) <= cap
            && let Ok(permit) = space.clone().try_acquire_many_owned(len)
            && tx.try_send((bytes.to_vec(), permit)).is_ok()
        {
            return;
        }
        closed.send_replace(Some(Status::new(8, "WebSocket receive buffer exceeded")));
    }) as Box<dyn FnMut(MessageEvent)>);
    socket.set_onopen(Some(open.as_ref().unchecked_ref()));
    socket.set_onmessage(Some(message.as_ref().unchecked_ref()));
    socket.set_onclose(Some(close.as_ref().unchecked_ref()));
    let guarded = BrowserSocket {
        socket,
        _open: open,
        _message: message,
        _close: close,
    };
    tokio::select! {
        result = ready => result.map_err(|_| crate::close_status(None))?,
        result = status.wait_for(Option::is_some) => {
            return Err(result.ok().and_then(|s| s.clone()).unwrap_or_else(|| crate::close_status(None)));
        }
        _ = gloo_timers::future::TimeoutFuture::new(10_000) => {
            return Err(Status::new(14, "WebSocket open timed out"));
        }
    }
    let (rpc, bridge) = tokio::io::duplex(64 * 1024);
    let (mut output, mut input) = tokio::io::split(bridge);
    let (attach, client) = oneshot::channel::<Client>();
    let (failed, failure) = oneshot::channel();
    js_sys::futures::spawn_local(async move {
        let read = async {
            while let Some((bytes, _permit)) = rx.recv().await {
                input.write_all(&bytes).await?;
            }
            Ok(())
        };
        let write = async {
            let mut chunk = vec![0; cap.clamp(1, 64 * 1024)];
            loop {
                let n = output.read(&mut chunk).await?;
                if n == 0 {
                    return Ok(());
                }
                while guarded.socket.buffered_amount() as usize > cap.min(64 * 1024) {
                    gloo_timers::future::TimeoutFuture::new(4).await;
                }
                guarded
                    .socket
                    .send_with_u8_array(&chunk[..n])
                    .map_err(|_| crate::close_status(None))?;
            }
        };
        let result: Result<(), Status> = tokio::select! {
            result = read => result,
            result = write => result,
            result = status.wait_for(Option::is_some) => {
                Err(result.ok().and_then(|s| s.clone()).unwrap_or_else(|| crate::close_status(None)))
            }
        };
        if let Err(cause) = result {
            let _ = failed.send(cause.clone());
            if let Ok(client) = client.await {
                client.close_with_status(cause);
            }
        }
        drop(guarded);
    });
    let (r, w) = tokio::io::split(rpc);
    tokio::select! {
        result = Endpoint::connect_with_policy(r, w, Role::Client, policy) => {
            let endpoint = result?;
            let _ = attach.send(endpoint.client());
            Ok(endpoint)
        },
        result = failure => Err(result.unwrap_or_else(|_| crate::close_status(None))),
    }
}
