//! Task vocabulary.
//!
//! These types live in `artm-core` because several crates must agree on them:
//! `artm-proto` puts them on the wire, `artm-run` decides them, `artm-shell`
//! reports what the shell did, and `artm-term` renders them. One definition, no
//! conversions.

use serde::{Deserialize, Serialize};

/// What an agent run is currently doing.
///
/// These are facts, not guesses. artm is the harness: it dispatched the command,
/// it holds the turn decision, and it read the exit status out of band, so
/// `AwaitingInput` means the model returned a question rather than that a
/// classifier matched a prompt-shaped line on screen.
///
/// [`Unknown`](TaskState::Unknown) survives for the one case that remains
/// genuinely unknowable — a shell whose framing broke, where artm would rather
/// say "I cannot tell" than assert something false about a run you are relying
/// on. It should be rare enough to be worth investigating when you see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Launched, inside the startup grace window.
    Starting,
    /// Producing output, or quiet but burning CPU.
    Working,
    /// Between turns: the command finished and the next model call is pending.
    Idle,
    /// Blocked on the user. The state the whole product exists to surface, and
    /// now a structured fact: the model returned a question, or the running
    /// command is waiting on terminal input.
    AwaitingInput,
    /// A turn has been running far past any reasonable deadline.
    Stalled,
    /// Done, successfully.
    Finished,
    /// Done, unsuccessfully.
    Failed,
    /// Killed by artm or by a signal.
    Killed,
    /// Cannot be determined, for the one case that can still produce it: a
    /// shell whose framing broke, which `artm-proto` reports as
    /// `Reason::FramingLost`. This is not "no rule matched" and not
    /// "the rules disagreed" — there are no rules to match or disagree. It is
    /// artm declining to assert a fact it no longer has a channel for.
    #[default]
    Unknown,
}

impl TaskState {
    /// True once no further transition is expected.
    ///
    /// `Finished` is excluded because a finished run can be resumed: answering
    /// it puts it back to work.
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

    /// A single character for the status bar, the sidebar and pane borders.
    ///
    /// **One vocabulary, here, for the whole workspace.** `Starting` and `Idle`
    /// used to be the other way round — `○` for starting, `◌` for idle — and
    /// the sidebar's own table, written from `artm`'s SPEC, had them swapped,
    /// so the same run drew as `○` in the status bar and `◌` in the row beside
    /// it. Two vocabularies for one closed set is the drift this workspace
    /// spends its documentation convention on avoiding, so the assignment here
    /// is the one that reads: `◌` is a **dotted** circle, which is a thing not
    /// yet formed, and `○` is an **empty** one, which is a prompt with nobody
    /// at it.
    ///
    /// Two states this enum cannot express are the client's and stay there: a
    /// finish nobody has looked at yet, which is a fact about a *viewer*, and
    /// how sure artm is of any of them, which is `Confidence`.
    #[must_use]
    pub const fn glyph(self) -> char {
        match self {
            Self::Starting => '◌',
            Self::Working => '●',
            Self::Idle => '○',
            Self::AwaitingInput => '◐',
            Self::Stalled => '◍',
            Self::Finished => '✓',
            Self::Failed => '✗',
            Self::Killed => '⊘',
            Self::Unknown => '?',
        }
    }

    /// The same vocabulary in ASCII, for a terminal that cannot draw the other
    /// one.
    ///
    /// **Here rather than in the client, for the reason [`Self::glyph`] is
    /// here**: two tables for one closed set is how the status bar and the row
    /// beside it came to draw the same run differently, and a second ASCII
    /// table somewhere else would be the same mistake with an extra step.
    ///
    /// Reached on a Linux VT (`TERM=linux`), in a non-UTF-8 locale, or in a
    /// terminal whose font lacks the geometric shapes block -- where the
    /// product's central signal otherwise degrades to replacement boxes. The
    /// project already holds that the sidebar must be legible with **colour**
    /// stripped, by test; this is the same argument one layer down.
    ///
    /// Ten distinct characters, and the two that mean *this row wants you* come
    /// first in the design: `!` for a run asking, `*` for one working. The rest
    /// are chosen so that no two are confusable in a monospaced font.
    #[must_use]
    pub const fn ascii_glyph(self) -> char {
        match self {
            Self::AwaitingInput => '!',
            Self::Working => '*',
            Self::Starting => '>',
            Self::Idle => '.',
            Self::Stalled => '~',
            Self::Finished => 'v',
            Self::Failed => 'x',
            Self::Killed => 'k',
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

impl TaskState {
    /// The state in the words a person reads on a screen.
    ///
    /// [`Self::as_str`] is the wire's spelling and stays what `--json`, the
    /// logs and hook variables say; `awaiting_input` in an interface read
    /// like a log line. These are the words artm's sidebar, dashboard and
    /// key legend use (`artm::status::RowStatus::phrase`), so the agent's own
    /// header and the multiplexer around it say the same thing.
    #[must_use]
    pub const fn phrase(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::AwaitingInput => "waiting",
            Self::Stalled => "stalled",
            Self::Finished => "done",
            Self::Failed => "failed",
            Self::Killed => "killed",
            Self::Unknown => "state unknown",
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

/// How directly a reported fact was observed.
///
/// Not the confidence of a classification: nothing classifies anything any more.
/// What varies is how far a report sits from the thing it describes — an exit
/// status read out of band is the thing itself, a turn's text recovered from a
/// rendered screen is a reading of it. Carried alongside every reported state so
/// consumers can choose: a status bar shows `Low` and says so, while a desktop
/// notification does not fire on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// Something was inconsistent and artm is reporting its best reading rather
    /// than a fact: the shell's framing channels disagreed, or a rendered
    /// fallback had to be taken from a pane that was resized mid-turn.
    #[default]
    Low,
    /// Derived rather than observed. A turn's text whose cursor motion was
    /// resolved rather than honoured, or substituted from the rendered screen.
    Medium,
    /// Observed directly: an exit status read out of band, a child that exited,
    /// a decision the model stated in a structured field.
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

    /// Finished is deliberately not terminal: a finished run can be resumed,
    /// because answering it puts it back to work.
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

        // **The same property over the ASCII table**, which is what makes the
        // fallback a fallback rather than a degradation: a Linux VT or a
        // non-UTF-8 locale gets a different vocabulary, not a worse one.
        let mut ascii: Vec<char> = all.iter().map(|s| s.ascii_glyph()).collect();
        ascii.sort_unstable();
        ascii.dedup();
        assert_eq!(ascii.len(), all.len(), "and so must the ASCII ones");
        for s in all {
            assert!(s.ascii_glyph().is_ascii(), "{s:?} must be drawable without UTF-8");
            assert!(!s.ascii_glyph().is_control(), "{s:?}");
        }
        // The two that mean *this row wants you* keep the loudest characters.
        assert_eq!(TaskState::AwaitingInput.ascii_glyph(), '!');
        assert_eq!(TaskState::Working.ascii_glyph(), '*');
    }
}
