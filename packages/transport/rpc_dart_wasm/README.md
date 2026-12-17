<!--
SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>

SPDX-License-Identifier: MIT
-->

# rpc_dart_wasm

Guest bridge transport for `rpc_dart`: a Dart guest compiled to WASM
(`dart compile wasm`) or to JavaScript (`dart compile js`), running in an
embedded JS engine, talks rpc_dart to its host over a byte pipe.

This package is intentionally runtime-agnostic. A runtime backend extends the
byte-only `RpcWasmBridge`, and `RpcWasmTransport.fromBridge` turns it into a
normal `IRpcTransport`. The Flutter backend it ships runs WASM guests on iOS
and Android and JS guests on macOS.

```dart
final transport = RpcWasmTransport.fromBridge(
  bridge: myWasmBridge,
  isClient: true,
);

final endpoint = RpcPeerEndpoint(transport: transport);
endpoint.start();
```

## Guest Bootstrap

A guest compiled to WASM or to JavaScript bootstraps itself with
`RpcWasm.run(...)`; it is written in `dart:js_interop` alone, which is the same
under dart2wasm and dart2js:

```dart
import 'package:rpc_dart_wasm/rpc_wasm.dart';

void main() {
  RpcWasm.run(
    isClient: false,
    configure: (endpoint) {
      // Register RPC services here, then let the bootstrap start listening.
    },
  );
}
```

`RpcWasm.run` installs the runtime-side `rpcWasmReceiveBytes` callback,
adapts the host byte pipe into `RpcWasmTransport`, creates a
`RpcPeerEndpoint`, and starts it after `configure` returns.

## Flutter Backend

`RpcFlutterWasmBridge` is the built-in Flutter plugin backend:

```dart
final support = await RpcFlutterWasmBridge.checkSupport();
if (!support.canRunDartWasm) {
  throw StateError('Dart WASM is not supported on this device');
}

final bridge = await RpcFlutterWasmBridge.load(
  wasmBytes: wasmBytes,
  mjsCode: mjsCode,
);

final transport = RpcWasmTransport.fromBridge(
  bridge: bridge,
  isClient: true,
);
```

Native backends:

- Android: `androidx.javascriptengine.JavaScriptSandbox`, driven from a
  coroutine timer loop. The plugin checks `JS_FEATURE_MESSAGE_PORTS` at
  runtime. The result appears in `info.details['messagePortsSupported']`
  after `await RpcFlutterWasmBridge.checkSupport()`. When available, each guest gets a binary
  MessagePort carrying ArrayBuffers in both directions. The guest acknowledges
  each host batch after delivery. Native sends pause at 64 outstanding batches
  or 1 MiB until receipts free space.
  On WebViews without ports the plugin automatically uses script evaluation.
  Host batches below 64 KiB travel as Base64, larger batches use named data,
  and the host drains Base64 replies in bounded chunks. Both paths use JNI
  and require sandbox support for Wasm compilation and named data, plus
  WasmGC for Dart guests. Named data supplies the module and entropy.
  When the isolate lacks `crypto.getRandomValues`, the bridge supplies bytes from Android's
  `SecureRandom` for integer typed arrays, including Dart's `Random.secure()`.
  Each isolate starts with 128 KiB and refills between guest turns once
  64 KiB remains. Calls over 64 KiB raise `QuotaExceededError`. A guest
  that exhausts the reserve in one synchronous turn receives `OperationError`.
- iOS shares one offscreen `WKWebView` among active guests of a Flutter engine.
  Each guest runs in a sandboxed frame with its own origin and binary channel.
  Guest-to-host data travels by POST and host-to-guest data by long-polled GET.
  Closing a guest removes its frame. Closing the last guest releases the view.
  If WebKit terminates the content process, all guests in that view receive
  the termination.

**iOS is WKWebView, not JavaScriptCore.** JSC has no WebAssembly, so it cannot
run a dart2wasm guest at all.

The Flutter plugin requires Flutter 3.50 or newer. Pigeon 30 Native Interop
(preview) connects Dart to Kotlin via JNI and to Swift via FFI. Lifecycle
calls, bytes, console output and death notifications use these bindings.
Each runtime registers for callbacks before boot. Dart batches up to 64 frames
or 64 KiB per send, with larger frames sent alone. Android also batches queued
guest data before calling Dart. Closing a runtime releases pending sends.

To regenerate after changing `pigeons/wasm.dart`, run `fvm flutter pub get`
and `bash tool/generate_bridge.sh` here on macOS with Xcode, the Android SDK
and a JDK configured. The script generates the Swift bridge once and copies
the same Swift and Objective-C sources into the iOS plugin.

The WASM JavaScript side should expose a byte receiver:

```js
globalThis.rpcWasmReceiveBytes = function(bytes) {
  // bytes is a Uint8Array containing part or all of one or more frames.
};
```

To send bytes back to the host, call:

```js
_rpcWasmSendBytes(bytes); // bytes is Uint8Array
```

### A guest compiled to JavaScript (macOS)

On macOS the plugin runs a guest compiled with `dart compile js` in a
JavaScriptCore context of its own, on a queue of its own. A bare JavaScriptCore
has nothing of a browser page, so the plugin gives the guest what dart2js
expects of one: `setTimeout`/`setInterval` and their `clear`, microtasks
(`self.scheduleImmediate`), `console` (to `bridge.console`, with levels),
`crypto.getRandomValues`, `performance.now` (from `Date.now()`, millisecond
resolution) and `self`.

```dart
final support = await RpcFlutterWasmBridge.checkSupport();
if (!support.canRunJsGuest) {
  throw StateError('JS guests do not run on this platform');
}

final bridge = await RpcFlutterWasmBridge.loadJs(
  code: guestJs, // the output of `dart compile js`
  scripts: [RpcJsScript('main.js', appScript)],
);
```

`scripts` are evaluated after the guest, in the same context: code the
application runs beside its runtime, calling what the guest installed (say, a
plugin's own script over an API the guest exports). A throw in the guest or in
a script fails the load with its message (`main.js:3: ReferenceError: ...`);
after boot, an uncaught error reaches `console` as an `E:` line. A guest that
uses `RpcWasm.run` reports its own errors there too, from the zone the
bootstrap runs it in; a script's unhandled promise rejection is not reported,
as JavaScriptCore offers no hook for it.

The context lives in the app's process and does not die on its own; `close()`
stops its timers and releases it. WASM guests do not load on macOS (`load`
answers UNAVAILABLE), and iOS and Android load no JS guest (`loadJs` answers
UNAVAILABLE).

## Bridge Protocol

`RpcWasmBridge` exchanges only `Uint8List` frames:

```dart
abstract class RpcWasmBridge extends IRpcChannel {
  Stream<Uint8List> get incoming;
  Future<void> send(Uint8List data);
  bool get isClosed;
  Future<void> close();
}
```

`closeFor`, which `IRpcChannel` calls when the peer broke a rule, defaults to
`close()`: a bridge has no way to tell the guest why.

No RPC-level JSON and no WASM-specific envelope is added by this package.
`RpcWasmTransport` adapts the bridge to `IRpcChannel` and reuses
`RpcChannelTransport.fromChannel`, so the wire format is the existing
`RpcChannelFrame`.

## Runtime Backends

Expected backends:

- Flutter plugin backend: an offscreen WKWebView on iOS, JavaScriptSandbox on
  Android (WASM guests); a JavaScriptCore context on macOS (JS guests).
- Browser backend: `dart:js_interop` / JS functions.
- Native backend: wasmtime/wasmer embedding.
- Test backend: paired in-memory bridge.

The transport itself does not guarantee zero-copy. Most WASM host boundaries
copy bytes; backends may optimize byte transfer independently.

## What a call costs

Use `example/integration_test/frame_cost_test.dart` for Android and iOS, or
`example/integration_test/js_guest_test.dart` for macOS. These measure complete
unary RPC round trips after warm-up. Android still crosses the sandbox process
boundary and iOS crosses the WebKit process boundary. macOS runs JavaScriptCore
in process on a dedicated queue. Profile your guest on the target device.

## Building a guest for older engines

The support probe checks baseline WasmGC support. A specific guest can
require newer instructions. WebView 134 rejects the Dart 3.14 example module
at `exn` and WebKit on iOS 18.6 rejects it at `throw_ref`. Both run the same
guest compiled with Dart 3.13.1. Switching the byte transport cannot change
the instructions in an existing module.

For the example, install Flutter 3.47.1 with `fvm install 3.47.1` and run
`tool/build_guest.sh` from the plugin directory. The FVM pin in
`tool/guest_sdk.json` applies only to WASM compilation. The host resolves
dependencies and builds the Flutter app with Flutter 3.50. For your own
guests, compile with a compatible Dart SDK and ship the resulting `.wasm`
and `.mjs` together. Test that pair on your oldest supported WebView.

### Idle guests and timer latency

When a Flutter view is available at guest startup, the iOS host attaches a
zero-sized, noninteractive `WKWebView` behind it so WebKit follows the app
back to the foreground. On iOS 17 and later the host also disables WebKit's
inactive scheduling policy to keep idle guests responsive. iOS can still
suspend the app in the background. A headless engine has no window to follow.
Closing the last guest removes the web view.

The following measurements cover timer lag during active execution. Each
cell reports the median of ten samples clocked inside the guest.

| delay          | Android median | iOS median | macOS median |
| -------------- | -------------- | ---------- | ------------ |
| `Timer(1 ms)`  | 3 ms           | 0 ms       | 0 ms         |
| `Timer(10 ms)` | 4 ms           | 1 ms       | 1 ms         |
| `Timer(100 ms)`| 5 ms           | 1 ms       | 1 ms         |
| `Timer(1 s)`   | 7 ms           | 99 ms      | 1 ms         |

So deadlines, keepalives and backoff inside a guest are usable on all three. iOS
is tighter at short delays and drifts about 10% on a one-second timer; Android
is a flat few milliseconds throughout; macOS keeps its timers on a dispatch
queue of the context's own, nothing throttles them, and its clock reads whole
milliseconds.

### `Stopwatch` needs a shim on Android, and has one

dart2wasm's glue calls `performance.now()`. A `WKWebView` supplies it;
`JavaScriptSandbox` is a bare V8 isolate that does not, so a guest using
`Stopwatch` used to die on Android with an opaque `Internal server error` while
the same guest worked on iOS. The Android boot script now installs a `Date.now()`
shim when `performance` is absent — **millisecond resolution**, so a guest
timing sub-millisecond intervals reads 0 rather than a wrong number.
