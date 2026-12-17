// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

package dev.nogipx.rpc_dart_wasm

import android.content.Context
import androidx.core.content.ContextCompat
import androidx.javascriptengine.JavaScriptIsolate
import androidx.javascriptengine.JavaScriptSandbox
import androidx.javascriptengine.Message
import androidx.javascriptengine.MessagePort
import androidx.javascriptengine.TerminationInfo
import io.flutter.embedding.engine.plugins.FlutterPlugin
import java.security.SecureRandom
import java.util.UUID
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import kotlinx.coroutines.guava.await
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

class RpcDartWasmPlugin : FlutterPlugin, WasmHost {
    private lateinit var binding: FlutterPlugin.FlutterPluginBinding
    private val ports = mutableMapOf<String, SendWindow>()
    private val receivers = mutableMapOf<String, Receiver>()

    // MessagePort.postMessage returns before JS consumes a batch. Keep the
    // Dart pump moving until either budget is reached. The port delivers
    // receipts in FIFO order and Dart has at most one suspended send.
    private class SendWindow(private val port: MessagePort) {
        private val sizes = ArrayDeque<Int>()
        private var total = 0L
        private val full get() = total >= 1024 * 1024 || sizes.size >= 64
        private var room: CompletableDeferred<Unit>? = null

        suspend fun post(bytes: ByteArray) {
            sizes.addLast(bytes.size)
            total += bytes.size
            port.postMessage(Message.createArrayBufferMessage(bytes))
            if (full) {
                val wait = CompletableDeferred<Unit>()
                room = wait
                wait.await()
            }
        }

        fun ack() {
            total -= sizes.removeFirstOrNull() ?: return
            if (!full) release()
        }

        fun close() {
            release()
            port.close()
        }

        private fun release() {
            room?.complete(Unit)
            room = null
        }
    }

    // One JNI callback at a time per guest. Coalesce only data already waiting
    // for Dart, without a timer or an extra copy for a single port message.
    private inner class Receiver(val id: String, val events: WasmEvents) {
        private val serial = Mutex()
        private var pending: Batch? = null

        fun receive(bytes: ByteArray) {
            val current = pending
            if (current != null && current.add(bytes)) return
            val batch = Batch(bytes)
            pending = batch
            scope.launch {
                serial.withLock {
                    if (pending === batch) pending = null
                    withContext(Dispatchers.Default) { events.incoming(id, batch.bytes()) }
                }
            }
        }

        fun emit(action: suspend WasmEvents.() -> Unit) {
            pending = null
            scope.launch { serial.withLock { events.action() } }
        }
    }

    private class Batch(first: ByteArray) {
        private val chunks = mutableListOf(first)
        private var size = first.size

        fun add(bytes: ByteArray): Boolean {
            if (chunks.size >= 64 || bytes.size > 65536 - size) return false
            chunks.add(bytes)
            size += bytes.size
            return true
        }

        fun bytes(): ByteArray {
            if (chunks.size == 1) return chunks.first()
            val data = ByteArray(size)
            var offset = 0
            for (chunk in chunks) {
                chunk.copyInto(data, offset)
                offset += chunk.size
            }
            return data
        }
    }

    private lateinit var context: Context
    private val scope = CoroutineScope(Dispatchers.Main + SupervisorJob())
    private val runtimes = mutableMapOf<String, JavaScriptIsolate>()
    private var sandbox: JavaScriptSandbox? = null
    private var sandboxFuture: kotlinx.coroutines.Deferred<JavaScriptSandbox>? = null
    private val messageCounter = AtomicInteger(0)
    private val secureRandom = SecureRandom()
    private val driverWakers = mutableMapOf<String, CompletableDeferred<Unit>>()

    companion object {
        private const val NAMED_DATA_THRESHOLD = 65536
        private const val ENTROPY_BYTES = 2 * 65536
    }

    override fun onAttachedToEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        this.binding = binding
        WasmHostRegistrar().register(this, binding)
        context = binding.applicationContext
    }

    override fun onDetachedFromEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        WasmHostRegistrar().unregister(this, binding)
        scope.cancel()
        driverWakers.values.forEach { it.complete(Unit) }
        driverWakers.clear()
        runtimes.keys.toList().forEach(::releasePort)
        val closing = runtimes.values.toList()
        runtimes.clear()
        closing.forEach {
            try {
                it.close()
            } catch (e: Exception) {
                android.util.Log.w("RpcDartWasm", "Isolate close on detach: ${e.message}")
            }
        }
        try {
            sandbox?.close()
        } catch (e: Exception) {
            android.util.Log.w("RpcDartWasm", "Sandbox close on detach: ${e.message}")
        }
        sandbox = null
        sandboxFuture = null
    }

    override suspend fun loadJsRuntime(
        runtimeId: String, code: String, scripts: List<Map<String, String>>, jsBootPrefix: String
    ): Map<String, Any?> = mapOf("error" to "JS guests require macOS")

    override suspend fun checkSupport(): Map<String, Any?> =
        withContext(Dispatchers.Main.immediate) { probe() }

    override suspend fun loadRuntime(
        runtimeId: String, wasm: ByteArray, mjs: String, jsBootPrefix: String
    ): Map<String, Any?> = withContext(Dispatchers.Main.immediate) {
        boot(wasm, mjs, jsBootPrefix, runtimeId)
    }

    private suspend fun ensureSandbox(): JavaScriptSandbox {
        sandbox?.let { return it }
        val pending = sandboxFuture ?: scope.async {
            JavaScriptSandbox.createConnectedInstanceAsync(context).await()
        }.also { sandboxFuture = it }
        try {
            return pending.await().also { sandbox = it }
        } catch (e: Exception) {
            // Not cached: a failed bind would otherwise be rethrown to every
            // later checkSupport and loadRuntime until the app restarts.
            if (sandboxFuture === pending) sandboxFuture = null
            throw e
        }
    }

    /// Forgets [dead] once its process has died, so the next runtime binds a
    /// new sandbox. The cache otherwise lives as long as the plugin, and
    /// createIsolate on a dead sandbox does not throw: it returns an isolate
    /// that fails its first evaluation, so every later loadRuntime failed with
    /// "sandbox was dead before call to createIsolate". Each of the dead
    /// sandbox's isolates reports it, possibly after a new one is bound, so
    /// only the sandbox named is dropped.
    private fun dropDeadSandbox(dead: JavaScriptSandbox) {
        if (sandbox !== dead) return
        sandbox = null
        sandboxFuture = null
        try {
            dead.close()
        } catch (e: Exception) {
            android.util.Log.w("RpcDartWasm", "Dead sandbox close: ${e.message}")
        }
    }

    private suspend fun probe(): Map<String, Any> {
        val results = mutableMapOf<String, Any>()
        val supported = JavaScriptSandbox.isSupported()
        results["jsEngineAvailable"] = supported
        if (!supported) return results

        val sb = ensureSandbox()
        results["messagePortsSupported"] =
            sb.isFeatureSupported(JavaScriptSandbox.JS_FEATURE_MESSAGE_PORTS)
        results["wasmCompilationSupported"] =
            sb.isFeatureSupported(JavaScriptSandbox.JS_FEATURE_WASM_COMPILATION)
        results["namedDataSupported"] =
            sb.isFeatureSupported(JavaScriptSandbox.JS_FEATURE_PROVIDE_CONSUME_ARRAY_BUFFER)

        val isolate = sb.createIsolate()
        try {
            val hasWasm = isolate.evaluateJavaScriptAsync(
                "(typeof WebAssembly !== 'undefined').toString()"
            ).await()
            results["hasWebAssembly"] = hasWasm == "true"
            if (hasWasm == "true") {
                val gcCheck = isolate.evaluateJavaScriptAsync("""
                    (function() {
                      try {
                        var bytes = new Uint8Array([
                          0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00,
                          0x01, 0x05, 0x01, 0x5F, 0x01, 0x7F, 0x01
                        ]);
                        return WebAssembly.validate(bytes) ? 'GC_SUPPORTED' : 'GC_NOT_VALIDATED';
                      } catch(e) { return 'GC_ERROR: ' + e; }
                    })()
                """.trimIndent()).await()
                results["wasmGC"] = gcCheck
            }
        } finally {
            isolate.close()
        }
        return results
    }

    private val portBridge = """
            function _rpcWasmSendBytes(bytes) {
              var buffer = bytes.buffer;
              if (bytes.byteOffset !== 0 || bytes.byteLength !== buffer.byteLength) {
                buffer = buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
              }
              _rpcPort.postMessage(buffer);
            }
            _rpcPort.onmessage = function(event) {
              try {
                _rpcWasmReceiveBytes(new Uint8Array(event.data));
                _rpcPort.postMessage('ack');
              } catch (e) {
                _rpcPort.postMessage('error: ' + e);
              }
            };
    """.trimIndent()

    // WebViews without sandbox ports return strings from evaluations.
    // Keep this codec out of the port runtime.
    private val evaluationBridge = """
            var _rpcWasmOutbox = [];
            var _b64c = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
            var _b64lookup = (function() {
              var l = {};
              for (var i = 0; i < _b64c.length; i++) l[_b64c[i]] = i;
              return l;
            })();
            function _bytesToBase64(bytes) {
              var r = '', i = 0, len = bytes.length;
              while (i < len) {
                var a = bytes[i++], b = i < len ? bytes[i++] : -1, c = i < len ? bytes[i++] : -1;
                r += _b64c[a >> 2];
                if (b < 0) { r += _b64c[(a & 3) << 4] + '=='; }
                else if (c < 0) { r += _b64c[((a & 3) << 4) | (b >> 4)] + _b64c[(b & 15) << 2] + '='; }
                else { r += _b64c[((a & 3) << 4) | (b >> 4)] + _b64c[((b & 15) << 2) | (c >> 6)] + _b64c[c & 63]; }
              }
              return r;
            }
            function _base64ToBytes(b64) {
              var lookup = _b64lookup;
              var len = b64.length;
              var pad = b64[len-1] === '=' ? (b64[len-2] === '=' ? 2 : 1) : 0;
              var outLen = (len * 3 / 4) - pad;
              var bytes = new Uint8Array(outLen);
              var p = 0;
              for (var i = 0; i < len; i += 4) {
                var a = lookup[b64[i]], b = lookup[b64[i+1]];
                var c = lookup[b64[i+2]], d = lookup[b64[i+3]];
                bytes[p++] = (a << 2) | (b >> 4);
                if (p < outLen) bytes[p++] = ((b & 15) << 4) | (c >> 2);
                if (p < outLen) bytes[p++] = ((c & 3) << 6) | d;
              }
              return bytes;
            }
            function _rpcWasmSendBytes(bytes) {
              _rpcWasmOutbox.push(_bytesToBase64(bytes));
            }
            // BOUNDED per call. The outbox leaves as the return VALUE of
            // evaluateJavaScriptAsync, and JavaScriptSandbox caps that at 20 MiB
            // by default -- while rpc_dart's own default maxMessageLengthBytes
            // is 16 MiB, which is 22.4 MB once base64'd. Draining everything at
            // once therefore killed the whole runtime on a message the policy
            // above it calls legal:
            //
            //   AssetFileDescriptor.getLength() should be <= 20971520
            //
            // Splitting is safe because this bridge is a byte STREAM, not a
            // message boundary: RpcFrameMultiplexedChannel reassembles frames
            // across chunks. A single over-budget entry is cut on a multiple of
            // 4 so each half is independently decodable base64.
            var _rpcOutboxBudget = 4194304;
            function _rpcWasmDrainOutbox() {
              if (_rpcWasmOutbox.length === 0) return '';
              var out = [], used = 0;
              while (_rpcWasmOutbox.length > 0) {
                var head = _rpcWasmOutbox[0];
                if (used + head.length <= _rpcOutboxBudget) {
                  out.push(head);
                  used += head.length;
                  _rpcWasmOutbox.shift();
                } else if (out.length === 0) {
                  var take = _rpcOutboxBudget - (_rpcOutboxBudget % 4);
                  out.push(head.slice(0, take));
                  _rpcWasmOutbox[0] = head.slice(take);
                  break;
                } else {
                  break;
                }
              }
              return out.join('\n');
            }
    """.trimIndent()

    private suspend fun boot(
        wasmBytes: ByteArray,
        mjsCode: String,
        jsBootPrefix: String,
        requestedId: String,
    ): Map<String, Any?> {
        val sb = ensureSandbox()
        if (!sb.isFeatureSupported(JavaScriptSandbox.JS_FEATURE_WASM_COMPILATION)) {
            return mapOf("runtimeId" to null, "error" to "JS_FEATURE_WASM_COMPILATION is not supported")
        }
        if (!sb.isFeatureSupported(JavaScriptSandbox.JS_FEATURE_PROVIDE_CONSUME_ARRAY_BUFFER)) {
            return mapOf("error" to "Named data API not supported")
        }

        val usePort = sb.isFeatureSupported(JavaScriptSandbox.JS_FEATURE_MESSAGE_PORTS)
        val plainJs = stripModuleSyntax(mjsCode)
        val leftover = unstrippedModuleSyntax(plainJs)
        if (leftover != null) {
            return mapOf(
                "runtimeId" to null,
                "error" to "The dart2wasm glue uses module syntax this plugin " +
                    "does not strip, so it cannot run as a classic script: " +
                    "\"$leftover\". The strip handles `export async function`, " +
                    "`export const`, `export function` and `export class`; " +
                    "a newer Dart SDK emitting another form needs " +
                    "stripModuleSyntax updated.",
            )
        }

        val runtimeId = requestedId.takeIf { it.isNotEmpty() && !runtimes.containsKey(it) }
            ?: UUID.randomUUID().toString()
        val isolate = sb.createIsolate()
        runtimes[runtimeId] = isolate
        // The only signal for a death while the driver is PARKED: with no timer
        // pending it waits on its waker and evaluates nothing, so no evaluation
        // is in flight to fail. A sandbox process killed then went unreported,
        // and every call waited out its own deadline. An ordinary close removes
        // the id first, so reportDeath ignores the callback it causes.
        isolate.addOnTerminatedCallback(ContextCompat.getMainExecutor(context)) { info ->
            if (info.status == TerminationInfo.STATUS_SANDBOX_DEAD) dropDeadSandbox(sb)
            reportDeath(runtimeId, isolate, info.toString())
        }
        val byteBridge = if (usePort) portBridge else evaluationBridge
        val bootScript = """
            var globalThis = this;
            // Schedule a driver turn only for work that needs the host.
            var _rpcWakePending = false;
            function _rpcWake() {
              if (_rpcWakePending) return;
              _rpcWakePending = true;
              if (typeof _rpcPort !== 'undefined') _rpcPort.postMessage('wake');
            }
            var _rpcWasmBootError = null;
            var _rpcWasmBootTrace = null;
            var _rpcWasmBootPhase = 'init';
            var _timerId = 0;
            var _timers = {};
            // Onto the ENGINE's microtask queue, through a promise job. A queue
            // of our own, drained only on a timer tick or an inbound frame, held
            // every Dart continuation a native promise resumed: the engine runs
            // that resumption, and nothing drained what it scheduled until the
            // next tick -- on an idle runtime, never.
            function queueMicrotask(fn) {
              Promise.resolve().then(function() {
                try { fn(); } catch(e) { console.error(e); }
              });
            }
            function _flushMicrotasks() {
              // Every timer and every inbound frame ends here, so a receiver the
              // guest installed in either gets the frames held for it.
              _rpcWasmDeliverEarly();
            }
            var _rpcConsoleLog = [];
            var console = {
              log: function() { _rpcWake(); _rpcConsoleLog.push('I:' + Array.prototype.join.call(arguments, ' ')); },
              warn: function() { _rpcWake(); _rpcConsoleLog.push('W:' + Array.prototype.join.call(arguments, ' ')); },
              error: function() { _rpcWake(); _rpcConsoleLog.push('E:' + Array.prototype.join.call(arguments, ' ')); },
              info: function() { _rpcWake(); _rpcConsoleLog.push('I:' + Array.prototype.join.call(arguments, ' ')); },
              debug: function() { _rpcWake(); _rpcConsoleLog.push('D:' + Array.prototype.join.call(arguments, ' ')); }
            };
            function _rpcDrainConsole() {
              if (_rpcConsoleLog.length === 0) return '';
              var out = _rpcConsoleLog.join('\n');
              _rpcConsoleLog = [];
              return out;
            }
            // dart2wasm's glue calls `performance.now()` for Stopwatch and for
            // anything else on the high-resolution clock. JavaScriptSandbox is
            // a bare V8 isolate with no `performance` global, so a guest that
            // used a Stopwatch died here with an opaque "Internal server error"
            // -- while the SAME guest worked on iOS, where WKWebView supplies
            // the real thing. Measured: Timer(1ms..1000ms) reported lag on iOS
            // and threw on Android.
            //
            // Date.now() is millisecond-resolution where the real API is
            // microsecond, so a guest measuring sub-millisecond intervals sees
            // 0 rather than a wrong number. That is the honest floor available
            // in this sandbox.
            if (typeof performance === 'undefined') {
              var performance = { now: function() { return Date.now(); } };
            }
            function _rpcTimerFn(fn, args) {
              return args.length === 0 ? fn : function() { fn.apply(null, args); };
            }
            function setTimeout(fn, ms) {
              _rpcWake();
              var id = ++_timerId;
              var f = _rpcTimerFn(fn, Array.prototype.slice.call(arguments, 2));
              _timers[id] = { fn: f, interval: false, ms: ms || 0, next: Date.now() + (ms || 0) };
              return id;
            }
            // A zero interval is held at 16 ms: the driver evaluates a tick per
            // deadline, so 0 would spin it with no pause at all.
            function setInterval(fn, ms) {
              _rpcWake();
              var id = ++_timerId;
              var f = _rpcTimerFn(fn, Array.prototype.slice.call(arguments, 2));
              _timers[id] = { fn: f, interval: true, ms: ms || 16, next: Date.now() + (ms || 16) };
              return id;
            }
            function clearInterval(id) { delete _timers[id]; }
            function clearTimeout(id) { delete _timers[id]; }
            // Due timers fire as a browser fires them: in deadline order, ties
            // in creation order, and the microtasks one schedules run before
            // the next -- the `await` yields to the engine's microtask queue,
            // where dart2wasm drains every pending Dart microtask in one job.
            // The driver awaits the returned promise.
            async function _tickAndReportNext() {
              _rpcWakePending = false;
              var now = Date.now();
              var due = [];
              var ids = Object.keys(_timers);
              for (var i = 0; i < ids.length; i++) {
                var t = _timers[ids[i]];
                if (t && now >= t.next) due.push({ id: +ids[i], t: t });
              }
              due.sort(function(a, b) { return (a.t.next - b.t.next) || (a.id - b.id); });
              for (var i = 0; i < due.length; i++) {
                var id = due[i].id, t = due[i].t;
                // Cleared by a timer that ran before it.
                if (_timers[id] !== t) continue;
                if (t.interval) {
                  t.next = now + t.ms;
                } else {
                  delete _timers[id];
                }
                try { t.fn(); } catch(e) { console.error(e); }
                await null;
              }
              _flushMicrotasks();
              now = Date.now();
              var minDelay = Infinity;
              ids = Object.keys(_timers);
              for (var i = 0; i < ids.length; i++) {
                var t = _timers[ids[i]];
                if (t) {
                  var d = t.next - now;
                  if (d < minDelay) minDelay = d;
                }
              }
              return minDelay === Infinity ? 'null' : '' + Math.max(0, minDelay);
            }
            $byteBridge
            // Frames that arrive before the guest has installed its receiver --
            // it may await before RpcWasm.run -- are held, not dropped: the first
            // is usually the host's flow-control window grant.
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
            $jsBootPrefix
            $plainJs
            (async function() {
              try {
                if (typeof WebAssembly === 'undefined') {
                  throw new Error('WebAssembly is not available in this JS runtime');
                }
                _rpcWasmBootPhase = 'consumeNamedData';
                var wasmBuf = await android.consumeNamedDataAsArrayBuffer('rpc_wasm_module');
                var wasmBytes = new Uint8Array(wasmBuf);
                _rpcWasmBootPhase = 'compile';
                var compiled = await compile(wasmBytes);
                _rpcWasmBootPhase = 'instantiate';
                var app = await compiled.instantiate({});
                _rpcWasmBootPhase = 'invokeMain';
                app.invokeMain();
                _rpcWasmBootPhase = 'flushMicrotasks';
                _flushMicrotasks();
                _rpcWasmBootPhase = 'done';
                return 'ok';
              } catch (e) {
                _rpcWasmBootError = '' + e;
                _rpcWasmBootTrace = e && e.stack ? '' + e.stack : null;
                throw e;
              }
            })()
        """.trimIndent()

        return try {
            // Inside the try with the boot itself, so a throw from either one
            // is cleaned up below: Dart, told the load failed, never asks for
            // the runtime to be closed.
            val events = checkNotNull(WasmEventsRegistrar().getInstance(binding)) {
                "Missing Dart runtime event receiver"
            }
            val receiver = Receiver(runtimeId, events)
            receivers[runtimeId] = receiver
            if (usePort) {
                val port = isolate.createMessageChannel(
                    "rpc", ContextCompat.getMainExecutor(context)
                ) { message ->
                    if (runtimes[runtimeId] !== isolate) return@createMessageChannel
                    if (message.type == Message.TYPE_ARRAY_BUFFER) {
                        receiver.receive(message.arrayBuffer)
                    } else if (message.string == "ack") {
                        ports[runtimeId]?.ack()
                    } else if (message.string == "wake") {
                        wakeDriver(runtimeId)
                    } else {
                        reportDeath(runtimeId, isolate, message.string)
                    }
                }
                ports[runtimeId] = SendWindow(port)
            }
            installEntropySource(isolate)
            isolate.provideNamedData("rpc_wasm_module", wasmBytes)
            val evalResult = withTimeoutOrNull(30_000) {
                if (usePort) {
                    isolate.evaluateJavaScriptAsync(
                        "var _rpcPort; android.getNamedPort('rpc').then(function(p) { _rpcPort = p; return 'ok'; })"
                    ).await()
                }
                isolate.evaluateJavaScriptAsync(bootScript).await()
            } ?: throw Exception("boot_timeout: no response within 30s")
            drainAndPush(runtimeId, isolate)
            android.util.Log.d("RpcDartWasm", "Runtime $runtimeId booted: ${evalResult.take(100)}")
            startDriver(runtimeId, isolate)
            mapOf("runtimeId" to runtimeId, "error" to null)
        } catch (e: Exception) {
            // `_rpcWasmBootError` is only ever set inside the boot IIFE's own
            // catch, so a script that dies BEFORE reaching it -- a syntax error
            // or a throw in the injected glue -- leaves every field null. That
            // JSON is still a non-null String, so it used to win the `?:` below
            // and the real V8 message in `e.message` was thrown away:
            //
            //   before : {"error":null,"trace":null,"phase":"init"}
            //
            // Ask for it only when there IS one, so the fallback can do its job.
            val jsError = runCatching {
                isolate.evaluateJavaScriptAsync(
                    "_rpcWasmBootError ? JSON.stringify({ error: _rpcWasmBootError," +
                        " trace: _rpcWasmBootTrace, phase: _rpcWasmBootPhase }) : ''"
                ).await()
            }.getOrNull()?.takeIf { it.isNotEmpty() }
            android.util.Log.e(
                "RpcDartWasm",
                "Runtime boot failed: $runtimeId jsError=$jsError",
                e,
            )
            if (runtimes[runtimeId] === isolate) {
                releasePort(runtimeId)
                runtimes.remove(runtimeId)?.close()
            }
            mapOf(
                "runtimeId" to null,
                "error" to (jsError ?: e.message ?: e.toString()),
            )
        }
    }

    // JavaScriptSandbox only transfers named data asynchronously. Keep native
    // random bytes in each isolate for Dart's synchronous Random.secure calls.
    private suspend fun installEntropySource(isolate: JavaScriptIsolate) {
        val needed = isolate.evaluateJavaScriptAsync("""
            var _rpcRequestEntropy = function() { return false; };
            (function() {
              if (globalThis.crypto && typeof crypto.getRandomValues === 'function') return 'no';
              var bytes, offset = 0, pending = false;
              globalThis._rpcInstallEntropy = function(buffer) {
                bytes = new Uint8Array(buffer);
                offset = 0;
                pending = false;
              };
              _rpcRequestEntropy = function() {
                if (pending || bytes.length - offset > 65536) return false;
                return pending = true;
              };
              var api = globalThis.crypto || (globalThis.crypto = {});
              api.getRandomValues = function(view) {
                if (!(view instanceof Uint8Array || view instanceof Uint8ClampedArray ||
                      view instanceof Int8Array || view instanceof Uint16Array ||
                      view instanceof Int16Array || view instanceof Uint32Array ||
                      view instanceof Int32Array || view instanceof BigUint64Array ||
                      view instanceof BigInt64Array)) {
                  throw Object.assign(new TypeError('Expected an integer typed array'), {name:'TypeMismatchError'});
                }
                var size = view.byteLength;
                if (size > 65536) throw Object.assign(new Error('Maximum 65536 bytes per call'), {name:'QuotaExceededError'});
                if (size > bytes.length - offset) throw Object.assign(new Error('Native entropy refill pending'), {name:'OperationError'});
                new Uint8Array(view.buffer, view.byteOffset, size).set(bytes.subarray(offset, offset + size));
                bytes.fill(0, offset, offset + size);
                offset += size;
                if (bytes.length - offset <= 65536 && !pending) _rpcWake();
                return view;
              };
              return 'yes';
            })()
        """.trimIndent()).await()
        if (needed == "yes") refillEntropy(isolate)
    }

    private suspend fun refillEntropy(isolate: JavaScriptIsolate) {
        val name = "rpc_random_${messageCounter.getAndIncrement()}"
        isolate.provideNamedData(name, ByteArray(ENTROPY_BYTES).also(secureRandom::nextBytes))
        isolate.evaluateJavaScriptAsync(
            "android.consumeNamedDataAsArrayBuffer('$name').then(function(b) { _rpcInstallEntropy(b); return 'ok'; })"
        ).await()
    }

    // MARK: - Driver loop

    private fun startDriver(runtimeId: String, isolate: JavaScriptIsolate) {
        scope.launch {
            while (runtimes[runtimeId] === isolate) {
                val waker = CompletableDeferred<Unit>()
                driverWakers[runtimeId] = waker
                try {
                    val nextDeadlineMs = tickAndDrain(runtimeId, isolate)
                    if (runtimes[runtimeId] !== isolate) break
                    if (waker.isCompleted) continue

                    if (nextDeadlineMs == null) {
                        waker.await()
                    } else if (nextDeadlineMs > 0) {
                        withTimeoutOrNull(nextDeadlineMs) { waker.await() }
                    }
                } catch (e: kotlinx.coroutines.CancellationException) {
                    throw e
                } catch (e: Exception) {
                    // A normal close can reject an in-flight evaluation. Only the
                    // current isolate owns this id, its receiver and its waker.
                    if (runtimes[runtimeId] !== isolate) break
                    android.util.Log.w("RpcDartWasm", "Driver loop error for $runtimeId", e)
                    // The driver used to log and break: the isolate stayed in
                    // `runtimes`, nothing further was evaluated, and Dart was
                    // never told -- so every in-flight call hung. A sandbox that
                    // dies (IsolateTerminatedException, sandbox process killed)
                    // arrives here and nowhere else.
                    reportDeath(runtimeId, isolate, e.message ?: e.toString())
                    break
                } finally {
                    if (driverWakers[runtimeId] === waker) driverWakers.remove(runtimeId)
                }
            }
        }
    }

    /// Tells Dart the runtime is gone and releases its slot.
    private fun reportDeath(runtimeId: String, isolate: JavaScriptIsolate, reason: String) {
        if (runtimes[runtimeId] !== isolate) return
        receivers[runtimeId]?.emit { died(runtimeId, reason.toByteArray()) }
        releasePort(runtimeId)
        try {
            runtimes.remove(runtimeId)?.close()
        } catch (e: Exception) {
            android.util.Log.w("RpcDartWasm", "Isolate close for $runtimeId: ${e.message}")
        }
        wakeDriver(runtimeId)
    }

    private fun wakeDriver(runtimeId: String) {
        driverWakers[runtimeId]?.let { if (!it.isCompleted) it.complete(Unit) }
    }

    private suspend fun tickAndDrain(runtimeId: String, isolate: JavaScriptIsolate): Long? {
        val nextMs = isolate.evaluateJavaScriptAsync("_tickAndReportNext()").await()
        drainAndPush(runtimeId, isolate)
        return if (nextMs == "null" || nextMs.isEmpty()) null else nextMs.toLongOrNull()
    }

    // MARK: - Byte transport

    override suspend fun sendBytes(runtimeId: String, bytes: ByteArray) {
        withContext(Dispatchers.Main.immediate) {
            val isolate = runtimes[runtimeId] ?: return@withContext
            val window = ports[runtimeId]
            if (window != null) {
                window.post(bytes)
            } else {
                try {
                    evaluateForward(isolate, bytes)
                } catch (e: kotlinx.coroutines.CancellationException) {
                    throw e
                } catch (e: Exception) {
                    reportDeath(runtimeId, isolate, e.message ?: e.toString())
                } finally {
                    // Without a port, a parked driver needs an explicit wake
                    // to discover replies and newly scheduled timers.
                    wakeDriver(runtimeId)
                }
            }
        }
    }

    private suspend fun evaluateForward(isolate: JavaScriptIsolate, bytes: ByteArray) {
        if (bytes.size >= NAMED_DATA_THRESHOLD) {
            val name = "rpc_msg_${messageCounter.getAndIncrement()}"
            isolate.provideNamedData(name, bytes)
            isolate.evaluateJavaScriptAsync("""
                (async function() {
                  var buf = await android.consumeNamedDataAsArrayBuffer('$name');
                  _rpcWasmReceiveBytes(new Uint8Array(buf));
                  return 'ok';
                })()
            """.trimIndent()).await()
        } else {
            val b64 = android.util.Base64.encodeToString(bytes, android.util.Base64.NO_WRAP)
            isolate.evaluateJavaScriptAsync("_rpcWasmReceiveBytes(_base64ToBytes('$b64'))").await()
        }
    }

    private fun releasePort(runtimeId: String) {
        receivers.remove(runtimeId)
        ports.remove(runtimeId)?.close()
    }

    private suspend fun drainAndPush(runtimeId: String, isolate: JavaScriptIsolate) {
        if (runtimes[runtimeId] !== isolate) return
        val logs = isolate.evaluateJavaScriptAsync(
            "(_rpcRequestEntropy() ? '1' : '0') + _rpcDrainConsole()"
        ).await()
        if (runtimes[runtimeId] !== isolate) return
        if (logs.startsWith("1")) refillEntropy(isolate)
        if (runtimes[runtimeId] !== isolate) return
        if (logs.length > 1) receivers[runtimeId]?.emit { console(runtimeId, logs.substring(1).toByteArray()) }
        if (runtimeId !in ports && runtimes[runtimeId] === isolate) drainOutbox(runtimeId, isolate)
    }

    private suspend fun drainOutbox(runtimeId: String, isolate: JavaScriptIsolate) {
        val receiver = receivers[runtimeId] ?: return
        repeat(64) {
            val raw = isolate.evaluateJavaScriptAsync("_rpcWasmDrainOutbox()").await()
            if (raw.isEmpty() || runtimes[runtimeId] !== isolate) return
            for (chunk in raw.lineSequence()) {
                if (chunk.isNotEmpty()) {
                    receiver.receive(android.util.Base64.decode(chunk, android.util.Base64.DEFAULT))
                }
            }
        }
        // Resume immediately if this turn reached the drain limit.
        wakeDriver(runtimeId)
    }

    override fun closeRuntime(runtimeId: String) {
        releasePort(runtimeId)
        wakeDriver(runtimeId)
        try {
            runtimes.remove(runtimeId)?.close()
        } catch (e: Exception) {
            android.util.Log.w("RpcDartWasm", "Isolate close for $runtimeId: ${e.message}")
        }
    }

    private fun stripModuleSyntax(code: String): String = code
        .replace("export async function ", "async function ")
        .replace("export const ", "const ")
        .replace("export function ", "function ")
        .replace("export class ", "class ")

    /// The first line of module syntax [stripModuleSyntax] did not handle, or
    /// null when the glue is now a classic script.
    ///
    /// The strip is four literal prefixes pinned to what dart2wasm emits today.
    /// `export let`, `export default`, a trailing `export {a, b}` or any
    /// `import` would all survive it and reach the engine as module syntax
    /// inside a classic script.
    ///
    /// LINE-ANCHORED, and that is the whole design. The words appear 19 times
    /// in the real glue and only 4 at statement position: `dartInstance.exports`,
    /// `importObjectPromise` and a comment naming the `'import'` API are the
    /// rest, so a `contains` check would refuse every working boot -- a far
    /// worse failure than the one it is meant to diagnose.
    ///
    /// Deliberately not a regex: the same check runs in Swift, and hasPrefix on
    /// a trimmed line means the same thing in both languages, which no two
    /// regex engines guarantee.
    private fun unstrippedModuleSyntax(code: String): String? =
        code.lineSequence().firstOrNull { line ->
            val t = line.trimStart()
            t.startsWith("export ") || t.startsWith("import ")
        }?.trim()
}
