// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

// Native console and death callbacks carry UTF-8 bytes.

import 'dart:convert';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:rpc_dart/rpc_dart.dart' show RpcStatusException;
import 'package:rpc_dart_wasm/rpc_dart_wasm.dart';

import 'fake_wasm_host.dart';

/// The id the bridge asked for; the mock grants it, as native does.
var _runtimeId = '';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  late FakeWasmHost host;

  setUp(() {
    host = FakeWasmHost((call) async {
      if (call.method == 'loadRuntime') {
        _runtimeId = (call.arguments as Map)['runtimeId'] as String;
        return <Object?, Object?>{'runtimeId': _runtimeId};
      }
      return null;
    });
  });

  Future<RpcFlutterWasmBridge> load() =>
      RpcFlutterWasmBridge.load(wasmBytes: Uint8List(0), mjsCode: '');

  /// Sends [text] exactly as the plugins do: UTF-8, no other encoding.
  Future<void> pushAsNativeDoes(String channel, String text) async {
    final bytes = Uint8List.fromList(utf8.encode(text));
    await (channel == 'console' ? host.events.console : host.events.died)(
      _runtimeId,
      bytes,
    );
  }

  // WITNESS: non-ASCII console output arrived one mojibake character per byte.
  test('a console line survives non-ASCII text', () async {
    final bridge = await load();
    addTearDown(bridge.close);
    final lines = <String>[];
    final sub = bridge.console.listen(lines.add);
    addTearDown(sub.cancel);

    const sent = 'I:привет из гостя, für später, done \u{1F600}';
    await pushAsNativeDoes('console', sent);
    await Future<void>.delayed(const Duration(milliseconds: 20));

    expect(lines, [sent]);
    expect(
      lines.single.length,
      sent.length,
      reason:
          'a byte-per-character read arrives at the BYTE count, '
          '${utf8.encode(sent).length}, not the character count',
    );
  });

  // WITNESS: the death reason takes the same path, and it is what a developer
  // reads when the guest is gone.
  test('the death reason survives non-ASCII text', () async {
    final bridge = await load();
    addTearDown(bridge.close);
    Object? death;
    bridge.incoming.listen((_) {}, onError: (Object e) => death = e);

    await pushAsNativeDoes('died', 'гость упал: нет памяти');
    await Future<void>.delayed(const Duration(milliseconds: 20));

    expect(death, isA<RpcStatusException>());
    expect(death.toString(), contains('гость упал: нет памяти'));
  });

  // GUARD: ASCII is unchanged. This is what every other test in the suite
  // sends, so a decoder that broke it would be caught here rather than by a
  // puzzling failure elsewhere.
  test('GUARD: ASCII is unchanged', () async {
    final bridge = await load();
    addTearDown(bridge.close);
    final lines = <String>[];
    final sub = bridge.console.listen(lines.add);
    addTearDown(sub.cancel);

    await pushAsNativeDoes('console', 'I:hello from the guest\nW:careful');
    await Future<void>.delayed(const Duration(milliseconds: 20));

    expect(lines, ['I:hello from the guest', 'W:careful']);
  });

  // Decoding diagnostics must survive a truncated multi-byte sequence.
  test('GUARD: malformed bytes are substituted, not thrown', () async {
    final bridge = await load();
    addTearDown(bridge.close);
    final lines = <String>[];
    final sub = bridge.console.listen(lines.add);
    addTearDown(sub.cancel);

    // 'I:' then the first two bytes of a three-byte sequence, cut short.
    final truncated = Uint8List.fromList([0x49, 0x3A, 0xD0, 0xBF, 0xE3, 0x81]);
    await host.events.console(_runtimeId, truncated);
    await Future<void>.delayed(const Duration(milliseconds: 20));

    expect(lines, hasLength(1));
    expect(lines.single, startsWith('I:п'));
    expect(lines.single, contains('\u{FFFD}'));
  });
}
