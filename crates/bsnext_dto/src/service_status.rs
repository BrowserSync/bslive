use crate::status_events::StateValue;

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
    #[must_use]
    pub fn progress(&self, observed_local: &StateValue, should_reconcile: bool) -> ServiceStatus {
        match self {
            ServiceStatus::Idle => *self,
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
        }
    }
}
