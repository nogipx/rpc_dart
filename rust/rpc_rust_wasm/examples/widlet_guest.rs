// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! A loadable Widlet guest. Calling its probe starts a stream FROM Rust to the
//! host's registered Widlet Vsync service and returns two real Flutter ticks.
#![cfg(target_arch = "wasm32")]
use futures_util::StreamExt;
use rpc_rust::{
    Role, RpcContext, RpcResponderContract, RpcResponderEndpoint, Status, rpc_contract,
};
use rpc_rust_wasm::RpcWasmGuest;
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

#[derive(Serialize, Deserialize)]
struct Empty {}
#[derive(Serialize, Deserialize)]
struct Tick {
    us: i64,
}
#[derive(Serialize, Deserialize)]
struct Probe {
    nonce: String,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    nonce: String,
    first_us: i64,
    second_us: i64,
}

rpc_contract! { Vsync("widlet.vsync.v1"){ TICKS:ServerStreaming("ticks",Empty)->Tick } }
rpc_contract! { Guest("example.RustGuest"){ PROBE:Unary("Probe",Probe)->Observation } }

/// Called by the bundle's invokeMain after the host instantiates WebAssembly.
#[wasm_bindgen]
pub fn start_rpc() -> Result<(), JsValue> {
    let (guest, transport) =
        RpcWasmGuest::install().map_err(|e| JsValue::from_str(&e.to_string()))?;
    wasm_bindgen_futures::spawn_local(async move {
        let _guest = guest;
        if let Err(e) = serve(transport).await
            && e.code != 14
        {
            wasm_bindgen::throw_str(&e.to_string());
        }
    });
    Ok(())
}
async fn serve(transport: rpc_rust_wasm::RpcWasmTransport) -> Result<(), Status> {
    let mut endpoint = transport.connect(Role::Server).await?;
    let host = endpoint.caller();
    let mut contract = RpcResponderContract::new();
    contract.add_unary_method(Guest::PROBE, move |probe, _| {
        let host = host.clone();
        async move {
            let mut ticks = host
                .call_server_stream(
                    Vsync::TICKS,
                    &Empty {},
                    RpcContext::default().with_timeout(std::time::Duration::from_secs(8)),
                )
                .await?;
            let ended = || Status::new(13, "Host vsync ended early");
            let first = ticks.next().await.ok_or_else(ended)??;
            let second = ticks.next().await.ok_or_else(ended)??;
            Ok(Observation {
                nonce: probe.nonce,
                first_us: first.us,
                second_us: second.us,
            })
        }
    })?;
    let mut services = RpcResponderEndpoint::new();
    services.register_service_contract(contract)?;
    services.serve(&mut endpoint).await
}
