// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
mod call;
use crate::{RpcCodec, Status};
pub use call::{Call, MessageReceiver, MessageSender};
pub(crate) use call::{Packet, parse_timeout, read_status};
use futures_util::{Stream, StreamExt, stream};
use std::pin::Pin;

pub type RpcStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

pub(crate) fn incoming_messages(receiver: MessageReceiver) -> RpcStream<crate::RpcValue> {
    Box::pin(stream::try_unfold(receiver, |mut rx| async move {
        Ok(rx.recv().await?.map(|bytes| (bytes.into(), rx)))
    }))
}
pub(crate) fn decoded<T: Send + 'static>(
    s: RpcStream<crate::RpcValue>,
    codec: RpcCodec<T>,
    limit: usize,
) -> RpcStream<T> {
    Box::pin(s.map(move |value| value?.into_typed(codec, limit)))
}
