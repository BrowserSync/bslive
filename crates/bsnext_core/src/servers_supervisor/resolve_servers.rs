use crate::server::handler_client_config::ClientConfigChange;
use crate::server::handler_routes_updated::RoutesUpdated;
use crate::servers_supervisor::actor::{ChildHandler, LocalResource, ServersSupervisor};
use crate::servers_supervisor::input_changed_handler::{InputChanged, InputChangedResponse};
use actix::ActorFutureExt;
use actix::{AsyncContext, ResponseActFuture, WrapFuture};
use actix_rt::Arbiter;
use bsnext_dto::any_event::AnyEvent;
use bsnext_dto::external_events::ExternalEventsDTO;
use bsnext_dto::server_events::{ChildResult, ServerError};
use bsnext_dto::status_events::{
    active_server_status_hash, list_hash, server_status_hash, MonitorStatusWriter,
    ServerStatusReader, ServerStatusWriter, ServiceStatus, StateValue,
};
use bsnext_dto::ServerChangesetDTO;
use bsnext_input::input_src::InputSrc;
use bsnext_input::server_config::{ServerConfig, ServerIdentity};
use bsnext_input::watchables::path_watchable::PathWatchable;
use bsnext_input::Input;
use std::collections::HashMap;
use std::time::Duration;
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
    fn handle(&mut self, _msg: ResolveServers, ctx: &mut Self::Context) -> Self::Result {
        let addr = ctx.address();
        let sender = self.sender.clone();
        let local_status = self.status;
        let state_writer = self.state_writer.clone();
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
                            ctx.notify(TryReconcile { input });
                        }
                        None => {
                            tracing::debug!("--- we decided there's nothing to do because local and remote states match")
                        }
                    }

                    // dbg!(&desired);
                    // dbg!(&act.status);
                    // dbg!(res);
                    // match res {
                    //     Err(e) => {
                    //         tracing::info!(e = ?e, "got error?");
                    //         return Ok(());
                    //     }
                    //     Ok(None) => {
                    //         tracing::info!("got None, returning with nothing to do...?");
                    //         return Ok(());
                    //     }
                    //     Ok(Some((desired, result_set))) => {
                    //         tracing::info!("got result_set");
                    //         debug!(
                    //             "result_set from resolve servers {}",
                    //             result_set.changes.len()
                    //         );
                    //
                    //         for (maybe_addr, x) in &result_set.changes {
                    //             match x {
                    //                 ChildResult::Stopped(id) => {
                    //                     act.handlers.remove(id);
                    //                 }
                    //                 ChildResult::Created(c) if maybe_addr.is_some() => {
                    //                     let child_handler = ChildHandler {
                    //                         actor_address: maybe_addr.clone().expect("guarded above"),
                    //                         identity: c.server_handler.identity.clone(),
                    //                         socket_addr: c.server_handler.socket_addr,
                    //                         content_hash: c.server_handler.content_hash,
                    //                     };
                    //                     act.handlers
                    //                         .insert(child_handler.identity.clone(), child_handler.clone());
                    //                 }
                    //                 ChildResult::Created(_c) => {
                    //                     unreachable!("can't be created without")
                    //                 }
                    //                 ChildResult::Patched(p) if maybe_addr.is_some() => {
                    //                     // todo: must mark new content_id...
                    //                     tracing::info!(
                    //                         content_hash = p.server_handler.content_hash,
                    //                         next_content_hash = p.next_content_hash,
                    //                         "next--"
                    //                     );
                    //                     if let Some(t) = act.handlers.get_mut(&p.server_handler.identity) {
                    //                         t.content_hash = p.next_content_hash;
                    //                     }
                    //                     if let Some(child_actor) = maybe_addr {
                    //                         child_actor.do_send(ClientConfigChange {
                    //                             change_set: p.client_config_change_set.clone(),
                    //                         });
                    //                         child_actor.do_send(RoutesUpdated {
                    //                             change_set: p.route_change_set.clone(),
                    //                         })
                    //                     } else {
                    //                         tracing::error!("missing actor addr where it was needed")
                    //                     }
                    //                 }
                    //                 ChildResult::Patched(p) => {
                    //                     debug!("ChildResult::Patched {:?}", p);
                    //                 }
                    //                 ChildResult::PatchErr(e) => {
                    //                     debug!("ChildResult::PatchErr {:?}", e);
                    //                 }
                    //                 ChildResult::CreateErr(e) => {
                    //                     debug!("ChildResult::CreateErr {:?}", e);
                    //                 }
                    //             }
                    //         }
                    //
                    //         let res: Vec<ChildResult> = result_set
                    //             .changes
                    //             .into_iter()
                    //             .map(|(_, child_result)| child_result)
                    //             .collect();
                    //
                    //         let resp = act.active_servers();
                    //         let observed = StateValue::new(active_server_status_hash(&resp.servers));
                    //         let len = resp.servers.len();
                    //
                    //         if observed == desired {
                    //             act.status = ServiceStatus::Ready { observed };
                    //         } else {
                    //             // todo!("will set to reconciling... but is it?");
                    //             act.status = ServiceStatus::Reconciling {
                    //                 desired,
                    //                 observed: Some(observed),
                    //             };
                    //         }
                    //
                    //         state_writer.do_send(ServerStatusWriter {
                    //             servers_status: act.status,
                    //             server_resource_status: HashMap::default(),
                    //         });
                    //
                    //         ctx.notify_later(ResolveServers, Duration::from_millis(1000));
                    //
                    //         // Arbiter::current().spawn({
                    //         //     let dto = ServerChangesetDTO::from_changes(&resp, &res);
                    //         //     async move {
                    //         //         let _ = sender
                    //         //             .send(AnyEvent::External(ExternalEventsDTO::ServerChangeset(dto)))
                    //         //             .await;
                    //         //     }
                    //         // });
                    //     }
                    // }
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
        for server_config in &msg.input.servers {
            self.local_state
                .inner
                .entry(server_config.identity.clone())
                .or_default();
        }
        let evt = ServerStatusWriter {
            servers_status: self.status,
            server_resource_status: self.local_state.as_resource_status(),
        };
        state_writer.do_send(evt);
        let f = ctx.address().send(InputChanged { input: msg.input });
        Box::pin(f.into_actor(self).map(move |res, act, ctx| {
            let res = res?;
            for (maybe_addr, x) in &res.changes {
                match &x {
                    ChildResult::Stopped(id) => {
                        act.handlers.remove(id);
                    }
                    ChildResult::Created(c) if maybe_addr.is_some() => {
                        let child_handler = ChildHandler {
                            actor_address: maybe_addr.clone().expect("guarded above"),
                            identity: c.server_handler.identity.clone(),
                            socket_addr: c.server_handler.socket_addr,
                            content_hash: c.server_handler.content_hash,
                        };
                        act.handlers
                            .insert(child_handler.identity.clone(), child_handler.clone());
                    }
                    ChildResult::Created(_c) => {
                        unreachable!("can't be created without")
                    }
                    ChildResult::Patched(p) if maybe_addr.is_some() => {
                        // todo: must mark new content_id...
                        tracing::info!(
                            content_hash = p.server_handler.content_hash,
                            next_content_hash = p.next_content_hash,
                            "next--"
                        );
                        if let Some(t) = act.handlers.get_mut(&p.server_handler.identity) {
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
            for (server_id) in ids {
                let maybe_handler = act.handlers.get(&server_id);
                let prev_local = act.local_state.inner.get(&server_id).expect("how?");
                let next: LocalResource = match (maybe_handler, prev_local) {
                    (Some(..), ..) => LocalResource::Ready,
                    (None, LocalResource::Pending) => LocalResource::Waiting {
                        reason: "was pending...".to_string(),
                        attempts: 1,
                    },
                    (None, LocalResource::Waiting { attempts, .. }) if *attempts == 5 => {
                        LocalResource::Failed {
                            reason: "max attempts reached".to_string(),
                        }
                    }
                    (None, LocalResource::Waiting { attempts, .. }) => LocalResource::Waiting {
                        reason: "didn't start".to_string(),
                        attempts: attempts + 1,
                    },
                    (None, LocalResource::Ready) => LocalResource::Waiting {
                        reason: "was ready, lost?".to_string(),
                        attempts: 0,
                    },
                    (None, LocalResource::Failed { reason, .. }) => LocalResource::Failed {
                        reason: reason.to_string(),
                    },
                };
                act.local_state.inner.insert(server_id, next);
            }

            let hashes = act
                .handlers
                .keys()
                .filter_map(|x| mapping.get(x).map(ToOwned::to_owned))
                .collect::<Vec<ServerConfig>>();

            let list = server_status_hash(hashes.as_slice());
            let observed_local = StateValue::new(list);
            match act.status {
                ServiceStatus::Idle => {}
                ServiceStatus::Reconciling { desired, .. } if desired == observed_local => {
                    tracing::debug!("will set ready, desired matched local");
                    act.status = ServiceStatus::Ready {
                        observed: observed_local,
                    };
                }
                ServiceStatus::Reconciling {
                    desired,
                    observed: _,
                } => {
                    tracing::debug!("still reconciling, but now it's a new thing");
                    act.status = ServiceStatus::Reconciling {
                        desired,
                        observed: Some(observed_local),
                    };
                }
                ServiceStatus::Ready { observed } if observed == observed_local => {
                    tracing::debug!("nothing to do!");
                }
                ServiceStatus::Ready { observed } => {
                    tracing::debug!("downgrading to reconciling");
                    act.status = ServiceStatus::Reconciling {
                        desired: observed_local,
                        observed: Some(observed),
                    };
                }
            }

            state_writer.do_send(ServerStatusWriter {
                servers_status: act.status,
                server_resource_status: act.local_state.as_resource_status(),
            });

            ctx.notify_later(ResolveServers, Duration::from_secs(1));

            Ok(())
        }))
    }
}
