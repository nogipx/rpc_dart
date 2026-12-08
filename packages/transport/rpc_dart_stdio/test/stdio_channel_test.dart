// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

import 'dart:io';
import 'dart:typed_data';

import 'package:rpc_dart_stdio/rpc_dart_stdio.dart';
import 'package:test/test.dart';

void main() {
  test(
    'concurrent sends flush in order before an owned output closes',
    () async {
      final dir = await Directory.systemTemp.createTemp('rpc_stdio_writes_');
      final file = File('${dir.path}/frames');
      final channel = RpcStdioChannel(
        input: const Stream.empty(),
        output: file.openWrite(),
        closeOutput: true,
      );
      final incomingDone = channel.incoming.drain<void>();
      try {
        await Future.wait([
          for (var i = 0; i < 32; i++) channel.send(Uint8List.fromList([i])),
          channel.close(),
        ]);
        await incomingDone;
        expect(await file.readAsBytes(), List.generate(32, (i) => i));
      } finally {
        await channel.close();
        await dir.delete(recursive: true);
      }
    },
  );

  test('moves binary bytes through a child process', () async {
    final process = await Process.start(Platform.resolvedExecutable, [
      'test/support/echo.dart',
    ]);
    final channel = RpcStdioChannel(
      input: process.stdout,
      output: process.stdin,
    );
    final received = channel.incoming.first;
    final bytes = Uint8List.fromList([0, 10, 255, 1]);
    await channel.send(bytes);
    expect(await received.timeout(const Duration(seconds: 3)), bytes);
    await channel.close();
    await process.stdin.close();
    expect(await process.exitCode.timeout(const Duration(seconds: 3)), 0);
  });
}
