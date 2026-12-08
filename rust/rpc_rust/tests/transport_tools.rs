// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use futures_util::{StreamExt, stream};
use rpc_rust::*;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

fn frame_endpoint(
    rx: tokio::sync::mpsc::Receiver<RpcWireFrame>,
    tx: tokio::sync::mpsc::Sender<RpcWireFrame>,
    role: Role,
) -> Endpoint {
    let input = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|frame| (Ok(RpcTransportFrameEvent::Frame(frame)), rx))
    });
    let output = futures_util::sink::unfold(tx, |tx, frame| async move {
        tx.send(frame)
            .await
            .map_err(|_| Status::new(14, "Peer disconnected"))?;
        Ok(tx)
    });
    Endpoint::from_frames(input, output, role, Default::default()).unwrap()
}

#[tokio::test]
async fn dropping_a_completed_call_does_not_cancel_the_next_owner_of_its_id() {
    let (incoming, rx) = tokio::sync::mpsc::channel(16);
    let (out, _frames) = tokio::sync::mpsc::channel(16);
    let mut peer = frame_endpoint(rx, out, Role::Server);
    let headers = Metadata::for_client_request("reuse", "Echo").unwrap();
    let open = || RpcWireFrame::meta(1, &headers, true).unwrap();
    incoming.send(open()).await.unwrap();
    let mut first = peer.accept().await.unwrap();
    first.sender.finish(Status::ok()).await.unwrap();
    incoming.send(open()).await.unwrap();
    let mut second = peer.accept().await.unwrap();
    drop(first);
    second.sender.finish(Status::ok()).await.unwrap();
}

#[tokio::test]
async fn frame_transport_uses_live_registry_and_preserves_inflight_calls() {
    let (a, ar) = tokio::sync::mpsc::channel(16);
    let (b, br) = tokio::sync::mpsc::channel(16);
    let client = frame_endpoint(ar, b, Role::Client);
    let mut peer = frame_endpoint(br, a, Role::Server);
    let service = RpcResponderEndpoint::new();
    let registry = service.registry();
    let serving = tokio::spawn(async move { service.serve(&mut peer).await });
    const METHOD: RpcMethod<RpcInt, RpcInt, Unary> = RpcMethod::new("/live/Value");
    let mut first = RpcResponderContract::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let signals = (started.clone(), resume.clone());
    first
        .add_unary_method(METHOD, move |v, _| {
            let (entered, finish) = signals.clone();
            async move {
                entered.notify_one();
                finish.notified().await;
                Ok(v)
            }
        })
        .unwrap();
    registry.register(first).unwrap();
    let original = client.caller();
    let inflight = tokio::spawn(async move {
        original
            .call_unary(METHOD, &1.into(), Default::default())
            .await
    });
    started.notified().await;
    registry.unregister("live");
    assert_eq!(
        client
            .caller()
            .call_unary(METHOD, &2.into(), Default::default())
            .await
            .unwrap_err()
            .code,
        12
    );
    let mut replacement = RpcResponderContract::new();
    replacement
        .add_unary_method(METHOD, |v, _| async move { Ok((v.value + 10).into()) })
        .unwrap();
    registry.register(replacement).unwrap();
    assert_eq!(
        client
            .caller()
            .call_unary(METHOD, &2.into(), Default::default())
            .await
            .unwrap()
            .value,
        12
    );
    resume.notify_one();
    assert_eq!(inflight.await.unwrap().unwrap().value, 1);
    client.close();
    assert!(serving.await.unwrap().is_err());
}

#[tokio::test]
async fn span_events_follow_parent_filter_redaction_and_error_completion() {
    let controller = LogController::default();
    let ring = Arc::new(RingBufferOutput::new(16));
    controller.add_output(ring.clone());
    controller.set_ambient_parent(Some(Arc::new(|| {
        Some("00-11111111111111111111111111111111-2222222222222222-01".into())
    })));
    controller.set_redactor(Some(Arc::new(
        LogRedactor::new(["token".to_owned()], "***").unwrap(),
    )));
    let scope = controller.scope("peer");
    let result: Result<(), &str> = scope
        .with_span("rpc", async |span| {
            span.event(
                RpcLogLevel::Trace,
                || panic!("filtered event was evaluated"),
                Default::default(),
            );
            span.event(RpcLogLevel::Info, || "token=abc".into(), Default::default());
            Err("token=secret")
        })
        .await;
    assert!(result.is_err());
    let records = ring.entries();
    assert_eq!(records.len(), 3);
    assert_eq!(
        records[0].parent_span_id.as_deref(),
        Some("2222222222222222")
    );
    let end = &records[2];
    assert_eq!(end.events[0].span_id, end.span_id);
    assert_eq!(end.events[0].message, "token=***");
    assert_eq!(end.error.as_deref(), Some("token=***"));
    assert!(matches!(
        end.kind,
        LogRecordKind::Span {
            status: LogSpanStatus::Error,
            ..
        }
    ));
    controller.set_spans_enabled(false);
    let mut detached = scope.start_span("hidden");
    detached.event(RpcLogLevel::Info, || "visible".into(), Default::default());
    detached.end(LogSpanStatus::Ok);
    let records = ring.entries();
    assert_eq!(records.len(), 4);
    assert!(records[3].span_id.is_none());
}

#[tokio::test]
async fn subscribers_get_the_retained_prefix_then_data_loss_and_routes_release_on_drop() {
    let c = RpcBufferedBroadcastController::new(2, 4, |b: &Bytes| b.len(), None);
    c.add(Bytes::from_static(b"ab"));
    c.add(Bytes::from_static(b"cd"));
    c.add(Bytes::from_static(b"e"));
    let mut rx = c.subscribe();
    assert_eq!(rx.next().await.unwrap().unwrap(), Bytes::from_static(b"ab"));
    assert_eq!(rx.next().await.unwrap().unwrap(), Bytes::from_static(b"cd"));
    assert_eq!(rx.next().await.unwrap().unwrap_err().code, 15);
    assert!(rx.next().await.is_none());
    c.done().await;
    let router = RpcStreamRouter::default();
    let mut first = router.subscribe(1).unwrap();
    let second = router.subscribe(3).unwrap();
    router.add_error(1, Status::new(3, "bad call"));
    assert_eq!(first.next().await.unwrap().err().unwrap().code, 3);
    router.add(RpcTransportMessage {
        stream_id: 1,
        method_path: None,
        metadata: None,
        payload: None,
        is_end_of_stream: true,
    });
    assert!(first.next().await.unwrap().unwrap().is_end_of_stream);
    assert!(first.next().await.is_none());
    let replacement = router.subscribe(1).unwrap();
    drop(first);
    assert!(router.contains(1));
    drop(replacement);
    drop(second);
    assert!(router.is_empty());
}

#[tokio::test]
async fn paused_push_source_fails_at_its_bound_and_pull_source_drains() {
    let mut push = BoundedStreamBridge::new(
        || stream::iter([Ok(1), Ok(2)]),
        |_| 3,
        StreamBufferLimits {
            bytes: Some(4),
            ..Default::default()
        },
        false,
    );
    let handle = push.handle();
    handle.pause();
    push.start();
    assert_eq!(push.next().await.unwrap().unwrap_err().code, 8);
    assert_eq!(handle.stats().peak_bytes, 3);
    assert_eq!(handle.stats().pending_items, 0);
    let mut pull = stream_bridge(stream::iter([Ok(10), Ok(11)]));
    let state = pull.handle();
    assert_eq!(pull.next().await.unwrap().unwrap(), 10);
    assert_eq!(pull.next().await.unwrap().unwrap(), 11);
    assert!(pull.next().await.is_none());
    assert_eq!(state.stats().delivered, 2);
    assert!(state.stats().source_done);
}

#[tokio::test]
async fn coalescer_preserves_order_and_backlog_forwards_all_bytes() {
    use tokio::io::AsyncReadExt;
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = output.clone();
    let writer = RpcWriteCoalescer::new(8, 5, move |b| sink.lock().unwrap().push(b));
    writer.add(Bytes::from_static(b"a"));
    writer.add(Bytes::from_static(b"bc"));
    writer.add(Bytes::from_static(b"large"));
    writer.add(Bytes::from_static(b"d"));
    writer.flush();
    assert_eq!(
        *output.lock().unwrap(),
        [
            Bytes::from_static(b"abc"),
            Bytes::from_static(b"large"),
            Bytes::from_static(b"d")
        ]
    );
    let backlog = RpcWriteBacklog::new(Some(2));
    let (r, w) = tokio::io::duplex(1);
    let mut r = r;
    let writing = backlog.pipe(stream::iter([Ok(Bytes::from_static(b"hello"))]), w);
    let reading = async move {
        let mut b = Vec::new();
        r.read_to_end(&mut b).await.unwrap();
        b
    };
    let (result, b) = tokio::join!(writing, reading);
    result.unwrap();
    assert_eq!(b, b"hello");
    assert_eq!(backlog.unsent_bytes(), 0);
}

#[tokio::test]
async fn registration_reserves_the_service_name_and_rolls_back_the_whole_contract() {
    let (endpoint, _peer) = Endpoint::pair(Default::default()).await.unwrap();
    let responder = RpcResponderEndpoint::new();
    let registry = responder.registry();
    registry
        .register(RpcResponderContract::named("Existing").unwrap())
        .unwrap();
    let mut group = RpcResponderContract::new();
    for path in ["/New/Echo", "/Existing/Other"] {
        group
            .add_unary_method(
                RpcMethod::<RpcInt, RpcInt, Unary>::new(path),
                |v, _| async move { Ok(v) },
            )
            .unwrap();
    }
    assert_eq!(registry.register(group.clone()).unwrap_err().code, 13);
    let metrics = responder.responder_metrics(&endpoint.caller());
    assert_eq!(metrics.contract_keys, ["Existing"]);
    assert_eq!(metrics.registered_methods, 0);
    registry.unregister("Existing");
    registry.register(group).unwrap();
    assert_eq!(registry.method_paths(), ["/Existing/Other", "/New/Echo"]);
    let mut named = RpcResponderContract::named("Only").unwrap();
    assert!(
        named
            .add_unary_method(
                RpcMethod::<RpcInt, RpcInt, Unary>::new("/Other/Echo"),
                |v, _| async move { Ok(v) }
            )
            .is_err()
    );
}

#[tokio::test]
async fn dynamic_service_names_reach_registered_contract_and_metrics() {
    let name = "app.v1.Notes".to_owned();
    let (client, mut peer) = Endpoint::pair(Default::default()).await.unwrap();
    let descriptor = RpcService::new(name.clone()).unwrap();
    let echo = descriptor
        .method::<RpcString, RpcString, Unary>("Echo")
        .unwrap();
    let mut contract = RpcResponderContract::new();
    contract
        .add_unary_method(echo, |v, _| async move { Ok(v) })
        .unwrap();
    let mut service = RpcResponderEndpoint::new();
    service.register_service_contract(contract).unwrap();
    let server = Arc::new(service);
    let running = server.clone();
    let metrics = peer.caller();
    let task = tokio::spawn(async move { running.serve(&mut peer).await });
    let api = RpcCallerContract::new(name, client.caller()).unwrap();
    let text: RpcString = api
        .call_unary("Echo", &RpcString::new("abc".into()), Default::default())
        .await
        .unwrap();
    assert_eq!(text.value, "abc");
    let m = server.metrics(&metrics);
    assert!(m.is_listening);
    assert_eq!(m.contract_keys, ["app.v1.Notes"]);
    assert_eq!(m.registered_methods, 1);
    client.close();
    let _ = task.await;
}

#[tokio::test]
async fn client_frame_reader_skips_oversize_data_and_reads_the_next_boundary() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut foreign, local) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(local);
    let peer = tokio::spawn(async move {
        let mut preface = [0; 8];
        foreign.read_exact(&mut preface).await.unwrap();
        foreign.write_all(&preface).await.unwrap();
        let large =
            RpcChannelFrame::encode_data(3, Bytes::from_static(b"0123456789"), false).unwrap();
        foreign.write_all(&large).await.unwrap();
        foreign
            .write_all(&RpcChannelFrame::encode_end_of_stream(5))
            .await
            .unwrap();
    });
    let p = RpcSecurityPolicy {
        max_buffered_bytes: Some(6),
        ..Default::default()
    };
    let mut channel = RpcFrameMultiplexedChannel::connect(
        read,
        write,
        Role::Client,
        p,
        None,
        Some(Duration::from_secs(2)),
    )
    .await
    .unwrap();
    assert!(matches!(
        channel.recv().await.unwrap(),
        RpcChannelEvent::StreamError { stream_id: 3, .. }
    ));
    assert!(matches!(
        channel.recv().await.unwrap(),
        RpcChannelEvent::Discarded {
            stream_id: 3,
            bytes: 10
        }
    ));
    assert!(matches!(
        channel.recv().await.unwrap(),
        RpcChannelEvent::Message(RpcDecodedFrame {
            stream_id: 5,
            end_of_stream: true,
            ..
        })
    ));
    peer.await.unwrap();
}

#[cfg(all(feature = "native-io", not(target_arch = "wasm32")))]
#[tokio::test]
async fn cancelling_a_pending_tls_handshake_releases_the_connection() {
    use tokio::{io::AsyncReadExt, net::TcpListener};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let token = RpcCancellationToken::new();
    let task = tokio::spawn(io::RpcSecureSocket::start_connect(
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

#[cfg(all(feature = "native-io", not(target_arch = "wasm32")))]
#[tokio::test]
async fn bounded_native_listener_counts_headers_separately_from_body_and_closes() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = io::RpcHeaderBoundedServerSocket::new(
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
