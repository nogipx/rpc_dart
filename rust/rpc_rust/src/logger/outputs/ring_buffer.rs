// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use super::LogOutput;
use crate::logger::{LogFilter, LogRecord, LogRecordKind};
use std::{collections::VecDeque, sync::Mutex};

pub struct RingBufferOutput {
    pub max_entries: usize,
    pub scope_filter: Option<String>,
    records: Mutex<VecDeque<LogRecord>>,
}
impl RingBufferOutput {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            scope_filter: None,
            records: Mutex::new(VecDeque::new()),
        }
    }
    pub fn entries(&self) -> Vec<LogRecord> {
        self.records.lock().unwrap().iter().cloned().collect()
    }
    pub fn len(&self) -> usize {
        self.records.lock().unwrap().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn clear(&self) {
        self.records.lock().unwrap().clear();
    }
    pub fn query(&self, filter: &LogFilter, limit: usize) -> Vec<LogRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !matches!(r.kind, LogRecordKind::SpanStart) && filter.matches(r))
            .take(limit)
            .cloned()
            .collect()
    }
}
impl Default for RingBufferOutput {
    fn default() -> Self {
        Self::new(1000)
    }
}
impl LogOutput for RingBufferOutput {
    fn scope_filter(&self) -> Option<&str> {
        self.scope_filter.as_deref()
    }
    fn write(&self, r: &LogRecord) {
        if self.max_entries == 0 {
            return;
        }
        let mut records = self.records.lock().unwrap();
        if records.len() == self.max_entries {
            records.pop_front();
        }
        records.push_back(r.clone());
    }
}
