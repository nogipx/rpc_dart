# rpc_rust

The Cargo workspace contains three crates. Dart and Rust implementations of a service share its wire name, call shape and request/response representation.

| Crate | Application API |
| --- | --- |
| `rpc_rust` | Define typed methods with `rpc_contract!`, issue calls with `RpcCallerEndpoint`, and register implementations with `RpcResponderContract`. A peer can do both on one connection. |
| `rpc_rust_websocket` | Open a native `ws://` or `wss://` connection with `connect`. Use `from_websocket` to attach an already upgraded socket, including connections accepted by a server with its own upgrade policy. |
| `rpc_rust_wasm` | Connect an embedded runtime through `RpcWasmTransport`. A Rust guest installs the JavaScript byte callbacks used by `rpc_dart_wasm` with `RpcWasmGuest::install`. |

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

A guest crate uses `crate-type = ["cdylib"]` and exports a synchronous `#[wasm_bindgen] pub fn start_rpc()`. Install the receive callback in that function. Then start the async endpoint with `Role::Server`. Widlet opens the channel as its client. After the handshake, the guest can initiate calls through `endpoint.caller()` and serve incoming ones on the same connection. The [example guest](rpc_rust_wasm/examples/widlet_guest.rs) calls the host's built-in `widlet.vsync.v1/ticks` service.

Run these commands from the repository root. The CLI version must match the `wasm-bindgen` version in [Cargo.lock](Cargo.lock).

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
cargo build --locked --manifest-path rust/Cargo.toml -p rpc_rust_wasm \
  --example widlet_guest --release --target wasm32-unknown-unknown
python3 rust/rpc_rust_wasm/tool/widlet_bundle.py \
  rust/target/wasm32-unknown-unknown/release/examples/widlet_guest.wasm \
  --out rust/target/widlet
```

Pass the generated `guest.wasm` and `guest.mjs` to Widlet as `WidletWasmBundle.fromBytes(wasmBytes: ..., mjsCode: ..., metadata: ...)`. The loader starts the guest via `compile`, `instantiate`, and `invokeMain`. The two JS callbacks exchange binary channel frames. The [Flutter integration test](rpc_rust_wasm/examples/widlet_mobile_test.dart.in) shows the bundle construction and the host call. To run it in a Widlet Flutter host app, copy it into `integration_test/` as a Dart file, declare both generated files under `assets/`, and use `fvm flutter test -d <device> integration_test/widlet_mobile_test.dart`.

The same bundle passed on an Android 36.1 emulator and an iOS 18.6 simulator with `rpc_dart` 7.2.0 and `rpc_dart_wasm` 0.3.0. On Android the package supplies private UTF-8 codecs for the generated bindings because JavaScriptSandbox lacks the browser Encoding API. The mobile bridge requires Android minSdk 26.

The example demonstrates transport and host RPC. A renderable Widlet module also implements Widlet's bootstrap, Parlance, and rendering contracts.

## Verification

```sh
cargo test --locked --manifest-path rust/Cargo.toml --workspace --all-targets
cargo test --locked --manifest-path rust/Cargo.toml --workspace --doc
cargo clippy --locked --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo build --locked --manifest-path rust/Cargo.toml -p rpc_rust_websocket --example conformance_peer
fvm dart test rust/interop/interop_test.dart
```

The interoperability suite uses real Dart endpoints over stdio, TCP and WebSocket. Both languages exercise unary, client-streaming, server-streaming and bidirectional calls. The mobile test returns a per-run nonce and two increasing Flutter timestamps, so success requires a Rust-initiated RPC back into the host. This workspace implements channel protocol v1 with identity message encoding. HTTP/2, compression negotiation, and the Dart resilience and observability APIs are outside its current coverage.
