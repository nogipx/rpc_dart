// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

import 'dart:async';
import 'dart:convert';
import 'dart:math';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:rpc_dart/rpc_dart.dart' show RpcStatus, RpcStatusException;

import 'rpc_wasm_bridge.dart';
import 'wasm.g.dart';

/// Platform support details for the Flutter WASM backend.
final class RpcWasmSupportInfo {
  final bool jsEngineAvailable;
  final bool webAssemblyAvailable;
  final bool wasmGcSupported;
  final Map<String, Object?> details;

  const RpcWasmSupportInfo({
    required this.jsEngineAvailable,
    required this.webAssemblyAvailable,
    required this.wasmGcSupported,
    required this.details,
  });

  /// Whether the engine has the baseline features for [RpcFlutterWasmBridge.load].
  /// An individual bundle can require additional WebAssembly features.
  ///
  /// Android requires compilation and named buffers. Message ports are optional.
  /// Apple runtimes do not expose Android feature flags.
  bool get canRunDartWasm =>
      jsEngineAvailable &&
      webAssemblyAvailable &&
      wasmGcSupported &&
      details['wasmCompilationSupported'] != false &&
      details['namedDataSupported'] != false;

  /// Whether [RpcFlutterWasmBridge.loadJs] can succeed here: the plugin runs
  /// a guest compiled to JavaScript (macOS, on JavaScriptCore). A plugin
  /// that does not say so runs none.
  bool get canRunJsGuest => jsEngineAvailable && details['jsGuest'] == true;

  @override
  String toString() =>
      'RpcWasmSupportInfo(jsEngine=$jsEngineAvailable, '
      'wasm=$webAssemblyAvailable, gc=$wasmGcSupported, '
      'jsGuest=$canRunJsGuest)';
}

/// A script a JS guest's runtime evaluates after the guest itself, in the
/// same context: what the application runs beside its runtime (a plugin's
/// own code, calling the API the guest installed). [name] is how errors in
/// it are reported.
final class RpcJsScript {
  const RpcJsScript(this.name, this.code);

  final String name;
  final String code;

  Map<String, String> toMap() => {'name': name, 'code': code};
}

/// Flutter plugin implementation of [RpcWasmBridge].
///
/// Native code owns the JavaScript/WASM runtime. This class only exposes a
/// byte pipe to [RpcWasmTransport].
final class RpcFlutterWasmBridge extends RpcWasmBridge {
  final String runtimeId;
  final WasmHost _host;

  /// SINGLE-SUBSCRIPTION on purpose: it BUFFERS until the transport binds.
  ///
  /// This was a broadcast controller, which DROPS whatever arrives before
  /// someone listens — and there is always a window here, because the runtime
  /// event handler is registered in this constructor while the
  /// subscriber only appears later, when `RpcWasmTransport.fromBridge` builds
  /// the frame channel.
  ///
  /// rpc_dart does send in that window: `RpcChannelTransport` advertises the
  /// CONNECTION flow-control window from its own constructor, so whichever side
  /// comes up first advertises into a bridge nobody is listening to yet. The
  /// peer then never learns the connection window and is bounded only per
  /// stream. Measured over the bridge pair, 8 streams with a 64 KiB stream
  /// window and a 128 KiB connection window, sending into a peer that never
  /// reads:
  ///
  ///     core channel pair : 128 KiB in flight   <- the connection window
  ///     over this bridge  : 512 KiB in flight   <- 8 x the stream window
  ///
  /// Exactly the isolate transport's defect ("the window grant is the one that
  /// is always lost"), and exactly what `RpcWebSocketChannel` warns against in
  /// its own comment. One consumer is the contract here — the transport — so
  /// single-subscription costs nothing and is what buffers.
  final StreamController<Uint8List> _incoming = StreamController<Uint8List>(
    sync: true,
  );
  bool _closed = false;

  /// The runtime went away on its own. Distinct from [_closed]: a dead bridge
  /// reports itself closed, but [close] still has its own work to do.
  bool _dead = false;

  /// Native was asked to release the runtime -- by the death report or by
  /// [close], whichever came first. Asked once.
  bool _released = false;

  void _releaseNative() {
    if (_released) return;
    _released = true;
    unawaited(_host.closeRuntime(runtimeId).catchError((Object _) {}));
  }

  final StreamController<String> _console = StreamController<String>.broadcast(
    sync: true,
  );

  /// Console log stream from WASM JS sandbox, one line per event.
  /// Each line is prefixed with level: "I:", "W:", "E:", "D:".
  Stream<String> get console => _console.stream;

  static final RegExp _levelPrefix = RegExp('^[IWED]:');

  RpcFlutterWasmBridge._(this.runtimeId, this._host) {
    _events.bridges[runtimeId] = this;
  }

  void _logBytes(Uint8List bytes) {
    final text = _decodeNativeText(bytes);
    // Only an entry's first line carries its level; the rest -- a stack
    // trace -- inherit it, or a filter on `E:` keeps the message and drops
    // the stack.
    var level = 'I:';
    for (final line in text.split('\n')) {
      if (line.isEmpty || _console.isClosed) continue;
      if (_levelPrefix.hasMatch(line)) {
        level = line.substring(0, 2);
        _console.add(line);
      } else {
        _console.add('$level$line');
      }
    }
  }

  static Future<Map<String, Object?>>? _supportProbe;

  static Future<RpcWasmSupportInfo> checkSupport() async {
    final map = await (_supportProbe ??= _nativeHost
        .checkSupport()
        .whenComplete(() => _supportProbe = null));
    return RpcWasmSupportInfo(
      jsEngineAvailable: map['jsEngineAvailable'] == true,
      webAssemblyAvailable: map['hasWebAssembly'] == true,
      wasmGcSupported: map['wasmGC'] == 'GC_SUPPORTED',
      details: map,
    );
  }

  /// Loads a Dart WASM bundle produced by `dart compile wasm`.
  ///
  /// [mjsCode] is the JavaScript glue file generated next to the `.wasm`.
  /// [jsBootPrefix] is evaluated before the glue code and can install extra
  /// host functions required by the runtime.
  ///
  /// Register the runtime before boot so frames sent by main are buffered.
  static Future<RpcFlutterWasmBridge> load({
    required Uint8List wasmBytes,
    required String mjsCode,
    String jsBootPrefix = '',
  }) => _load(
    (host, id) => host.loadRuntime(id, wasmBytes, mjsCode, jsBootPrefix),
  );

  /// Loads a Dart guest compiled to JavaScript (`dart compile js`), where the
  /// plugin runs one ([RpcWasmSupportInfo.canRunJsGuest]): macOS, in a
  /// JavaScriptCore context of its own.
  ///
  /// The guest boots as a WASM one does, with [RpcWasm.run]: its
  /// `dart:js_interop` code is the same under dart2js. The runtime gives it
  /// what dart2js expects of a page and a bare engine lacks -- timers,
  /// `console`, `crypto.getRandomValues`, `performance.now`, `self` -- then
  /// evaluates [jsBootPrefix], [code], and [scripts] in order, in the same
  /// context. A throw in any of them fails the load with its message; after
  /// boot, uncaught errors reach [console] as `E:` lines.
  ///
  /// Throws an [RpcStatusException] (UNAVAILABLE) where the plugin runs no
  /// JS guest.
  static Future<RpcFlutterWasmBridge> loadJs({
    required String code,
    List<RpcJsScript> scripts = const [],
    String jsBootPrefix = '',
  }) => _load(
    (host, id) => host.loadJsRuntime(id, code, [
      for (final script in scripts) script.toMap(),
    ], jsBootPrefix),
  );

  static Future<RpcFlutterWasmBridge> _load(
    Future<Map<String, Object?>> Function(WasmHost, String) boot,
  ) async {
    final bridge = RpcFlutterWasmBridge._(_newRuntimeId(), _nativeHost);
    final Map<String, Object?> map;
    try {
      map = await boot(bridge._host, bridge.runtimeId);
    } on MissingPluginException {
      bridge._release();
      throw RpcStatusException(
        RpcStatus.unavailable,
        'The native plugin on this platform cannot load the guest',
      );
    } catch (_) {
      bridge._release();
      rethrow;
    }
    final runtimeId = map['runtimeId'] as String?;
    final error = map['error'] as String?;
    if (runtimeId == null || error != null) {
      bridge._release();
      throw RpcStatusException(
        RpcStatus.unavailable,
        'Failed to load the runtime: ${error ?? "no id"}',
      );
    }
    if (runtimeId != bridge.runtimeId) {
      bridge._release();
      unawaited(bridge._host.closeRuntime(runtimeId).catchError((Object _) {}));
      throw RpcStatusException(
        RpcStatus.unavailable,
        'The native plugin ignored the requested runtime id',
      );
    }
    return bridge;
  }

  static final Random _ids = Random.secure();

  static String _newRuntimeId() => List.generate(
    16,
    (_) => _ids.nextInt(256).toRadixString(16).padLeft(2, '0'),
  ).join();

  void _detach() {
    _events.bridges.remove(runtimeId);
    _sendQueue.clear();
    _sendRoom?.complete();
    _sendRoom = null;
  }

  /// Drops the handlers and controllers of a bridge whose runtime never came
  /// up; native has nothing to release.
  void _release() {
    _closed = true;
    _detach();
    if (!_incoming.isClosed) unawaited(_incoming.close());
    if (!_console.isClosed) unawaited(_console.close());
  }

  @override
  Stream<Uint8List> get incoming => _incoming.stream;

  @override
  bool get isClosed => _closed || _dead;

  /// Whether the runtime died on its own rather than being closed by the host.
  bool get isDead => _dead;

  // Truncated native diagnostics must not hide a runtime death.
  static String _decodeNativeText(Uint8List bytes) =>
      utf8.decode(bytes, allowMalformed: true);

  /// Fails `incoming` so every in-flight call is answered.
  ///
  /// UNAVAILABLE because that is what the death of a peer is in gRPC terms, and
  /// because it is retryable: reloading the runtime and calling again is the
  /// correct response, which a bare exception would not have expressed.
  void _reportDeath(String reason) {
    if (_dead || _closed) return;
    _dead = true;
    _detach();
    if (!_incoming.isClosed) {
      _incoming.addError(
        RpcStatusException(
          RpcStatus.unavailable,
          'WASM runtime $runtimeId died: $reason',
        ),
        StackTrace.current,
      );
      unawaited(_incoming.close());
    }
    if (!_console.isClosed) unawaited(_console.close());
    // Release the native side now. The iOS runtime holds its web view -- and
    // the web view's content process -- until closeRuntime, so a dead runtime
    // the application never closes would keep them for good. Android has
    // already released its own; there closeRuntime finds nothing.
    _releaseNative();
  }

  /// Frames waiting for the native side, in order, and their total size.
  final List<Uint8List> _sendQueue = [];
  int _sendQueuedBytes = 0;
  bool _pumping = false;

  /// Completed when the queue drops below [_sendQueueLimit] again.
  Completer<void>? _sendRoom;

  /// The most a [send] queues before it waits for the native side.
  static const int _sendQueueLimit = 1024 * 1024;

  /// The most one native batch carries, in frames and in bytes; a single
  /// larger frame still goes alone. Frames because the guest decodes a chunk
  /// in one go, and a chunk of thousands outruns its consumer.
  static const int _sendBatchFrames = 64;
  static const int _sendBatchBytes = 64 * 1024;

  /// Queues [data] and returns once it is queued, unless the queue is full.
  ///
  /// Keep one native send in flight. The receiver reassembles frames from
  /// the byte stream, so queued frames can share one receipt.
  @override
  Future<void> send(Uint8List data) async {
    if (_closed || _dead) return;
    assert(() {
      debugPrint('[RpcFlutterWasmBridge] sending ${data.length} bytes');
      return true;
    }());
    _sendQueue.add(data);
    _sendQueuedBytes += data.lengthInBytes;
    if (!_pumping) unawaited(_pumpSends());
    if (_sendQueuedBytes > _sendQueueLimit) {
      await (_sendRoom ??= Completer<void>()).future;
    }
  }

  Future<void> _pumpSends() async {
    _pumping = true;
    try {
      while (_sendQueue.isNotEmpty && !_closed && !_dead) {
        var frames = 1;
        var bytes = _sendQueue.first.lengthInBytes;
        while (frames < _sendQueue.length &&
            frames < _sendBatchFrames &&
            bytes + _sendQueue[frames].lengthInBytes <= _sendBatchBytes) {
          bytes += _sendQueue[frames].lengthInBytes;
          frames++;
        }
        final Uint8List chunk;
        if (frames == 1) {
          chunk = _sendQueue.first;
        } else {
          chunk = Uint8List(bytes);
          var at = 0;
          for (var i = 0; i < frames; i++) {
            chunk.setAll(at, _sendQueue[i]);
            at += _sendQueue[i].lengthInBytes;
          }
        }
        _sendQueue.removeRange(0, frames);
        _sendQueuedBytes -= bytes;
        final room = _sendRoom;
        if (room != null && _sendQueuedBytes <= _sendQueueLimit) {
          _sendRoom = null;
          room.complete();
        }
        await _host.sendBytes(runtimeId, chunk);
      }
    } catch (error) {
      _reportDeath('Native send failed: $error');
    } finally {
      _pumping = false;
      // A closed or dead bridge sends nothing more; release any waiter.
      final room = _sendRoom;
      _sendRoom = null;
      room?.complete();
    }
  }

  @override
  Future<void> close() async {
    if (_closed) return;
    _closed = true;

    _detach();
    // NOT awaited, now that `_incoming` is single-subscription: closing one
    // that was never listened to returns a future that does not complete until
    // someone listens, so awaiting it deadlocks close() for a bridge that was
    // built and then abandoned — an aborted setup, which is exactly when
    // cleanup has to work. Same fault, same fix as RpcWebSocketChannel.close().
    if (!_incoming.isClosed) unawaited(_incoming.close());
    if (!_console.isClosed) await _console.close();

    if (!_released) {
      _released = true;
      await _host.closeRuntime(runtimeId);
    }
  }
}

final _events = _RuntimeEvents();
WasmHost? _hostInstance;

WasmHost get _nativeHost {
  if (_hostInstance case final host?) return host;
  try {
    final host = WasmHost.createWithNativeInteropApi();
    WasmEventsRegistrar().register(_events);
    return _hostInstance = host;
  } on ArgumentError catch (error) {
    throw RpcStatusException(
      RpcStatus.unavailable,
      'Missing WASM plugin: $error',
    );
  } on UnsupportedError catch (error) {
    throw RpcStatusException(
      RpcStatus.unavailable,
      'Unsupported WASM platform: $error',
    );
  }
}

@visibleForTesting
WasmEvents installTestHost(WasmHost? host) {
  _hostInstance = host;
  return _events;
}

@visibleForTesting
bool hasRuntime(String id) => _events.bridges.containsKey(id);

final class _RuntimeEvents implements WasmEvents {
  final bridges = <String, RpcFlutterWasmBridge>{};

  @override
  Future<void> incoming(String runtimeId, Uint8List bytes) async {
    bridges[runtimeId]?._incoming.add(bytes);
  }

  @override
  Future<void> console(String runtimeId, Uint8List bytes) async {
    bridges[runtimeId]?._logBytes(bytes);
  }

  @override
  Future<void> died(String runtimeId, Uint8List bytes) async {
    bridges[runtimeId]?._reportDeath(
      bytes.isEmpty
          ? 'runtime died'
          : RpcFlutterWasmBridge._decodeNativeText(bytes),
    );
  }
}
