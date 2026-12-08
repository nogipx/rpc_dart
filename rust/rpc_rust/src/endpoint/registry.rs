// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{RpcResponderContract, Status, contracts::responder::Method};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

#[derive(Default)]
struct RegisteredServices {
    names: Vec<String>,
    methods: HashMap<String, Method>,
}
/// A live registry. Replacing a service affects calls admitted after the change.
#[derive(Clone, Default)]
pub struct RpcServiceRegistry(Arc<RwLock<RegisteredServices>>);
impl RpcServiceRegistry {
    pub fn register(&self, contract: RpcResponderContract) -> Result<(), Status> {
        let names = match contract.service_name {
            Some(name) => vec![name],
            None => {
                let mut names: Vec<_> = contract
                    .methods
                    .keys()
                    .filter_map(|path| {
                        path.strip_prefix('/')?
                            .split_once('/')
                            .map(|(name, _)| name.to_owned())
                    })
                    .collect();
                names.sort();
                names.dedup();
                names
            }
        };
        let mut registry = self.0.write().unwrap();
        if let Some(name) = names.iter().find(|name| registry.names.contains(name)) {
            return Err(Status::new(
                13,
                format!("Service {name} is already registered"),
            ));
        }
        registry.names.extend(names);
        registry.methods.extend(contract.methods);
        Ok(())
    }
    pub fn unregister(&self, service: &str) {
        let mut registry = self.0.write().unwrap();
        registry.names.retain(|name| name != service);
        registry.methods.retain(|p, _| {
            p.trim_start_matches('/')
                .split_once('/')
                .is_none_or(|(s, _)| s != service)
        });
    }
    pub(super) fn get(&self, path: &str) -> Option<Method> {
        self.0.read().unwrap().methods.get(path).cloned()
    }
    pub(super) fn counts(&self) -> (Vec<String>, usize) {
        let registry = self.0.read().unwrap();
        (registry.names.clone(), registry.methods.len())
    }
    pub fn method_paths(&self) -> Vec<String> {
        let mut paths: Vec<_> = self.0.read().unwrap().methods.keys().cloned().collect();
        paths.sort();
        paths
    }
}
