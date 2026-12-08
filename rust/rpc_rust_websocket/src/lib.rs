// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
//! Connect a Rust RPC endpoint to an upgraded WebSocket.
use futures_util::{SinkExt, StreamExt};
use rpc_rust::{Endpoint, Role, Status};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

/// Open a ws:// or wss:// connection. TLS uses the platform trust store.
pub async fn connect(url: &str) -> Result<Endpoint, Status> {
    let (ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|e| Status::new(14, e.to_string()))?;
    from_websocket(ws, Role::Client).await
}

/// Run RPC on an already upgraded WebSocket. The caller owns TLS and HTTP upgrade policy.
pub async fn from_websocket<S>(socket: WebSocketStream<S>, role: Role) -> Result<Endpoint, Status>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (rpc, bridge) = tokio::io::duplex(64 * 1024);
    let (mut output, mut input) = tokio::io::split(bridge);
    let (mut sink, mut source) = socket.split();
    tokio::spawn(async move {
        let read = async {
            while let Some(Ok(message)) = source.next().await {
                match message {
                    Message::Binary(bytes) => {
                        if input.write_all(&bytes).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        };
        let write = async {
            let mut chunk = vec![0; 64 * 1024];
            loop {
                match output.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sink
                            .send(Message::binary(chunk[..n].to_vec()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        };
        tokio::select! {_=read=>{},_=write=>{}}
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), sink.close()).await;
    });
    let (reader, writer) = tokio::io::split(rpc);
    Endpoint::connect(reader, writer, role).await
}
