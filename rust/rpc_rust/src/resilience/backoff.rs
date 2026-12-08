// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use std::time::Duration;

pub trait RpcBackoffPolicy: Send + Sync {
    fn delay_for(&self, attempt: u32) -> Duration;
}
pub struct RpcFixedBackoff(pub Duration);
impl RpcBackoffPolicy for RpcFixedBackoff {
    fn delay_for(&self, _: u32) -> Duration {
        self.0
    }
}
pub struct RpcExponentialBackoff {
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub jitter: bool,
}
impl Default for RpcExponentialBackoff {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(60),
            jitter: true,
        }
    }
}
impl RpcBackoffPolicy for RpcExponentialBackoff {
    fn delay_for(&self, attempt: u32) -> Duration {
        let capped = self
            .base_delay
            .saturating_mul(1 << attempt.min(30))
            .min(self.max_delay);
        if self.jitter {
            capped.mul_f64(fastrand::f64())
        } else {
            capped
        }
    }
}
