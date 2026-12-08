// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::RpcWasmTransport;
use js_sys::{Function, Reflect, Uint8Array};
use rpc_rust::{Endpoint, Role, Status};
use std::{cell::RefCell, rc::Rc, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Semaphore, mpsc, oneshot},
};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};

/// Installs the callback pair used by rpc_dart_wasm's JavaScript host.
/// Keep the guest alive for the lifetime of the endpoint.
pub struct RpcWasmGuest {
    callback: Closure<dyn FnMut(Uint8Array)>,
    stop: Option<oneshot::Sender<()>>,
}
impl RpcWasmGuest {
    /// Install the receiver synchronously so frames arriving during startup are buffered.
    pub fn install() -> Result<(Self, RpcWasmTransport), Status> {
        let global = js_sys::global();
        let key = JsValue::from_str("rpcWasmReceiveBytes");
        let failure = || Status::new(9, "Missing or occupied JavaScript RPC bridge");
        if Reflect::get(&global, &key)
            .map_err(|_| failure())?
            .is_function()
        {
            return Err(failure());
        }
        let send: Function = Reflect::get(&global, &"_rpcWasmSendBytes".into())
            .map_err(|_| failure())?
            .dyn_into()
            .map_err(|_| failure())?;
        let (bridge, transport) = RpcWasmTransport::pair();
        let (tx, mut rx) = mpsc::channel(256);
        let (stop, mut stopped) = oneshot::channel();
        let (fail, mut failed) = oneshot::channel();
        let fail = Rc::new(RefCell::new(Some(fail)));
        let budget = Arc::new(Semaphore::new(64 * 1024 * 1024));
        let callback = Closure::wrap(Box::new(move |bytes: Uint8Array| {
            let Ok(permit) = budget.clone().try_acquire_many_owned(bytes.length()) else {
                if let Some(f) = fail.borrow_mut().take() {
                    let _ = f.send(());
                }
                return;
            };
            if tx.try_send((bytes.to_vec(), permit)).is_err()
                && let Some(f) = fail.borrow_mut().take()
            {
                let _ = f.send(());
            }
        }) as Box<dyn FnMut(Uint8Array)>);
        if !Reflect::set(&global, &key, callback.as_ref()).map_err(|_| failure())? {
            return Err(failure());
        }
        js_sys::futures::spawn_local(async move {
            let mut input = bridge.incoming;
            let mut output = bridge.outgoing;
            let read = async {
                while let Some((bytes, _permit)) = rx.recv().await {
                    if input.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            };
            let write = async {
                let mut buf = vec![0; 64 * 1024];
                while let Ok(n) = output.read(&mut buf).await {
                    if n == 0 || send.call1(&global, &Uint8Array::from(&buf[..n])).is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = read => {}
                _ = write => {}
                _ = &mut stopped => {}
                _ = &mut failed => {}
            }
        });
        Ok((
            Self {
                callback,
                stop: Some(stop),
            },
            transport,
        ))
    }
    /// Install the guest and complete the channel handshake with its host.
    pub async fn connect(role: Role) -> Result<(Self, Endpoint), Status> {
        let (guest, transport) = Self::install()?;
        Ok((guest, transport.connect(role).await?))
    }
}
impl Drop for RpcWasmGuest {
    fn drop(&mut self) {
        let global = js_sys::global();
        let key = JsValue::from_str("rpcWasmReceiveBytes");
        if Reflect::get(&global, &key).is_ok_and(|v| v == *self.callback.as_ref()) {
            let _ = Reflect::delete_property(&global, &key);
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}
