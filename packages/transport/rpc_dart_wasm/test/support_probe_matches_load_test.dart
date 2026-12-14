// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

// The Android probe and loader must agree on the required features.

import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:rpc_dart_wasm/rpc_dart_wasm.dart';

import 'fake_wasm_host.dart';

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
      final first = Completer<void>();
      var probes = 0;
      FakeWasmHost((_) async {
        probes++;
        await first.future;
        return {'jsEngineAvailable': true};
      });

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
        'messagePortsSupported': true,
      }).canRunDartWasm,
      isFalse,
    );
  });

  test('no named data in the sandbox: cannot run', () {
    expect(
      _info({'wasmCompilationSupported': true, 'namedDataSupported': false})
          .canRunDartWasm,
      isFalse,
    );
  });

  test('Android without message ports uses the evaluation bridge', () {
    expect(
      _info({
        'wasmCompilationSupported': true,
        'namedDataSupported': true,
        'messagePortsSupported': false,
      }).canRunDartWasm,
      isTrue,
    );
  });

  test('GUARD: all features supported (Android) can run', () {
    expect(
      _info({
        'wasmCompilationSupported': true,
        'namedDataSupported': true,
        'messagePortsSupported': true,
      }).canRunDartWasm,
      isTrue,
    );
  });

  test('GUARD: neither reported (iOS) can run', () {
    expect(_info(const {}).canRunDartWasm, isTrue);
  });
}
