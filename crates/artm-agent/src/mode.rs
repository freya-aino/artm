//! How much the agent may do without asking: the thing `Shift+Tab` cycles.
//!
//! Three modes, in the order the key visits them:
//!
//! - **auto** runs every command the model asks for. What this agent always
//!   did, and still the default: it works in a worktree of its own inside a
//!   sandbox, which is the containment the other two modes add a person to.
//! - **ask** stops before every command and shows it, and the command runs
//!   only once somebody says yes. A no reaches the model as a decision, not as
//!   a fault, so it can ask or try something else.
//! - **plan** asks the model to look and not touch: each message sent in this
//!   mode carries an instruction to investigate without changing anything and
//!   to come back with a plan. **That is a request to the model and not a
//!   rule the sandbox enforces** -- the shell is the same shell -- so plan also
//!   asks before every command, which puts a person between the request and
//!   anything that would break it.
//!
//! The mode is shared between the interface, which changes it, and the loop,
//! which reads it at the moment a command is about to run. A shared cell
//! rather than a message, because the loop reads its control channel only
//! between turns, and a mode changed while a turn is in flight has to be the
//! mode the *next command* of that turn sees.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

/// One of the three.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Auto,
    Ask,
    Plan,
}

impl Mode {
    /// Every mode, in the order `Shift+Tab` visits them.
    pub const ALL: [Self; 3] = [Self::Auto, Self::Ask, Self::Plan];

    /// The one after this, wrapping.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Auto => Self::Ask,
            Self::Ask => Self::Plan,
            Self::Plan => Self::Auto,
        }
    }

    /// The word the status row shows.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::Plan => "plan",
        }
    }

    /// One line, for the status row's note when the mode changes.
    #[must_use]
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Auto => "auto: every command runs without asking",
            Self::Ask => "ask: every command waits for a yes before it runs",
            Self::Plan => {
                "plan: the agent is asked to look, not change, and to come back with a plan"
            }
        }
    }

    /// Whether a command waits for a person in this mode.
    #[must_use]
    pub const fn asks(self) -> bool {
        matches!(self, Self::Ask | Self::Plan)
    }

    /// A message as it is sent to the model in this mode.
    ///
    /// Only plan changes anything. The instruction travels **with the
    /// message** rather than in the system prompt because the system prompt is
    /// part of the cached prefix and must be byte-identical on every turn of a
    /// run; a message is new every time anyway.
    #[must_use]
    pub fn wrap(self, text: &str) -> String {
        match self {
            Self::Plan => format!(
                "{text}\n\n[artm: plan mode. Investigate only: read files and run commands \
                 that change nothing -- no edits, no writes, no commits, no installs. When you \
                 understand the problem, reply with a concrete step-by-step plan and ask \
                 whether to carry it out.]"
            ),
            Self::Auto | Self::Ask => text.to_owned(),
        }
    }

    const fn to_u8(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Ask => 1,
            Self::Plan => 2,
        }
    }

    const fn from_u8(n: u8) -> Self {
        match n {
            1 => Self::Ask,
            2 => Self::Plan,
            _ => Self::Auto,
        }
    }
}

/// The bit beside the mode that says one more question is owed. See
/// [`Shared::auto_after_one_more`].
const ONE_MORE: u8 = 0x80;

/// The mode, readable from the loop while the interface changes it.
#[derive(Debug, Clone, Default)]
pub struct Shared(Arc<AtomicU8>);

impl Shared {
    #[must_use]
    pub fn new(mode: Mode) -> Self {
        Self(Arc::new(AtomicU8::new(mode.to_u8())))
    }

    #[must_use]
    pub fn get(&self) -> Mode {
        Mode::from_u8(self.0.load(Ordering::Relaxed) & !ONE_MORE)
    }

    /// Change the mode. Any question still owed by [`Self::auto_after_one_more`]
    /// is forgotten: a mode chosen with `Shift+Tab` is chosen deliberately.
    pub fn set(&self, mode: Mode) {
        self.0.store(mode.to_u8(), Ordering::Relaxed);
    }

    /// Have the next command asked about once more, and switch to auto only
    /// if that question is answered yes.
    ///
    /// What `a` at an approval prompt does. Auto is a session-wide trust
    /// decision, and `a` is one unshifted letter at a prompt a person may be
    /// answering without reading, so the decision is confirmed by the next
    /// question rather than taken by the first. **The mode in force is
    /// unchanged until then**: it used to switch to auto at once, so a "no" at
    /// the confirming question declined one command and left auto on for every
    /// one after it. The interface calls [`Self::set`] with [`Mode::Auto`] on
    /// the yes, and nothing on the no.
    pub fn auto_after_one_more(&self) {
        self.0.store(self.get().to_u8() | ONE_MORE, Ordering::Relaxed);
    }

    /// Whether a question is owed by [`Self::auto_after_one_more`], clearing it.
    ///
    /// Read by the gate as a command is about to run: `true` once, and then
    /// the mode is plain auto.
    pub fn take_one_more(&self) -> bool {
        self.0.fetch_and(!ONE_MORE, Ordering::Relaxed) & ONE_MORE != 0
    }

    /// Whether a question is owed, without clearing it.
    #[must_use]
    pub fn owes_one_more(&self) -> bool {
        self.0.load(Ordering::Relaxed) & ONE_MORE != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `a` owes exactly one more question, leaves the mode alone until it is
    /// answered, and `Shift+Tab` forgives it.
    #[test]
    fn auto_after_one_more_asks_once_and_then_never() {
        let shared = Shared::new(Mode::Ask);
        shared.auto_after_one_more();
        assert_eq!(shared.get(), Mode::Ask, "not auto until the last question says yes");
        assert!(shared.take_one_more(), "the one more question");
        assert!(!shared.take_one_more(), "asked once");
        assert_eq!(shared.get(), Mode::Ask, "a no leaves the mode it was");

        let plan = Shared::new(Mode::Plan);
        plan.auto_after_one_more();
        assert_eq!(plan.get(), Mode::Plan, "the mode survives the owed question");

        shared.auto_after_one_more();
        shared.set(Mode::Ask);
        assert!(!shared.take_one_more(), "a mode chosen with Shift+Tab owes nothing");
    }

    #[test]
    fn shift_tab_visits_every_mode_and_comes_back() {
        let mut m = Mode::default();
        let mut seen = vec![m];
        for _ in 0..Mode::ALL.len() {
            m = m.next();
            seen.push(m);
        }
        assert_eq!(seen, [Mode::Auto, Mode::Ask, Mode::Plan, Mode::Auto]);
    }

    #[test]
    fn only_plan_changes_what_is_sent_and_only_auto_runs_unasked() {
        assert_eq!(Mode::Auto.wrap("fix it"), "fix it");
        assert_eq!(Mode::Ask.wrap("fix it"), "fix it");
        assert!(Mode::Plan.wrap("fix it").starts_with("fix it\n\n[artm: plan mode."));
        assert!(!Mode::Auto.asks() && Mode::Ask.asks() && Mode::Plan.asks());
    }

    #[test]
    fn a_shared_mode_is_the_same_mode_on_both_sides() {
        let ui = Shared::new(Mode::Auto);
        let lp = ui.clone();
        ui.set(Mode::Plan);
        assert_eq!(lp.get(), Mode::Plan);
    }
}
