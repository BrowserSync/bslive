use crate::local_resource::FailedReason::MaxAttemptsReached;
use crate::status_events;
use crate::status_events_dto::ResourceStatus;
use std::fmt::{Display, Formatter};
use std::time::{Duration, Instant, SystemTime};
use tracing::debug;

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub enum LocalResource {
    #[default]
    Pending,
    Starting {
        attempt: usize,
    },
    Backoff {
        attempt: usize,
        until: Instant,
    },
    Ready,
    Failed {
        reason: FailedReason,
    },
}

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub enum FailedReason {
    #[default]
    Todo,
    MaxAttemptsReached {
        max: usize,
    },
}

impl Display for FailedReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            FailedReason::Todo => write!(f, "FailedReason::Todo"),
            FailedReason::MaxAttemptsReached { max } => {
                write!(f, "FailedReason::MaxAttemptsReached({})", max)
            }
        }
    }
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
                let sys_time = SystemTime::now();
                let date_time = status_events::to_wall_clock(*until, now, sys_time);
                format!("LocalResource::Backoff(attempt={attempt}, until={date_time})")
            }
            LocalResource::Ready => "LocalResource::Ready".to_string(),
            LocalResource::Failed { reason } => format!("LocalResource::Failed(reason = {reason})"),
        };
        write!(f, "{str}")
    }
}

impl LocalResource {
    #[must_use]
    pub fn progress(&self, from: Instant, policy: StartupPolicy) -> LocalResource {
        debug!("progress current = {self}");
        let next = progress(self, from, policy);
        debug!("   progress next = {next}");
        next
    }
    pub fn mark_ready(&mut self) {
        debug!("mark ready current = {self}");
        *self = LocalResource::Ready;
        debug!("   mark ready next = {self}");
    }
    pub fn degrade(&mut self) {
        debug!("degrade current = {self}");
        *self = degrade(self, StartupPolicy::default());
        debug!("   degrade next = {self}");
    }
    pub fn to_status(&self, now: Instant, now_wall: SystemTime) -> ResourceStatus {
        match self {
            LocalResource::Pending => ResourceStatus::Pending,
            LocalResource::Starting { attempt } => ResourceStatus::Starting {
                attempt: *attempt,
                reason: "n/a".to_string(),
            },
            LocalResource::Ready => ResourceStatus::Ready,
            LocalResource::Failed { reason } => ResourceStatus::Failed {
                reason: reason.to_string(),
            },
            LocalResource::Backoff { attempt, until } => ResourceStatus::Backoff {
                reason: "n/a".to_string(),
                attempt: *attempt,
                next_attempt_time: status_events::to_wall_clock(*until, now, now_wall),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct StartupPolicy {
    max_attempts: usize,
    backoff: BackoffPolicy,
}

impl StartupPolicy {
    pub(crate) fn max_attempts_reached(&self, attempt: &usize) -> bool {
        *attempt >= self.max_attempts
    }
    pub(crate) fn backoff_from(&self, now: Instant) -> Instant {
        match self.backoff {
            BackoffPolicy::TimedRetry { duration } => now + duration,
        }
    }
}

impl StartupPolicy {
    pub fn max_attempts(&self) -> usize {
        self.max_attempts
    }
}

impl Default for StartupPolicy {
    fn default() -> Self {
        StartupPolicy {
            max_attempts: 5,
            backoff: BackoffPolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BackoffPolicy {
    TimedRetry { duration: Duration },
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        BackoffPolicy::TimedRetry {
            duration: Duration::from_secs(5),
        }
    }
}

fn progress(current: &LocalResource, from: Instant, _policy: StartupPolicy) -> LocalResource {
    match current {
        LocalResource::Pending => {
            return LocalResource::Starting { attempt: 1 };
        }
        LocalResource::Backoff { until, attempt, .. } => {
            let now = from;
            let due = until
                .checked_duration_since(now)
                .is_none_or(|v| v.is_zero());

            if due {
                debug!("will move from 'backing off' to 'starting' because it was due or overdue");
                return LocalResource::Starting { attempt: *attempt };
            }
        }
        LocalResource::Starting { .. } => {}
        LocalResource::Ready => {}
        LocalResource::Failed { .. } => {}
    };
    *current
}

fn degrade(current: &LocalResource, policy: StartupPolicy) -> LocalResource {
    match current {
        LocalResource::Pending => {
            unreachable!("this should be able to happen?")
        }
        LocalResource::Starting { attempt, .. } if policy.max_attempts_reached(attempt) => {
            debug!(
                attempt,
                "max attempts reached when starting... - marking as failed"
            );
            LocalResource::Failed {
                reason: MaxAttemptsReached {
                    max: policy.max_attempts(),
                },
            }
        }
        LocalResource::Backoff { attempt, .. } if policy.max_attempts_reached(attempt) => {
            debug!(attempt, "max attempts reached - marking as failed");
            LocalResource::Failed {
                reason: MaxAttemptsReached {
                    max: policy.max_attempts(),
                },
            }
        }
        LocalResource::Starting { attempt, .. } => {
            let next_attempt = *attempt + 1;
            debug!(
                attempt.prev = attempt,
                attempt.next = next_attempt,
                "observed state is not ready, backing off by 5s"
            );
            LocalResource::Backoff {
                until: policy.backoff_from(Instant::now()),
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
            LocalResource::Backoff {
                until: policy.backoff_from(Instant::now()),
                attempt: next_attempt,
            }
        }
        LocalResource::Ready => {
            unreachable!("what/how can this happen? - how can a local resource not have a handler now, but be marked ready?")
        }
        LocalResource::Failed { .. } => {
            todo!("can it happen?")
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::local_resource::LocalResource;
    #[test]
    fn test() -> anyhow::Result<()> {
        let now = Instant::now();
        let due = now - Duration::from_secs(1);
        let initial = LocalResource::Backoff {
            until: due,
            attempt: 1,
        };
        let next = progress(&initial, now, StartupPolicy::default());
        assert_eq!(next, LocalResource::Starting { attempt: 1 });
        Ok(())
    }

    #[test]
    fn progress_starts_pending_resource() {
        assert_eq!(
            LocalResource::Pending.progress(Instant::now(), StartupPolicy::default()),
            LocalResource::Starting { attempt: 1 }
        );
    }

    #[test]
    fn progress_waits_until_backoff_is_due() {
        let now = Instant::now();
        let resource = LocalResource::Backoff {
            until: now + Duration::from_secs(1),
            attempt: 1,
        };
        assert_eq!(resource.progress(now, StartupPolicy::default()), resource);
    }

    #[test]
    fn progress_retries_at_exact_deadline() {
        let now = Instant::now();
        let resource = LocalResource::Backoff {
            until: now,
            attempt: 4,
        };
        assert_eq!(
            resource.progress(now, StartupPolicy::default()),
            LocalResource::Starting { attempt: 4 }
        );
    }

    #[test]
    fn progress_leaves_other_states_unchanged() {
        let now = Instant::now();
        let starting = LocalResource::Starting { attempt: 1 };
        assert_eq!(starting.progress(now, StartupPolicy::default()), starting);

        let ready = LocalResource::Ready;
        assert_eq!(ready.progress(now, StartupPolicy::default()), ready);

        let failed = LocalResource::Failed {
            reason: MaxAttemptsReached { max: 5 },
        };
        assert_eq!(failed.progress(now, StartupPolicy::default()), failed);
    }
}
