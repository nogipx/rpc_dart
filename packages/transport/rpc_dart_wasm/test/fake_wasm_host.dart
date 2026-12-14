// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:rpc_dart_wasm/src/rpc_flutter_wasm_bridge.dart';
import 'package:rpc_dart_wasm/src/wasm.g.dart';

export 'package:rpc_dart_wasm/src/rpc_flutter_wasm_bridge.dart' show hasRuntime;

final class FakeWasmHost extends Fake implements WasmHost {
  FakeWasmHost(this.handle) {
    events = installTestHost(this);
    addTearDown(() => installTestHost(null));
  }

  final Future<Object?> Function(MethodCall) handle;
  late final WasmEvents events;

  Future<Map<String, Object?>> _call(
    String method, [
    Map<String, Object?>? args,
  ]) async =>
      ((await handle(MethodCall(method, args))) as Map).cast<String, Object?>();

  @override
  Future<Map<String, Object?>> checkSupport() => _call('checkSupport');

  @override
  Future<Map<String, Object?>> loadRuntime(
    String runtimeId,
    Uint8List wasm,
    String mjs,
    String jsBootPrefix,
  ) => _call('loadRuntime', {
    'runtimeId': runtimeId,
    'wasm': wasm,
    'mjs': mjs,
    'jsBootPrefix': jsBootPrefix,
  });

  @override
  Future<Map<String, Object?>> loadJsRuntime(
    String runtimeId,
    String code,
    List<Map<String, String>> scripts,
    String jsBootPrefix,
  ) => _call('loadJsRuntime', {
    'runtimeId': runtimeId,
    'code': code,
    'scripts': scripts,
    'jsBootPrefix': jsBootPrefix,
  });

  @override
  Future<void> closeRuntime(String runtimeId) async {
    await handle(MethodCall('closeRuntime', {'runtimeId': runtimeId}));
  }

  @override
  Future<void> sendBytes(String runtimeId, Uint8List bytes) async {
    await handle(
      MethodCall('sendBytes', {'runtimeId': runtimeId, 'bytes': bytes}),
    );
  }
}
