// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

import Flutter
import WebKit

public class RpcDartWasmPlugin: NSObject, FlutterPlugin {
    private var channel: FlutterMethodChannel?
    private var messenger: FlutterBinaryMessenger?
    private var runtimes: [String: WasmRuntime] = [:]
    private let container = RuntimeContainer()
    /// One web view per probe in flight. A single slot let concurrent probes
    /// replace and release each other's view mid-evaluation, and every one of
    /// them answered "no WebAssembly".
    private var checkSupportWebViews: [ObjectIdentifier: WKWebView] = [:]

    public static func register(with registrar: FlutterPluginRegistrar) {
        let channel = FlutterMethodChannel(
            name: "rpc_dart_wasm",
            binaryMessenger: registrar.messenger()
        )
        let instance = RpcDartWasmPlugin()
        instance.channel = channel
        instance.messenger = registrar.messenger()
        registrar.publish(instance)
        registrar.addMethodCallDelegate(instance, channel: channel)
    }

    public func detachFromEngine(for registrar: FlutterPluginRegistrar) {
        for id in Array(runtimes.keys) { closeRuntime(runtimeId: id) }
    }

    public func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
        switch call.method {
        case "checkSupport":
            checkSupport(result: result)
        case "loadRuntime":
            let args = call.arguments as? [String: Any]
            let wasmData = (args?["wasm"] as? FlutterStandardTypedData)?.data
            let mjsCode = args?["mjs"] as? String
            let prefix = args?["jsBootPrefix"] as? String ?? ""
            let requestedId = args?["runtimeId"] as? String
            loadRuntime(wasmBytes: wasmData, mjsCode: mjsCode, jsBootPrefix: prefix, requestedId: requestedId, result: result)
        case "closeRuntime":
            let args = call.arguments as? [String: Any]
            closeRuntime(runtimeId: args?["runtimeId"] as? String ?? "")
            result(nil)
        default:
            result(FlutterMethodNotImplemented)
        }
    }

    // MARK: - Check support

    private func checkSupport(result: @escaping FlutterResult) {
        let webView = WKWebView(frame: .zero)
        let probeId = ObjectIdentifier(webView)
        checkSupportWebViews[probeId] = webView
        webView.evaluateJavaScript("""
            (function() {
              var r = {};
              r.jsEngineAvailable = true;
              r.hasWebAssembly = (typeof WebAssembly !== 'undefined');
              if (r.hasWebAssembly) {
                try {
                  var bytes = new Uint8Array([
                    0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00,
                    0x01, 0x05, 0x01, 0x5F, 0x01, 0x7F, 0x01
                  ]);
                  r.wasmGC = WebAssembly.validate(bytes) ? 'GC_SUPPORTED' : 'GC_NOT_VALIDATED';
                } catch(e) { r.wasmGC = 'GC_ERROR: ' + e; }
              }
              return JSON.stringify(r);
            })()
        """) { [weak self] value, error in
            self?.checkSupportWebViews[probeId] = nil
            if let json = value as? String,
               let data = json.data(using: .utf8),
               let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                result(dict)
            } else {
                result([
                    "jsEngineAvailable": true,
                    "hasWebAssembly": false,
                    "error": error?.localizedDescription ?? "unknown"
                ] as [String: Any])
            }
        }
    }

    // MARK: - Load runtime

    private func loadRuntime(
        wasmBytes: Data?,
        mjsCode: String?,
        jsBootPrefix: String,
        requestedId: String?,
        result: @escaping FlutterResult
    ) {
        guard let wasmBytes = wasmBytes, let mjsCode = mjsCode else {
            result(["error": "Missing wasm or mjs data"])
            return
        }
        guard let messenger = self.messenger else {
            result(["error": "No binary messenger"])
            return
        }

        // Checked BEFORE anything is allocated: the web view, its handlers and
        // the byte channel would all have to be torn down again, and the answer
        // does not depend on any of them.
        let plainJs = stripModuleSyntax(mjsCode)
        if let leftover = unstrippedModuleSyntax(plainJs) {
            result([
                "runtimeId": nil,
                "error": "The dart2wasm glue uses module syntax this plugin "
                    + "does not strip, so it cannot run as a classic script: "
                    + "\"\(leftover)\". The strip handles `export async function`, "
                    + "`export const`, `export function` and `export class`; "
                    + "a newer Dart SDK emitting another form needs "
                    + "stripModuleSyntax updated.",
            ] as [String: Any?])
            return
        }

        // Dart chooses the id so it can install its channel handlers BEFORE
        // the guest boots: what the guest sends during invokeMain is pushed
        // before this call returns, and Flutter buffers one message per
        // channel with no handler -- so of three boot frames Dart got the last.
        let runtimeId = (requestedId?.isEmpty == false && runtimes[requestedId!] == nil)
            ? requestedId!
            : UUID().uuidString
        let runtime = WasmRuntime(
            runtimeId: runtimeId,
            container: container,
            messenger: messenger,
            rxChannel: runtimeRxChannel(runtimeId),
            wasmBytes: wasmBytes
        )
        runtimes[runtimeId] = runtime
        registerByteChannel(runtimeId: runtimeId)

        // Both are spliced into an inline <script>, which the HTML parser ends
        // at the first `</script` it meets, in a string or not. `<\/script` is
        // the same text to JavaScript, which only ever allows it inside a
        // string, a regex or a comment.
        let prefixInline = jsBootPrefix.replacingOccurrences(of: "</script", with: "<\\/script")
        let glueInline = plainJs.replacingOccurrences(of: "</script", with: "<\\/script")

        let bootHtml = """
        <!DOCTYPE html><html><head><meta charset="utf-8"></head><body>
        <script>
        // Boot is reported OUT OF BAND on iOS -- the guest's glue code is
        // injected at top level, and a throw there aborts its <script> tag
        // before the guarded IIFE below ever runs. Nothing then posts to
        // rpcBoot and the 30 s watchdog is the only thing left: measured
        // 30051 ms on an iOS 18.6 simulator for a module whose glue throws.
        // Android cannot have this -- evaluateJavaScriptAsync rejects on any
        // throw, top level included -- so the same failure is instant there.
        //
        // In its OWN tag on purpose: a SyntaxError in the glue kills the whole
        // tag it is in, taking this handler with it if they were together.
        //
        // The timer capture below is here for a DIFFERENT reason, and it is
        // load-bearing. The next tag DECLARES `function setTimeout` and the
        // rest as wrappers over these, and a function declaration is hoisted
        // to the top of its script -- so the same lines written there would
        // capture the wrappers, not the platform, and every timer would call
        // itself until the stack blew.
        var _nativeSetTimeout = setTimeout;
        var _nativeClearTimeout = clearTimeout;
        var _nativeSetInterval = setInterval;
        var _nativeClearInterval = clearInterval;
        var _rpcBootReported = false;
        function _rpcReportBoot(msg) {
          if (_rpcBootReported) return;
          _rpcBootReported = true;
          window.webkit.messageHandlers.rpcBoot.postMessage(msg);
        }
        // Before boot this is the only thing that reports a top-level throw.
        // AFTER boot nothing is waiting on rpcBoot, so the same error has to go
        // somewhere the host can see -- and `return true` suppresses the
        // platform's own reporting, so without the console hop it vanished
        // entirely, swallowed by the hook added to surface it.
        function _rpcOnFailure(text) {
          if (_rpcBootReported) {
            try { console.error('uncaught: ' + text); } catch (e) {}
            return;
          }
          _rpcReportBoot('error:' + text);
        }
        window.onerror = function(message, source, lineno, colno, error) {
          _rpcOnFailure(message + (error && error.stack ? '\\n' + error.stack : ''));
          return true;
        };
        // A Dart guest's unawaited failing Future arrives HERE, not in onerror:
        // a rejected promise is not an error event. Same hole, same answer.
        window.onunhandledrejection = function(event) {
          // String(r) AND the stack: WebKit's Error.stack is the call stack
          // only, with no message in it, so using the stack alone loses what
          // actually went wrong.
          var r = event ? event.reason : null;
          _rpcOnFailure('unhandled rejection: ' + String(r) +
            (r && r.stack ? '\\n' + r.stack : ''));
          if (event && event.preventDefault) event.preventDefault();
        };
        </script>
        <script>
        // WebKit's own queueMicrotask is left in place. A queue of our own,
        // drained only on a timer tick or an inbound frame, held every Dart
        // continuation a native promise resumed: WebKit runs that resumption,
        // and nothing drained what it scheduled until the next tick -- on an
        // idle runtime, never.
        function _flushMicrotasks() {
          // Every timer and every inbound frame ends here, so a receiver the
          // guest installed in either gets the frames held for it.
          _rpcWasmDeliverEarly();
        }
        var _origConsole = typeof console !== 'undefined' ? console : {};
        console = {
          log: function() { var m = Array.prototype.join.call(arguments, ' '); window.webkit.messageHandlers.rpcConsole.postMessage({level: 'info', message: m}); },
          warn: function() { var m = Array.prototype.join.call(arguments, ' '); window.webkit.messageHandlers.rpcConsole.postMessage({level: 'warn', message: m}); },
          error: function() { var m = Array.prototype.join.call(arguments, ' '); window.webkit.messageHandlers.rpcConsole.postMessage({level: 'error', message: m}); },
          info: function() { var m = Array.prototype.join.call(arguments, ' '); window.webkit.messageHandlers.rpcConsole.postMessage({level: 'info', message: m}); },
          debug: function() { var m = Array.prototype.join.call(arguments, ' '); window.webkit.messageHandlers.rpcConsole.postMessage({level: 'debug', message: m}); }
        };
        // WebKit's own timers, which already fire in deadline order with the
        // microtasks of one run before the next. Wrapped only to log a throw
        // and to hand over frames held for a receiver the callback installed.
        function _rpcTimerCallback(fn, args) {
          return function() {
            try { fn.apply(null, args); } catch(e) { console.error(e); }
            _flushMicrotasks();
          };
        }
        function setTimeout(fn, ms) {
          var args = Array.prototype.slice.call(arguments, 2);
          return _nativeSetTimeout(_rpcTimerCallback(fn, args), ms);
        }
        function setInterval(fn, ms) {
          var args = Array.prototype.slice.call(arguments, 2);
          return _nativeSetInterval(_rpcTimerCallback(fn, args), ms);
        }
        function clearTimeout(id) { _nativeClearTimeout(id); }
        function clearInterval(id) { _nativeClearInterval(id); }
        function _rpcWasmSendBytes(bytes) {
          fetch('\(runtime.byteURL)/send', {method: 'POST', body: bytes});
        }
        var _recvRunning = false;
        // Frames that arrive before the guest has installed its receiver -- it
        // may await before RpcWasm.run -- are held, not dropped: the first is
        // usually the host's flow-control window grant.
        var _rpcWasmEarly = [];
        function _rpcWasmReceiver() {
          if (typeof rpcWasmReceiveBytes === 'function') return rpcWasmReceiveBytes;
          if (typeof globalThis.rpcWasmReceiveBytes === 'function') return globalThis.rpcWasmReceiveBytes;
          return null;
        }
        function _rpcWasmDeliverEarly() {
          if (_rpcWasmEarly.length === 0) return;
          var f = _rpcWasmReceiver();
          if (!f) return;
          var held = _rpcWasmEarly;
          _rpcWasmEarly = [];
          for (var i = 0; i < held.length; i++) f(held[i]);
        }
        function _rpcWasmReceiveBytes(bytes) {
          if (_rpcWasmReceiver()) {
            _rpcWasmDeliverEarly();
            _rpcWasmReceiver()(bytes);
          } else {
            _rpcWasmEarly.push(bytes);
          }
          _flushMicrotasks();
        }
        function _startRecvLoop() {
          if (_recvRunning) return;
          _recvRunning = true;
          (function poll() {
            fetch('\(runtime.byteURL)/recv').then(function(r) {
              // stop() answers 499; that is the end of the loop, not a frame.
              if (!r.ok) throw new Error('recv ' + r.status);
              return r.arrayBuffer();
            }).then(function(buf) {
              _rpcWasmReceiveBytes(new Uint8Array(buf));
              poll();
            }).catch(function(e) {
              _recvRunning = false;
            });
          })();
        }
        \(prefixInline)
        \(glueInline)
        (async function() {
          try {
            var resp = await fetch('\(runtime.byteURL)/module.wasm');
            var compiled;
            if (typeof compileStreaming === 'function') {
              compiled = await compileStreaming(resp);
            } else {
              var wasmBytes = new Uint8Array(await resp.arrayBuffer());
              compiled = await compile(wasmBytes);
            }
            var app = await compiled.instantiate({});
            _startRecvLoop();
            app.invokeMain();
            _flushMicrotasks();
            _rpcReportBoot('ok');
          } catch(e) {
            _rpcReportBoot('error:' + e + (e && e.stack ? '\\n' + e.stack : ''));
          }
        })();
        </script></body></html>
        """

        runtime.boot(html: bootHtml) { [weak self] bootResult in
            if let error = bootResult {
                self?.messenger?.setMessageHandlerOnChannel(self?.runtimeTxChannel(runtimeId) ?? "", binaryMessageHandler: nil)
                self?.runtimes.removeValue(forKey: runtimeId)?.close()
                result(["runtimeId": nil, "error": error] as [String: Any?])
            } else {
                NSLog("[RpcDartWasm] Runtime %@ booted on WKWebView", runtimeId)
                result(["runtimeId": runtimeId, "error": nil] as [String: Any?])
            }
        }
    }

    // MARK: - Close / byte channels

    private func closeRuntime(runtimeId: String) {
        messenger?.setMessageHandlerOnChannel(runtimeTxChannel(runtimeId), binaryMessageHandler: nil)
        runtimes.removeValue(forKey: runtimeId)?.close()
    }

    private func registerByteChannel(runtimeId: String) {
        messenger?.setMessageHandlerOnChannel(runtimeTxChannel(runtimeId), binaryMessageHandler: { [weak self] message, reply in
            guard let self = self, let bytes = message else {
                reply(nil)
                return
            }
            self.receiveRuntimeBytes(runtimeId: runtimeId, bytes: bytes) {
                reply(nil)
            }
        })
    }

    /// Queues [bytes] for the guest; [onRoom] answers the host's send, held
    /// while the queue is over its limit so the host stops sending.
    private func receiveRuntimeBytes(runtimeId: String, bytes: Data, onRoom: @escaping () -> Void) {
        guard let runtime = runtimes[runtimeId] else {
            onRoom()
            return
        }
        runtime.enqueueForJS(bytes, onRoom: onRoom)
    }

    private func stripModuleSyntax(_ code: String) -> String {
        return code
            .replacingOccurrences(of: "export async function ", with: "async function ")
            .replacingOccurrences(of: "export const ", with: "const ")
            .replacingOccurrences(of: "export function ", with: "function ")
            .replacingOccurrences(of: "export class ", with: "class ")
    }

    /// The first line of module syntax `stripModuleSyntax` did not handle, or
    /// nil when the glue is now a classic script.
    ///
    /// The strip is four literal prefixes pinned to what dart2wasm emits today.
    /// `export let`, `export default`, a trailing `export {a, b}` or any
    /// `import` would all survive it. On this platform that is worse than on
    /// Android: a SyntaxError kills the whole `<script>` tag, so the IIFE below
    /// never defines `compile` and the failure surfaces as the watchdog, 30 s
    /// later, blaming something else.
    ///
    /// LINE-ANCHORED, and that is the whole design. The words appear 19 times
    /// in the real glue and only 4 at statement position -- `dartInstance.exports`,
    /// `importObjectPromise` and a comment naming the `'import'` API are the
    /// rest -- so a `contains` check would refuse every working boot.
    ///
    /// Deliberately not NSRegularExpression: the same check runs in Kotlin, and
    /// a trimmed hasPrefix means the same thing in both languages, which no two
    /// regex engines guarantee.
    private func unstrippedModuleSyntax(_ code: String) -> String? {
        for line in code.split(separator: "\n", omittingEmptySubsequences: false) {
            let trimmed = line.drop(while: { $0 == " " || $0 == "\t" })
            if trimmed.hasPrefix("export ") || trimmed.hasPrefix("import ") {
                return trimmed.trimmingCharacters(in: .whitespaces)
            }
        }
        return nil
    }

    private func runtimeTxChannel(_ runtimeId: String) -> String {
        return "rpc_dart_wasm/\(runtimeId)/outgoing"
    }

    private func runtimeRxChannel(_ runtimeId: String) -> String {
        return "rpc_dart_wasm/\(runtimeId)/incoming"
    }
}

// MARK: - SchemeHandler (zero-copy byte transport + WASM serving)

private class SchemeHandler: NSObject, WKURLSchemeHandler {
    private var wasmBytes: Data?
    private var pendingRecvTask: WKURLSchemeTask?
    private var recvQueue: [Data] = []
    /// Bytes in [recvQueue].
    private var queuedBytes = 0
    /// Host sends answered only once the queue is back under its limit.
    ///
    /// The host's bridge sends one batch and waits for the answer before the
    /// next, so holding the answer is what bounds the queue: answered at once,
    /// a guest that stops polling lets the host fill this queue for as long as
    /// it keeps sending.
    private var heldReplies: [() -> Void] = []
    /// Queue size past which host sends are held.
    static let queueLimitBytes = 1024 * 1024
    /// The most one `/recv` answer batches from the queue.
    static let recvBatchBytes = 4 * 1024 * 1024
    /// And at most this many frames: the guest decodes a chunk in one go, and
    /// thousands of frames at once outrun its consumer and trip the per-stream
    /// cap of 1024 messages.
    static let recvBatchFrames = 64
    private var stopped = false
    var onSend: ((Data) -> Void)?

    init(wasmBytes: Data) {
        self.wasmBytes = wasmBytes
        super.init()
    }

    func enqueue(_ data: Data, onRoom: @escaping () -> Void) {
        if let task = pendingRecvTask {
            pendingRecvTask = nil
            respond(task: task, data: data)
            onRoom()
            return
        }
        recvQueue.append(data)
        queuedBytes += data.count
        if queuedBytes > Self.queueLimitBytes {
            heldReplies.append(onRoom)
        } else {
            onRoom()
        }
    }

    /// Answers the held host sends once the queue is back under its limit.
    private func releaseHeldReplies() {
        guard queuedBytes <= Self.queueLimitBytes, !heldReplies.isEmpty else { return }
        let held = heldReplies
        heldReplies.removeAll()
        held.forEach { $0() }
    }

    func stop() {
        stopped = true
        wasmBytes = nil
        if let task = pendingRecvTask {
            pendingRecvTask = nil
            let response = HTTPURLResponse(
                url: task.request.url!,
                statusCode: 499,
                httpVersion: nil,
                headerFields: nil
            )!
            task.didReceive(response)
            task.didFinish()
        }
        recvQueue.removeAll()
        queuedBytes = 0
        // Answered, not dropped: the host awaits each, and a close must not
        // leave its send pump waiting for good.
        let held = heldReplies
        heldReplies.removeAll()
        held.forEach { $0() }
    }

    func webView(_ webView: WKWebView, start urlSchemeTask: WKURLSchemeTask) {
        guard !stopped else {
            urlSchemeTask.didFailWithError(NSError(domain: "rpc-wasm", code: -1))
            return
        }

        let path = urlSchemeTask.request.url?.lastPathComponent ?? ""

        if path == "module.wasm" {
            guard let wasm = wasmBytes else {
                urlSchemeTask.didFailWithError(NSError(domain: "rpc-wasm", code: -2))
                return
            }
            let response = HTTPURLResponse(
                url: urlSchemeTask.request.url!,
                statusCode: 200,
                httpVersion: nil,
                headerFields: [
                    "Content-Type": "application/wasm",
                    "Content-Length": "\(wasm.count)"
                ]
            )!
            urlSchemeTask.didReceive(response)
            urlSchemeTask.didReceive(wasm)
            urlSchemeTask.didFinish()
            self.wasmBytes = nil
            return
        }

        if path == "send" {
            let bodyData = readBody(from: urlSchemeTask.request)
            if !bodyData.isEmpty {
                onSend?(bodyData)
            }
            let response = HTTPURLResponse(
                url: urlSchemeTask.request.url!,
                statusCode: 204,
                httpVersion: nil,
                headerFields: nil
            )!
            urlSchemeTask.didReceive(response)
            urlSchemeTask.didFinish()
            return
        }

        if path == "recv" {
            if !recvQueue.isEmpty {
                // Everything queued, in one answer: one fetch per frame capped
                // host-to-guest at a few hundred frames a second. The bridge is
                // a byte stream -- the guest's multiplexer reassembles frames
                // across and within chunks -- so concatenating is safe. Bounded
                // in bytes and in frames, always taking at least one.
                var data = recvQueue.removeFirst()
                var frames = 1
                while let next = recvQueue.first,
                      frames < Self.recvBatchFrames,
                      data.count + next.count <= Self.recvBatchBytes {
                    data.append(recvQueue.removeFirst())
                    frames += 1
                }
                queuedBytes -= data.count
                respond(task: urlSchemeTask, data: data)
                releaseHeldReplies()
            } else {
                if let prev = pendingRecvTask {
                    prev.didFailWithError(NSError(domain: "rpc-wasm", code: -5,
                        userInfo: [NSLocalizedDescriptionKey: "superseded by new recv"]))
                }
                pendingRecvTask = urlSchemeTask
            }
            return
        }

        urlSchemeTask.didFailWithError(NSError(domain: "rpc-wasm", code: -3))
    }

    func webView(_ webView: WKWebView, stop urlSchemeTask: WKURLSchemeTask) {
        if pendingRecvTask === urlSchemeTask {
            pendingRecvTask = nil
        }
    }

    private func readBody(from request: URLRequest) -> Data {
        if let body = request.httpBody, !body.isEmpty {
            return body
        }
        guard let stream = request.httpBodyStream else { return Data() }
        stream.open()
        defer { stream.close() }
        var result = Data()
        let bufferSize = 16384
        var buffer = [UInt8](repeating: 0, count: bufferSize)
        while stream.hasBytesAvailable {
            let read = stream.read(&buffer, maxLength: bufferSize)
            if read > 0 {
                result.append(buffer, count: read)
            } else {
                break
            }
        }
        return result
    }

    private func respond(task: WKURLSchemeTask, data: Data) {
        let response = HTTPURLResponse(
            url: task.request.url!,
            statusCode: 200,
            httpVersion: nil,
            headerFields: [
                "Content-Type": "application/octet-stream",
                "Content-Length": "\(data.count)"
            ]
        )!
        task.didReceive(response)
        task.didReceive(data)
        task.didFinish()
    }
}

// MARK: - WebKit execution container

/// One view per Flutter engine. Every module generation has a fresh origin,
/// a one-shot document, and a private URL prefix for its binary channel.
private final class RuntimeContainer: NSObject, WKURLSchemeHandler, WKScriptMessageHandler, WKNavigationDelegate {
    private var guests: [String: WasmRuntime] = [:]
    private var view: WKWebView?
    private var ready = false

    func attach(_ guest: WasmRuntime) {
        guests[guest.origin] = guest
        if view == nil {
            let config = WKWebViewConfiguration()
            config.setURLSchemeHandler(self, forURLScheme: "rpc-wasm")
            for name in ["rpcBoot", "rpcConsole"] {
                config.userContentController.add(self, name: name)
            }
            let webView = WKWebView(frame: .zero, configuration: config)
            view = webView
            webView.navigationDelegate = self
            webView.loadHTMLString("<html><body></body></html>", baseURL: URL(string: "rpc-wasm://container/"))
        } else if ready {
            insert(guest)
        }
    }

    private func insert(_ guest: WasmRuntime) {
        view?.callAsyncJavaScript("""
            const f = document.createElement('iframe');
            f.id = origin;
            f.sandbox = 'allow-scripts allow-same-origin';
            f.src = 'rpc-wasm://' + origin + '/boot';
            document.body.appendChild(f);
            return true;
            """, arguments: ["origin": guest.origin], in: nil, in: .defaultClient) { [weak guest] result in
            if case .failure(let error) = result { guest?.lost(error.localizedDescription) }
        }
    }

    func detach(_ guest: WasmRuntime) {
        guard guests.removeValue(forKey: guest.origin) != nil else { return }
        if guests.isEmpty {
            releaseView()
        } else if ready {
            view?.callAsyncJavaScript("document.getElementById(origin)?.remove()",
                arguments: ["origin": guest.origin], in: nil, in: .defaultClient, completionHandler: nil)
        }
    }

    private func releaseView() {
        ready = false
        view?.navigationDelegate = nil
        view?.configuration.userContentController.removeAllScriptMessageHandlers()
        view?.stopLoading()
        view = nil
    }

    private func lost(_ webView: WKWebView, _ reason: String) {
        guard webView === view else { return }
        let affected = Array(guests.values)
        guests.removeAll()
        releaseView()
        for guest in affected { guest.lost(reason) }
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        guard webView === view, !ready else { return }
        ready = true
        for guest in guests.values { insert(guest) }
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        lost(webView, "navigation_failed: \(error.localizedDescription)")
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        lost(webView, "navigation_failed: \(error.localizedDescription)")
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        lost(webView, "content_process_terminated")
    }

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        let origin = message.frameInfo.securityOrigin
        guard !message.frameInfo.isMainFrame, origin.protocol == "rpc-wasm",
              let guest = guests[origin.host] else { return }
        guest.receive(message)
    }

    func webView(_ webView: WKWebView, start task: WKURLSchemeTask) {
        guard let url = task.request.url, let host = url.host, let guest = guests[host] else {
            task.didFailWithError(URLError(.resourceUnavailable))
            return
        }
        if url.path == "/boot", let html = guest.takeDocument() {
            let data = Data(html.utf8)
            task.didReceive(URLResponse(url: url, mimeType: "text/html", expectedContentLength: data.count, textEncodingName: "utf-8"))
            task.didReceive(data)
            task.didFinish()
        } else if url.deletingLastPathComponent().path == "/" + guest.channelKey {
            guest.schemeHandler.webView(webView, start: task)
        } else {
            task.didFailWithError(URLError(.resourceUnavailable))
        }
    }

    func webView(_ webView: WKWebView, stop task: WKURLSchemeTask) {
        guard let host = task.request.url?.host else { return }
        guests[host]?.schemeHandler.webView(webView, stop: task)
    }
}

private final class WasmRuntime {
    let runtimeId: String
    let origin = UUID().uuidString.lowercased()
    let channelKey = UUID().uuidString.lowercased()
    var byteURL: String { "rpc-wasm://\(origin)/\(channelKey)" }
    private weak var container: RuntimeContainer?
    private let messenger: FlutterBinaryMessenger
    private let rxChannel: String
    let schemeHandler: SchemeHandler
    private var document: String?
    private var bootCompletion: ((String?) -> Void)?
    private var bootTimeoutTimer: Timer?
    private var booted = false
    private var reportedDeath = false

    private static let bootTimeoutSeconds: TimeInterval = 30

    init(runtimeId: String, container: RuntimeContainer, messenger: FlutterBinaryMessenger, rxChannel: String, wasmBytes: Data) {
        self.runtimeId = runtimeId
        self.container = container
        self.messenger = messenger
        self.rxChannel = rxChannel
        self.schemeHandler = SchemeHandler(wasmBytes: wasmBytes)

        schemeHandler.onSend = { [weak self] data in
            guard let self = self else { return }
            self.messenger.send(onChannel: self.rxChannel, message: data)
        }

    }

    func takeDocument() -> String? {
        defer { document = nil }
        return document
    }

    func boot(html: String, completion: @escaping (String?) -> Void) {
        bootCompletion = completion
        document = html
        container?.attach(self)

        bootTimeoutTimer = Timer.scheduledTimer(withTimeInterval: Self.bootTimeoutSeconds, repeats: false) { [weak self] _ in
            guard let self = self, let cb = self.bootCompletion else { return }
            self.bootCompletion = nil
            self.bootTimeoutTimer = nil
            cb("boot_timeout: no response within \(Int(Self.bootTimeoutSeconds))s")
        }
    }

    func enqueueForJS(_ data: Data, onRoom: @escaping () -> Void) {
        schemeHandler.enqueue(data, onRoom: onRoom)
    }

    func close() {
        // A host-initiated close tears the web view down, and that can surface
        // as didFail. Suppress the death report at the source rather than
        // relying on Dart to ignore it.
        reportedDeath = true
        bootTimeoutTimer?.invalidate()
        bootTimeoutTimer = nil
        schemeHandler.stop()
        document = nil
        container?.detach(self)
        finishBoot("runtime_closed")
    }

    private func finishBoot(_ error: String?) {
        bootTimeoutTimer?.invalidate()
        bootTimeoutTimer = nil
        let cb = bootCompletion
        bootCompletion = nil
        if cb != nil { booted = error == nil }
        cb?(error)
    }

    /// Tells Dart the runtime is gone.
    ///
    /// Once boot has completed `bootCompletion` is nil, so routing a death
    /// through `finishBoot` was a silent no-op -- and a WKWebView content
    /// process is jetsammed under memory pressure long after boot. Nothing else
    /// on this transport bounds a call, so an unreported death hung every one of
    /// them for good.
    private func reportDeath(_ reason: String) {
        if reportedDeath { return }
        reportedDeath = true
        let channel = "rpc_dart_wasm/\(runtimeId)/died"
        let data = reason.data(using: .utf8) ?? Data()
        messenger.send(onChannel: channel, message: data)
    }

    func lost(_ reason: String) {
        schemeHandler.stop()
        if booted { reportDeath(reason) } else { finishBoot(reason) }
    }

    // MARK: - WKScriptMessageHandler

    func receive(_ message: WKScriptMessage) {
        if message.name == "rpcBoot" {
            let body = message.body as? String ?? ""
            if body == "ok" {
                finishBoot(nil)
            } else {
                let error = body.hasPrefix("error:") ? String(body.dropFirst(6)) : body
                finishBoot(error)
            }
            return
        }

        if message.name == "rpcConsole" {
            if let dict = message.body as? [String: Any],
               let level = dict["level"] as? String,
               let msg = dict["message"] as? String {
                let prefix: String
                switch level {
                case "warn": prefix = "W"
                case "error": prefix = "E"
                case "debug": prefix = "D"
                default: prefix = "I"
                }
                let log = "\(prefix):\(msg)"
                let consoleChannel = "rpc_dart_wasm/\(runtimeId)/console"
                if let data = log.data(using: .utf8) {
                    messenger.send(onChannel: consoleChannel, message: data)
                }
            }
            return
        }

    }
}
