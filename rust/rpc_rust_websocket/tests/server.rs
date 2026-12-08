// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use futures_util::{SinkExt, StreamExt};
use rpc_rust::{RpcContext, RpcServerMode};
use rpc_rust_websocket::{RpcWebSocketServer, RpcWebSocketServerOptions, connect};
use std::{sync::Arc, time::Duration};
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

#[tokio::test]
async fn bound_server_accepts_rpc_calls_and_releases_the_listening_socket() {
    let mut options =
        RpcWebSocketServerOptions::new(RpcServerMode::Responder(Arc::new(|_| Ok(()))));
    options.max_connections = Some(1);
    let (server, address) = RpcWebSocketServer::bind("127.0.0.1:0", options)
        .await
        .unwrap();
    let url = format!("ws://{address}/rpc");
    let client = connect(&url).await.unwrap();
    client
        .caller()
        .ping(RpcContext::default().with_timeout(Duration::from_secs(2)))
        .await
        .unwrap();
    assert_eq!(server.endpoints().len(), 1);
    assert!(connect(&url).await.is_err());
    server.stop(Some(Duration::from_secs(1))).await;
    assert!(server.endpoints().is_empty());
    assert!(!server.is_running());
    assert!(connect(&url).await.is_err());
}

#[tokio::test]
async fn a_close_code_reaches_an_inflight_rpc_and_an_idle_ping_is_answered() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/rpc", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let preface = ws.next().await.unwrap().unwrap();
        ws.send(preface).await.unwrap();
        ws.send(Message::Text("keepalive".into())).await.unwrap();
        ws.send(Message::Ping(vec![42].into())).await.unwrap();
        while let Some(Ok(message)) = ws.next().await {
            if matches!(message, Message::Pong(ref b) if b.as_ref() == [42]) {
                break;
            }
        }
        ws.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: "policy".into(),
        })))
        .await
        .unwrap();
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        let endpoint = connect(&url).await.unwrap();
        let error = endpoint
            .caller()
            .ping(Default::default())
            .await
            .unwrap_err();
        assert_eq!(error.code, 7);
        peer.await.unwrap();
    })
    .await
    .unwrap();
}
