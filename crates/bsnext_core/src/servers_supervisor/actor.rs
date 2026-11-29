use actix::{Actor, Addr, Recipient, Running};

use crate::server::actor::ServerActor;

use bsnext_input::server_config::ServerIdentity;
use std::collections::HashMap;
use std::net::SocketAddr;

use bsnext_dto::any_event::AnyEvent;
use bsnext_dto::server_events::ChildHandlerMinimal;
use bsnext_dto::status_events::{ServerStatusReader, ServerStatusWriter, ServiceStatus};
use bsnext_dto::status_events_dto::ResourceStatus;
use tokio::sync::oneshot::Sender;
use tracing::{span, Level};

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
    Waiting {
        reason: String,
        attempts: usize,
    },
    Ready,
    Failed {
        reason: String,
    },
}

impl From<&'_ LocalResource> for ResourceStatus {
    fn from(value: &'_ LocalResource) -> Self {
        match value {
            LocalResource::Pending => ResourceStatus::Pending,
            LocalResource::Waiting { reason, .. } => ResourceStatus::Waiting {
                reason: reason.clone(),
            },
            LocalResource::Ready => ResourceStatus::Ready,
            LocalResource::Failed { reason } => ResourceStatus::Failed {
                reason: reason.clone(),
            },
        }
    }
}

#[derive(Debug, Default)]
pub struct LocalResources {
    pub inner: HashMap<ServerIdentity, LocalResource>,
}

impl LocalResources {
    pub(crate) fn as_resource_status(&self) -> HashMap<ServerIdentity, ResourceStatus> {
        todo!("ResourceStatus must support a 'backoff' variant to determine when easy sub resource is safe to try again");
        let mut resource_status = HashMap::new();
        for (path_watchable, local_resource) in &self.inner {
            resource_status.insert(path_watchable.clone(), ResourceStatus::from(local_resource));
        }
        resource_status
    }
    pub(crate) fn should_reconcile(&self) -> bool {
        self.inner
            .iter()
            .any(|(k, v)| matches!(v, LocalResource::Pending | LocalResource::Waiting { .. }))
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
