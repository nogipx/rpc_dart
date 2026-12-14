#!/bin/bash
# SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
#
# SPDX-License-Identifier: MIT
set -eu
cd "$(dirname "$0")/.."
# Pigeon can exit successfully even if a nested generator failed.
stamp=.dart_tool/wasm_generation_started
touch "$stamp"
fvm dart run pigeon --input pigeons/wasm.dart
sources=macos/rpc_dart_wasm/Sources
for binding in lib/src/wasm.g.{jni,ffi}.dart; do
  if [[ ! -s "$binding" || ! "$binding" -nt "$stamp" ]]; then
    echo "Missing or stale Pigeon binding: $binding" >&2
    exit 1
  fi
done
cp "$sources/rpc_dart_wasm/Wasm.g.swift" ios/Classes/
cp "$sources/rpc_dart_wasm_objc_gen/"*.{h,m} ios/Classes/
fvm dart format lib/src/wasm*.dart tool/pigeon
