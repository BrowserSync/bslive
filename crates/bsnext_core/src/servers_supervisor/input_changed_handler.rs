use crate::runtime_ctx::RuntimeCtx;
use crate::server::actor::ServerActor;
use crate::server::handler_listen::Listen;
use crate::server::handler_patch::Patch;
use crate::server::handler_stop::Stop;
use crate::servers_supervisor::actor::ServersSupervisor;
use actix::{Actor, Addr, AsyncContext};
use bsnext_dto::local_resource::LocalResource;
use bsnext_dto::server_events::{
    ChildCreated, ChildHandlerMinimal, ChildNotCreated, ChildNotPatched, ChildPatched, ChildResult,
    PatchError,
};
use bsnext_input::Input;
use futures_util::future::join_all;
use futures_util::FutureExt;
use std::collections::HashSet;
use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::pin::Pin;
use tracing::{span, Instrument, Level};

#[derive(actix::Message)]
#[rtype(result = "InputChangedResponse")]
pub struct InputChanged {
    pub input: Input,
}

#[derive(Debug)]
pub struct InputChangedResponse {
    pub changes: Vec<(Option<Addr<ServerActor>>, ChildResult)>,
}

impl InputChangedResponse {
    pub fn from_changes(changes: Vec<(Option<Addr<ServerActor>>, ChildResult)>) -> Self {
        Self { changes }
    }
}

impl actix::Handler<InputChanged> for ServersSupervisor {
    type Result = Pin<Box<dyn Future<Output = InputChangedResponse>>>;

    fn handle(&mut self, msg: InputChanged, ctx: &mut Self::Context) -> Self::Result {
        let input = msg.input;
        let self_addr = ctx.address();
        let span = span!(Level::TRACE, "input_changed");
        let _guard = span.enter();

        let existing: HashSet<_> = self.handlers.values().map(|v| v.identity.clone()).collect();
        let incoming: HashSet<_> = input.servers.iter().map(|s| s.identity.clone()).collect();

        let startup = incoming.difference(&existing).collect::<HashSet<_>>();
        tracing::debug!("{} startup jobs", startup.len());
        for server_id in &startup {
            tracing::debug!(" -> {server_id}");
        }
        let shutdown = existing.difference(&incoming).collect::<HashSet<_>>();
        tracing::debug!("{} shutdown jobs", shutdown.len());
        for server_id in &shutdown {
            tracing::debug!(" -> {server_id}");
        }
        let patch = existing.intersection(&incoming).collect::<HashSet<_>>();
        tracing::debug!("{} patch jobs", patch.len());
        for server_id in &patch {
            tracing::debug!(" -> {server_id}");
        }

        let marked_starting_only = startup
            .into_iter()
            .filter_map(|id| match self.local_resources.inner.get(id) {
                Some(LocalResource::Starting { .. }) => input
                    .servers
                    .iter()
                    .find(|x| x.identity == *id)
                    .map(ToOwned::to_owned),
                _ => None,
            })
            .collect::<Vec<_>>();

        let shutdown_jobs = shutdown
            .into_iter()
            .filter_map(|identity| self.handlers.get(identity).map(ToOwned::to_owned))
            .collect::<Vec<_>>();

        // skip servers marked as failed
        let start_jobs = marked_starting_only
            .iter()
            .filter_map(|server_config| {
                input
                    .servers
                    .iter()
                    .find(|x| x.identity == server_config.identity)
                    .map(ToOwned::to_owned)
            })
            .collect::<Vec<_>>();

        let patch_jobs = patch
            .iter()
            .filter_map(|s| {
                let child = self.handlers.get(s).map(ToOwned::to_owned);
                let input = input
                    .servers
                    .iter()
                    .find(|x| x.identity == **s)
                    .map(ToOwned::to_owned);
                match (child, input) {
                    (Some(child), Some(config)) => Some((child, config)),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();

        Box::pin(
            async move {
                let shutdown_futs = shutdown_jobs.iter().map(|x| x.actor_address.send(Stop));
                let shutdown_results = join_all(shutdown_futs).await;
                let shutdown_child_results =
                    shutdown_results
                        .iter()
                        .zip(shutdown_jobs)
                        .map(|(r, h)| match r {
                            Ok(_) => (None, ChildResult::Stopped(h.identity.clone())),
                            Err(er) => unreachable!("{}", er),
                        });

                tracing::debug!("starting {:?} servers", start_jobs.len());
                let fts = start_jobs.into_iter().map(|server_config| {
                    let server = ServerActor::new_from_config(server_config.clone());
                    let actor_addr = server.start();
                    let actor_addr_c = actor_addr.clone();
                    let original_config = server_config.clone();
                    actor_addr
                        .send(Listen {
                            // todo: tie this to the input somehow?
                            runtime_ctx: RuntimeCtx::default(),
                            parent: self_addr.clone().recipient(),
                            evt_receiver: self_addr.clone().recipient(),
                        })
                        .map(|r| (r, original_config, actor_addr_c))
                });
                let results = join_all(fts).await;
                let start_child_results = results.into_iter().map(|(r, c, addr)| match r {
                    Ok(Ok(socket_addr)) => {
                        let mut hasher = DefaultHasher::new();
                        c.hash(&mut hasher);
                        let content_hash = hasher.finish();
                        let evt = ChildResult::Created(ChildCreated {
                            server_handler: ChildHandlerMinimal {
                                identity: c.identity,
                                socket_addr,
                                resource_hash: content_hash,
                            },
                        });
                        (Some(addr), evt)
                    }
                    Ok(Err(err)) => {
                        let evt = ChildResult::CreateErr(ChildNotCreated {
                            server_error: err,
                            identity: c.identity.clone(),
                        });
                        (None, evt)
                    }
                    Err(e) => unreachable!("{}", e),
                });

                let patch_futures = patch_jobs.into_iter().map(|(child, server_config)| {
                    let mut hasher = DefaultHasher::new();
                    server_config.hash(&mut hasher);
                    let resource_hash = hasher.finish();
                    child
                        .actor_address
                        .send(Patch { server_config })
                        .map(move |r| (r, child, resource_hash))
                });
                let results = join_all(patch_futures).await;
                let patch_child_results =
                    results
                        .into_iter()
                        .map(|(r, child_handler, next_content_hash)| match r {
                            Ok(Ok((route_change_set, client_config_change_set))) => {
                                let evt = ChildResult::Patched(ChildPatched {
                                    server_handler: child_handler.minimal(),
                                    route_change_set,
                                    client_config_change_set,
                                    next_resource_hash: next_content_hash,
                                });
                                (Some(child_handler.actor_address), evt)
                            }
                            Ok(Err(err)) => {
                                let evt = ChildResult::PatchErr(ChildNotPatched {
                                    patch_error: PatchError::DidNotPatch {
                                        reason: err.to_string(),
                                    },
                                    identity: child_handler.identity.clone(),
                                });
                                (None, evt)
                            }
                            Err(_) => unreachable!("mailbox error on patch"),
                        });

                let changes = shutdown_child_results
                    .chain(start_child_results)
                    .chain(patch_child_results)
                    .collect::<Vec<_>>();

                InputChangedResponse::from_changes(changes)
            }
            .instrument(span.clone()),
        )
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::time::{Duration, Instant};
    #[test]
    fn test_time_comparison() {
        let _ = r"###

    This test shows 'saturating_duration_since' -> feed it a due time and 'now'
    and it will return the lowest duration to the next due date, or 0 if there's
    something overdue.

    ###";
        let now = Instant::now();
        let time_set = now - Duration::from_millis(5000);

        let due_time_1 = time_set + Duration::from_secs(4);
        let due_time_2 = time_set + Duration::from_secs(6);
        let due_time_3 = time_set + Duration::from_secs(10);
        let due_time_4 = time_set + Duration::from_secs(40);

        let mut due_times = vec![due_time_1, due_time_2, due_time_3, due_time_4];
        let mut times = due_times
            .iter()
            .map(|due| due.saturating_duration_since(now))
            .collect::<Vec<_>>();

        let min = times.iter().min();
        assert_eq!(min, Some(&Duration::from_secs(0)));
    }
    #[test]
    fn test_simple_due() {
        let _ = r"###

        ###";
        let now = Instant::now();
        let set_time = now - Duration::from_secs(5);
        let due_time = set_time + Duration::from_millis(5000);

        let is_due = due_time.checked_duration_since(now);

        assert_eq!(is_due, Some(Duration::from_secs(0)));
    }
    #[test]
    fn test_simple_due_1() {
        let now = Instant::now();
        let set_time = now - Duration::from_secs(5);
        let due_time = set_time + Duration::from_millis(5001);
        let is_overdue = due_time.checked_duration_since(now).is_some();
        assert_eq!(is_overdue, true);

        let due_time = set_time + Duration::from_millis(5000);
        let is_due = due_time.checked_duration_since(now).is_some();
        assert_eq!(is_due, true);

        let due_time = set_time + Duration::from_millis(4999);
        let is_due = due_time.checked_duration_since(now).is_some();
        assert_eq!(is_due, false);
    }
}
