use crate::service_status::ServiceStatus;
use crate::status_events_dto::ResourceStatus;
use crate::ActiveServer;
use bsnext_input::input_src::InputSrc;
use bsnext_input::server_config::{ServerConfig, ServerIdentity};
use bsnext_input::watchables::path_watchable::PathWatchable;
use bsnext_input::watchables::PathWatchables;
use bsnext_input::Input;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, actix::Message)]
#[rtype(result = "(ServiceStatus, Input)")]
pub struct ServerStatusReader;

#[derive(Debug, actix::Message)]
#[rtype(result = "()")]
pub struct ServerStatusWriter {
    pub servers_status: ServiceStatus,
    pub server_resource_status: HashMap<ServerIdentity, ResourceStatus>,
    pub with_handlers: HashMap<ServerIdentity, SocketAddr>,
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
    pub fn server(
        status: ResourceStatus,
        server_id: ServerIdentity,
        socket_addr: Option<SocketAddr>,
    ) -> Self {
        Transition::Server(ServerResource::new(status, server_id, socket_addr))
    }
}

#[derive(Debug)]
pub struct ServerResource {
    pub status: ResourceStatus,
    pub server_id: ServerIdentity,
    pub socket_addr: Option<SocketAddr>,
}
impl ServerResource {
    pub fn new(
        status: ResourceStatus,
        server_id: ServerIdentity,
        socket_addr: Option<SocketAddr>,
    ) -> Self {
        Self {
            status,
            server_id,
            socket_addr,
        }
    }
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

pub(crate) fn to_wall_clock(target: Instant, now: Instant, wall_now: SystemTime) -> DateTime<Utc> {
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
