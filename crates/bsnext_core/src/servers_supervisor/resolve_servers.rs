use crate::servers_supervisor::actor::ServersSupervisor;
use crate::servers_supervisor::input_changed_handler::InputChanged;
use actix::ActorFutureExt;
use actix::{AsyncContext, ResponseActFuture, WrapFuture};
use bsnext_dto::service_status::ServiceStatus;
use bsnext_dto::status_events::ServerStatusReader;
use bsnext_input::Input;
use tracing::debug;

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

        self.reflect_desired_resource_state(&msg.input.servers);
        self.broadcast();

        let f = ctx.address().send(InputChanged { input: msg.input });
        Box::pin(f.into_actor(self).map(move |res, act, ctx| {
            let res = res?;

            // write internal state
            act.update_handlers(res);
            act.reflect_observed_state(ids);
            act.broadcast();

            if let Some((when, what)) = act.schedule_next() {
                debug!("would schedule another for: {when:?}");
                ctx.notify_later(what, when);
            }

            Ok(())
        }))
    }
}
