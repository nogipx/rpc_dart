# rpc_dart core compatibility inventory

The reference is the [frozen public surface](../docs/api/rpc_dart.txt) of `packages/core/rpc_dart`. It lists 167 types, 5 callback typedefs and 10 top-level symbols. This index maps those names to the Rust implementation and identifies what the current tests establish. Each Dart type appears once.

The [cross-language suite](interop/interop_test.dart) runs calls in both directions. The [core tests](rpc_rust/tests/core_features.rs), [transport tests](rpc_rust/tests/transport_tools.rs) and [wire tests](rpc_rust/tests/parity.rs) exercise Rust behavior directly. The [WebSocket WASM test](interop/websocket_wasm_test.dart) opens a socket through Node's WebSocket API. The [Widlet test](rpc_rust_wasm/examples/widlet_mobile_test.dart.in) loads the compiled guest into a Flutter host on Android and iOS and checks a guest-initiated call.

## Service definitions

`IRpcContract`, `RpcService`, `RpcServiceKind`, `RpcMethod`, `RpcMethodType`, `RpcCallerContract`, `RpcResponderContract`, `RpcPeerContract`, `RpcRemoved`.

Define static typed methods with `rpc_contract!` or construct them at runtime with `RpcService`. Register and remove services on a running endpoint using `RpcServiceRegistry`. A named contract reserves its service even with zero methods. Duplicate registrations fail atomically, and in-flight calls retain their original handler. A removed Dart method is a generator feature. In Rust, mark the application method `#[deprecated]` and omit its wire registration.

## Caller, responder and peer endpoints

`RpcEndpointBase`, `RpcCallerEndpoint`, `RpcResponderEndpoint`, `RpcPeerEndpoint`, `RpcDataTransferMode`.

`Endpoint` owns the connection, `RpcCallerEndpoint` issues typed calls, and `RpcResponderEndpoint` serves registered handlers. `RpcInMemoryPeer::pair` moves Rust values on all four shapes with `Auto` and `ZeroCopy`. `Codec` serializes them.

## Documents and primitive messages

`IRpcCodec`, `IRpcSerializable`, `RpcBinaryCodec`, `RpcCodec`, `RpcCborCodec`, `RpcPrimitiveMessage`, `RpcBool`, `RpcBoolX`, `RpcDouble`, `RpcDoubleX`, `RpcInt`, `RpcIntX`, `RpcNull`, `RpcNullX`, `RpcNum`, `RpcNumX`, `RpcString`, `RpcStringX`, `RpcList`.

`RpcCodec::new`, `RpcCodec::cbor`, `serde`, `cbor::{encode,decode,encode_value,decode_value}`, the primitive wrappers, `From<T>` and `RpcList<T>`. Cross-language fixtures compare encoded bytes for integer boundaries, floating-point edge cases, UTF-8 map keys, byte strings and nested values. They also compare both codecs' normalization of indefinite arrays, tags and half-precision floats.

## Call context and cleanup

`RpcContext`, `RpcContextKey`, `RpcCancellationToken`, `RpcCallScope`.

`RpcContext` carries metadata, trace, credentials, typed local values, deadline and cancellation. `RpcCallScope` tracks subscriptions and resources, observes the context's cancellation token and deadline, and runs cleanup in reverse order with a per-disposer time budget. Native tests cover forwarding, automatic closure and cleanup order.

## Status, exceptions and rich errors

`RpcStatus`, `RpcException`, `RpcStatusException`, `RpcCancelledException`, `RpcClosedException`, `RpcDeadlineExceededException`, `RpcNoConnectionException`, `RpcMetadataViolationException`, `RpcPeerFaultException`, `RpcFrameException`, `RpcCircuitBreakerOpenException`, `RpcRateLimitException`, `RpcErrorDetail`, `RpcRawErrorDetail`, `RpcDebugInfo`, `RpcBadRequest`, `RpcFieldViolation`, `RpcErrorInfo`, `RpcRetryInfo`.

Rust methods return `Result<T, Status>`. `Status::status_code`, `is_fault`, `details` and `retry_info` expose the wire status and typed details. A Dart exception subtype is represented by status and context. Dart and Rust verify rich trailers in both directions. Local provenance is kept for truncated inbound requests.

## gRPC envelopes and headers

`RpcMessageHeader`, `RpcMessageFrame`, `RpcMessageParser`, `RpcConstants`, `RpcHeader`, `RpcHeaders`, `RpcMetadata`, `RpcTrailers`, `RpcProtoReader`, `RpcProtoWireType`, `RpcProtoWriter`.

`RpcMessageFrame`, `RpcMessageParser`, `Metadata`, `RpcHeaders`, `RpcTrailers`, `protobuf` support the gRPC prefix, ordered duplicate headers, trailers and standard protobuf fields. Fragmentation, header validation and status precedence have native tests.

## Compression and health service

`RpcCompressionCodec`, `RpcGrpcCompression`, `GrpcHealthCheckContract`, `GrpcHealthCheckRequest`, `GrpcHealthCheckResponse`, `GrpcHealthServiceStatus`, `GrpcServingStatus`.

The encoding registry negotiates compression on real calls. `GrpcHealthCheckContract` serves the standard protobuf Check and Watch methods. Interop tests perform Check. Native tests cover Watch transitions, disposal and gzip expansion limits.

## Middleware and call observation

`IRpcInterceptor`, `RpcCallInfo`, `RpcCallDirection`, `RpcCallObserverInterceptor`, `RpcCallOutcome`, `RpcCallCancelled`, `RpcCallFailed`, `RpcCallSucceeded`.

`RpcInterceptor`, `RpcNext`, `RpcCallInfo`, `RpcCallObserver`, and `RpcCallOutcome` cover both directions and the four method shapes. Rust middleware receives a typed payload enum. Event callbacks and stream cancellation run through the response stream.

## Rate limits, backoff and retries

`RpcRateLimit`, `RpcRateLimitInterceptor`, `RpcRetryInterceptor`, `RpcCircuitBreakerInterceptor`, `RpcCircuitBreakerState`, `RpcBackoffPolicy`, `RpcExponentialBackoff`, `RpcFixedBackoff`.

Native endpoint tests exercise retry, rate-limit and circuit-breaker decisions. A replayable owned request or encoded request can be retried. A Rust stream has a single owner.

## Managed connections

`IRpcReconnectOutcome`, `RpcReconnectPolicy`, `RpcClientConnection`, `RpcClientConnectionMetrics`, `RpcClientConnectionState`, `RpcClientConnecting`, `RpcClientDisconnected`, `RpcClientIdle`, `RpcClientOffline`, `RpcClientOnline`, `RpcClientSuspended`.

`RpcClientConnection` publishes states as one enum and exposes a stable caller across connections. Factories receive a cancellation token. Native tests exercise disconnect, dispose, transport replacement, ping and resumption.

## Server lifecycle

`IRpcServer`, `RpcConnectionHost`, `RpcServerMode`, `RpcPeerMode`, `RpcResponderMode`.

`RpcConnectionHost` owns admitted peers and provides registration, connection limits, drain, stop and release. Server modes are variants of `RpcServerMode`. The [native WebSocket server](rpc_rust_websocket/src/server.rs) accepts upgraded sockets or binds a bounded TCP listener. Its [loopback tests](rpc_rust_websocket/tests/server.rs) cover pings, remote close codes, the connection cap and shutdown.

## Transport implementation interfaces

`IRpcChannel`, `IRpcMultiplexedChannel`, `IRpcTransport`, `IRpcConnectionBuffer`, `IRpcFlowCredit`, `IRpcAdvisoryChannelError`, `RpcChannelCloseReason`, `RpcCloseForOversize`, `RpcCloseForProtocolError`, `RpcChannelTransport`, `RpcChannelFrame`, `RpcDecodedFrame`, `RpcFrameMultiplexedChannel`, `RpcTransportMessage`.

Attach a byte reader/writer with `Endpoint::connect` or an established frame source/sink with `Endpoint::from_frames`. Transport authors use `RpcFrameMultiplexedChannel`, `RpcTransportFrameEvent`, and `RpcChannelEvent` for framing and per-stream refusals. Flow credit is managed by the endpoint driver. Dart's transport subclass interfaces use Rust streams, sinks and status values here.

## Admission, routing and stream bridges

`RpcStreamIdManager`, `RpcRecentIds`, `RpcBufferAdmission`, `RpcBufferBudget`, `RpcStreamBufferLedger`, `RpcStreamRouter`, `RpcBufferedBroadcastController`, `RpcWriteBacklog`, `RpcWriteCoalescer`, `BoundedStreamBridge`, `StreamBridge`, `StreamBridgeStats`, `StreamBufferLimits`, `StreamSource`.

Rust exposes stream-ID and buffer accounting, a router with independently subscribed IDs, bounded broadcasts, write coalescing and lazy stream bridging. `transport_tools.rs` covers retained-prefix overflow, drop and reuse, paused input and delivery order. The wire tests fill a stream's send window, complete a sibling call on the same connection, resume the blocked sender by reading, and cancel a subsequent blocked write.

## Endpoint diagnostics

`RpcSecurityPolicy`, `RpcContentTypeValidation`, `RpcEndpointHealth`, `RpcHealthLevel`, `RpcHealthLevelSeverity`, `RpcHealthStatus`, `RpcEndpointMetrics`, `RpcCallerEndpointMetrics`, `RpcResponderEndpointMetrics`, `RpcPeerEndpointMetrics`, `RpcEndpointPingExchange`, `RpcEndpointPingProtocol`, `RpcEndpointPingResult`.

`RpcSecurityPolicy` validates and exports the Dart policy representation. Health, metrics and ping use `diagnostics` and the real control RPC. The integration suite compares a policy map and live caller snapshots before, during and after three concurrent unary calls cancelled together. It also runs the ping exchange across languages. Responder queue counters under load still need differential tests.

## Structured logging

`ConsoleFormat`, `ConsoleOutput`, `LogConfig`, `LogController`, `LogEnricher`, `LogEvent`, `LogFilter`, `LogOutput`, `LogRecord`, `LogRedactor`, `LogScope`, `LogSpan`, `LogSpanHandle`, `LogSpanStart`, `LogSpanStatus`, `RingBufferOutput`, `RpcLogLevel`, `SamplingConfig`.

A `LogRecordKind` distinguishes events, span starts and finished spans. The controller supports scope and tag levels, sampling, enrichers, redaction, synchronous and asynchronous outputs, an injectable clock and a broadcast stream. Interop compares a Dart span containing a nested event and its compact, pretty and JSON console output. Native tests cover filtering, detached spans, error completion, redaction, chronological ring-buffer queries and disposal. Rust console timestamps use UTC. Native console records go to stderr so a stdio transport can own stdout.

## Native TCP and TLS

`RpcHeaderBoundedServerSocket`, `RpcSecureSocket`.

Use `rpc_rust_socket` for a TCP listener with bounded HTTP headers. Its default `tls` feature enables the platform TLS connector. The loopback tests cover header/body accounting, resetting the header budget, peer closure, shutdown and cancellation during a TLS handshake. The Rust client negotiates ALPN with a Dart TLS server, exchanges bytes using a test trust anchor, and rejects an untrusted certificate and a mismatched hostname. Configure certificates and protocols through `rpc_rust_socket::native_tls::TlsConnector::builder()`. For a backend with per-certificate decisions or key logging, pass its handshake to `RpcSecureSocket::start_connect_with`. Those callbacks depend on the chosen TLS backend.

## Callbacks and free functions

`RpcUnaryNext`, `RpcClientStreamNext`, `RpcServerStreamNext`, `RpcBidirectionalStreamNext` use `RpcNext` with `RpcCallInfo` and `RpcPayload`. `RpcRetryPredicate` is a Rust callback over `Status`.

`approxJsonBytes`, `drainUntilIdle`, `isFaultError`, `notifyWithoutDying`, `requestEndedMidMessage`, `responseEndedMidMessage`, `rpcPeerText`, and `wireStatusFor` have snake-case Rust functions. `grpcStatusFromHttpStatus` maps to `RpcStatus::from_http_status`. `kInternalErrorWireMessage` maps to `INTERNAL_ERROR_WIRE_MESSAGE`.

## Verification limits

The equivalence of every Dart member, configuration combination, error path and diagnostic snapshot has not been established. In particular, stress behavior at flow-control and backpressure boundaries, reconnect races and platform TLS behavior need further comparison. Dart code generation, isolates, Flutter plugin host APIs, other transports and the framework/data packages have separate public surfaces. The Widlet integration uses the existing Dart mobile host.
