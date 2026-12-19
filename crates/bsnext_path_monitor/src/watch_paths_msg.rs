use crate::path_and_filter::PathAndFilter;
use crate::path_monitor;
use crate::path_monitor::PathMonitor;
use actix::{Actor, AsyncContext, Recipient, StreamHandler};
use bsnext_fs::actor::FsWatcher;
use bsnext_fs::buffered_debounce::BufferedStreamOpsExt;
use bsnext_fs::stream::StreamOpsExt;
use bsnext_fs::watch_path_handler::RequestWatchPath;
use bsnext_fs::{Debounce, FsEvent, FsEventContext};
use bsnext_input::route::PathPattern;
use std::path::{Path, PathBuf};
use tokio_stream::wrappers::ReceiverStream;
use tracing::debug;

#[derive(actix::Message, Debug, Clone)]
#[rtype(result = "()")]
pub struct WatchPaths {
    pub paths: Vec<PathBuf>,
}

impl actix::Handler<WatchPaths> for PathMonitor {
    type Result = ();

    fn handle(&mut self, msg: WatchPaths, ctx: &mut Self::Context) -> Self::Result {
        for single_path in &msg.paths {
            let as_str = single_path.to_string_lossy();
            tracing::debug!(?as_str, "before split");
            let PathAndFilter { path, filter_kind } = PathAndFilter::new(&as_str);
            tracing::debug!(?path, ?filter_kind, "will split");

            // create a filter list, first using the optional filter given above
            let mut filters = filter_kind.into_iter().collect::<Vec<_>>();

            // additional filter from options?
            if let Some(filter) = &self.watch_spec.only {
                filters.push(filter.clone());
            }

            // create the watcher now
            let watcher = to_watcher(
                &self.cwd,
                Some(&PathPattern::List(filters)),
                self.watch_spec.ignore.as_ref(),
                self.fs_ctx,
                ctx.address().recipient(),
            );

            let watcher_addr = watcher.start();

            self.addrs.push(watcher_addr.clone());

            let pb = path.to_path_buf();
            tracing::debug!(?pb, ?path, "as pb");
            watcher_addr.do_send(RequestWatchPath { path: pb });
        }

        let Some(receiver) = self.inner_receiver.take() else {
            panic!("impossible?")
        };

        match self.debounce {
            Debounce::Trailing { duration } => {
                let stream = ReceiverStream::new(receiver).debounce(duration);
                <Self as StreamHandler<FsEvent>>::add_stream(stream, ctx);
            }
            Debounce::Buffered { duration } => {
                let stream = ReceiverStream::new(receiver).buffered_debounce(duration);
                <Self as StreamHandler<Vec<FsEvent>>>::add_stream(stream, ctx);
            }
        }
    }
}

fn to_watcher(
    cwd: &Path,
    filter: Option<&PathPattern>,
    ignore: Option<&PathPattern>,
    fs_ctx: FsEventContext,
    receiver: Recipient<FsEvent>,
) -> FsWatcher {
    let mut watcher = FsWatcher::new(cwd, fs_ctx, receiver);

    if let Some(filter_kind) = &filter {
        let filters = path_monitor::pattern_to_filter_list(filter_kind);
        for filter in filters {
            debug!(filter = %filter, "append filter");
            watcher.with_filter(filter);
        }
    }
    if let Some(ignore_filter_kind) = &ignore {
        let ignores = path_monitor::pattern_to_filter_list(ignore_filter_kind);
        for ignore in ignores {
            debug!(ignore = %ignore, "with ignore");
            watcher.with_ignore(ignore);
        }
    }

    watcher
}
