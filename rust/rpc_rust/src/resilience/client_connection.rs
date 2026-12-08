// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use crate::core::runtime::SystemTime;
use crate::{
    Client, Endpoint, RpcBackoffPolicy, RpcCallerEndpoint, RpcCancellationToken, RpcContext,
    RpcEndpointPingResult, RpcErrorDetail, RpcExponentialBackoff, RpcInstant, RpcResponderEndpoint,
    RpcRetryPredicate, Status, core::runtime,
};
use futures_util::{FutureExt, future::BoxFuture};
use std::{
    future::{Future, pending},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Clone, Copy, Default)]
pub struct RpcReconnectPolicy;
impl RpcReconnectPolicy {
    pub fn should_reconnect(&self, cause: &Status) -> bool {
        cause.code == 14 || cause.is_pushback()
    }
    pub fn delay_for(&self, cause: &Status, backoff: Duration) -> Duration {
        cause
            .details
            .iter()
            .fold(backoff, |delay, detail| match detail {
                RpcErrorDetail::RetryInfo(info) if info.delay_micros > 0 => {
                    delay.max(Duration::from_micros(info.delay_micros as u64))
                }
                _ => delay,
            })
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RpcClientConnectionState {
    #[default]
    Idle,
    Connecting {
        attempt: u32,
    },
    Online,
    Offline,
    Disconnected,
    Suspended,
}
#[derive(Clone, Debug, Default)]
pub struct RpcClientConnectionMetrics {
    pub state: RpcClientConnectionState,
    pub is_connected: bool,
    pub is_suspended: bool,
    pub is_disposed: bool,
    pub connect_attempts: u64,
    pub successful_connections: u64,
    pub failed_attempts: u64,
    pub connection_drops: u64,
    pub reconnect_attempts: u32,
    pub opened_at: Option<SystemTime>,
    pub last_attempt_duration: Option<Duration>,
    pub last_round_trip: Option<Duration>,
    pub last_error: Option<Status>,
    pub reconnect_delay: Option<Duration>,
}
pub struct RpcClientConnectionOptions {
    pub backoff: Arc<dyn RpcBackoffPolicy>,
    pub reconnect_policy: Option<RpcReconnectPolicy>,
    pub should_reconnect: Option<RpcRetryPredicate>,
    pub max_attempts: Option<u32>,
    pub connect_timeout: Option<Duration>,
    pub stable_after: Duration,
    pub ping_interval: Option<Duration>,
    pub ping_timeout: Duration,
    pub responder: Arc<RpcResponderEndpoint>,
}
impl Default for RpcClientConnectionOptions {
    fn default() -> Self {
        Self {
            backoff: Arc::new(RpcExponentialBackoff::default()),
            reconnect_policy: None,
            should_reconnect: None,
            max_attempts: None,
            connect_timeout: Some(Duration::from_secs(30)),
            stable_after: Duration::from_secs(5),
            ping_interval: None,
            ping_timeout: Duration::from_secs(10),
            responder: Arc::new(RpcResponderEndpoint::new()),
        }
    }
}
type Factory =
    Arc<dyn Fn(RpcCancellationToken) -> BoxFuture<'static, Result<Endpoint, Status>> + Send + Sync>;
type Pong = Result<RpcEndpointPingResult, Status>;
enum Action {
    Connect,
    Force,
    Suspend(bool),
    Resume,
    Disconnect,
    Dispose,
}
enum Command {
    Control(Action, oneshot::Sender<()>),
    Ping(oneshot::Sender<Pong>),
}
enum Event {
    Open(Result<Endpoint, Status>),
    Retry,
    Drop(Status),
    Heartbeat,
    Pong(Pong),
    Command(Option<Command>),
}

/// Owns the transport factory and keeps the same typed caller across connections.
/// A lost stream ends on its original transport. Replay is a caller middleware decision.
#[derive(Clone)]
pub struct RpcClientConnection {
    commands: mpsc::UnboundedSender<Command>,
    metrics: watch::Receiver<RpcClientConnectionMetrics>,
    caller: RpcCallerEndpoint,
}
#[derive(Clone)]
pub struct RpcReconnectOutcome {
    metrics: watch::Receiver<RpcClientConnectionMetrics>,
    source: watch::Receiver<Option<Client>>,
}
impl RpcReconnectOutcome {
    pub(crate) fn new(
        metrics: watch::Receiver<RpcClientConnectionMetrics>,
        source: watch::Receiver<Option<Client>>,
    ) -> Self {
        Self { metrics, source }
    }
    pub async fn await_reconnect(&self) -> crate::RpcHealthStatus {
        use RpcClientConnectionState as State;
        let mut metrics = self.metrics.clone();
        let baseline = metrics.borrow().clone();
        if self
            .source
            .borrow()
            .as_ref()
            .is_some_and(|c| c.0.shutdown.borrow().is_none())
        {
            return crate::RpcHealthStatus::new(
                "transport",
                crate::RpcHealthLevel::Healthy,
                "Connected",
            );
        }
        let ready = metrics
            .wait_for(|s| {
                s.successful_connections > baseline.successful_connections
                    || s.failed_attempts > baseline.failed_attempts
                    || s.is_suspended
                    || s.is_disposed
                    || matches!(s.state, State::Idle | State::Disconnected)
            })
            .await;
        let level = match ready {
            Ok(s) if s.is_disposed => crate::RpcHealthLevel::Closed,
            Ok(s) if s.is_connected => crate::RpcHealthLevel::Healthy,
            Ok(_) => crate::RpcHealthLevel::Unhealthy,
            Err(_) => crate::RpcHealthLevel::Closed,
        };
        crate::RpcHealthStatus::new("transport", level, "Reconnect attempt completed")
    }
}
impl RpcClientConnection {
    pub fn new<F, Fut>(options: RpcClientConnectionOptions, factory: F) -> Self
    where
        F: Fn(RpcCancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Endpoint, Status>> + Send + 'static,
    {
        let (commands, inbox) = mpsc::unbounded_channel();
        let (published, metrics) = watch::channel(Default::default());
        let (live, source) = watch::channel(None);
        let caller = RpcCallerEndpoint::managed(source, metrics.clone());
        let actor = Manager {
            options,
            factory: Arc::new(move |t| factory(t).boxed()),
            live,
            published,
            metrics: Default::default(),
            watermark: -1,
            opened: None,
            attempt: None,
            ping_waiters: Vec::new(),
            work: pending().boxed(),
            monitor: pending().boxed(),
            heartbeat: pending().boxed(),
            probe: None,
        };
        runtime::spawn(actor.run(inbox));
        Self {
            commands,
            metrics,
            caller,
        }
    }
    pub fn caller(&self) -> RpcCallerEndpoint {
        self.caller.clone()
    }
    pub fn metrics(&self) -> RpcClientConnectionMetrics {
        self.metrics.borrow().clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<RpcClientConnectionMetrics> {
        self.metrics.clone()
    }
    async fn control(&self, action: Action) {
        let (done, ack) = oneshot::channel();
        if self.commands.send(Command::Control(action, done)).is_ok() {
            let _ = ack.await;
        }
    }
    pub async fn connect(&self) {
        self.control(Action::Connect).await;
    }
    pub async fn force_reconnect(&self) {
        self.control(Action::Force).await;
    }
    pub async fn disconnect(&self) {
        self.control(Action::Disconnect).await;
    }
    pub async fn dispose(&self) {
        self.control(Action::Dispose).await;
    }
    pub async fn suspend(&self, disconnect: bool) {
        self.control(Action::Suspend(disconnect)).await;
    }
    pub async fn resume(&self) -> Result<(), Status> {
        self.control(Action::Resume).await;
        let metrics = self.metrics();
        if metrics.is_disposed
            || matches!(
                metrics.state,
                RpcClientConnectionState::Idle | RpcClientConnectionState::Disconnected
            )
        {
            return Ok(());
        }
        if metrics.is_connected {
            match self.ping().await {
                Ok(_) => return Ok(()),
                Err(e) if e.code == 8 => return Ok(()),
                Err(_) => {}
            }
        }
        self.await_online().await
    }
    pub async fn await_online(&self) -> Result<(), Status> {
        let mut metrics = self.subscribe();
        let ready = metrics
            .wait_for(|s| {
                s.is_connected
                    || s.is_disposed
                    || matches!(
                        s.state,
                        RpcClientConnectionState::Idle
                            | RpcClientConnectionState::Disconnected
                            | RpcClientConnectionState::Suspended
                    )
            })
            .await;
        let m = ready.map_err(|_| Status::closed())?;
        if m.is_connected {
            Ok(())
        } else {
            Err(m
                .last_error
                .clone()
                .unwrap_or_else(|| Status::new(14, "No active connection")))
        }
    }
    pub async fn ping(&self) -> Pong {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Ping(tx))
            .map_err(|_| Status::closed())?;
        rx.await.map_err(|_| Status::closed())?
    }
}
struct Manager {
    options: RpcClientConnectionOptions,
    factory: Factory,
    live: watch::Sender<Option<Client>>,
    published: watch::Sender<RpcClientConnectionMetrics>,
    metrics: RpcClientConnectionMetrics,
    watermark: i64,
    opened: Option<RpcInstant>,
    attempt: Option<(RpcCancellationToken, RpcInstant)>,
    work: BoxFuture<'static, Event>,
    monitor: BoxFuture<'static, Event>,
    heartbeat: BoxFuture<'static, Event>,
    probe: Option<BoxFuture<'static, Pong>>,
    ping_waiters: Vec<oneshot::Sender<Pong>>,
}
impl Manager {
    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Command>) {
        loop {
            let event = tokio::select! {
                cmd = inbox.recv() => Event::Command(cmd),
                e = &mut self.work => e,
                e = &mut self.monitor => e,
                e = &mut self.heartbeat => e,
                p = async { self.probe.as_mut().unwrap().await }, if self.probe.is_some() => Event::Pong(p),
            };
            let mut ack = None;
            match event {
                Event::Command(Some(Command::Control(action, done))) => {
                    self.control(action);
                    ack = Some(done);
                }
                Event::Command(Some(Command::Ping(reply))) => {
                    self.ping_waiters.push(reply);
                    self.start_ping();
                }
                Event::Command(None) => self.control(Action::Dispose),
                Event::Open(result) => {
                    if let Some((_, start)) = self.attempt.take() {
                        self.metrics.last_attempt_duration = Some(start.elapsed());
                    }
                    match result {
                        Ok(endpoint) => self.attach(endpoint),
                        Err(error) => {
                            self.metrics.failed_attempts += 1;
                            self.retry(error);
                        }
                    }
                }
                Event::Retry => self.open(),
                Event::Drop(error) => self.dropped(error),
                Event::Heartbeat => {
                    self.heartbeat = pending().boxed();
                    self.start_ping();
                }
                Event::Pong(result) => {
                    self.finish_ping(result.clone());
                    match result {
                        Ok(pong) => {
                            self.metrics.last_round_trip = Some(pong.round_trip);
                            self.schedule_ping();
                        }
                        Err(error) if error.code == 8 => self.schedule_ping(),
                        Err(error) => self.dropped(error),
                    }
                }
            }
            self.published.send_replace(self.metrics.clone());
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
            if self.metrics.is_disposed {
                break;
            }
        }
    }
    fn control(&mut self, action: Action) {
        use RpcClientConnectionState as State;
        match action {
            Action::Connect | Action::Force => {
                self.metrics.is_suspended = false;
                if self.attempt.is_some() || self.metrics.state == State::Offline {
                    return;
                }
                if matches!(action, Action::Force) {
                    self.detach();
                } else {
                    self.heartbeat = pending().boxed();
                    self.finish_ping(Err(Status::new(1, "Connection maintenance stopped")));
                }
                self.metrics.reconnect_attempts = 0;
                self.open();
            }
            Action::Disconnect | Action::Dispose => {
                self.detach();
                self.metrics.is_suspended = false;
                self.metrics.is_disposed = matches!(action, Action::Dispose);
                self.metrics.state = State::Idle;
            }
            Action::Suspend(disconnect) => {
                self.metrics.is_suspended = true;
                if let Some((token, _)) = self.attempt.take() {
                    token.cancel("Connection suspended");
                    self.work = pending().boxed();
                    if self.metrics.is_connected {
                        self.metrics.state = State::Online;
                    }
                }
                self.heartbeat = pending().boxed();
                self.finish_ping(Err(Status::new(1, "Connection suspended")));
                if disconnect || !self.metrics.is_connected {
                    let stopped = matches!(self.metrics.state, State::Disconnected | State::Idle);
                    self.detach();
                    if !stopped {
                        self.metrics.state = State::Suspended;
                    }
                }
            }
            Action::Resume => {
                self.metrics.is_suspended = false;
                if self.metrics.state == State::Suspended {
                    self.metrics.reconnect_attempts = 0;
                    self.open();
                } else if self.metrics.is_connected {
                    self.schedule_ping();
                }
            }
        }
    }
    fn open(&mut self) {
        if self
            .options
            .max_attempts
            .is_some_and(|max| self.metrics.reconnect_attempts >= max)
        {
            self.work = pending().boxed();
            self.metrics.state = RpcClientConnectionState::Disconnected;
            return;
        }
        self.metrics.reconnect_delay = None;
        self.metrics.state = RpcClientConnectionState::Connecting {
            attempt: self.metrics.reconnect_attempts.saturating_add(1),
        };
        self.metrics.connect_attempts += 1;
        let token = RpcCancellationToken::new();
        let factory = self.factory.clone();
        let timeout = self.options.connect_timeout;
        self.attempt = Some((token.clone(), RpcInstant::now()));
        self.work = async move {
            let opening = factory(token.clone());
            let result = if let Some(timeout) = timeout {
                tokio::select! {
                    result = opening => result,
                    _ = runtime::sleep(timeout) => {
                        token.cancel("Connection timed out");
                        Err(Status::new(4, "Connection timed out"))
                    }
                }
            } else {
                opening.await
            };
            Event::Open(result)
        }
        .boxed();
    }
    fn attach(&mut self, mut endpoint: Endpoint) {
        self.detach_live();
        let client = endpoint.client();
        client.0.resume_after(self.watermark);
        let mut closed = client.0.shutdown.subscribe();
        self.live.send_replace(Some(client));
        let responder = self.options.responder.clone();
        runtime::spawn(async move {
            let _ = responder.serve(&mut endpoint).await;
        });
        self.opened = Some(RpcInstant::now());
        self.metrics.opened_at = Some(SystemTime::now());
        self.metrics.is_connected = true;
        self.metrics.state = RpcClientConnectionState::Online;
        self.metrics.successful_connections += 1;
        self.work = pending().boxed();
        self.monitor = async move {
            let error = closed
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|v| v.clone())
                .unwrap_or_else(Status::closed);
            Event::Drop(error)
        }
        .boxed();
        self.schedule_ping();
    }
    fn detach(&mut self) {
        if let Some((token, _)) = self.attempt.take() {
            token.cancel("Connection stopped");
        }
        self.work = pending().boxed();
        self.metrics.reconnect_delay = None;
        self.detach_live();
    }
    fn detach_live(&mut self) {
        if let Some(client) = self.live.send_replace(None) {
            client.0.close(Status::closed());
            self.watermark = client.0.last_issued_id();
        }
        self.monitor = pending().boxed();
        self.heartbeat = pending().boxed();
        self.finish_ping(Err(Status::closed()));
        self.opened = None;
        self.metrics.is_connected = false;
        self.metrics.opened_at = None;
    }
    fn dropped(&mut self, error: Status) {
        if self
            .opened
            .is_some_and(|t| t.elapsed() >= self.options.stable_after)
        {
            self.metrics.reconnect_attempts = 0;
        }
        self.metrics.connection_drops += 1;
        if self.attempt.is_some() || self.metrics.state == RpcClientConnectionState::Offline {
            self.detach_live();
            self.metrics.last_error = Some(error);
            return;
        }
        self.detach();
        self.retry(error);
    }
    fn retry(&mut self, error: Status) {
        let retry = self.options.should_reconnect.as_ref().map_or_else(
            || {
                self.options
                    .reconnect_policy
                    .is_none_or(|p| p.should_reconnect(&error))
            },
            |f| f(&error),
        );
        self.metrics.last_error = Some(error.clone());
        self.metrics.reconnect_attempts = self.metrics.reconnect_attempts.saturating_add(1);
        self.work = pending().boxed();
        if !retry
            || self
                .options
                .max_attempts
                .is_some_and(|n| self.metrics.reconnect_attempts >= n)
        {
            self.metrics.state = RpcClientConnectionState::Disconnected;
        } else if self.metrics.is_suspended {
            self.metrics.state = RpcClientConnectionState::Suspended;
        } else {
            let base = self
                .options
                .backoff
                .delay_for(self.metrics.reconnect_attempts - 1);
            let delay = self
                .options
                .reconnect_policy
                .map_or(base, |p| p.delay_for(&error, base));
            self.metrics.state = RpcClientConnectionState::Offline;
            self.metrics.reconnect_delay = Some(delay);
            self.work = async move {
                runtime::sleep(delay).await;
                Event::Retry
            }
            .boxed();
        }
    }
    fn schedule_ping(&mut self) {
        if let Some(interval) = self
            .options
            .ping_interval
            .filter(|i| !i.is_zero() && !self.metrics.is_suspended)
        {
            self.heartbeat = async move {
                runtime::sleep(interval).await;
                Event::Heartbeat
            }
            .boxed();
        }
    }
    fn start_ping(&mut self) {
        if self.probe.is_some() {
            return;
        }
        let client = self.live.borrow().clone();
        if let Some(client) = client {
            let timeout = self.options.ping_timeout;
            self.probe = Some(
                async move {
                    RpcCallerEndpoint::fixed(client)
                        .ping(RpcContext::default().with_timeout(timeout))
                        .await
                }
                .boxed(),
            );
        } else {
            self.finish_ping(Err(Status::new(14, "No active connection")));
        }
    }
    fn finish_ping(&mut self, result: Pong) {
        self.probe = None;
        for reply in self.ping_waiters.drain(..) {
            let _ = reply.send(result.clone());
        }
    }
}
