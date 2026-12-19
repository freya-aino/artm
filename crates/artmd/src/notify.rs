//! Running the user's notification command.
//!
//! **The half of `[notify]` that survives detachment.** The client's half -- a
//! bell and an escape sequence to the terminal the user is in front of, in
//! `artm_term::notify` -- reaches a user who still has artm open somewhere. It
//! reaches nobody when no client is attached, and a notification you get when
//! no client is attached is the whole reason `notify.command` exists.
//!
//! Three decisions.
//!
//! - **An argv template, not a notification library.** `NotifyConfig`'s own
//!   comment settled this before anything read it: a command "works under any
//!   notification daemon or none", where `notify-rust` is a D-Bus dependency
//!   that works under one. The user writes `notify-send`, or `terminal-notifier`,
//!   or a shell script that posts to their phone.
//! - **On a blocking thread, never awaited.** Exactly [`crate::hooks`]'s
//!   reasoning and exactly its shape: the loop that queued this serves every
//!   other client, and `notify-send` on a machine with no notification daemon
//!   blocks until its D-Bus call times out.
//! - **Substitution is positional and total.** Every `${var}` is replaced in
//!   every argument, and an unknown one is left alone rather than erased --
//!   a user who typed `${titel}` should see their typo in the notification
//!   rather than a silently empty field.

use std::process::{Command, Stdio};

/// What one notification has to say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Vars {
    pub session: String,
    pub pane: String,
    pub state: String,
    pub label: String,
    pub duration: String,
    /// How many transitions `min_interval` swallowed since the last
    /// notification. Rides this one so that a user who stepped away learns
    /// there were others, rather than hearing about the first agent and none of
    /// the four behind it.
    pub coalesced: u32,
}

/// One queued notification: the command, and the text it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub argv: Vec<String>,
    pub vars: Vars,
    pub title: String,
    pub body: String,
}

impl Vars {
    /// Substitute into one template.
    #[must_use]
    pub fn expand(&self, template: &str) -> String {
        let coalesced = if self.coalesced == 0 {
            String::new()
        } else if self.coalesced == 1 {
            " (and 1 other)".to_owned()
        } else {
            format!(" (and {} others)", self.coalesced)
        };
        template
            .replace("${session}", &self.session)
            .replace("${pane}", &self.pane)
            .replace("${state}", &self.state)
            .replace("${label}", &self.label)
            .replace("${duration}", &self.duration)
            .replace("${coalesced}", &coalesced)
    }
}

impl Job {
    /// The argv to execute, with `${title}` and `${body}` resolved last.
    ///
    /// Two passes, and the order matters: `title` and `body` are themselves
    /// templates over the same variables, so they are expanded first and then
    /// substituted into the argv. A single pass would leave a `${label}` that
    /// came out of `notify.title` unexpanded in the final argument.
    #[must_use]
    pub fn argv(&self) -> Vec<String> {
        let title = self.vars.expand(&self.title);
        let body = self.vars.expand(&self.body);
        self.argv
            .iter()
            .map(|a| self.vars.expand(a).replace("${title}", &title).replace("${body}", &body))
            .collect()
    }
}

/// Run one notification to completion, on the calling thread.
///
/// Called from a blocking thread, never from the daemon's.
///
/// **Every failure is a log line and nothing else.** There is no way to tell a
/// user that the thing which tells them things is broken, and killing anything
/// over it would be absurd -- the agent is still waiting whether or not
/// `notify-send` exists. All three stdio streams are captured so that a command
/// run from a daemon with `--log-stderr` cannot write onto the terminal a
/// client is drawing on.
pub fn run(job: &Job) {
    let argv = job.argv();
    let Some((program, args)) = argv.split_first() else {
        return;
    };
    match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => {
            tracing::debug!(program, "notified");
        }
        Ok(status) => {
            tracing::warn!(program, ?status, "the notification command failed");
        }
        Err(e) => {
            tracing::warn!(program, error = %e, "the notification command could not be run");
        }
    }
}

/// Milliseconds as a duration a person reads.
///
/// A copy of `artm::dash::human_ms`'s rule rather than a dependency on it: this
/// crate is the daemon and that one is the client, and artmd depending on the
/// client crate to format a string would invert the dependency for six lines.
/// The shapes agree because the rule is simple; if it grows, it belongs in
/// artm-core.
#[must_use]
pub fn human_ms(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{}.{}s", secs, (ms % 1000) / 100);
    }
    let (mins, secs) = (secs / 60, secs % 60);
    if mins < 60 {
        return format!("{mins}m{secs:02}s");
    }
    format!("{}h{:02}m", mins / 60, mins % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(argv: &[&str]) -> Job {
        Job {
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            vars: Vars {
                session: "work".to_owned(),
                pane: "pane:4".to_owned(),
                state: "awaiting_input".to_owned(),
                label: "fix-parser".to_owned(),
                duration: "2m10s".to_owned(),
                coalesced: 0,
            },
            title: "artm: ${session}/${pane} ${state}".to_owned(),
            body: "${label} (${duration})".to_owned(),
        }
    }

    /// The default command, expanded. This is the whole feature in one
    /// assertion: the schema has shipped this argv since before anything read
    /// it.
    #[test]
    fn the_default_argv_expands_to_the_notification_the_schema_promised() {
        let argv = job(&["notify-send", "-a", "artm", "${title}", "${body}"]).argv();
        assert_eq!(
            argv,
            vec![
                "notify-send",
                "-a",
                "artm",
                "artm: work/pane:4 awaiting_input",
                "fix-parser (2m10s)"
            ]
        );
    }

    /// `${title}` is itself a template, so a single substitution pass would
    /// leave a `${session}` from it unexpanded in the final argument.
    #[test]
    fn a_variable_inside_the_title_template_is_resolved_too() {
        let argv = job(&["say", "${title}"]).argv();
        assert_eq!(argv[1], "artm: work/pane:4 awaiting_input", "not a literal ${{session}}");
        assert!(!argv[1].contains("${"), "{argv:?}");
    }

    /// A variable artm does not know is left alone, so a typo is visible rather
    /// than silently empty.
    #[test]
    fn an_unknown_variable_survives_rather_than_vanishing() {
        let argv = job(&["say", "${titel}"]).argv();
        assert_eq!(argv[1], "${titel}");
    }

    /// What `coalesce` buys: the notification that *is* sent says there were
    /// others, rather than the others being lost.
    #[test]
    fn a_coalesced_count_rides_the_notification_that_is_sent() {
        let mut j = job(&["say", "${body}${coalesced}"]);
        j.vars.coalesced = 3;
        assert_eq!(j.argv()[1], "fix-parser (2m10s) (and 3 others)");
        j.vars.coalesced = 1;
        assert_eq!(j.argv()[1], "fix-parser (2m10s) (and 1 other)", "singular");
        j.vars.coalesced = 0;
        assert_eq!(j.argv()[1], "fix-parser (2m10s)", "and nothing at all for none");
    }

    /// An empty argv is the configured-off case and must not panic looking for
    /// a program to run.
    #[test]
    fn an_empty_command_runs_nothing() {
        let j = Job { argv: Vec::new(), ..job(&[]) };
        assert!(j.argv().is_empty());
        run(&j);
    }
}
