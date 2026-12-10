//! Task vocabulary.
//!
//! These types live in `artm-core` rather than `artm-agent` because four crates
//! need to agree on them: `artm-config` parses them out of harness TOML,
//! `artm-proto` puts them on the wire, `artm-agent` decides them, and `artm-term`
//! renders them. One definition, no conversions.

use serde::{Deserialize, Serialize};

/// What an agent run is currently doing.
///
/// Every value except `Starting`, `Finished`, `Failed` and `Killed` is inferred
/// from heuristics, which is why [`Unknown`](TaskState::Unknown) is a
/// first-class variant rather than an error: artm would rather say "I cannot
/// tell" than assert something false about an agent you are relying on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Launched, inside the startup grace window.
    Starting,
    /// Producing output, or quiet but burning CPU.
    Working,
    /// Quiet, with no prompt detected. Might be thinking, might be wedged.
    Idle,
    /// Blocked on the user. The state the whole product exists to surface.
    AwaitingInput,
    /// Was working, then went quiet for a very long time.
    Stalled,
    /// Done, successfully.
    Finished,
    /// Done, unsuccessfully.
    Failed,
    /// Killed by artm or by a signal.
    Killed,
    /// Cannot be determined — no rule matched, or the rules are contradicting
    /// each other (see flap detection).
    #[default]
    Unknown,
}

impl TaskState {
    /// True once no further transition is expected.
    ///
    /// `Finished` is excluded because a REPL harness can be soft-finished by a
    /// `finished_regex` and then start working again.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Failed | Self::Killed)
    }

    /// True when the user is being waited on.
    #[must_use]
    pub const fn needs_attention(self) -> bool {
        matches!(self, Self::AwaitingInput | Self::Stalled | Self::Failed)
    }

    /// True when the run is making progress on its own.
    #[must_use]
    pub const fn is_busy(self) -> bool {
        matches!(self, Self::Starting | Self::Working)
    }

    /// A single character for the status bar and pane borders.
    #[must_use]
    pub const fn glyph(self) -> char {
        match self {
            Self::Starting => '○',
            Self::Working => '●',
            Self::Idle => '◌',
            Self::AwaitingInput => '◐',
            Self::Stalled => '◍',
            Self::Finished => '✓',
            Self::Failed => '✗',
            Self::Killed => '⊘',
            Self::Unknown => '?',
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::AwaitingInput => "awaiting_input",
            Self::Stalled => "stalled",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Killed => "killed",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for TaskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TaskState {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "starting" => Self::Starting,
            "working" => Self::Working,
            "idle" => Self::Idle,
            "awaiting_input" => Self::AwaitingInput,
            "stalled" => Self::Stalled,
            "finished" => Self::Finished,
            "failed" => Self::Failed,
            "killed" => Self::Killed,
            "unknown" => Self::Unknown,
            other => return Err(crate::Error::Config(format!("unknown task state {other:?}"))),
        })
    }
}

/// How much to trust a classification.
///
/// Carried alongside every inferred state so consumers can choose: a status bar
/// shows a low-confidence guess, while a desktop notification does not fire on
/// one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// A timing heuristic alone.
    #[default]
    Low,
    /// A harness rule matched.
    Medium,
    /// Observed directly: the child exited, or a required dependency died.
    Certain,
}

/// Why a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeClass {
    Success,
    Failure,
    /// The user interrupted it, typically exit code 130.
    UserAbort,
    Timeout,
    /// Died on a signal.
    Crash,
}

/// How loudly to tell the user about a state change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    /// Status bar only.
    #[default]
    Low,
    Normal,
    /// Bypasses the debounce window and may raise a desktop notification.
    High,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_names_roundtrip_through_strings() {
        let all = [
            TaskState::Starting,
            TaskState::Working,
            TaskState::Idle,
            TaskState::AwaitingInput,
            TaskState::Stalled,
            TaskState::Finished,
            TaskState::Failed,
            TaskState::Killed,
            TaskState::Unknown,
        ];
        for s in all {
            assert_eq!(s.as_str().parse::<TaskState>().unwrap(), s);
            // The TOML spelling and the wire spelling must agree, or harness
            // files would mean something different from events.
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{}\"", s.as_str()));
        }
    }

    #[test]
    fn unknown_state_names_are_a_config_error() {
        assert!("nonsense".parse::<TaskState>().is_err());
    }

    #[test]
    fn attention_and_busy_partition_sensibly() {
        assert!(TaskState::AwaitingInput.needs_attention());
        assert!(TaskState::Stalled.needs_attention());
        assert!(TaskState::Failed.needs_attention());
        assert!(!TaskState::Working.needs_attention());
        assert!(TaskState::Working.is_busy());
        assert!(!TaskState::Idle.is_busy());
    }

    /// Finished is deliberately not terminal: a REPL harness can be soft-finished
    /// by a regex and then resume.
    #[test]
    fn only_failed_and_killed_are_terminal() {
        assert!(TaskState::Failed.is_terminal());
        assert!(TaskState::Killed.is_terminal());
        assert!(!TaskState::Finished.is_terminal());
        assert!(!TaskState::Idle.is_terminal());
    }

    #[test]
    fn default_state_is_unknown_not_a_guess() {
        assert_eq!(TaskState::default(), TaskState::Unknown);
        assert_eq!(Confidence::default(), Confidence::Low);
    }

    #[test]
    fn confidence_orders_from_low_to_certain() {
        assert!(Confidence::Low < Confidence::Medium);
        assert!(Confidence::Medium < Confidence::Certain);
        assert!(Urgency::Low < Urgency::High);
    }

    #[test]
    fn every_state_has_a_distinct_glyph() {
        let all = [
            TaskState::Starting,
            TaskState::Working,
            TaskState::Idle,
            TaskState::AwaitingInput,
            TaskState::Stalled,
            TaskState::Finished,
            TaskState::Failed,
            TaskState::Killed,
            TaskState::Unknown,
        ];
        let mut glyphs: Vec<char> = all.iter().map(|s| s.glyph()).collect();
        glyphs.sort_unstable();
        glyphs.dedup();
        assert_eq!(glyphs.len(), all.len(), "glyphs must be distinguishable at a glance");
    }
}
