//! What one evaluation does to one alert instance. Pure logic, times are unix seconds.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(tag = "state")]
pub enum State {
    #[default]
    Normal,
    Pending {
        since: i64,
    },
    Firing {
        since: i64,
    },
    /// The condition cleared, but the rule keeps firing for a while to avoid flapping.
    Recovering {
        fired: i64,
        since: i64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    Clear,
    Breached,
    NoData,
    Failed,
}

/// How a rule reads a missing or failed result.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reading {
    Clear,
    Breached,
    /// Leave the instance as it is.
    Keep,
}

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub pending_secs: i64,
    pub keep_firing_secs: i64,
    /// Evaluations in a row a series may be missing before its alert resolves.
    pub missing_limit: i32,
    pub no_data: Reading,
    pub failed: Reading,
    /// Missing data and errors fire at once, without a pending period.
    pub urgent: bool,
}

impl State {
    pub fn next(self, outcome: Outcome, policy: &Policy, now: i64) -> Self {
        let reading = match outcome {
            Outcome::Clear => Reading::Clear,
            Outcome::Breached => Reading::Breached,
            Outcome::NoData => policy.no_data,
            Outcome::Failed => policy.failed,
        };
        if reading == Reading::Keep {
            return self;
        }
        let breached = reading == Reading::Breached;
        let urgent = policy.urgent && matches!(outcome, Outcome::NoData | Outcome::Failed);
        let pending_secs = if urgent { 0 } else { policy.pending_secs };
        match (self, breached) {
            (Self::Normal, true) if pending_secs > 0 => Self::Pending { since: now },
            (Self::Normal, true) => Self::Firing { since: now },
            (Self::Pending { since }, true) if now - since >= pending_secs => Self::Firing { since: now },
            (Self::Recovering { fired, .. }, true) => Self::Firing { since: fired },
            (Self::Pending { .. } | Self::Firing { .. }, true) => self,
            (Self::Firing { since }, false) if policy.keep_firing_secs > 0 => Self::Recovering {
                fired: since,
                since: now,
            },
            (Self::Recovering { since, .. }, false) if now - since < policy.keep_firing_secs => self,
            (_, false) => Self::Normal,
        }
    }

    /// When the alert began to fire, if it does.
    pub fn fired(self) -> Option<i64> {
        match self {
            Self::Firing { since } => Some(since),
            Self::Recovering { fired, .. } => Some(fired),
            Self::Normal | Self::Pending { .. } => None,
        }
    }

    /// When the condition was first met, as far as is known.
    pub fn since(self) -> Option<i64> {
        match self {
            Self::Normal => None,
            Self::Pending { since } => Some(since),
            Self::Firing { .. } | Self::Recovering { .. } => self.fired(),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Pending { .. } => "Pending",
            Self::Firing { .. } => "Firing",
            Self::Recovering { .. } => "Recovering",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY: Policy = Policy {
        pending_secs: 60,
        keep_firing_secs: 120,
        missing_limit: 2,
        no_data: Reading::Clear,
        failed: Reading::Breached,
        urgent: false,
    };

    #[test]
    fn urgent_missing_data_skips_the_pending_period() {
        let urgent = Policy {
            urgent: true,
            no_data: Reading::Breached,
            ..POLICY
        };
        let fired = State::Normal.next(Outcome::NoData, &urgent, 0);
        assert_eq!(fired, State::Firing { since: 0 });
        let waits = State::Normal.next(Outcome::Breached, &urgent, 0);
        assert_eq!(waits, State::Pending { since: 0 });
    }

    #[test]
    fn a_breach_waits_out_the_pending_period() {
        let pending = State::Normal.next(Outcome::Breached, &POLICY, 0);
        assert_eq!(pending, State::Pending { since: 0 });
        assert_eq!(pending.next(Outcome::Breached, &POLICY, 59), pending);
        assert_eq!(
            pending.next(Outcome::Breached, &POLICY, 60),
            State::Firing { since: 60 }
        );
        assert_eq!(pending.next(Outcome::Clear, &POLICY, 30), State::Normal);
        let instant = Policy {
            pending_secs: 0,
            ..POLICY
        };
        assert_eq!(
            State::Normal.next(Outcome::Breached, &instant, 5),
            State::Firing { since: 5 }
        );
    }

    #[test]
    fn recovery_keeps_firing_and_a_relapse_keeps_the_first_start() {
        let firing = State::Firing { since: 10 };
        let recovering = firing.next(Outcome::Clear, &POLICY, 100);
        assert_eq!(recovering, State::Recovering { fired: 10, since: 100 });
        assert_eq!(
            (recovering.fired(), State::Pending { since: 1 }.fired()),
            (Some(10), None)
        );
        assert_eq!(recovering.next(Outcome::Clear, &POLICY, 219), recovering);
        assert_eq!(recovering.next(Outcome::Clear, &POLICY, 220), State::Normal);
        assert_eq!(recovering.next(Outcome::Breached, &POLICY, 150), firing);
        let instant = Policy {
            keep_firing_secs: 0,
            ..POLICY
        };
        assert_eq!(firing.next(Outcome::Clear, &instant, 100), State::Normal);
    }

    #[test]
    fn missing_and_failed_results_follow_the_rule() {
        assert_eq!(State::Normal.next(Outcome::NoData, &POLICY, 0), State::Normal);
        assert_eq!(
            State::Normal.next(Outcome::Failed, &POLICY, 0),
            State::Pending { since: 0 }
        );
    }
}
