// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
//! Stdio peer for the Dart transport conformance contract.
use futures_util::{StreamExt, stream};
use rpc_rust::{
    Endpoint, GrpcHealthCheckContract, GrpcHealthCheckRequest, GrpcHealthServiceStatus,
    GrpcServingStatus, Role, RpcBadRequest, RpcCallerEndpoint, RpcContext, RpcErrorDetail,
    RpcFieldViolation, RpcResponderContract, RpcResponderEndpoint, Status, rpc_contract,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Empty {}
#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Request {
    id: i64,
    reply: usize,
    items: Vec<Empty>,
}
#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Reply {
    id: i64,
    items: Vec<Empty>,
}

rpc_contract! {
    Conformance("Conformance") {
        UNARY: Unary("cborUnary",Request)->Reply,
        COLLECT: ClientStreaming("cborClientStream",Request)->Reply,
        WATCH: ServerStreaming("cborServerStream",Request)->Reply,
        CHAT: Bidirectional("cborBidi",Request)->Reply,
    }
}
fn request(id: i64) -> Request {
    Request {
        id,
        items: vec![Empty {}; 2],
        reply: 3,
    }
}
fn answer(q: Request) -> Result<Reply, Status> {
    if q.reply > 1024 {
        return Err(Status::new(3, "Reply size out of range").with_details(vec![
            RpcErrorDetail::BadRequest(RpcBadRequest {
                violations: vec![RpcFieldViolation {
                    field: "reply".into(),
                    description: "Must be at most 1024".into(),
                }],
            }),
        ]));
    }
    Ok(Reply {
        id: q.id,
        items: vec![Empty {}; q.reply],
    })
}
fn responders() -> Result<RpcResponderEndpoint, Status> {
    let mut c = RpcResponderContract::new();
    c.add_unary_method(Conformance::UNARY, |q, _| async move { answer(q) })?;
    c.add_server_stream_method(Conformance::WATCH, |q, _| stream::iter([answer(q)]))?;
    c.add_client_stream_method(Conformance::COLLECT, |mut requests, _| async move {
        let mut last = None;
        while let Some(q) = requests.next().await {
            last = Some(answer(q?)?);
        }
        last.ok_or_else(|| Status::new(3, "no request"))
    })?;
    c.add_bidirectional_method(Conformance::CHAT, |requests, _| {
        requests.map(|q| answer(q?))
    })?;
    let mut endpoint = RpcResponderEndpoint::new();
    endpoint.register_service_contract(c)?;
    let health = GrpcHealthServiceStatus::new();
    health.set_status("", GrpcServingStatus::Serving);
    endpoint.register_service_contract(GrpcHealthCheckContract::contract(health))?;
    Ok(endpoint)
}
async fn check_dart(client: RpcCallerEndpoint) -> Result<(), Status> {
    let first = request(11);
    let second = request(12);
    let ctx = RpcContext::default;
    assert!(client.ping(ctx()).await?.responder_timestamp.is_some());
    let health = client
        .call_unary(
            GrpcHealthCheckContract::CHECK,
            &GrpcHealthCheckRequest::default(),
            ctx(),
        )
        .await?;
    assert_eq!(health.status, GrpcServingStatus::Serving);
    let details = client
        .call_unary(
            rpc_rust::RpcMethod::<Request, Reply, rpc_rust::Unary>::new("/Parity/Fail"),
            &request(414),
            ctx(),
        )
        .await
        .unwrap_err();
    assert_eq!(details.retry_info().unwrap().delay_micros, 250_000);
    let large = Request {
        id: 100,
        reply: 900,
        items: vec![Empty {}; 700],
    };
    assert_eq!(
        client
            .call_unary(Conformance::UNARY, &large, ctx())
            .await?
            .items
            .len(),
        900
    );
    let responses = tokio::try_join!(
        client.call_unary(Conformance::UNARY, &first, ctx()),
        client.call_unary(Conformance::UNARY, &second, ctx())
    )?;
    assert_eq!(responses.0, answer(first)?);
    assert_eq!(responses.1, answer(second)?);
    let mut server = client
        .call_server_stream(Conformance::WATCH, &request(13), ctx())
        .await?;
    assert_eq!(server.next().await.unwrap()?, answer(request(13))?);
    assert!(server.next().await.is_none());
    let last = client
        .call_client_stream(
            Conformance::COLLECT,
            stream::iter([request(14), request(15)]),
            ctx(),
        )
        .await?;
    assert_eq!(last, answer(request(15))?);
    let (send, rx) = tokio::sync::mpsc::channel(1);
    let requests = stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|q| (q, rx)) });
    let mut bidi = client
        .call_bidirectional_stream(Conformance::CHAT, requests, ctx())
        .await?;
    for i in 0..96 {
        send.send(request(i)).await.unwrap();
        let reply = bidi
            .next()
            .await
            .expect("bidi response before half-close")?;
        assert_eq!(reply, answer(request(i))?);
    }
    drop(send);
    assert!(bidi.next().await.is_none());
    let error = client
        .call_client_stream(Conformance::COLLECT, stream::empty(), ctx())
        .await
        .unwrap_err();
    assert_eq!(error, Status::new(3, "no request"));
    Ok(())
}
async fn run() -> Result<(), Status> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let client = args.first().map(String::as_str) == Some("client");
    let role = if client { Role::Client } else { Role::Server };
    let mut endpoint = if client && args.get(1).map(String::as_str) == Some("ws") {
        rpc_rust_websocket::connect(&format!("ws://127.0.0.1:{}/rpc", args[2])).await?
    } else if let Some(transport) = args.get(1) {
        let tcp = if client {
            tokio::net::TcpStream::connect(("127.0.0.1", args[2].parse::<u16>().unwrap())).await?
        } else {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            println!("{}", listener.local_addr()?.port());
            listener.accept().await?.0
        };
        tcp.set_nodelay(true)?;
        match transport.as_str() {
            "tcp" => {
                let (r, w) = tcp.into_split();
                Endpoint::connect(r, w, role).await?
            }
            "ws" => {
                let map_err =
                    |e: tokio_tungstenite::tungstenite::Error| Status::new(14, e.to_string());
                let socket = tokio_tungstenite::accept_async(tcp)
                    .await
                    .map_err(map_err)?;
                rpc_rust_websocket::from_websocket(socket, role).await?
            }
            _ => return Err(Status::new(3, "Unsupported test transport")),
        }
    } else {
        Endpoint::connect(tokio::io::stdin(), tokio::io::stdout(), role).await?
    };
    endpoint.set_compression_enabled(true);
    if client {
        return check_dart(endpoint.caller()).await;
    }
    match responders()?.serve(&mut endpoint).await {
        Err(e) if e.code == 14 => Ok(()),
        result => result,
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("fixtures") {
        let input: serde_json::Value = serde_json::from_reader(std::io::stdin().lock())?;
        let corpus: Vec<Vec<u8>> = serde_json::from_value(input["cbor"].clone())?;
        let canonical = corpus
            .iter()
            .map(|bytes| rpc_rust::cbor::encode_value(&rpc_rust::cbor::decode_value(bytes, None)?))
            .collect::<Result<Vec<_>, Status>>()?;
        let record: rpc_rust::LogRecord = serde_json::from_value(input["record"].clone())?;
        let policy = rpc_rust::RpcSecurityPolicy::from_map(
            input["policy"].as_object().ok_or("missing policy")?,
        );
        let timeout = input["timeout"]
            .as_str()
            .and_then(rpc_rust::Metadata::parse_grpc_timeout)
            .ok_or("invalid timeout")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let metrics = runtime.block_on(async {
            let (endpoint, _peer) = Endpoint::pair(Default::default()).await?;
            Ok::<_, Status>(endpoint.caller().metrics())
        })?;
        println!(
            "{}",
            serde_json::json!({"record":record.to_json(),"policy":policy.to_map(),"timeout":rpc_rust::Metadata::encode_grpc_timeout(timeout),"callerMetrics":metrics,"cbor":canonical})
        );
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result =
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(30), run()).await });
    // Terminal stdin uses a blocking thread. The parent owns the other pipe end.
    runtime.shutdown_timeout(Duration::from_millis(100));
    Ok(result??)
}
