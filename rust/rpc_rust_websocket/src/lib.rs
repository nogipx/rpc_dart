// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
//! Binary WebSocket transport for rpc_dart and rpc_rust peers.
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
mod server;
#[cfg(not(target_arch = "wasm32"))]
pub use native::{
    connect, connect_with_policy, from_websocket, from_websocket_with_policy, websocket_config,
};
#[cfg(not(target_arch = "wasm32"))]
pub use server::{RpcWebSocketServer, RpcWebSocketServerOptions};
#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(target_arch = "wasm32")]
pub use browser::{connect, connect_with_policy};

fn close_status(close: Option<(u16, &str)>) -> rpc_rust::Status {
    let rpc = match close.map(|(code, _)| code) {
        None | Some(1000..=1002 | 1005 | 1006 | 1012..=1014) => 14,
        Some(1008) => 7,
        Some(1009 | 4413) => 8,
        Some(1003 | 1007 | 1010 | 1011) => 13,
        _ => 2,
    };
    rpc_rust::Status::new(
        rpc,
        close.map_or_else(
            || "WebSocket closed".into(),
            |(code, reason)| format!("WebSocket closed ({code}): {reason}"),
        ),
    )
}
