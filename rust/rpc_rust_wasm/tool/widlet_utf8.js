// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
// These bindings are private to the generated glue. Android JavaScriptSandbox
// lacks the Encoding API. wasm-bindgen decodes complete UTF-8 strings with
// ignoreBOM: true and encodes JS strings into Wasm memory.
const TextDecoder = globalThis.TextDecoder ?? class {
    decode(bytes = new Uint8Array()) {
        let text = "";
        let i = 0;
        while (i < bytes.length) {
            const first = bytes[i++];
            if (first < 0x80) {
                text += String.fromCharCode(first);
                continue;
            }
            if (first < 0xc2 || first > 0xf4) {
                text += "\ufffd";
                continue;
            }
            const length = first < 0xe0 ? 2 : first < 0xf0 ? 3 : 4;
            let point = first & (0x7f >> length);
            let low = first === 0xe0 ? 0xa0 : first === 0xf0 ? 0x90 : 0x80;
            let high = first === 0xed ? 0x9f : first === 0xf4 ? 0x8f : 0xbf;
            for (let part = 1; part < length; part++) {
                if (i === bytes.length || bytes[i] < low || bytes[i] > high) {
                    point = 0xfffd;
                    break;
                }
                point = (point << 6) | (bytes[i++] & 0x3f);
                low = 0x80;
                high = 0xbf;
            }
            text += String.fromCodePoint(point);
        }
        return text;
    }
};

const TextEncoder = globalThis.TextEncoder ?? class {
    encode(string = "") {
        const bytes = new Uint8Array(string.length * 3);
        return bytes.subarray(0, this.encodeInto(string, bytes).written);
    }
    encodeInto(string, bytes) {
        let read = 0;
        let written = 0;
        for (const char of string) {
            let point = char.codePointAt(0);
            if (point >= 0xd800 && point <= 0xdfff) point = 0xfffd;
            const width = point < 0x80 ? 1 : point < 0x800 ? 2 : point < 0x10000 ? 3 : 4;
            if (written + width > bytes.length) break;
            for (let i = width - 1; i > 0; i--) {
                bytes[written + i] = 0x80 | (point & 0x3f);
                point >>= 6;
            }
            bytes[written] = [0, 0, 0xc0, 0xe0, 0xf0][width] | point;
            written += width;
            read += char.length;
        }
        return { read, written };
    }
};
