// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
import 'dart:convert';
import 'dart:io';

import 'package:rpc_dart/rpc_dart.dart';
import 'package:rpc_dart_websocket/io.dart';
import 'package:rpc_dart_websocket/rpc_dart_websocket.dart';
import 'package:test/test.dart';

void main() {
  test('compiled Rust WebSocket guest calls the Dart health service', () async {
    final http = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
    final service = 'guest.${http.port}';
    final status = GrpcHealthServiceStatus()
      ..setStatus(service, GrpcServingStatus.serving);
    final server = RpcWebSocketServer.createWithContracts(
      connections: rpcWebSocketConnections(http, allowedOrigins: const {}),
      contracts: [GrpcHealthCheckContract(status)],
    );
    try {
      await server.start();
      final bindings = File('rust/target/websocket-guest/websocket_guest.js');
      final child = await Process.start('node', [
        '-e',
        '''
        const [bindings, url, service] = process.argv.slice(1);
        require(bindings).health_check(url, service)
          .then(result => console.log(result))
          .catch(error => { console.error(error); process.exitCode = 1; });
        ''',
        bindings.absolute.path,
        'ws://127.0.0.1:${http.port}/rpc',
        service,
      ]);
      addTearDown(child.kill);
      final reply = child.stdout.transform(utf8.decoder).join();
      final diagnostics = child.stderr.transform(utf8.decoder).join();
      final code = await child.exitCode.timeout(
        const Duration(seconds: 15),
        onTimeout: () {
          child.kill();
          return -1;
        },
      );
      expect(code, 0, reason: await diagnostics);
      expect((await reply).trim(), '1');
    } finally {
      await server.stop();
      await http.close(force: true);
      status.dispose();
    }
  });
}
