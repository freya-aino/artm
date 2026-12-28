//! What a turn is, and how one ends.

use std::path::PathBuf;
use std::time::Duration;

use artm_core::Confidence;

use crate::budget::{Budget, Elision};
use crate::capture::TextSource;
use crate::jobs::JobId;
use crate::lease::Holder;

/// What the model decided to do this turn.
///
/// Exactly one of these, which is why it is an enum rather than a struct of
/// optional fields: "a command and also a question" is not a thing a turn can
/// be, and a type that can represent it is a type somebody will eventually
/// construct.
///
/// Only [`TurnIntent::Command`] ever touches the shell. That is what makes a
/// question cheap: there is no PTY interaction to interleave with a human, so
/// the shell is simply free while the run waits for you.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnIntent {
    /// Run this in the run's shell.
    Command {
        command: String,
        /// Detach the command if it has not finished by then.
        ///
        /// This is an escape hatch for a command that unexpectedly ran long, not
        /// the way to run background work: one PTY is one byte stream, and once
        /// a detached job keeps writing to it its output cannot be told apart
        /// from the next turn's. Intentional background work is
        /// `cmd >log 2>&1 &`, which bash already does properly and which the
        /// model can poll with plain bash.
        async_after: Option<Duration>,
    },
    /// Ask the human something and wait. Never reaches the shell.
    ///
    /// `options` are answers the model offered to choose from, in its order,
    /// and empty when it offered none. A person may still answer in their own
    /// words: the options are a convenience for the common answer, never a
    /// closed list.
    Question { text: String, options: Vec<String> },
    /// The run is over. Never reaches the shell.
    Done { summary: String },
}

impl TurnIntent {
    /// Whether acting on this intent requires the shell at all.
    #[must_use]
    pub const fn needs_shell(&self) -> bool {
        matches!(self, Self::Command { .. })
    }
}

/// One turn, as dispatched.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub intent: TurnIntent,
    /// One line, for the roster. This is what you read when you glance left to
    /// see what six agents are doing, so it is required even for a question.
    pub description: String,
    pub budget: Budget,
}

/// The text a turn produced, with its provenance attached.
#[derive(Debug, Clone)]
pub struct TurnText {
    pub source: TextSource,
    pub confidence: Confidence,
    /// Already budgeted, with the elision marker in place.
    pub body: String,
    pub elided: Option<Elision>,
    pub log_path: Option<PathBuf>,
    /// Jobs that were live while this turn ran, and whose output may therefore
    /// be mixed into it. Reported rather than hidden: the model can be told its
    /// context is contaminated, but it cannot be un-contaminated.
    pub contaminated_by: Vec<JobId>,
    /// The pane width when the text was captured. Output wraps differently at
    /// different widths and the model should know which it is looking at.
    pub cols_at_capture: u16,
}

impl TurnText {
    /// An empty result, for a turn that produced no output at all.
    #[must_use]
    pub fn empty(cols: u16) -> Self {
        Self {
            source: TextSource::Captured,
            confidence: Confidence::Certain,
            body: String::new(),
            elided: None,
            log_path: None,
            contaminated_by: Vec::new(),
            cols_at_capture: cols,
        }
    }
}

/// How a turn ended.
#[derive(Debug, Clone)]
pub enum TurnOutcome {
    /// The command ran to completion and its status was read out of band.
    Finished { exit: i32, text: TurnText, wall: Duration },
    /// It outlived `async_after` and was backgrounded. The shell is usable
    /// again and the job is artm's to track.
    Detached { job: JobId, text: TurnText, after: Duration },
    /// It had to be stopped. `note` is written for the model, not for a log: it
    /// is what the model reads to understand why its command died.
    Interrupted { signal: i32, text: TurnText, note: &'static str },
    /// The turn was never dispatched, because the shell was not at a prompt or
    /// somebody else held it. Nothing ran.
    ShellUnavailable { holder: Holder },
    /// The command ran, but artm cannot say what happened: the in-band marks and
    /// the control channel disagreed, or the shell died mid-turn. The text is
    /// whatever was captured, at reduced confidence.
    FramingLost { reason: String, text: TurnText },
    /// The person watching declined to let it run. Nothing ran. `reason` is
    /// written for the model: what it reads to understand that this was a
    /// person's decision and not a fault.
    Declined { reason: String },
}

impl TurnOutcome {
    /// The text, for the outcomes that have any.
    #[must_use]
    pub const fn text(&self) -> Option<&TurnText> {
        match self {
            Self::Finished { text, .. }
            | Self::Detached { text, .. }
            | Self::Interrupted { text, .. }
            | Self::FramingLost { text, .. } => Some(text),
            Self::ShellUnavailable { .. } | Self::Declined { .. } => None,
        }
    }

    /// Whether the shell is ready for another turn.
    #[must_use]
    pub const fn shell_is_free(&self) -> bool {
        match self {
            Self::Finished { .. }
            | Self::Detached { .. }
            | Self::Interrupted { .. }
            | Self::Declined { .. } => true,
            // Nothing was dispatched, so nothing is holding it -- but the caller
            // must re-check the holder rather than assume.
            Self::ShellUnavailable { .. } => false,
            Self::FramingLost { .. } => false,
        }
    }

    /// A short phrase for the roster.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::Finished { exit: 0, .. } => "ok".into(),
            Self::Finished { exit, .. } => format!("exit {exit}"),
            Self::Detached { job, .. } => format!("detached as job {job}"),
            Self::Interrupted { signal, .. } => format!("interrupted (signal {signal})"),
            Self::ShellUnavailable { holder } => format!("shell busy ({holder})"),
            Self::FramingLost { reason, .. } => format!("framing lost: {reason}"),
            Self::Declined { .. } => "declined".into(),
        }
    }
}

/// One rung of the interrupt ladder.
///
/// Escalating rather than jumping to `SIGKILL` matters because the gentle
/// signals let a program clean up, and because `SIGINT` is the one a shell can
/// recover from with its state intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InterruptLevel {
    /// `^C`. What a human would press.
    Int,
    /// `^\`. Dumps core, but reaches programs that trap `SIGINT`.
    Quit,
    /// `SIGTERM` to the foreground group.
    Term,
    /// `SIGKILL`. Nothing survives, including any chance of a clean prompt.
    Kill,
}

impl InterruptLevel {
    /// The next rung, or `None` at the end of the ladder.
    #[must_use]
    pub const fn escalate(self) -> Option<Self> {
        match self {
            Self::Int => Some(Self::Quit),
            Self::Quit => Some(Self::Term),
            Self::Term => Some(Self::Kill),
            Self::Kill => None,
        }
    }

    /// The control byte to write to the PTY, for the rungs that are a keystroke.
    ///
    /// Writing the byte rather than signalling is deliberate: the terminal
    /// driver delivers it to the foreground process group only, so the shell
    /// itself is never touched.
    #[must_use]
    pub const fn control_byte(self) -> Option<u8> {
        match self {
            Self::Int => Some(0x03),
            Self::Quit => Some(0x1c),
            Self::Term | Self::Kill => None,
        }
    }
}

/// `^Z`: suspend the foreground process group.
///
/// The detach mechanism in one byte. It reaches only the foreground group, so
/// the running command stops while the shell carries on to the next statement,
/// emits its end-of-turn records, and draws a prompt. That is what makes the
/// shell reusable immediately after a detach.
pub const SUSPEND_BYTE: u8 = 0x1a;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_command_needs_the_shell() {
        assert!(TurnIntent::Command { command: "ls".into(), async_after: None }.needs_shell());
        assert!(
            !TurnIntent::Question { text: "which db?".into(), options: Vec::new() }.needs_shell()
        );
        assert!(!TurnIntent::Done { summary: "done".into() }.needs_shell());
    }

    #[test]
    fn the_interrupt_ladder_escalates_and_then_stops() {
        let mut l = InterruptLevel::Int;
        let mut seen = vec![l];
        while let Some(n) = l.escalate() {
            l = n;
            seen.push(l);
        }
        assert_eq!(
            seen,
            vec![
                InterruptLevel::Int,
                InterruptLevel::Quit,
                InterruptLevel::Term,
                InterruptLevel::Kill
            ]
        );
        assert_eq!(InterruptLevel::Kill.escalate(), None, "the ladder is finite");
    }

    #[test]
    fn the_gentle_rungs_are_keystrokes_and_the_harsh_ones_are_signals() {
        // A keystroke reaches only the foreground group, so the shell survives.
        assert_eq!(InterruptLevel::Int.control_byte(), Some(0x03));
        assert_eq!(InterruptLevel::Quit.control_byte(), Some(0x1c));
        assert_eq!(InterruptLevel::Term.control_byte(), None);
        assert_eq!(InterruptLevel::Kill.control_byte(), None);
        assert_eq!(SUSPEND_BYTE, 0x1a, "^Z, the detach mechanism");
    }

    #[test]
    fn an_outcome_summary_reads_like_a_roster_entry() {
        let t = TurnText::empty(80);
        assert_eq!(
            TurnOutcome::Finished { exit: 0, text: t.clone(), wall: Duration::ZERO }.summary(),
            "ok"
        );
        assert_eq!(
            TurnOutcome::Finished { exit: 2, text: t.clone(), wall: Duration::ZERO }.summary(),
            "exit 2"
        );
        assert_eq!(
            TurnOutcome::Detached { job: JobId(1), text: t, after: Duration::ZERO }.summary(),
            "detached as job 1"
        );
    }

    #[test]
    fn an_undispatched_turn_has_no_text() {
        let o = TurnOutcome::ShellUnavailable { holder: Holder::Nobody };
        assert!(o.text().is_none(), "nothing ran, so there is nothing to report");
        assert!(!o.shell_is_free(), "the caller must re-check rather than assume");
    }

    #[test]
    fn a_detached_turn_leaves_the_shell_usable() {
        // The whole point of suspending the foreground group rather than the
        // shell: the next turn can be dispatched immediately.
        let o = TurnOutcome::Detached {
            job: JobId(1),
            text: TurnText::empty(80),
            after: Duration::from_secs(1),
        };
        assert!(o.shell_is_free());
    }

    #[test]
    fn lost_framing_does_not_claim_the_shell_is_ready() {
        let o =
            TurnOutcome::FramingLost { reason: "no end record".into(), text: TurnText::empty(80) };
        assert!(!o.shell_is_free(), "an unknown shell state is not a free shell");
        assert!(o.text().is_some(), "but what was captured is still worth having");
    }
}
