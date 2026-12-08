// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime;
use crate::core::runtime::SystemTime;
use crate::{Call, Metadata, Status, rpc::streams::parse_timeout};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
#[cfg(not(target_arch = "wasm32"))]
pub use std::time::Instant as RpcInstant;
use std::{
    any::Any,
    collections::{HashMap, HashSet},
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;
#[cfg(target_arch = "wasm32")]
pub use web_time::Instant as RpcInstant;

#[derive(Clone, Debug)]
pub struct RpcCancellationToken(watch::Sender<Option<Status>>);
impl Default for RpcCancellationToken {
    fn default() -> Self {
        Self::new()
    }
}
impl RpcCancellationToken {
    pub fn new() -> Self {
        Self(watch::channel(None).0)
    }
    pub fn cancel(&self, reason: impl Into<String>) {
        self.cancel_with(Status::new(1, reason));
    }
    pub(crate) fn cancel_with(&self, status: Status) {
        self.0.send_if_modified(|current| {
            if current.is_some() {
                false
            } else {
                *current = Some(status);
                true
            }
        });
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.borrow().is_some()
    }
    pub fn reason(&self) -> Option<String> {
        self.0.borrow().as_ref().map(|s| s.message.clone())
    }
    pub async fn cancelled(&self) -> Status {
        wait(self.0.subscribe()).await
    }
    pub fn throw_if_cancelled(&self) -> Result<(), Status> {
        self.0.borrow().clone().map_or(Ok(()), Err)
    }
}
async fn wait(mut rx: watch::Receiver<Option<Status>>) -> Status {
    rx.wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|v| v.clone())
        .unwrap_or_else(Status::closed)
}
static NEXT_KEY: AtomicU64 = AtomicU64::new(1);
pub struct RpcContextKey<T> {
    id: u64,
    pub name: String,
    ty: PhantomData<fn() -> T>,
}
impl<T> RpcContextKey<T> {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: NEXT_KEY.fetch_add(1, Ordering::Relaxed),
            name: name.into(),
            ty: PhantomData,
        }
    }
}
fn token(prefix: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static SEED: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        use std::hash::{BuildHasher, RandomState};
        RandomState::new().hash_one(SystemTime::now())
    });
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&SEED.to_be_bytes());
    bytes[8..].copy_from_slice(&NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    format!("{prefix}_{}", URL_SAFE_NO_PAD.encode(bytes))
}
fn trace_for(request: &str) -> String {
    request
        .strip_prefix("req_")
        .map(|s| format!("trace_{s}"))
        .unwrap_or_else(|| token("trace"))
}
fn credential(name: &str) -> bool {
    matches!(
        name,
        "authorization" | "proxy-authorization" | "cookie" | "x-api-key"
    )
}
pub(crate) fn timeout_header(timeout: Duration) -> String {
    let micros = timeout.as_micros().max(u128::from(!timeout.is_zero()));
    for (unit, divisor) in [
        ('u', 1),
        ('m', 1_000),
        ('S', 1_000_000),
        ('M', 60_000_000),
        ('H', 3_600_000_000),
    ] {
        let n = micros / divisor;
        if n <= 99_999_999 {
            return format!("{n}{unit}");
        }
    }
    "99999999H".into()
}
#[derive(Clone)]
pub struct RpcContext {
    pub(crate) reconnect: Option<crate::RpcReconnectOutcome>,
    pub(crate) direct: bool,
    pub log: crate::LogScope,
    pub call_scope: Option<crate::RpcCallScope>,
    pub metadata: Metadata,
    pub request_id: String,
    pub trace_id: Option<String>,
    pub deadline: Option<RpcInstant>,
    pub cancellation_token: Option<RpcCancellationToken>,
    clock: Arc<dyn Fn() -> RpcInstant + Send + Sync>,
    values: HashMap<u64, Arc<dyn Any + Send + Sync>>,
    credentials: HashSet<String>,
}
impl Default for RpcContext {
    fn default() -> Self {
        Self {
            direct: false,
            reconnect: None,
            log: crate::LogScope::noop(),
            call_scope: None,
            metadata: Metadata::default(),
            request_id: token("req"),
            trace_id: None,
            deadline: None,
            cancellation_token: None,
            clock: Arc::new(RpcInstant::now),
            values: HashMap::new(),
            credentials: HashSet::new(),
        }
    }
}
impl RpcContext {
    pub fn with_headers(headers: impl IntoIterator<Item = (String, String)>) -> Self {
        Self::default().with_additional_headers(headers)
    }
    pub fn with_additional_headers(
        mut self,
        headers: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        for (name, value) in headers {
            self = self.with_header(&name, &value);
        }
        self
    }
    pub fn is_valid(&self) -> bool {
        !self.is_expired() && !self.is_cancelled()
    }
    pub fn with_log(mut self, scope: crate::LogScope) -> Self {
        self.log = scope;
        self
    }
    pub fn require_call_scope(&self) -> Result<&crate::RpcCallScope, Status> {
        self.call_scope
            .as_ref()
            .ok_or_else(|| Status::invalid("No responder call scope on this context"))
    }
    pub(crate) fn incoming(call: &Call) -> Self {
        let token = RpcCancellationToken::new();
        let incoming = token.clone();
        let closed = call.receiver.closed.clone();
        runtime::spawn(async move {
            let status = wait(closed).await;
            incoming.cancel_with(if status.code == 0 {
                Status::new(1, "Call completed")
            } else {
                status
            });
        });
        Self::from_metadata(&call.metadata, token)
    }
    pub fn from_metadata(metadata: &Metadata, token: RpcCancellationToken) -> Self {
        let mut ctx = Self::default();
        for (k, v) in &metadata.headers {
            if k.starts_with(':')
                || matches!(k.as_str(), "content-type" | "te")
                || (k.starts_with("grpc-")
                    && !matches!(
                        k.as_str(),
                        "grpc-timeout" | "grpc-encoding" | "grpc-accept-encoding"
                    ))
            {
                continue;
            }
            if let Some((_, previous)) = ctx.metadata.headers.iter_mut().find(|(key, _)| key == k) {
                previous.push(',');
                previous.push_str(v);
            } else {
                ctx = ctx.with_header(k, v);
            }
        }
        if let Some(id) = ctx.metadata.get("x-request-id").filter(|v| !v.is_empty()) {
            ctx.request_id = id.into();
        }
        ctx.trace_id = Some(
            ctx.metadata
                .get("x-trace-id")
                .map(str::to_owned)
                .unwrap_or_else(|| trace_for(&ctx.request_id)),
        );
        ctx.cancellation_token = Some(token);
        if let Some(d) = ctx.metadata.get("grpc-timeout").and_then(parse_timeout) {
            ctx = ctx.with_timeout(d);
        }
        ctx
    }
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        let name = name.trim().to_ascii_lowercase();
        if !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.-".contains(&c))
            && !value.contains(['\n', '\r', '\0'])
        {
            self.metadata.set(&name, value);
        }
        self
    }
    pub fn get_header(&self, name: &str) -> Option<&str> {
        self.metadata.get(&name.trim().to_ascii_lowercase())
    }
    pub fn with_bearer_auth(self, token: &str) -> Self {
        self.with_header("authorization", &format!("Bearer {token}"))
    }
    pub fn with_basic_auth(self, username: &str, password: &str) -> Self {
        self.with_header(
            "authorization",
            &format!(
                "Basic {}",
                STANDARD.encode(format!("{username}:{password}"))
            ),
        )
    }
    pub fn with_api_key(mut self, key: &str, name: &str) -> Self {
        self.credentials.insert(name.trim().to_ascii_lowercase());
        self.with_header(name, key)
    }
    pub fn with_trace_id(mut self, id: impl Into<String>) -> Self {
        self.trace_id = Some(id.into());
        self
    }
    pub fn with_request_id(mut self, id: impl Into<String>) -> Self {
        self.request_id = id.into();
        self
    }
    pub fn generate_trace_id() -> String {
        token("trace")
    }
    pub fn with_value<T: Any + Send + Sync>(mut self, key: &RpcContextKey<T>, value: T) -> Self {
        self.values.insert(key.id, Arc::new(value));
        self
    }
    pub fn get_value<T: Any + Send + Sync>(&self, key: &RpcContextKey<T>) -> Option<&T> {
        self.values.get(&key.id)?.downcast_ref()
    }
    pub fn with_clock(mut self, clock: impl Fn() -> RpcInstant + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }
    pub fn with_deadline(mut self, deadline: RpcInstant) -> Self {
        self.deadline = Some(deadline);
        self
    }
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.deadline = (self.clock)().checked_add(timeout);
        self
    }
    pub fn remaining_time(&self) -> Option<Duration> {
        self.deadline
            .map(|d| d.saturating_duration_since((self.clock)()))
    }
    pub fn is_expired(&self) -> bool {
        self.remaining_time() == Some(Duration::ZERO)
    }
    pub fn with_cancellation(mut self, token: RpcCancellationToken) -> Self {
        self.cancellation_token = Some(token);
        self
    }
    pub fn is_cancelled(&self) -> bool {
        self.check_cancelled().is_err()
    }
    fn check_cancelled(&self) -> Result<(), Status> {
        if let Some(t) = &self.cancellation_token {
            t.throw_if_cancelled()?;
        }
        Ok(())
    }
    pub async fn cancelled(&self) -> Status {
        match &self.cancellation_token {
            Some(t) => t.cancelled().await,
            None => std::future::pending().await,
        }
    }
    pub fn sanitized(&self) -> Self {
        let mut clean = Self::default().with_trace_id(
            self.trace_id
                .clone()
                .unwrap_or_else(|| "sanitized-trace".into()),
        );
        for (k, v) in &self.metadata.headers {
            if !credential(k) && !self.credentials.contains(k) {
                clean = clean.with_header(k, v);
            }
        }
        clean
    }
    pub fn forward(
        &self,
        headers: impl IntoIterator<Item = (String, String)>,
        timeout: Option<Duration>,
    ) -> Self {
        let mut next = self.clone();
        next.metadata
            .headers
            .retain(|(k, _)| !credential(k) && !self.credentials.contains(k));
        next.credentials.clear();
        next.request_id = token("req");
        next.trace_id = Some(
            self.trace_id
                .clone()
                .unwrap_or_else(Self::generate_trace_id),
        );
        for (k, v) in headers {
            next = next.with_header(&k, &v);
        }
        if let Some(d) = timeout.and_then(|t| (self.clock)().checked_add(t)) {
            next.deadline = Some(next.deadline.map_or(d, |old| old.min(d)));
        }
        next
    }
    pub(crate) async fn open(&self, client: &crate::Client, path: &str) -> Result<Call, Status> {
        self.open_with_end(client, path, false).await
    }
    pub fn outgoing_metadata(&self) -> Result<Metadata, Status> {
        self.check_cancelled()?;
        let mut meta = self.metadata.clone();
        meta.headers.retain(|(k, _)| {
            !k.starts_with("x-rpc-")
                && !matches!(
                    k.as_str(),
                    "content-type"
                        | "te"
                        | "user-agent"
                        | "grpc-timeout"
                        | "grpc-status"
                        | "grpc-message"
                        | "grpc-status-details-bin"
                )
        });
        for (k, v) in &meta.headers {
            crate::RpcHeaders::check_user_header(k, v)?;
        }
        meta.set("x-request-id", &self.request_id);
        meta.set(
            "x-trace-id",
            self.trace_id
                .clone()
                .unwrap_or_else(|| trace_for(&self.request_id)),
        );
        if let Some(d) = self.remaining_time() {
            if d.is_zero() {
                return Err(Status::new(4, "RPC deadline exceeded"));
            }
            meta.set("grpc-timeout", timeout_header(d));
        }
        Ok(meta)
    }
    pub(crate) async fn open_with_end(
        &self,
        client: &crate::Client,
        path: &str,
        end: bool,
    ) -> Result<Call, Status> {
        let meta = self.outgoing_metadata()?;
        let deadline = async {
            if let Some(duration) = self.remaining_time() {
                runtime::sleep(duration).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let call = tokio::select! {
            result = client.open_inner(path, meta, end) => result?,
            error = self.cancelled() => return Err(error),
            _ = deadline => return Err(Status::new(4, "RPC deadline exceeded")),
        };
        if self.cancellation_token.is_some() {
            let ctx = self.clone();
            let id = call.sender.id;
            let conn = Arc::downgrade(&client.0);
            let mut closed = call.receiver.closed.clone();
            runtime::spawn(async move {
                let status = tokio::select! {
                    _ = closed.wait_for(Option::is_some) => return,
                    status = ctx.cancelled() => status,
                };
                if let Some(conn) = conn.upgrade() {
                    conn.terminate(id, &closed, status);
                }
            });
        }
        Ok(call)
    }
}
