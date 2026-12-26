//! Commands that outlived their turn.
//!
//! A detached job is a real bash job, not a thing artm invented. That is the
//! point: `jobs`, `wait -n` and `kill %1` all work from inside the agent's own
//! shell, so a model that wants a result types `wait %1` rather than learning a
//! new tool. artm tracks them in parallel so it can enforce ceilings and notice
//! a completion the model never asks about.

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use artm_pty::ExitStatus;

use crate::framing::TurnSeq;

/// A detached job's identity, scoped to one shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(pub u64);

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Why a job stopped being artm's problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    Finished(ExitStatus),
    /// artm killed it, and names the rule that said so. A refusal or a kill
    /// that cannot say which rule it came from is one you cannot argue with.
    KilledByPolicy {
        rule: &'static str,
    },
    /// The run ended while it was still live, so it died with the process group.
    DiedWithRun,
    /// It outlived a ceiling, and artm stopped tracking it **without**
    /// signalling it, because it could not prove the process group it would
    /// signal was still this job's: its leader had already exited, it was never
    /// confirmed, or its pids belong to the sandbox's own PID namespace. It may
    /// still be running. Distinct from [`Self::KilledByPolicy`] so artm never
    /// claims a kill it did not make.
    Abandoned {
        rule: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    Running,
    Done(JobOutcome),
}

/// One backgrounded command.
#[derive(Debug, Clone)]
pub struct DetachedJob {
    pub id: JobId,
    /// The turn that spawned it, for attributing it in the roster.
    pub seq: TurnSeq,
    /// The job's process group, for signalling it without touching the shell.
    pub pgid: Option<i32>,
    /// The group leader, for `pidfd_open`.
    pub leader: Option<i32>,
    pub started: Instant,
    pub state: JobState,
    /// Where its output is accumulating, which is how the model reads it.
    pub log_path: Option<PathBuf>,
    pub bytes: u64,
}

impl DetachedJob {
    #[must_use]
    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }

    #[must_use]
    pub const fn is_live(&self) -> bool {
        matches!(self.state, JobState::Running)
    }

    /// One line for the per-turn preamble.
    ///
    /// Every turn carries this, so a job that never finishes is visible every
    /// single turn rather than quietly forgotten after the one that spawned it.
    #[must_use]
    pub fn preamble_line(&self, now: Instant) -> String {
        let secs = self.elapsed(now).as_secs();
        let state = match &self.state {
            JobState::Running => "running".to_owned(),
            JobState::Done(JobOutcome::Finished(st)) => match st.code {
                Some(c) => format!("exited {c}"),
                None => "exited on a signal".to_owned(),
            },
            JobState::Done(JobOutcome::KilledByPolicy { rule }) => {
                format!("killed by artm ({rule})")
            }
            JobState::Done(JobOutcome::DiedWithRun) => "died with the run".to_owned(),
            JobState::Done(JobOutcome::Abandoned { rule }) => {
                format!("no longer tracked by artm ({rule}); not signalled, may still run")
            }
        };
        let log =
            self.log_path.as_ref().map_or_else(String::new, |p| format!(", log {}", p.display()));
        format!("[job {}: {state}, {secs}s, {} bytes{log}]", self.id, self.bytes)
    }
}

/// Ceilings on detached work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobPolicy {
    /// How many jobs may be live at once. Beyond this a detach is refused and
    /// the command is interrupted instead, because a shell with a dozen
    /// background writers produces turns nobody can read.
    pub max_detached: usize,
    /// How long a job may live before artm terminates it.
    pub max_lifetime: Duration,
}

impl Default for JobPolicy {
    fn default() -> Self {
        Self { max_detached: 4, max_lifetime: Duration::from_secs(30 * 60) }
    }
}

/// The reason text artm uses when a ceiling bites. These are the "rule" strings
/// in [`JobOutcome::KilledByPolicy`], named so a kill can be argued with.
pub const RULE_MAX_LIFETIME: &str = "agent.shell.detached_max_ms";
pub const RULE_MAX_DETACHED: &str = "agent.shell.max_detached_jobs";

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: u64, started: Instant) -> DetachedJob {
        DetachedJob {
            id: JobId(id),
            seq: TurnSeq(1),
            pgid: Some(4242),
            leader: Some(4243),
            started,
            state: JobState::Running,
            log_path: Some(PathBuf::from("/run/artm/job.1.log")),
            bytes: 1024,
        }
    }

    #[test]
    fn a_live_jobs_line_says_what_it_is_and_where_to_read_it() {
        let now = Instant::now();
        let j = job(1, now - Duration::from_secs(42));
        let line = j.preamble_line(now);
        assert!(line.contains("job 1"), "{line}");
        assert!(line.contains("running"), "{line}");
        assert!(line.contains("42s"), "{line}");
        assert!(line.contains("/run/artm/job.1.log"), "the model can go and read it: {line}");
    }

    #[test]
    fn a_policy_kill_names_the_rule_that_did_it() {
        let now = Instant::now();
        let mut j = job(2, now);
        j.state = JobState::Done(JobOutcome::KilledByPolicy { rule: RULE_MAX_LIFETIME });
        let line = j.preamble_line(now);
        assert!(line.contains("killed by artm"), "{line}");
        assert!(line.contains("detached_max_ms"), "a kill you can argue with: {line}");
        assert!(!j.is_live());
    }

    #[test]
    fn an_exited_job_reports_its_code() {
        let now = Instant::now();
        let mut j = job(3, now);
        j.state = JobState::Done(JobOutcome::Finished(ExitStatus { code: Some(2), signal: None }));
        assert!(j.preamble_line(now).contains("exited 2"));
    }

    #[test]
    fn the_default_policy_is_a_small_number_of_short_lived_jobs() {
        let p = JobPolicy::default();
        assert_eq!(p.max_detached, 4, "a shell with a dozen writers is unreadable");
        assert_eq!(p.max_lifetime, Duration::from_secs(1800));
    }

    #[test]
    fn elapsed_does_not_panic_on_a_clock_that_went_backwards() {
        let now = Instant::now();
        let j = job(1, now + Duration::from_secs(5));
        assert_eq!(j.elapsed(now), Duration::ZERO);
    }
}
