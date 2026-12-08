// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! A WASM client using the host runtime's WebSocket API.
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub async fn health_check(url: String, service: String) -> Result<i32, JsError> {
    use rpc_rust::{GrpcHealthCheckContract, GrpcHealthCheckRequest, RpcContext};
    use std::time::Duration;
    let endpoint = rpc_rust_websocket::connect(&url).await?;
    let caller = endpoint.caller();
    let context = RpcContext::default().with_timeout(Duration::from_secs(5));
    caller.ping(context.clone()).await?;
    let response = caller
        .call_unary(
            GrpcHealthCheckContract::CHECK,
            &GrpcHealthCheckRequest { service },
            context,
        )
        .await?;
    Ok(response.status as i32)
}
