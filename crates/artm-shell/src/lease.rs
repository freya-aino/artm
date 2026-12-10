//! Who is allowed to type into the shell.
//!
//! The agent's shell is not private: the middle pane attaches you to the very
//! shell a run has been working in, scrollback and all, so you can look around
//! before answering it. That is the feature. The hazard it creates is that two
//! writers on one PTY produce a session neither of you can reason about — your
//! keystrokes spliced into the middle of a turn, the turn's output spliced into
//! the middle of your command.
//!
//! So ownership is a lease, and a write by a non-holder is refused rather than
//! merged. A visible error is recoverable; a silently interleaved keystroke is
//! not.

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use artm_core::ClientId;

use crate::framing::TurnSeq;

/// Who holds the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    /// At a prompt, nobody driving. Either side may take it.
    Nobody,
    /// A turn is running.
    Agent { seq: TurnSeq, deadline: Option<Instant> },
    /// A human is attached and typing.
    Human { client: ClientId, since: Instant },
    /// The run asked a question and is waiting on an answer.
    ///
    /// A distinct state rather than `Nobody` because the run is not idle — it is
    /// blocked on you — but the shell genuinely is free, since a question never
    /// touches the PTY. You can poke around in it with no interlock conflict,
    /// which is exactly the behaviour the middle pane wants.
    Blocked,
}

impl Holder {
    /// Whether a turn may be dispatched right now.
    #[must_use]
    pub const fn agent_may_dispatch(&self) -> bool {
        matches!(self, Self::Nobody | Self::Blocked)
    }

    /// Whether this client's keystrokes may reach the PTY.
    #[must_use]
    pub fn human_may_write(&self, client: ClientId) -> bool {
        match self {
            Self::Human { client: c, .. } => *c == client,
            Self::Nobody | Self::Blocked => false,
            Self::Agent { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_agent(&self) -> bool {
        matches!(self, Self::Agent { .. })
    }
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nobody => f.write_str("idle"),
            Self::Agent { seq, .. } => write!(f, "agent, turn {seq}"),
            Self::Human { client, .. } => write!(f, "you ({client})"),
            Self::Blocked => f.write_str("waiting on you"),
        }
    }
}

/// One command a human ran in the agent's shell while it was not driving.
#[derive(Debug, Clone)]
pub struct HumanEntry {
    pub command: String,
    pub exit: Option<i32>,
    /// Capped hard: this is context the model did not ask for.
    pub output: String,
}

/// Everything that happened to the shell while the agent was not driving.
///
/// The agent is *told* rather than left to discover it. A cwd that moved under a
/// run is the kind of thing that silently breaks its next five turns, and no
/// amount of cleverness recovers from it after the fact.
#[derive(Debug, Clone, Default)]
pub struct HumanInterlude {
    pub entries: Vec<HumanEntry>,
    pub cwd_changed: Option<PathBuf>,
    /// How many exported variables changed, from the shell's own fingerprint.
    ///
    /// A count, not a diff: "three variables changed" is answerable from one
    /// number, and a real diff would cost a blob of environment per prompt.
    pub env_changed: bool,
    pub elapsed: Duration,
}

/// Caps on how much of your detour the model is told about.
pub const MAX_ENTRY_OUTPUT: usize = 4 * 1024;
pub const MAX_INTERLUDE_OUTPUT: usize = 16 * 1024;

impl HumanInterlude {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.cwd_changed.is_none() && !self.env_changed
    }

    /// Render for the model, within the caps.
    #[must_use]
    pub fn to_prompt_block(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut s = String::from("[artm: a human took over your shell");
        if self.elapsed > Duration::ZERO {
            s.push_str(&format!(" for {}s", self.elapsed.as_secs()));
        }
        s.push_str(".]\n");

        let mut spent = 0usize;
        for e in &self.entries {
            let head = match e.exit {
                Some(0) | None => format!("$ {}\n", e.command),
                Some(c) => format!("$ {} (exit {c})\n", e.command),
            };
            s.push_str(&head);
            if !e.output.is_empty() && spent < MAX_INTERLUDE_OUTPUT {
                let room = (MAX_INTERLUDE_OUTPUT - spent).min(MAX_ENTRY_OUTPUT);
                let cut = clamp_chars(&e.output, room);
                spent += cut.len();
                s.push_str(cut);
                if cut.len() < e.output.len() {
                    s.push_str("\n[artm: truncated]\n");
                } else if !cut.ends_with('\n') {
                    s.push('\n');
                }
            }
        }
        if let Some(cwd) = &self.cwd_changed {
            s.push_str(&format!(
                "[artm: your working directory is now {}.]\n",
                cwd.display()
            ));
        }
        if self.env_changed {
            s.push_str("[artm: exported variables in your shell changed.]\n");
        }
        s
    }
}

/// Truncate to at most `max` bytes without splitting a UTF-8 character.
fn clamp_chars(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn client(n: u32) -> ClientId {
        ClientId::from_parts(n, 1)
    }

    #[test]
    fn an_idle_shell_is_available_to_the_agent() {
        assert!(Holder::Nobody.agent_may_dispatch());
    }

    #[test]
    fn a_blocked_run_leaves_the_shell_free_for_both_of_you() {
        // A question never touches the PTY, so there is nothing to interleave:
        // you can look around in the shell while the run waits for you, and the
        // run can dispatch the moment you answer.
        let h = Holder::Blocked;
        assert!(h.agent_may_dispatch());
        assert_eq!(h.to_string(), "waiting on you");
    }

    #[test]
    fn the_agent_cannot_dispatch_while_a_human_holds_the_shell() {
        let h = Holder::Human { client: client(1), since: Instant::now() };
        assert!(!h.agent_may_dispatch());
    }

    #[test]
    fn a_humans_keystrokes_are_refused_unless_they_hold_the_lease() {
        // This is the interlock's whole job: a visible refusal is recoverable,
        // a keystroke spliced into a running turn is not.
        let me = client(1);
        let someone_else = client(2);
        let held = Holder::Human { client: me, since: Instant::now() };
        assert!(held.human_may_write(me));
        assert!(!held.human_may_write(someone_else), "two humans is still two writers");

        assert!(!Holder::Nobody.human_may_write(me), "take the lease first");
        assert!(
            !Holder::Agent { seq: TurnSeq(7), deadline: None }.human_may_write(me),
            "never mid-turn"
        );
    }

    #[test]
    fn the_holder_reads_as_something_a_person_would_understand() {
        assert_eq!(Holder::Nobody.to_string(), "idle");
        assert_eq!(Holder::Agent { seq: TurnSeq(7), deadline: None }.to_string(), "agent, turn 7");
    }

    #[test]
    fn an_empty_interlude_says_nothing_at_all() {
        // Not even a header: an empty block is pure context cost.
        assert_eq!(HumanInterlude::default().to_prompt_block(), "");
    }

    #[test]
    fn an_interlude_tells_the_agent_what_you_did_and_what_moved() {
        let i = HumanInterlude {
            entries: vec![HumanEntry {
                command: "git stash".into(),
                exit: Some(0),
                output: "Saved working directory\n".into(),
            }],
            cwd_changed: Some(PathBuf::from("/home/u/proj/sub")),
            env_changed: true,
            elapsed: Duration::from_secs(30),
        };
        let b = i.to_prompt_block();
        assert!(b.contains("a human took over"), "{b}");
        assert!(b.contains("for 30s"), "{b}");
        assert!(b.contains("$ git stash"), "{b}");
        assert!(b.contains("Saved working directory"), "{b}");
        // The thing that would otherwise silently break its next five turns.
        assert!(b.contains("/home/u/proj/sub"), "{b}");
        assert!(b.contains("variables in your shell changed"), "{b}");
    }

    #[test]
    fn a_failed_command_shows_its_exit_code() {
        let i = HumanInterlude {
            entries: vec![HumanEntry {
                command: "cargo test".into(),
                exit: Some(101),
                output: String::new(),
            }],
            ..Default::default()
        };
        assert!(i.to_prompt_block().contains("(exit 101)"));
    }

    #[test]
    fn a_humans_enormous_output_is_capped() {
        let i = HumanInterlude {
            entries: vec![HumanEntry {
                command: "cat huge".into(),
                exit: Some(0),
                output: "x".repeat(200_000),
            }],
            ..Default::default()
        };
        let b = i.to_prompt_block();
        assert!(b.len() < MAX_ENTRY_OUTPUT + 1024, "block was {} bytes", b.len());
        assert!(b.contains("truncated"), "and it admits the cut: {b}");
    }

    #[test]
    fn many_human_commands_are_capped_in_total() {
        let entries = (0..100)
            .map(|i| HumanEntry {
                command: format!("cmd {i}"),
                exit: Some(0),
                output: "y".repeat(4096),
            })
            .collect();
        let i = HumanInterlude { entries, ..Default::default() };
        let b = i.to_prompt_block();
        assert!(b.len() < MAX_INTERLUDE_OUTPUT * 2, "block was {} bytes", b.len());
    }

    #[test]
    fn truncation_never_splits_a_character() {
        let s = "é".repeat(100);
        for max in 0..40 {
            let cut = clamp_chars(&s, max);
            assert!(cut.len() <= max);
            // The whole point: this would panic on a bad boundary.
            assert!(std::str::from_utf8(cut.as_bytes()).is_ok());
        }
    }
}
