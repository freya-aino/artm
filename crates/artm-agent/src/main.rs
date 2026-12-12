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
use artm_core::{Error, Result, Size};
use artm_provider::AnthropicProvider;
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
    // First, and not as an afterthought: this program's interface is a chat, so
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
    let loaded =
        artm_config::Loader::new(artm_config::Paths::from_env()).with_trust_store()?.load()?;
    let settings = RunSettings::from_config(&loaded.config);
    let credential = artm_run::resolve_credential(&loaded.config.provider.credential)?;
    let anthropic = artm_run::settings::anthropic_config(&loaded.config.provider)?;

    let here = cli.cwd.clone().unwrap_or(std::env::current_dir().map_err(Error::Io)?);
    let mut notes = Vec::new();
    let worktree = if cli.no_worktree && cli.branch.is_none() {
        notes.push(format!("working in {} — no worktree of its own", here.display()));
        here.clone()
    } else {
        let branch = cli.branch.clone().unwrap_or_else(|| default_branch(&loaded));
        let path = make_worktree(&loaded, &here, &branch)?;
        notes.push(format!("worktree {} on {branch}", path.display()));
        path
    };

    let requirement = if cli.no_sandbox {
        notes.push("no sandbox: this agent's commands reach your machine".to_owned());
        artm_sandbox::Requirement::Disabled
    } else {
        match loaded.config.sandbox.profile {
            artm_config::SandboxProfile::None => artm_sandbox::Requirement::Disabled,
            artm_config::SandboxProfile::Bubblewrap => artm_sandbox::Requirement::Preferred,
        }
    };
    let backend = artm_sandbox::detect(requirement)?;
    notes.push(format!("sandbox: {}", backend.name()));

    let run_id = artm_core::Key::from_parts(std::process::id(), 1);
    let run_dir = loaded.paths.run_dir(&format!("{}", std::process::id()));
    let size = measure()?;
    let launched =
        artm_run::plan_shell(&worktree, &run_dir, &settings, None, size.cols, backend.as_ref())?;

    let reporter = Reporter::from_env(&loaded.paths.runtime, &cli.socket);
    if reporter.is_inside_artm() {
        notes.push("inside artm: this agent will report what it is doing".to_owned());
    }

    let task = cli.task.join(" ");
    let task = (!task.trim().is_empty()).then_some(task);

    // ---- the terminal is ours from here, and must be given back ----
    let _permission = artm_term::RealTerminal::claim_from_main();
    let guard = artm_term::TtyGuard::enter_raw(dup(rustix::stdio::stdin())?)?;
    let caps = artm_term::TermCaps::from_env();
    let frames = std::fs::File::from(dup(guard.fd())?);
    let mut backend = artm_term::AnsiBackend::new(frames, size, caps);

    let result = (|| -> Result<()> {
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
                Assembly {
                    settings,
                    anthropic,
                    credential,
                    plan: launched.plan,
                    spec: launched.spec,
                    ctl: Some(launched.ctl),
                    run_id,
                    size,
                },
                reporter,
            ),
        )
    })();

    let restored = guard.restore();
    result?;
    restored
}

/// Everything the loop needs that the terminal does not.
///
/// `ctl` is an `Option` because the control FIFO is an `OwnedFd` that cannot be
/// cloned and belongs to the one shell this process forks: taking it is how
/// "one agent per process" is enforced by the types rather than by a comment.
struct Assembly {
    settings: RunSettings,
    anthropic: artm_provider::AnthropicConfig,
    credential: artm_provider::Credential,
    plan: artm_shell::ShellPlan,
    spec: artm_sandbox::LaunchSpec,
    ctl: Option<std::os::fd::OwnedFd>,
    run_id: artm_core::RunId,
    size: Size,
}

/// A started agent, as the interface holds it.
struct Agent {
    control: mpsc::UnboundedSender<Control>,
    updates: mpsc::UnboundedReceiver<Update>,
}

/// The chat, until the user leaves or the agent stops.
#[allow(clippy::too_many_arguments)]
async fn chat<B: artm_term::RenderBackend>(
    backend: &mut B,
    tty: std::os::fd::BorrowedFd<'_>,
    mut size: Size,
    caps: artm_term::TermCaps,
    notes: Vec<String>,
    task: Option<String>,
    mut assembly: Assembly,
    reporter: Reporter,
) -> Result<()> {
    let mut ui = Ui::new(size, caps);
    for note in notes {
        ui.push(Entry::Note { text: note });
    }
    let mut decoder = artm_term::InputDecoder::new();
    let mut agent: Option<Agent> = None;
    let mut ever_started = false;

    // A run needs an objective, so the loop starts when there is one: either
    // the command line gave it or the first message typed is it.
    if let Some(task) = task {
        ui.push(Entry::You { text: task.clone() });
        agent = Some(start(&mut assembly, &reporter, &task)?);
        ever_started = true;
    } else {
        ui.note("type what this agent is for");
    }

    let mut buf = [0u8; 4096];
    let mut ticker = tokio::time::interval(TICK);
    loop {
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
                ui.apply(update);
                if ended {
                    agent = None;
                }
            }
            _ = ticker.tick() => {
                if readable(tty)? {
                    let n = read(tty, &mut buf)?;
                    if n == 0 {
                        // The terminal has gone. The agent's shell dies with
                        // this process, which is what `die_with_parent` in the
                        // sandbox profile is for.
                        return Ok(());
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
                                        None => {
                                            ui.push(Entry::You { text: text.clone() });
                                            agent =
                                                Some(start(&mut assembly, &reporter, &text)?);
                                            ever_started = true;
                                        }
                                    },
                                    Action::Send(c) => {
                                        if let Some(a) = &agent {
                                            let _ = a.control.send(c);
                                        }
                                    }
                                    Action::Quit => return Ok(()),
                                    Action::Handled | Action::Ignored => {}
                                }
                            }
                            artm_term::InputEvent::Paste(bytes) => {
                                ui.paste(&String::from_utf8_lossy(&bytes));
                            }
                            // A mouse report, a focus change, bytes nothing
                            // recognised: a chat has nothing to do with any of
                            // them, and forwarding them nowhere is the whole
                            // of the handling they need.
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
fn start(assembly: &mut Assembly, reporter: &Reporter, task: &str) -> Result<Agent> {
    let ctl = assembly.ctl.take().ok_or_else(|| {
        Error::Unsupported(
            "this process has already started its agent; one artm-agent is one agent".to_owned(),
        )
    })?;
    let (control, control_rx) = mpsc::unbounded_channel();
    let (updates_tx, updates) = mpsc::unbounded_channel();

    let reporter = reporter.clone();
    let task = task.to_owned();
    let settings = assembly.settings.clone();
    let anthropic = assembly.anthropic.clone();
    let credential = assembly.credential.clone();
    let plan = assembly.plan.clone();
    let spec = assembly.spec.clone();
    let run_id = assembly.run_id;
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
            let provider = AnthropicProvider::new(anthropic, credential, run_id.raw())?;
            let run = artm_agent::driver::run_for(run_id, settings, &task, shape);
            let harness = Harness { run, provider, shell: side, shape };
            harness.run(&reporter, control_rx, &updates).await;
            Ok::<(), Error>(())
        }
        .await;
        if let Err(e) = outcome {
            let _ = updates.send(Update::Failed(e.to_string()));
            let _ = updates.send(Update::Ended);
        }
    });
    Ok(Agent { control, updates })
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
