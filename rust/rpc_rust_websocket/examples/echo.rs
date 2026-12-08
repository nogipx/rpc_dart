// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! A native WebSocket server and client sharing a typed RPC contract.
use rpc_rust::{RpcContext, RpcResponderContract, RpcServerMode, RpcString, Status, rpc_contract};
use rpc_rust_websocket::{RpcWebSocketServer, RpcWebSocketServerOptions, connect};
use std::{sync::Arc, time::Duration};

rpc_contract! {
    Echo("example.Echo") {
        SAY: Unary("Say", RpcString) -> RpcString,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Status> {
    let mode = RpcServerMode::Responder(Arc::new(|responder| {
        let mut service = RpcResponderContract::new();
        service.add_unary_method(Echo::SAY, |message, _| async move { Ok(message) })?;
        responder.register_service_contract(service)
    }));
    let (server, address) =
        RpcWebSocketServer::bind("127.0.0.1:0", RpcWebSocketServerOptions::new(mode)).await?;

    let client = connect(&format!("ws://{address}/rpc")).await?;
    let request = RpcString::new("Hello over WebSocket".into());
    let context = RpcContext::default().with_timeout(Duration::from_secs(5));
    let reply = client
        .caller()
        .call_unary(Echo::SAY, &request, context)
        .await?;
    println!("{}", reply.value);

    client.close();
    server.stop(None).await;
    Ok(())
}
