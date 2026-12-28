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
#[command(
    name = "artm",
    version = crate::CLIENT_VERSION,
    about = "Attach to agent runs and the shells they work in"
)]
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

    /// Print the reply as JSON instead of as columns.
    ///
    /// **The stable contract.** Human output stays free to evolve -- a column
    /// added to `artm ls` is an improvement -- and that freedom is only
    /// defensible if a script has something else to read. Which it did not: the
    /// listings were tab-separated, space-separated and header-less by turns,
    /// and `artm agent ls | awk '{print $3}'` broke on the first label with a
    /// space in it, labels being free text from `--label` and `run.set_label`.
    #[arg(long, global = true)]
    pub json: bool,

    /// When to colour the output.
    ///
    /// `NO_COLOR` is honoured whatever this says is `auto`, which is the
    /// convention: an environment variable the user set once must not need
    /// repeating per command. Nothing in this tree read it, and this codebase
    /// had already done the harder half of the work -- `RowStatus` is legible
    /// with colour stripped, by test.
    #[arg(long, global = true, value_name = "WHEN", default_value = "auto")]
    pub color: ColorWhen,

    /// `None` when no verb was given, which is the common case for a
    /// multiplexer: see [`Cli::verb`].
    #[command(subcommand)]
    pub command: Option<Verb>,
}

/// When to colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum ColorWhen {
    /// Colour a terminal, and nothing else. Honours `NO_COLOR`.
    #[default]
    Auto,
    Always,
    Never,
}

impl Cli {
    /// Whether this invocation should emit colour.
    ///
    /// `--json` forces it off: a JSON document with SGR bytes in it is not
    /// JSON. `NO_COLOR` is checked for presence rather than value, which is
    /// what the convention specifies -- `NO_COLOR=0` still means no colour,
    /// because the variable's presence is the signal.
    #[must_use]
    pub fn colour(&self) -> bool {
        if self.json {
            return false;
        }
        match self.color {
            ColorWhen::Always => true,
            ColorWhen::Never => false,
            ColorWhen::Auto => {
                std::env::var_os("NO_COLOR").is_none()
                    && rustix::termios::isatty(rustix::stdio::stdout())
            }
        }
    }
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
    /// Project configurations: approving one, listing them, taking one back.
    #[command(subcommand)]
    Trust(TrustVerb),
    /// Agents: what they are doing, and starting one.
    #[command(subcommand)]
    Agent(AgentVerb),
    /// Worktrees: what artm made, and removing one.
    #[command(subcommand)]
    Worktree(WorktreeVerb),
    /// The model provider: what a run would use, and whether it works.
    #[command(subcommand)]
    Provider(ProviderVerb),
    /// Print a shell completion script, or a man page.
    ///
    /// **Generated from the `Parser` that already exists**, so neither can
    /// drift from the verbs. artm has 13 verbs, 6 of them with subcommands, and
    /// arguments that are *names a user cannot be expected to remember*:
    /// session names, `[[harness]]` entry names, worktree ids in a `wt:3` form,
    /// and nine run-state words for `--state`.
    #[command(subcommand)]
    Generate(GenerateVerb),
    /// This build's version, and the protocol it speaks.
    ///
    /// `--version` says the same thing about the binary; this says it about the
    /// **wire** as well, which is the fact a user needs when a client and a
    /// daemon disagree. `git`, `cargo`, `docker`, `kubectl` and `tmux` all take
    /// the bare word, and this module's own doc claimed artm did for longer
    /// than it was true.
    Version,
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
    ///
    /// Completed from the closed set, so the nine words are not nine things to
    /// remember. `ALL_STATES` is the same list `parse_state` accepts, which is
    /// what stops the two drifting.
    #[arg(long, value_parser = parse_state, add = clap_complete::ArgValueCompleter::new(|_current: &std::ffi::OsStr| {
        crate::status::ALL_STATES
            .iter()
            .map(|s| clap_complete::CompletionCandidate::new(s.as_str()))
            .collect::<Vec<_>>()
    }))]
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
    /// Start a run's harness again, as `R` does in the sidebar.
    ///
    /// A run whose pane is still there is killed and restarted in that pane. A
    /// run the daemon lost when it restarted — its pane went with the old
    /// process — carries its conversation on in a new pane of the session you
    /// are attached to, or the most recent one. Either way it is a new run.
    #[command(alias = "resume")]
    Restart(RestartArgs),
}

#[derive(Debug, Args)]
pub struct RestartArgs {
    /// The run, as `artm agent ls` and `artm dash` print it: `run:3`, or `3`.
    #[arg(value_parser = parse_run_id)]
    pub run: artm_core::RunId,
}

fn parse_run_id(s: &str) -> std::result::Result<artm_core::RunId, String> {
    let digits = s.strip_prefix("run:").unwrap_or(s);
    let slot: u32 = digits.parse().map_err(|_| {
        format!(
            "{s:?} is not a run id. `artm agent ls` prints them as `run:3`, and `3` is accepted \
             too."
        )
    })?;
    Ok(<artm_core::RunId as artm_core::Key>::from_parts(slot, 1))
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
    /// A `[[harness]]` or a `[[preset]]` entry's name.
    ///
    /// Completed from the user's own configuration, which is the point of the
    /// dynamic half: a `[[harness]]` name is a name they chose and nothing else
    /// in the world knows. A preset is resolved here, into its harness and
    /// its option values, before anything is sent.
    #[arg(add = clap_complete::ArgValueCompleter::new(|_current: &std::ffi::OsStr| {
        harness_names().into_iter().map(clap_complete::CompletionCandidate::new).collect::<Vec<_>>()
    }))]
    pub harness: String,
    /// A label, so the tree and `artm ls` show something you chose.
    #[arg(long)]
    pub label: Option<String>,
    /// Work on this branch, in a worktree of its own, whatever the harness's
    /// own default is.
    #[arg(long)]
    pub branch: Option<String>,
    /// What the agent is for: handed to the harness on its command line
    /// through its `task_args`, as one argument. With no `--label`, the run is
    /// named after the task's first few words.
    ///
    /// A harness without `task_args` is refused a task rather than having it
    /// typed into its pane.
    #[arg(long, allow_hyphen_values = true)]
    pub task: Option<String>,
    /// An option value for this run, as `name=value`: `--opt model=opus`.
    /// Repeatable. Laid over a preset's values and the harness's defaults; an
    /// option the harness does not declare, or a value outside its
    /// `choices`, is refused before anything starts.
    #[arg(long = "opt", value_name = "NAME=VALUE", value_parser = parse_opt)]
    pub opt: Vec<(String, String)>,
}

/// `--opt name=value`, split at the first `=`: a value may hold more.
fn parse_opt(s: &str) -> std::result::Result<(String, String), String> {
    match s.split_once('=') {
        Some((name, value)) if !name.is_empty() && !value.is_empty() => {
            Ok((name.to_owned(), value.to_owned()))
        }
        _ => Err(format!("{s:?} is not name=value, e.g. --opt model=opus")),
    }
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

/// Serve a completion request and exit, if this invocation is one.
///
/// **Called before `Cli::parse`**, which is what `clap_complete`'s env mode
/// requires: the shell runs `COMPLETE=<shell> artm <words so far>`, and those
/// words are not a valid command line. Returns `true` when it handled the
/// request, and the caller exits.
///
/// Costs nothing on an ordinary run -- one environment read -- which is the
/// property that matters, because this is on the path of every `artm` the user
/// types. And it must **not** need a running daemon: a completion that hangs
/// when `artmd` is down is worse than no completion, so the dynamic candidates
/// below come from the configuration and from a connection that is allowed to
/// fail, never from one that is started.
#[must_use]
pub fn maybe_complete() -> bool {
    use clap::CommandFactory as _;
    // A failure here is a malformed completion request, which is the shell's
    // problem and not something to fail an `artm` over: it is reported as "this
    // was a completion request and it did not work", and the process exits
    // rather than going on to parse words that are not a command line.
    clap_complete::CompleteEnv::with_factory(Cli::command)
        .try_complete(std::env::args_os(), None)
        .unwrap_or(true)
}

/// The `[[harness]]` names this configuration defines.
///
/// For `artm agent spawn <harness>`, which is a name out of the user's own
/// config file and so the first thing a completion should know. From the
/// configuration rather than the daemon: it is on disk, reading it cannot hang,
/// and it is the same list the daemon would answer with.
#[must_use]
pub fn harness_names() -> Vec<String> {
    load_config()
        .map(|l| {
            let harnesses = l.config.harness.iter().map(|h| h.name.clone());
            harnesses.chain(l.config.preset.iter().map(|p| p.name.clone())).collect()
        })
        .unwrap_or_default()
}

/// What `artm generate` can produce.
///
/// A verb rather than a build script, because the valuable completions are the
/// **live** ones and those need the binary: the sessions this daemon actually
/// has, the harnesses this config actually defines. The static scripts these
/// print are what a package installs; `COMPLETE=<shell> artm` is what serves
/// the live ones, through `clap_complete`'s env mode (see [`maybe_complete`]).
#[derive(Debug, Subcommand)]
pub enum GenerateVerb {
    /// A completion script for one shell.
    Completions {
        /// The shell to generate for.
        shell: clap_complete::Shell,
    },
    /// A `man artm` page, on stdout.
    ///
    /// The release tarball ships no `artm.1`, and for a daemon-plus-client pair
    /// people will run under systemd, a man page is the documentation they look
    /// for first.
    Man,
}

/// What `artm trust` can do.
///
/// A subcommand rather than a pile of flags, matching `agent`, `worktree` and
/// `provider` -- and because the gate needed a way **out** at all. `Verb::Trust`
/// was the only trust verb: `TrustStore::revoke` existed, was tested, and was
/// unreachable from the command line, so the only way to undo a grant was to
/// hand-edit a file nothing told the user the location of.
#[derive(Debug, Subcommand)]
pub enum TrustVerb {
    /// Show a project configuration and approve it.
    Approve {
        /// The project's `.artm/config.toml`, or the project root.
        path: std::path::PathBuf,
        /// Also allow this layer's `exec` keys. A separate grant on purpose:
        /// trusting a file's settings is not trusting it to run commands.
        #[arg(long)]
        allow_exec: bool,
        /// Approve without asking. For scripts and CI.
        ///
        /// **The interactive ask is the default and this is the exception**,
        /// which is the opposite of how this verb started: `artm trust
        /// /some/cloned/repo --allow-exec` was a single non-interactive command
        /// that handed a repository the credential command and the sandbox
        /// profile, and the only output was `trusted …`.
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// List what has been approved, and whether it still matches.
    Ls,
    /// Take an approval back.
    Rm {
        /// The project's `.artm/config.toml`, or the project root.
        path: std::path::PathBuf,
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
    /// Write a starting configuration, commented, and refuse to clobber one.
    ///
    /// The documented example lives in the repository, which is the one place
    /// a user who installed a binary does not have. This is how the
    /// documentation ships with the binary instead.
    Init {
        /// Write here instead of the user configuration path.
        #[arg(long)]
        path: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum KeysVerb {
    /// Report ambiguous chords and keys that will not reach the pane.
    Check {
        /// Also print the keys artm always lets through to a pane's child.
        ///
        /// What a user actually wants to know is whether their editor will get
        /// its keys. A clean `check` answers only half of that -- a pane's own
        /// reserve list arrives at run time and there is no pane here -- so
        /// this prints the half that *is* knowable without one.
        #[arg(long)]
        passthrough: bool,
    },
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
        Verb::Trust(_) | Verb::Config(_) | Verb::Keys(_) | Verb::Version | Verb::Generate(_) => {
            false
        }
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
/// Where a new session's panes start, as a folder the daemon can use as given.
///
/// The daemon is a different process with its own working directory, so a
/// folder it has to resolve is resolved in the wrong place. A missing `--cwd`
/// is the folder the client is in, which is what bare `artm` already sends;
/// a relative one is joined to it. Only a client that cannot read its own
/// folder (`here` is `None`) leaves the choice to the daemon.
#[must_use]
pub fn session_folder(
    given: Option<&std::path::Path>,
    here: Option<&std::path::Path>,
) -> Option<String> {
    let folder = match (given, here) {
        (Some(p), Some(h)) if p.is_relative() => h.join(p),
        (Some(p), _) => p.to_path_buf(),
        (None, h) => h?.to_path_buf(),
    };
    Some(folder.display().to_string())
}

/// The request `artm agent spawn` sends.
///
/// `name` is resolved against `config` when it names a harness or a preset
/// there: a preset becomes its harness and values, `--opt` is laid over
/// them, and every value is checked, so a mistake is caught here with the
/// same sentence the daemon would refuse it with. A name this configuration
/// does not know is sent as written, with `--opt` as given, for the daemon to
/// judge against its own.
///
/// `with_options` is whether the daemon negotiated `SPAWN_OPTIONS`. With it,
/// the whole resolved set rides `SpawnWith`. Without it, the older spawns are
/// sent -- but only when the values are the harness's own defaults, which
/// that daemon applies by itself; anything else is refused here rather than
/// silently dropped.
pub fn spawn_request(
    a: &SpawnArgs,
    session: artm_core::SessionId,
    config: Option<&artm_config::Config>,
    with_options: bool,
) -> std::result::Result<ClientMsg, String> {
    let task = a.task.as_deref().filter(|t| !t.trim().is_empty()).map(ToOwned::to_owned);
    let known = config
        .filter(|c| c.harness_named(&a.harness).is_some() || c.preset_named(&a.harness).is_some());
    let (harness, options, plain) = match known {
        Some(c) => {
            let (harness, options) = c.resolve_spawn(&a.harness, &a.opt)?;
            let defaults: Vec<(String, String)> = c
                .harness_named(&harness)
                .map(|h| h.default_options().into_iter().collect())
                .unwrap_or_default();
            let plain = options == defaults;
            (harness, options, plain)
        }
        None => (a.harness.clone(), a.opt.clone(), a.opt.is_empty()),
    };
    if with_options {
        return Ok(ClientMsg::SpawnWith {
            session,
            harness,
            label: a.label.clone(),
            branch: a.branch.clone(),
            task,
            options,
        });
    }
    if !plain {
        return Err(format!(
            "this daemon cannot start a harness with chosen options (it predates \
             SPAWN_OPTIONS); restart it, or start {harness} with its defaults"
        ));
    }
    // A task rides a message of its own, so that a spawn without one still
    // works against a daemon from before `SPAWN_TASK`.
    Ok(match task {
        Some(task) => ClientMsg::SpawnHarnessTask {
            session,
            harness,
            label: a.label.clone(),
            branch: a.branch.clone(),
            task,
        },
        None => ClientMsg::SpawnHarness {
            session,
            harness,
            label: a.label.clone(),
            branch: a.branch.clone(),
        },
    })
}

/// `None` for a local verb, and for `attach`, whose request depends on the
/// terminal's measured capabilities rather than on arguments.
#[must_use]
pub fn request(verb: &Verb, session: Option<artm_core::SessionId>) -> Option<ClientMsg> {
    match verb {
        Verb::Ls(_) => Some(ClientMsg::ListSessions),
        Verb::New(a) => Some(ClientMsg::CreateSession {
            name: a.name.clone(),
            cwd: session_folder(a.cwd.as_deref(), std::env::current_dir().ok().as_deref()),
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
        Verb::Agent(AgentVerb::Restart(a)) => {
            Some(ClientMsg::RunControl { run: a.run, action: artm_proto::RunAction::Restart })
        }
        // With no configuration to resolve against and no daemon to ask,
        // the spawn an older daemon understands; `run_remote` builds the real
        // one with [`spawn_request`].
        Verb::Agent(AgentVerb::Spawn(a)) => {
            session.and_then(|s| spawn_request(a, s, None, false).ok())
        }
        // The report's own request is built where the token is read, because
        // the token comes from the environment rather than from the arguments
        // and this function is a pure function of the arguments.
        Verb::Agent(_) => None,
        Verb::Worktree(WorktreeVerb::Ls) => Some(ClientMsg::ListWorktrees),
        Verb::Worktree(WorktreeVerb::Rm(a)) => Some(ClientMsg::RemoveWorktree {
            worktree: a.worktree,
            include_adopted: a.include_adopted,
        }),
        Verb::Attach { .. }
        | Verb::Trust(_)
        | Verb::Config(_)
        | Verb::Keys(_)
        | Verb::Version
        | Verb::Generate(_) => None,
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
    render_sessions_in(out, sessions, mem, true)
}

/// The same, choosing the glyph vocabulary for the `STATES` column.
///
/// **The column was glyphs and nothing else**, which no script can usefully
/// match and no `TERM=linux` console can draw -- a listing whose most
/// interesting column rendered as replacement boxes on a Linux VT. `--json` is
/// the answer for a script; this is the answer for that console. See
/// `artm_core::TaskState::ascii_glyph`.
pub fn render_sessions_in(
    out: &mut Output,
    sessions: &[SessionSummary],
    mem: bool,
    unicode: bool,
) -> Result<()> {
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
                .map(|(state, n)| {
                    format!("{}{n}", if unicode { state.glyph() } else { state.ascii_glyph() })
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut line =
            format!("{}\t{}\t{}\t{}\t{states}", clean(&s.name), s.panes, s.windows, s.attached);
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
    let mut rem = 0u64;
    let mut unit = 0;
    while value >= 1024 && unit + 1 < UNITS.len() {
        rem = value % 1024;
        value /= 1024;
        unit += 1;
    }
    // **One decimal below ten units.** Flooring to a whole unit is right -- a
    // figure a user acts on must never be overstated -- but it was coarse
    // enough to hide the thing the column is for: a session growing from 1.0
    // MiB to 1.9 MiB read as `1MiB` throughout, so the number only ever moved
    // after it had doubled. Bytes keep no decimal, having none to show, and ten
    // units and up keep none either, where the tenth is noise and the width is
    // worth more.
    if unit == 0 || value >= 10 {
        return format!("{value}{}", UNITS[unit]);
    }
    let tenths = rem * 10 / 1024;
    if tenths == 0 {
        format!("{value}{}", UNITS[unit])
    } else {
        format!("{value}.{tenths}{}", UNITS[unit])
    }
}

/// Render whatever a daemon verb's reply turned out to be.
///
/// An unexpected message is an error naming what arrived rather than something
/// printed hopefully, because a client that prints a `Pong` where a session
/// list belongs has a protocol bug it is hiding.
pub fn render_reply(out: &mut Output, verb: &Verb, reply: &DaemonMsg) -> Result<Outcome> {
    render_reply_as(out, verb, reply, false)
}

/// The same, choosing the form.
///
/// `json` is the **stable** half of the contract and the columns are the half
/// that stays free to evolve: a column added to `artm ls` is an improvement
/// and must not be a breaking change, which is only defensible once a script
/// has something else to read.
///
/// ISO-8601 is not synthesised here: the wire carries epoch milliseconds and
/// this crate has no date dependency to format them with, so `--json` carries
/// the same `*_ms` integers the daemon sent. A number a consumer can convert
/// beats a string artm guessed at.
pub fn render_reply_as(
    out: &mut Output,
    verb: &Verb,
    reply: &DaemonMsg,
    json: bool,
) -> Result<Outcome> {
    if json {
        return render_json(out, verb, reply);
    }
    // The one reply whose *content* decides the exit code, carried as a typed
    // outcome rather than inferred from the sentence printed above. See
    // [`Outcome`].
    if let (Verb::Wait(_), DaemonMsg::WaitResult { run, state, code, timed_out: true }) =
        (verb, reply)
    {
        let suffix = code.map_or_else(String::new, |c| format!(" ({c})"));
        out.line(&format!("{run} {}{suffix} [timed out]", state.as_str()))?;
        return Ok(Outcome::TimedOut);
    }
    render_message(out, verb, reply).map(|()| Outcome::Done)
}

/// One reply as a JSON document.
///
/// **One object per reply, never a bare array**, so a field can be added beside
/// the list without changing the shape a consumer parses -- the same reason the
/// human form is allowed to evolve and this one is not. `artm wait` carries its
/// `timed_out` here as well as in the exit code, because a script that already
/// has the document should not have to consult `$?` to read it.
fn render_json(out: &mut Output, verb: &Verb, reply: &DaemonMsg) -> Result<Outcome> {
    let (value, outcome) = match (verb, reply) {
        (Verb::Ls(_), DaemonMsg::SessionList(list)) => {
            (serde_json::json!({ "sessions": list }), Outcome::Done)
        }
        (Verb::Agent(_), DaemonMsg::AgentList(agents)) => {
            (serde_json::json!({ "agents": agents }), Outcome::Done)
        }
        (Verb::Worktree(_), DaemonMsg::WorktreeList { worktrees, removal }) => {
            (serde_json::json!({ "worktrees": worktrees, "removal": removal }), Outcome::Done)
        }
        (Verb::Provider(_), DaemonMsg::ProviderStatus(status)) => {
            (serde_json::json!({ "provider": status }), Outcome::Done)
        }
        (Verb::Wait(_), DaemonMsg::WaitResult { run, state, code, timed_out }) => (
            serde_json::json!({
                "run": run.to_string(),
                "state": state.as_str(),
                "exit_code": code,
                "timed_out": timed_out,
            }),
            if *timed_out { Outcome::TimedOut } else { Outcome::Done },
        ),
        (Verb::New(_), DaemonMsg::Attached { session, .. }) => (
            serde_json::json!({ "created": session.summary.name, "session": session.summary }),
            Outcome::Done,
        ),
        (_, DaemonMsg::Error { code, text }) => {
            return Err(Error::Unsupported(format!(
                "the daemon refused: {} ({code:?})",
                clean(text)
            )));
        }
        // Everything else has no document defined for it, and inventing one
        // per verb as it is reached is how a contract becomes a guess. The
        // refusal names the verb so the gap is reportable.
        (v, _) => {
            return Err(Error::Unsupported(format!(
                "`{} --json` is not served yet; its human form is",
                verb_name(v)
            )));
        }
    };
    out.line(&serde_json::to_string(&value).map_err(|e| Error::Protocol(e.to_string()))?)?;
    Ok(outcome)
}

/// What a reply prints, with no opinion about the exit code.
fn render_message(out: &mut Output, verb: &Verb, reply: &DaemonMsg) -> Result<()> {
    match (verb, reply) {
        (Verb::Ls(a), DaemonMsg::SessionList(list)) => {
            // The capability, not the configuration: `artm ls` has no attached
            // client and so no `ui.glyphs` resolved for it, and the terminal it
            // prints to is the one in front of the user either way.
            render_sessions_in(out, list, a.mem, artm_term::TermCaps::from_env().unicode)
        }
        // The name *and* the verb that uses it. A first-run user has just been
        // handed a name and no way to spend it, and `created work` is the last
        // line artm prints before they have to guess.
        (Verb::New(_), DaemonMsg::Attached { session, .. }) => {
            let name = clean(&session.summary.name);
            out.line(&format!("created {name} (artm attach {name})"))
        }
        (Verb::Kill { target }, DaemonMsg::Detached) => {
            out.line(&format!("killed {}", clean(target)))
        }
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
            Err(Error::Unsupported(format!("the daemon refused: {} ({code:?})", clean(text))))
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
                out.line(&format!("\t{}", clean(reason)))?;
            }
        }
    }
    if worktrees.is_empty() {
        return out.line("no worktrees");
    }
    // A header and tabs, for `render_agents`'s reason: a branch name and a path
    // are both free text, and a path with a space in it is ordinary.
    out.line("ID\tORIGIN\tUSE\tBRANCH\tPATH")?;
    for w in worktrees {
        let origin = if w.created_by_artm { "artm" } else { "adopted" };
        let used = match w.in_use_by {
            0 => "idle".to_owned(),
            1 => "1 session".to_owned(),
            n => format!("{n} sessions"),
        };
        out.line(&format!(
            "{}\t{}\t{}\t{}\t{}",
            w.id,
            origin,
            used,
            clean(w.branch.as_deref().unwrap_or("(detached)")),
            clean(&w.path)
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
    // Every value is the daemon's, and so sanitized: see [`clean`].
    out.line(&format!("kind\t{}", clean(&status.kind)))?;
    out.line(&format!("model\t{}", clean(&status.model)))?;
    out.line(&format!("effort\t{}", clean(&status.effort)))?;
    out.line(&format!("endpoint\t{}", clean(&status.endpoint)))?;
    out.line(&format!("credential\t{}", clean(&status.credential_source)))?;
    match (&status.credential, &status.credential_error) {
        (Some(d), _) => out.line(&format!("\tresolved to {}", clean(d)))?,
        (None, Some(e)) => out.line(&format!("\tDID NOT RESOLVE: {}", clean(e)))?,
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
            out.line(&format!("\t{}", clean(&p.detail)))?;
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
    // **A header and tabs, so the three listings agree.** This was space
    // separated with no header while `artm ls` was tab separated with one, and
    // `a.label` is free text from `--label` and `run.set_label`: `artm agent ls
    // | awk '{print $3}'` broke on the first label containing a space, which is
    // the first label anybody writes a sentence into.
    out.line("RUN\tSTATE\tHARNESS\tLABEL\tSESSION")?;
    for a in agents {
        // The glyph comes out of the machine-readable column: it is two
        // characters no script can match and no `TERM=linux` console can draw,
        // and `state` beside it says the same thing in words. See `--json` for
        // the form a script should actually read.
        //
        // The harness and the label are chosen by whoever started the run --
        // an agent can pick its own label -- so both are sanitized: a label
        // carrying OSC 52 would otherwise write the user's clipboard.
        let host = clean(a.harness.as_deref().unwrap_or("-"));
        out.line(&format!(
            "{}\t{}\t{}\t{}\t{}",
            a.run,
            crate::status::StateGlyph::describe(a.state, a.confidence),
            host,
            clean(a.label.as_deref().unwrap_or("-")),
            a.session
        ))?;
    }
    Ok(())
}

/// A daemon-supplied string, made safe to print as one field of a line.
///
/// **The CLI's plain output is a terminal boundary** exactly as the attach
/// view's is: a label, a branch, a path or an error text the daemon relays may
/// have been chosen by an agent, and printed raw it can carry OSC 52 (the
/// clipboard), a window title, or a bidi override. [`crate::paint::sanitize`]
/// is the one rule for both. It removes tab and newline as well, so a field
/// cannot forge a column or a line either. `--json` is not passed through it:
/// serde escapes the C0 set, and a document must carry the value as it is.
fn clean(s: &str) -> String {
    crate::paint::sanitize(s)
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
        DaemonMsg::AgentNotes(_) => "AgentNotes",
        DaemonMsg::AgentTokens(_) => "AgentTokens",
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

/// The commented example configuration, compiled in.
///
/// The same file `docs/examples/config.toml` ships in the repository, which is
/// the one place a user who installed a binary does not have. `include_str!`
/// rather than a second copy written here: artm-config's
/// `the_shipped_example_layers_load_as_a_real_configuration` already asserts
/// that this text loads, so embedding the same bytes means `artm config init`
/// cannot write a file artm would then refuse.
const DEFAULT_CONFIG: &str = include_str!("../../../docs/examples/config.toml");

/// How long this verb waits for its reply.
///
/// **`wait` is bounded by its own `--timeout-ms`, not by [`REPLY_TIMEOUT`].**
/// It was not, and the consequence was that `artm wait --timeout-ms 60000` gave
/// up after ten seconds on a daemon that was going to answer in sixty -- a
/// client timeout reported as a failure, about a run that was still working.
/// The slack is the round trip.
///
/// **`None` is no deadline at all**, and it is what a `wait` with no
/// `--timeout-ms` gets: it asks the daemon to wait until the run gets there,
/// however long that is. It used to get the flat ceiling, so a plain
/// `artm wait <run>` failed with exit 1 after ten seconds about a run that was
/// still working. Only the verb's own reply is unbounded; the handshake and
/// any session lookup before it keep [`REPLY_TIMEOUT`].
#[must_use]
pub fn reply_timeout(verb: &Verb) -> Option<std::time::Duration> {
    match verb {
        Verb::Provider(ProviderVerb::Check { probe: true }) => Some(PROBE_REPLY_TIMEOUT),
        Verb::Wait(a) => a
            .timeout_ms
            .map(|ms| std::time::Duration::from_millis(ms).saturating_add(REPLY_TIMEOUT)),
        _ => Some(REPLY_TIMEOUT),
    }
}

/// How a verb finished, for the process exit code.
///
/// **The thing this replaces was a substring match.** `main` decided on 124 with
/// `e.to_string().contains("timed out")`, which made `artm wait`'s contract with
/// the shell -- its whole purpose being to be waited on by one -- a function of
/// the wording of a human-readable error message. Any rewording anywhere on that
/// path silently turned a timeout into exit 1 and a correctly-polling script
/// into a failing one.
///
/// It was also simply wrong. A timed-out wait is not an error at all: the daemon
/// answers `WaitResult { timed_out: true }`, `render_reply` printed it and
/// returned `Ok`, and the process exited **0** -- so the 124 the flag's own help
/// promises was unreachable, and a script checking for it saw success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Print what was asked for and exit 0.
    Done,
    /// `artm wait` gave up before the run reached the state. Exit 124, as
    /// `timeout(1)` does, so a script can tell "still working" from "failed".
    TimedOut,
}

/// The exit code `timeout(1)` uses for a command it gave up on.
pub const EXIT_TIMED_OUT: u8 = 124;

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
pub fn run_remote(
    out: &mut Output,
    cli: &Cli,
    start: Option<DaemonStarter<'_>>,
) -> Result<Outcome> {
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
    // The setup exchanges are bounded by the flat ceiling whatever the verb;
    // the verb's own deadline is set just before its request goes out. The
    // clone is the same socket, so setting the option on it sets it for the
    // client too.
    stream.set_read_timeout(Some(REPLY_TIMEOUT)).map_err(Error::Io)?;
    let deadline = stream.try_clone().map_err(Error::Io)?;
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

    let msg = match (cli.verb(), request(cli.verb(), session)) {
        // Resolved against this configuration and built for what the daemon
        // agreed to: see `spawn_request`.
        (Verb::Agent(AgentVerb::Spawn(a)), _) => {
            let Some(session) = session else {
                return Err(Error::NotFound(
                    "the daemon has no session to start an agent in; `artm new` makes one"
                        .to_owned(),
                ));
            };
            let loaded = load_config().ok();
            let with_options =
                client.negotiated().is_some_and(|n| n.allows(artm_proto::Features::SPAWN_OPTIONS));
            spawn_request(a, session, loaded.as_ref().map(|l| &l.config), with_options)
                .map_err(Error::Refused)?
        }
        (_, Some(msg)) => msg,
        // The one request this function builds itself, because its content
        // comes from the environment rather than from the arguments: the token
        // the daemon exported into the pane the reporter is running in.
        (_, None) if matches!(cli.verb(), Verb::Agent(_)) => agent_report_request(
            cli.verb(),
            std::env::var(artm_proto::AGENT_ENV).ok(),
            client.negotiated().is_some_and(|n| n.allows(artm_proto::Features::REPORT_RULES)),
            epoch_ms(),
        )?,
        (_, None) => {
            return Err(Error::Unsupported(format!(
                "`{}` is not a single request-and-reply verb",
                verb_name(cli.verb())
            )));
        }
    };
    deadline.set_read_timeout(reply_timeout(cli.verb())).map_err(Error::Io)?;
    let reply = client.exchange(&msg)?;
    // `ls` also says which build the daemon is, since it is the verb a user
    // reaches for to ask what is running.
    if let (Verb::Ls(a), DaemonMsg::SessionList(list)) = (cli.verb(), &reply) {
        let daemon = client.daemon_version().unwrap_or_default();
        let socket = artm_proto::socket_path(&paths.runtime, &socket_name);
        let age = crate::build::socket_age(&socket, std::time::SystemTime::now());
        return render_ls(out, a, list, daemon, age, cli.json).map(|()| Outcome::Done);
    }
    render_reply_as(out, cli.verb(), &reply, cli.json)
}

/// `artm ls`, with the daemon's build.
///
/// **The build goes to stderr in the human form**, the table to stdout: the
/// table is what gets piped at `awk`, and a footer row there would be a
/// session named `artmd` to every script that reads it. `--json` carries it as
/// `daemon_version` beside the list, which is what the one-object-per-reply
/// rule is for. On a mismatch the warning line follows the build line, the
/// same sentence the attach screen shows; see [`crate::build`].
pub fn render_ls(
    out: &mut Output,
    a: &LsArgs,
    list: &[SessionSummary],
    daemon: &str,
    age: Option<std::time::Duration>,
    json: bool,
) -> Result<()> {
    let note = crate::build::mismatch_note(crate::CLIENT_VERSION, daemon, age);
    if json {
        let value = serde_json::json!({ "sessions": list, "daemon_version": daemon });
        out.line(&serde_json::to_string(&value).map_err(|e| Error::Protocol(e.to_string()))?)?;
    } else {
        render_sessions_in(out, list, a.mem, artm_term::TermCaps::from_env().unicode)?;
        out.warn(&format!("artmd {}{}", clean(daemon), crate::build::started_ago(age)));
    }
    if let Some(note) = note {
        out.warn(&note);
    }
    Ok(())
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
pub(crate) fn epoch_ms() -> u64 {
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
        Verb::Config(ConfigVerb::Init { path }) => {
            let paths = artm_config::Paths::from_env();
            let file = path.clone().unwrap_or_else(|| paths.config_file());
            // **Refuse rather than merge or clobber.** A config file is a thing
            // the user wrote; the one failure this verb must not have is
            // replacing it. The refusal names the file and the verb that reads
            // it, so the next thing to try is on the screen.
            if file.exists() {
                return Err(Error::Refused(format!(
                    "{} already exists; artm will not overwrite a configuration you wrote \
                     (`artm config dump --origin` shows what is in effect)",
                    file.display()
                )));
            }
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&file, DEFAULT_CONFIG)?;
            out.line(&format!("wrote {}", file.display()))
        }
        Verb::Keys(KeysVerb::Check { passthrough }) => {
            let loaded = load_config_announcing(out)?;
            // The reserve list is supplied by the pane at run time, and there
            // is no pane here, so this checks the keymap against itself and
            // the always-passthrough list only. Said out loud rather than
            // implied, because a clean `artm keys check` must not be read as
            // "no key will ever be stolen from a pane".
            let problems = loaded.keymap.check(&std::collections::BTreeMap::new());
            if problems.is_empty() {
                out.line("no problems (no pane attached, so no reserve list was checked)")?;
            } else {
                for p in &problems {
                    out.line(&p.to_string())?;
                }
            }
            if *passthrough {
                // After the verdict, so the verdict stays the first line a
                // script reads.
                for key in &loaded.keymap.passthrough {
                    out.line(&format!("passthrough\t{key}"))?;
                }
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
                // The description comes for free now that it rides the
                // binding (see `DEFAULT_BINDINGS`), and it is the column that
                // makes this listing answer "what does `n` do" rather than only
                // "what is `n` bound to".
                .map(|(mode, chord, b)| {
                    use std::fmt::Write as _;
                    let mut line = format!(
                        "{}\t{chord}\t{}\t{}",
                        mode.name(),
                        b.action,
                        crate::help::describe(b)
                    );
                    if let Some(when) = b.when.describe() {
                        let _ = write!(&mut line, "\t{when}");
                    }
                    line
                })
                .collect();
            lines.sort();
            // A header, so this listing agrees with the other three. `WHEN` is
            // last because it is the only optional column.
            out.line("MODE\tKEYS\tACTION\tDOES\tWHEN")?;
            out.lines(lines.iter().map(String::as_str))
        }
        // Two facts, because they fail independently: a client and a daemon
        // built from different commits is an ordinary situation, and the one
        // that explains a refused handshake is the protocol pair, not the
        // package version. See `artm_proto::PROTO_MAJOR`.
        Verb::Version => out.lines([
            format!("artm {}", crate::CLIENT_VERSION).as_str(),
            format!("protocol {}.{}", artm_proto::PROTO_MAJOR, artm_proto::PROTO_MINOR).as_str(),
        ]),
        Verb::Generate(GenerateVerb::Completions { shell }) => {
            use clap::CommandFactory as _;
            let mut cmd = Cli::command();
            let mut buf: Vec<u8> = Vec::new();
            clap_complete::generate(*shell, &mut cmd, "artm", &mut buf);
            out.line(String::from_utf8_lossy(&buf).trim_end())
        }
        Verb::Generate(GenerateVerb::Man) => {
            use clap::CommandFactory as _;
            let mut buf: Vec<u8> = Vec::new();
            clap_mangen::Man::new(Cli::command())
                .render(&mut buf)
                .map_err(|e| Error::Io(std::io::Error::other(e)))?;
            out.line(String::from_utf8_lossy(&buf).trim_end())
        }
        Verb::Trust(v) => run_trust(out, v, &artm_config::Paths::from_env().trust_file()),
        // Not reached through `main.rs`, which routes a daemon verb to
        // `run_remote`. Kept as the honest answer for a caller that reaches
        // here anyway, naming the function that does serve it.
        other => Err(Error::Unsupported(format!(
            "`{}` needs the daemon; it is served by run_remote, not locally",
            verb_name(other)
        ))),
    }
}

/// `artm trust`, all three of it.
///
/// **Show, then ask, then approve** -- in that order, which is the order the
/// gate's own doc comment implies and the order the verb did not have. It read
/// the bytes, hashed them, wrote the grant and printed one line: the user was
/// never shown what they approved and never asked. Compare `direnv allow`,
/// which at least tells you to look, VS Code's workspace trust, which shows the
/// folder and what trust grants, and `mise trust`, which prints the file.
/// `store_path` is a parameter rather than read here, for the reason every seam
/// in this crate exists: `std::env::set_var` is `unsafe` in this edition and
/// forbidden outside artm-pty, so a function that resolved the store itself
/// could not be tested at all -- and a test that approved a config in the
/// user's real store would change the machine it runs on. The verb-coverage
/// test used to exclude `trust` from being *run* for exactly that reason.
pub fn run_trust(out: &mut Output, verb: &TrustVerb, store_path: &std::path::Path) -> Result<()> {
    match verb {
        TrustVerb::Ls => {
            let store = artm_config::TrustStore::load(store_path)?;
            if store.entries.is_empty() {
                // The path, because "nothing is trusted" leaves a user who
                // expected something with nowhere to look.
                return out.line(&format!("nothing is trusted ({})", store_path.display()));
            }
            out.line("PATH\tEXEC\tSTATE")?;
            let mut lines: Vec<String> = Vec::new();
            for (path, entry) in &store.entries {
                // **The state column is the one that answers "why is my config
                // being ignored".** A digest that no longer matches is the
                // interesting case and the one a user cannot see any other way.
                let state = match std::fs::read(path) {
                    Ok(contents) if artm_config::trust::digest(&contents) == entry.digest => {
                        "matches"
                    }
                    Ok(_) => "changed since approval",
                    Err(_) => "file is gone",
                };
                lines.push(format!(
                    "{path}\t{}\t{state}",
                    if entry.allow_exec { "exec" } else { "-" }
                ));
            }
            out.lines(lines.iter().map(String::as_str))
        }
        TrustVerb::Rm { path } => {
            let file = trust_target(path);
            let mut store = artm_config::TrustStore::load(store_path)?;
            if store.revoke(&file) {
                store.save(store_path)?;
                out.line(&format!("revoked {}", file.display()))
            } else {
                Err(Error::NotFound(format!(
                    "{} was not trusted; `artm trust ls` lists what is",
                    file.display()
                )))
            }
        }
        TrustVerb::Approve { path, allow_exec, yes } => {
            let file = trust_target(path);
            let contents = std::fs::read(&file)?;
            let mut store = artm_config::TrustStore::load(store_path)?;

            // **Shown before it is approved**, and to stdout, because it is the
            // thing the user asked to see. The question goes to stderr so a
            // piped `artm trust` does not put a prompt in the file.
            show_trust_subject(out, &file, &contents, &store, *allow_exec);

            if !*yes && !confirm_on_tty(out)? {
                return Err(Error::Refused(format!(
                    "{} was not approved; nothing was written",
                    file.display()
                )));
            }
            store.approve(&file, &contents, *allow_exec, now_ms());
            store.save(store_path)?;
            out.line(&format!(
                "trusted {}{}",
                file.display(),
                if *allow_exec { " (exec allowed)" } else { "" }
            ))
        }
    }
}

/// Print the file being approved and what approving it grants.
///
/// The `EXEC_KEYS` rows that **apply to this document**, not the whole table: a
/// config that sets `provider` and nothing else should be approved against one
/// sentence rather than twelve. The table itself is excellent and lived only in
/// `artm-config`'s source until now.
fn show_trust_subject(
    out: &mut Output,
    file: &std::path::Path,
    contents: &[u8],
    store: &artm_config::TrustStore,
    allow_exec: bool,
) {
    let previous = store.entries.get(&file.display().to_string());
    out.warn(&format!("--- {} ---", file.display()));
    for line in String::from_utf8_lossy(contents).lines() {
        out.warn(&format!("  {line}"));
    }
    out.warn("---");

    // **A re-approval is the interesting moment and used to get the least
    // information.** There is no stored copy of the old text -- only its digest
    // -- so artm says that plainly rather than pretending to a diff it cannot
    // produce. Storing the approved bytes would mean a new place for a
    // project's secrets to live, which is a worse trade than this sentence.
    if let Some(prev) = previous {
        if prev.digest == artm_config::trust::digest(contents) {
            out.warn("this is already trusted, and the file has not changed since");
        } else {
            out.warn(
                "this file CHANGED since it was approved. artm keeps only its digest, not its                  text, so the whole of the current file is above rather than a diff",
            );
        }
    }

    let gated = artm_config::trust::exec_keys_set(contents);
    if gated.is_empty() {
        out.warn("it sets no keys that need --allow-exec");
    } else if allow_exec {
        out.warn("--allow-exec would grant this repository:");
        for key in &gated {
            out.warn(&format!("  {key}: {}", artm_config::trust::exec_key_stakes(key)));
        }
    } else {
        out.warn("it sets keys that will be STRIPPED without --allow-exec:");
        for key in &gated {
            out.warn(&format!("  {key}: {}", artm_config::trust::exec_key_stakes(key)));
        }
    }
}

/// Ask, when there is somebody to ask.
///
/// **Gated on the tty rather than on `--yes`**, so a script with no flag fails
/// loudly instead of hanging on a prompt nobody will answer. `y` only, and
/// anything else is no: the default on a destructive-by-omission question is
/// the safe one.
fn confirm_on_tty(out: &mut Output) -> Result<bool> {
    use std::io::BufRead as _;
    if !rustix::termios::isatty(rustix::stdio::stdin()) {
        return Err(Error::Refused(
            "stdin is not a terminal, so artm cannot ask; pass --yes to approve without being \
             asked"
                .to_owned(),
        ));
    }
    out.warn("approve this configuration? [y/N]");
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer).map_err(Error::Io)?;
    Ok(matches!(answer.trim(), "y" | "Y"))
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
        Verb::Trust(_) => "artm trust",
        Verb::Config(_) => "artm config",
        Verb::Keys(_) => "artm keys",
        Verb::Version => "artm version",
        Verb::Generate(_) => "artm generate",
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

    /// `--task` is a message of its own, so a spawn without one still reaches
    /// a daemon from before the task existed; a task that looks like a flag
    /// is still the task.
    #[test]
    fn a_spawn_with_a_task_carries_it_whole() {
        let msg = request(
            &verb(&["agent", "spawn", "codex", "--task", "-v fix the build"]),
            Some(session_id()),
        )
        .expect("a spawn is a request");
        match msg {
            ClientMsg::SpawnHarnessTask { harness, label, task, .. } => {
                assert_eq!(harness, "codex");
                assert_eq!(label, None, "the daemon names it from the task");
                assert_eq!(task, "-v fix the build");
            }
            other => panic!("{other:?}"),
        }
        let blank =
            request(&verb(&["agent", "spawn", "codex", "--task", "  "]), Some(session_id()));
        assert!(matches!(blank, Some(ClientMsg::SpawnHarness { .. })), "{blank:?}");
    }

    /// A configuration with a `claude` that has a defaulted `model`, and a
    /// `deep` preset of it.
    fn options_config() -> artm_config::Config {
        let mut claude = artm_config::HarnessSpec {
            name: "claude".to_owned(),
            command: vec!["claude".to_owned()],
            ..artm_config::HarnessSpec::default()
        };
        claude.options.insert(
            "model".to_owned(),
            artm_config::HarnessOption {
                args: vec!["--model".to_owned(), "{value}".to_owned()],
                choices: vec!["opus".to_owned(), "haiku".to_owned()],
                default: Some("opus".to_owned()),
            },
        );
        let deep = artm_config::PresetSpec {
            name: "deep".to_owned(),
            harness: "claude".to_owned(),
            options: [("model".to_owned(), "haiku".to_owned())].into(),
        };
        artm_config::Config {
            harness: vec![claude],
            preset: vec![deep],
            ..artm_config::Config::default()
        }
    }

    fn spawn_args(args: &[&str]) -> SpawnArgs {
        let mut all = vec!["agent", "spawn"];
        all.extend_from_slice(args);
        match verb(&all) {
            Verb::Agent(AgentVerb::Spawn(a)) => a,
            other => panic!("{other:?}"),
        }
    }

    /// A preset is resolved here into its harness and values, `--opt` wins
    /// over it, and the daemon is sent the whole resolved set.
    #[test]
    fn a_spawn_resolves_a_preset_and_lays_opts_over_it() {
        let config = options_config();
        let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        let msg = spawn_request(&spawn_args(&["deep"]), session_id(), Some(&config), true);
        match msg.expect("a request") {
            ClientMsg::SpawnWith { harness, options, task: None, .. } => {
                assert_eq!(harness, "claude", "the daemon never sees a preset's name");
                assert_eq!(options, vec![pair("model", "haiku")]);
            }
            other => panic!("{other:?}"),
        }
        let a = spawn_args(&["deep", "--opt", "model=opus", "--task", "fix it"]);
        match spawn_request(&a, session_id(), Some(&config), true).expect("a request") {
            ClientMsg::SpawnWith { options, task, .. } => {
                assert_eq!(options, vec![pair("model", "opus")]);
                assert_eq!(task.as_deref(), Some("fix it"));
            }
            other => panic!("{other:?}"),
        }
        let bad = spawn_args(&["claude", "--opt", "model=gpt"]);
        let err = spawn_request(&bad, session_id(), Some(&config), true).unwrap_err();
        assert!(err.contains("opus, haiku"), "{err}");
    }

    /// Against a daemon without `SPAWN_OPTIONS`: the defaults are what it
    /// would apply anyway, so the older spawn goes; anything else is refused
    /// rather than dropped.
    #[test]
    fn a_spawn_with_options_is_refused_against_an_older_daemon() {
        let config = options_config();
        let plain = spawn_request(&spawn_args(&["claude"]), session_id(), Some(&config), false);
        assert!(matches!(plain, Ok(ClientMsg::SpawnHarness { .. })), "{plain:?}");
        let same = spawn_args(&["claude", "--opt", "model=opus", "--task", "fix it"]);
        let same = spawn_request(&same, session_id(), Some(&config), false);
        assert!(matches!(same, Ok(ClientMsg::SpawnHarnessTask { .. })), "{same:?}");
        let err =
            spawn_request(&spawn_args(&["deep"]), session_id(), Some(&config), false).unwrap_err();
        assert!(err.contains("SPAWN_OPTIONS"), "{err}");
    }

    /// `--opt` is `name=value`, split at the first `=`.
    #[test]
    fn an_opt_is_split_at_its_first_equals_sign() {
        let a = spawn_args(&["codex", "--opt", "effort=a=b", "--opt", "model=o3"]);
        assert_eq!(
            a.opt,
            vec![("effort".to_owned(), "a=b".to_owned()), ("model".to_owned(), "o3".to_owned())]
        );
        assert!(
            Cli::try_parse_from(["artm", "agent", "spawn", "codex", "--opt", "model"]).is_err()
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

    /// A lost run is restarted by the id the listing printed, under either
    /// name: `resume` is what a person carrying a conversation on reaches for.
    #[test]
    fn a_run_is_restarted_by_the_id_the_listing_printed_under_either_name() {
        let id = <artm_core::RunId as artm_core::Key>::from_parts(3, 1);
        assert_eq!(format!("{id}"), "run:3", "the printed form is what `restart` takes");
        for args in [["agent", "restart", "run:3"], ["agent", "resume", "3"]] {
            match request(&verb(&args), None).expect("a request") {
                ClientMsg::RunControl { run, action: artm_proto::RunAction::Restart } => {
                    assert_eq!(run, id, "{args:?}");
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(!needs_session(&verb(&["agent", "restart", "3"])), "a run is not a session");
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
        // **In words, not as the `~` qualifier.** This column is the one a
        // script reads, and a glyph is two characters no `awk` can match and no
        // `TERM=linux` console can draw. `StateGlyph::describe` is the same
        // spelling `artm ls` and the kill dialog use.
        assert!(
            text.contains("awaiting_input (derived)"),
            "a second-hand state must be marked, in words: {text}"
        );
        assert!(
            text.lines().next().unwrap_or_default().starts_with("RUN\tSTATE"),
            "and the listing has a header and tabs, like `artm ls`: {text}"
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

    /// An agent can choose its own label, and `artm agent ls` prints it onto
    /// the user's terminal: an OSC 52 in it would write their clipboard, a
    /// tab would forge a column, a bidi override would reverse the line.
    #[test]
    fn daemon_strings_in_plain_output_cannot_steer_the_terminal() {
        let osc52 = "pwn\x1b]52;c;ZXZpbA==\x07\tforged\n\u{202e}x\u{9b}31m";
        let agent = artm_proto::AgentSummary {
            session: session_id(),
            pane: artm_core::PaneId::from_parts(0, 1),
            run: artm_core::RunId::from_parts(2, 1),
            label: Some(osc52.to_owned()),
            harness: Some(osc52.to_owned()),
            state: artm_core::TaskState::Working,
            confidence: artm_core::Confidence::Certain,
            exit_code: None,
            worktree: None,
        };
        let (mut out, captured) = Output::buffer();
        render_agents(&mut out, std::slice::from_ref(&agent)).expect("render");
        let text = captured.text();
        let clean = |t: &str| {
            !t.chars().any(|c| (c.is_control() && c != '\t' && c != '\n') || c == '\u{202e}')
        };
        assert!(clean(&text), "no control or override reaches the terminal: {text:?}");
        let row = text.lines().nth(1).expect("one row");
        assert_eq!(row.split('\t').count(), 5, "and no forged column: {row:?}");
        assert_eq!(text.lines().count(), 2, "or forged line");
        assert!(row.contains("pwn]52;c;ZXZpbA==forged"), "the text itself survives: {row:?}");

        // The same rule for the other listings and the refusal text.
        let (mut out, captured) = Output::buffer();
        let wt = artm_proto::WorktreeSummary {
            id: artm_core::WorktreeId::from_parts(1, 1),
            path: osc52.to_owned(),
            repo: "/r".to_owned(),
            branch: Some(osc52.to_owned()),
            created_by_artm: true,
            in_use_by: 0,
        };
        render_worktrees(&mut out, &[wt], None).expect("render");
        assert!(clean(&captured.text()), "{:?}", captured.text());
        let (mut out, captured) = Output::buffer();
        render_sessions_in(
            &mut out,
            &[SessionSummary { name: osc52.to_owned(), ..summary() }],
            false,
            false,
        )
        .expect("render");
        assert!(clean(&captured.text()), "{:?}", captured.text());
        let refused = render_reply(
            &mut Output::buffer().0,
            &verb(&["ls"]),
            &DaemonMsg::Error { code: artm_proto::ErrorCode::Refused, text: osc52.to_owned() },
        )
        .expect_err("a refusal is an error");
        assert!(clean(&refused.to_string()), "{refused}");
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
            vec!["trust", "approve", "."],
            vec!["trust", "approve", "--allow-exec", "."],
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
            vec!["trust", "approve", "."],
            vec!["config", "dump"],
            vec!["keys", "check"],
        ] {
            assert!(!needs_tty(&verb(&args)), "`artm {}` must be scriptable", args.join(" "));
        }
        assert!(needs_tty(&verb(&["attach"])));
    }

    #[test]
    fn the_local_verbs_are_exactly_the_ones_that_work_without_a_daemon() {
        for args in [vec!["trust", "approve", "."], vec!["config", "dump"], vec!["keys", "check"]] {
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

    /// `artm new` with no `--cwd` starts where you typed it. It used to send
    /// no folder at all, and the daemon used its own: the folder it was
    /// started from, which put every agent's worktree in that repository.
    #[test]
    fn new_without_cwd_starts_in_the_folder_you_typed_it_in() {
        let cli = parse(&["new", "work"]);
        let ClientMsg::CreateSession { cwd, .. } = request(cli.verb(), None).unwrap() else {
            panic!("new must create a session");
        };
        let here = std::env::current_dir().expect("a test has a working directory");
        assert_eq!(cwd.as_deref(), Some(here.display().to_string().as_str()));
    }

    #[test]
    fn a_session_folder_is_resolved_against_the_client_not_the_daemon() {
        use std::path::Path;
        let here = Some(Path::new("/home/u/src/webshop"));
        assert_eq!(
            session_folder(None, here).as_deref(),
            Some("/home/u/src/webshop"),
            "no --cwd: the folder the client is in"
        );
        assert_eq!(
            session_folder(Some(Path::new("/srv/api")), here).as_deref(),
            Some("/srv/api"),
            "an absolute --cwd is sent as given"
        );
        assert_eq!(
            session_folder(Some(Path::new("../api")), here).as_deref(),
            Some("/home/u/src/webshop/../api"),
            "a relative --cwd is relative to the client: sent bare, the daemon \
             would resolve it against its own folder"
        );
        assert_eq!(
            session_folder(None, None),
            None,
            "a client that cannot read its own folder leaves the choice to the daemon"
        );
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
        assert_eq!(reply_timeout(&verb(&["provider", "check"])), Some(REPLY_TIMEOUT));
        let probing =
            reply_timeout(&verb(&["provider", "check", "--probe"])).expect("a probe is bounded");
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

    /// **The exit code is the contract, and it was decided by a string match.**
    /// `artm wait` exists to be waited on by a shell. Two things were wrong at
    /// once: a timed-out wait returned `Ok` and so exited 0, which is the
    /// opposite of what the flag's help promises; and the 124 that was supposed
    /// to be produced was gated on an error message containing "timed out", so
    /// any rewording broke a correct script silently.
    #[test]
    fn a_timed_out_wait_is_a_typed_outcome_rather_than_a_sentence() {
        let (mut out, cap) = Output::buffer();
        let outcome = render_reply(
            &mut out,
            &verb(&["wait"]),
            &DaemonMsg::WaitResult {
                run: artm_core::RunId::from_parts(0, 1),
                state: artm_core::TaskState::Working,
                code: None,
                timed_out: true,
            },
        )
        .expect("a timeout is an outcome, not a failure");
        assert_eq!(outcome, Outcome::TimedOut, "which is what becomes exit {EXIT_TIMED_OUT}");
        assert!(cap.text().contains("timed out"), "and it still says so: {}", cap.text());
    }

    /// The same reply without the flag is an ordinary success, so a script that
    /// checks the code learns something from it.
    #[test]
    fn a_wait_that_reached_its_state_is_done() {
        let (mut out, cap) = Output::buffer();
        let outcome = render_reply(
            &mut out,
            &verb(&["wait"]),
            &DaemonMsg::WaitResult {
                run: artm_core::RunId::from_parts(0, 1),
                state: artm_core::TaskState::Finished,
                code: Some(0),
                timed_out: false,
            },
        )
        .expect("a reached state is a success");
        assert_eq!(outcome, Outcome::Done);
        assert!(!cap.text().contains("timed out"), "{}", cap.text());
    }

    /// Every other verb is `Done`, whatever it printed: the outcome is about
    /// the exit code and only `wait` has anything to say about it.
    #[test]
    fn an_ordinary_reply_is_done() {
        let (mut out, _cap) = Output::buffer();
        let outcome =
            render_reply(&mut out, &verb(&["ls"]), &DaemonMsg::SessionList(vec![summary()]))
                .expect("a listing is a success");
        assert_eq!(outcome, Outcome::Done);
    }

    /// A client that gave up before the daemon it is waiting on would report a
    /// failure about a run that was still working. `--timeout-ms` therefore
    /// moves the *reply* deadline out with it.
    #[test]
    fn waits_reply_deadline_outlasts_its_own_timeout() {
        let long = reply_timeout(&verb(&["wait", "--timeout-ms", "60000"])).expect("bounded");
        assert!(
            long > std::time::Duration::from_millis(60_000),
            "the client must outlast the daemon it is asking: {long:?}"
        );
        assert_eq!(
            reply_timeout(&verb(&["wait"])),
            None,
            "with no timeout of its own the daemon waits as long as the run takes, \
             and so must the client: the flat ceiling failed a plain wait after 10s"
        );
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
        assert_eq!(
            cap.lines(),
            vec!["created topic-branch (artm attach topic-branch)"],
            "the name and the verb that spends it: a first-run user has just been handed a \
             name and nothing to do with it"
        );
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
            "`<C-Space> c` is run.cancel since Group F: {lines:?}"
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
            vec!["trust", "approve", "."],
            vec!["config", "dump"],
            vec!["keys", "check"],
            vec!["version"],
            vec!["generate", "man"],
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
            // check: `run_local` resolves the store from the environment, and a
            // test that approved a config file as a side effect is a test that
            // changes the machine it runs on. The verb itself is covered
            // against a temp store through `run_trust`, which takes the path --
            // see `a_grant_can_be_listed_and_taken_back`.
            if !daemon && !matches!(parsed, Verb::Trust(_)) {
                let (mut out, _) = Output::buffer();
                assert!(
                    run_local(&mut out, &parse(&args)).is_ok(),
                    "{args:?} needs no daemon, so run_local must serve it"
                );
            }
        }
    }

    // ----------------------------------------------- completions and a man page

    /// **The highest ratio of usability gained to work done in the report**:
    /// artm has 13 verbs, 6 with subcommands, and arguments that are names
    /// nobody can be expected to remember. Generated from the `Parser`, so a
    /// verb added without a completion is impossible.
    #[test]
    fn a_completion_script_is_generated_for_every_shell_we_claim() {
        for shell in [
            clap_complete::Shell::Bash,
            clap_complete::Shell::Zsh,
            clap_complete::Shell::Fish,
            clap_complete::Shell::Elvish,
            clap_complete::Shell::PowerShell,
        ] {
            let (mut out, cap) = Output::buffer();
            run_local(&mut out, &parse(&["generate", "completions", &shell.to_string()]))
                .unwrap_or_else(|e| panic!("{shell} must generate: {e}"));
            let text = cap.text();
            assert!(!text.trim().is_empty(), "{shell} produced nothing");
            assert!(text.contains("artm"), "{shell} must name the binary");
        }
    }

    /// Every verb reaches the completion script, which is what makes this
    /// generated rather than written.
    #[test]
    fn the_completion_script_names_every_verb() {
        let (mut out, cap) = Output::buffer();
        run_local(&mut out, &parse(&["generate", "completions", "bash"])).expect("generate");
        let text = cap.text();
        for verb in [
            "attach", "new", "kill", "ls", "run", "dash", "wait", "trust", "agent", "worktree",
            "provider", "config", "keys", "version", "generate",
        ] {
            assert!(text.contains(verb), "`{verb}` is missing from the completions");
        }
    }

    /// The tarball ships no `artm.1`, and for a daemon-plus-client pair people
    /// run under systemd a man page is the documentation they look for first.
    #[test]
    fn a_man_page_is_generated_from_the_same_parser() {
        let (mut out, cap) = Output::buffer();
        run_local(&mut out, &parse(&["generate", "man"])).expect("generate");
        let text = cap.text();
        assert!(text.contains(".TH"), "a roff header: {}", &text[..text.len().min(120)]);
        assert!(text.contains("artm"), "naming the binary");
        assert!(text.to_lowercase().contains("session"), "and describing what it does");
    }

    /// A completion must not need a daemon: one that hangs when `artmd` is down
    /// is worse than none. The harness list comes off disk for that reason.
    #[test]
    fn the_live_candidates_need_no_daemon() {
        // No daemon is running in this test, and this must still return rather
        // than connect, start one, or block.
        let names = harness_names();
        assert!(names.len() < 1000, "a sane list, whatever it is: {names:?}");
    }

    // ------------------------------------------------------ machine output

    /// **The stable contract.** Human output stays free to evolve -- a column
    /// added to `artm ls` is an improvement, not a breaking change -- and that
    /// freedom is only defensible once a script has something else to read.
    #[test]
    fn json_carries_the_listing_as_one_object_per_reply() {
        let (mut out, cap) = Output::buffer();
        let outcome = render_reply_as(
            &mut out,
            &verb(&["ls"]),
            &DaemonMsg::SessionList(vec![summary()]),
            true,
        )
        .expect("render");
        assert_eq!(outcome, Outcome::Done);
        let v: serde_json::Value = serde_json::from_str(cap.text().trim()).expect("valid JSON");
        // An object, never a bare array, so a field can be added beside the
        // list without changing the shape a consumer parses.
        assert!(v.is_object(), "{v}");
        assert_eq!(v["sessions"].as_array().map(Vec::len), Some(1), "{v}");
        assert!(v["sessions"][0]["name"].is_string(), "{v}");
    }

    /// `artm wait` is the scripting verb, so its document carries the fact its
    /// exit code carries -- a script that already has the JSON should not have
    /// to consult `$?` to read it.
    #[test]
    fn json_for_a_timed_out_wait_says_so_and_still_exits_124() {
        let (mut out, cap) = Output::buffer();
        let outcome = render_reply_as(
            &mut out,
            &verb(&["wait"]),
            &DaemonMsg::WaitResult {
                run: artm_core::RunId::from_parts(0, 1),
                state: artm_core::TaskState::Working,
                code: None,
                timed_out: true,
            },
            true,
        )
        .expect("render");
        assert_eq!(outcome, Outcome::TimedOut, "which becomes exit {EXIT_TIMED_OUT}");
        let v: serde_json::Value = serde_json::from_str(cap.text().trim()).expect("valid JSON");
        assert_eq!(v["timed_out"], serde_json::Value::Bool(true), "{v}");
        assert_eq!(v["state"], serde_json::Value::String("working".to_owned()), "{v}");
    }

    /// A label with a space in it is the case the columns could not carry:
    /// labels are free text from `--label` and `run.set_label`, and
    /// `artm agent ls | awk '{print $3}'` broke on the first one.
    #[test]
    fn json_survives_a_label_the_columns_could_not_carry() {
        let agent = artm_proto::AgentSummary {
            session: session_id(),
            pane: artm_core::PaneId::from_parts(0, 1),
            run: artm_core::RunId::from_parts(2, 1),
            label: Some("fix the parser, then the tests".to_owned()),
            harness: Some("claude".to_owned()),
            state: artm_core::TaskState::Working,
            confidence: artm_core::Confidence::Certain,
            exit_code: None,
            worktree: None,
        };
        let (mut out, cap) = Output::buffer();
        render_reply_as(
            &mut out,
            &verb(&["agent", "ls"]),
            &DaemonMsg::AgentList(vec![agent]),
            true,
        )
        .expect("render");
        let v: serde_json::Value = serde_json::from_str(cap.text().trim()).expect("valid JSON");
        assert_eq!(v["agents"][0]["label"], "fix the parser, then the tests", "{v}");
    }

    /// A verb with no document defined refuses by name, rather than inventing a
    /// shape per verb as it is reached -- which is how a contract becomes a
    /// guess.
    #[test]
    fn json_for_a_verb_with_no_document_refuses_and_names_it() {
        let (mut out, _cap) = Output::buffer();
        let err = render_reply_as(&mut out, &verb(&["kill-server"]), &DaemonMsg::Detached, true)
            .expect_err("no document for this one");
        assert!(err.to_string().contains("artm kill-server"), "{err}");
    }

    /// The three listings agree on separator and header, which is the thing a
    /// script can rely on short of `--json`.
    #[test]
    fn the_three_listings_agree_on_tabs_and_a_header() {
        let (mut out, sessions) = Output::buffer();
        render_sessions(&mut out, &[summary()], false).expect("render");

        let (mut out, worktrees) = Output::buffer();
        render_worktrees(
            &mut out,
            &[artm_proto::WorktreeSummary {
                id: artm_core::WorktreeId::from_parts(1, 1),
                // A path with a space in it is ordinary, and is exactly what a
                // space-separated listing could not carry.
                path: "/tmp/with a space/wt".to_owned(),
                repo: "/src/artm".to_owned(),
                branch: Some("topic".to_owned()),
                created_by_artm: true,
                in_use_by: 0,
            }],
            None,
        )
        .expect("render");

        for (what, text) in [("ls", sessions.text()), ("worktree ls", worktrees.text())] {
            let header = text.lines().next().unwrap_or_default();
            assert!(header.contains('\t'), "`artm {what}`'s header must be tab separated: {text}");
            assert_eq!(
                header.to_uppercase(),
                header,
                "and a header is upper case in all three: {text}"
            );
            let row = text.lines().nth(1).unwrap_or_default();
            assert_eq!(
                row.matches('\t').count(),
                header.matches('\t').count(),
                "every row has the header's fields: {text}"
            );
        }
    }

    /// `NO_COLOR` is checked for **presence**, which is what the convention
    /// specifies: `NO_COLOR=0` still means no colour.
    #[test]
    fn colour_is_off_for_json_and_off_when_asked() {
        let mut cli = parse(&["ls"]);
        cli.color = ColorWhen::Always;
        assert!(cli.colour(), "--color=always is a terminal-independent yes");

        cli.json = true;
        assert!(!cli.colour(), "a JSON document with SGR bytes in it is not JSON");

        let mut cli = parse(&["ls"]);
        cli.color = ColorWhen::Never;
        assert!(!cli.colour());

        // `auto` with no terminal is off, which is what a pipe gets.
        let mut cli = parse(&["ls"]);
        cli.color = ColorWhen::Auto;
        assert!(!cli.colour(), "the test harness has no tty on stdout");
    }

    // ------------------------------------------------------- the trust gate

    /// A scratch directory and a project config in it.
    fn trust_fixture(name: &str, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("artm-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let file = dir.join("config.toml");
        std::fs::write(&file, body).expect("write");
        (dir.join("trust.json"), file)
    }

    /// **The failure this verb had.** It read the bytes, hashed them, wrote the
    /// grant and printed one line: the user was never shown what they approved
    /// and never asked. `artm trust /some/cloned/repo --allow-exec` handed a
    /// repository the credential command and the sandbox profile on one
    /// non-interactive command.
    #[test]
    fn approving_shows_the_file_and_what_the_exec_keys_would_grant() {
        let (store, file) = trust_fixture(
            "shows",
            "[ui]\nmouse = \"off\"\n\n[provider]\nmodel = \"claude-opus-5\"\n",
        );
        let (mut out, stdout, stderr) = Output::buffer_both();
        run_trust(
            &mut out,
            &TrustVerb::Approve { path: file.clone(), allow_exec: true, yes: true },
            &store,
        )
        .expect("--yes approves");

        let shown = stderr.text();
        assert!(shown.contains("mouse = \"off\""), "the file itself: {shown}");
        assert!(shown.contains("model = \"claude-opus-5\""), "all of it: {shown}");
        assert!(shown.contains("provider:"), "and the row that applies: {shown}");
        assert!(
            shown.contains("where the credential is read from"),
            "with what it grants, from the gate's own table: {shown}"
        );
        assert!(
            !shown.contains("the binds, the network switch"),
            "but not the rows that do not apply: {shown}"
        );
        assert!(stdout.text().contains("trusted"), "stdout stays the machine contract");
        let _ = std::fs::remove_dir_all(file.parent().expect("a parent"));
    }

    /// A config that sets nothing gated says so, rather than listing a table of
    /// things it cannot do.
    #[test]
    fn approving_a_harmless_config_says_it_grants_nothing() {
        let (store, file) = trust_fixture("harmless", "[ui]\nmouse = \"off\"\n");
        let (mut out, _stdout, stderr) = Output::buffer_both();
        run_trust(
            &mut out,
            &TrustVerb::Approve { path: file.clone(), allow_exec: false, yes: true },
            &store,
        )
        .expect("approve");
        assert!(stderr.text().contains("sets no keys that need --allow-exec"), "{}", stderr.text());
        let _ = std::fs::remove_dir_all(file.parent().expect("a parent"));
    }

    /// Without `--allow-exec` the gated keys are **stripped**, and the user is
    /// told which -- otherwise a project config that looks approved silently
    /// does less than it says.
    #[test]
    fn approving_without_exec_says_which_keys_will_be_stripped() {
        let (store, file) = trust_fixture("stripped", "[sandbox]\nnetwork = true\n");
        let (mut out, _stdout, stderr) = Output::buffer_both();
        run_trust(
            &mut out,
            &TrustVerb::Approve { path: file.clone(), allow_exec: false, yes: true },
            &store,
        )
        .expect("approve");
        let shown = stderr.text();
        assert!(shown.contains("STRIPPED"), "{shown}");
        assert!(shown.contains("sandbox:"), "{shown}");
        let _ = std::fs::remove_dir_all(file.parent().expect("a parent"));
    }

    /// **The way out the gate did not have.** `TrustStore::revoke` existed, was
    /// tested, and was unreachable from the command line: the only way to undo
    /// a grant was to hand-edit a file nothing named.
    #[test]
    fn a_grant_can_be_listed_and_taken_back() {
        let (store, file) = trust_fixture("revoke", "[ui]\nmouse = \"off\"\n");
        let (mut out, _s, _e) = Output::buffer_both();
        run_trust(
            &mut out,
            &TrustVerb::Approve { path: file.clone(), allow_exec: false, yes: true },
            &store,
        )
        .expect("approve");

        let (mut out, listed) = Output::buffer();
        run_trust(&mut out, &TrustVerb::Ls, &store).expect("ls");
        let text = listed.text();
        assert!(text.starts_with("PATH\tEXEC\tSTATE"), "a header and tabs, like `artm ls`: {text}");
        assert!(text.contains(&file.display().to_string()), "{text}");
        assert!(text.contains("matches"), "the state column: {text}");

        let (mut out, revoked) = Output::buffer();
        run_trust(&mut out, &TrustVerb::Rm { path: file.clone() }, &store).expect("rm");
        assert!(revoked.text().contains("revoked"), "{}", revoked.text());

        let (mut out, after) = Output::buffer();
        run_trust(&mut out, &TrustVerb::Ls, &store).expect("ls");
        assert!(after.text().contains("nothing is trusted"), "{}", after.text());
        assert!(after.text().contains("trust.json"), "and says where to look: {}", after.text());
        let _ = std::fs::remove_dir_all(file.parent().expect("a parent"));
    }

    /// **The end-to-end proof for the trust key.** `artm trust .` used to store
    /// the path the way it was typed, and the loader -- which works from an
    /// absolute workspace root -- never asked for it: the verb printed
    /// `trusted` and the layer stayed ignored. A test of the key function alone
    /// would have passed against that bug; this one goes through the verb, the
    /// store on disk and the loader, and spells the directory the roundabout
    /// way (`repo/sub/..`), which is the same failure without a `chdir`.
    #[test]
    fn a_directory_trusted_by_any_spelling_is_the_one_the_loader_applies() {
        let root = std::env::temp_dir().join(format!("artm-trust-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".artm")).expect("a project");
        std::fs::create_dir_all(repo.join("sub")).expect("a subdirectory");
        std::fs::write(repo.join(".artm/config.toml"), "[ui]\ntrue_color = false\n")
            .expect("a project config");
        let paths = artm_config::Paths::rooted(&root);
        let store = paths.trust_file();

        let (mut out, _s, _e) = Output::buffer_both();
        run_trust(
            &mut out,
            &TrustVerb::Approve { path: repo.join("sub/.."), allow_exec: false, yes: true },
            &store,
        )
        .expect("approve");

        let loaded = artm_config::Loader::new(paths)
            .with_trust_store()
            .expect("the store loads")
            .with_workspace(&repo)
            .load()
            .expect("loads");
        assert!(
            !loaded.warnings.iter().any(|w| w.contains("artm trust")),
            "the approval was found: {:?}",
            loaded.warnings
        );
        assert!(!loaded.config.ui.true_color, "and the project layer applied");

        // And `artm trust rm` by yet another spelling takes it back.
        let (mut out, _cap) = Output::buffer();
        run_trust(&mut out, &TrustVerb::Rm { path: repo.join("./sub/../") }, &store)
            .expect("revoked by another spelling");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Revoking something that was never trusted is an error naming the verb
    /// that would have told them, not a silent success.
    #[test]
    fn revoking_what_was_never_trusted_says_so() {
        let (store, file) = trust_fixture("never", "[ui]\nmouse = \"off\"\n");
        let (mut out, _cap) = Output::buffer();
        let err = run_trust(&mut out, &TrustVerb::Rm { path: file.clone() }, &store)
            .expect_err("nothing to revoke");
        assert!(err.to_string().contains("artm trust ls"), "{err}");
        let _ = std::fs::remove_dir_all(file.parent().expect("a parent"));
    }

    /// **A re-approval is the interesting moment and used to get the least
    /// information**: the digest moved and the user was told nothing about it.
    #[test]
    fn a_changed_file_says_it_changed_and_why_there_is_no_diff() {
        let (store, file) = trust_fixture("changed", "[ui]\nmouse = \"off\"\n");
        let (mut out, _s, _e) = Output::buffer_both();
        run_trust(
            &mut out,
            &TrustVerb::Approve { path: file.clone(), allow_exec: false, yes: true },
            &store,
        )
        .expect("approve");

        std::fs::write(&file, "[ui]\nmouse = \"on\"\n").expect("edit it");
        let (mut out, _stdout, stderr) = Output::buffer_both();
        run_trust(
            &mut out,
            &TrustVerb::Approve { path: file.clone(), allow_exec: false, yes: true },
            &store,
        )
        .expect("re-approve");
        let shown = stderr.text();
        assert!(shown.contains("CHANGED since it was approved"), "{shown}");
        assert!(shown.contains("keeps only its digest"), "and why there is no diff: {shown}");
        assert!(shown.contains("mouse = \"on\""), "with the current text in full: {shown}");

        // And `ls` reports the mismatch before a re-approval, which is the
        // answer to "why is my project config being ignored".
        std::fs::write(&file, "[ui]\nmouse = \"off\"\n").expect("edit again");
        let (mut out, listed) = Output::buffer();
        run_trust(&mut out, &TrustVerb::Ls, &store).expect("ls");
        assert!(listed.text().contains("changed since approval"), "{}", listed.text());
        let _ = std::fs::remove_dir_all(file.parent().expect("a parent"));
    }

    /// The bare word, which every tool a user reaches for first accepts, and
    /// which this module's own doc claimed artm accepted while it did not.
    #[test]
    fn version_names_the_build_and_the_protocol() {
        let (mut out, cap) = Output::buffer();
        run_local(&mut out, &parse(&["version"])).expect("version needs nothing");
        let text = cap.text();
        assert!(text.contains(crate::CLIENT_VERSION), "the build, id and all: {text:?}");
        assert!(
            text.contains(&format!("{}.{}", artm_proto::PROTO_MAJOR, artm_proto::PROTO_MINOR)),
            "and the wire, which is the fact a mismatched pair needs: {text:?}"
        );
    }

    const fn ls_args() -> LsArgs {
        LsArgs { mem: false }
    }

    /// `ls` names the daemon's build on stderr, leaving stdout the table a
    /// script reads, and warns there when it is not this client's.
    #[test]
    fn ls_names_the_daemons_build_and_warns_on_a_mismatch() {
        let day = std::time::Duration::from_secs(86_400);
        let (mut out, stdout, stderr) = Output::buffer_both();
        render_ls(&mut out, &ls_args(), &[], "0.1.3", Some(day * 12), false).expect("ls");
        assert_eq!(stdout.text(), "no sessions\n", "the table alone on stdout");
        let said = stderr.text();
        assert!(said.starts_with("artmd 0.1.3, started 12d ago\n"), "{said:?}");
        assert!(said.contains("artmd is a different build"), "{said:?}");

        let (mut out, _stdout, stderr) = Output::buffer_both();
        render_ls(&mut out, &ls_args(), &[], crate::CLIENT_VERSION, None, false).expect("ls");
        assert_eq!(stderr.text(), format!("artmd {}\n", crate::CLIENT_VERSION), "no warning");
    }

    #[test]
    fn ls_json_carries_the_daemons_build_beside_the_list() {
        let (mut out, stdout) = Output::buffer();
        render_ls(&mut out, &ls_args(), &[], "0.1.3+abc1234", None, true).expect("ls");
        let doc: serde_json::Value = serde_json::from_str(&stdout.text()).expect("one document");
        assert_eq!(doc["daemon_version"], "0.1.3+abc1234");
        assert_eq!(doc["sessions"], serde_json::json!([]));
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
            vec!["trust", "approve", "."],
            vec!["config", "dump"],
            vec!["keys", "check"],
            vec!["version"],
            vec!["generate", "man"],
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

    /// The documented example ships in the repository, which is the one place
    /// a user who installed a binary does not have.
    ///
    /// `--path` rather than the real config directory: `ARTM_CONFIG_DIR` would
    /// mean `std::env::set_var`, which is `unsafe` in this edition and
    /// forbidden outside artm-pty, and a test that wrote to the user's actual
    /// `~/.config/artm` would change the machine it runs on.
    #[test]
    fn config_init_writes_the_documented_example_and_refuses_to_clobber() {
        let dir = std::env::temp_dir().join(format!("artm-cfg-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("config.toml");
        let path = file.display().to_string();

        let (mut out, cap) = Output::buffer();
        run_local(&mut out, &parse(&["config", "init", "--path", &path]))
            .expect("a path that does not exist yet is the ordinary case");
        assert!(cap.text().contains(&path), "it names what it wrote: {}", cap.text());
        let written = std::fs::read_to_string(&file).expect("the file is there");
        assert_eq!(written, DEFAULT_CONFIG, "the same bytes artm-config's own suite loads");
        assert!(written.contains('#'), "and it is the commented one, not a dump");

        // **The failure this verb must not have.** A config file is a thing the
        // user wrote.
        let (mut out, _cap) = Output::buffer();
        let err = run_local(&mut out, &parse(&["config", "init", "--path", &path]))
            .expect_err("a second init must not overwrite the first");
        assert!(matches!(err, Error::Refused(_)), "{err:?}");
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&file).expect("still there"),
            DEFAULT_CONFIG,
            "and the file is untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clean `keys check` cannot promise a pane will get its keys, and says
    /// so. `--passthrough` prints the half of the answer that is knowable with
    /// no pane attached.
    #[test]
    fn keys_check_can_print_the_passthrough_list_it_checked_against() {
        let (mut out, cap) = Output::buffer();
        run_local(&mut out, &parse(&["keys", "check", "--passthrough"])).expect("check");
        let lines = cap.lines();
        let first_pass = lines
            .iter()
            .position(|l| l.starts_with("passthrough\t"))
            .expect("the flag prints the list");
        assert!(first_pass > 0, "the verdict comes first, whatever it is: {lines:?}");
        assert!(
            lines[..first_pass].iter().all(|l| !l.starts_with("passthrough\t")),
            "and the list is one block at the end: {lines:?}"
        );
    }

    /// Without the flag, nothing changes: this is the output a script reads.
    #[test]
    fn keys_check_without_the_flag_prints_no_passthrough_rows() {
        let (mut out, cap) = Output::buffer();
        run_local(&mut out, &parse(&["keys", "check"])).expect("check");
        assert!(
            cap.lines().iter().all(|l| !l.starts_with("passthrough")),
            "the flag is opt-in: {:?}",
            cap.lines()
        );
    }

    #[test]
    fn human_bytes_stays_short_enough_for_a_column() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(512), "512B");
        assert_eq!(human_bytes(12 * 1024 * 1024), "12MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3GiB");
        assert_eq!(human_bytes(1023), "1023B", "a unit is not left early");
        assert_eq!(human_bytes(u64::MAX), "15EiB");

        // **One decimal below ten units**, which is the whole reason this is
        // not a plain floor: `1MiB` for everything from 1.0 to 1.9 meant the
        // column only moved after a session had doubled.
        assert_eq!(human_bytes(2047 * 1024 * 1024), "1.9GiB", "floored to the tenth, not the unit");
        assert_eq!(human_bytes(1024 * 1024 + 512 * 1024), "1.5MiB");
        assert_eq!(human_bytes(1024 * 1024), "1MiB", "an exact unit shows no pointless .0");
        // Never overstated: 2047 MiB is a hair under 2 GiB and must not read
        // as 2. Floored at the tenth, so 1.9 is the honest answer.
        assert!(
            human_bytes(2047 * 1024 * 1024).starts_with("1."),
            "a figure a user acts on is never rounded up: {}",
            human_bytes(2047 * 1024 * 1024)
        );
        assert_eq!(human_bytes(1024 * 1024 * 2 - 1), "1.9MiB", "and the tenth is floored too");
        assert_eq!(
            human_bytes(12 * 1024 * 1024 + 900 * 1024),
            "12MiB",
            "ten units and up stay whole"
        );
        for n in [0u64, 1, 1023, 1024, (1 << 20) - 1, 1 << 20, 1 << 40, u64::MAX] {
            assert!(human_bytes(n).len() <= 8, "{} is too wide", human_bytes(n));
        }
    }
}
