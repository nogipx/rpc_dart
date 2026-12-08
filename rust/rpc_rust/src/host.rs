// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::{
    Client, Endpoint, LogScope, RpcCallerEndpoint, RpcDrainHandle, RpcLogLevel,
    RpcResponderEndpoint, Status,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

pub type RpcResponderMode =
    Arc<dyn Fn(&mut RpcResponderEndpoint) -> Result<(), Status> + Send + Sync>;
pub type RpcPeerMode =
    Arc<dyn Fn(&RpcCallerEndpoint, &mut RpcResponderEndpoint) -> Result<(), Status> + Send + Sync>;
pub enum RpcServerMode {
    Responder(RpcResponderMode),
    Peer(RpcPeerMode),
}
struct Entry {
    client: Client,
    drain: RpcDrainHandle,
    on_release: Option<Box<dyn FnOnce() + Send>>,
}
#[derive(Default)]
struct Connections {
    live: BTreeMap<u64, Entry>,
    next_id: u64,
    stopped: bool,
    warned: bool,
}
struct Inner {
    mode: RpcServerMode,
    max_connections: Option<usize>,
    log: LogScope,
    compression: bool,
    connections: Mutex<Connections>,
}
impl Inner {
    fn release(&self, id: u64) -> bool {
        let entry = self.connections.lock().unwrap().live.remove(&id);
        if let Some(entry) = entry {
            entry.client.0.close(Status::closed());
            if let Some(callback) = entry.on_release
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)).is_err()
            {
                self.log.log(RpcLogLevel::Warning, || {
                    "Connection release callback panicked".into()
                });
            }
            true
        } else {
            false
        }
    }
}
impl Drop for Inner {
    fn drop(&mut self) {
        let ids: Vec<_> = self
            .connections
            .get_mut()
            .unwrap()
            .live
            .keys()
            .copied()
            .collect();
        for id in ids {
            self.release(id);
        }
    }
}
#[derive(Clone)]
pub struct RpcConnectionHost(Arc<Inner>);
impl RpcConnectionHost {
    pub fn new(
        mode: RpcServerMode,
        max_connections: Option<usize>,
        compression: bool,
        log: LogScope,
    ) -> Self {
        Self(Arc::new(Inner {
            mode,
            max_connections,
            log,
            compression,
            connections: Default::default(),
        }))
    }
    pub fn len(&self) -> usize {
        self.0.connections.lock().unwrap().live.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn endpoints(&self) -> Vec<(u64, RpcCallerEndpoint)> {
        self.0
            .connections
            .lock()
            .unwrap()
            .live
            .iter()
            .map(|(id, e)| (*id, RpcCallerEndpoint::fixed(e.client.clone())))
            .collect()
    }
    pub fn admit(&self, pending: usize) -> bool {
        let mut state = self.0.connections.lock().unwrap();
        let allowed = !state.stopped
            && self
                .0
                .max_connections
                .is_none_or(|n| state.live.len().saturating_add(pending) < n);
        let warn = !state.stopped && !allowed && !state.warned;
        state.warned = !allowed;
        drop(state);
        if warn {
            self.0.log.log(RpcLogLevel::Warning, || {
                "Refusing connections at capacity".into()
            });
        }
        allowed
    }
    pub fn serve(
        &self,
        mut endpoint: Endpoint,
        label: Option<String>,
        on_release: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<u64, Status> {
        endpoint.set_logger(self.0.log.clone());
        endpoint.set_debug_label(label);
        endpoint.set_compression_enabled(self.0.compression);
        let mut responder = RpcResponderEndpoint::new();
        let id = {
            let mut state = self.0.connections.lock().unwrap();
            if state.stopped {
                return Err(Status::closed());
            }
            if self
                .0
                .max_connections
                .is_some_and(|n| state.live.len() >= n)
            {
                return Err(Status::at_capacity("Connection limit reached"));
            }
            let id = state.next_id;
            state.next_id = id
                .checked_add(1)
                .ok_or_else(|| Status::limit("Connection id space exhausted"))?;
            state.live.insert(
                id,
                Entry {
                    client: endpoint.client(),
                    drain: responder.drain_handle(),
                    on_release,
                },
            );
            id
        };
        let registration =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &self.0.mode {
                RpcServerMode::Responder(register) => register(&mut responder),
                RpcServerMode::Peer(register) => register(&endpoint.caller(), &mut responder),
            }))
            .unwrap_or_else(|_| Err(Status::new(13, "Service registration panicked")));
        if let Err(error) = registration {
            self.release(id);
            return Err(error);
        }
        let host = Arc::downgrade(&self.0);
        crate::runtime::spawn(async move {
            let _ = responder.serve(&mut endpoint).await;
            if let Some(host) = host.upgrade() {
                host.release(id);
            }
        });
        Ok(id)
    }
    pub fn release(&self, id: u64) -> bool {
        self.0.release(id)
    }
    pub async fn stop(&self, drain_timeout: Option<Duration>) {
        let endpoints: Vec<_> = {
            let mut state = self.0.connections.lock().unwrap();
            state.stopped = true;
            state
                .live
                .iter()
                .map(|(&id, e)| (id, e.drain.clone()))
                .collect()
        };
        if let Some(budget) = drain_timeout {
            for (_, d) in &endpoints {
                d.mark_draining();
            }
            futures_util::future::join_all(endpoints.iter().map(|(_, d)| d.drain(budget))).await;
        }
        for (id, _) in endpoints {
            self.release(id);
        }
    }
}
