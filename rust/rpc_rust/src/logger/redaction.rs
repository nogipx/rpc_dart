// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use super::{LogData, LogRecord};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeSet;

pub struct LogRedactor {
    fields: BTreeSet<String>,
    replacement: String,
    pattern: Option<Regex>,
}
impl LogRedactor {
    pub fn new(
        fields: impl IntoIterator<Item = String>,
        replacement: impl Into<String>,
    ) -> Result<Self, regex::Error> {
        let fields: BTreeSet<_> = fields.into_iter().map(|s| s.to_ascii_lowercase()).collect();
        let pattern = if fields.is_empty() {
            None
        } else {
            let names = fields
                .iter()
                .map(|s| regex::escape(s))
                .collect::<Vec<_>>()
                .join("|");
            let expr = format!(
                r#"(?i)(^|[^a-z0-9_\-])((?:"(?:{names})"|'(?:{names})'|(?:{names}))\s*[=:]\s*)("[^"]*"|'[^']*'|(?:(?:bearer|basic|digest|negotiate|token)\s+)?[^\s,;&"'\x7d\]]+)"#
            );
            Some(Regex::new(&expr)?)
        };
        Ok(Self {
            fields,
            replacement: replacement.into(),
            pattern,
        })
    }
    pub fn redact_string(&self, s: &str) -> String {
        let Some(pattern) = &self.pattern else {
            return s.into();
        };
        pattern
            .replace_all(s, |c: &regex::Captures<'_>| {
                let value = &c[3];
                let quote = if value.starts_with('"') {
                    "\""
                } else if value.starts_with('\'') {
                    "'"
                } else {
                    ""
                };
                format!("{}{}{quote}{}{quote}", &c[1], &c[2], self.replacement)
            })
            .into_owned()
    }
    pub fn redact(&self, data: &mut LogData) {
        for (k, v) in data {
            if self.fields.contains(&k.to_ascii_lowercase()) {
                *v = Value::String(self.replacement.clone());
            } else {
                self.redact_value(v);
            }
        }
    }
    fn redact_value(&self, v: &mut Value) {
        match v {
            Value::Object(o) => self.redact(o),
            Value::Array(a) => a.iter_mut().for_each(|v| self.redact_value(v)),
            _ => {}
        }
    }
    pub(super) fn redact_record(&self, record: &mut LogRecord) {
        self.redact(&mut record.data);
        record.message = self.redact_string(&record.message);
        for field in [&mut record.error, &mut record.stack_trace]
            .into_iter()
            .flatten()
        {
            *field = self.redact_string(field);
        }
        for event in &mut record.events {
            self.redact_record(event);
        }
    }
}
