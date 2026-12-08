// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::{
    RpcBackoffPolicy, RpcCallDirection, RpcCallInfo, RpcExponentialBackoff, RpcInterceptor,
    RpcInterceptorFuture, RpcMethodType, RpcNext, RpcPayload, Status,
};
use std::{sync::Arc, time::Duration};

pub type RpcRetryPredicate = Arc<dyn Fn(&Status) -> bool + Send + Sync>;
pub struct RpcRetryInterceptor {
    pub max_attempts: std::num::NonZeroU32,
    pub backoff: Arc<dyn RpcBackoffPolicy>,
    pub retry_on: RpcRetryPredicate,
}
impl Default for RpcRetryInterceptor {
    fn default() -> Self {
        Self {
            max_attempts: 3.try_into().unwrap(),
            backoff: Arc::new(RpcExponentialBackoff {
                base_delay: Duration::from_millis(200),
                max_delay: Duration::from_secs(5),
                jitter: true,
            }),
            retry_on: Arc::new(|e| e.code == 14 || e.is_pushback()),
        }
    }
}
impl RpcInterceptor for RpcRetryInterceptor {
    fn intercept(
        &self,
        call: RpcCallInfo,
        input: RpcPayload,
        next: RpcNext,
    ) -> RpcInterceptorFuture {
        if call.method_type != RpcMethodType::Unary || call.direction != RpcCallDirection::Outbound
        {
            return next(call, input);
        }
        let max = self.max_attempts.get();
        let backoff = self.backoff.clone();
        let retry_on = self.retry_on.clone();
        Box::pin(async move {
            let mut request = input.into_one().await?;
            for attempt in 0..max {
                let retry = if attempt + 1 < max {
                    request.try_clone()
                } else {
                    None
                };
                let result = next(call.clone(), RpcPayload::One(request)).await;
                let err = match result {
                    Ok(value) => return Ok(value),
                    Err(e) => e,
                };
                let Some(next_request) = retry.filter(|_| retry_on(&err)) else {
                    return Err(err);
                };
                request = next_request;
                let delay = err
                    .retry_info()
                    .filter(|d| d.delay_micros > 0)
                    .map(|d| Duration::from_micros(d.delay_micros as u64))
                    .unwrap_or_else(|| backoff.delay_for(attempt));
                if call.context.remaining_time().is_some_and(|t| t <= delay) {
                    return Err(err);
                }
                tokio::select! {
                    _ = runtime::sleep(delay) => {}
                    error = call.context.cancelled() => return Err(error),
                }
                if err.code == 14
                    && let Some(connection) = &call.context.reconnect
                {
                    let deadline = async {
                        if let Some(duration) = call.context.remaining_time() {
                            runtime::sleep(duration).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    };
                    tokio::select! {
                        _ = connection.await_reconnect() => {}
                        error = call.context.cancelled() => return Err(error),
                        _ = deadline => return Err(Status::new(4, "RPC deadline exceeded")),
                    }
                }
            }
            unreachable!("at least one attempt")
        })
    }
}
