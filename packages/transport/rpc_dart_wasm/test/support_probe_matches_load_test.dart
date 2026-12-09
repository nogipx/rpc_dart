// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

// `canRunDartWasm` says no wherever `load()` would refuse. The Android plugin's
// loadRuntime refuses a sandbox without WASM compilation or without
// provide/consume array buffers, and reports both in `checkSupport`; iOS
// reports neither, and needs neither.

import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:rpc_dart_wasm/rpc_dart_wasm.dart';

RpcWasmSupportInfo _info(Map<String, Object?> details) => RpcWasmSupportInfo(
  jsEngineAvailable: true,
  webAssemblyAvailable: true,
  wasmGcSupported: true,
  details: details,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  test(
    'concurrent callers share one probe and a later call probes again',
    () async {
      final channel = const MethodChannel('rpc_dart_wasm');
      final messenger =
          TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
      final first = Completer<void>();
      var probes = 0;
      messenger.setMockMethodCallHandler(channel, (_) async {
        probes++;
        await first.future;
        return {'jsEngineAvailable': true};
      });
      addTearDown(() => messenger.setMockMethodCallHandler(channel, null));
      final responses = Future.wait([
        RpcFlutterWasmBridge.checkSupport(),
        RpcFlutterWasmBridge.checkSupport(),
      ]);
      first.complete();
      expect((await responses).every((s) => s.jsEngineAvailable), isTrue);
      expect(probes, 1);
      await RpcFlutterWasmBridge.checkSupport();
      expect(probes, 2);
    },
  );

  test('no WASM compilation in the sandbox: cannot run', () {
    expect(
      _info({
        'wasmCompilationSupported': false,
        'namedDataSupported': true,
      }).canRunDartWasm,
      isFalse,
    );
  });

  test('no named data in the sandbox: cannot run', () {
    expect(
      _info({
        'wasmCompilationSupported': true,
        'namedDataSupported': false,
      }).canRunDartWasm,
      isFalse,
    );
  });

  test('GUARD: both supported (Android) can run', () {
    expect(
      _info({
        'wasmCompilationSupported': true,
        'namedDataSupported': true,
      }).canRunDartWasm,
      isTrue,
    );
  });

  test('GUARD: neither reported (iOS) can run', () {
    expect(_info(const {}).canRunDartWasm, isTrue);
  });
}
