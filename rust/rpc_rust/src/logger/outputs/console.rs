// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use super::LogOutput;
use crate::logger::{LogRecord, LogRecordKind, LogSpanStatus, RpcLogLevel};

#[derive(Clone, Copy)]
pub enum ConsoleFormat {
    Compact,
    Pretty,
    Json,
}
pub struct ConsoleOutput(pub ConsoleFormat);
impl ConsoleOutput {
    pub fn escape_line(text: &str) -> String {
        crate::rpc_peer_text(text, false, None)
    }

    pub fn with_options(self, colored: bool, scope_filter: Option<String>) -> impl LogOutput {
        ScopedConsole {
            output: self,
            colored,
            scope_filter,
        }
    }

    /// Render a console record with UTC timestamps. Span starts are only printed in pretty mode.
    pub fn format_record(&self, r: &LogRecord, colored: bool) -> Option<String> {
        use std::fmt::Write;
        if matches!(self.0, ConsoleFormat::Json) {
            return (!matches!(r.kind, LogRecordKind::SpanStart)).then(|| r.to_json().to_string());
        }
        let ms = r.timestamp_micros / 1000;
        let time = format!(
            "{:02}:{:02}:{:02}.{:03}",
            ms / 3600000 % 24,
            ms / 60000 % 60,
            ms / 1000 % 60,
            ms % 1000
        );
        let scope = Self::escape_line(&r.scope);
        let message = Self::escape_line(&r.message);
        let (compact, tag, color) = match r.level {
            RpcLogLevel::Internal => ("INT", "INTR", 90),
            RpcLogLevel::Trace => ("TRA", "TRCE", 37),
            RpcLogLevel::Debug => ("DEB", "DEBG", 36),
            RpcLogLevel::Info => ("INF", "INFO", 32),
            RpcLogLevel::Warning => ("WAR", "WARN", 33),
            RpcLogLevel::Error => ("ERR", "ERRO", 31),
            RpcLogLevel::Fatal => ("FAT", "FATL", 35),
        };
        if matches!(self.0, ConsoleFormat::Compact) {
            return match r.kind {
                LogRecordKind::Event => Some(format!("{time} {compact} {scope}: {message}")),
                LogRecordKind::SpanStart => None,
                LogRecordKind::Span {
                    status,
                    duration_micros,
                } => {
                    let status = if status == LogSpanStatus::Ok {
                        "OK"
                    } else {
                        "ERR"
                    };
                    Some(format!(
                        "{time} SPN {scope}.{message} {}ms {status}",
                        duration_micros / 1000
                    ))
                }
            };
        }
        let id = r
            .span_id
            .as_deref()
            .unwrap_or("")
            .chars()
            .take(6)
            .collect::<String>();
        let (mut line, color) = match r.kind {
            LogRecordKind::Event => {
                let mut line = format!("[{time}] {tag}");
                if !id.is_empty() {
                    let _ = write!(line, " {}", Self::escape_line(&id));
                }
                if !scope.is_empty() {
                    let _ = write!(line, " {scope}");
                }
                if let Some(tag) = &r.tag {
                    let _ = write!(line, " [{}]", Self::escape_line(tag));
                }
                let _ = write!(line, "  {message}");
                (line, color)
            }
            LogRecordKind::SpanStart => (
                format!(
                    "[{time}] SPAN {} >> {scope}.{message}",
                    Self::escape_line(&id)
                ),
                36,
            ),
            LogRecordKind::Span {
                status,
                duration_micros,
            } => {
                let (status, color) = if status == LogSpanStatus::Ok {
                    ("ok", 36)
                } else {
                    ("ERROR", 31)
                };
                (
                    format!(
                        "[{time}] SPAN {} {scope}.{message} {}ms [{status}]",
                        Self::escape_line(&id),
                        duration_micros / 1000
                    ),
                    color,
                )
            }
        };
        if !matches!(r.kind, LogRecordKind::SpanStart) {
            if let Some(trace) = &r.trace_id {
                let _ = write!(line, "  trace={}", Self::escape_line(trace));
            }
            for (key, value) in &r.data {
                let key = Self::escape_line(key);
                let text = if let Some(s) = value.as_str() {
                    Self::escape_line(s)
                } else {
                    Self::escape_line(&value.to_string())
                };
                if value.is_string() && text.contains(' ') {
                    let _ = write!(line, " {key}=\"{text}\"");
                } else {
                    let _ = write!(line, " {key}={text}");
                }
            }
            if let Some(error) = &r.error {
                let _ = write!(line, "  err={}", Self::escape_line(error));
            }
        }
        if colored {
            line = format!("\x1b[{color}m{line}\x1b[0m");
        }
        if matches!(r.kind, LogRecordKind::Event)
            && let Some(stack) = &r.stack_trace
        {
            let _ = write!(line, "\n  {}", Self::escape_line(stack));
        }
        Some(line)
    }
    fn write_record(&self, record: &LogRecord, colored: bool) {
        if let Some(line) = self.format_record(record, colored) {
            #[cfg(not(target_arch = "wasm32"))]
            eprintln!("{line}");
            #[cfg(target_arch = "wasm32")]
            console_log(&line);
        }
    }
}
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = log)]
    fn console_log(message: &str);
}

impl Default for ConsoleOutput {
    fn default() -> Self {
        Self(ConsoleFormat::Pretty)
    }
}
struct ScopedConsole {
    output: ConsoleOutput,
    colored: bool,
    scope_filter: Option<String>,
}
impl LogOutput for ScopedConsole {
    fn scope_filter(&self) -> Option<&str> {
        self.scope_filter.as_deref()
    }
    fn write(&self, record: &LogRecord) {
        self.output.write_record(record, self.colored);
    }
}
impl LogOutput for ConsoleOutput {
    fn write(&self, r: &LogRecord) {
        self.write_record(r, true);
    }
}
