use crate::status_events_dto::ResourceStatus;
use crate::ActiveServer;
use bsnext_input::input_src::InputSrc;
use bsnext_input::server_config::{ServerConfig, ServerIdentity};
use bsnext_input::watchables::path_watchable::PathWatchable;
use bsnext_input::watchables::PathWatchables;
use bsnext_input::Input;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant, SystemTime};
use tracing::debug;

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
            ServiceStatus::Degraded { .. } => {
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

#[derive(Debug, Default, Clone)]
pub enum LocalResource {
    #[default]
    Pending,
    Starting {
        reason: String,
        attempt: usize,
    },
    Backoff {
        attempt: usize,
        reason: String,
        until: Instant,
    },
    Ready,
    Failed {
        reason: String,
    },
}

impl Display for LocalResource {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            LocalResource::Pending => "LocalResource::Pending".to_string(),
            LocalResource::Starting { attempt, .. } => {
                format!("LocalResource::Starting(attempt={attempt})")
            }
            LocalResource::Backoff { attempt, until, .. } => {
                let now = Instant::now();
                let c = SystemTime::now();
                let t = to_wall_clock(*until, now, c);
                format!("LocalResource::Backoff(attempt={attempt}, until={t})")
            }
            LocalResource::Ready => "LocalResource::Ready".to_string(),
            LocalResource::Failed { reason } => format!("LocalResource::Failed(reason = {reason})"),
        };
        write!(f, "{str}")
    }
}

impl LocalResource {
    pub fn progress(&mut self) {
        debug!("current = {self}");
        match self {
            LocalResource::Pending => {
                let next = LocalResource::Starting {
                    attempt: 1,
                    reason: "init".to_string(),
                };
                *self = next
            }
            LocalResource::Backoff { until, attempt, .. } => {
                let now = Instant::now();
                let due = until.checked_duration_since(now).is_some();
                let attempt_limit = 5;

                if due && *attempt < attempt_limit {
                    let next_attempt = *attempt + 1;
                    debug!("will move to 'starting' from 'backing off' because it was due, attempt is now {next_attempt}");
                    *self = LocalResource::Starting {
                        attempt: next_attempt,
                        reason: "init".to_string(),
                    }
                }
            }
            LocalResource::Starting { .. } => {}
            LocalResource::Ready => {}
            LocalResource::Failed { .. } => {}
        };
        debug!("   next = {self}");
    }
    pub fn mark_ready(&mut self) {
        *self = LocalResource::Ready;
    }
    pub fn degrade(&mut self) {
        match self {
            LocalResource::Pending => {
                unreachable!("this should be able to happen?")
            }
            LocalResource::Starting { attempt, .. } if *attempt == 5 => {
                debug!(attempt, "max attempts reached - marking as failed");
                *self = LocalResource::Failed {
                    reason: "max attempts reached".to_string(),
                }
            }
            LocalResource::Backoff { attempt, .. } if *attempt == 5 => {
                debug!(attempt, "max attempts reached - marking as failed");
                *self = LocalResource::Failed {
                    reason: "max attempts reached".to_string(),
                }
            }
            LocalResource::Starting { attempt, .. } => {
                let next_attempt = *attempt + 1;
                debug!(
                    attempt.prev = attempt,
                    attempt.next = next_attempt,
                    "observed state is not ready, backing off by 5s"
                );
                *self = LocalResource::Backoff {
                    until: Instant::now() + Duration::from_secs(5),
                    reason: "didn't start".to_string(),
                    attempt: next_attempt,
                }
            }

            LocalResource::Backoff { attempt, .. } => {
                let next_attempt = *attempt + 1;
                debug!(
                    attempt.prev = attempt,
                    attempt.next = next_attempt,
                    "observed was already backing off, increasing by 5s"
                );
                *self = LocalResource::Backoff {
                    until: Instant::now() + Duration::from_secs(5),
                    reason: "didn't start".to_string(),
                    attempt: next_attempt,
                }
            }
            LocalResource::Ready => {
                unreachable!("what/how can this happen? - how can a server not have a handler now, but be marked ready?")
            }
            LocalResource::Failed { .. } => {
                todo!("can it happen?")
            }
        }
        debug!("local resource marked as {self}");
    }
    pub fn to_status(&self, now: Instant, now_wall: SystemTime) -> ResourceStatus {
        match self {
            LocalResource::Pending => ResourceStatus::Pending,
            LocalResource::Starting { reason, .. } => ResourceStatus::Starting {
                reason: reason.clone(),
            },
            LocalResource::Ready => ResourceStatus::Ready,
            LocalResource::Failed { reason } => ResourceStatus::Failed {
                reason: reason.clone(),
            },
            LocalResource::Backoff {
                reason,
                attempt,
                until,
            } => ResourceStatus::Backoff {
                reason: reason.to_string(),
                attempt: *attempt,
                next_attempt_time: to_wall_clock(*until, now, now_wall),
            },
        }
    }
}

fn to_wall_clock(target: Instant, now: Instant, wall_now: SystemTime) -> DateTime<Utc> {
    match target.checked_duration_since(now) {
        Some(duration_diff) => wall_now + duration_diff,
        None => wall_now - now.duration_since(target),
    }
    .into()
}

#[derive(Debug, Default, Clone, Hash, Copy)]
pub enum NextReconcile {
    #[default]
    None,
    Duration {
        duration: Duration,
    },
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
    let mut identities = servers.iter().map(|x| x.resource_hash).collect::<Vec<_>>();
    identities.sort_unstable();

    let mut hasher = DefaultHasher::new();
    identities.hash(&mut hasher);
    hasher.finish()
}
