// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:rpc_dart/rpc_dart.dart';
import 'package:rpc_dart_stdio/rpc_dart_stdio.dart';
import 'package:rpc_dart_socket/rpc_dart_socket.dart';
import 'package:rpc_dart_websocket/io.dart';
import 'package:rpc_dart_websocket/rpc_dart_websocket.dart';
import 'package:test/test.dart';

import '../../packages/test/rpc_dart_conformance/test/support/calls.dart';
import '../../packages/test/rpc_dart_conformance/test/support/contract.dart';

final class _DetailsResponder extends RpcResponderContract {
  _DetailsResponder() : super('Parity');
  @override
  void setup() {
    addUnaryMethod<Doc, Doc>(
      methodName: 'Fail',
      requestCodec: docCodec,
      responseCodec: docCodec,
      handler: (request, {context}) async => throw RpcStatusException(
        RpcStatus.resourceExhausted,
        'Try again',
        details: [RpcRetryInfo(const Duration(milliseconds: 250))],
      ),
    );
  }
}

void main() {
  final peer = File(
    Platform.environment['RPC_DART_RUST_PEER'] ??
        'rust/target/debug/examples/conformance_peer',
  ).absolute.path;

  test(
    'Rust matches Dart CBOR bytes, span JSON, policy, timeout and metrics',
    () async {
      final time = DateTime.utc(2024);
      final event = LogEvent(
        scope: 'peer',
        level: RpcLogLevel.warning,
        message: 'queued',
        error: 'busy',
        tag: 'probe',
        timestamp: time,
      );
      final span = LogSpan(
        spanId: '0123456789abcdef',
        scope: 'peer',
        name: 'check',
        startTime: time,
        endTime: time.add(const Duration(milliseconds: 14)),
        status: LogSpanStatus.ok,
        events: [event],
      );
      const policy = RpcSecurityPolicy(
        flowControlWindowBytes: null,
        maxConcurrentHandlers: 3,
      );
      final corpus = <Uint8List>[
        for (final value in <Object?>[
          null,
          true,
          false,
          0,
          23,
          24,
          255,
          256,
          65535,
          65536,
          4294967296,
          -24,
          -25,
          -257,
          -4294967297,
          -9007199254740991,
          9007199254740991,
          -0.0,
          1.0e-300,
          1.0e300,
          double.infinity,
          double.negativeInfinity,
          double.nan,
          '',
          'Привет',
          Uint8List.fromList([0, 128, 255]),
          [null, 1, 'a', 1.25],
          {'z': 1, 'ä': 2, 'a': 3, '\uE000': [], '\u{10000}': {}},
        ])
          RpcCborCodec.encodeUnsafe(value),
        Uint8List.fromList([0x9f, 0x01, 0x02, 0xff]),
        Uint8List.fromList([0xf9, 0x3c, 0x00]),
        Uint8List.fromList([0xc1, 0xf7]),
      ];
      final fixture = {
        'cbor': corpus,
        'record': span.toJson(),
        'policy': policy.toMap(),
        'timeout': '1500u',
        'callerMetrics': const RpcCallerEndpointMetrics(
          isActive: true,
          interceptorCount: 0,
          transportClosed: false,
          transportType: 'RpcChannelTransport',
          pendingRequests: 0,
          trackedMethods: 0,
          activeMethodKeys: [],
        ).toJson(),
      };
      final child = await Process.start(peer, ['fixtures']);
      addTearDown(child.kill);
      final output = child.stdout.transform(utf8.decoder).join();
      final diagnostics = child.stderr.transform(utf8.decoder).join();
      child.stdin.write(jsonEncode(fixture));
      await child.stdin.close();
      expect(await child.exitCode, 0, reason: await diagnostics);
      expect(jsonDecode(await output), {
        ...fixture,
        'cbor': [
          for (final bytes in corpus)
            RpcCborCodec.encodeUnsafe(RpcCborCodec.decodeUnsafe(bytes)),
        ],
      });
    },
  );

  for (final protocol in ['stdio', 'tcp', 'ws']) {
    test(
      '$protocol: Dart caller and native Rust responder share a multiplexed channel',
      () async {
        final child = await Process.start(peer, [
          'server',
          if (protocol != 'stdio') protocol,
        ]);
        final diagnostics = child.stderr.transform(utf8.decoder).join();
        addTearDown(child.kill);
        final port = protocol == 'stdio'
            ? 0
            : int.parse(
                await child.stdout
                    .transform(utf8.decoder)
                    .transform(const LineSplitter())
                    .first
                    .timeout(const Duration(seconds: 5)),
              );
        final IRpcTransport transport = switch (protocol) {
          'stdio' => RpcStdioCallerTransport.fromProcess(child),
          'ws' => await RpcWebSocketCallerTransport.connect(
            Uri.parse('ws://127.0.0.1:$port/rpc'),
          ),
          _ => await connectRpcSocket(
            RpcSocketAddress.tcp(InternetAddress.loopbackIPv4, port),
          ),
        };
        final endpoint = RpcCallerEndpoint(
          transport: transport,
          compressionEnabled: true,
        );
        try {
          final caller = ConformanceCaller(endpoint);
          expect((await endpoint.ping()).responderTimestamp, isNotNull);
          final health = await endpoint.unary(
            serviceName: 'grpc.health.v1.Health',
            methodName: 'Check',
            request: const GrpcHealthCheckRequest(),
            requestCodec: GrpcHealthCheckRequest.codec,
            responseCodec: GrpcHealthCheckResponse.codec,
          );
          expect(health.status, GrpcServingStatus.serving);
          expect(
            (await caller.cbor(
              CallShape.unary,
              Doc.request(id: 99, items: 700, reply: 900),
            )).single.items,
            900,
          );
          await expectLater(
            caller.cbor(
              CallShape.unary,
              Doc.request(id: 42, items: 1, reply: 1025),
            ),
            throwsA(
              isA<RpcStatusException>().having(
                (e) =>
                    (e.details.single as RpcBadRequest).violations.single.field,
                'violation',
                'reply',
              ),
            ),
          );
          await Future.wait([
            for (final shape in CallShape.values)
              for (var i = 1; i <= 8; i++)
                () async {
                  final id = 100 * shape.index + i;
                  final replies = await caller.cbor(
                    shape,
                    Doc.request(id: id, items: i, reply: i + 1),
                  );
                  expect(replies.single.id, id);
                  expect(replies.single.items, i + 1);
                }(),
          ]).timeout(const Duration(seconds: 10));
          final requests = StreamController<Doc>();
          final replies = StreamIterator(
            caller.callBidirectionalStream<Doc, Doc>(
              methodName: 'cborBidi',
              requests: requests.stream,
              requestCodec: docCodec,
              responseCodec: docCodec,
            ),
          );
          try {
            for (var i = 0; i < 96; i++) {
              requests.add(Doc.request(id: i, items: 0, reply: 1));
              expect(
                await replies.moveNext().timeout(const Duration(seconds: 3)),
                isTrue,
              );
              expect(replies.current.id, i);
            }
            await requests.close();
            expect(await replies.moveNext(), isFalse);
          } finally {
            await replies.cancel();
            if (!requests.isClosed) unawaited(requests.close());
          }
          await expectLater(
            caller.callClientStream<Doc, Doc>(
              methodName: 'cborClientStream',
              requests: const Stream.empty(),
              requestCodec: docCodec,
              responseCodec: docCodec,
            ),
            throwsA(
              isA<RpcStatusException>().having(
                (e) => e.statusCode,
                'status',
                RpcStatus.invalidArgument,
              ),
            ),
          );
        } finally {
          await endpoint.close();
          await transport.close();
          final code = await child.exitCode.timeout(
            const Duration(seconds: 5),
            onTimeout: () {
              child.kill();
              return -1;
            },
          );
          expect(code, 0, reason: await diagnostics);
        }
      },
    );

    test(
      '$protocol: native Rust caller uses the existing Dart conformance responder',
      () async {
        final health = GrpcHealthServiceStatus()
          ..setStatus('', GrpcServingStatus.serving);
        addTearDown(health.dispose);
        final contracts = [
          ConformanceResponder((_, _, _) {}),
          GrpcHealthCheckContract(health),
          _DetailsResponder(),
        ];
        final http = protocol == 'ws'
            ? await HttpServer.bind(InternetAddress.loopbackIPv4, 0)
            : null;
        Process? stdio;
        if (protocol == 'stdio') stdio = await Process.start(peer, ['client']);
        final IRpcServer server = switch (protocol) {
          'stdio' => RpcStdioServer.createWithContracts(
            contracts: contracts,
            input: stdio!.stdout,
            output: stdio.stdin,
          ),
          'ws' => RpcWebSocketServer(
            connections: rpcWebSocketConnections(
              http!,
              allowedOrigins: const {},
            ),
            mode: RpcResponderMode.contracts(contracts),
          ),
          _ => RpcSocketServer.createWithContracts(
            address: RpcSocketAddress.tcp(InternetAddress.loopbackIPv4, 0),
            contracts: contracts,
          ),
        };
        try {
          await server.start();
          final child =
              stdio ??
              await Process.start(peer, [
                'client',
                protocol,
                '${http?.port ?? (server as RpcSocketServer).port}',
              ]);
          addTearDown(child.kill);
          final diagnostics = child.stderr.transform(utf8.decoder).join();
          final code = await child.exitCode.timeout(
            const Duration(seconds: 15),
            onTimeout: () {
              child.kill();
              return -1;
            },
          );
          expect(code, 0, reason: await diagnostics);
        } finally {
          await server.stop();
          await stdio?.stdin.close();
          await http?.close(force: true);
        }
      },
    );
  }
}
