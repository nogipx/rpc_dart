<!--
SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>

SPDX-License-Identifier: MIT
-->

## 0.4.2

- Keep idle guests responsive on iOS 17 and later. Attach the offscreen
  WKWebView to the Flutter view when available so RPC continues working
  after the app returns from the background.

## 0.4.1

- Android ignores callbacks from closed JavaScript isolates so a previous
  runtime cannot interrupt its replacement during reload.
- Android release builds now include the annotation dependency R8 needs to
  resolve Guava's `AbstractFuture` without extra host configuration.

## 0.4.0

### Breaking changes

- Flutter hosts now require Flutter 3.50 or newer. The package's Dart SDK
  lower bound is 3.13. The Android plugin moved from
  `com.nogipx.rpc_dart_wasm` to `dev.nogipx.rpc_dart_wasm`. Update any
  direct native imports. The Dart transport API is unchanged.

### Changed

- Use Pigeon Native Interop (preview) for host calls and callbacks through
  JNI on Android and FFI on iOS and macOS.
- Android exchanges binary buffers over a sandbox MessagePort when available.
  Delivery acknowledgements bound outstanding sends. Older WebViews keep
  the script evaluation path automatically. Check
  `details['messagePortsSupported']` on the support probe to see which path
  the plugin uses.
- Batch queued Android callbacks while preserving per-guest order. A failed
  delivery closes the bridge and releases waiting senders.
- Build the example WASM guest with Dart 3.13.1 (FVM Flutter 3.47.1) so
  WebView 134 and iOS 18.6 can validate it. See the README before compiling
  guests for older engines.

## 0.3.0

### Added

- **Guests compiled to JavaScript, on macOS.** `RpcFlutterWasmBridge.loadJs`
  runs a guest built with `dart compile js` in a JavaScriptCore context of its
  own, with what dart2js expects of a page installed (timers, microtasks,
  `console`, `crypto.getRandomValues`, `performance.now`, `self`), and
  `scripts` evaluated after it in the same context. The guest bootstraps with
  `RpcWasm.run`, unchanged: its `dart:js_interop` code is the same under
  dart2js. `RpcWasmSupportInfo.canRunJsGuest` says where it runs. The byte
  channels are the iOS and Android ones, so the bridge is the same.
- `tool/check_native.sh` type-checks the macOS Swift, and
  `RPC_WASM_DEVICE=macos melos run test:wasm:device` runs the JS guest's suite
  on the desktop.
- `fromBridge` takes a logger.
- **Android:** a long guest stream is not cut off, a sandbox killed while idle is reported, and a runtime loads after the sandbox died.
- **iOS:** the guest queue is bounded, and concurrent support probes agree.
- **Both platforms:**
  - Frames sent while either side boots are kept.
  - Guest timers fire in deadline order.
  - A client-stream call to a dart2wasm guest works.
  - `canRunDartWasm` says no where load would refuse.

- **Guests compiled to JavaScript, on macOS.** `RpcFlutterWasmBridge.loadJs`
  runs a guest built with `dart compile js` in a JavaScriptCore context of its
  own, with what dart2js expects of a page installed (timers, microtasks,
  `console`, `crypto.getRandomValues`, `performance.now`, `self`), and
  `scripts` evaluated after it in the same context. The guest bootstraps with
  `RpcWasm.run`, unchanged: its `dart:js_interop` code is the same under
  dart2js. `RpcWasmSupportInfo.canRunJsGuest` says where it runs. The byte
  channels are the iOS and Android ones, so the bridge is the same.
- `tool/check_native.sh` type-checks the macOS Swift, and
  `RPC_WASM_DEVICE=macos melos run test:wasm:device` runs the JS guest's suite
  on the desktop.

## 0.2.1

The first release whose device gate ran on BOTH platforms in the same session,
which is what made the parity defects visible: the two host environments do not
provide the same things, and nothing that reads or compiles one half can say so.

### Fixed

- **Android**: a guest using `Stopwatch` — or anything else on the
  high-resolution clock — died with an opaque `Internal server error`.
  dart2wasm's glue calls `performance.now()`; a WKWebView is a browser and
  supplies it, `JavaScriptSandbox` is a bare V8 isolate and does not. Shimmed
  from `Date.now()`, and only when the real global is absent.
- **Text from the native side is decoded as UTF-8.** Both plugins encode UTF-8
  and the Dart side read one character per byte, so anything above ASCII arrived
  mangled — 17 Cyrillic characters became 30. Every test passed because they all
  sent ASCII, where the two readings agree exactly.
- **A boot that throws synchronously is surfaced**, instead of reaching the
  caller later as a `LateInitializationError` about an unrelated field.
- **Glue the stripper cannot handle is named on the spot**, rather than failing
  later as a `SyntaxError` that on iOS kills the whole script tag.

### Docs

- The iOS backend is an offscreen WKWebView, not JavaScriptCore, and the README
  now says why (JSC has no WebAssembly). Adds measured per-call costs for both
  platforms, guest timer lag, and a note that `Stopwatch` is millisecond-grained
  on Android.

## 0.2.0

The release where the native halves were compiled and then actually RUN. The
levels find different things and the order is strict — reading < compiling <
running: reading shipped a dead-runtime report through a call that is a no-op
after boot; compiling would not have caught the 30 s boot stall; and running is
what showed that on iOS a page loaded with `baseURL: nil` cannot fetch its own
module at all.

### Fixed

- **A runtime that dies on its own answers its callers** instead of leaving them
  waiting.
- **iOS**: the runtime could not fetch its own module, and its timers recursed.
  A guest whose glue code throws cost 30 s of silence before anything was
  reported.
- **Android**: a boot failure said nothing about why; a 16 MiB message killed
  the runtime; closing a runtime with traffic in flight killed the app.
- **A running guest's failures reach the host**, and a failed handler inside the
  guest is reported at ERROR rather than info.
- **`close()` releases both channels the bridge opened.**
- **Bytes that arrive before the transport binds are buffered**, not dropped.
- The iOS privacy manifest ships with the plugin.

### Changed

- Requires rpc_dart 6. See its changelog.
- The plugin's Swift and Kotlin are type-checked by a gate
  (`melos run analyze:native`), and there is a device gate that builds and runs
  them (`melos run test:wasm:device`). Neither `analyze` nor `test` compiles a
  line of either.
- The package's `dart:js_interop` implementation is compiled for a JS target by
  `test:wasm`. It had no JS-target compile anywhere — `analyze` runs over it at
  `--fatal-infos` and is structurally incapable of seeing its one failure mode.

## 0.1.2

- fix: align `RpcWasm.run` stub signature with the real implementation. The VM/host stub (`rpc_wasm_stub.dart`) was missing the `LogController? logController` named parameter, so code calling `RpcWasm.run(logController: ...)` compiled on the WASM/JS target but failed to compile on the host/VM stub target. The stub now matches the real implementation parameter-for-parameter.

## 0.1.1

- Test coverage: added transport-contract tests against an in-memory mock bridge that loops byte frames between a host and a sandbox endpoint (the same byte loop the JS/WASM bridge performs in production).
- `rpc_wasm_endpoint_test.dart` — end-to-end `RpcCallerEndpoint`/`RpcResponderEndpoint` round-trips over `RpcWasmTransport`: unary, server/client/bidirectional streaming, ordering, concurrent calls, mid-stream cancellation without deadlock, typed `RpcStatusException` error propagation, and lifecycle (use-after-dispose fails cleanly, close cascades to the bridge).
- `rpc_wasm_transport_test.dart` — expanded with stream-id uniqueness/parity, `getMessagesForStream` filtering, send-after-close, bridge-close cascade, and byte-framing (send-to-frame mapping, byte-identical round-trip).
- Shared `test/support/fake_wasm_bridge.dart` mock bridge.
- Note: the real JS/WASM sandbox round-trip (`RpcWasm.run`, `RpcFlutterWasmBridge`) still requires a browser/device with a loaded WASM module and a native host; everything above the byte boundary is now covered without one.

## 0.1.0

- Initial release: WASM transport for rpc_dart as a Flutter plugin.
- `RpcWasmTransport` — `IRpcChannel` implementation bridging Dart↔WASM via `RpcWasmBridge`.
- `RpcFlutterWasmBridge` — Flutter plugin bridge using platform channels (Android: Kotlin, iOS: Swift) to load and run WASM modules in a sandboxed JS environment.
- `RpcWasmBridge` — pure Dart WASM bridge for non-Flutter targets.
- WASM sandbox executes widlet/plugin code in isolation; messages pass as binary frames over the bridge.
- Android: `RpcDartWasmPlugin` (Kotlin) with QuickJS-based WASM execution.
- iOS: `RpcDartWasmPlugin` (Swift) with JavaScriptCore-based WASM execution.
