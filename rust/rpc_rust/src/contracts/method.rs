// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::RpcCodec;
use serde::{Serialize, de::DeserializeOwned};
use std::marker::PhantomData;

pub struct Unary;
pub struct ClientStreaming;
pub struct ServerStreaming;
pub struct Bidirectional;

/// The service/method path, call shape and codecs shared by both endpoints.
pub struct RpcMethod<Q, R, Shape, Path = &'static str> {
    pub path: Path,
    pub request: RpcCodec<Q>,
    pub response: RpcCodec<R>,
    shape: PhantomData<Shape>,
}
impl<Q, R, S, P: Copy> Copy for RpcMethod<Q, R, S, P> {}
impl<Q, R, S, P: Clone> Clone for RpcMethod<Q, R, S, P> {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            request: self.request,
            response: self.response,
            shape: PhantomData,
        }
    }
}
impl<Q, R, S, P> RpcMethod<Q, R, S, P> {
    pub const fn with_codecs(path: P, request: RpcCodec<Q>, response: RpcCodec<R>) -> Self {
        Self {
            path,
            request,
            response,
            shape: PhantomData,
        }
    }
}
impl<Q: Serialize + DeserializeOwned, R: Serialize + DeserializeOwned, S, P> RpcMethod<Q, R, S, P> {
    pub const fn new(path: P) -> Self {
        Self::with_codecs(path, RpcCodec::cbor(), RpcCodec::cbor())
    }
}

/// Declare a service's typed CBOR methods once for use by callers and responders.
///
/// ```
/// use rpc_rust::{rpc_contract, RpcResponderContract};
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize)]
/// struct Note { text: String }
///
/// rpc_contract! {
///     Notes("example.Notes") {
///         ECHO: Unary("Echo", Note) -> Note,
///     }
/// }
///
/// assert_eq!(Notes::ECHO.path, "/example.Notes/Echo");
/// let mut service = RpcResponderContract::new();
/// service.add_unary_method(Notes::ECHO, |note, _| async move { Ok(note) })?;
/// # Ok::<(), rpc_rust::Status>(())
/// ```
#[macro_export]
macro_rules! rpc_contract {
    ($vis:vis $service:ident ($name:literal) { $($method:ident : $shape:ident ($wire:literal, $req:ty) -> $resp:ty),* $(,)? }) => {
        $vis struct $service;
        impl $service {
            $($vis const $method: $crate::RpcMethod<$req,$resp,$crate::$shape> =
                $crate::RpcMethod::new(concat!("/",$name,"/",$wire));)*
        }
    };
}
