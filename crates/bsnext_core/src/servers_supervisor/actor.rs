use actix::{Actor, Addr, Recipient, Running};

use crate::server::actor::ServerActor;

use bsnext_dto::any_event::AnyEvent;
use bsnext_dto::server_events::ChildHandlerMinimal;
use bsnext_dto::status_events::{ServerStatusReader, ServerStatusWriter, ServiceStatus};
use bsnext_dto::status_events_dto::ResourceStatus;
use bsnext_input::server_config::ServerIdentity;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::net::SocketAddr;
use std::ops::Add;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::oneshot::Sender;
use tracing::{debug, span, Level};

#[derive(Debug)]
pub struct ServersSupervisor {
    pub(crate) handlers: std::collections::HashMap<ServerIdentity, ChildHandler>,
    pub(crate) sender: tokio::sync::mpsc::Sender<AnyEvent>,
    pub(crate) state_reader: Recipient<ServerStatusReader>,
    pub(crate) state_writer: Recipient<ServerStatusWriter>,
    pub local_resources: LocalResources,
    pub reconcile_count: usize,
    tx: Option<Sender<()>>,
    pub(crate) status: ServiceStatus,
}

#[derive(Debug, Default, Clone)]
pub enum LocalResource {
    #[default]
    Pending,
    Starting {
        reason: String,
        attempt: usize,
    },
    Backoff {
        attempt: usize,
        reason: String,
        until: Instant,
    },
    Ready,
    Failed {
        reason: String,
    },
}

impl Display for LocalResource {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            LocalResource::Pending => "LocalResource::Pending".to_string(),
            LocalResource::Starting { attempt, .. } => {
                format!("LocalResource::Starting(attempt={attempt})")
            }
            LocalResource::Backoff { attempt, until, .. } => {
                let now = Instant::now();
                let c = SystemTime::now();
                let t = to_wall_clock(*until, now, c);
                format!("LocalResource::Backoff(attempt={attempt}, until={t})")
            }
            LocalResource::Ready => "LocalResource::Ready".to_string(),
            LocalResource::Failed { reason } => format!("LocalResource::Failed(reason = {reason})"),
        };
        write!(f, "{str}")
    }
}

impl LocalResource {
    pub fn progress(&mut self) {
        debug!("current = {self}");
        match self {
            LocalResource::Pending => {
                let next = LocalResource::Starting {
                    attempt: 1,
                    reason: "init".to_string(),
                };
                *self = next
            }
            LocalResource::Backoff { until, attempt, .. } => {
                let now = Instant::now();
                let due = until.checked_duration_since(now).is_some();
                let attempt_limit = 5;

                if due && *attempt < attempt_limit {
                    let next_attempt = *attempt + 1;
                    debug!("will move to 'starting' from 'backing off' because it was due, attempt is now {next_attempt}");
                    *self = LocalResource::Starting {
                        attempt: next_attempt,
                        reason: "init".to_string(),
                    }
                }
            }
            LocalResource::Starting { .. } => {}
            LocalResource::Ready => {}
            LocalResource::Failed { .. } => {}
        };
        debug!("   next = {self}");
    }
    pub fn mark_ready(&mut self) {
        *self = LocalResource::Ready;
    }
    pub fn degrade(&mut self) {
        match self {
            LocalResource::Pending => {
                unreachable!("this should be able to happen?")
            }
            LocalResource::Starting { attempt, .. } if *attempt == 5 => {
                debug!(attempt, "max attempts reached - marking as failed");
                *self = LocalResource::Failed {
                    reason: "max attempts reached".to_string(),
                }
            }
            LocalResource::Starting { attempt, .. } => {
                let next_attempt = *attempt + 1;
                debug!(
                    attempt.prev = attempt,
                    attempt.next = next_attempt,
                    "observed state is not ready, backing off by 5s"
                );
                *self = LocalResource::Backoff {
                    until: Instant::now() + Duration::from_secs(5),
                    reason: "didn't start".to_string(),
                    attempt: next_attempt,
                }
            }

            LocalResource::Backoff { .. } => {
                unreachable!("how the f do we get here?");
            }
            LocalResource::Ready => {
                unreachable!("what/how can this happen? - how can a server not have a handler now, but be marked ready?")
            }
            LocalResource::Failed { .. } => {
                todo!("can it happen?")
            }
        }
        debug!("local resource marked as {self}");
    }
    fn to_status(&self, now: Instant, now_wall: SystemTime) -> ResourceStatus {
        match self {
            LocalResource::Pending => ResourceStatus::Pending,
            LocalResource::Starting { reason, .. } => ResourceStatus::Starting {
                reason: reason.clone(),
            },
            LocalResource::Ready => ResourceStatus::Ready,
            LocalResource::Failed { reason } => ResourceStatus::Failed {
                reason: reason.clone(),
            },
            LocalResource::Backoff {
                reason,
                attempt,
                until,
            } => ResourceStatus::Backoff {
                reason: reason.to_string(),
                attempt: *attempt,
                next_attempt_time: to_wall_clock(*until, now, now_wall),
            },
        }
    }
}

#[test]
fn hmm() {
    let n = Instant::now() + Duration::from_secs(2);
    println!("{n:?}");
}

fn to_wall_clock(target: Instant, now: Instant, wall_now: SystemTime) -> DateTime<Utc> {
    match target.checked_duration_since(now) {
        Some(duration_diff) => wall_now + duration_diff,
        None => wall_now - now.duration_since(target),
    }
    .into()
}

#[derive(Debug, Default)]
pub struct LocalResources {
    pub inner: HashMap<ServerIdentity, LocalResource>,
}

impl LocalResources {
    pub(crate) fn as_resource_status(&self) -> HashMap<ServerIdentity, ResourceStatus> {
        let mut resource_status = HashMap::new();
        let now = Instant::now();
        let now_wall = SystemTime::now();
        for (path_watchable, local_resource) in &self.inner {
            resource_status.insert(
                path_watchable.clone(),
                local_resource.to_status(now, now_wall),
            );
        }
        resource_status
    }
    pub(crate) fn should_reconcile(&self) -> bool {
        self.inner
            .iter()
            .any(|(k, v)| matches!(v, LocalResource::Pending | LocalResource::Starting { .. }))
    }
}

#[derive(Debug, Clone)]
pub struct ChildHandler {
    pub actor_address: Addr<ServerActor>,
    pub identity: ServerIdentity,
    pub socket_addr: SocketAddr,
    pub content_hash: u64,
}

impl ChildHandler {
    pub fn minimal(&self) -> ChildHandlerMinimal {
        ChildHandlerMinimal {
            identity: self.identity.clone(),
            socket_addr: self.socket_addr,
            content_hash: self.content_hash,
        }
    }
}

impl ServersSupervisor {
    pub fn new(
        tx: Sender<()>,
        ex_sender: tokio::sync::mpsc::Sender<AnyEvent>,
        state_reader: Recipient<ServerStatusReader>,
        state_writer: Recipient<ServerStatusWriter>,
    ) -> Self {
        Self {
            handlers: std::default::Default::default(),
            sender: ex_sender,
            tx: Some(tx),
            status: ServiceStatus::default(),
            state_reader,
            state_writer,
            local_resources: Default::default(),
            reconcile_count: 0,
        }
    }
}

impl Actor for ServersSupervisor {
    type Context = actix::Context<Self>;
    fn started(&mut self, _ctx: &mut Self::Context) {
        tracing::trace!(actor.name = "Servers", actor.lifecyle = "started")
    }

    fn stopping(&mut self, _ctx: &mut Self::Context) -> Running {
        tracing::trace!(actor.name = "Servers", actor.lifecyle = "stopping");
        Running::Stop
    }

    fn stopped(&mut self, _ctx: &mut Self::Context) {
        let span = span!(parent: None, Level::TRACE, "stopped", actor.name = "Servers");
        tracing::trace!(actor.lifecyle = "stopping");
        let _guard = span.enter();
        if let Some(tx) = self.tx.take() {
            tracing::trace!("sending final completion");
            match tx.send(()) {
                Ok(_) => {
                    tracing::trace!("✅ sent final completion message");
                }
                Err(_) => {
                    tracing::trace!("❌ could not send final completion message. This usually means the actor went away (eg: a crash) before we could send this.");
                }
            }
        } else {
            tracing::error!("could not access oneshot sender for completion message")
        }
    }
}

#[derive(actix::Message)]
#[rtype(result = "()")]
pub struct ChildStopped {
    pub identity: ServerIdentity,
}

impl actix::Handler<ChildStopped> for ServersSupervisor {
    type Result = ();

    fn handle(&mut self, msg: ChildStopped, _ctx: &mut Self::Context) -> Self::Result {
        tracing::trace!("Handler<Stopped> for Servers {:?}", msg.identity);
        self.handlers.remove(&msg.identity);
        tracing::trace!(
            "Handler<Stopped> remaining handlers: {}",
            self.handlers.len()
        )
    }
}
