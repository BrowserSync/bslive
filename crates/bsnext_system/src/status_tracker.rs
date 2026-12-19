use crate::system::Accept;
use actix::{Actor, Handler, ResponseFuture};
use actix_rt::Arbiter;
use bsnext_dto::any_event::AnyEvent;
use bsnext_dto::external_events::ExternalEventsDTO;
use bsnext_dto::service_status::ServiceStatus;
use bsnext_dto::status_events::{
    monitor_status_hash, server_status_hash, MonitorStatusReader, MonitorStatusWriter,
    ServerStatusReader, ServerStatusWriter, StateValue, Transition,
};
use bsnext_dto::status_events_dto::{ResourceStatus, TransitionDTO};
use bsnext_input::input_src::InputSrc;
use bsnext_input::server_config::ServerIdentity;
use bsnext_input::watchables::path_watchable::PathWatchable;
use bsnext_input::watchables::PathWatchables;
use bsnext_input::Input;
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::sync::mpsc::Sender;
use tracing::debug_span;

pub struct StatusTracker {
    input: Input,
    cwd: PathBuf,
    input_src: Vec<InputSrc>,
    servers_status: ServiceStatus,
    monitor_status: ServiceStatus,
    monitor_resource_status: HashMap<PathWatchable, ResourceStatus>,
    server_resource_status: HashMap<ServerIdentity, ResourceStatus>,
    sender: Sender<AnyEvent>,
}

impl Actor for StatusTracker {
    type Context = actix::Context<Self>;
}

impl Handler<Accept> for StatusTracker {
    type Result = ResponseFuture<()>;

    fn handle(&mut self, msg: Accept, _ctx: &mut Self::Context) -> Self::Result {
        self.input_src = msg.input_src;
        self.mark_servers(&msg.input);
        self.mark_monitors(&msg.input);
        self.input = msg.input;
        self.cwd = msg.cwd;
        tracing::info!(status = ?self.servers_status, "did mark servers, next state");
        tracing::info!(status = ?self.monitor_status, "did mark monitors, next state");
        Box::pin(async move {
            let _a = "";
        })
    }
}

impl StatusTracker {
    pub fn new(cwd: PathBuf, sender: Sender<AnyEvent>) -> Self {
        Self {
            servers_status: ServiceStatus::default(),
            monitor_status: ServiceStatus::default(),
            monitor_resource_status: Default::default(),
            server_resource_status: Default::default(),
            input: Input::default(),
            input_src: vec![],
            cwd,
            sender,
        }
    }
    fn mark_servers(&mut self, input: &Input) {
        tracing::info!("will mark servers");
        let id = server_status_hash(&input.servers);
        let next_desired = StateValue::new(id);
        self.servers_status = next_from(self.servers_status, next_desired);
        tracing::info!(id = id, "hasher for servers")
    }
    fn mark_monitors(&mut self, input: &Input) {
        tracing::info!("will mark monitors");
        let path_watchables = PathWatchables::new(input, &self.input_src, &self.cwd);
        let id = monitor_status_hash(&path_watchables);
        let next_desired = StateValue::new(id);
        self.monitor_status = next_from(self.monitor_status, next_desired);
    }
}

fn next_from(curr: ServiceStatus, next_desired: StateValue) -> ServiceStatus {
    match curr {
        ServiceStatus::Idle => ServiceStatus::Reconciling {
            observed: None,
            desired: next_desired,
        },
        ServiceStatus::Reconciling {
            // here we drop the old desired state
            desired: _,
            observed,
        } => ServiceStatus::Reconciling {
            observed,
            desired: next_desired,
        },
        ServiceStatus::Ready { observed } if observed != next_desired => {
            ServiceStatus::Reconciling {
                observed: Some(observed),
                desired: next_desired,
            }
        }
        ServiceStatus::Ready { observed } => ServiceStatus::Ready { observed },
        ServiceStatus::Degraded { desired } if desired != next_desired => {
            ServiceStatus::Reconciling {
                observed: None,
                desired: next_desired,
            }
        }
        ServiceStatus::Degraded { desired } => ServiceStatus::Degraded { desired },
    }
}

impl Handler<ServerStatusReader> for StatusTracker {
    type Result = ResponseFuture<(ServiceStatus, Input)>;

    fn handle(&mut self, _msg: ServerStatusReader, _ctx: &mut Self::Context) -> Self::Result {
        Box::pin(futures::future::ready((
            self.servers_status,
            self.input.clone(),
        )))
    }
}

impl Handler<MonitorStatusReader> for StatusTracker {
    type Result = ResponseFuture<(ServiceStatus, Input, Vec<InputSrc>)>;

    fn handle(&mut self, _msg: MonitorStatusReader, _ctx: &mut Self::Context) -> Self::Result {
        Box::pin(futures::future::ready((
            self.monitor_status,
            self.input.clone(),
            self.input_src.clone(),
        )))
    }
}

impl Handler<MonitorStatusWriter> for StatusTracker {
    type Result = ();

    fn handle(&mut self, msg: MonitorStatusWriter, _ctx: &mut Self::Context) -> Self::Result {
        let span = tracing::info_span!("monitor status");
        let _g = span.enter();
        tracing::info!("status writer for monitors");
        tracing::debug!(prev.status = ?self.monitor_status, " --> ");
        // tracing::debug!(prev.resource_status = ?self.monitor_resource_status, " --> ");
        for (index, (id, resource)) in self.monitor_resource_status.iter().enumerate() {
            let id = id.as_id();
            tracing::debug!("prev: {index} {id} resource_status={resource:?}");
        }
        tracing::debug!(next.status = ?msg.monitor_status, " --> ");
        for (index, (id, resource)) in msg.monitor_resource_status.iter().enumerate() {
            let id = id.as_id();
            tracing::debug!("next: {index} {id} resource_status={resource:?}");
        }
        for (path_watchable, status) in &msg.monitor_resource_status {
            let span = debug_span!("monitor resource status", id = ?path_watchable);
            let _g = span.enter();
            let did_transition = self
                .monitor_resource_status
                .get(path_watchable)
                .is_some_and(|x| x != status);
            let sender = self.sender.clone();
            if did_transition {
                let evt = Transition::path_monitor(status.clone(), path_watchable.clone());
                let trans = TransitionDTO::from(evt);
                Arbiter::current().spawn(async move {
                    let _ = sender
                        .send(AnyEvent::External(ExternalEventsDTO::Transition(trans)))
                        .await;
                });
            }
        }
        self.monitor_status = msg.monitor_status;
        self.monitor_resource_status = msg.monitor_resource_status;
    }
}

impl Handler<ServerStatusWriter> for StatusTracker {
    type Result = ResponseFuture<()>;

    fn handle(&mut self, msg: ServerStatusWriter, _ctx: &mut Self::Context) -> Self::Result {
        let span = tracing::info_span!("servers status");
        let _g = span.enter();
        tracing::info!("status writer for servers");
        tracing::info!(prev.status = ?self.servers_status, " --> ");
        tracing::info!(prev.resource_status = ?self.server_resource_status, " --> ");
        tracing::info!(next.status = ?msg.servers_status, " --> ");
        tracing::info!(next.resource_status = ?msg.server_resource_status, " --> ");

        for (server_id, status) in &msg.server_resource_status {
            let _g = debug_span!("server resource status", id = ?server_id).entered();
            let did_transition = self
                .server_resource_status
                .get(server_id)
                .is_some_and(|x| x != status && !matches!(status, ResourceStatus::Starting { .. }));
            tracing::info!(did_transition);
            let sender = self.sender.clone();
            if did_transition {
                let socket = msg.with_handlers.get(server_id).map(ToOwned::to_owned);
                let evt = Transition::server(status.clone(), server_id.clone(), socket);
                let trans = TransitionDTO::from(evt);
                Arbiter::current().spawn(async move {
                    let _ = sender
                        .send(AnyEvent::External(ExternalEventsDTO::Transition(trans)))
                        .await;
                });
            }
        }

        self.servers_status = msg.servers_status;
        self.server_resource_status = msg.server_resource_status;
        Box::pin(async move {})
    }
}
