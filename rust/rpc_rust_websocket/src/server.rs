// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{from_websocket_with_policy, websocket_config};
use futures_util::{Stream, StreamExt, stream::FuturesUnordered};
use rpc_rust::{
    LogScope, Role, RpcCallerEndpoint, RpcCancellationToken, RpcConnectionHost, RpcLogLevel,
    RpcSecurityPolicy, RpcServerMode, Status,
};
use rpc_rust_socket::RpcHeaderBoundedServerSocket;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, ToSocketAddrs},
    sync::watch,
};
use tokio_tungstenite::WebSocketStream;

pub struct RpcWebSocketServerOptions {
    pub mode: RpcServerMode,
    pub policy: RpcSecurityPolicy,
    pub max_connections: Option<usize>,
    pub compression_enabled: bool,
    pub log: LogScope,
}
impl RpcWebSocketServerOptions {
    pub fn new(mode: RpcServerMode) -> Self {
        Self {
            mode,
            policy: Default::default(),
            max_connections: None,
            compression_enabled: false,
            log: LogScope::noop(),
        }
    }
}

/// Serves independently upgraded connections. Admission includes pending RPC handshakes.
pub struct RpcWebSocketServer {
    host: RpcConnectionHost,
    stopping: RpcCancellationToken,
    finished: watch::Receiver<bool>,
    listener: Option<Arc<RpcHeaderBoundedServerSocket>>,
}
impl RpcWebSocketServer {
    pub fn start<S>(
        connections: impl Stream<Item = Result<WebSocketStream<S>, Status>> + Send + 'static,
        options: RpcWebSocketServerOptions,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::start_handshakes(
            connections.map(|s| Ok::<_, Status>(std::future::ready(s))),
            options,
        )
    }
    /// Bind a native TCP listener and perform bounded HTTP and RPC handshakes.
    pub async fn bind(
        addr: impl ToSocketAddrs,
        options: RpcWebSocketServerOptions,
    ) -> Result<(Self, SocketAddr), Status> {
        let listener = TcpListener::bind(addr).await?;
        let address = listener.local_addr()?;
        let config = websocket_config(&options.policy);
        let listener = Arc::new(RpcHeaderBoundedServerSocket::new(
            listener,
            Some(RpcHeaderBoundedServerSocket::default_max_header_bytes(
                &options.policy,
            )),
            Some(Duration::from_secs(10)),
            options.max_connections,
        ));
        let incoming = futures_util::stream::unfold(
            (listener.clone(), config),
            |(listener, config)| async move {
                let result = listener.accept().await.map(|(io, _)| async move {
                    tokio_tungstenite::accept_async_with_config(io, Some(config))
                        .await
                        .map_err(crate::native::ws_error)
                });
                Some((result, (listener, config)))
            },
        );
        let mut server = Self::start_handshakes(incoming, options);
        server.listener = Some(listener);
        Ok((server, address))
    }
    fn start_handshakes<S, F>(
        connections: impl Stream<Item = Result<F, Status>> + Send + 'static,
        options: RpcWebSocketServerOptions,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: Future<Output = Result<WebSocketStream<S>, Status>> + Send + 'static,
    {
        let host = RpcConnectionHost::new(
            options.mode,
            options.max_connections,
            options.compression_enabled,
            options.log.clone(),
        );
        let stopping = RpcCancellationToken::new();
        let stop = stopping.clone();
        let serving = host.clone();
        let (finished, state) = watch::channel(false);
        tokio::spawn(async move {
            futures_util::pin_mut!(connections);
            let mut opening = FuturesUnordered::new();
            let mut done = false;
            loop {
                if done && opening.is_empty() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    Some(result) = opening.next(), if !opening.is_empty() => {
                        let result: Result<rpc_rust::Endpoint, Status> = result;
                        if let Err(error) = result.and_then(|endpoint| serving.serve(endpoint, None, None)) {
                            options.log.log(RpcLogLevel::Warning, || {
                                format!("WebSocket connection failed: {error}")
                            });
                        }
                    }
                    next = connections.next(), if !done => match next {
                        None => done = true,
                        Some(Err(error)) => options.log.log(RpcLogLevel::Warning, || {
                            format!("WebSocket accept failed: {error}")
                        }),
                        Some(Ok(upgrade)) if serving.admit(opening.len()) => {
                            let policy = options.policy.clone();
                            opening.push(async move {
                                from_websocket_with_policy(upgrade.await?, Role::Server, policy).await
                            });
                        },
                        Some(Ok(_)) => {}
                    }
                }
            }
            finished.send_replace(true);
        });
        Self {
            host,
            stopping,
            finished: state,
            listener: None,
        }
    }
    pub fn is_running(&self) -> bool {
        !self.stopping.is_cancelled() && !*self.finished.borrow()
    }
    pub fn endpoints(&self) -> Vec<(u64, RpcCallerEndpoint)> {
        self.host.endpoints()
    }
    pub async fn stop(&self, drain_timeout: Option<Duration>) {
        self.stopping.cancel("WebSocket server stopped");
        let _ = self.finished.clone().wait_for(|done| *done).await;
        if let Some(listener) = &self.listener {
            listener.stop_accepting();
        }
        self.host.stop(drain_timeout).await;
        if let Some(listener) = &self.listener {
            listener.close();
        }
    }
}
impl Drop for RpcWebSocketServer {
    fn drop(&mut self) {
        self.stopping.cancel("WebSocket server dropped");
    }
}
