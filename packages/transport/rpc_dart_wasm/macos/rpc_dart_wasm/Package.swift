// swift-tools-version: 5.9
// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
//
// SPDX-License-Identifier: MIT

import PackageDescription

let package = Package(
    name: "rpc_dart_wasm",
    platforms: [
        .macOS("10.15")
    ],
    products: [
        .library(name: "rpc-dart-wasm", targets: ["rpc_dart_wasm"])
    ],
    dependencies: [.package(name: "FlutterFramework", path: "../FlutterFramework")],
    targets: [
        .target(name: "rpc_dart_wasm_objc_gen", publicHeadersPath: "."),
        .target(
            name: "rpc_dart_wasm",
            dependencies: [
                "rpc_dart_wasm_objc_gen",
                .product(name: "FlutterFramework", package: "FlutterFramework"),
            ],
            resources: [
                .process("PrivacyInfo.xcprivacy")
            ]
        )
    ]
)
