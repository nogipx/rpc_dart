// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use super::{LogRecord, LogRecordKind, RpcLogLevel};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LogFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_level: Option<RpcLogLevel>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub scopes: BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub tags: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}
impl LogFilter {
    pub fn matches(&self, r: &LogRecord) -> bool {
        let (level, tag, request_id) = match r.kind {
            LogRecordKind::Event => (r.level, r.tag.as_ref(), r.request_id.as_ref()),
            _ => (RpcLogLevel::Info, None, None),
        };
        self.min_level.is_none_or(|v| level >= v)
            && (self.scopes.is_empty() || self.scopes.iter().any(|s| r.scope.starts_with(s)))
            && (self.tags.is_empty() || tag.is_some_and(|t| self.tags.contains(t)))
            && self
                .trace_id
                .as_ref()
                .is_none_or(|s| Some(s) == r.trace_id.as_ref())
            && self
                .request_id
                .as_ref()
                .is_none_or(|s| Some(s) == request_id)
    }
}
