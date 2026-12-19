use crate::any_event::AnyEvent;
use crate::archy::{archy, overlay_results, ArchyNode, Prefix};
use crate::status_events_dto::{ResourceStatus, TransitionDTO};
use crate::{
    FileChangedDTO, FilesChangedDTO, InputAcceptedDTO, InputErrorDetailDTO, OutputLineDTO,
    ServerChangeDTO, ServerChangesetDTO, ServerIdentityDTO, StartupErrorDTO, StderrLineDTO,
    StdoutLineDTO,
};
use bsnext_output::{OutputGlobalPrefix, OutputWriterTrait};
use bsnext_task::task_report::TaskReport;
use bsnext_task::NodePath;
use chrono::{DateTime, Local, Utc};
use console::style;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use typeshare::typeshare;

/// @discriminator kind
#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", content = "payload")]
pub enum ExternalEventsDTO {
    FileChanged(FileChangedDTO),
    FilesChanged(FilesChangedDTO),
    OutputLine(OutputLineDTO),
    InputFileChanged(FileChangedDTO),
    InputAccepted(InputAcceptedDTO),
    InputError(InputErrorDetailDTO),
    StartupError(StartupErrorDTO),
    ServerChangeset(ServerChangesetDTO),
    TaskAction(TaskActionDTO),
    TaskTreePreview(TaskTreePreview),
    TaskTreeSummary(TaskTreeSummary),
    Transition(TransitionDTO),
}

#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskActionDTO {
    pub stage: TaskActionStageDTO,
}

#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskTreePreview {
    pub tree: ArchyNode,
    pub will_exec: bool,
}

#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskTreeSummary {
    pub tree: ArchyNode,
    pub report_map: HashMap<String, TaskReportDTO>,
}

impl TaskTreeSummary {
    pub fn from_report(tree: ArchyNode, report_map: &HashMap<NodePath, TaskReport>) -> Self {
        let report_map_dto = report_map
            .iter()
            .map(|(k, v)| (k.to_string(), TaskReportDTO::from(v.clone())))
            .collect();
        Self {
            tree,
            report_map: report_map_dto,
        }
    }
}

/// @discriminator kind
#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", content = "payload")]
pub enum TaskActionStageDTO {
    Started {
        tree: ArchyNode,
    },
    Ended {
        tree: ArchyNode,
        report: TaskReportDTO,
        report_map: HashMap<String, TaskReportDTO>,
    },
    Error,
}

#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskReportDTO {
    pub result: TaskResultDTO,
}

#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskResultDTO {
    #[allow(dead_code)]
    pub conclusion: TaskConclusionDTO,
    #[allow(dead_code)]
    pub invocation_id: InvocationIdDTO,
    #[allow(dead_code)]
    pub task_reports: Vec<TaskReportDTO>,
}

#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", content = "payload")]
pub enum TaskConclusionDTO {
    Ok,
    Err(String),
    Cancelled,
}

#[typeshare]
#[derive(Debug, Clone, serde::Serialize)]
pub struct InvocationIdDTO(pub String);

impl ExternalEventsDTO {
    pub fn stdout_line(line: String, prefix: Option<String>) -> Self {
        Self::OutputLine(crate::OutputLineDTO::Stdout(StdoutLineDTO { line, prefix }))
    }
    pub fn stderr_line(line: String, prefix: Option<String>) -> Self {
        Self::OutputLine(crate::OutputLineDTO::Stderr(StderrLineDTO { line, prefix }))
    }
}

impl OutputWriterTrait for ExternalEventsDTO {
    fn write_json<W: Write>(&self, sink: &mut W) -> anyhow::Result<()> {
        writeln!(sink, "{}", serde_json::to_string(&self)?)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
    }

    fn write_pretty<W: Write>(
        &self,
        output_global_prefix: &OutputGlobalPrefix,
        sink: &mut W,
    ) -> anyhow::Result<()> {
        match self {
            ExternalEventsDTO::InputAccepted(input_accepted) => {
                print_input_accepted(sink, input_accepted)
            }
            ExternalEventsDTO::FileChanged(file_changed) => print_file_changed(sink, file_changed),
            ExternalEventsDTO::FilesChanged(files_changed) => {
                print_files_changed(sink, files_changed)
            }
            ExternalEventsDTO::InputFileChanged(file_changed) => {
                print_input_file_changed(sink, file_changed)
            }
            ExternalEventsDTO::OutputLine(OutputLineDTO::Stdout(stdout)) => {
                print_stdout_line(sink, output_global_prefix, stdout)
            }
            ExternalEventsDTO::OutputLine(OutputLineDTO::Stderr(stderr)) => {
                print_stderr_line(sink, stderr)
            }
            ExternalEventsDTO::TaskAction(action) => print_task_action(sink, action),
            ExternalEventsDTO::TaskTreePreview(TaskTreePreview {
                tree,
                will_exec: false,
            }) => print_task_tree(sink, tree),
            ExternalEventsDTO::TaskTreePreview(TaskTreePreview {
                tree,
                will_exec: true,
            }) => print_task_tree_preview(sink, tree),
            ExternalEventsDTO::TaskTreeSummary(TaskTreeSummary { tree, report_map }) => {
                print_task_tree_summary(sink, tree, report_map)
            }
            ExternalEventsDTO::ServerChangeset(ServerChangesetDTO { changeset, .. }) => {
                let lines = print_server_updates(changeset);
                for line in lines {
                    if let Err(e) = writeln!(sink, "{line}") {
                        tracing::error!(?e);
                    }
                }
                Ok(())
            }
            ExternalEventsDTO::InputError(InputErrorDetailDTO { error }) => {
                writeln!(sink, "{} {error}", style("[warning]").on_yellow())?;
                Ok(())
            }
            ExternalEventsDTO::StartupError(StartupErrorDTO { error }) => {
                writeln!(sink, "{} {error}", style("[error]").on_red())?;
                Ok(())
            } // ExternalEventsDTO::Transition() => {}
            ExternalEventsDTO::Transition(trans) => print_transition(sink, trans),
        }
    }
}

fn print_transition<W: Write>(w: &mut W, trans: &TransitionDTO) -> anyhow::Result<()> {
    match trans {
        TransitionDTO::Server(server_dto) => {
            // let server_display = server_display(server_dto.server, server_dto.)
            // write!(w, "{}", server_dto.server)?
            let desc = server_iden(&server_dto.server);
            match &server_dto.status {
                ResourceStatus::Pending => todo!("no?"),
                ResourceStatus::Starting { .. } => {
                    let prefix = style("[starting]").on_yellow();
                    writeln!(w, "{prefix} {desc}")?;
                }
                ResourceStatus::Backoff {
                    next_attempt_time, ..
                } => {
                    let prefix =
                        style(format!("[backing off until: {}]", next_attempt_time)).on_cyan();
                    writeln!(w, "{prefix} {desc}")?;
                }
                ResourceStatus::Ready => {
                    let Some(addr) = server_dto.socket_addr else {
                        todo!("bug?")
                    };
                    let string = server_display(&server_dto.server, &addr.to_string());
                    writeln!(w, "[✅ serving] {string}")?;
                }
                ResourceStatus::Failed { reason } => {
                    let prefix = style(format!("[failed: {reason}]")).on_red();
                    writeln!(w, "{prefix} {desc}")?;
                }
            }
        }
        TransitionDTO::PathMonitor(path_monitor_dto) => {
            let desc = path_monitor_dto.watchable.display_paths();
            let debounce = &path_monitor_dto.debounce;
            match &path_monitor_dto.status {
                ResourceStatus::Pending => todo!("can we be pending here?"),
                ResourceStatus::Starting { .. } => {
                    // starting is not interesting here since it's fast
                    // let prefix = style(format!("[waiting: {reason}]")).on_yellow();
                    // writeln!(w, "{prefix} {desc}")?;
                }
                ResourceStatus::Ready => {
                    writeln!(w, "[watching {debounce}] {desc}")?;
                }
                ResourceStatus::Failed { reason } => {
                    let prefix = style(format!("[failed: {reason}]")).on_red();
                    writeln!(w, "{prefix} {desc}")?;
                }
                ResourceStatus::Backoff {
                    next_attempt_time,
                    attempt,
                    ..
                } => {
                    let next_secs = seconds_until(next_attempt_time, Local::now());
                    let prefix =
                        style(format!("[attempt {attempt} in about: {next_secs}s]")).on_yellow();
                    writeln!(w, "{prefix} {desc}")?;
                }
            }
        }
    }
    Ok(())
}

fn seconds_until(next: &DateTime<Utc>, local: DateTime<Local>) -> u64 {
    let rounded = next.signed_duration_since(local);
    let as_num = rounded.num_milliseconds();
    let rounded = (as_num as f64 / 1000.0).round() * 1000.0;
    (rounded / 1000.0) as u64
}

fn print_task_tree<W: Write>(w: &mut W, tree: &ArchyNode) -> anyhow::Result<()> {
    let s = archy(tree, Prefix::None);
    write!(w, "{s}")?;
    Ok(())
}

fn print_task_tree_preview<W: Write>(w: &mut W, tree: &ArchyNode) -> anyhow::Result<()> {
    let s = archy(tree, Prefix::None);
    write!(w, "{s}")?;
    writeln!(w, "continuing after 2 seconds...")?;
    Ok(())
}

fn print_task_tree_summary<W: Write>(
    w: &mut W,
    tree: &ArchyNode,
    report_map: &HashMap<String, TaskReportDTO>,
) -> anyhow::Result<()> {
    let tree_with_results = overlay_results(tree, report_map);
    let s = archy(&tree_with_results, Prefix::None);
    write!(w, "{s}")?;
    Ok(())
}

pub fn print_input_accepted<W: Write>(w: &mut W, evt: &InputAcceptedDTO) -> anyhow::Result<()> {
    writeln!(w, "[input] {}", evt.path)?;
    Ok(())
}

pub fn print_file_changed<W: Write>(w: &mut W, evt: &FileChangedDTO) -> anyhow::Result<()> {
    writeln!(w, "[change] {}", evt.path)?;
    Ok(())
}

pub fn print_files_changed<W: Write>(w: &mut W, evt: &FilesChangedDTO) -> anyhow::Result<()> {
    match evt.paths.len() {
        0..=2 => {
            writeln!(w, "[change:multi] {}", short_file_list(&evt.paths))?;
        }
        3.. => {
            let other = evt.paths.len() - 2;
            let subset = evt.paths.iter().take(2).collect::<Vec<_>>();
            writeln!(
                w,
                "[change:multi] {} (and {} others)",
                short_file_list(&subset),
                other
            )?;
        }
    }
    Ok(())
}

pub fn print_input_file_changed<W: Write>(w: &mut W, evt: &FileChangedDTO) -> anyhow::Result<()> {
    writeln!(w, "[change:input] {}", evt.path)?;
    Ok(())
}

pub fn print_stdout_line<W: Write>(
    w: &mut W,
    global_prefix: &OutputGlobalPrefix,
    line: &StdoutLineDTO,
) -> anyhow::Result<()> {
    if matches!(global_prefix, OutputGlobalPrefix::None) {
        writeln!(w, "{}", line.line)?
    } else {
        match &line.prefix {
            None => writeln!(w, "{}", line.line)?,
            Some(prefix) => {
                let color = hash(prefix) % 256;
                writeln!(w, "\x1b[38;5;{}m{}\x1b[0m {}", color, prefix, line.line)?
            }
        }
    }
    Ok(())
}

fn hash(s: &str) -> u32 {
    s.bytes()
        .fold(0u32, |acc, b| acc.wrapping_add(b as u32).wrapping_mul(31))
}

pub fn print_stderr_line<W: Write>(w: &mut W, line: &StderrLineDTO) -> anyhow::Result<()> {
    match &line.prefix {
        None => writeln!(w, "{}", line.line)?,
        Some(prefix) => writeln!(w, "\x1b[1;31m{}\x1b[0m {}", prefix, line.line)?,
    }
    Ok(())
}

pub fn print_task_action<W: Write>(w: &mut W, action_dto: &TaskActionDTO) -> anyhow::Result<()> {
    // let id = action_dto.id;
    match &action_dto.stage {
        TaskActionStageDTO::Started { tree: _ } => {
            // configure if we announce starts?
            // let s = archy(tree, Prefix::None);
            // write!(w, "{s}")?;
        }
        TaskActionStageDTO::Ended {
            report,
            tree,
            report_map,
        } => match report.result.conclusion {
            TaskConclusionDTO::Ok => {}
            TaskConclusionDTO::Err(_) => {
                let tree_with_results = overlay_results(tree, report_map);
                let s = archy(&tree_with_results, Prefix::None);
                write!(w, "{s}")?;
            }
            TaskConclusionDTO::Cancelled => {}
        },
        TaskActionStageDTO::Error => {}
    }
    Ok(())
}

pub fn short_file_list<A: AsRef<str>>(paths: &[A]) -> String {
    let file_names = paths
        .iter()
        .filter_map(|p| {
            PathBuf::from(p.as_ref())
                .file_name()
                .map(|filename| filename.to_string_lossy().to_string())
        })
        .collect::<Vec<_>>();
    file_names.join(", ")
}

pub fn has_output_line_matching(events: &[AnyEvent], expected: &str) -> bool {
    events.iter().any(|e| {
        matches!(e, AnyEvent::External(ExternalEventsDTO::OutputLine(OutputLineDTO::Stdout(
                StdoutLineDTO { line, .. },
            ))) if line == expected)
    })
}

pub fn print_server_updates(evts: &[ServerChangeDTO]) -> Vec<String> {
    evts.iter()
        .flat_map(|r| match r {
            ServerChangeDTO::Created {
                identity,
                socket_addr,
            } => {
                vec![format!(
                    "[created] {}",
                    server_display(identity, socket_addr),
                )]
            }
            ServerChangeDTO::Stopped { identity } => {
                vec![format!("[stopped] {}", server_iden(identity))]
            }
            ServerChangeDTO::CreateErr { error } => {
                vec![format!("[server] did not create, reason: {}", error)]
            }
            ServerChangeDTO::Patched {
                changed,
                identity,
                added,
            } => {
                let mut lines = vec![];
                // todo: determine WHICH changes were actually applied (instead of saying everything was patched)
                for x in changed {
                    lines.push(format!("[patched] {} {:?}", server_iden(identity), x));
                }
                for x in added {
                    lines.push(format!("[added] {} {:?}", server_iden(identity), x));
                }
                lines
            }
            ServerChangeDTO::PatchErr { error, identity } => {
                vec![format!(
                    "[patch] error {} {} ",
                    server_iden(identity),
                    error
                )]
            }
        })
        .collect()
}

fn server_display(identity_dto: &ServerIdentityDTO, socket_addr: &str) -> String {
    match &identity_dto {
        ServerIdentityDTO::Both { name, .. } => {
            format!("[{name}] http://{socket_addr}")
        }
        ServerIdentityDTO::Address { .. } => {
            format!("http://{socket_addr}")
        }
        ServerIdentityDTO::Named { name } => {
            format!("[{name}] http://{socket_addr}")
        }
        ServerIdentityDTO::Port { port } => {
            format!("[{port}] http://{socket_addr}")
        }
        ServerIdentityDTO::PortNamed { name, .. } => {
            format!("[{name}] http://{socket_addr}")
        }
    }
}

fn server_iden(identity_dto: &ServerIdentityDTO) -> String {
    match identity_dto {
        ServerIdentityDTO::Both { name, bind_address } => format!("[{name}] {bind_address}"),
        ServerIdentityDTO::Address { bind_address } => bind_address.to_string(),
        ServerIdentityDTO::Named { name } => format!("[{name}]"),
        ServerIdentityDTO::Port { port } => format!("[{port}]"),
        ServerIdentityDTO::PortNamed { port, name } => format!("[{name}] {port}"),
    }
}
