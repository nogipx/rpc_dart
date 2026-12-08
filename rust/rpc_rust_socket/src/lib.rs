// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Native socket adapters for applications that implement a transport.
#![cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "tls")]
pub use native_tls;
use rpc_rust::{RpcCancellationToken, RpcSecurityPolicy, Status};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    sync::watch,
    time::Instant,
};
#[cfg(feature = "tls")]
use tokio_native_tls::{TlsConnector, TlsStream};

pub struct RpcSecureSocket;
impl RpcSecureSocket {
    /// Dropping the future or cancelling the token also drops the connecting socket.
    #[cfg(feature = "tls")]
    pub async fn start_connect(
        address: impl ToSocketAddrs,
        host: &str,
        connector: Option<native_tls::TlsConnector>,
        cancellation: RpcCancellationToken,
    ) -> Result<TlsStream<TcpStream>, Status> {
        Self::start_connect_with(address, cancellation, |socket| async move {
            let tls = match connector {
                Some(c) => c,
                None => {
                    native_tls::TlsConnector::new().map_err(|e| Status::new(14, e.to_string()))?
                }
            };
            TlsConnector::from(tls)
                .connect(host, socket)
                .await
                .map_err(|e| Status::new(14, e.to_string()))
        })
        .await
    }

    /// Apply a caller-supplied TLS handshake, including its certificate and key-log
    /// configuration, with cancellation covering both TCP connect and negotiation.
    pub async fn start_connect_with<T, F: std::future::Future<Output = Result<T, Status>>>(
        address: impl ToSocketAddrs,
        cancellation: RpcCancellationToken,
        handshake: impl FnOnce(TcpStream) -> F,
    ) -> Result<T, Status> {
        let open = async { handshake(TcpStream::connect(address).await?).await };
        tokio::select! {
            biased;
            error = cancellation.cancelled() => Err(error),
            result = open => result,
        }
    }
}
#[derive(Clone)]
struct Peer {
    reset: watch::Sender<u64>,
    gone: watch::Sender<bool>,
}
struct Peers {
    open: Mutex<HashMap<SocketAddr, Peer>>,
    stop: RpcCancellationToken,
}
impl Drop for Peers {
    fn drop(&mut self) {
        self.stop.cancel("Listener closed");
    }
}
pub struct RpcHeaderBoundedServerSocket {
    listener: Mutex<Option<Arc<TcpListener>>>,
    accept_stop: RpcCancellationToken,
    peers: Arc<Peers>,
    pub max_header_bytes: Option<usize>,
    pub header_timeout: Option<Duration>,
    pub max_connections: Option<usize>,
}
impl RpcHeaderBoundedServerSocket {
    pub fn default_max_header_bytes(policy: &RpcSecurityPolicy) -> usize {
        policy
            .max_method_path_length
            .saturating_add(policy.max_metadata_bytes)
            .saturating_add(policy.max_headers.saturating_mul(4))
            .saturating_add(1024)
            .saturating_mul(4)
    }
    pub fn new(
        listener: TcpListener,
        max_header_bytes: Option<usize>,
        header_timeout: Option<Duration>,
        max_connections: Option<usize>,
    ) -> Self {
        Self {
            listener: Mutex::new(Some(Arc::new(listener))),
            accept_stop: Default::default(),
            peers: Arc::new(Peers {
                open: Default::default(),
                stop: Default::default(),
            }),
            max_header_bytes,
            header_timeout,
            max_connections,
        }
    }
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener
            .lock()
            .unwrap()
            .as_ref()
            .ok_or(std::io::ErrorKind::NotConnected)?
            .local_addr()
    }
    pub fn close(&self) {
        self.stop_accepting();
        self.peers.stop.cancel("Listener closed");
    }
    pub fn stop_accepting(&self) {
        self.accept_stop.cancel("Listener stopped accepting");
        self.listener.lock().unwrap().take();
    }
    pub fn peer_gone(&self, remote: SocketAddr) -> Option<watch::Receiver<bool>> {
        self.peers
            .open
            .lock()
            .unwrap()
            .get(&remote)
            .map(|p| p.gone.subscribe())
    }
    pub fn response_written(&self, remote: SocketAddr) {
        if let Some(peer) = self.peers.open.lock().unwrap().get(&remote) {
            peer.reset.send_modify(|g| *g = g.wrapping_add(1));
        }
    }
    pub async fn accept(&self) -> Result<(DuplexStream, SocketAddr), Status> {
        let listener = self
            .listener
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Status::new(14, "RPC connection closed"))?;
        loop {
            let (socket, address) = tokio::select! {
                biased;
                error = self.accept_stop.cancelled() => return Err(error),
                result = listener.accept() => result?,
            };
            let (reset, changes) = watch::channel(0);
            let gone = watch::channel(false).0;
            {
                let mut open = self.peers.open.lock().unwrap();
                if self.max_connections.is_some_and(|max| open.len() >= max) {
                    continue;
                }
                open.insert(
                    address,
                    Peer {
                        reset,
                        gone: gone.clone(),
                    },
                );
            }
            let (channel, bridge) = tokio::io::duplex(64 * 1024);
            let peers = Arc::downgrade(&self.peers);
            let stop = self.peers.stop.clone();
            let cap = self.max_header_bytes;
            let timeout = self.header_timeout;
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let (mut output, input) = tokio::io::split(bridge);
                let forwarding = forward_headers(read, input, changes, cap, timeout);
                tokio::select! {
                    _ = forwarding => {}
                    _ = tokio::io::copy(&mut output, &mut write) => {}
                    _ = stop.cancelled() => {}
                }
                if let Some(peers) = peers.upgrade() {
                    peers.open.lock().unwrap().remove(&address);
                }
                gone.send_replace(true);
            });
            return Ok((channel, address));
        }
    }
}
async fn forward_headers(
    mut read: tokio::net::tcp::OwnedReadHalf,
    mut input: tokio::io::WriteHalf<DuplexStream>,
    mut reset: watch::Receiver<u64>,
    cap: Option<usize>,
    timeout: Option<Duration>,
) -> std::io::Result<()> {
    let deadline = || timeout.and_then(|t| Instant::now().checked_add(t));
    let mut due = deadline();
    let mut in_headers = true;
    let mut count = 0usize;
    let mut matched = 0;
    let mut buf = vec![0; 16384];
    loop {
        let timer = async {
            if let Some(at) = due {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let n = tokio::select! {
            biased;
            result = reset.changed() => {
                if result.is_err() { break; }
                in_headers = true;
                count = 0;
                matched = 0;
                due = None;
                continue;
            }
            _ = timer => break,
            result = read.read(&mut buf) => result?,
        };
        if n == 0 {
            break;
        }
        if in_headers {
            if count == 0 && due.is_none() {
                due = deadline();
            }
            for &byte in &buf[..n] {
                count = count.saturating_add(1);
                if cap.is_some_and(|max| count > max) {
                    return Ok(());
                }
                matched = if byte == b"\r\n\r\n"[matched] {
                    matched + 1
                } else {
                    usize::from(byte == b'\r')
                };
                if matched == 4 {
                    in_headers = false;
                    due = None;
                    break;
                }
            }
        }
        let write = input.write_all(&buf[..n]);
        if let Some(at) = due {
            match tokio::time::timeout_at(at, write).await {
                Ok(result) => result?,
                Err(_) => break,
            }
        } else {
            write.await?;
        }
    }
    Ok(())
}
