// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use rpc_rust::{
    Endpoint, Metadata, Role, Status,
    cbor::{self, Document, Value},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex, split};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn cbor_matches_the_literal_in_darts_wire_format_test() {
    let doc = Document::from([
        ("b".into(), Value::Int(1)),
        ("a".into(), Value::Text("x".into())),
        (
            "list".into(),
            Value::Array(vec![Value::Bool(true), Value::Null, Value::Float(1.5)]),
        ),
        ("neg".into(), Value::Int(-2)),
        ("bytes".into(), Value::Bytes(vec![9])),
    ]);
    let fixture =
        hex("a5616161786162016562797465734109646c69737483f5f6fb3ff8000000000000636e656721");
    assert_eq!(cbor::encode(&doc).unwrap(), fixture);
    assert_eq!(cbor::decode(&fixture).unwrap(), doc);
    assert_eq!(cbor::decode_with_limit(&fixture, 13).unwrap_err().code, 8);
    assert!(cbor::decode_with_limit(&fixture, 14).is_ok());
    for i in 0..fixture.len() {
        assert!(cbor::decode(&fixture[..i]).is_err());
    }
}

#[tokio::test]
async fn deadlines_cancel_a_half_closed_request_without_ending_its_connection() {
    let (a, b) = duplex(8192);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let (client, server) = tokio::join!(
        Endpoint::connect(ar, aw, Role::Client),
        Endpoint::connect(br, bw, Role::Server)
    );
    let client = client.unwrap();
    let mut server = server.unwrap();
    let service = async {
        let mut call = server.accept().await.unwrap();
        assert_eq!(&call.receiver.unary().await.unwrap()[..], b"one");
        assert!(matches!(call.closed().await.code, 1 | 4));
        let mut next = server.accept().await.unwrap();
        let bytes = next.receiver.unary().await.unwrap();
        next.sender.send(&bytes).await.unwrap();
        next.sender.finish(Status::ok()).await.unwrap();
    };
    let caller = async {
        let mut ctx = Metadata::default();
        ctx.push("grpc-timeout", "40m");
        assert_eq!(
            client
                .client()
                .unary("/Svc/Hang", b"one", ctx)
                .await
                .unwrap_err()
                .code,
            4
        );
        assert_eq!(
            client
                .client()
                .unary("/Svc/Echo", b"two", Metadata::default())
                .await
                .unwrap()
                .as_ref(),
            b"two"
        );
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(service, caller);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_full_stream_window_preserves_sibling_calls_and_resumes_after_a_read() {
    let policy = rpc_rust::RpcSecurityPolicy {
        flow_control_window_bytes: Some(8),
        flow_control_connection_window_bytes: Some(512),
        initial_send_window_bytes: Some(8),
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (endpoint, mut peer) = Endpoint::pair(policy).await.unwrap();
        let client = endpoint.client();
        let mut slow = client
            .open("/Flow/Slow", Metadata::default())
            .await
            .unwrap();
        let mut remote = peer.accept().await.unwrap();
        let message = b"larger than the stream grant";
        slow.sender.send(message).await.unwrap();
        {
            let blocked = slow.sender.send(message);
            tokio::pin!(blocked);
            let sibling = async {
                let serve = async {
                    let mut echo = peer.accept().await.unwrap();
                    let request = echo.receiver.unary().await.unwrap();
                    echo.sender.send(&request).await.unwrap();
                    echo.sender.finish(Status::ok()).await.unwrap();
                };
                let (response, ()) = tokio::join!(
                    client.unary("/Flow/Echo", b"ok", Metadata::default()),
                    serve
                );
                assert_eq!(response.unwrap().as_ref(), b"ok");
            };
            tokio::select! {
                biased;
                _ = &mut blocked => panic!("sent a second message while the stream had no credit"),
                () = sibling => {}
            }
            assert_eq!(
                remote.receiver.recv().await.unwrap().unwrap().as_ref(),
                message
            );
            blocked.await.unwrap();
        }
        let waiting = slow.sender.send(message);
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert_eq!(
            endpoint.caller().cancel_method("Flow", "Slow", "finished"),
            1
        );
        assert_eq!(waiting.await.unwrap_err().code, 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn wrong_preface_version_is_failed_precondition() {
    let (io, mut peer) = duplex(128);
    let (r, w) = split(io);
    let mismatch = async {
        let mut p = [0; 8];
        peer.read_exact(&mut p).await.unwrap();
        assert_eq!(&p, b"rpcdart\x01");
        p[7] = 19;
        peer.write_all(&p).await.unwrap();
    };
    let (endpoint, ()) = tokio::join!(Endpoint::connect(r, w, Role::Client), mismatch);
    assert_eq!(endpoint.err().unwrap().code, 9);
}
