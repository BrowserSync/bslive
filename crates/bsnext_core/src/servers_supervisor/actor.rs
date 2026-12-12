use actix::{Actor, Addr, AsyncContext, Recipient, Running};

use crate::server::actor::ServerActor;

use crate::server::handler_client_config::ClientConfigChange;
use crate::server::handler_routes_updated::RoutesUpdated;
use crate::servers_supervisor::input_changed_handler::InputChangedResponse;
use crate::servers_supervisor::resolve_servers::ResolveServers;
use bsnext_dto::any_event::AnyEvent;
use bsnext_dto::local_resource::{LocalResource, StartupPolicy};
use bsnext_dto::server_events::{ChildHandlerMinimal, ChildResult};
use bsnext_dto::service_status::ServiceStatus;
use bsnext_dto::status_events::{list_hash, ServerStatusReader, ServerStatusWriter, StateValue};
use bsnext_dto::status_events_dto::ResourceStatus;
use bsnext_input::server_config::{ServerConfig, ServerIdentity};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::oneshot::Sender;
use tracing::{debug, debug_span, span, Level};

#[derive(Debug)]
pub struct ServersSupervisor {
    pub(crate) handlers: std::collections::HashMap<ServerIdentity, ChildHandler>,
    #[allow(unused)]
    pub(crate) sender: tokio::sync::mpsc::Sender<AnyEvent>,
    pub(crate) state_reader: Recipient<ServerStatusReader>,
    pub(crate) state_writer: Recipient<ServerStatusWriter>,
    pub local_resources: LocalResources,
    pub reconcile_count: usize,
    tx: Option<Sender<()>>,
    pub(crate) status: ServiceStatus,
}

#[derive(Debug, Default)]
pub struct LocalResources {
    pub inner: HashMap<ServerIdentity, LocalResource>,
}

impl LocalResources {
    pub fn as_resource_status(&self) -> HashMap<ServerIdentity, ResourceStatus> {
        let mut resource_status = HashMap::new();
        let now = Instant::now();
        let now_wall = SystemTime::now();
        for (server_id, local_resource) in &self.inner {
            resource_status.insert(server_id.clone(), local_resource.to_status(now, now_wall));
        }
        resource_status
    }
    pub fn should_reconcile(&self) -> bool {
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
    pub fn next_reconcile_from(&self, now: Instant) -> Option<Duration> {
        let durations = self
            .inner
            .iter()
            .filter_map(|(_k, v)| match v {
                LocalResource::Backoff { until, .. } => until.checked_duration_since(now),
                _ => None,
            })
            .collect::<Vec<_>>();
        durations.into_iter().min()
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

    #[tracing::instrument(skip(self))]
    pub fn broadcast(&mut self) {
        debug!("will broadcast current servers state");
        let state_writer = self.state_writer.clone();
        let with_handlers = self
            .handlers
            .iter()
            .map(|(id, handler)| (id.clone(), handler.socket_addr))
            .collect::<HashMap<ServerIdentity, _>>();
        state_writer.do_send(ServerStatusWriter {
            servers_status: self.status,
            server_resource_status: self.local_resources.as_resource_status(),
            with_handlers,
        });
    }

    pub fn update_handlers(&mut self, changed: InputChangedResponse) {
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

    pub fn reflect_desired_resource_state(&mut self, servers: &[ServerConfig]) {
        for (index, server_config) in servers.iter().enumerate() {
            let id = tracing::field::display(&server_config.identity);
            let span = tracing::debug_span!("input server config", index, id);
            let _g = span.enter();
            let entry = self
                .local_resources
                .inner
                .entry(server_config.identity.clone())
                .or_default();

            // drive this resource forward
            *entry = entry.progress(Instant::now(), StartupPolicy::default());
        }
    }

    pub fn reflect_observed_state(&mut self, ids: Vec<ServerIdentity>) {
        // reflect observed state into local_resources
        for (index, server_id) in ids.iter().enumerate() {
            let id = tracing::field::display(&server_id);
            let _g = debug_span!("checking observed state", index, id).entered();
            if self.handlers.get(&server_id).is_some() {
                self.local_resources.ready(server_id);
            } else {
                self.local_resources.degrade(server_id);
            }
        }

        let observed_hashes = self
            .handlers
            .iter()
            .map(|(_id, handler)| handler.resource_hash)
            .collect::<Vec<_>>();

        let list = list_hash(observed_hashes.as_slice());
        let observed_local = StateValue::new(list);
        // let is_good = act.status.is(&observed_local);
        let should_reconcile = self.local_resources.should_reconcile();
        self.status = self.status.progress(&observed_local, should_reconcile);
    }

    pub fn schedule_next(&self) -> Option<(Duration, ReconcileLater)> {
        self.local_resources
            .next_reconcile_from(Instant::now())
            .map(|v| {
                (
                    v,
                    ReconcileLater {
                        prev: self.reconcile_count,
                    },
                )
            })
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

#[derive(Debug, Hash, Clone, Copy, actix::Message)]
#[rtype(result = "()")]
pub struct ReconcileLater {
    prev: usize,
}

impl actix::Handler<ReconcileLater> for ServersSupervisor {
    type Result = ();

    fn handle(&mut self, msg: ReconcileLater, ctx: &mut Self::Context) -> Self::Result {
        if msg.prev != self.reconcile_count {
            tracing::debug!(?msg.prev, ?self.reconcile_count, "bail");
            return ();
        }
        ctx.notify(ResolveServers)
    }
}
