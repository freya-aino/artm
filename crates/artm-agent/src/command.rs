//! The commands the composer answers itself.
//!
//! An agent CLI whose whole surface is a text stream makes the user guess what
//! it can do. These are the discoverable part, and `/help` is the one that must
//! exist.
//!
//! Three requirements shape the module, and they are requirements rather than
//! preferences because each has a failure mode that has already happened to
//! somebody:
//!
//! - **`/help` is generated from the same table the parser reads.** A
//!   hand-written help text is a second source of truth, and this tree has
//!   learned what those are worth. The table is [`Command::ALL`]; a command
//!   that exists is listed, and a listed command exists, by construction.
//! - **An unknown command is answered, not sent.** `/moddel` is a typo, and
//!   forwarding it to a model spends money to be told so.
//! - **A command that needs no model works with no credential.** That is the
//!   entire point of the interface opening before it can fail: `/worktree` and
//!   `/sandbox` are exactly what somebody wants when something is wrong.

/// One thing a user can type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Help,
    Keys,
    Model,
    Vendor,
    Key,
    Sandbox,
    Worktree,
    Diff,
    Tokens,
    Transcript,
    Clear,
    Retry,
    Continue,
    Stop,
    Quit,
}

/// What a parsed line turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// Not a command at all: a message for the model.
    Message(String),
    /// A command, with whatever followed it.
    Command { command: Command, argument: String },
    /// Something beginning with `/` that is not a command.
    Unknown(String),
}

impl Command {
    /// Every command, in the order `/help` lists them.
    ///
    /// The order is by what a user reaches for, not alphabetical: `/help`
    /// first because it is how the rest are found, `/keys` beside it because
    /// it is the other half of the same question, then the five questions
    /// about the current state, then the four that act, then the two that
    /// end things.
    pub const ALL: [Self; 15] = [
        Self::Help,
        Self::Keys,
        Self::Model,
        Self::Vendor,
        Self::Key,
        Self::Sandbox,
        Self::Worktree,
        Self::Diff,
        Self::Tokens,
        Self::Transcript,
        Self::Clear,
        Self::Retry,
        Self::Continue,
        Self::Stop,
        Self::Quit,
    ];

    /// What the user types, without the slash.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Help => "help",
            Self::Keys => "keys",
            Self::Model => "model",
            Self::Vendor => "vendor",
            Self::Key => "key",
            Self::Sandbox => "sandbox",
            Self::Worktree => "worktree",
            Self::Diff => "diff",
            Self::Tokens => "tokens",
            Self::Transcript => "transcript",
            Self::Clear => "clear",
            Self::Retry => "retry",
            Self::Continue => "continue",
            Self::Stop => "stop",
            Self::Quit => "quit",
        }
    }

    /// One line, for `/help`.
    #[must_use]
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Help => "every command, one line each",
            Self::Keys => "the keys this line answers",
            Self::Model => {
                "which model answers; pick another from what the vendor serves, or name one"
            }
            Self::Vendor => {
                "pick a vendor from those artm can reach, or name one; add, set, remove"
            }
            Self::Key => "type a credential; `/key save` also writes it, 0600",
            Self::Sandbox => "the sandbox in force, and whether it is off",
            Self::Worktree => "where this agent is working, and on what branch",
            Self::Diff => "what this agent has changed, as `git diff` shows it",
            Self::Tokens => "the tokens this conversation has used",
            Self::Transcript => "where the conversation is written down",
            Self::Clear => "start a new conversation, keeping the old transcript",
            Self::Retry => "take the last turn again",
            Self::Continue => "give a run its turn limit stopped more turns (20), and carry on",
            Self::Stop => "end this run; the pane stays",
            Self::Quit => "end the agent",
        }
    }

    /// Whether running this needs a model, and therefore a credential.
    ///
    /// Read by the interface to answer a command that cannot work yet with a
    /// sentence rather than with silence — and, more importantly, to *not*
    /// refuse the thirteen that work perfectly well without one.
    #[must_use]
    pub const fn needs_a_model(self) -> bool {
        matches!(self, Self::Retry | Self::Continue)
    }

    /// What follows the command, when it takes something, spelled as `/help`
    /// prints it.
    ///
    /// The brackets are part of the string rather than added by whatever draws
    /// it, because the commands that take an argument do not take the
    /// same *shape* of one: `/model` takes an id or the word `list`, `/key`
    /// takes an optional word, and `/vendor` takes a word, an id and another
    /// id, each optional in its own way. A renderer that wrapped every one of them in `<>` said
    /// `/vendor <[save] vendor [model-id]>`, which is a usage line that teaches
    /// the wrong syntax.
    #[must_use]
    pub const fn argument(self) -> Option<&'static str> {
        match self {
            // Two shapes, like `/vendor`'s three: an id changes the model, and
            // `list` asks the vendors what they serve -- optionally one vendor,
            // because an aggregator's catalogue is longer than a screen.
            Self::Model => Some("[<model-id> | list [vendor]]"),
            // The three forms this takes, in one field, because `/help` is
            // generated from it: no argument lists the catalogue, a vendor id
            // switches to it for this session, and `save` in front of the id
            // also writes the choice down. A model may follow the id, for the
            // switch that would otherwise need two commands -- a vendor's model
            // ids are its own, and arriving at a new vendor with the previous
            // one's model is a 404 rather than a configuration error.
            //
            // And three verbs, which change the catalogue rather than choose
            // from it: `add <id> <url>`, `set <id> field=value` and `remove
            // <id>`. Named after the shape rather than spelled out, because
            // their own usage lines are what `/vendor add` alone answers with.
            Self::Vendor => Some("[<vendor> | add | set | remove]"),
            Self::Key => Some("[save]"),
            Self::Continue => Some("[<turns>]"),
            _ => None,
        }
    }

    /// Parse one composed line.
    ///
    /// A line that does not begin with `/` is a message, including one that
    /// merely contains a slash. A bare `/` is a message too: somebody typing a
    /// path is not typing a command.
    #[must_use]
    pub fn parse(line: &str) -> Parsed {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix('/') else {
            return Parsed::Message(line.to_owned());
        };
        let (name, argument) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if name.is_empty() {
            return Parsed::Message(line.to_owned());
        }
        match Self::ALL.into_iter().find(|c| c.name() == name) {
            Some(command) => Parsed::Command { command, argument: argument.trim().to_owned() },
            None => Parsed::Unknown(name.to_owned()),
        }
    }

    /// The commands a partial word could become, for `<Tab>`.
    ///
    /// Over the same table, because a command nobody can find is a command
    /// nobody uses.
    #[must_use]
    pub fn completions(prefix: &str) -> Vec<Self> {
        let Some(name) = prefix.trim_start().strip_prefix('/') else { return Vec::new() };
        // Only while the command itself is being typed: once there is a space,
        // the user is writing an argument and completing the verb would
        // overwrite it.
        if name.contains(char::is_whitespace) {
            return Vec::new();
        }
        Self::ALL.into_iter().filter(|c| c.name().starts_with(name)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_line_is_a_message_and_a_slash_line_is_a_command() {
        assert_eq!(Command::parse("fix the build"), Parsed::Message("fix the build".into()));
        assert_eq!(
            Command::parse("/help"),
            Parsed::Command { command: Command::Help, argument: String::new() }
        );
        assert_eq!(
            Command::parse("/model claude-opus-5-5"),
            Parsed::Command { command: Command::Model, argument: "claude-opus-5-5".into() }
        );
    }

    /// A path is not a command, and neither is a sentence with a slash in it.
    #[test]
    fn a_line_that_merely_contains_a_slash_is_still_a_message() {
        for line in ["look at src/main.rs", "/", "   ", "and/or"] {
            assert!(
                matches!(Command::parse(line), Parsed::Message(_)),
                "{line:?} must be a message"
            );
        }
    }

    /// The requirement with a price attached: sending a typo to a model spends
    /// money to be told it was a typo.
    #[test]
    fn an_unknown_command_is_reported_and_never_becomes_a_message() {
        assert_eq!(Command::parse("/moddel"), Parsed::Unknown("moddel".into()));
        assert_eq!(Command::parse("/quti x"), Parsed::Unknown("quti".into()));
    }

    /// `/help` is generated from this table, so the table has to be complete
    /// and self-consistent: no duplicate names, every one with a summary.
    #[test]
    fn every_command_is_listable_and_no_two_share_a_name() {
        let mut seen = std::collections::BTreeSet::new();
        for c in Command::ALL {
            assert!(seen.insert(c.name()), "{} appears twice", c.name());
            assert!(!c.summary().is_empty(), "{} has no summary", c.name());
            assert!(!c.name().contains(char::is_whitespace));
            // And every listed command parses back to itself, which is what
            // makes "a listed command exists" true rather than hoped for.
            assert_eq!(
                Command::parse(&format!("/{}", c.name())),
                Parsed::Command { command: c, argument: String::new() }
            );
        }
    }

    /// The whole point of opening before it can fail: almost everything works
    /// without a credential, and only the two that call a model do not.
    #[test]
    fn only_the_commands_that_call_a_model_need_one() {
        let needing: Vec<&str> =
            Command::ALL.into_iter().filter(|c| c.needs_a_model()).map(Command::name).collect();
        assert_eq!(needing, vec!["retry", "continue"]);
    }

    #[test]
    fn completion_is_over_the_same_table() {
        let c = Command::completions("/c");
        assert_eq!(c, vec![Command::Clear, Command::Continue]);

        let s = Command::completions("/s");
        assert_eq!(s, vec![Command::Sandbox, Command::Stop]);

        let one = Command::completions("/wor");
        assert_eq!(one, vec![Command::Worktree]);

        assert!(Command::completions("/zzz").is_empty());
        assert!(Command::completions("hello").is_empty(), "a message completes to nothing");
    }

    /// The menu above the composer is this list, so a bare `/` has to offer
    /// the whole of it: that is what makes typing one a question with an
    /// answer on the screen.
    #[test]
    fn a_bare_slash_offers_every_command() {
        assert_eq!(Command::completions("/"), Command::ALL.to_vec());
    }

    /// Completing the verb once an argument is being typed would overwrite the
    /// argument.
    #[test]
    fn completion_stops_once_an_argument_is_being_typed() {
        assert!(Command::completions("/model gpt").is_empty());
    }
}
