// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use futures_util::{StreamExt, stream};
use rpc_rust::*;
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[cfg(feature = "log-redaction")]
#[test]
fn log_scopes_filter_enrich_and_redact_before_delivery() {
    let c = LogController::default();
    let scope = c.scope("rpc").child("caller");
    scope.log(RpcLogLevel::Error, || panic!("no output must be lazy"));
    let ring = Arc::new(RingBufferOutput::new(4));
    c.add_output(ring.clone());
    c.set_config(LogConfig {
        min_level: RpcLogLevel::Warning,
        scope_levels: [("rpc".into(), RpcLogLevel::Error)].into(),
        ..Default::default()
    });
    c.set_redactor(Some(Arc::new(
        LogRedactor::new(["token".into()], "[secret]").unwrap(),
    )));
    let data = serde_json::json!({"nested":{"token":"one"}});
    let contextual = scope
        .with_data(data.as_object().unwrap().clone())
        .with_context(Some("trace".into()), None);
    contextual.log(RpcLogLevel::Warning, || panic!("scope threshold applies"));
    contextual.log(RpcLogLevel::Error, || "token=two".into());
    let records = ring.entries();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].data["nested"]["token"], "[secret]");
    assert_eq!(records[0].message, "token=[secret]");
    assert_eq!(records[0].trace_id.as_deref(), Some("trace"));
    let redactor = LogRedactor::new(["clé".into()], "[secret]").unwrap();
    assert_eq!(
        redactor.redact_string("CLÉ\u{2003}=value"),
        "CLÉ\u{2003}=[secret]"
    );
}
#[tokio::test]
async fn log_outputs_observe_clock_enrichment_history_and_disposal() {
    struct Enricher;
    impl LogEnricher for Enricher {
        fn enrich(&self, _: &LogRecord) -> LogData {
            [("source".into(), "controller".into())]
                .into_iter()
                .collect()
        }
    }
    struct AsyncOutput {
        tx: tokio::sync::mpsc::UnboundedSender<String>,
        disposals: AtomicUsize,
    }
    impl LogOutput for AsyncOutput {
        fn write(&self, _: &LogRecord) {
            unreachable!()
        }
        fn write_async(
            &self,
            record: &LogRecord,
        ) -> Option<futures_util::future::BoxFuture<'static, ()>> {
            let tx = self.tx.clone();
            let message = record.message.clone();
            Some(Box::pin(async move {
                tx.send(message).unwrap();
            }))
        }
        fn dispose(&self) {
            self.disposals.fetch_add(1, Ordering::SeqCst);
        }
    }
    let tick = AtomicUsize::new(0);
    let controller = LogController::with_clock(Default::default(), move || {
        #[cfg(not(target_arch = "wasm32"))]
        use std::time::SystemTime;
        #[cfg(target_arch = "wasm32")]
        use web_time::SystemTime;
        SystemTime::UNIX_EPOCH + Duration::from_millis(tick.fetch_add(1, Ordering::SeqCst) as u64)
    });
    assert!(!controller.has_sinks());
    let mut buffer = RingBufferOutput::new(4);
    buffer.scope_filter = Some("peer".into());
    let buffer = Arc::new(buffer);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let output = Arc::new(AsyncOutput {
        tx,
        disposals: AtomicUsize::new(0),
    });
    controller.add_output(buffer.clone());
    controller.add_output(output.clone());
    controller.add_enricher(Arc::new(Enricher));
    let scope = controller
        .scope("peer")
        .with_tag("rpc")
        .with_data([("source".into(), "scope".into())].into_iter().collect());
    scope.info("first");
    let span = scope.start_span("call");
    scope.info("second");
    drop(span);
    controller.scope("other").info("elsewhere");
    let records = buffer.entries();
    assert_eq!(records.len(), 4);
    assert_eq!(records[0].data["source"], "controller");
    assert!(records[1].data.is_empty());
    assert_eq!(records[3].to_json()["durationMs"], 2);
    let messages = |filter| {
        buffer
            .query(&filter, 5)
            .into_iter()
            .map(|r| r.message)
            .collect::<Vec<_>>()
    };
    assert_eq!(messages(LogFilter::default()), ["first", "second", "call"]);
    assert_eq!(
        messages(LogFilter {
            tags: ["rpc".into()].into(),
            ..Default::default()
        }),
        ["first", "second"]
    );
    let mut seen = Vec::new();
    for _ in 0..5 {
        seen.push(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    seen.sort();
    assert_eq!(seen, ["call", "call", "elsewhere", "first", "second"]);
    controller.dispose();
    controller.dispose();
    assert!(!controller.has_sinks());
    assert_eq!(output.disposals.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn call_scope_disposes_once_in_reverse_registration_order() {
    let scope = RpcCallScope::new(Duration::from_secs(1), LogScope::noop());
    let finished = Arc::new(std::sync::Mutex::new(vec![]));
    for i in 1..=4 {
        let finished = finished.clone();
        scope.on_dispose(move || async move {
            finished.lock().unwrap().push(i);
        });
    }
    tokio::join!(scope.close(), scope.close());
    assert_eq!(&*finished.lock().unwrap(), &[4, 3, 2, 1]);
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Note {
    text: String,
}
#[tokio::test]
async fn context_cancellation_releases_tracked_resources_and_streams() {
    let token = RpcCancellationToken::new();
    let context = RpcContext::default()
        .with_cancellation(token.clone())
        .with_timeout(Duration::from_secs(2));
    let scope = RpcCallScope::from_context(&context, RpcCallScope::DEFAULT_DISPOSER_TIMEOUT);
    let resource = scope.use_resource(Arc::new(AtomicUsize::new(0)), |v| async move {
        v.fetch_add(1, Ordering::SeqCst);
    });
    let mut tracked = scope.track(stream::iter([Ok(7)]).chain(stream::pending()));
    assert_eq!(tracked.next().await.unwrap().unwrap(), 7);
    let (observed, first) = tokio::sync::oneshot::channel();
    let mut observed = Some(observed);
    let listener = scope.listen(stream::iter([8]).chain(stream::pending()), move |v| {
        observed.take().unwrap().send(v).unwrap();
    });
    assert_eq!(first.await.unwrap(), 8);
    token.cancel("handler stopped");
    tokio::time::timeout(Duration::from_secs(1), scope.done())
        .await
        .unwrap();
    assert!(listener.is_aborted());
    assert!(tracked.next().await.is_none());
    assert_eq!(resource.load(Ordering::SeqCst), 1);
    assert!(scope.cancellation_token().unwrap().is_cancelled());
}
rpc_contract! { Service("test.v1.Service"){ECHO:Unary("Echo",Note)->Note} }

#[tokio::test]
async fn in_memory_call_shapes_move_the_original_object_through_the_contract() {
    type Object = Arc<Vec<u8>>;
    const CODEC: RpcCodec<Object> = RpcCodec::new(
        |_| panic!("unexpected encode"),
        |_| panic!("unexpected decode"),
    );
    const ECHO: RpcMethod<Object, Object, Unary> =
        RpcMethod::with_codecs("/Local/Echo", CODEC, CODEC);
    const PUT: RpcMethod<Object, Object, ClientStreaming> =
        RpcMethod::with_codecs("/Local/Put", CODEC, CODEC);
    const WATCH: RpcMethod<Object, Object, ServerStreaming> =
        RpcMethod::with_codecs("/Local/Watch", CODEC, CODEC);
    const CHAT: RpcMethod<Object, Object, Bidirectional> =
        RpcMethod::with_codecs("/Local/Chat", CODEC, CODEC);
    let mut contract = RpcResponderContract::new();
    contract
        .add_unary_method(ECHO, |q, ctx| async move {
            ctx.require_call_scope()?;
            Ok(q)
        })
        .unwrap();
    contract
        .add_client_stream_method(
            PUT,
            |mut input, _| async move { input.next().await.unwrap() },
        )
        .unwrap();
    contract
        .add_server_stream_method(WATCH, |q, _| futures_util::stream::iter([Ok(q)]))
        .unwrap();
    contract
        .add_bidirectional_method(CHAT, |input, _| input)
        .unwrap();
    let mut responder = RpcResponderEndpoint::new();
    responder.register_service_contract(contract).unwrap();
    let (a, b) =
        RpcInMemoryPeer::pair(RpcResponderEndpoint::new(), responder, Default::default()).unwrap();
    let obj = Arc::new(vec![42; 4096]);
    let requests = || futures_util::stream::iter([obj.clone()]);
    assert!(Arc::ptr_eq(
        &obj,
        &a.call_unary(ECHO, obj.clone(), Default::default())
            .await
            .unwrap()
    ));
    assert!(Arc::ptr_eq(
        &obj,
        &a.call_client_stream(PUT, requests(), Default::default())
            .await
            .unwrap()
    ));
    let mut response = a
        .call_server_stream(WATCH, obj.clone(), Default::default())
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&obj, &response.next().await.unwrap().unwrap()));
    drop(response);
    let mut chat = a
        .call_bidirectional_stream(CHAT, requests(), Default::default())
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&obj, &chat.next().await.unwrap().unwrap()));
    b.close();
    assert_eq!(chat.next().await.unwrap().unwrap_err().code, 14);
    assert_eq!(
        a.call_unary(ECHO, obj, Default::default())
            .await
            .unwrap_err()
            .code,
        14
    );
}

#[tokio::test]
async fn existing_caller_survives_transport_replacement_and_host_releases_once() {
    let released = Arc::new(AtomicUsize::new(0));
    let host = RpcConnectionHost::new(
        RpcServerMode::Responder(Arc::new(|r| {
            let mut s = RpcResponderContract::new();
            s.add_unary_method(Service::ECHO, |q, _| async move { Ok(q) })?;
            r.register_service_contract(s)
        })),
        Some(1),
        true,
        LogScope::noop(),
    );
    let connection = RpcClientConnection::new(
        RpcClientConnectionOptions {
            backoff: Arc::new(RpcFixedBackoff(Duration::from_millis(1))),
            ..Default::default()
        },
        {
            let host = host.clone();
            let released = released.clone();
            move |_| {
                let host = host.clone();
                let released = released.clone();
                async move {
                    let (client, server) = Endpoint::pair(Default::default()).await?;
                    host.serve(
                        server,
                        Some("server".into()),
                        Some(Box::new(move || {
                            released.fetch_add(1, Ordering::SeqCst);
                        })),
                    )?;
                    Ok(client)
                }
            }
        },
    );
    let caller = connection.caller();
    connection.connect().await;
    connection.await_online().await.unwrap();
    assert_eq!(
        connection
            .ping()
            .await
            .unwrap()
            .responder_debug_label
            .as_deref(),
        Some("server")
    );
    assert!(!host.admit(0));
    let mut changes = connection.subscribe();
    let (id, _) = host.endpoints().pop().unwrap();
    assert!(host.release(id));
    assert!(!host.release(id));
    tokio::time::timeout(
        Duration::from_secs(2),
        changes.wait_for(|s| s.successful_connections == 2),
    )
    .await
    .unwrap()
    .unwrap();
    let request = Note {
        text: "same handle".into(),
    };
    assert_eq!(
        caller
            .call_unary(Service::ECHO, &request, RpcContext::default())
            .await
            .unwrap(),
        request
    );
    connection.suspend(false).await;
    assert!(connection.metrics().is_connected && connection.metrics().is_suspended);
    connection.resume().await.unwrap();
    host.stop(Some(Duration::from_secs(1))).await;
    connection.dispose().await;
    assert_eq!(released.load(Ordering::SeqCst), 2);
    assert!(host.is_empty());
    assert!(connection.metrics().is_disposed);
}

#[tokio::test]
async fn disconnect_cancels_pending_factory_and_dispose_is_permanent() {
    let (started, mut attempts) = tokio::sync::mpsc::unbounded_channel();
    let connection = RpcClientConnection::new(Default::default(), move |token| {
        started.send(token).unwrap();
        std::future::pending()
    });
    connection.connect().await;
    let token = attempts.recv().await.unwrap();
    connection.disconnect().await;
    assert!(token.is_cancelled());
    connection.resume().await.unwrap();
    connection.dispose().await;
    connection.resume().await.unwrap();
    connection.connect().await;
    assert_eq!(connection.metrics().connect_attempts, 1);
}

#[tokio::test]
async fn connect_while_online_keeps_old_peer_until_new_handshake_finishes() {
    let (tx, mut attempts) = tokio::sync::mpsc::unbounded_channel();
    let connection = RpcClientConnection::new(Default::default(), move |_| {
        let (release, ready) = tokio::sync::oneshot::channel();
        tx.send(release).unwrap();
        async move {
            ready.await.unwrap();
            let (client, mut other) = Endpoint::pair(Default::default()).await?;
            tokio::spawn(async move {
                let _ = RpcResponderEndpoint::new().serve(&mut other).await;
            });
            Ok(client)
        }
    });
    connection.connect().await;
    attempts.recv().await.unwrap().send(()).unwrap();
    connection.await_online().await.unwrap();
    let caller = connection.caller();
    connection.connect().await;
    let release = attempts.recv().await.unwrap();
    caller
        .ping(RpcContext::default().with_timeout(Duration::from_secs(1)))
        .await
        .unwrap();
    release.send(()).unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        connection
            .subscribe()
            .wait_for(|m| m.successful_connections == 2),
    )
    .await
    .unwrap()
    .unwrap();
    caller
        .ping(RpcContext::default().with_timeout(Duration::from_secs(1)))
        .await
        .unwrap();
    connection.dispose().await;
}

#[test]
fn rich_status_preserves_raw_any_and_trailer_precedence() {
    let status = Status::at_capacity("busy").with_details(vec![
        RpcErrorDetail::RetryInfo(RpcRetryInfo {
            delay_micros: 241_023,
        }),
        RpcErrorDetail::Raw(RpcRawErrorDetail {
            type_url: "example/v2".into(),
            value: vec![4, 5],
        }),
    ]);
    assert_eq!(
        decode_rpc_status(&encode_rpc_status(&status)).unwrap(),
        status
    );
    let mut m = status.trailers();
    let first = m
        .get("grpc-status-details-bin")
        .unwrap()
        .trim_end_matches('=')
        .to_owned();
    m.set("grpc-status-details-bin", format!(", {first}, ignored"));
    m.set("grpc-status", "14");
    m.set("grpc-message", "");
    let decoded = Status::from_trailers(&m).unwrap();
    assert_eq!(decoded.code, 14);
    assert_eq!(decoded.message, "busy");
    assert_eq!(decoded.details, status.details);
    m.set("grpc-status-details-bin", "!");
    assert_eq!(
        Status::from_trailers(&m).unwrap(),
        Status::new(14, "Unknown error")
    );
}

#[test]
fn framing_and_accounting_obey_fragmentation_limits_and_reuse() {
    let policy = RpcSecurityPolicy::default();
    let frame = RpcMessageFrame::encode(b"abc", false).unwrap();
    let mut parser = RpcMessageParser::new(policy.clone(), None, false);
    assert!(parser.push(&frame[..5]).unwrap().is_empty());
    assert!(parser.holds_partial_frame());
    assert_eq!(
        parser.push(&frame[5..]).unwrap(),
        vec![Bytes::from_static(b"abc")]
    );
    let chunk = RpcChannelFrame::encode_data(3, frame.clone(), true).unwrap();
    let mut data = chunk.to_vec();
    data.extend_from_slice(&chunk[..8]);
    let (frames, consumed) = RpcChannelFrame::decode_all(&data.into(), &policy, None).unwrap();
    assert_eq!(consumed, chunk.len());
    assert_eq!(frames[0].payload.as_ref(), Some(&frame));
    let mut ids = RpcStreamIdManager::with_range(Role::Client, 5, Some(2)).unwrap();
    assert_eq!(ids.generate_id().unwrap(), 5);
    assert_eq!(ids.generate_id().unwrap(), 1);
    assert_eq!(ids.generate_id().unwrap(), 3);
    assert!(ids.generate_id().unwrap_err().is_pushback());
    ids.release_id(1);
    assert_eq!(ids.generate_id().unwrap(), 1);
    let mut ledger = RpcStreamBufferLedger::new(4, 2, Some(6));
    assert_eq!(ledger.admit(1, 4, 0), RpcBufferAdmission::Admitted);
    assert_eq!(
        ledger.admit(3, 3, 1),
        RpcBufferAdmission::OverflowedConnection
    );
    assert_eq!(ledger.admit(3, 0, 1), RpcBufferAdmission::Refused);
    ledger.forget(3);
    assert_eq!(ledger.admit(3, 0, 2), RpcBufferAdmission::Admitted);
    ledger.release(3, 0, 2);
    assert_eq!(ledger.tracked_streams(), 1);
    assert_eq!(ledger.total_bytes(), 4);
    let mut recent = RpcRecentIds::new(2);
    recent.add(1);
    recent.remove(1);
    recent.add(1);
    recent.add(3);
    assert!(recent.contains(1));
    recent.add(5);
    assert!(!recent.contains(1));
}

#[test]
fn policy_map_distinguishes_disabled_windows_from_missing_configuration() {
    let policy = RpcSecurityPolicy {
        flow_control_window_bytes: None,
        initial_send_window_grace: None,
        half_open_stream_timeout: Some(Duration::from_micros(10)),
        max_concurrent_handlers: Some(5),
        ..Default::default()
    };
    let map = policy.to_map();
    assert_eq!(map["initialSendWindowGraceMs"], 0);
    assert_eq!(map["halfOpenStreamTimeoutMs"], 1);
    let decoded = RpcSecurityPolicy::from_map(&map);
    assert_eq!(
        decoded,
        RpcSecurityPolicy {
            half_open_stream_timeout: Some(Duration::from_millis(1)),
            ..policy
        }
    );
    assert_eq!(
        RpcSecurityPolicy::from_map(&Default::default()),
        RpcSecurityPolicy::default()
    );
}
#[test]
fn identity_is_negotiated_without_a_builtin_compressor() {
    assert_eq!(RpcGrpcCompression::accept_encoding_header(), "identity");
    assert_eq!(RpcGrpcCompression::request_encoding(), None);
    assert_eq!(
        RpcGrpcCompression::select_response_encoding(Some("gzip")),
        None
    );
    assert!(matches!(
        RpcGrpcCompression::compress_if_smaller(b"payload", None).unwrap(),
        std::borrow::Cow::Borrowed(_)
    ));
    assert_eq!(
        RpcGrpcCompression::decompress(b"payload", "gzip", 7)
            .unwrap_err()
            .code,
        12
    );
}
#[tokio::test]
async fn context_propagates_deadlines_tokens_and_local_values_without_leaking_credentials() {
    let now = RpcInstant::now();
    let clock = Arc::new(std::sync::Mutex::new(now));
    let read = clock.clone();
    let token = RpcCancellationToken::new();
    let key = RpcContextKey::new("tenant");
    let ctx = RpcContext::default()
        .with_clock(move || *read.lock().unwrap())
        .with_trace_id("trace")
        .with_timeout(Duration::from_secs(8))
        .with_value(&key, 42)
        .with_bearer_auth("secret")
        .with_api_key("another", "Custom-Key")
        .with_header("client", "widlet")
        .with_cancellation(token.clone());
    *clock.lock().unwrap() += Duration::from_secs(2);
    let forwarded = ctx.forward([], Some(Duration::from_secs(30)));
    assert_eq!(forwarded.remaining_time(), Some(Duration::from_secs(6)));
    assert_ne!(ctx.request_id, forwarded.request_id);
    assert_eq!(forwarded.trace_id, ctx.trace_id);
    assert_eq!(forwarded.get_value(&key), Some(&42));
    assert_eq!(forwarded.get_header("CUSTOM-KEY"), None);
    assert_eq!(forwarded.get_header("authorization"), None);
    assert_eq!(forwarded.get_header("Client"), Some("widlet"));
    let clean = ctx.sanitized();
    token.cancel("leave");
    assert_eq!(forwarded.cancelled().await.message, "leave");
    assert!(!clean.is_cancelled());
    assert!(clean.deadline.is_none());
}
#[tokio::test]
async fn health_watch_preserves_transitions_before_poll_and_finishes_on_dispose() {
    let store = GrpcHealthServiceStatus::new();
    let mut watch = store.watch("db".into());
    store.set_status("db", GrpcServingStatus::Serving);
    store.set_status("db", GrpcServingStatus::Serving);
    store.clear_status("db");
    store.dispose();
    let mut observed = vec![];
    while let Some(v) = watch.next().await {
        observed.push(v.unwrap().status);
    }
    assert_eq!(
        observed,
        [
            GrpcServingStatus::ServiceUnknown,
            GrpcServingStatus::Serving,
            GrpcServingStatus::ServiceUnknown
        ]
    );
}
#[tokio::test]
async fn retry_rate_limit_and_circuit_breaker_run_at_the_normal_endpoint() {
    let (client, mut server) = Endpoint::pair(Default::default()).await.unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let mut contract = RpcResponderContract::new();
    contract
        .add_unary_method(Service::ECHO, move |note, _| {
            let attempt = calls.fetch_add(1, Ordering::Relaxed);
            async move {
                if attempt == 0 {
                    Err(Status::new(14, "temporary"))
                } else {
                    Ok(note)
                }
            }
        })
        .unwrap();
    let mut service = RpcResponderEndpoint::new();
    service.register_service_contract(contract).unwrap();
    let task = tokio::spawn(async move { service.serve(&mut server).await });
    let caller = client.caller();
    caller.interceptors().add(Arc::new(RpcRetryInterceptor {
        backoff: Arc::new(RpcFixedBackoff(Duration::ZERO)),
        ..Default::default()
    }));
    let note = Note {
        text: "hello".into(),
    };
    assert_eq!(
        caller
            .call_unary(Service::ECHO, &note, Default::default())
            .await
            .unwrap(),
        note
    );
    assert_eq!(count.load(Ordering::Relaxed), 2);
    caller.interceptors().clear();
    let breaker = Arc::new(RpcCircuitBreakerInterceptor::new(
        1,
        Duration::from_secs(20),
    ));
    caller.interceptors().add(breaker.clone());
    caller.interceptors().add(Arc::new(
        RpcRateLimitInterceptor::new(RpcRateLimitOptions {
            global: Some(RpcRateLimit::TokenBucket {
                burst: 1,
                max: 1,
                window: Duration::from_secs(60),
            }),
            ..Default::default()
        })
        .unwrap(),
    ));
    caller
        .call_unary(Service::ECHO, &note, Default::default())
        .await
        .unwrap();
    assert!(
        caller
            .call_unary(Service::ECHO, &note, Default::default())
            .await
            .unwrap_err()
            .is_pushback()
    );
    assert_eq!(breaker.state(), RpcCircuitBreakerState::Open);
    assert_eq!(
        caller
            .call_unary(Service::ECHO, &note, Default::default())
            .await
            .unwrap_err()
            .code,
        14
    );
    assert_eq!(count.load(Ordering::Relaxed), 3);
    drop(client);
    let _ = task.await;
}
#[tokio::test]
async fn security_policy_reaches_the_typed_decoder_and_endpoint_survives_refusal() {
    let policy = RpcSecurityPolicy {
        max_decoded_items: 2,
        ..Default::default()
    };
    let (client, mut server) = Endpoint::pair(policy).await.unwrap();
    server.set_debug_label(Some("Rust host".into()));
    let mut service = RpcResponderEndpoint::new();
    let mut contract = RpcResponderContract::new();
    contract
        .add_unary_method(Service::ECHO, |n, _| async move { Ok(n) })
        .unwrap();
    service.register_service_contract(contract).unwrap();
    let task = tokio::spawn(async move { service.serve(&mut server).await });
    let caller = client.caller();
    assert_eq!(
        caller
            .call_unary(
                Service::ECHO,
                &Note { text: "x".into() },
                Default::default()
            )
            .await
            .unwrap_err()
            .code,
        8
    );
    let pong = caller.ping(Default::default()).await.unwrap();
    assert_eq!(pong.responder_debug_label.as_deref(), Some("Rust host"));
    assert!(pong.responder_timestamp.is_some());
    drop(client);
    let _ = task.await;
}
