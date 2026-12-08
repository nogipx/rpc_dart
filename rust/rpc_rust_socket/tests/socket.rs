// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
#![cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "tls")]
use rpc_rust::RpcCancellationToken;
use std::time::Duration;

#[cfg(feature = "tls")]
#[tokio::test]
async fn cancelling_a_pending_tls_handshake_releases_the_connection() {
    use tokio::{io::AsyncReadExt, net::TcpListener};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let token = RpcCancellationToken::new();
    let task = tokio::spawn(rpc_rust_socket::RpcSecureSocket::start_connect(
        address,
        "localhost",
        None,
        token.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut first = [0; 1];
        socket.read_exact(&mut first).await.unwrap();
        token.cancel("Cancelled during handshake");
        assert_eq!(task.await.unwrap().unwrap_err().code, 1);
        tokio::io::copy(&mut socket, &mut tokio::io::sink())
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn bounded_native_listener_counts_headers_separately_from_body_and_closes() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = rpc_rust_socket::RpcHeaderBoundedServerSocket::new(
        listener,
        Some(12),
        Some(Duration::from_secs(1)),
        Some(1),
    );
    let address = server.local_addr().unwrap();
    let mut remote = TcpStream::connect(address).await.unwrap();
    let (mut app, addr) = server.accept().await.unwrap();
    let mut gone = server.peer_gone(addr).unwrap();
    let body = b"X: y\r\n\r\nmore body than header bytes";
    remote.write_all(body).await.unwrap();
    let mut data = vec![0; body.len()];
    app.read_exact(&mut data).await.unwrap();
    assert_eq!(data, body);
    server.response_written(addr);
    remote.write_all(b"1234567890123").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), gone.wait_for(|b| *b))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(app.read(&mut data).await.unwrap(), 0);
    server.close();
}
