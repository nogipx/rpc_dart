// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RpcList<T> {
    pub items: Vec<T>,
}
impl<'de, T: Deserialize<'de>> Deserialize<'de> for RpcList<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct List<T> {
            items: Option<Vec<T>>,
        }
        Ok(Self {
            items: List::deserialize(d)?.items.unwrap_or_default(),
        })
    }
}
impl<T> std::ops::Deref for RpcList<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Vec<T> {
        &self.items
    }
}
impl<T> std::ops::DerefMut for RpcList<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.items
    }
}
impl<T> From<Vec<T>> for RpcList<T> {
    fn from(items: Vec<T>) -> Self {
        Self { items }
    }
}
