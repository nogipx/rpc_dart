// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

import 'package:pigeon/pigeon.dart';

@ConfigurePigeon(
  PigeonOptions(
    appDirectory: 'example',
    dartOut: 'lib/src/wasm.g.dart',
    kotlinOut: 'android/src/main/kotlin/dev/nogipx/rpc_dart_wasm/Wasm.g.kt',
    kotlinOptions: KotlinOptions(
      package: 'dev.nogipx.rpc_dart_wasm',
      useJni: true,
    ),
    swiftOut: 'macos/rpc_dart_wasm/Sources/rpc_dart_wasm/Wasm.g.swift',
    swiftOptions: SwiftOptions(
      appDirectory: '.',
      useFfi: true,
      ffiModuleName: 'rpc_dart_wasm',
    ),
  ),
)
@HostApi()
abstract class WasmHost {
  @asyncCallback
  Map<String, Object?> checkSupport();

  @asyncCallback
  Map<String, Object?> loadRuntime(
    String runtimeId,
    Uint8List wasm,
    String mjs,
    String jsBootPrefix,
  );

  @asyncCallback
  Map<String, Object?> loadJsRuntime(
    String runtimeId,
    String code,
    List<Map<String, String>> scripts,
    String jsBootPrefix,
  );

  void closeRuntime(String runtimeId);

  @asyncCallback
  void sendBytes(String runtimeId, Uint8List bytes);
}

@FlutterApi()
abstract class WasmEvents {
  @async
  void incoming(String runtimeId, Uint8List bytes);
  @async
  void console(String runtimeId, Uint8List bytes);
  @async
  void died(String runtimeId, Uint8List bytes);
}
