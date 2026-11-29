use crate::status_events_dto::ResourceStatus;
use crate::ActiveServer;
use bsnext_input::input_src::InputSrc;
use bsnext_input::server_config::{ServerConfig, ServerIdentity};
use bsnext_input::watchables::path_watchable::PathWatchable;
use bsnext_input::watchables::PathWatchables;
use bsnext_input::Input;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

#[derive(Debug, actix::Message)]
#[rtype(result = "(ServiceStatus, Input)")]
pub struct ServerStatusReader;

#[derive(Debug, actix::Message)]
#[rtype(result = "()")]
pub struct ServerStatusWriter {
    pub servers_status: ServiceStatus,
    pub server_resource_status: HashMap<ServerIdentity, ResourceStatus>,
}

#[derive(Debug, actix::Message)]
#[rtype(result = "(ServiceStatus, Input, Vec<InputSrc>)")]
pub struct MonitorStatusReader;

#[derive(Debug, actix::Message)]
#[rtype(result = "()")]
pub struct MonitorStatusWriter {
    pub monitor_status: ServiceStatus,
    pub monitor_resource_status: HashMap<PathWatchable, ResourceStatus>,
}

/// This is the event we'll broadcast, it will grow with more sub systems
#[derive(Debug)]
pub enum Transition {
    Server(ServerResource),
    PathMonitor(PathMonitorResource),
}

impl Transition {
    pub fn path_monitor(status: ResourceStatus, watchable: PathWatchable) -> Self {
        Transition::PathMonitor(PathMonitorResource::new(status, watchable))
    }
}

#[derive(Debug)]
pub struct ServerResource {
    pub status: ResourceStatus,
    pub server: ServerIdentity,
}

#[derive(Debug)]
pub struct PathMonitorResource {
    pub status: ResourceStatus,
    pub watchable: PathWatchable,
}

impl PathMonitorResource {
    pub fn new(status: ResourceStatus, watchable: PathWatchable) -> Self {
        Self { status, watchable }
    }
}

#[derive(Debug, Clone, Hash, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub struct StateValue {
    value: u64,
}

impl StateValue {
    pub fn new(value: u64) -> Self {
        Self { value }
    }
}

#[derive(Debug, Default, Clone, Hash, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub enum ServiceStatus {
    #[default]
    Idle,
    Reconciling {
        desired: StateValue,
        observed: Option<StateValue>,
    },
    Degraded {
        desired: StateValue,
    },
    Ready {
        observed: StateValue,
    },
}

impl ServiceStatus {
    pub fn observed(&self) -> Option<StateValue> {
        match self {
            ServiceStatus::Idle => None,
            ServiceStatus::Reconciling { observed, .. } => *observed,
            ServiceStatus::Ready { observed, .. } => Some(*observed),
            ServiceStatus::Degraded { .. } => None,
        }
    }
    pub fn is(&self, next_status: &StateValue) -> bool {
        match self {
            ServiceStatus::Idle => false,
            ServiceStatus::Degraded { .. } => false,
            ServiceStatus::Reconciling { observed: None, .. } => false,
            ServiceStatus::Reconciling {
                observed: Some(observed),
                ..
            } => observed == next_status,
            ServiceStatus::Ready { observed, .. } => observed == next_status,
        }
    }
    pub fn set_next(&mut self, observed_local: &StateValue, should_reconcile: bool) {
        let next = match self {
            ServiceStatus::Idle => self.clone(),
            ServiceStatus::Reconciling { desired, .. } if desired == observed_local => {
                tracing::debug!("will set ready, desired matched local");
                ServiceStatus::Ready {
                    observed: observed_local.to_owned(),
                }
            }
            ServiceStatus::Reconciling {
                desired,
                observed: _,
            } if should_reconcile => {
                tracing::debug!("still reconciling, but now it's a new thing");
                ServiceStatus::Reconciling {
                    desired: desired.to_owned(),
                    observed: Some(observed_local.to_owned()),
                }
            }
            ServiceStatus::Reconciling { desired, observed } => {
                tracing::debug!(?desired, ?observed, "marking as degraded");
                ServiceStatus::Degraded {
                    desired: desired.to_owned(),
                }
            }
            ServiceStatus::Degraded { desired } => {
                todo!("what to do when already degraded?")
            }
            ServiceStatus::Ready { observed } if observed == observed_local => {
                tracing::debug!("nothing to do!");
                todo!("not here");
            }
            ServiceStatus::Ready { observed } => {
                tracing::debug!("downgrading to reconciling");
                ServiceStatus::Reconciling {
                    desired: observed_local.to_owned(),
                    observed: Some(observed.to_owned()),
                }
            }
        };
        *self = next;
    }
}

#[derive(Debug, Default, Clone, Hash, Copy)]
pub enum NextReconcile {
    #[default]
    None,
    Duration {
        duration: Duration,
    },
}

fn reconcile_after(service_status: &ServiceStatus) -> NextReconcile {
    match service_status {
        ServiceStatus::Reconciling { .. } => NextReconcile::Duration {
            duration: Duration::from_secs(1),
        },
        ServiceStatus::Degraded { .. } => NextReconcile::Duration {
            duration: Duration::from_secs(10),
        },
        ServiceStatus::Idle => NextReconcile::None,
        ServiceStatus::Ready { .. } => NextReconcile::None,
    }
}

pub fn server_status_hash(servers: &[ServerConfig]) -> u64 {
    let mut identities = servers
        .iter()
        .map(|x| {
            let mut hasher = DefaultHasher::new();
            x.hash(&mut hasher);
            hasher.finish()
        })
        .collect::<Vec<_>>();
    identities.sort_unstable();

    let mut hasher = DefaultHasher::new();
    identities.hash(&mut hasher);
    hasher.finish()
}

pub fn monitor_status_hash(path_watchables: &PathWatchables) -> u64 {
    let mut identities = path_watchables
        .watchables
        .iter()
        .map(|x| {
            let mut hasher = DefaultHasher::new();
            x.hash(&mut hasher);
            hasher.finish()
        })
        .collect::<Vec<_>>();
    identities.sort_unstable();

    let mut hasher = DefaultHasher::new();
    identities.hash(&mut hasher);
    hasher.finish()
}

pub fn list_hash(items: &[u64]) -> u64 {
    let mut identities = items.iter().collect::<Vec<_>>();
    identities.sort_unstable();

    let mut hasher = DefaultHasher::new();
    identities.hash(&mut hasher);
    hasher.finish()
}

pub fn active_server_status_hash(servers: &[ActiveServer]) -> u64 {
    let mut identities = servers.iter().map(|x| x.content_hash).collect::<Vec<_>>();
    identities.sort_unstable();

    let mut hasher = DefaultHasher::new();
    identities.hash(&mut hasher);
    hasher.finish()
}
