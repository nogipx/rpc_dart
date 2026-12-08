// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
pub(crate) mod call_scope;
pub(crate) mod context;
mod method;
pub(crate) mod responder;
mod service;

pub use call_scope::{RpcCallScope, RpcDrainHandle, drain_until_idle, notify_without_dying};
pub use context::{RpcCancellationToken, RpcContext, RpcContextKey, RpcInstant};
pub use method::{Bidirectional, ClientStreaming, RpcMethod, ServerStreaming, Unary};
pub use responder::RpcResponderContract;
pub use service::*;
