// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use futures_util::{SinkExt, StreamExt};
use rpc_rust::{Client, Endpoint, Role, RpcSecurityPolicy, Status};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        protocol::{CloseFrame, WebSocketConfig},
    },
};

/// Configure the WebSocket reader before upgrade so fragmented messages obey the RPC limit.
pub fn websocket_config(policy: &RpcSecurityPolicy) -> WebSocketConfig {
    let limit = policy.max_channel_frame_bytes();
    WebSocketConfig::default()
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit))
}
fn close_status(close: Option<&CloseFrame>) -> Status {
    crate::close_status(close.map(|f| (u16::from(f.code), f.reason.as_str())))
}

pub(crate) fn ws_error(error: tokio_tungstenite::tungstenite::Error) -> Status {
    use tokio_tungstenite::tungstenite::Error;
    let code = match error {
        Error::Capacity(_) => 8,
        Error::Http(ref response) => {
            rpc_rust::RpcStatus::from_http_status(response.status().as_u16()) as u8
        }
        _ => 14,
    };
    Status::new(code, error.to_string())
}

/// Open a ws:// or wss:// connection. TLS uses the platform trust store.
pub async fn connect(url: &str) -> Result<Endpoint, Status> {
    connect_with_policy(url, RpcSecurityPolicy::default()).await
}
pub async fn connect_with_policy(url: &str, policy: RpcSecurityPolicy) -> Result<Endpoint, Status> {
    let (ws, _) =
        tokio_tungstenite::connect_async_with_config(url, Some(websocket_config(&policy)), false)
            .await
            .map_err(ws_error)?;
    from_websocket_with_policy(ws, Role::Client, policy).await
}

/// Run RPC on an already upgraded WebSocket. The caller owns TLS and HTTP upgrade policy.
pub async fn from_websocket<S>(socket: WebSocketStream<S>, role: Role) -> Result<Endpoint, Status>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    from_websocket_with_policy(socket, role, RpcSecurityPolicy::default()).await
}
pub async fn from_websocket_with_policy<S>(
    socket: WebSocketStream<S>,
    role: Role,
    policy: RpcSecurityPolicy,
) -> Result<Endpoint, Status>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (rpc, bridge) = tokio::io::duplex(64 * 1024);
    let (mut output, mut input) = tokio::io::split(bridge);
    let (mut sink, mut source) = socket.split();
    let (ready, mut client) = tokio::sync::oneshot::channel::<Client>();
    let (failed, mut failure) = tokio::sync::oneshot::channel::<Status>();
    let cap = policy.max_channel_frame_bytes();
    tokio::spawn(async move {
        let (flush, mut flush_due) = tokio::sync::mpsc::channel(1);
        let read = async {
            while let Some(message) = source.next().await {
                match message.map_err(ws_error)? {
                    Message::Binary(bytes) => {
                        if bytes.len() > cap {
                            return Err(Status::new(8, "WebSocket message exceeds policy"));
                        }
                        input.write_all(&bytes).await?;
                    }
                    Message::Close(frame) => return Err(close_status(frame.as_ref())),
                    Message::Ping(_) => {
                        let _ = flush.try_send(());
                    }
                    _ => {}
                }
            }
            Err(close_status(None))
        };
        let write = async {
            let mut chunk = vec![0; cap.clamp(1, 64 * 1024)];
            loop {
                tokio::select! {
                    n = output.read(&mut chunk) => {
                        let n = n?;
                        if n == 0 {
                            return Ok(());
                        }
                        sink.send(Message::binary(chunk[..n].to_vec())).await.map_err(ws_error)?;
                    }
                    Some(()) = flush_due.recv() => sink.flush().await.map_err(ws_error)?,
                }
            }
        };
        let result: Result<(), Status> = tokio::select! {
            result = read => result,
            result = write => result,
        };
        if let Err(status) = result {
            let _ = failed.send(status.clone());
            if let Ok(handle) = (&mut client).await {
                handle.close_with_status(status);
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), sink.close()).await;
    });
    let (reader, writer) = tokio::io::split(rpc);
    tokio::select! {
        result = Endpoint::connect_with_policy(reader, writer, role, policy) => {
            let endpoint = result?;
            let _ = ready.send(endpoint.client());
            Ok(endpoint)
        }
        result = &mut failure => Err(result.unwrap_or_else(|_| close_status(None)))
    }
}
