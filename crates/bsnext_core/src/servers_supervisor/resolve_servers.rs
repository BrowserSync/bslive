use crate::server::handler_client_config::ClientConfigChange;
use crate::server::handler_routes_updated::RoutesUpdated;
use crate::servers_supervisor::actor::{ChildHandler, ServersSupervisor};
use crate::servers_supervisor::input_changed_handler::InputChanged;
use actix::ActorFutureExt;
use actix::{AsyncContext, ResponseActFuture, WrapFuture};
use bsnext_dto::server_events::ChildResult;
use bsnext_dto::status_events::{
    list_hash, server_status_hash, LocalResource, ServerStatusReader, ServiceStatus, StateValue,
};
use bsnext_input::server_config::ServerConfig;
use bsnext_input::Input;
use std::collections::HashMap;
use std::time::Instant;
use tracing::{debug, debug_span};

#[derive(actix::Message)]
#[rtype(result = "Result<(), anyhow::Error>")]
pub struct ResolveServers;

impl Default for ResolveServers {
    fn default() -> Self {
        Self::new()
    }
}

impl ResolveServers {
    pub fn new() -> Self {
        ResolveServers
    }
}

impl actix::Handler<ResolveServers> for ServersSupervisor {
    type Result = ResponseActFuture<Self, Result<(), anyhow::Error>>;

    #[tracing::instrument(skip_all, name = "Handler->ResolveServers->ServersSupervisor")]
    fn handle(&mut self, _msg: ResolveServers, _ctx: &mut Self::Context) -> Self::Result {
        let local_status = self.status;
        let state_reader = self.state_reader.clone();

        let f = async move {
            tracing::info!("will ask for server input...");

            let (sys_server_status, input) = state_reader.send(ServerStatusReader).await?;
            if let (ServiceStatus::Ready { .. }, ServiceStatus::Ready { .. }) =
                (sys_server_status, local_status)
            {
                tracing::info!("doing nothing, sys + local state match");
                tracing::info!(?sys_server_status);
                tracing::info!(?local_status);
                return Ok(None);
            }

            let expected_id = match sys_server_status {
                ServiceStatus::Idle => todo!("how can we get here?"),
                ServiceStatus::Reconciling { desired, .. } => desired,
                ServiceStatus::Ready { observed } => observed,
                ServiceStatus::Degraded { desired } => desired,
            };

            Ok(Some((expected_id, input)))
        };

        Box::pin(
            f.into_actor(self)
                .map(move |res: anyhow::Result<_>, actor, ctx| {
                    match res? {
                        Some((desired, input)) => {
                            tracing::debug!("+++ There's something to reconcile...");
                            actor.status = ServiceStatus::Reconciling {
                                desired,
                                observed: actor.status.observed(),
                            };
                            actor.reconcile_count += 1;
                            ctx.notify(TryReconcile { input });
                        }
                        None => {
                            tracing::debug!("--- we decided there's nothing to do because local and remote states match")
                        }
                    }
                    Ok(())
                }),
        )
    }
}

#[derive(actix::Message)]
#[rtype(result = "Result<(), anyhow::Error>")]
struct TryReconcile {
    input: Input,
}

impl actix::Handler<TryReconcile> for ServersSupervisor {
    type Result = ResponseActFuture<Self, Result<(), anyhow::Error>>;

    fn handle(&mut self, msg: TryReconcile, ctx: &mut Self::Context) -> Self::Result {
        let ids = msg
            .input
            .servers
            .iter()
            .map(|x| x.identity.clone())
            .collect::<Vec<_>>();
        for (index, server_config) in msg.input.servers.iter().enumerate() {
            let id = tracing::field::display(&server_config.identity);
            let span = tracing::debug_span!("input server config", index, id);
            let _g = span.enter();
            let entry = self
                .local_resources
                .inner
                .entry(server_config.identity.clone())
                .or_default();

            // drive this resource forwards
            entry.progress();
        }

        self.broadcast();

        let f = ctx.address().send(InputChanged { input: msg.input });
        Box::pin(f.into_actor(self).map(move |res, act, ctx| {
            let res = res?;

            act.accept_changes(res);

            for (index, server_id) in ids.iter().enumerate() {
                let id = tracing::field::display(&server_id);
                let _g = debug_span!("checking observed state", index, id).entered();
                if act.handlers.get(&server_id).is_some() {
                    act.local_resources.ready(server_id);
                } else {
                    act.local_resources.degrade(server_id);
                }
            }

            let hashes = act
                .handlers
                .iter()
                .map(|(id, handler)| handler.resource_hash)
                .collect::<Vec<_>>();

            let list = list_hash(hashes.as_slice());
            let observed_local = StateValue::new(list);
            // let is_good = act.status.is(&observed_local);
            let should_reconcile = act.local_resources.should_reconcile();

            act.status.set_next(&observed_local, should_reconcile);
            act.broadcast();

            let mut durations = act
                .local_resources
                .inner
                .iter()
                .filter_map(|(k, v)| match v {
                    LocalResource::Pending => None,
                    LocalResource::Starting { .. } => None,
                    LocalResource::Backoff { until, .. } => {
                        let now = Instant::now();
                        until.checked_duration_since(now)
                    }
                    LocalResource::Ready => None,
                    LocalResource::Failed { .. } => None,
                })
                .collect::<Vec<_>>();

            // schedule next reconcile
            if let Some(due_time) = durations.iter().min() {
                debug!("would schedule another check for: {due_time:?}");
                ctx.notify_later(
                    ReconcileLater {
                        prev: act.reconcile_count,
                    },
                    *due_time,
                );
            }

            Ok(())
        }))
    }
}

#[derive(Debug, Hash, Clone, Copy, actix::Message)]
#[rtype(result = "()")]
struct ReconcileLater {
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
