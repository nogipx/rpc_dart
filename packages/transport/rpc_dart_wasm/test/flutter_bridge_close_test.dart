// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:rpc_dart/rpc_dart.dart' show RpcStatus, RpcStatusException;
import 'package:rpc_dart_wasm/rpc_dart_wasm.dart';

import 'fake_wasm_host.dart';

/// The id the bridge asked for; the mock grants it, as native does.
var _runtimeId = '';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  late FakeWasmHost host;
  final closeRuntimeCalls = <String>[];

  setUp(() {
    closeRuntimeCalls.clear();

    host = FakeWasmHost((call) async {
      switch (call.method) {
        case 'loadRuntime':
          _runtimeId = (call.arguments as Map)['runtimeId'] as String;
          return <Object?, Object?>{'runtimeId': _runtimeId};
        case 'closeRuntime':
          closeRuntimeCalls.add((call.arguments as Map)['runtimeId'] as String);
          return null;
        default:
          return null;
      }
    });
  });

  Future<RpcFlutterWasmBridge> load() =>
      RpcFlutterWasmBridge.load(wasmBytes: Uint8List(0), mjsCode: '');

  /// Delivers a console event from the registered runtime.
  Future<void> pushConsole(String text) async {
    final bytes = Uint8List.fromList(text.codeUnits);
    await host.events.console(_runtimeId, bytes);
  }

  test('a stalled send bounds the queue and close releases waiters', () async {
    final receipt = Completer<void>();
    final sent = <Uint8List>[];
    FakeWasmHost((call) async {
      final args = call.arguments as Map;
      if (call.method == 'loadRuntime') return {'runtimeId': args['runtimeId']};
      if (call.method == 'sendBytes') {
        sent.add(args['bytes'] as Uint8List);
        await receipt.future;
      }
      return null;
    });
    final bridge = await load();
    final data = Uint8List.fromList([9, 1, 2, 9]);
    await bridge.send(Uint8List.sublistView(data, 1, 3));
    var released = false;
    final waiting = bridge
        .send(Uint8List(1024 * 1024 + 1))
        .then((_) => released = true);
    await pumpEventQueue();
    expect(released, isFalse);
    expect(sent.single, [1, 2]);
    await bridge.close();
    await waiting.timeout(const Duration(seconds: 1));
    receipt.complete();
    await pumpEventQueue();
    expect(sent, hasLength(1));
  });

  test(
    'a failed native send reports death and unregisters the runtime',
    () async {
      FakeWasmHost((call) async {
        final args = call.arguments as Map;
        if (call.method == 'loadRuntime') {
          return {'runtimeId': args['runtimeId']};
        }
        if (call.method == 'sendBytes') throw StateError('detached');
        return null;
      });
      final bridge = await load();
      final done = expectLater(
        bridge.incoming,
        emitsInOrder([
          emitsError(
            isA<RpcStatusException>().having(
              (e) => e.message,
              'message',
              contains('detached'),
            ),
          ),
          emitsDone,
        ]),
      );
      await bridge.send(Uint8List(1));
      await done;
      expect(bridge.isDead, isTrue);
      expect(hasRuntime(bridge.runtimeId), isFalse);
      await bridge.close();
    },
  );

  test('callbacks during boot route to the right runtime', () async {
    late FakeWasmHost native;
    var count = 0;
    native = FakeWasmHost((call) async {
      if (call.method != 'loadRuntime') return null;
      final id = (call.arguments as Map)['runtimeId'] as String;
      await native.events.incoming(id, Uint8List.fromList([++count]));
      return {'runtimeId': id};
    });
    final first = await load();
    final second = await load();
    await first.close();
    await native.events.incoming(first.runtimeId, Uint8List(1));
    await native.events.incoming(second.runtimeId, Uint8List.fromList([3]));
    await second.close();
    expect(await first.incoming.toList(), [
      [1],
    ]);
    expect(await second.incoming.toList(), [
      [2],
      [3],
    ]);
  });

  group('close()', () {
    // WITNESS: the console stream never completed.
    test('completes the console stream', () async {
      final bridge = await load();
      final consoleDone = bridge.console.drain<void>();

      await bridge.close();

      await expectLater(
        consoleDone.timeout(const Duration(seconds: 2)),
        completes,
        reason:
            'console never closed, so anything awaiting it -- drain(), '
            'asFuture() -- waits forever after the bridge is gone',
      );
    });

    test('removes the runtime from the event receiver', () async {
      final bridge = await load();
      expect(hasRuntime(_runtimeId), isTrue);
      await bridge.close();
      expect(hasRuntime(_runtimeId), isFalse);
      await pushConsole('I:after-close');
    });

    test('still tells native to close the runtime', () async {
      final bridge = await load();
      await bridge.close();

      expect(closeRuntimeCalls, [_runtimeId]);
    });

    test('is idempotent', () async {
      final bridge = await load();
      await bridge.close();
      await bridge.close();

      expect(closeRuntimeCalls, [_runtimeId]);
      expect(bridge.isClosed, isTrue);
    });
  });

  /// Native reporting the runtime gone, as iOS's
  /// webViewWebContentProcessDidTerminate and Android's driver loop now do.
  Future<void> pushDeath(String reason) async {
    final bytes = Uint8List.fromList(reason.codeUnits);
    await host.events.died(_runtimeId, bytes);
  }

  group('runtime death', () {
    test('fails incoming with UNAVAILABLE', () async {
      final bridge = await load();
      final error = Completer<Object>();
      final sub = bridge.incoming.listen(
        (_) {},
        onError: (Object e) {
          if (!error.isCompleted) error.complete(e);
        },
      );
      addTearDown(sub.cancel);

      await pushDeath('content_process_terminated');

      final e = await error.future.timeout(const Duration(seconds: 2));
      expect(e, isA<RpcStatusException>());
      expect((e as RpcStatusException).statusCode, RpcStatus.unavailable);
      expect(e.message, contains('content_process_terminated'));
    });

    // WITNESS: `incoming` stayed open, so a consumer never saw the end either.
    test('ends the incoming stream', () async {
      final bridge = await load();
      final done = Completer<void>();
      final sub = bridge.incoming.listen(
        (_) {},
        onError: (Object _) {},
        onDone: () {
          if (!done.isCompleted) done.complete();
        },
      );
      addTearDown(sub.cancel);

      await pushDeath('sandbox_killed');

      await expectLater(
        done.future.timeout(const Duration(seconds: 2)),
        completes,
      );
    });

    test('reports itself closed', () async {
      final bridge = await load();
      expect(bridge.isClosed, isFalse);

      await pushDeath('sandbox_killed');

      expect(bridge.isClosed, isTrue);
      expect(bridge.isDead, isTrue);
    });

    test('a death releases the native runtime, once, close() or not', () async {
      // The sandbox is gone but the plugin still holds its slot -- on iOS the
      // web view and its process -- so the death itself releases it, without
      // waiting for an application that may never call close().
      final bridge = await load();
      await pushDeath('sandbox_killed');
      await Future<void>.delayed(Duration.zero);

      expect(closeRuntimeCalls, [_runtimeId]);

      await bridge.close();

      expect(closeRuntimeCalls, [_runtimeId]);
    });

    test('GUARD: an ordinary close does not look like a death', () async {
      final bridge = await load();
      await bridge.close();

      expect(bridge.isDead, isFalse);
    });
  });

  group('before close the bridge still works', () {
    // GUARDS: pass on both sides -- clearing handlers must not break the live
    // path.
    test('console lines are delivered', () async {
      final bridge = await load();
      final seen = <String>[];
      final sub = bridge.console.listen(seen.add);

      await pushConsole('I:hello\nW:careful');
      await Future<void>.delayed(const Duration(milliseconds: 50));

      expect(seen, ['I:hello', 'W:careful']);

      await sub.cancel();
      await bridge.close();
    });

    test('incoming bytes are delivered', () async {
      final bridge = await load();
      final seen = <Uint8List>[];
      final sub = bridge.incoming.listen(seen.add);

      final payload = Uint8List.fromList([1, 2, 3]);
      await host.events.incoming(_runtimeId, payload);
      await Future<void>.delayed(const Duration(milliseconds: 50));

      expect(seen, hasLength(1));
      expect(seen.single, payload);

      await sub.cancel();
      await bridge.close();
    });
  });
}
