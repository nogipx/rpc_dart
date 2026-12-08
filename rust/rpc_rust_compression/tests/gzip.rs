// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use rpc_rust::RpcGrpcCompression;
use rpc_rust_compression::RpcGzipCodec;

#[test]
fn gzip_is_per_message_and_bounds_the_expanded_payload() {
    assert_eq!(RpcGrpcCompression::accept_encoding_header(), "identity");
    RpcGzipCodec::register();
    RpcGzipCodec::register();
    assert_eq!(
        RpcGrpcCompression::accept_encoding_header(),
        "identity,gzip"
    );
    let large = vec![42; 12000];
    let payload = RpcGrpcCompression::compress_if_smaller(&large, Some("GZip")).unwrap();
    assert!(payload.len() < large.len() / 2);
    assert_eq!(
        RpcGrpcCompression::decompress(&payload, "gzip", large.len()).unwrap(),
        large
    );
    assert_eq!(
        RpcGrpcCompression::decompress(&payload, "gzip", large.len() - 1)
            .unwrap_err()
            .code,
        8
    );
    assert!(matches!(
        RpcGrpcCompression::compress_if_smaller(b"small", Some("gzip")).unwrap(),
        std::borrow::Cow::Borrowed(_)
    ));
}
