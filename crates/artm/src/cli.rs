//! The command surface.
//!
//! Two shapes of verb, and the split is the organising idea of this module:
//!
//! - **Local verbs** need no daemon. `artm config dump --origin`, `artm keys
//!   check`, `artm trust` and `artm version` are complete and work today. They
//!   are also the ones already assumed by code that exists: artm-config's
//!   untrusted-project warning names `artm trust`, and `Merged::dump` exists to
//!   be printed by `artm config dump --origin`. Both were tested and
//!   unreachable by a user until now.
//! - **Daemon verbs** need a socket. Every one of them is implemented as a pure
//!   [`request`] — the `ClientMsg` it sends — plus a renderer for the
//!   reply. That split is not for tidiness: it is what makes the whole daemon
//!   half testable against [`crate::transport::loopback`], and it is what
//!   [`run_remote`] joins to a real socket. There is a daemon now, so the step
//!   that used to be missing — the `connect` — is the first line of that
//!   function, and `crates/artmd/tests/socket.rs` drives these verbs against
//!   `artmd` for real.
//!
//! What is deliberately absent, and why, because the SPEC used to promise both:
//!
//! - **`artm harness lint`** is gone. It replayed a transcript through a
//!   harness's classification rules. The pivot deleted classification: artm
//!   dispatches the command, so there are no rules to lint.
//! - **`artm mcp-shim`** is gone. It was the stdio relay for pooled MCP
//!   servers brokered by artm-agent, and artm-agent was dissolved. If artm
//!   grows MCP again it will be a different shape, and a verb kept warm for a
//!   subsystem that does not exist is worse than no verb.

use artm_core::{Error, Result, Size};
use artm_proto::{ClientMsg, DaemonMsg, SessionSummary};
use clap::{Args, Parser, Subcommand};

use crate::out::Output;

/// artm — the client.
#[derive(Debug, Parser)]
#[command(name = "artm", version, about = "Attach to agent runs and the shells they work in")]
pub struct Cli {
    /// The session to act on, where a verb takes one implicitly.
    #[arg(long, global = true)]
    pub session: Option<String>,

    /// Write logs here instead of discarding them.
    ///
    /// Never to the terminal: a client in raw mode that writes a log line onto
    /// the composed screen has corrupted its own front buffer, and the
    /// compositor has no way to know.
    #[arg(long, global = true, value_name = "PATH")]
    pub log_file: Option<std::path::PathBuf>,

    /// `None` when no verb was given, which is the common case for a
    /// multiplexer: see [`Cli::verb`].
    #[command(subcommand)]
    pub command: Option<Verb>,
}

/// What `artm` does when it is given no verb at all.
///
/// Attaching, because that is what every multiplexer does when you type its
/// name: `tmux`, `zellij` and `screen` all open a session rather than printing
/// usage. artm printed usage, which made the first thing a new user typed the
/// one thing it refused to do.
///
/// A `static` rather than a value built per call so [`Cli::verb`] can hand out
/// a reference to it, which keeps every caller taking `&Verb` unchanged.
static DEFAULT_VERB: Verb = Verb::Attach { target: None, passthrough: false };

impl Cli {
    /// The verb to run: what was typed, or the default verb, `attach`.
    #[must_use]
    pub fn verb(&self) -> &Verb {
        self.command.as_ref().unwrap_or(&DEFAULT_VERB)
    }
}

#[derive(Debug, Subcommand)]
pub enum Verb {
    /// Attach to a session's panes: the spaces, the agents, the shell and the
    /// agent that is waiting on you.
    Attach {
        /// The session name. With none, the most recently active one.
        target: Option<String>,
        /// Also receive raw PTY bytes, for diagnosing artm's own emulator.
        #[arg(long)]
        passthrough: bool,
    },
    /// List sessions, their panes and their run states. Needs no terminal.
    Ls(LsArgs),
    /// Create a session.
    New(NewArgs),
    /// Kill a session, leaving the daemon running.
    Kill {
        /// The session to kill.
        target: String,
    },
    /// Stop the daemon and every session in it.
    KillServer,
    /// Deprecated: `artm agent spawn <harness>` starts an agent.
    ///
    /// Kept so the muscle memory gets an answer rather than "unrecognized
    /// subcommand": the daemon refuses the request with a sentence naming the
    /// verb that works and where the harness comes from. No daemon runs a turn
    /// loop of its own any more — an agent is a process with its own worktree,
    /// its own sandbox and its own chat.
    Run(RunArgs),
    /// Watch run states. No terminal content is requested, which is what makes
    /// it cheap enough to leave open.
    Dash,
    /// Block until a run reaches a state, for scripting.
    Wait(WaitArgs),
    /// Approve a project configuration.
    Trust {
        /// The project's `.artm/config.toml`, or the project root.
        path: std::path::PathBuf,
        /// Also allow this layer's `exec` keys. A separate grant on purpose:
        /// trusting a file's settings is not trusting it to run commands.
        #[arg(long)]
        allow_exec: bool,
    },
    /// Agents: what they are doing, and starting one.
    #[command(subcommand)]
    Agent(AgentVerb),
    /// Worktrees: what artm made, and removing one.
    #[command(subcommand)]
    Worktree(WorktreeVerb),
    /// The model provider: what a run would use, and whether it works.
    #[command(subcommand)]
    Provider(ProviderVerb),
    /// Configuration, merged.
    #[command(subcommand)]
    Config(ConfigVerb),
    /// The keymap.
    #[command(subcommand)]
    Keys(KeysVerb),
}

#[derive(Debug, Args)]
pub struct LsArgs {
    /// Show resident grid and scrollback bytes per session.
    #[arg(long)]
    pub mem: bool,
}

#[derive(Debug, Args)]
pub struct NewArgs {
    /// The session name. With none, the daemon names it from its template.
    pub name: Option<String>,
    /// Where the session's panes start.
    #[arg(long)]
    pub cwd: Option<std::path::PathBuf>,
    /// Create a worktree for this branch and run the session in it.
    #[arg(long)]
    pub branch: Option<String>,
    /// The ref the worktree branches from.
    #[arg(long, requires = "branch")]
    pub from_ref: Option<String>,
    /// The size to create the session at, when there is no terminal to ask.
    #[arg(long, value_parser = parse_size, default_value = "80x24")]
    pub size: Size,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// What the run is for.
    ///
    /// Positional and required, where it used to be `--prompt` beside a
    /// positional harness name. `ClientMsg::SpawnRun` makes the prompt a
    /// `String` rather than an `Option<String>` on the grounds that artm has to
    /// send the model something and a run with no objective is not a run, so an
    /// optional flag here could only have become an empty prompt or a late
    /// error. The harness it used to sit beside is gone: artm is the harness.
    pub prompt: String,
    /// A label, so `artm ls` and the roster show something you chose.
    #[arg(long)]
    pub label: Option<String>,
}

#[derive(Debug, Args)]
pub struct WaitArgs {
    /// The run's label.
    #[arg(long)]
    pub label: Option<String>,
    /// The state to wait for.
    #[arg(long, value_parser = parse_state)]
    pub state: Option<artm_core::TaskState>,
    /// Give up after this many milliseconds. The client then exits 124, as
    /// `timeout(1)` does, so a script can tell a timeout from a failure.
    #[arg(long)]
    pub timeout_ms: Option<u64>,
}

/// What a harness does with `artm agent`.
///
/// Two audiences, deliberately in one place. `report` and its three shorthands
/// are run **by a harness, inside its own pane**: they are how a program says
/// what it is doing, and they need no terminal, no attachment and no session
/// name — only `$ARTM_AGENT`, which the daemon exported into that pane. `spawn`
/// and `ls` are for a person or a script.
#[derive(Debug, Subcommand)]
pub enum AgentVerb {
    /// Report what this agent is doing. Run from inside the agent's pane.
    Report(ReportArgs),
    /// `report awaiting_input`: this agent needs a person.
    Waiting(NoteArgs),
    /// `report working`: this agent is busy.
    Working(NoteArgs),
    /// `report finished`: this agent is done, and answerable.
    Done(NoteArgs),
    /// Stop speaking for this agent, without saying anything about it.
    ///
    /// Distinct from falling silent, which is what a reporter that crashed
    /// also looks like. A release hands the run back to whatever artm itself
    /// knows — nothing, while the pane's child is alive — rather than leaving
    /// the last thing this reporter said standing as the current truth.
    Release(ReleaseArgs),
    /// Start a configured harness in a pane of its own, in the background.
    Spawn(SpawnArgs),
    /// Every agent this daemon knows of, in every session.
    Ls,
}

/// Worktrees, as something to look at and something to remove.
///
/// There is no `add`: a worktree is made for an agent, by `artm agent spawn` or
/// by the agent itself, and a verb that made one with nothing to work in it
/// would be `git worktree add` with extra steps. There is no `prune` either —
/// automatic removal is a thing artm deliberately does not do, and `rm` is
/// explicit for the reason the daemon's SPEC gives.
#[derive(Debug, Subcommand)]
pub enum WorktreeVerb {
    /// Every worktree this daemon made.
    Ls,
    /// Remove one, if every rail agrees. Refusals name every reason.
    Rm(WorktreeRmArgs),
}

#[derive(Debug, Args)]
pub struct WorktreeRmArgs {
    /// The id `artm worktree ls` printed.
    #[arg(value_parser = parse_worktree_id)]
    pub worktree: artm_core::WorktreeId,
    /// Remove one artm did not create. The safety rails still apply.
    #[arg(long)]
    pub include_adopted: bool,
}

/// Parse a worktree id as `artm worktree ls` prints it: `wt:3`, or just `3`.
///
/// **Why this lives here and not in `artm-core`.** An id is a slot *and a
/// generation*, and `Display` deliberately hides the generation — only one
/// generation of a slot is ever live, so printing it would be noise. That makes
/// the printed form lossy, and a general `FromStr` on the id types would be a
/// function that silently invents a generation for ids whose generations are
/// real: a `PaneId` comes from a slot map that reuses slots, and `pane:3` is
/// three different panes over a session's life.
///
/// A `WorktreeId` is the case where it is sound, because the daemon's
/// `WorktreeTable` mints every one at generation 1 and never reuses a slot —
/// the same property `RunTable` has, and for the same reason: these ids are
/// persisted and a user may be holding one. So the arithmetic is correct *here*
/// and would be wrong in general, which is exactly the kind of thing that
/// belongs at one call site with the argument written down.
fn parse_worktree_id(s: &str) -> std::result::Result<artm_core::WorktreeId, String> {
    let digits = s.strip_prefix("wt:").unwrap_or(s);
    let slot: u32 = digits.parse().map_err(|_| {
        format!(
            "{s:?} is not a worktree id. `artm worktree ls` prints them as `wt:3`, and `3` is \
             accepted too."
        )
    })?;
    Ok(<artm_core::WorktreeId as artm_core::Key>::from_parts(slot, 1))
}

#[derive(Debug, Args)]
pub struct ReportArgs {
    /// The state: `working`, `awaiting_input`, `finished`, `failed`, `idle`,
    /// `stalled`, `killed`, `starting`.
    #[arg(value_parser = parse_state)]
    pub state: artm_core::TaskState,
    #[command(flatten)]
    pub note: NoteArgs,
}

#[derive(Debug, Args, Default)]
pub struct NoteArgs {
    /// What the agent is waiting on or just did. Shown, never parsed.
    #[arg(long)]
    pub note: Option<String>,
    /// A name for this agent, if nobody gave it one.
    #[arg(long)]
    pub label: Option<String>,
    /// This state was **inferred** rather than told — a shim reading its CLI's
    /// output, not a harness reading its own mind.
    ///
    /// It arrives as `Confidence::Medium` and is drawn as a maybe, which is the
    /// whole point: artm would rather show you an honest maybe than a
    /// confident guess.
    #[arg(long)]
    pub derived: bool,
    /// The `[[harness]]` entry this reporter believes it is speaking for.
    ///
    /// artm started the agent, so it already knows; naming it is how a
    /// reporter finds out it is pointed at the wrong pane. A claim that
    /// contradicts what the daemon launched is refused with both named.
    #[arg(long)]
    pub harness: Option<String>,
    /// The pid of the **agent**, which is not this process.
    ///
    /// Never filled in from `getpid`: whatever runs `artm agent report` is a
    /// child of the agent, so reporting its own pid would make every report
    /// contradict the pane. A shim that knows the agent's pid passes it and
    /// gets the same check the harness name gets.
    #[arg(long)]
    pub pid: Option<u32>,
    #[command(flatten)]
    pub source: SourceArgs,
}

/// Who is speaking, and where in its order this report falls.
///
/// Flattened into both a report and a release, because a release is subject to
/// the same ordering: a replayed release would hand a run back to the daemon
/// after the reporter had resumed speaking.
#[derive(Debug, Args, Default)]
pub struct SourceArgs {
    /// A name for this reporter, so that two of them cannot silence each other.
    ///
    /// The sequence window is per-source. Two shims sharing a source share a
    /// window, which is safe while both let artm mint the sequence from the
    /// clock and is exactly the race that `--seq` opens — which is why `--seq`
    /// requires this.
    #[arg(long)]
    pub source: Option<String>,
    /// This report's place in `--source`'s own order.
    ///
    /// For a reporter that keeps a counter. The default is milliseconds since
    /// the epoch, because `artm agent report` is a fresh process every time
    /// and a clock is the one counter every process reads the same way.
    #[arg(long, requires = "source")]
    pub seq: Option<u64>,
}

/// What `artm agent release` takes: only who is leaving.
#[derive(Debug, Args, Default)]
pub struct ReleaseArgs {
    #[command(flatten)]
    pub source: SourceArgs,
}

#[derive(Debug, Args)]
pub struct SpawnArgs {
    /// A `[[harness]]` entry's name.
    pub harness: String,
    /// A label, so the tree and `artm ls` show something you chose.
    #[arg(long)]
    pub label: Option<String>,
    /// Work on this branch, in a worktree of its own, whatever the harness's
    /// own default is.
    #[arg(long)]
    pub branch: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum ProviderVerb {
    /// Report the provider a run would use, and whether this daemon can reach
    /// it.
    ///
    /// Answered by the **daemon**, because every part of the answer is a fact
    /// about the daemon's process: a credential is resolved in its
    /// environment, and whether runs are enabled at all is its own startup
    /// flag. A client that checked its own environment would be answering a
    /// question nobody asked.
    Check {
        /// Also make one request to the provider.
        ///
        /// A token count rather than a turn: free, unmetered, not streamed, and
        /// it validates the three things a run needs — the endpoint resolves,
        /// the credential authenticates, the model id exists for this
        /// organisation. It does reach the network, which is why it is asked
        /// for rather than assumed.
        #[arg(long)]
        probe: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigVerb {
    /// Print every merged value.
    Dump {
        /// Name the file and layer behind every value.
        #[arg(long)]
        origin: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum KeysVerb {
    /// Report ambiguous chords and keys that will not reach the pane.
    Check,
    /// List every binding.
    List,
}

fn parse_size(s: &str) -> std::result::Result<Size, String> {
    let (cols, rows) = s.split_once(['x', 'X']).ok_or("expected COLSxROWS, e.g. 120x40")?;
    let cols: u16 = cols.parse().map_err(|_| format!("{cols:?} is not a column count"))?;
    let rows: u16 = rows.parse().map_err(|_| format!("{rows:?} is not a row count"))?;
    if cols == 0 || rows == 0 {
        return Err("a size must have at least one row and column".to_owned());
    }
    Ok(Size::new(cols, rows))
}

fn parse_state(s: &str) -> std::result::Result<artm_core::TaskState, String> {
    s.parse().map_err(|_| format!("{s:?} is not a run state"))
}

/// Whether a verb needs a connection to a daemon.
///
/// Public because it is the honest answer to "what works today": everything
/// where this is false.
#[must_use]
pub const fn needs_daemon(verb: &Verb) -> bool {
    match verb {
        Verb::Attach { .. }
        | Verb::Ls(_)
        | Verb::New(_)
        | Verb::Kill { .. }
        | Verb::KillServer
        | Verb::Run(_)
        | Verb::Dash
        | Verb::Wait(_)
        | Verb::Agent(_)
        | Verb::Worktree(_)
        | Verb::Provider(_) => true,
        Verb::Trust { .. } | Verb::Config(_) | Verb::Keys(_) => false,
    }
}

/// Whether a verb needs a terminal.
///
/// Only `attach` does. Everything else must work without one, which is what
/// makes artm scriptable, and `artm ls` is the verb the tty check's error
/// message points at for that reason.
#[must_use]
pub const fn needs_tty(verb: &Verb) -> bool {
    matches!(verb, Verb::Attach { .. })
}

/// The one request a verb sends, before any reply is read.
///
/// A pure function of the parsed arguments: no I/O, no daemon, no clock. That
/// is what lets every verb's wire shape be asserted in a unit test, and what
/// will let a daemon-side test assert the same thing from the other end.
///
/// `None` for a local verb, and for `attach`, whose request depends on the
/// terminal's measured capabilities rather than on arguments.
#[must_use]
pub fn request(verb: &Verb, session: Option<artm_core::SessionId>) -> Option<ClientMsg> {
    match verb {
        Verb::Ls(_) => Some(ClientMsg::ListSessions),
        Verb::New(a) => Some(ClientMsg::CreateSession {
            name: a.name.clone(),
            cwd: a.cwd.as_ref().map(|p| p.display().to_string()),
            size: a.size,
            branch: a.branch.clone(),
            from_ref: a.from_ref.clone(),
        }),
        Verb::Kill { .. } => session.map(|s| ClientMsg::KillSession { session: s }),
        Verb::KillServer => Some(ClientMsg::KillServer),
        Verb::Dash => Some(ClientMsg::Subscribe(artm_proto::Subscription::default())),
        Verb::Wait(a) => Some(ClientMsg::Wait {
            run: None,
            label: a.label.clone(),
            state: a.state,
            timeout_ms: a.timeout_ms,
        }),
        Verb::Run(a) => session.map(|s| spawn_run(s, a)),
        Verb::Provider(ProviderVerb::Check { probe }) => {
            Some(ClientMsg::CheckProvider { probe: *probe })
        }
        Verb::Agent(AgentVerb::Ls) => Some(ClientMsg::ListAgents),
        Verb::Agent(AgentVerb::Spawn(a)) => session.map(|s| ClientMsg::SpawnHarness {
            session: s,
            harness: a.harness.clone(),
            label: a.label.clone(),
            branch: a.branch.clone(),
        }),
        // The report's own request is built where the token is read, because
        // the token comes from the environment rather than from the arguments
        // and this function is a pure function of the arguments.
        Verb::Agent(_) => None,
        Verb::Worktree(WorktreeVerb::Ls) => Some(ClientMsg::ListWorktrees),
        Verb::Worktree(WorktreeVerb::Rm(a)) => Some(ClientMsg::RemoveWorktree {
            worktree: a.worktree,
            include_adopted: a.include_adopted,
        }),
        Verb::Attach { .. } | Verb::Trust { .. } | Verb::Config(_) | Verb::Keys(_) => None,
    }
}

/// `SpawnRun`, built behind a named boundary.
///
/// This function was written with a comment saying that Group G was pruning
/// artm-proto's run-spawning messages, that this was the only place in the
/// crate constructing one, and that it would be the whole surface to reconcile
/// when the pruning landed. The pruning landed in `c9be930` and the prediction
/// held: `harness` and `extra_args` are gone from the wire, `prompt` is
/// required, and this is where that was absorbed.
///
/// Nothing in the crate constructs a `RunControl` at all — there is no `artm
/// interrupt` or `artm kill-run` verb yet.
fn spawn_run(session: artm_core::SessionId, a: &RunArgs) -> ClientMsg {
    ClientMsg::SpawnRun { session, pane: None, label: a.label.clone(), prompt: a.prompt.clone() }
}

/// Render a `SessionList` reply the way `artm ls` prints it.
///
/// Tab-separated with a header, because the thing a user does with `artm ls` is
/// pipe it at `awk`. A box-drawn table would be prettier and worse.
pub fn render_sessions(out: &mut Output, sessions: &[SessionSummary], mem: bool) -> Result<()> {
    if sessions.is_empty() {
        return out.line("no sessions");
    }
    let mut header = String::from("NAME\tPANES\tWINDOWS\tATTACHED\tSTATES");
    if mem {
        header.push_str("\tMEMORY");
    }
    out.line(&header)?;
    for s in sessions {
        let states = if s.run_states.is_empty() {
            "-".to_owned()
        } else {
            s.run_states
                .iter()
                .map(|(state, n)| format!("{}{n}", state.glyph()))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut line = format!("{}\t{}\t{}\t{}\t{states}", s.name, s.panes, s.windows, s.attached);
        if mem {
            line.push_str(&format!("\t{}", human_bytes(s.memory_bytes)));
        }
        out.line(&line)?;
    }
    Ok(())
}

/// Bytes, floored to a whole unit, for a column a human reads.
///
/// Floored rather than rounded, so the column never reports more memory than a
/// session is using. The unit list runs all the way to exbibytes, which no
/// session will ever reach but `u64::MAX` can express: stopping at tebibytes
/// made the widest output `16777215TiB`, three characters past the width this
/// is supposed to guarantee.
#[must_use]
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = n;
    let mut unit = 0;
    while value >= 1024 && unit + 1 < UNITS.len() {
        value /= 1024;
        unit += 1;
    }
    format!("{value}{}", UNITS[unit])
}

/// Render whatever a daemon verb's reply turned out to be.
///
/// An unexpected message is an error naming what arrived rather than something
/// printed hopefully, because a client that prints a `Pong` where a session
/// list belongs has a protocol bug it is hiding.
pub fn render_reply(out: &mut Output, verb: &Verb, reply: &DaemonMsg) -> Result<()> {
    match (verb, reply) {
        (Verb::Ls(a), DaemonMsg::SessionList(list)) => render_sessions(out, list, a.mem),
        (Verb::New(_), DaemonMsg::Attached { session, .. }) => {
            out.line(&format!("created {}", session.summary.name))
        }
        (Verb::Kill { target }, DaemonMsg::Detached) => out.line(&format!("killed {target}")),
        (Verb::KillServer, DaemonMsg::Detached) => out.line("the daemon is stopping"),
        (Verb::Wait(_), DaemonMsg::WaitResult { run, state, code, timed_out }) => {
            let suffix = match code {
                Some(c) => format!(" ({c})"),
                None => String::new(),
            };
            out.line(&format!(
                "{run} {}{suffix}{}",
                state.as_str(),
                if *timed_out { " [timed out]" } else { "" }
            ))
        }
        (Verb::Provider(ProviderVerb::Check { probe }), DaemonMsg::ProviderStatus(status)) => {
            render_provider(out, status, *probe)
        }
        (Verb::Agent(_), DaemonMsg::AgentList(agents)) => render_agents(out, agents),
        (Verb::Worktree(_), DaemonMsg::WorktreeList { worktrees, removal }) => {
            render_worktrees(out, worktrees, removal.as_ref())
        }
        (_, DaemonMsg::Error { code, text }) => {
            Err(Error::Unsupported(format!("the daemon refused: {text} ({code:?})")))
        }
        (_, other) => Err(Error::protocol(format!(
            "the daemon answered with {} where this command expected something else",
            daemon_variant(other)
        ))),
    }
}

/// Print a worktree listing, and what a removal did.
///
/// Columns in the order somebody reads them: the id, because that is what `rm`
/// takes; whether artm made it, because that decides whether artm may remove
/// it; who is working in it, because that is the usual reason a removal is
/// refused; the branch; and the path last, since it is the longest and the
/// least surprising.
///
/// A refusal prints **every** reason, one per line. That is the whole point of
/// the rails returning a list: a user who fixes the first of three reasons and
/// tries again has been sent round the loop twice for nothing.
fn render_worktrees(
    out: &mut Output,
    worktrees: &[artm_proto::WorktreeSummary],
    removal: Option<&artm_proto::RemovalResult>,
) -> Result<()> {
    if let Some(r) = removal {
        if r.refusals.is_empty() {
            out.line(&format!("{} removed", r.worktree))?;
        } else {
            out.line(&format!("{} NOT removed, because:", r.worktree))?;
            for reason in &r.refusals {
                out.line(&format!("\t{reason}"))?;
            }
        }
    }
    if worktrees.is_empty() {
        return out.line("no worktrees");
    }
    for w in worktrees {
        let origin = if w.created_by_artm { "artm" } else { "adopted" };
        let used = match w.in_use_by {
            0 => "idle".to_owned(),
            1 => "1 session".to_owned(),
            n => format!("{n} sessions"),
        };
        out.line(&format!(
            "{} {} {} {} {}",
            w.id,
            origin,
            used,
            w.branch.as_deref().unwrap_or("(detached)"),
            w.path
        ))?;
    }
    Ok(())
}

/// Print a provider status the way `artm provider check` reports it.
///
/// Two columns, label and value, because the thing somebody does with this
/// output is read it once and then `grep` it in a bug report. The credential is
/// described and never printed: its source, and the form and length of what
/// that source returned.
///
/// The order is deliberate. Everything above the credential is what artm would
/// *do*; the credential line is the one that is usually wrong; and the probe,
/// when there is one, is the only line that is evidence rather than
/// configuration.
pub fn render_provider(
    out: &mut Output,
    status: &artm_proto::ProviderStatus,
    asked_to_probe: bool,
) -> Result<()> {
    out.line(&format!("kind\t{}", status.kind))?;
    out.line(&format!("model\t{}", status.model))?;
    out.line(&format!("effort\t{}", status.effort))?;
    out.line(&format!("endpoint\t{}", status.endpoint))?;
    out.line(&format!("credential\t{}", status.credential_source))?;
    match (&status.credential, &status.credential_error) {
        (Some(d), _) => out.line(&format!("\tresolved to {d}"))?,
        (None, Some(e)) => out.line(&format!("\tDID NOT RESOLVE: {e}"))?,
        (None, None) => out.line("\tDID NOT RESOLVE, and the daemon said why not")?,
    }
    if !status.provider_reachable {
        out.line("provider\tunreachable from this daemon; a probe will not be attempted")?;
    }
    match &status.probe {
        // "Not requested" and "requested and not attempted" are different
        // things, and only the caller knows which happened: the daemon declines
        // a probe it has no credential for, and sends the same `None` either
        // way. Printing "not requested" for a `--probe` that was requested
        // would be the one lie in this output.
        None if asked_to_probe => out.line(
            "probe\tnot attempted: there is no credential to authenticate with, so the \
             request would be one guaranteed 401",
        )?,
        None => out.line("probe\tnot requested (`--probe` makes one free request)")?,
        Some(p) => {
            out.line(&format!(
                "probe\t{} ({} ms)",
                if p.verdict.is_proven() { "ok" } else { "NOT proven" },
                p.latency_ms
            ))?;
            out.line(&format!("\t{}", p.detail))?;
        }
    }
    Ok(())
}

/// Every agent, one line each: where it is, what is running it, what it is
/// doing.
///
/// The state carries its qualifier — `~` for second-hand, `?` for inconsistent
/// — because this is the same fact the tree draws and the rule is the same
/// here: an uncertain state must never read like a certain one, whatever the
/// medium.
fn render_agents(out: &mut Output, agents: &[artm_proto::AgentSummary]) -> Result<()> {
    if agents.is_empty() {
        return out.line("no agents");
    }
    for a in agents {
        let glyph = crate::status::StateGlyph::of(a.state, a.confidence);
        // "-" rather than a guess: an agent artm did not start has no name to
        // print, and the pane's title would be whatever its program last set.
        let host = a.harness.clone().unwrap_or_else(|| "-".to_owned());
        out.line(&format!(
            "{} {} {} {} {} {}",
            a.run,
            glyph.render(),
            a.state.as_str(),
            host,
            a.label.as_deref().unwrap_or("-"),
            a.session
        ))?;
    }
    Ok(())
}

/// A daemon message's name, without putting a pane's contents in an error.
///
/// Public because the attach loop needs it for the same reason this module
/// does: a client that cannot name what arrived reports "something else".
#[must_use]
pub fn daemon_variant(m: &DaemonMsg) -> &'static str {
    match m {
        DaemonMsg::HelloOk { .. } => "HelloOk",
        DaemonMsg::HelloErr { .. } => "HelloErr",
        DaemonMsg::Pong { .. } => "Pong",
        DaemonMsg::SessionList(_) => "SessionList",
        DaemonMsg::Attached { .. } => "Attached",
        DaemonMsg::Detached => "Detached",
        DaemonMsg::FrameDelta { .. } => "FrameDelta",
        DaemonMsg::Snapshot { .. } => "Snapshot",
        DaemonMsg::Passthrough { .. } => "Passthrough",
        DaemonMsg::PaneTitle { .. } => "PaneTitle",
        DaemonMsg::PaneBell { .. } => "PaneBell",
        DaemonMsg::PaneExit { .. } => "PaneExit",
        DaemonMsg::Events(_) => "Events",
        DaemonMsg::WaitResult { .. } => "WaitResult",
        DaemonMsg::ProviderStatus(_) => "ProviderStatus",
        DaemonMsg::Error { .. } => "Error",
        DaemonMsg::SessionPaths(_) => "SessionPaths",
        DaemonMsg::AgentList(_) => "AgentList",
        DaemonMsg::WorktreeList { .. } => "WorktreeList",
        DaemonMsg::WorktreeChanges(_) => "WorktreeChanges",
        DaemonMsg::DetachedBecause { .. } => "DetachedBecause",
    }
}

/// How long the client waits for a daemon that has accepted its connection.
///
/// A timeout and not a block: a daemon that accepts and then says nothing is a
/// bug, and a client that hangs on it is a bug the user has to diagnose with
/// `strace`. Ten seconds is far longer than any reply here takes.
///
/// It applies to a *reply*, which is the one thing `Subscribe` never gets, so
/// [`crate::dash`] clears it before the stream starts. Public for that reason
/// and no other.
pub const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a verb that makes the daemon reach the network may take.
///
/// `artm provider check --probe` has the daemon make one request, which
/// `artm_provider::probe::PROBE_TIMEOUT` already bounds at fifteen seconds. Ten
/// seconds here would therefore time out *before* the daemon gave up, and
/// report "the daemon said nothing" about a daemon that was about to answer.
/// The slack is for the round trip and the credential command.
pub const PROBE_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

/// How long this verb waits for its reply.
#[must_use]
pub const fn reply_timeout(verb: &Verb) -> std::time::Duration {
    match verb {
        Verb::Provider(ProviderVerb::Check { probe: true }) => PROBE_REPLY_TIMEOUT,
        _ => REPLY_TIMEOUT,
    }
}

/// Resolve a session *name* to the id the wire carries.
///
/// The CLI speaks names because a user does; every message that targets a
/// session carries a [`SessionId`](artm_core::SessionId), because a name can be
/// reused and an id cannot. This is the one place the two meet, and it costs
/// one `ListSessions` round trip.
///
/// `None` with no name given means "whatever the daemon thinks is current",
/// which `Attach` and `Ls` both accept.
pub fn resolve_session<D: crate::transport::Duplex>(
    client: &mut crate::Client<D>,
    name: Option<&str>,
) -> Result<Option<artm_core::SessionId>> {
    let Some(name) = name else { return Ok(None) };
    let DaemonMsg::SessionList(list) = client.exchange(&ClientMsg::ListSessions)? else {
        return Err(Error::protocol(
            "the daemon answered ListSessions with something else".to_owned(),
        ));
    };
    match list.iter().find(|s| s.name == name) {
        Some(s) => Ok(Some(s.id)),
        None => {
            let known: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
            Err(Error::NotFound(if known.is_empty() {
                format!("no session named {name:?}; this daemon has none")
            } else {
                format!("no session named {name:?}; this daemon has {}", known.join(", "))
            }))
        }
    }
}

/// Run a verb that needs the daemon.
///
/// Connect, handshake, one request, one reply, rendered. The verbs that need
/// more than one round trip are not here: `attach` owns a terminal and lives in
/// `main.rs`, and `dash` is a stream rather than a reply, served by
/// [`crate::dash::watch`].
///
/// `dash` is refused by name rather than left to fall through. Until v0.1.1 it
/// did fall through, and the failure was instructive: `request` happily built
/// its `Subscribe`, the daemon recorded the subscription and — correctly —
/// sent no reply, and this function blocked for [`REPLY_TIMEOUT`] before
/// reporting that the daemon had said nothing. Every part of that was working
/// as written, which is why the guard is explicit here instead of being a
/// comment about where `dash` is supposed to go.
pub fn run_remote(out: &mut Output, cli: &Cli, start: Option<DaemonStarter<'_>>) -> Result<()> {
    if matches!(cli.verb(), Verb::Dash) {
        return Err(Error::Unsupported(
            "`artm dash` is a stream, not a request and a reply; it is served by dash::watch"
                .to_owned(),
        ));
    }
    let paths = artm_config::Paths::from_env();
    // The socket is named for the *daemon*, which is `--session` on artmd and
    // defaults to the same constant on both sides.
    let socket_name = cli.session.clone().unwrap_or_else(|| artm_proto::DEFAULT_SESSION.to_owned());
    let stream = connect_for(&paths.runtime, &socket_name, cli.verb(), start)?;
    stream.set_read_timeout(Some(reply_timeout(cli.verb()))).map_err(Error::Io)?;
    let mut client = crate::Client::new(stream, artm_proto::AnyCodec::default());
    client.handshake(artm_proto::Features::client_default())?;

    // Which name identifies the session this verb acts on. `kill` names its
    // own target; everything else uses the global `--session`.
    //
    // `--session` does double duty — it names the socket *and* the session —
    // because the original design was one daemon per session. It no longer is:
    // one daemon serves many. Until the two are separate flags, a `--session`
    // that names a session the daemon does not have is an error rather than a
    // different socket, which is at least the failure a user can act on.
    let target = match cli.verb() {
        Verb::Kill { target } => Some(target.as_str()),
        // `--session` is resolved as a session *name* only for the verbs whose
        // request carries a session id. It names the socket as well, and
        // resolving it for everything was a trap: against `artmd --session
        // work`, `artm --session work new review` had to pass `--session work`
        // to find the socket and then failed with "no session named work" —
        // about the session it was being asked to create. The same went for
        // `ls`, `dash`, `kill-server` and `provider check`, none of which name
        // a session at all, which made a daemon on a non-default socket
        // unusable from the moment it started.
        v if needs_session(v) => cli.session.as_deref(),
        _ => None,
    };
    let session = match target {
        Some(name) => resolve_session(&mut client, Some(name))?,
        // A verb that must name a session and was given no name gets the
        // daemon's most recently active one, which is the same rule the
        // daemon's own `Attach` uses when a client names nothing.
        None if needs_session(cli.verb()) => most_recent_session(&mut client)?,
        None => None,
    };

    let msg = match request(cli.verb(), session) {
        Some(msg) => msg,
        // The one request this function builds itself, because its content
        // comes from the environment rather than from the arguments: the token
        // the daemon exported into the pane the reporter is running in.
        None if matches!(cli.verb(), Verb::Agent(_)) => agent_report_request(
            cli.verb(),
            std::env::var(artm_proto::AGENT_ENV).ok(),
            client.negotiated().is_some_and(|n| n.allows(artm_proto::Features::REPORT_RULES)),
            epoch_ms(),
        )?,
        None => {
            return Err(Error::Unsupported(format!(
                "`{}` is not a single request-and-reply verb",
                verb_name(cli.verb())
            )));
        }
    };
    let reply = client.exchange(&msg)?;
    render_reply(out, cli.verb(), &reply)
}

/// The request a report verb sends: `CheckedAgentReport` where the daemon
/// checks it, and `ReportAgentState` where it would not.
///
/// The token is read from the environment, which is why this is not part of
/// [`request`]: that function is a pure function of the parsed arguments, and
/// keeping it so is what lets every other verb's wire shape be asserted without
/// a process around it.
///
/// The token is a parameter rather than something this function reads, for the
/// reason every seam in this crate exists: `std::env::set_var` is `unsafe` in
/// this edition and this workspace forbids `unsafe` outside artm-pty, so a
/// function that read the environment itself could not be tested at all —
/// only exercised through a process. `clock_ms` is a parameter for the same
/// reason, and because a default sequence number read from a clock inside this
/// function would be a test that cannot assert what it sent.
///
/// A missing variable is the interesting failure, and it gets a sentence rather
/// than a shrug: the overwhelmingly likely cause is a harness being tested
/// outside artm, and the next thing the person needs to know is that artm only
/// exports it into panes of its own.
///
/// **`rules` decides which message, and the fallback is deliberate.** A daemon
/// that did not negotiate `REPORT_RULES` applies no sequence window, honours no
/// identity claim and knows no tier, so sending it the checked message would
/// fail at this client with nothing gained; a plain `artm agent waiting` falls
/// back to the message such a daemon does serve, and keeps working. What does
/// **not** fall back is a report that asked for a rule by name — a `--source`,
/// a `--seq`, a claimed identity, or a release — because silently sending the
/// unchecked message would be artm agreeing to a defence it then does not
/// apply.
fn agent_report_request(
    verb: &Verb,
    token: Option<String>,
    rules: bool,
    clock_ms: u64,
) -> Result<ClientMsg> {
    let (state, note) = match verb {
        Verb::Agent(AgentVerb::Report(a)) => (Some(a.state), Some(&a.note)),
        Verb::Agent(AgentVerb::Waiting(n)) => (Some(artm_core::TaskState::AwaitingInput), Some(n)),
        Verb::Agent(AgentVerb::Working(n)) => (Some(artm_core::TaskState::Working), Some(n)),
        Verb::Agent(AgentVerb::Done(n)) => (Some(artm_core::TaskState::Finished), Some(n)),
        Verb::Agent(AgentVerb::Release(_)) => (None, None),
        other => {
            return Err(Error::Unsupported(format!(
                "`{}` does not report an agent state",
                verb_name(other)
            )));
        }
    };
    let source = match verb {
        Verb::Agent(AgentVerb::Release(a)) => &a.source,
        _ => &note.expect("every other report verb carries a note").source,
    };
    let Some(token) = token.filter(|t| !t.trim().is_empty()) else {
        return Err(Error::Unsupported(format!(
            "${} is unset, so there is no agent to report about: artm exports it into the panes \
             it spawns, and this process is not in one",
            artm_proto::AGENT_ENV
        )));
    };
    let claimed = note.map_or_else(artm_proto::ClaimedIdentity::default, |n| {
        artm_proto::ClaimedIdentity { harness: n.harness.clone(), pid: n.pid }
    });
    let asked_for_a_rule = source.source.is_some()
        || source.seq.is_some()
        || claimed != artm_proto::ClaimedIdentity::default()
        || state.is_none();
    if !rules {
        if asked_for_a_rule {
            return Err(Error::Unsupported(
                "this daemon did not negotiate REPORT_RULES, so it keeps no sequence window, \
                 checks no identity claim and serves no release: it would record this report as \
                 if none of that had been asked for"
                    .to_owned(),
            ));
        }
        let state = state.expect("a release always asks for a rule");
        let note = note.expect("a state always carries a note");
        return Ok(ClientMsg::ReportAgentState { token, report: report_of(state, note) });
    }
    Ok(ClientMsg::CheckedAgentReport {
        token,
        source: source.source.clone().unwrap_or_default(),
        // A clock, where the reporter kept no counter. It is monotonic across
        // processes, which an in-process counter is not — and a shim invoked
        // twice is two processes, which is the whole exposure.
        seq: source.seq.unwrap_or(clock_ms),
        identity: claimed,
        says: match (state, note) {
            (Some(state), Some(note)) => artm_proto::AgentClaim::State(report_of(state, note)),
            _ => artm_proto::AgentClaim::Release,
        },
    })
}

/// The four fields a report carries, whichever message carries them.
fn report_of(state: artm_core::TaskState, note: &NoteArgs) -> artm_proto::AgentReport {
    artm_proto::AgentReport {
        state,
        // The reporter's claim about its own knowledge, and the one thing
        // here artm must not improve on. See ADR-0036.
        confidence: if note.derived {
            artm_core::Confidence::Medium
        } else {
            artm_core::Confidence::Certain
        },
        note: note.note.clone(),
        label: note.label.clone(),
    }
}

/// Milliseconds since the epoch, for a reporter that keeps no counter.
///
/// A clock that went backwards costs this reporter its next few reports and
/// nothing else — the daemon drops them and says what it has — which is the
/// right trade against the alternative, which is no ordering at all.
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Whether this verb may start a daemon that is not running.
///
/// The two that bring something into existence: `attach`, which opens a view
/// and creates a session if there is none, and `new`, whose whole job is to
/// create one. Refusing either because no daemon is running is friction with
/// nothing on the other side of it — the user's answer would be to start the
/// daemon and type the same thing again.
///
/// Everything else reports on or acts upon what already exists, and when
/// nothing exists the honest answer is the error `transport::connect` already
/// writes. `ls` and `dash` starting a daemon in order to tell you it has no
/// sessions would be a surprise; `run` would start one and then have to say it
/// has no session to run in; and `kill-server` starting a daemon to kill it is
/// absurd on its face. `provider check` is the near miss — it asks the daemon
/// about configuration, and a daemon spawned to answer a question about a file
/// is a side effect nobody asked for.
#[must_use]
pub const fn may_autostart(verb: &Verb) -> bool {
    matches!(verb, Verb::Attach { .. } | Verb::New(_))
}

/// Starting the daemon, as something a caller hands in.
///
/// A function rather than a trait because there is one implementation and it is
/// four lines of `Command`; a seam this small does not need a name per
/// implementor. It takes the socket name, because that is the one thing the
/// caller of a verb knows and the spawner does not.
pub type DaemonStarter<'a> = &'a dyn Fn(&str) -> Result<()>;

/// Connect, starting the daemon first if this verb is allowed to.
///
/// `start` is injected because `tests/safety.rs` allows a process to be spawned
/// from exactly one file, `main.rs`, and this is not it. That is not a
/// workaround: the policy of *which verbs* may start a daemon belongs beside
/// the verbs, the act of forking belongs in the one file whose job is the
/// things that cannot be tested, and a seam between them is what lets a test
/// assert the policy without spawning anything.
///
/// Whether autostart is *configured* is the starter's own business, so that
/// `daemon.autostart = false` is answered in one place with one message.
pub fn connect_for(
    runtime: &std::path::Path,
    name: &str,
    verb: &Verb,
    start: Option<DaemonStarter<'_>>,
) -> Result<std::os::unix::net::UnixStream> {
    match crate::transport::connect(runtime, name) {
        Ok(stream) => Ok(stream),
        // Only a *missing* socket, and only for a verb that may. Any other
        // failure to connect — a socket that is there and refuses, a
        // permission error — is not something a second daemon would fix.
        Err(Error::NotFound(why)) => match (may_autostart(verb), start) {
            (true, Some(start)) => {
                start(name)?;
                crate::transport::connect(runtime, name)
            }
            _ => Err(Error::NotFound(why)),
        },
        Err(e) => Err(e),
    }
}

/// Whether this verb's request cannot be built without a session id.
///
/// `ls`, `new` and `wait` all carry what they need: a name, or a label. `run`
/// and `kill` address a session that already exists.
#[must_use]
pub const fn needs_session(verb: &Verb) -> bool {
    matches!(verb, Verb::Run(_) | Verb::Kill { .. } | Verb::Agent(AgentVerb::Spawn(_)))
}

/// The daemon's most recently active session.
pub fn most_recent_session<D: crate::transport::Duplex>(
    client: &mut crate::Client<D>,
) -> Result<Option<artm_core::SessionId>> {
    let DaemonMsg::SessionList(list) = client.exchange(&ClientMsg::ListSessions)? else {
        return Err(Error::protocol(
            "the daemon answered ListSessions with something else".to_owned(),
        ));
    };
    if list.is_empty() {
        return Err(Error::NotFound(
            "this daemon has no sessions; `artm new` makes one".to_owned(),
        ));
    }
    Ok(list.iter().max_by_key(|s| s.last_activity_ms).map(|s| s.id))
}

/// Run a verb that needs no daemon.
///
/// Returns [`Error::Unsupported`] naming the daemon for one that does, which is
/// the convention this workspace uses for a half-built path: the error says
/// what is missing rather than panicking or printing nothing.
pub fn run_local(out: &mut Output, cli: &Cli) -> Result<()> {
    match cli.verb() {
        Verb::Config(ConfigVerb::Dump { origin }) => {
            // The warnings went to stderr on the way in; this stream is the
            // configuration and nothing else.
            let loaded = load_config_announcing(out)?;
            if *origin {
                out.lines(loaded.merged.dump().iter().map(String::as_str))
            } else {
                for line in loaded.merged.dump() {
                    let value = line.split("  # from ").next().unwrap_or(&line);
                    out.line(value)?;
                }
                Ok(())
            }
        }
        Verb::Keys(KeysVerb::Check) => {
            let loaded = load_config_announcing(out)?;
            // The reserve list is supplied by the pane at run time, and there
            // is no pane here, so this checks the keymap against itself and
            // the always-passthrough list only. Said out loud rather than
            // implied, because a clean `artm keys check` must not be read as
            // "no key will ever be stolen from a pane".
            let problems = loaded.keymap.check(&std::collections::BTreeMap::new());
            if problems.is_empty() {
                return out.line("no problems (no pane attached, so no reserve list was checked)");
            }
            for p in &problems {
                out.line(&p.to_string())?;
            }
            Ok(())
        }
        Verb::Keys(KeysVerb::List) => {
            let loaded = load_config_announcing(out)?;
            let mut lines: Vec<String> = loaded
                .keymap
                .iter()
                // The `when` clause goes on the line, because a binding that
                // is live only somewhere is a different binding from one that
                // is live everywhere, and this listing is the answer to "what
                // is `d` bound to".
                .map(|(mode, chord, b)| {
                    use std::fmt::Write as _;
                    let mut line = format!("{}\t{chord}\t{}", mode.name(), b.action);
                    if let Some(when) = b.when.describe() {
                        let _ = write!(&mut line, "\t{when}");
                    }
                    line
                })
                .collect();
            lines.sort();
            out.lines(lines.iter().map(String::as_str))
        }
        Verb::Trust { path, allow_exec } => {
            let file = trust_target(path);
            let contents = std::fs::read(&file)?;
            let paths = artm_config::Paths::from_env();
            let mut store = artm_config::TrustStore::load(&paths.trust_file())?;
            store.approve(&file, &contents, *allow_exec, now_ms());
            store.save(&paths.trust_file())?;
            out.line(&format!(
                "trusted {}{}",
                file.display(),
                if *allow_exec { " (exec allowed)" } else { "" }
            ))
        }
        // Not reached through `main.rs`, which routes a daemon verb to
        // `run_remote`. Kept as the honest answer for a caller that reaches
        // here anyway, naming the function that does serve it.
        other => Err(Error::Unsupported(format!(
            "`{}` needs the daemon; it is served by run_remote, not locally",
            verb_name(other)
        ))),
    }
}

/// Resolve `artm trust <path>` to the file that is actually trusted.
fn trust_target(path: &std::path::Path) -> std::path::PathBuf {
    if path.is_dir() {
        artm_config::Paths::project_dir(path).join("config.toml")
    } else {
        path.to_owned()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Load configuration the way the client does: user layers, plus the project
/// overlay when the working directory is inside one.
pub fn load_config() -> Result<artm_config::Loaded> {
    let paths = artm_config::Paths::from_env();
    let mut loader = artm_config::Loader::new(paths).with_trust_store()?;
    if let Ok(cwd) = std::env::current_dir()
        && let Some(root) = workspace_root(&cwd)
    {
        loader = loader.with_workspace(root);
    }
    loader.load()
}

/// `Loaded::warnings` as the lines a terminal should see, one per warning.
///
/// Separate from the writing so the wording is testable without a descriptor,
/// which is the same split [`crate::out::Output::buffer`] exists for. Prefixed
/// with the program name because these appear on stderr, interleaved with
/// whatever else a shell is saying, and an unattributed sentence in that stream
/// is a sentence nobody can act on.
#[must_use]
pub fn warning_lines(loaded: &artm_config::Loaded) -> Vec<String> {
    loaded.warnings.iter().map(|w| format!("artm: warning: {w}")).collect()
}

/// [`load_config`], with the warnings said out loud on **stderr**.
///
/// What every local verb uses, so that a configuration artm is quietly
/// ignoring cannot stay quiet. Three things are being decided here:
///
/// - **Stderr, not stdout.** `artm config dump` used to print `# warning:`
///   lines into its own output, which put prose in the one stream a script
///   parses. Warnings are for the human; stdout stays the machine contract.
///   [`Output::warn`] is the channel, so this goes through the same owned,
///   close-on-exec descriptor everything else in the client writes to rather
///   than reaching for `std::io::stderr()` -- which `tests/safety.rs` forbids,
///   correctly, and which is how this function was first written.
/// - **Before the command's output**, because a user reading a dump needs to
///   know it describes a configuration with an ignored layer in it *before*
///   they read the values, not after.
/// - **Never fatal**, which is [`Output::warn`]'s own argument.
///
/// The attach path deliberately does not use this: it has a terminal to claim
/// and reports the same warnings through `Attachment`'s event log instead,
/// where they survive longer than the moment before the alternate screen opens.
pub fn load_config_announcing(out: &mut Output) -> Result<artm_config::Loaded> {
    let loaded = load_config()?;
    for line in warning_lines(&loaded) {
        out.warn(&line);
    }
    Ok(loaded)
}

/// The workspace a directory is inside, if any.
///
/// A `.artm` directory wins over a `.git` one, so a repository with no artm
/// configuration does not get a project layer it never asked for, while a
/// project that has one is found from any subdirectory. Walking up stops at the
/// filesystem root rather than at `$HOME`: a workspace above your home
/// directory is unusual but not wrong, and artm-config's trust store is what
/// decides whether the file it finds there is honoured.
#[must_use]
pub fn workspace_root(start: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut best: Option<std::path::PathBuf> = None;
    for dir in start.ancestors() {
        if dir.join(".artm").is_dir() {
            return Some(dir.to_owned());
        }
        if best.is_none() && dir.join(".git").exists() {
            best = Some(dir.to_owned());
        }
    }
    best
}

/// A verb's name, for an error message.
#[must_use]
pub const fn verb_name(verb: &Verb) -> &'static str {
    match verb {
        Verb::Attach { .. } => "artm attach",
        Verb::Ls(_) => "artm ls",
        Verb::New(_) => "artm new",
        Verb::Kill { .. } => "artm kill",
        Verb::KillServer => "artm kill-server",
        Verb::Agent(_) => "artm agent",
        Verb::Worktree(_) => "artm worktree",
        Verb::Provider(_) => "artm provider",
        Verb::Run(_) => "artm run",
        Verb::Dash => "artm dash",
        Verb::Wait(_) => "artm wait",
        Verb::Trust { .. } => "artm trust",
        Verb::Config(_) => "artm config",
        Verb::Keys(_) => "artm keys",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Client;
    use crate::transport::loopback;
    use artm_core::Key;
    use artm_proto::{Features, PaneSummary, SessionSnapshot};

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("artm").chain(args.iter().copied()))
            .unwrap_or_else(|e| panic!("`artm {}` should parse: {e}", args.join(" ")))
    }

    /// The verb `args` resolve to, which for an empty `args` is the default.
    fn verb(args: &[&str]) -> Verb {
        parse(args).command.unwrap_or(Verb::Attach { target: None, passthrough: false })
    }

    fn session_id() -> artm_core::SessionId {
        artm_core::SessionId::from_parts(0, 1)
    }

    /// The report verbs are the ones a *harness* runs, so what they need from
    /// their surroundings is the whole question: an environment variable, and
    /// nothing else — no terminal, no attachment, no session name.
    #[test]
    fn a_report_names_the_variable_it_needs_when_it_is_missing() {
        for missing in [None, Some(String::new()), Some("  ".to_owned())] {
            let err = agent_report_request(&verb(&["agent", "waiting"]), missing.clone(), true, 9)
                .expect_err("without a token there is no agent to report about: {missing:?}");
            let text = err.to_string();
            assert!(text.contains(artm_proto::AGENT_ENV), "{text}");
            assert!(text.contains("not in one"), "it must say why it is unset: {text}");
        }
    }

    /// The three shorthands are the three states a harness has to be able to
    /// say, and `--derived` is how a shim admits it inferred one.
    #[test]
    fn the_report_shorthands_send_the_states_they_name() {
        use artm_core::Confidence;
        let cases = [
            (vec!["agent", "waiting"], artm_core::TaskState::AwaitingInput, Confidence::Certain),
            (vec!["agent", "working"], artm_core::TaskState::Working, Confidence::Certain),
            (vec!["agent", "done"], artm_core::TaskState::Finished, Confidence::Certain),
            (
                vec!["agent", "waiting", "--derived"],
                artm_core::TaskState::AwaitingInput,
                Confidence::Medium,
            ),
        ];
        for (args, state, confidence) in cases {
            match agent_report_request(&verb(&args), Some("1.1".to_owned()), false, 9)
                .expect("a token was given")
            {
                ClientMsg::ReportAgentState { token, report } => {
                    assert_eq!(token, "1.1");
                    assert_eq!(report.state, state, "`artm {}`", args.join(" "));
                    assert_eq!(
                        report.confidence,
                        confidence,
                        "an inferred state must arrive as a maybe: `artm {}`",
                        args.join(" ")
                    );
                }
                other => panic!("{other:?}"),
            }
        }
    }

    /// Against a daemon that checks reports, every report carries a sequence
    /// number whether or not the reporter asked for one.
    ///
    /// If this regresses, replay protection becomes opt-in — and the reporter
    /// most exposed to replay is the shim that was written without ever having
    /// heard of it.
    #[test]
    fn a_report_mints_a_sequence_from_the_clock_when_the_reporter_keeps_none() {
        match agent_report_request(
            &verb(&["agent", "waiting"]),
            Some("1.1".to_owned()),
            true,
            1_765_000_000_000,
        )
        .expect("a token was given")
        {
            ClientMsg::CheckedAgentReport { seq, source, identity, says, .. } => {
                assert_eq!(seq, 1_765_000_000_000, "the clock is the default counter");
                assert_eq!(source, "", "and the shared clock window is the default source");
                assert_eq!(identity, artm_proto::ClaimedIdentity::default(), "nothing is claimed");
                assert!(matches!(says, artm_proto::AgentClaim::State(_)), "{says:?}");
            }
            other => panic!("{other:?}"),
        }
        match agent_report_request(
            &verb(&["agent", "working", "--source", "mine", "--seq", "7"]),
            Some("1.1".to_owned()),
            true,
            1_765_000_000_000,
        )
        .expect("a token was given")
        {
            ClientMsg::CheckedAgentReport { seq, source, .. } => {
                assert_eq!((seq, source.as_str()), (7, "mine"), "a reporter's own counter wins");
            }
            other => panic!("{other:?}"),
        }
    }

    /// A reporter that asked for a rule the daemon does not apply is told, and
    /// one that asked for nothing keeps working.
    ///
    /// If this regresses in one direction `artm agent waiting` stops working
    /// against an older daemon; in the other, artm quietly accepts a
    /// `--source` and a claimed identity from a daemon that will check neither.
    #[test]
    fn an_old_daemon_is_told_what_it_is_short_of_only_when_a_rule_was_asked_for() {
        let plain = agent_report_request(
            &verb(&["agent", "waiting"]),
            Some("1.1".to_owned()),
            false,
            1_765_000_000_000,
        )
        .expect("a plain report falls back rather than failing");
        assert!(matches!(plain, ClientMsg::ReportAgentState { .. }), "{plain:?}");

        for args in [
            vec!["agent", "waiting", "--source", "mine"],
            vec!["agent", "working", "--harness", "claude"],
            vec!["agent", "working", "--pid", "4242"],
            vec!["agent", "release"],
        ] {
            let err = agent_report_request(
                &verb(&args),
                Some("1.1".to_owned()),
                false,
                1_765_000_000_000,
            )
            .expect_err("a rule that cannot be applied must not be silently dropped");
            let text = err.to_string();
            assert!(text.contains("REPORT_RULES"), "`artm {}`: {text}", args.join(" "));
        }
    }

    /// A release says nothing about the agent, which is the whole point of
    /// having one.
    ///
    /// If this regresses and a release becomes a state, a reporter's departure
    /// is indistinguishable from its judgement.
    #[test]
    fn a_release_carries_no_state_and_names_only_its_source() {
        match agent_report_request(
            &verb(&["agent", "release", "--source", "mine"]),
            Some("1.1".to_owned()),
            true,
            1_765_000_000_000,
        )
        .expect("a token was given")
        {
            ClientMsg::CheckedAgentReport { source, says, identity, .. } => {
                assert_eq!(source, "mine");
                assert_eq!(says, artm_proto::AgentClaim::Release);
                assert_eq!(identity, artm_proto::ClaimedIdentity::default());
            }
            other => panic!("{other:?}"),
        }
    }

    /// `--seq` without `--source` is the one combination that reopens the race
    /// the window closes, so clap refuses it.
    ///
    /// If this regresses, two shims minting their own counters share the clock
    /// window and the slower one is dropped as a replay of the faster.
    #[test]
    fn a_reporter_minting_its_own_counter_must_name_itself() {
        assert!(
            Cli::try_parse_from(["artm", "agent", "working", "--seq", "7"]).is_err(),
            "--seq requires --source"
        );
        assert!(
            Cli::try_parse_from(["artm", "agent", "working", "--source", "mine", "--seq", "7"])
                .is_ok()
        );
    }

    #[test]
    fn spawning_a_harness_carries_the_session_the_name_and_the_branch() {
        let msg = request(
            &verb(&["agent", "spawn", "claude", "--branch", "fix/build", "--label", "review"]),
            Some(session_id()),
        )
        .expect("a spawn is a request");
        match msg {
            ClientMsg::SpawnHarness { session, harness, label, branch } => {
                assert_eq!(session, session_id());
                assert_eq!(harness, "claude");
                assert_eq!(label.as_deref(), Some("review"));
                assert_eq!(branch.as_deref(), Some("fix/build"));
            }
            other => panic!("{other:?}"),
        }
        assert!(
            needs_session(&verb(&["agent", "spawn", "claude"])),
            "a spawn names a session, so `--session` must be resolved for it"
        );
        assert!(
            !needs_session(&verb(&["agent", "waiting"])),
            "a report must work with no session named at all"
        );
    }

    /// The id round-trips through what `ls` printed, which is the only way a
    /// user gets one.
    #[test]
    fn a_worktree_is_removed_by_the_id_the_listing_printed() {
        let id = <artm_core::WorktreeId as artm_core::Key>::from_parts(3, 1);
        assert_eq!(format!("{id}"), "wt:3", "the printed form is what `rm` takes");

        for arg in ["wt:3", "3"] {
            match request(&verb(&["worktree", "rm", arg]), None).expect("a request") {
                ClientMsg::RemoveWorktree { worktree, include_adopted } => {
                    assert_eq!(worktree, id, "{arg} must name the worktree the listing showed");
                    assert!(!include_adopted, "removing somebody else's worktree is opt-in");
                }
                other => panic!("{other:?}"),
            }
        }
        match request(&verb(&["worktree", "rm", "wt:3", "--include-adopted"]), None) {
            Some(ClientMsg::RemoveWorktree { include_adopted, .. }) => assert!(include_adopted),
            other => panic!("{other:?}"),
        }
        assert!(
            !needs_session(&verb(&["worktree", "ls"])),
            "a worktree is not addressed through a session"
        );
    }

    /// A refusal prints every reason, because fixing one of three and trying
    /// again is the loop the rails' list exists to avoid.
    #[test]
    fn a_refused_removal_prints_every_reason_and_still_lists_what_is_left() {
        let id = <artm_core::WorktreeId as artm_core::Key>::from_parts(3, 1);
        let worktrees = vec![artm_proto::WorktreeSummary {
            id,
            path: "/wt/artm/fix".to_owned(),
            repo: "/src/artm".to_owned(),
            branch: Some("artm/fix".to_owned()),
            created_by_artm: true,
            in_use_by: 1,
        }];
        let removal = artm_proto::RemovalResult {
            worktree: id,
            refusals: vec![
                "the worktree has uncommitted changes".to_owned(),
                "1 session is working in it".to_owned(),
            ],
        };
        let (mut out, captured) = Output::buffer();
        render_worktrees(&mut out, &worktrees, Some(&removal)).expect("render");
        let text = captured.text();
        assert!(text.contains("NOT removed"), "{text}");
        assert!(text.contains("uncommitted"), "{text}");
        assert!(text.contains("1 session is working in it"), "every reason, not the first: {text}");
        assert!(text.contains("wt:3"), "and the listing still shows it: {text}");
        assert!(text.contains("1 session"), "{text}");
    }

    /// An uncertain state must not read like a certain one in a terminal
    /// either, which is the same rule the tree draws by.
    #[test]
    fn the_agent_listing_marks_a_second_hand_state() {
        let agent = artm_proto::AgentSummary {
            session: session_id(),
            pane: artm_core::PaneId::from_parts(0, 1),
            run: artm_core::RunId::from_parts(2, 1),
            label: Some("review".to_owned()),
            harness: Some("claude".to_owned()),
            state: artm_core::TaskState::AwaitingInput,
            confidence: artm_core::Confidence::Medium,
            exit_code: None,
            worktree: None,
        };
        let (mut out, captured) = Output::buffer();
        render_agents(&mut out, std::slice::from_ref(&agent)).expect("render");
        let text = captured.text();
        assert!(text.contains("review"), "{text}");
        assert!(text.contains("claude"), "the harness must be named: {text}");
        assert!(
            text.contains(crate::status::DERIVED),
            "a second-hand state must be marked: {text}"
        );

        let (mut out, captured) = Output::buffer();
        render_agents(
            &mut out,
            &[artm_proto::AgentSummary { confidence: artm_core::Confidence::Certain, ..agent }],
        )
        .expect("render");
        assert!(!captured.text().contains('~'), "and a certain one must not be");

        let (mut out, captured) = Output::buffer();
        render_agents(&mut out, &[]).expect("render");
        assert_eq!(captured.text().trim(), "no agents");
    }

    // ---- the surface parses ----

    #[test]
    fn the_command_surface_parses_every_verb_the_spec_promises() {
        for args in [
            vec!["attach"],
            vec!["attach", "review"],
            vec!["attach", "--passthrough"],
            vec!["ls"],
            vec!["ls", "--mem"],
            vec!["new"],
            vec!["new", "review"],
            vec!["new", "review", "--branch", "topic", "--from-ref", "main"],
            vec!["kill", "review"],
            vec!["kill-server"],
            vec!["run", "make it green"],
            vec!["run", "make it green", "--label", "fix-tests"],
            vec!["dash"],
            vec!["wait", "--label", "fix-tests", "--state", "awaiting_input"],
            vec!["trust", "."],
            vec!["trust", "--allow-exec", "."],
            vec!["config", "dump"],
            vec!["config", "dump", "--origin"],
            vec!["keys", "check"],
            vec!["keys", "list"],
            vec!["agent", "ls"],
            vec!["agent", "report", "awaiting_input"],
            vec!["agent", "report", "working", "--note", "building"],
            vec!["agent", "waiting"],
            vec!["agent", "waiting", "--derived", "--note", "a prompt appeared"],
            vec!["agent", "working"],
            vec!["agent", "done", "--label", "review"],
            vec!["agent", "spawn", "claude"],
            vec!["agent", "spawn", "claude", "--label", "review", "--branch", "fix/build"],
        ] {
            let _ = parse(&args);
        }
    }

    #[test]
    fn the_cli_definition_itself_is_internally_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    /// `--from-ref` without `--branch` would silently do nothing, so clap
    /// refuses it rather than accepting a flag with no effect.
    #[test]
    fn a_worktree_ref_without_a_branch_is_refused_at_parse_time() {
        assert!(Cli::try_parse_from(["artm", "new", "--from-ref", "main"]).is_err());
    }

    #[test]
    fn a_size_is_parsed_as_columns_by_rows_and_zero_is_refused() {
        assert_eq!(parse_size("120x40").unwrap(), Size::new(120, 40));
        assert_eq!(parse_size("80X24").unwrap(), Size::new(80, 24));
        assert!(parse_size("120").is_err());
        assert!(parse_size("0x40").is_err(), "a zero-width pane has nothing to render into");
        assert!(parse_size("ax40").is_err());
    }

    #[test]
    fn an_unknown_run_state_is_refused_rather_than_sent_to_the_daemon() {
        assert!(Cli::try_parse_from(["artm", "wait", "--state", "nonsense"]).is_err());
        assert_eq!(parse_state("awaiting_input").unwrap(), artm_core::TaskState::AwaitingInput);
    }

    // ---- which verbs need what ----

    /// The requirement that makes artm scriptable: only `attach` needs a
    /// terminal, and the refusal message points at the verb that does not.
    #[test]
    fn only_attach_needs_a_terminal() {
        for args in [
            vec!["ls"],
            vec!["new"],
            vec!["kill", "x"],
            vec!["kill-server"],
            vec!["run", "bash"],
            vec!["dash"],
            vec!["wait"],
            vec!["trust", "."],
            vec!["config", "dump"],
            vec!["keys", "check"],
        ] {
            assert!(!needs_tty(&verb(&args)), "`artm {}` must be scriptable", args.join(" "));
        }
        assert!(needs_tty(&verb(&["attach"])));
    }

    #[test]
    fn the_local_verbs_are_exactly_the_ones_that_work_without_a_daemon() {
        for args in [vec!["trust", "."], vec!["config", "dump"], vec!["keys", "check"]] {
            assert!(!needs_daemon(&verb(&args)), "{args:?}");
        }
        for args in [vec!["ls"], vec!["attach"], vec!["run", "bash"], vec!["dash"]] {
            assert!(needs_daemon(&verb(&args)), "{args:?}");
        }
    }

    // ---- the request each verb sends ----

    /// The property that makes `ls` and `dash` cheap: they ask for run state
    /// and no cell content at all.
    #[test]
    fn ls_sends_one_request_and_asks_for_no_terminal_content() {
        let msg = request(&verb(&["ls"]), None).unwrap();
        assert_eq!(msg, ClientMsg::ListSessions);
        assert_eq!(msg.required_feature(), None, "listing must not need a negotiated feature");
    }

    #[test]
    fn dash_subscribes_to_monitoring_topics_and_not_to_frames() {
        let msg = request(&verb(&["dash"]), None).unwrap();
        let ClientMsg::Subscribe(sub) = msg else { panic!("dash must subscribe") };
        assert!(
            !sub.topics.contains(artm_proto::TopicSet::FRAMES),
            "a dashboard must not pay for cell data"
        );
        assert!(sub.topics.contains(artm_proto::TopicSet::RUN));
        assert!(sub.coalesce_ms > 0, "a dashboard must not be woken sixty times a second");
    }

    #[test]
    fn new_carries_every_argument_it_was_given() {
        let cli = parse(&[
            "new",
            "review",
            "--cwd",
            "/tmp/x",
            "--branch",
            "topic",
            "--from-ref",
            "main",
            "--size",
            "100x30",
        ]);
        let ClientMsg::CreateSession { name, cwd, size, branch, from_ref } =
            request(cli.verb(), None).unwrap()
        else {
            panic!("new must create a session");
        };
        assert_eq!(name.as_deref(), Some("review"));
        assert_eq!(cwd.as_deref(), Some("/tmp/x"));
        assert_eq!(size, Size::new(100, 30));
        assert_eq!(branch.as_deref(), Some("topic"));
        assert_eq!(from_ref.as_deref(), Some("main"));
    }

    #[test]
    fn run_carries_the_prompt_and_the_label() {
        let cli = parse(&["run", "make it green", "--label", "fix-tests"]);
        let ClientMsg::SpawnRun { session, label, prompt, pane } =
            request(cli.verb(), Some(session_id())).unwrap()
        else {
            panic!("run must spawn");
        };
        assert_eq!(session, session_id());
        assert_eq!(prompt, "make it green");
        assert_eq!(label.as_deref(), Some("fix-tests"));
        assert_eq!(pane, None, "the daemon picks the pane");
    }

    /// The prompt is the verb's whole point, and the wire has nowhere to put
    /// its absence, so the parser must refuse it rather than send an empty one.
    #[test]
    fn run_without_a_prompt_is_refused_by_the_parser() {
        assert!(
            Cli::try_parse_from(["artm", "run"]).is_err(),
            "a run with no objective is not a run"
        );
    }

    #[test]
    fn kill_and_kill_server_are_different_requests() {
        assert_eq!(
            request(&verb(&["kill", "x"]), Some(session_id())).unwrap(),
            ClientMsg::KillSession { session: session_id() }
        );
        assert_eq!(request(&verb(&["kill-server"]), None).unwrap(), ClientMsg::KillServer);
    }

    /// Killing a session needs to know which one. Without a resolved id there
    /// is no request to send, and sending one for "whatever is most recent"
    /// would be a destructive guess.
    #[test]
    fn killing_without_a_resolved_session_sends_nothing() {
        assert!(request(&verb(&["kill", "x"]), None).is_none());
    }

    #[test]
    fn wait_carries_its_state_and_its_timeout() {
        let cli = parse(&["wait", "--label", "l", "--state", "finished", "--timeout-ms", "5000"]);
        let ClientMsg::Wait { label, state, timeout_ms, run } = request(cli.verb(), None).unwrap()
        else {
            panic!("wait must wait");
        };
        assert_eq!(label.as_deref(), Some("l"));
        assert_eq!(state, Some(artm_core::TaskState::Finished));
        assert_eq!(timeout_ms, Some(5000));
        assert_eq!(run, None);
    }

    /// `--session` names the socket, and only the verbs that carry a session id
    /// may read it as a session name.
    ///
    /// The regression test for a daemon on a non-default socket being unusable:
    /// every verb needed `--session` to find the socket, and every verb then
    /// resolved it as a session that did not exist.
    #[test]
    fn only_a_verb_that_carries_a_session_id_reads_session_as_a_session_name() {
        for args in [
            vec!["new", "review"],
            vec!["ls"],
            vec!["dash"],
            vec!["kill-server"],
            vec!["provider", "check"],
            vec!["wait", "--label", "fix"],
        ] {
            let v = verb(&args);
            assert!(
                !needs_session(&v),
                "{args:?} names no session, so `--session` must only name its socket"
            );
        }
        assert!(needs_session(&verb(&["run", "fix the build"])));
        assert!(needs_session(&verb(&["kill", "work"])));
    }

    /// `--session` names the socket as well as the session, so a verb that acts
    /// on the daemon must not be made to resolve one.
    #[test]
    fn a_verb_that_acts_on_the_daemon_needs_no_session_resolved() {
        let v = verb(&["--session", "check-demo", "provider", "check"]);
        assert!(!needs_session(&v), "a provider check names no session");
        assert_eq!(request(&v, None), Some(ClientMsg::CheckProvider { probe: false }));
    }

    /// Which verbs may bring a daemon into existence, and which must not.
    #[test]
    fn only_the_verbs_that_create_something_may_start_a_daemon() {
        for args in [vec!["attach"], vec!["new"], vec!["new", "work"], vec![]] {
            assert!(may_autostart(&verb(&args)), "{args:?} brings something into existence");
        }
        for args in [
            vec!["ls"],
            vec!["dash"],
            vec!["run", "fix it"],
            vec!["wait", "--label", "x"],
            vec!["kill", "work"],
            vec!["kill-server"],
            vec!["provider", "check"],
        ] {
            assert!(
                !may_autostart(&verb(&args)),
                "{args:?} reports on or acts upon what exists; starting a daemon to tell \
                 the user it has nothing is a surprise"
            );
        }
    }

    /// The seam: the policy is here, the spawn is in `main.rs`, and a test can
    /// assert the first without performing the second.
    #[test]
    fn a_missing_socket_calls_the_starter_for_a_creating_verb_and_not_otherwise() {
        let empty = std::env::temp_dir().join(format!("artm-no-daemon-{}", std::process::id()));
        let calls = std::cell::RefCell::new(Vec::new());
        // It records the call and then fails, because there is no daemon to
        // start here and the second connect must not be the thing under test.
        let start = |name: &str| -> Result<()> {
            calls.borrow_mut().push(name.to_owned());
            Err(Error::Unsupported("the starter was reached".to_owned()))
        };

        let err = connect_for(&empty, "default", &verb(&["new"]), Some(&start))
            .expect_err("there is no socket there");
        assert!(err.to_string().contains("the starter was reached"), "{err}");
        assert_eq!(calls.borrow().as_slice(), ["default"], "and it was told which socket");

        calls.borrow_mut().clear();
        let err = connect_for(&empty, "default", &verb(&["ls"]), Some(&start))
            .expect_err("still no socket");
        assert!(
            calls.borrow().is_empty(),
            "`ls` must not start a daemon; it got {:?}",
            calls.borrow()
        );
        assert!(
            matches!(err, Error::NotFound(_)),
            "and the user keeps the message that says what a missing socket means: {err}"
        );

        // No starter at all — a caller that cannot spawn — keeps the original
        // error rather than inventing a different one.
        let err =
            connect_for(&empty, "default", &verb(&["new"]), None).expect_err("still no socket");
        assert!(matches!(err, Error::NotFound(_)), "{err}");
    }

    /// Typing `artm` opens a session, as typing `tmux` or `zellij` does.
    #[test]
    fn a_bare_invocation_attaches_rather_than_printing_usage() {
        let cli = parse(&[]);
        assert!(cli.command.is_none(), "nothing was typed");
        assert!(
            matches!(cli.verb(), Verb::Attach { target: None, passthrough: false }),
            "the default verb must be a plain attach, got {:?}",
            cli.verb()
        );
        assert!(needs_tty(cli.verb()), "and it is the one verb that needs a terminal");
    }

    #[test]
    fn provider_check_sends_one_message_and_the_probe_flag_is_what_it_carries() {
        assert_eq!(
            request(&verb(&["provider", "check"]), None),
            Some(ClientMsg::CheckProvider { probe: false })
        );
        assert_eq!(
            request(&verb(&["provider", "check", "--probe"]), None),
            Some(ClientMsg::CheckProvider { probe: true })
        );
    }

    /// A ten-second reply timeout would expire before the daemon's own
    /// fifteen-second probe deadline, and report "the daemon said nothing"
    /// about a daemon that was about to answer.
    #[test]
    fn a_probe_waits_longer_than_the_daemon_takes_to_give_up() {
        assert_eq!(reply_timeout(&verb(&["provider", "check"])), REPLY_TIMEOUT);
        let probing = reply_timeout(&verb(&["provider", "check", "--probe"]));
        assert!(probing > REPLY_TIMEOUT, "{probing:?}");
        assert!(
            probing > std::time::Duration::from_secs(15),
            "the daemon's probe deadline is 15s; this must outlast it: {probing:?}"
        );
    }

    #[test]
    fn a_provider_status_is_rendered_with_the_credential_described_and_never_printed() {
        let status = artm_proto::ProviderStatus {
            kind: "anthropic".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            effort: "high".to_owned(),
            endpoint: "https://api.anthropic.com".to_owned(),
            credential_source: "environment variable $ANTHROPIC_API_KEY".to_owned(),
            credential: Some("an API key of 108 characters".to_owned()),
            credential_error: None,
            provider_reachable: true,
            probe: Some(artm_proto::ProbeReport {
                verdict: artm_proto::ProbeVerdict::Accepted,
                detail: "the endpoint accepted the credential and the model".to_owned(),
                latency_ms: 241,
            }),
        };
        let (mut out, captured) = Output::buffer();
        render_provider(&mut out, &status, true).expect("render");
        let lines = captured.lines();
        assert!(lines.iter().any(|l| l == "model\tclaude-opus-5-5"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("$ANTHROPIC_API_KEY")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("108 characters")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("probe\tok (241 ms)")), "{lines:?}");
        assert!(
            !lines.iter().any(|l| l.contains("runs\t")),
            "a daemon that starts runs says nothing about it: {lines:?}"
        );
    }

    /// The two failures this verb exists for must read as failures.
    #[test]
    fn a_status_whose_credential_or_probe_failed_says_so_in_capitals() {
        let base = artm_proto::ProviderStatus {
            kind: "anthropic".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            effort: "high".to_owned(),
            endpoint: "https://api.anthropic.com".to_owned(),
            credential_source: "file /home/you/.secrets/anthropic".to_owned(),
            credential: None,
            credential_error: Some("no such file".to_owned()),
            provider_reachable: false,
            probe: None,
        };
        let (mut out, captured) = Output::buffer();
        render_provider(&mut out, &base, false).expect("render");
        let text = captured.text();
        assert!(text.contains("DID NOT RESOLVE: no such file"), "{text}");
        assert!(text.contains("provider\tunreachable"), "{text}");
        assert!(text.contains("probe\tnot requested"), "{text}");

        let unproven = artm_proto::ProviderStatus {
            probe: Some(artm_proto::ProbeReport {
                verdict: artm_proto::ProbeVerdict::NotImplemented,
                detail: "the credential was NOT checked".to_owned(),
                latency_ms: 12,
            }),
            ..base
        };
        let (mut out, captured) = Output::buffer();
        render_provider(&mut out, &unproven, true).expect("render");
        assert!(
            captured.text().contains("NOT proven"),
            "an endpoint that answered is not a configuration that works: {}",
            captured.text()
        );
    }

    /// Attach's request depends on the terminal, not on arguments, so there is
    /// nothing to build without one.
    #[test]
    fn attach_builds_no_request_from_arguments_alone() {
        assert!(request(&verb(&["attach"]), None).is_none());
    }

    #[test]
    fn no_verb_constructs_a_run_control_message() {
        // Group G is pruning `RunAction`'s variants. Nothing here depends on
        // them, and this test is what keeps that true.
        let source = include_str!("cli.rs");
        let body = source.split("mod tests").next().unwrap_or(source);
        assert!(
            !body.contains("RunControl") || body.contains("constructs a `RunControl` at all"),
            "a verb started depending on RunControl's variant list"
        );
    }

    // ---- end to end against the in-process peer ----

    /// The whole daemon half of `artm ls`, driven against a peer that is not a
    /// daemon: handshake, request, reply, rendered output. This is as far as
    /// the client can be tested until artmd exists, and it is further than
    /// "the request looks right".
    #[test]
    fn ls_renders_a_session_list_received_from_an_in_process_peer() {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, artm_proto::AnyCodec::default());
        client.offer(Features::client_default()).unwrap();
        let hello = peer.expect_one().unwrap();
        peer.answer_hello(&hello, Features::daemon_default(), true, false).unwrap();
        client.settle().unwrap();

        peer.say(&DaemonMsg::SessionList(vec![SessionSummary {
            id: session_id(),
            name: "review".into(),
            workspace: artm_core::WorkspaceId::from_parts(0, 1),
            worktree: None,
            panes: 3,
            windows: 1,
            attached: 1,
            run_states: vec![
                (artm_core::TaskState::AwaitingInput, 2),
                (artm_core::TaskState::Working, 1),
            ],
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 12 * 1024 * 1024,
        }]))
        .unwrap();

        let cli = parse(&["ls", "--mem"]);
        let msg = request(cli.verb(), None).unwrap();
        let reply = client.exchange(&msg).unwrap();
        assert_eq!(peer.expect_one().unwrap(), ClientMsg::ListSessions);

        let (mut out, cap) = Output::buffer();
        render_reply(&mut out, cli.verb(), &reply).unwrap();
        let lines = cap.lines();
        assert!(lines[0].starts_with("NAME\t"), "{lines:?}");
        assert!(lines[1].contains("review"), "{lines:?}");
        assert!(lines[1].contains("◐2"), "the states column must show what is waiting: {lines:?}");
        assert!(lines[1].contains("12MiB"), "{lines:?}");
    }

    #[test]
    fn ls_without_mem_does_not_print_a_memory_column() {
        let (mut out, cap) = Output::buffer();
        render_sessions(&mut out, &[summary()], false).unwrap();
        assert!(!cap.lines()[0].contains("MEMORY"), "{:?}", cap.lines());
    }

    fn summary() -> SessionSummary {
        SessionSummary {
            id: session_id(),
            name: "s".into(),
            workspace: artm_core::WorkspaceId::from_parts(0, 1),
            worktree: None,
            panes: 1,
            windows: 1,
            attached: 0,
            run_states: Vec::new(),
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 0,
        }
    }

    #[test]
    fn an_empty_session_list_says_so_rather_than_printing_a_bare_header() {
        let (mut out, cap) = Output::buffer();
        render_sessions(&mut out, &[], false).unwrap();
        assert_eq!(cap.lines(), vec!["no sessions"]);
    }

    #[test]
    fn a_session_with_no_runs_shows_a_dash_rather_than_an_empty_column() {
        let (mut out, cap) = Output::buffer();
        render_sessions(&mut out, &[summary()], false).unwrap();
        assert!(cap.lines()[1].ends_with('-'), "{:?}", cap.lines());
    }

    #[test]
    fn a_daemon_error_in_reply_to_a_verb_is_an_error_and_not_printed_output() {
        let (mut out, cap) = Output::buffer();
        let err = render_reply(
            &mut out,
            &verb(&["ls"]),
            &DaemonMsg::Error {
                code: artm_proto::ErrorCode::Internal,
                text: "the registry is corrupt".into(),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("registry is corrupt"), "{err}");
        assert!(cap.lines().is_empty(), "nothing may be printed for a refused command");
    }

    #[test]
    fn a_reply_of_the_wrong_kind_is_reported_by_name() {
        let (mut out, _cap) = Output::buffer();
        let err =
            render_reply(&mut out, &verb(&["ls"]), &DaemonMsg::Pong { token: 1 }).unwrap_err();
        assert!(err.to_string().contains("Pong"), "{err}");
    }

    #[test]
    fn a_wait_that_timed_out_says_so_in_its_line() {
        let (mut out, cap) = Output::buffer();
        render_reply(
            &mut out,
            &verb(&["wait"]),
            &DaemonMsg::WaitResult {
                run: artm_core::RunId::from_parts(0, 1),
                state: artm_core::TaskState::Working,
                code: None,
                timed_out: true,
            },
        )
        .unwrap();
        assert!(cap.text().contains("timed out"), "{}", cap.text());
    }

    #[test]
    fn creating_a_session_reports_the_name_the_daemon_chose() {
        let (mut out, cap) = Output::buffer();
        render_reply(
            &mut out,
            &verb(&["new"]),
            &DaemonMsg::Attached {
                session: Box::new(SessionSnapshot {
                    summary: SessionSummary { name: "topic-branch".into(), ..summary() },
                    panes: Vec::<PaneSummary>::new(),
                    focus: artm_core::PaneId::from_parts(0, 1),
                    active_window: artm_core::WindowId::from_parts(0, 1),
                }),
                epoch: 1,
            },
        )
        .unwrap();
        assert_eq!(cap.lines(), vec!["created topic-branch"]);
    }

    // ---- local verbs ----

    /// `artm config dump --origin` is what `Merged::dump`'s provenance table
    /// exists to print, and until now nothing printed it.
    #[test]
    fn config_dump_prints_values_and_origin_prints_where_they_came_from() {
        let loaded = artm_config::Loader::new(artm_config::Paths::rooted(std::path::Path::new(
            "/nonexistent-artm-config-root",
        )))
        .load()
        .unwrap();

        let dump = loaded.merged.dump();
        assert!(!dump.is_empty());
        assert!(
            dump.iter().any(|l| l.contains("# from") && l.contains("default")),
            "the provenance of a compiled-in default must say so"
        );
        assert!(
            dump.iter().any(|l| l.starts_with("keymap.leader")),
            "the keymap must be in the dump: {:?}",
            &dump[..dump.len().min(5)]
        );
    }

    /// Warnings are prose for a human and stdout is a contract for a script.
    /// `config dump` used to put `# warning:` lines in its own output, which
    /// mixed the two.
    #[test]
    fn a_configuration_warning_is_attributed_and_kept_out_of_stdout() {
        let mut loaded = artm_config::Loader::new(artm_config::Paths::rooted(
            std::path::Path::new("/nonexistent-artm-config-root"),
        ))
        .load()
        .unwrap();
        loaded.warnings = vec!["ui.status_right is set and artm does not honour it yet".to_owned()];

        let lines = warning_lines(&loaded);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("artm: warning: "),
            "a sentence on a shared stderr says who said it: {}",
            lines[0]
        );
        assert!(lines[0].contains("ui.status_right"));

        // And it reaches the diagnostic channel, not the one a script reads.
        let (mut out, stdout, stderr) = Output::buffer_both();
        for line in warning_lines(&loaded) {
            out.warn(&line);
        }
        out.lines(loaded.merged.dump().iter().map(String::as_str)).unwrap();
        assert!(
            !stdout.text().contains("warning"),
            "the dump a script parses stays free of prose: {}",
            stdout.lines().first().map_or("", String::as_str)
        );
        assert!(stderr.text().contains("ui.status_right"), "{}", stderr.text());
    }

    #[test]
    fn keys_list_names_every_binding_with_its_mode() {
        let loaded = artm_config::Loader::new(artm_config::Paths::rooted(std::path::Path::new(
            "/nonexistent-artm-config-root",
        )))
        .load()
        .unwrap();
        let lines: Vec<String> = loaded
            .keymap
            .iter()
            .map(|(mode, chord, b)| format!("{}\t{chord}\t{}", mode.name(), b.action))
            .collect();
        assert!(lines.iter().any(|l| l.contains("agent.focus_next_awaiting")), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("run.cancel")),
            "`<leader> c` is run.cancel since Group F: {lines:?}"
        );
        assert!(lines.iter().all(|l| l.split('\t').count() == 3));
    }

    /// `run_local` is no longer where a daemon verb goes — `main.rs` routes it
    /// to `run_remote` — so this is now about the error a caller gets if it
    /// asks the wrong function: it names the verb and the function that does
    /// serve it, and writes nothing to the output either way.
    #[test]
    fn a_daemon_verb_run_locally_says_which_path_serves_it() {
        let (mut out, cap) = Output::buffer();
        let err = run_local(&mut out, &parse(&["ls"])).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("artm ls"), "the verb must be named: {text}");
        assert!(text.contains("run_remote"), "where it is served must be named: {text}");
        assert!(cap.lines().is_empty());
    }

    /// The routing `main.rs` does, as a property of the two predicates rather
    /// than of the binary: every verb is served by exactly one path.
    #[test]
    fn every_verb_belongs_to_exactly_one_of_the_three_paths() {
        for args in [
            vec!["ls"],
            vec!["new"],
            vec!["kill", "x"],
            vec!["kill-server"],
            vec!["run", "do it"],
            vec!["dash"],
            vec!["wait"],
            vec!["attach"],
            vec!["trust", "."],
            vec!["config", "dump"],
            vec!["keys", "check"],
        ] {
            let parsed = verb(&args);
            let tty = needs_tty(&parsed);
            let daemon = needs_daemon(&parsed);
            assert!(
                !tty || daemon,
                "{args:?} wants a terminal but no daemon, which is not a path that exists"
            );
            // A verb needing no daemon must be answerable by `run_local`.
            // `trust` is excluded from being *run* here rather than from the
            // check: it writes to the user's real trust store, and a test that
            // approves a config file as a side effect is a test that changes
            // the machine it runs on.
            if !daemon && !matches!(parsed, Verb::Trust { .. }) {
                let (mut out, _) = Output::buffer();
                assert!(
                    run_local(&mut out, &parse(&args)).is_ok(),
                    "{args:?} needs no daemon, so run_local must serve it"
                );
            }
        }
    }

    #[test]
    fn every_verb_has_a_name_for_its_error_messages() {
        for args in [
            vec!["attach"],
            vec!["ls"],
            vec!["new"],
            vec!["kill", "x"],
            vec!["kill-server"],
            vec!["run", "b"],
            vec!["dash"],
            vec!["wait"],
            vec!["trust", "."],
            vec!["config", "dump"],
            vec!["keys", "check"],
        ] {
            let name = verb_name(&verb(&args));
            assert!(name.starts_with("artm "), "{name}");
        }
    }

    #[test]
    fn trusting_a_directory_resolves_to_its_project_config_file() {
        let dir = std::path::Path::new("/tmp");
        let target = trust_target(dir);
        assert!(target.ends_with("config.toml"), "{}", target.display());
        assert!(target.to_string_lossy().contains(".artm"), "{}", target.display());

        let file = std::path::Path::new("/tmp/elsewhere.toml");
        assert_eq!(trust_target(file), file);
    }

    #[test]
    fn human_bytes_stays_short_enough_for_a_column() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(512), "512B");
        assert_eq!(human_bytes(12 * 1024 * 1024), "12MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3GiB");
        assert_eq!(human_bytes(1023), "1023B", "a unit is not left early");
        assert_eq!(human_bytes(2047 * 1024 * 1024), "1GiB", "floored, never overstated");
        assert_eq!(human_bytes(u64::MAX), "15EiB");
        for n in [0u64, 1, 1023, 1024, (1 << 20) - 1, 1 << 20, 1 << 40, u64::MAX] {
            assert!(human_bytes(n).len() <= 8, "{} is too wide", human_bytes(n));
        }
    }
}
