// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
//! A byte bridge between a Rust endpoint and an embedded guest. The runtime
//! passes channel bytes verbatim. Each side can start RPCs after the handshake.

mod transport;
pub use transport::{RpcWasmBridge, RpcWasmTransport};

#[cfg(target_arch = "wasm32")]
mod guest;
#[cfg(target_arch = "wasm32")]
pub use guest::RpcWasmGuest;
