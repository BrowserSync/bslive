use crate::server::handler_client_config::ClientConfigChange;
use crate::server::handler_routes_updated::RoutesUpdated;
use crate::servers_supervisor::actor::{ChildHandler, LocalResource, ServersSupervisor};
use crate::servers_supervisor::input_changed_handler::InputChanged;
use actix::ActorFutureExt;
use actix::{AsyncContext, ResponseActFuture, WrapFuture};
use axum::middleware::Next;
use bsnext_dto::server_events::ChildResult;
use bsnext_dto::status_events::{
    server_status_hash, ServerStatusReader, ServerStatusWriter, ServiceStatus, StateValue,
};
use bsnext_input::server_config::ServerConfig;
use bsnext_input::Input;
use chrono::format::Fixed::Internal;
use std::collections::HashMap;
use std::time::{Duration, Instant};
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
    fn handle(&mut self, _msg: ResolveServers, ctx: &mut Self::Context) -> Self::Result {
        let _addr = ctx.address();
        let _sender = self.sender.clone();
        let local_status = self.status;
        let _state_writer = self.state_writer.clone();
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
        let state_writer = self.state_writer.clone();
        let ids = msg
            .input
            .servers
            .iter()
            .map(|x| x.identity.clone())
            .collect::<Vec<_>>();
        let mapping = msg
            .input
            .servers
            .iter()
            .map(|s| (s.identity.clone(), s.clone()))
            .collect::<HashMap<_, _>>();
        for (index, server_config) in msg.input.servers.iter().enumerate() {
            let id = tracing::field::display(&server_config.identity);
            let span = tracing::debug_span!("server config", index, id);
            let _g = span.enter();
            let mut entry = self
                .local_resources
                .inner
                .entry(server_config.identity.clone())
                .or_default();
            debug!("current = {}", entry);
            match entry {
                LocalResource::Pending => {
                    debug!("will set 'starting' because it was 'pending'");
                    *entry = LocalResource::Starting {
                        attempt: 1,
                        reason: "init".to_string(),
                    }
                }
                LocalResource::Backoff { until, attempt, .. } => {
                    let now = Instant::now();
                    let due = until.checked_duration_since(now).is_some();
                    let attempt_limit = 5;

                    if due && *attempt < attempt_limit {
                        let next_attempt = *attempt + 1;
                        debug!("will move to 'starting' from 'backing off' because it was due, attempt is now {next_attempt}");
                        *entry = LocalResource::Starting {
                            attempt: next_attempt,
                            reason: "init".to_string(),
                        }
                    }
                }
                LocalResource::Starting { .. } => {}
                LocalResource::Ready => {}
                LocalResource::Failed { .. } => {}
            };
        }
        let evt = ServerStatusWriter {
            servers_status: self.status,
            server_resource_status: self.local_resources.as_resource_status(),
        };
        state_writer.do_send(evt);
        let f = ctx.address().send(InputChanged { input: msg.input });
        Box::pin(f.into_actor(self).map(move |res, act, ctx| {
            let res = res?;
            for (index, (maybe_addr, child_result)) in res.changes.iter().enumerate() {
                let id = tracing::field::display(child_result.identity());
                let _g = debug_span!("processing results", index, id).entered();
                match &child_result {
                    ChildResult::Stopped(id) => {
                        debug!(server.id = ?id, "will insert 1 handler");
                        act.handlers.remove(id);
                    }
                    ChildResult::Created(c) if maybe_addr.is_some() => {
                        let child_handler = ChildHandler {
                            actor_address: maybe_addr.clone().expect("guarded above"),
                            identity: c.server_handler.identity.clone(),
                            socket_addr: c.server_handler.socket_addr,
                            content_hash: c.server_handler.content_hash,
                        };
                        debug!("will insert 1 handler");
                        act.handlers
                            .insert(child_handler.identity.clone(), child_handler.clone());
                    }
                    ChildResult::Created(_c) => {
                        unreachable!("how can this be reached?")
                    }
                    ChildResult::Patched(p) if maybe_addr.is_some() => {
                        // todo: must mark new content_id...
                        tracing::info!(
                            server.id = ?p.server_handler.identity,
                            content_hash = p.server_handler.content_hash,
                            next_content_hash = p.next_content_hash,
                            "next--"
                        );
                        if let Some(t) = act.handlers.get_mut(&p.server_handler.identity) {
                            debug!(
                                child.hash.before = t.content_hash,
                                child.hash.after = p.next_content_hash,
                                "overwriting content hash"
                            );
                            t.content_hash = p.next_content_hash;
                        }
                        if let Some(child_actor) = maybe_addr {
                            child_actor.do_send(ClientConfigChange {
                                change_set: p.client_config_change_set.clone(),
                            });
                            child_actor.do_send(RoutesUpdated {
                                change_set: p.route_change_set.clone(),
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

            // for (identity, handler) in &act.handlers {}
            for (index, server_id) in ids.iter().enumerate() {
                let id = tracing::field::display(&server_id);
                let _g = debug_span!("checking observed state", index, id).entered();
                let maybe_handler = act.handlers.get(&server_id);
                let prev_local = act.local_resources.inner.get(&server_id).expect("how?");
                let next: LocalResource = match (maybe_handler, prev_local) {
                    (Some(..), ..) => {
                        debug!("observed is now ready because a handler was found");
                        LocalResource::Ready
                    }
                    (None, LocalResource::Pending) => {
                        unreachable!("this should be able to happen?")
                    }
                    (None, LocalResource::Starting { attempt, .. }) if *attempt == 5 => {
                        debug!(attempt, "max attempts reached - marking as failed");
                        LocalResource::Failed {
                            reason: "max attempts reached".to_string(),
                        }
                    }
                    (None, LocalResource::Starting { attempt, .. }) => {
                        let next_attempt = attempt + 1;
                        debug!(
                            attempt.prev = attempt,
                            attempt.next = next_attempt,
                            "observed state is not ready, backing off by 5s"
                        );
                        LocalResource::Backoff {
                            until: Instant::now() + Duration::from_secs(5),
                            reason: "didn't start".to_string(),
                            attempt: next_attempt,
                        }
                    }
                    (None, LocalResource::Backoff { attempt, .. }) => {
                        // we need to discover next how to transition a local resource back from being in 'backoff' to starting... web
                        unreachable!("how the f do we get here?");
                    }
                    (None, LocalResource::Ready) => {
                        unreachable!("what/how can this happen? - how can a server not have a handler now, but be marked ready?")
                    }
                    (None, LocalResource::Failed { reason, .. }) => LocalResource::Failed {
                        reason: reason.to_string(),
                    },
                };
                debug!("local resource marked as {next}");
                act.local_resources.inner.insert(server_id.clone(), next);
            }

            let hashes = act
                .handlers
                .keys()
                .filter_map(|x| mapping.get(x).map(ToOwned::to_owned))
                .collect::<Vec<ServerConfig>>();

            let list = server_status_hash(hashes.as_slice());
            let observed_local = StateValue::new(list);
            let is_good = act.status.is(&observed_local);
            let should_reconcile = act.local_resources.should_reconcile();

            act.status.set_next(&observed_local, should_reconcile);

            state_writer.do_send(ServerStatusWriter {
                servers_status: act.status,
                server_resource_status: act.local_resources.as_resource_status(),
            });

            let now = Instant::now();
            // todo!("must choose how/when to reconcile based on child resource status");
            // let min = act
            //     .local_resources
            //     .inner
            //     .iter()
            //     .filter_map(|(id, resource)| match resource {
            //         LocalResource::Starting { .. } => Some(Duration::from_secs(0)),
            //         LocalResource::Backoff { until, .. } => until.checked_duration_since(now),
            //         LocalResource::Pending => None,
            //         LocalResource::Ready => None,
            //         LocalResource::Failed { .. } => None,
            //     })
            //     .sort();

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
