# rpc_rust

Use `rpc_rust_websocket` to connect a Rust application to a Dart or Rust service over the network. A native server binds a socket with `RpcWebSocketServer::bind`. A native or browser client calls `connect(url)` and uses the returned endpoint for unary or streaming RPC. Dart and Rust share the service name, call shape and request/response representation.

Run the [WebSocket echo example](rpc_rust_websocket/examples/echo.rs) from `rust/`. It starts a server on a local port, sends a typed request and prints the reply.

```sh
cargo run --locked -p rpc_rust_websocket --example echo
```

| Crate | Application API |
| --- | --- |
| `rpc_rust` | Define typed methods with `rpc_contract!`, issue calls with `RpcCallerEndpoint`, and register implementations with `RpcResponderContract`. A peer can do both on one connection. |
| `rpc_rust_websocket` | Open `ws://` or `wss://` with `connect` on native or WebAssembly targets. On native, bind a `RpcWebSocketServer`, supply a stream of upgraded sockets, or attach a socket with `from_websocket`. |
| `rpc_rust_wasm` | Connect an embedded runtime through `RpcWasmTransport`. A Rust guest installs the JavaScript byte callbacks used by `rpc_dart_wasm` with `RpcWasmGuest::install`. |
| `rpc_rust_socket` | Accept native TCP connections with bounded headers or use `RpcSecureSocket` for cancellable TLS. The default `tls` feature selects the platform TLS backend. |
| `rpc_rust_compression` | Call `rpc_rust_compression::RpcGzipCodec::register()` once at startup to enable gzip negotiation on any transport. |

The core owns Dart-compatible CBOR, protobuf messages, channel framing and in-memory RPC. It starts with the `identity` compression encoding. Applications that previously imported `rpc_rust::io` should import socket types from `rpc_rust_socket`. Applications using gzip must add `rpc_rust_compression` and register its codec before opening RPC connections.

The public entry point is `rpc_rust`. Its source follows the Dart core package layout. Look in `contracts/` for method declarations, context and call scopes, `endpoint/` for dispatch and service registration, and `rpc/` for streams and multiplexed transports. Wire types and limits live in `core/`, codecs in `codec/`, and Dart-compatible message wrappers such as `RpcInt` and `RpcList` in `primitives/`. Logging, retry and reconnection, and host integrations live in `logger/`, `resilience/`, and `integration/`. The private `core/runtime.rs` adapter supplies task spawning and timers on native and WebAssembly targets. [Core source](rpc_rust/src)

## Define a contract

```rust
use rpc_rust::{rpc_contract, RpcCallerEndpoint, RpcContext, RpcResponderContract, Status};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Note { text: String }

rpc_contract! {
    Notes("example.Notes") {
        ECHO: Unary("Echo", Note) -> Note,
        WATCH: ServerStreaming("Watch", Note) -> Note,
    }
}

fn service() -> Result<RpcResponderContract, Status> {
    let mut service = RpcResponderContract::new();
    service.add_unary_method(Notes::ECHO, |note, _ctx| async move { Ok(note) })?;
    Ok(service)
}

async fn echo(host: &RpcCallerEndpoint, note: &Note) -> Result<Note, Status> {
    host.call_unary(Notes::ECHO, note, RpcContext::default()).await
}
```

In Dart, register service `example.Notes` and method `Echo` with a `RpcCodec` whose JSON map contains the string field `text`. Rust serializes the same field with the Dart-compatible CBOR codec. For an existing binary contract, use `RpcMethod::with_codecs` and supply a `RpcCodec::new` for each message type. The [cross-language example](rpc_rust_websocket/examples/conformance_peer.rs) implements all four call shapes against the Dart conformance service.

## Build a guest for Widlet on Android and iOS

A Widlet guest needs only `rpc_rust` and `rpc_rust_wasm` for RPC. Both enable `log-redaction` by default. A guest that does not configure a `LogRedactor` can set `default-features = false` on both dependencies to omit the regex engine. Cargo combines enabled features across dependencies.

A guest crate uses `crate-type = ["cdylib"]` and exports a synchronous `#[wasm_bindgen] pub fn start_rpc()`. Install the receive callback in that function. Then start the async endpoint with `Role::Server`. Widlet opens the channel as its client. After the handshake, the guest can initiate calls through `endpoint.caller()` and serve incoming ones on the same connection. The [example guest](rpc_rust_wasm/examples/widlet_guest.rs) calls the host's built-in `widlet.vsync.v1/ticks` service.

Run these commands from the repository root. The CLI version must match the `wasm-bindgen` version in [Cargo.lock](Cargo.lock).

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
cargo build --locked --manifest-path rust/Cargo.toml -p rpc_rust_wasm \
  --example widlet_guest --release --target wasm32-unknown-unknown --no-default-features
python3 rust/rpc_rust_wasm/tool/widlet_bundle.py \
  rust/target/wasm32-unknown-unknown/release/examples/widlet_guest.wasm \
  --out rust/target/widlet
```

Pass the generated `guest.wasm` and `guest.mjs` to Widlet as `WidletWasmBundle.fromBytes(wasmBytes: ..., mjsCode: ..., metadata: ...)`. The loader starts the guest via `compile`, `instantiate`, and `invokeMain`. The two JS callbacks exchange binary channel frames. The [Flutter integration test](rpc_rust_wasm/examples/widlet_mobile_test.dart.in) shows the bundle construction and the host call. To run it in a Widlet Flutter host app, copy it into `integration_test/` as a Dart file, declare both generated files under `assets/`, and use `fvm flutter test -d <device> integration_test/widlet_mobile_test.dart`.

The same bundle passed on an Android 36.1 emulator and an iOS 18.6 simulator with `rpc_dart` 7.2.0 and `rpc_dart_wasm` 0.3.0. On Android the package supplies private UTF-8 codecs for the generated bindings because JavaScriptSandbox lacks the browser Encoding API. The mobile bridge requires Android minSdk 26.

The example demonstrates transport and host RPC. A renderable Widlet module also implements Widlet's bootstrap, Parlance, and rendering contracts.

## Verification

Run the Rust checks from `rust/`. Rustup reads the workspace toolchain file and supplies rustfmt, Clippy and the WebAssembly target. Use `cargo fmt --all` to apply the shared formatting rules.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo clippy --locked --workspace --target wasm32-unknown-unknown \
  --lib --example widlet_guest --example websocket_guest -- -D warnings
cargo test --locked --workspace --all-targets --all-features
cargo test --locked --workspace --doc --all-features
```

The native check includes the socket and compression companions. The WebAssembly check builds the browser transport and both guest entry points. GitHub Actions also checks the core dependency tree and tests with default features disabled.

The native WebSocket transport enables `native-tls` by default for `wss://`. A plain `ws://` client or a server accepting already upgraded sockets can disable default features. On WebAssembly the host WebSocket API handles TLS.

Run the Dart interoperability tests from the repository root.

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p rpc_rust_websocket --example conformance_peer
fvm dart test rust/interop/interop_test.dart
```

The WebSocket WASM test uses Node's WebSocket API to call a Dart server. Run it from the repository root with Node 22 or later.

```sh
cargo build --locked --manifest-path rust/Cargo.toml -p rpc_rust_websocket \
  --example websocket_guest --release --target wasm32-unknown-unknown
wasm-bindgen rust/target/wasm32-unknown-unknown/release/examples/websocket_guest.wasm \
  --target nodejs --out-dir rust/target/websocket-guest
fvm dart test rust/interop/websocket_wasm_test.dart
```

The interoperability suite uses real Dart endpoints over stdio, TCP and WebSocket. In each direction it exercises unary, client-streaming, server-streaming and bidirectional calls, endpoint ping, protobuf health checks, rich status details and compressible requests. The mobile test returns a per-run nonce and two increasing Flutter timestamps, so success requires a Rust-initiated RPC back into the host.

## Core compatibility

The reference surface is the published [Dart API inventory](../docs/api/rpc_dart.txt). A service uses the same wire name, request and response representation, and call shape in both languages. Rust represents a contract with typed methods, and uses futures, streams and `Result<T, Status>` for completion and errors.

| Area | Rust entry points | Evidence |
| --- | --- | --- |
| Contracts and channel transport | `rpc_contract!`, `RpcMethod::with_codecs`, `RpcPeerEndpoint`, `RpcResponderContract`, `RpcCallerEndpoint`, `RpcChannelFrame` | [Dart interoperability suite](interop/interop_test.dart) and [Rust endpoint tests](rpc_rust/tests/parity.rs) |
| In-memory direct calls | `RpcInMemoryPeer::pair` accepts the same responder contracts. All four call shapes transfer owned objects. `call_unary_replayable` accepts a cloneable request for retry middleware. | [Object identity and connection close test](rpc_rust/tests/core_features.rs) |
| Custom transports and service lifecycle | `Endpoint::from_frames` takes a multiplexed input stream and output sink. `RpcServiceRegistry` supports registration changes while serving. `RpcFrameMultiplexedChannel`, stream routers, stream bridges and write coalescers are available to transport authors. | [Frame transport and registry](rpc_rust/tests/transport_tools.rs), [TCP and TLS](rpc_rust_socket/tests/socket.rs) |
| Encoding and status | CBOR, binary codecs, protobuf reader/writer, compression negotiation, `Status::with_details`, `RpcGrpcCompression`, `RpcMessageParser` | Cross-language health, field violations, retry details, [framing](rpc_rust/tests/core_features.rs) and [gzip registration and limits](rpc_rust_compression/tests/gzip.rs) |
| Context and lifecycle | `RpcContext`, typed context keys, credential forwarding rules, cancellation, deadlines, LIFO call scope, `RpcConnectionHost` and draining | Context, scope, connection replacement and release tests |
| Middleware and resilience | `RpcInterceptors`, lifecycle observers, retries, rate limits, circuit breaker, `RpcClientConnection` with backoff, suspend/resume and heartbeat | Native tests exercise the normal endpoint, live transport replacement, factory cancellation and stable caller handles |
| Diagnostics and limits | Endpoint ping, method/request cancellation, health checks and watches, structured logs and spans, `RpcSecurityPolicy`, stream and connection accounting | Bidirectional ping, native health watch, log redaction, policy-map and limit tests |
| Embedded WebAssembly | `RpcWasmGuest`, `RpcWasmTransport`, Widlet bundle builder | [Mobile integration test](rpc_rust_wasm/examples/widlet_mobile_test.dart.in) |

The [compatibility inventory](PARITY.md) maps all 167 core type declarations, five callback typedefs and ten top-level symbols. Verification is by behavior. Outstanding comparisons include flow-control stress cases, snapshot fields and native TLS options. The Dart generator, framework, HTTP/2 transport and higher-level packages have their own APIs outside the core inventory.
