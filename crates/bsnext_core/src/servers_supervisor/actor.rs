use actix::{Actor, Addr, Recipient, Running};

use crate::server::actor::ServerActor;

use crate::server::handler_client_config::ClientConfigChange;
use crate::server::handler_routes_updated::RoutesUpdated;
use crate::servers_supervisor::input_changed_handler::InputChangedResponse;
use bsnext_dto::any_event::AnyEvent;
use bsnext_dto::server_events::{ChildHandlerMinimal, ChildResult};
use bsnext_dto::status_events::{
    LocalResource, ServerStatusReader, ServerStatusWriter, ServiceStatus,
};
use bsnext_dto::status_events_dto::ResourceStatus;
use bsnext_input::server_config::ServerIdentity;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::oneshot::Sender;
use tracing::{debug, debug_span, span, Level};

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
        for (server_id, local_resource) in &self.inner {
            resource_status.insert(server_id.clone(), local_resource.to_status(now, now_wall));
        }
        resource_status
    }
    pub(crate) fn should_reconcile(&self) -> bool {
        self.inner
            .iter()
            .any(|(_k, v)| matches!(v, LocalResource::Pending | LocalResource::Starting { .. }))
    }
    pub fn ready(&mut self, id: &ServerIdentity) {
        self.inner
            .entry(id.clone())
            .and_modify(|prev| prev.mark_ready());
    }
    pub fn degrade(&mut self, id: &ServerIdentity) {
        self.inner
            .entry(id.clone())
            .and_modify(|prev| prev.degrade());
    }
}

#[derive(Debug, Clone)]
pub struct ChildHandler {
    pub actor_address: Addr<ServerActor>,
    pub identity: ServerIdentity,
    pub socket_addr: SocketAddr,
    pub resource_hash: u64,
}

impl ChildHandler {
    pub fn minimal(&self) -> ChildHandlerMinimal {
        ChildHandlerMinimal {
            identity: self.identity.clone(),
            socket_addr: self.socket_addr,
            resource_hash: self.resource_hash,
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

    #[tracing::instrument(skip_self)]
    pub fn broadcast(&mut self) {
        debug!("will broadcast current state");
        let state_writer = self.state_writer.clone();
        state_writer.do_send(ServerStatusWriter {
            servers_status: self.status,
            server_resource_status: self.local_resources.as_resource_status(),
        });
    }

    pub fn accept_changes(&mut self, changed: InputChangedResponse) {
        for (index, (maybe_addr, child_result)) in changed.changes.iter().enumerate() {
            let id = tracing::field::display(child_result.identity());
            let _g = debug_span!("processing results", index, id).entered();
            match &child_result {
                ChildResult::Stopped(id) => {
                    debug!(server.id = ?id, "will insert 1 handler");
                    self.handlers.remove(id);
                }
                ChildResult::Created(c) if maybe_addr.is_some() => {
                    let child_handler = ChildHandler {
                        actor_address: maybe_addr.clone().expect("guarded above"),
                        identity: c.server_handler.identity.clone(),
                        socket_addr: c.server_handler.socket_addr,
                        resource_hash: c.server_handler.resource_hash,
                    };
                    debug!("will insert 1 handler");
                    self.handlers
                        .insert(child_handler.identity.clone(), child_handler.clone());
                }
                ChildResult::Created(_c) => {
                    unreachable!("how can this be reached?")
                }
                ChildResult::Patched(patch) if maybe_addr.is_some() => {
                    // todo: must mark new content_id...
                    tracing::info!(
                        server.id = ?patch.server_handler.identity,
                        resource_hash = patch.server_handler.resource_hash,
                        next_content_hash = patch.next_resource_hash,
                        "next--"
                    );
                    if let Some(t) = self.handlers.get_mut(&patch.server_handler.identity) {
                        debug!(
                            child.hash.before = t.resource_hash,
                            child.hash.after = patch.next_resource_hash,
                            "overwriting content hash"
                        );
                        t.resource_hash = patch.next_resource_hash;
                    }
                    if let Some(child_actor) = maybe_addr {
                        child_actor.do_send(ClientConfigChange {
                            change_set: patch.client_config_change_set.clone(),
                        });
                        child_actor.do_send(RoutesUpdated {
                            change_set: patch.route_change_set.clone(),
                        })
                    } else {
                        tracing::error!("missing actor addr where it was needed")
                    }
                }
                ChildResult::Patched(p) => {
                    debug!("ChildResult::Patched {:?}", p);
                }
                ChildResult::PatchErr(e) => {
                    debug!("ChildResult::PatchErr {:?}", e);
                }
                ChildResult::CreateErr(e) => {
                    debug!("ChildResult::CreateErr {:?}", e);
                }
            }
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
