// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
// The mobile loader evaluates classic JS and calls these three entry points.
async function compile(bytes) {
    const module = await WebAssembly.compile(bytes);
    return {
        async instantiate() {
            widletGuestBindings.initSync({ module });
            return { invokeMain() { widletGuestBindings.start_rpc(); } };
        }
    };
}
