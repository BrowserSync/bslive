use actix::{Actor, Addr, AsyncContext, Recipient, ResponseActFuture, ResponseFuture, WrapFuture};
use actix::{ActorFutureExt, Running};
use bsnext_dto::local_resource::{LocalResource, StartupPolicy};
use bsnext_dto::service_status::ServiceStatus;
use bsnext_dto::status_events::{MonitorStatusReader, MonitorStatusWriter};
use bsnext_dto::status_events_dto::ResourceStatus;
use bsnext_fs::FsEventContext;
use bsnext_input::input_src::InputSrc;
use bsnext_input::watchables::path_watchable::PathWatchable;
use bsnext_input::watchables::PathWatchables;
use bsnext_input::Input;
use bsnext_path_monitor::path_monitor::{ConnectedWatchers, PathMonitor, StopPathMonitor};
use bsnext_path_monitor::PathMonitorChangeset;
use futures_util::future::join_all;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use tracing::{debug, debug_span};

#[derive(Debug, Default)]
struct LocalResources {
    inner: HashMap<PathWatchable, LocalResource>,
}

impl LocalResources {
    pub(crate) fn remove(&mut self, p0: &PathWatchable) {
        self.inner.remove(p0);
    }
}

impl LocalResources {
    pub fn as_resource_status(&self) -> HashMap<PathWatchable, ResourceStatus> {
        let mut resource_status = HashMap::new();
        let now = Instant::now();
        let now_wall = SystemTime::now();
        for (server_id, local_resource) in &self.inner {
            resource_status.insert(server_id.clone(), local_resource.to_status(now, now_wall));
        }
        resource_status
    }
    pub fn ready(&mut self, id: &PathWatchable) {
        self.inner
            .entry(id.clone())
            .and_modify(|prev| prev.mark_ready());
    }
    pub fn degrade(&mut self, id: &PathWatchable) {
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

#[derive(Debug)]
pub struct PathMonitors {
    cwd: PathBuf,
    path_monitor_addresses: HashMap<PathWatchable, Addr<PathMonitor>>,
    local_resources: LocalResources,
    state_reader: Recipient<MonitorStatusReader>,
    state_writer: Recipient<MonitorStatusWriter>,
    status: ServiceStatus,
    status_hashes: Vec<u64>,
    recipient: Option<Recipient<PathMonitorChangeset>>,
    reconcile_count: usize,
}

impl PathMonitors {
    pub fn new(
        cwd: PathBuf,
        state_reader: Recipient<MonitorStatusReader>,
        state_writer: Recipient<MonitorStatusWriter>,
    ) -> Self {
        Self {
            cwd,
            path_monitor_addresses: Default::default(),
            local_resources: Default::default(),
            state_writer,
            state_reader,
            status_hashes: vec![],
            status: ServiceStatus::default(),
            recipient: None,
            reconcile_count: 0,
        }
    }
    pub fn reflect_desired_resource_state(&mut self, path_watchables: &[PathWatchable]) {
        let incoming = path_watchables
            .iter()
            .map(ToOwned::to_owned)
            .collect::<HashSet<_>>();
        let current = self
            .local_resources
            .inner
            .iter()
            .map(|(k, v)| k)
            .map(ToOwned::to_owned)
            .collect::<HashSet<_>>();

        let to_remove = current.difference(&incoming).collect::<Vec<_>>();
        for (id) in to_remove {
            tracing::debug!("removed {id}");
            self.local_resources.inner.remove(id);
        }

        for (index, path_watchable) in path_watchables.iter().enumerate() {
            let id = tracing::field::display(&path_watchable);
            let _g = debug_span!("path_watchable", index, id).entered();
            let entry = self
                .local_resources
                .inner
                .entry(path_watchable.clone())
                .or_default();

            // drive this resource forward
            *entry = entry.progress(Instant::now(), StartupPolicy::default());
        }
    }
    #[tracing::instrument(skip(self))]
    pub fn broadcast(&mut self) {
        self.state_writer.do_send(MonitorStatusWriter {
            monitor_status: self.status,
            monitor_resource_status: self.local_resources.as_resource_status(),
        });
    }

    pub fn record_side_effects(&mut self, changed: RequestMonitorResponse) {
        for (index, change) in changed.changes.into_iter().enumerate() {
            let watchable = change.path_watchable();
            let id = tracing::field::display(&watchable);
            let _g = debug_span!("path_monitor results", index, id).entered();
            match change {
                MonitorChildResult::Created(MonitorCreated { watchable, addr }) => {
                    debug!("inserted");
                    self.path_monitor_addresses.insert(watchable, addr);
                }
                MonitorChildResult::Stopped(path_watchable) => {
                    debug!("removed");
                    self.path_monitor_addresses.remove(&path_watchable);
                }
            }
        }
    }

    pub fn reflect_observed_state(
        &mut self,
        ids: &[PathWatchable],
        good_items: HashSet<PathWatchable>,
    ) {
        for (index, path_watchable) in ids.iter().enumerate() {
            let id = tracing::field::display(&path_watchable);
            let _g = debug_span!("checking observed state", index, id).entered();
            if good_items.contains(path_watchable) {
                self.local_resources.ready(path_watchable);
            } else {
                self.local_resources.degrade(path_watchable);
            }
        }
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

#[derive(Debug, Hash, Clone, Copy, actix::Message)]
#[rtype(result = "()")]
pub struct ReconcileLater {
    prev: usize,
}

impl actix::Handler<ReconcileLater> for PathMonitors {
    type Result = ();

    fn handle(&mut self, msg: ReconcileLater, ctx: &mut Self::Context) -> Self::Result {
        if msg.prev != self.reconcile_count {
            tracing::debug!(?msg.prev, ?self.reconcile_count, "bail");
            return ();
        }
        ctx.notify(ResolveMonitors)
    }
}

impl actix::Actor for PathMonitors {
    type Context = actix::Context<Self>;

    fn started(&mut self, _ctx: &mut Self::Context) {
        tracing::trace!(actor.name = "PathMonitors", actor.lifecyle = "started");
    }

    fn stopping(&mut self, _ctx: &mut Self::Context) -> Running {
        tracing::trace!(actor.name = "PathMonitors", actor.lifecyle = "stopping");
        Running::Stop
    }

    fn stopped(&mut self, _ctx: &mut Self::Context) {
        tracing::trace!(actor.name = "PathMonitors", actor.lifecyle = "stopped");
        self.local_resources.inner.clear();
    }
}

#[derive(actix::Message)]
#[rtype(result = "RequestMonitorResponse")]
pub struct RequestMonitor {
    inner: PathWatchables,
    recipient: Recipient<PathMonitorChangeset>,
    cwd: PathBuf,
}

#[derive(Debug)]
pub struct RequestMonitorResponse {
    pub changes: Vec<MonitorChildResult>,
}

impl RequestMonitor {
    pub(crate) fn new(
        inner: PathWatchables,
        recipient: Recipient<PathMonitorChangeset>,
        cwd: &Path,
    ) -> Self {
        Self {
            inner,
            recipient,
            cwd: cwd.to_owned(),
        }
    }
}

#[derive(Debug)]
pub struct MonitorCreated {
    watchable: PathWatchable,
    addr: Addr<PathMonitor>,
}

#[derive(Debug)]
pub enum MonitorChildResult {
    Created(MonitorCreated),
    Stopped(PathWatchable),
}

impl MonitorChildResult {
    pub fn path_watchable(&self) -> PathWatchable {
        match self {
            MonitorChildResult::Created(MonitorCreated { watchable, .. }) => watchable.clone(),
            MonitorChildResult::Stopped(path_monitor) => path_monitor.clone(),
        }
    }
}

impl actix::Handler<RequestMonitor> for PathMonitors {
    type Result = ResponseFuture<RequestMonitorResponse>;

    #[tracing::instrument(skip_all, name = "RequestMonitor->Monitor")]
    fn handle(
        &mut self,
        RequestMonitor {
            inner,
            recipient,
            cwd,
        }: RequestMonitor,
        _ctx: &mut Self::Context,
    ) -> Self::Result {
        debug!("{}", file!());

        let existing = self.path_monitor_addresses.keys().collect::<BTreeSet<_>>();
        let incoming = inner.watchables.iter().collect::<BTreeSet<_>>();

        let in_both = incoming.intersection(&existing).collect::<Vec<_>>();
        let to_skip = self
            .local_resources
            .inner
            .iter()
            .filter_map(|(path_watchable, local_resource)| match local_resource {
                LocalResource::Failed { .. } => Some(path_watchable.clone()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let to_add = incoming
            .difference(&existing)
            .filter(|x| !to_skip.contains(x))
            .collect::<Vec<_>>();
        let to_remove = existing.difference(&incoming).collect::<Vec<_>>();

        debug!("{} duplicates", in_both.len());
        debug!("{} monitors to remove", to_remove.len());
        debug!("{} monitors to add", to_add.len());
        debug!("{} monitors to skip", to_skip.len());

        let mut changes: Vec<MonitorChildResult> = vec![];

        for any_watchable in to_remove {
            if let Some(path_monitor_addr) = self.path_monitor_addresses.get(any_watchable) {
                path_monitor_addr.do_send(StopPathMonitor);
            }
            changes.push(MonitorChildResult::Stopped((*any_watchable).clone()))
        }

        for (index, path_watchable) in to_add.into_iter().enumerate() {
            let span = debug_span!("{}", index);
            let _guard = span.enter();
            let watchable_hash = path_watchable.as_id();
            let paths = path_watchable
                .watch_paths()
                .into_iter()
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>();

            tracing::trace!(?watchable_hash);

            let fs_ctx = match path_watchable {
                PathWatchable::Server(watchable) => {
                    let id = watchable.server_identity.as_id();
                    FsEventContext::new(id, watchable_hash)
                }
                PathWatchable::Route(watchable) => {
                    let id = watchable.server_identity.as_id();
                    FsEventContext::new(id, watchable_hash)
                }
                PathWatchable::Any(_) => FsEventContext::new(watchable_hash, watchable_hash),
                PathWatchable::Input(_) => FsEventContext::for_root(watchable_hash),
            };

            tracing::trace!(?fs_ctx);

            let spec = path_watchable.spec();
            tracing::trace!(?spec);

            let debounce = path_watchable.debounce();
            tracing::trace!(?debounce);

            let path_monitor = PathMonitor::new(
                recipient.clone(),
                debounce,
                cwd.clone(),
                fs_ctx,
                spec.clone(),
                paths,
            );

            let path_monitor_addr = path_monitor.start();

            changes.push(MonitorChildResult::Created(MonitorCreated {
                watchable: (**path_watchable).clone(),
                addr: path_monitor_addr,
            }))
        }

        Box::pin(async move { RequestMonitorResponse { changes } })
    }
}

/// Message to monitor file system paths based on the current input configuration.
///
/// This handler processes an `Input` configuration to determine which paths should be
/// monitored for file system changes. It:
/// - Converts the input into a collection of watchables based on the configured watch strategy
///   (routes, servers, or any custom watchers)
/// - Sends these watchables to the `Monitor` actor to create individual `PathMonitor` instances
/// - Registers the resulting task specifications with the system for later use in handling
///   file system events
///
/// The monitoring configuration respects the `watchers` and `infer` settings in the input,
/// allowing for flexible control over which files and directories are watched.
#[derive(actix::Message)]
#[rtype(result = "Result<(), anyhow::Error>")]
pub struct ResolveMonitors;

impl Default for ResolveMonitors {
    fn default() -> Self {
        Self::new()
    }
}

impl ResolveMonitors {
    pub fn new() -> Self {
        Self
    }
}

impl actix::Handler<ResolveMonitors> for PathMonitors {
    type Result = ResponseActFuture<Self, Result<(), anyhow::Error>>;

    fn handle(&mut self, _msg: ResolveMonitors, ctx: &mut Self::Context) -> Self::Result {
        let _cwd = self.cwd.clone();
        tracing::info!("ResolveMonitors-> {}", self.reconcile_count);
        let monitors_addr = ctx.address();
        let state_reader = self.state_reader.clone();
        let local_status = self.status;
        let _local_hashes = self.status_hashes.clone();
        let Some(_recipient) = self.recipient.clone() else {
            todo!("How can this happen?");
        };
        let future = async move {
            let _ = monitors_addr.send(TryEvict).await?;
            let res = state_reader.send(MonitorStatusReader).await?;
            let (sys_service_status, input, input_srcs) = res;

            if let (ServiceStatus::Ready { .. }, ServiceStatus::Ready { .. }) =
                (sys_service_status, local_status)
            {
                tracing::info!("doing nothing, sys + local state match");
                tracing::info!(?sys_service_status);
                tracing::info!(?local_status);
                return Ok(None);
            }

            let expected_id = match sys_service_status {
                ServiceStatus::Idle => todo!("how can we get here?"),
                ServiceStatus::Reconciling { desired, .. } => desired,
                ServiceStatus::Ready { observed, .. } => observed,
                ServiceStatus::Degraded { desired } => desired,
            };

            Ok(Some((expected_id, input, input_srcs)))
        };

        Box::pin(future.into_actor(self).map(|res: anyhow::Result<_>, actor, ctx| {
            let res = res?;
            match res {
                None => {
                    tracing::debug!("--- we decided there's nothing to do because local and remote states match")
                }
                Some((desired, input, input_src)) => {
                    tracing::debug!("+++ There's something to reconcile...");
                    actor.status = ServiceStatus::Reconciling {
                        desired,
                        observed: actor.status.observed(),
                    };
                    actor.reconcile_count += 1;
                    ctx.notify(TryReconcile { input, input_src });
                }
            }
            Ok::<_, anyhow::Error>(())
        }))
    }
}

#[derive(actix::Message)]
#[rtype(result = "Result<(), anyhow::Error>")]
struct TryReconcile {
    input: Input,
    input_src: Vec<InputSrc>,
}

impl actix::Handler<TryReconcile> for PathMonitors {
    type Result = ResponseActFuture<Self, Result<(), anyhow::Error>>;

    fn handle(&mut self, msg: TryReconcile, ctx: &mut Self::Context) -> Self::Result {
        let input = msg.input;
        let input_src = msg.input_src;
        let Some(recipient) = self.recipient.clone() else {
            todo!("How can this happen?");
        };

        let watchables = PathWatchables::new(&input, &input_src, self.cwd.as_ref());
        let ids = watchables
            .watchables
            .iter()
            .map(|x| x.clone())
            .collect::<Vec<_>>();

        self.reflect_desired_resource_state(&watchables.watchables);
        self.broadcast();

        let request = RequestMonitor::new(watchables, recipient, &self.cwd);
        let f = ctx.address().send(request);

        Box::pin(f.into_actor(self).map(move |res, act, ctx| {
            let res = res?;
            act.record_side_effects(res);
            ctx.notify(TryRead { ids });
            Ok(())
        }))
    }
}

#[derive(actix::Message)]
#[rtype(result = "Result<(), anyhow::Error>")]
struct TryRead {
    ids: Vec<PathWatchable>,
}

impl actix::Handler<TryRead> for PathMonitors {
    type Result = ResponseActFuture<Self, Result<(), anyhow::Error>>;

    fn handle(&mut self, msg: TryRead, _ctx: &mut Self::Context) -> Self::Result {
        let lookups = self
            .path_monitor_addresses
            .iter()
            .map(move |(path_watchable, addr)| {
                addr.send(ConnectedWatchers {
                    id: path_watchable.clone(),
                })
            })
            .collect::<Vec<_>>();
        let f = async move {
            let res = join_all(lookups).await;
            Ok(res)
        };
        Box::pin(
            f.into_actor(self)
                .map(move |res: anyhow::Result<_>, act, ctx| {
                    let res = res?;
                    let good_items = res
                        .into_iter()
                        .filter_map(|item| match item {
                            Ok(con) if con.observed_len == con.desired_len => Some(con.id),
                            _ => None,
                        })
                        .collect::<HashSet<_>>();

                    act.reflect_observed_state(&msg.ids, good_items);
                    act.broadcast();

                    if let Some((when, what)) = act.schedule_next() {
                        debug!("would schedule another for: {when:?}, count: {}", what.prev);
                        ctx.notify_later(what, when);
                    }
                    Ok(())
                }),
        )
    }
}

#[derive(actix::Message)]
#[rtype(result = "Result<(), anyhow::Error>")]
struct TryEvict;

impl actix::Handler<TryEvict> for PathMonitors {
    type Result = ResponseActFuture<Self, Result<(), anyhow::Error>>;

    fn handle(&mut self, _msg: TryEvict, _ctx: &mut Self::Context) -> Self::Result {
        let addrs = self.path_monitor_addresses.clone();
        let addr_len = addrs.len();

        let future = async move {
            tracing::debug!(
                "will ask {} addresses for their ConnectedWatchers",
                addr_len
            );
            let mut removals = vec![];
            for (path_watchable, addr) in addrs {
                let re = addr
                    .send(ConnectedWatchers {
                        id: path_watchable.clone(),
                    })
                    .await?;
                if re.observed_len != re.desired_len {
                    removals.push(path_watchable);
                }
            }

            if !removals.is_empty() {
                return Ok::<_, anyhow::Error>(Some(removals));
            }

            Ok::<_, anyhow::Error>(None)
        };

        Box::pin(future.into_actor(self).map(|res, act, _ctx| {
            if let Ok(Some(removals)) = res {
                tracing::debug!(
                    "removing {} path watchables because they never connected",
                    removals.len()
                );
                for path_watchable in removals {
                    act.path_monitor_addresses.remove(&path_watchable);
                }
            }
            Ok(())
        }))
    }
}

#[derive(actix::Message)]
#[rtype(result = "()")]
pub struct ConfigureRecipient {
    recipient: Recipient<PathMonitorChangeset>,
}

impl ConfigureRecipient {
    pub fn new(recipient: Recipient<PathMonitorChangeset>) -> Self {
        Self { recipient }
    }
}

impl actix::Handler<ConfigureRecipient> for PathMonitors {
    type Result = ();

    fn handle(&mut self, msg: ConfigureRecipient, _ctx: &mut Self::Context) -> Self::Result {
        self.recipient = Some(msg.recipient);
    }
}
