// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
mod console;
mod ring_buffer;

pub use console::{ConsoleFormat, ConsoleOutput};
pub use ring_buffer::RingBufferOutput;

use super::{LogData, LogRecord};
use futures_util::future::BoxFuture;

pub trait LogOutput: Send + Sync {
    fn write(&self, record: &LogRecord);
    /// Return owned asynchronous work for an output driven by the runtime.
    fn write_async(&self, _: &LogRecord) -> Option<BoxFuture<'static, ()>> {
        None
    }
    fn dispose(&self) {}
    fn scope_filter(&self) -> Option<&str> {
        None
    }
}
pub trait LogEnricher: Send + Sync {
    fn enrich(&self, record: &LogRecord) -> LogData;
}
