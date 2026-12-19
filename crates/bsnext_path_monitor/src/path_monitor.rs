use crate::PathMonitorChangeset;
use crate::watch_paths_msg::WatchPaths;
use actix::{
    ActorContext, Addr, AsyncContext, Context, Handler, Recipient, ResponseFuture, StreamHandler,
};
use actix_rt::Arbiter;
use bsnext_fs::actor::FsWatcher;
use bsnext_fs::filter::{Filter, FilterScope};
use bsnext_fs::stop_handler::StopWatcher;
use bsnext_fs::{Debounce, FsEvent, FsEventContext, FsEventKind, PathDescriptionOwned};
use bsnext_input::route::{PathPattern, WatchSpec};
use bsnext_input::watchables::path_watchable::PathWatchable;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tracing::{debug, debug_span};

#[derive(Debug)]
pub struct PathMonitor {
    pub(crate) cwd: PathBuf,
    pub(crate) fs_ctx: FsEventContext,
    pub(crate) debounce: Debounce,
    pub(crate) watch_spec: WatchSpec,
    pub(crate) addrs: Vec<Addr<FsWatcher>>,
    pub(crate) recipient: Recipient<PathMonitorChangeset>,
    pub paths: Vec<PathBuf>,
    pub(crate) inner_sender: tokio::sync::mpsc::Sender<FsEvent>,
    pub(crate) inner_receiver: Option<tokio::sync::mpsc::Receiver<FsEvent>>,
}

impl PathMonitor {
    pub fn new(
        recipient: Recipient<PathMonitorChangeset>,
        debounce: Debounce,
        cwd: PathBuf,
        fs_ctx: FsEventContext,
        watch_spec: WatchSpec,
        paths: Vec<PathBuf>,
    ) -> Self {
        let (inner_sender, inner_receiver) = mpsc::channel::<FsEvent>(1);
        Self {
            recipient,
            debounce,
            cwd,
            addrs: vec![],
            fs_ctx,
            watch_spec,
            inner_sender,
            inner_receiver: Some(inner_receiver),
            paths,
        }
    }
}

impl actix::Actor for PathMonitor {
    type Context = actix::Context<Self>;
    fn started(&mut self, ctx: &mut Self::Context) {
        ctx.notify(WatchPaths {
            paths: self.paths.clone(),
        })
    }
}

#[derive(Debug, actix::Message)]
#[rtype(result = "ConnectedWatchersResult")]
pub struct ConnectedWatchers {
    pub id: PathWatchable,
}

#[derive(Debug)]
pub struct ConnectedWatchersResult {
    pub desired_len: usize,
    pub observed_len: usize,
    pub id: PathWatchable,
}

impl actix::Handler<ConnectedWatchers> for PathMonitor {
    type Result = ResponseFuture<ConnectedWatchersResult>;

    fn handle(&mut self, msg: ConnectedWatchers, _ctx: &mut Self::Context) -> Self::Result {
        let addrs = self.addrs.clone();
        Box::pin(async move {
            let desired_len = addrs.len();
            let observed_len = addrs.iter().filter(|addr| addr.connected()).count();
            ConnectedWatchersResult {
                desired_len,
                observed_len,
                id: msg.id,
            }
        })
    }
}

impl StreamHandler<FsEvent> for PathMonitor {
    fn handle(&mut self, event: FsEvent, _ctx: &mut Context<PathMonitor>) {
        debug!("StreamHandler<FsEvent> for PathMonitor");
        self.recipient.do_send(PathMonitorChangeset::singular(
            event,
            self.watch_spec.clone(),
            self.debounce,
        ))
    }
}

impl StreamHandler<Vec<FsEvent>> for PathMonitor {
    fn handle(&mut self, events: Vec<FsEvent>, _ctx: &mut Context<PathMonitor>) {
        debug!("StreamHandler<Vec<FsEvent>> for PathMonitor");
        debug!("  └ got {} events to process", events.len());
        // let now = Instant::now();
        // let original_len = events.len();
        // let unique_len = unique.len();
        let unique = events.iter().collect::<BTreeSet<_>>();
        debug!("  └ {} unique event after converting to set", unique.len());
        debug!("  └ {:?}", unique);
        let outgoing = unique
            .into_iter()
            .filter_map(|e| match e.kind() {
                FsEventKind::Change(pd) => Some(pd.to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>();
        self.recipient
            .do_send(PathMonitorChangeset::buffered_change(
                outgoing,
                self.fs_ctx,
                self.watch_spec.clone(),
                self.debounce,
            ))
    }
}

pub(crate) fn pattern_to_filter_list(fk: &PathPattern) -> Vec<Filter> {
    match fk {
        PathPattern::StringDefault(string_default) => {
            if string_default.contains("*") {
                let is_abs = Path::new(&string_default).is_absolute();
                let glob = globset::GlobBuilder::new(string_default)
                    .literal_separator(true)
                    .case_insensitive(true)
                    .build()
                    .map(|x| x.compile_matcher());
                match glob {
                    Ok(pattern) if is_abs => vec![Filter::Glob {
                        glob: pattern,
                        raw: string_default.to_string(),
                        scope: FilterScope::Absolute,
                    }],
                    Ok(pattern) => vec![Filter::Glob {
                        glob: pattern,
                        raw: string_default.to_string(),
                        scope: FilterScope::Relative,
                    }],
                    Err(e) => {
                        tracing::error!("could not use glob {:?}", string_default);
                        tracing::debug!(?e);
                        vec![]
                    }
                }
            } else {
                vec![Filter::Any {
                    any: string_default.to_string(),
                }]
            }
        }
        PathPattern::Extension { ext } => vec![Filter::Extension {
            ext: ext.to_string(),
        }],
        PathPattern::Glob { glob } => {
            let is_abs = Path::new(&glob).is_absolute();
            let matcher = globset::GlobBuilder::new(glob)
                .literal_separator(true)
                .case_insensitive(true)
                .build()
                .map(|x| x.compile_matcher());
            match matcher {
                Ok(pattern) if is_abs => vec![Filter::Glob {
                    glob: pattern,
                    raw: glob.to_string(),
                    scope: FilterScope::Absolute,
                }],
                Ok(pattern) => vec![Filter::Glob {
                    glob: pattern,
                    raw: glob.to_string(),
                    scope: FilterScope::Relative,
                }],
                Err(e) => {
                    tracing::error!("could not use glob '{:?}'", glob);
                    tracing::debug!(?e);
                    vec![]
                }
            }
        }
        PathPattern::List(items) => items
            .iter()
            .flat_map(pattern_to_filter_list)
            .collect::<Vec<_>>(),
        PathPattern::Any { any } => vec![Filter::Any {
            any: any.to_string(),
        }],
    }
}

impl Handler<FsEvent> for PathMonitor {
    type Result = ();
    fn handle(&mut self, msg: FsEvent, _ctx: &mut Self::Context) -> Self::Result {
        let span = debug_span!("Handler->FsEvent->PathMonitor");
        let _guard = span.enter();
        let sender = self.inner_sender.clone();
        match &msg.kind() {
            FsEventKind::Change(PathDescriptionOwned { .. }) => {
                debug!("FsEventKind::Change");
                Arbiter::current().spawn(async move {
                    match sender.send(msg).await {
                        Ok(_) => {}
                        Err(e) => tracing::error!(?e, "could not send"),
                    };
                });
            }
            _ => {
                // todo: any need to buffer these?
                debug!("Sending some other event");
                let output =
                    PathMonitorChangeset::singular(msg, self.watch_spec.clone(), self.debounce);
                self.recipient.do_send(output)
            }
        }
    }
}

#[derive(actix::Message)]
#[rtype(result = "()")]
pub struct StopPathMonitor;

impl Handler<StopPathMonitor> for PathMonitor {
    type Result = ();

    fn handle(&mut self, _msg: StopPathMonitor, ctx: &mut Self::Context) -> Self::Result {
        for addr in &self.addrs {
            addr.do_send(StopWatcher)
        }
        self.addrs = vec![];
        ctx.stop();
    }
}
