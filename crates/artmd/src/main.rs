//! The `artmd` binary.
//!
//! Thin on purpose, like the client's: what is here is argument parsing,
//! logging, and the order in which startup can fail. Everything else is in the
//! library beside this file, where it can be tested.
//!
//! The order matters and it is the order a stale socket forces:
//!
//! 1. Load configuration. A daemon that cannot read its configuration must not
//!    start and silently use defaults.
//! 2. Take the single-instance lock. Holding it is what makes removing a stale
//!    socket safe — see [`artmd::SingleInstance`].
//! 3. Read this session's state file (`state-<session>.json`), degrading to
//!    "no prior state" with a warning, and raise the run counter past every
//!    run directory on disk.
//! 4. Bind, listen, serve.
//!
//! **Logging never goes to stderr by default.** A daemon started from a client
//! inherits that client's terminal, and a log line written onto a composed
//! screen corrupts the compositor's front buffer with nothing downstream able
//! to detect it. So logs go to `daemon.log_file`, or to stderr only when asked
//! for explicitly on a terminal the user is watching.

use std::path::PathBuf;

use artm_core::Result;
use artmd::{Daemon, SingleInstance, persist, serve};
use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "artmd", version = artmd::DAEMON_VERSION, about = "The artm daemon")]
struct Args {
    /// The session socket to serve. One daemon per name.
    #[arg(long, default_value = artm_proto::DEFAULT_SESSION)]
    session: String,

    /// Log to stderr as well as to the log file, even if one is configured.
    ///
    /// Off by default because stderr may be a terminal a client is drawing on.
    ///
    /// **"As well as" is load-bearing.** This used to do one or the other: the
    /// file branch returned before the stderr branch was reached, so a user
    /// with `daemon.log_file` set who followed `start_daemon`'s own recovery
    /// advice -- *"Run it in a terminal to see why: `artmd --session work
    /// --log-stderr`"* -- saw nothing at all, on exactly the path the client
    /// sends them down when the daemon will not bind.
    #[arg(long)]
    log_stderr: bool,

    /// Write logs here, overriding `daemon.log_file`.
    #[arg(long)]
    log_file: Option<PathBuf>,

    /// Serve clients but reach no provider.
    ///
    /// Not a debugging flag: a daemon with no credential cannot answer `artm
    /// provider check`, and saying so once is better than one failure per ask.
    /// It no longer has anything to do with starting agents — an agent is a
    /// process with its own credential, and this daemon only ever spawns it.
    #[arg(long, alias = "no-runs")]
    no_provider: bool,

    /// Start agents with no cgroup bound of their own.
    ///
    /// The lever this daemon holds over a run's memory, pids and cpu
    /// ([ADR-0039](../../SPEC.md)), turned off. For a host where the subtree
    /// artm would build in is shared with something it should not touch, and
    /// for finding out whether a bound is what broke a build. A configuration
    /// that asks for a bound is then refused at spawn rather than quietly
    /// ignored, which is the same answer an undelegated host gives.
    #[arg(long)]
    no_cgroups: bool,
}

fn main() -> std::process::ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // The one place a write goes straight to a descriptor, and not
            // through `eprintln!`: there is no log sink yet when configuration
            // itself failed to load, and the lints forbid the macro precisely
            // so that this stays the exception it is.
            let _ = write_stderr(&format!("artmd: {e}\n"));
            std::process::ExitCode::from(1)
        }
    }
}

fn run(args: &Args) -> Result<()> {
    let paths = artm_config::Paths::from_env();
    let loader = artm_config::Loader::new(paths.clone()).with_trust_store()?;
    let loaded = loader.load()?;

    let complaints = init_logging(
        args.log_file.as_deref().or(loaded.config.daemon.log_file.as_deref()),
        args.log_file.is_some(),
        &loaded.config.daemon.log_level,
        args.log_stderr,
    )?;
    // After the subscriber exists, so they go where the logs go. A complaint
    // about logging that was itself swallowed by the logging is the failure
    // this whole group of fixes is about.
    for w in complaints.iter().chain(loaded.warnings.iter()) {
        tracing::warn!(warning = %w, "configuration");
    }

    // Second, because holding the lock is what makes the stale-socket cleanup
    // inside it safe.
    let lock = SingleInstance::acquire(&paths.runtime, &args.session)?;

    let now = serve::now_ms();
    let supervisor = Box::new(artm_pty::LinuxPtySupervisor::new());
    let state_dir = paths.state.clone();
    let (deferred_tx, deferred_rx) = tokio::sync::mpsc::unbounded_channel();
    // A second channel, for the one fact a finished removal tells the daemon
    // rather than the client: that the worktree is gone and the record should
    // be forgotten. Separate from `deferred` because they are different kinds
    // of thing — an answer to one client, and a change to this daemon's state —
    // and merging them would mean a message that is sometimes neither.
    let (removed_tx, removed_rx) = tokio::sync::mpsc::unbounded_channel();
    // A third, for finished `git status` samples. Like `removed`, it carries a
    // change to this daemon's state rather than an answer to a client: nobody
    // asked for a sample, and what a client eventually reads is whatever the
    // last one left behind.
    let (sample_tx, sample_rx) = tokio::sync::mpsc::unbounded_channel();
    let shared = std::rc::Rc::new(loaded);
    let prober: Box<dyn artmd::Prober> = if args.no_provider {
        Box::new(artmd::RefusingProber)
    } else {
        Box::new(artmd::RealProber::new(std::rc::Rc::clone(&shared), deferred_tx.clone()))
    };
    // The run's cgroup subtree, discovered once rather than per run: a host
    // fact asked per run is waste, and two runs disagreeing about the same host
    // is a bug with no good failure mode (ADR-0039 rule 3). Reading only —
    // nothing is created until a harness is spawned — and a host that
    // delegates nothing gets `NoLeaves` and a sentence in the log rather than a
    // daemon that will not start.
    let cgroups: Box<dyn artmd::cgroup::RunCgroups> = if args.no_cgroups {
        Box::new(artmd::cgroup::NoLeaves::new(
            "--no-cgroups: this daemon bounds no run, and a configured bound is refused",
        ))
    } else {
        match artmd::cgroup::HostLeaves::discover(
            std::path::Path::new(artmd::cgroup::CGROUP_ROOT),
            artmd::cgroup::Bounds::from_config(&shared.config.run),
            // The session name, because the container directory carries it:
            // two daemons mint the same run ids, so their leaves must not be
            // able to name each other's.
            &args.session,
        ) {
            Ok(host) => Box::new(host),
            Err(unbounded) => Box::new(artmd::cgroup::NoLeaves::new(unbounded.reason)),
        }
    };
    let mut daemon = Daemon::new((*shared).clone(), supervisor, prober, now)
        .with_remover(Box::new(artmd::RealRemover::new(deferred_tx, removed_tx)))
        .with_sampler(Box::new(artmd::RealSampler::new(sample_tx)))
        // `git worktree add` off the loop thread: a checkout of a large
        // repository is seconds every other session would otherwise stand still.
        .with_adder(Box::new(artmd::RealAdder::new()))
        .with_cgroups(cgroups)
        .with_procs(Box::new(artmd::foreground::ProcFs));

    let loaded_state = persist::load(&state_dir, &args.session, now);
    for w in &loaded_state.warnings {
        tracing::warn!(warning = %w, "daemon state");
    }
    let (_, lost) = daemon.restore(&loaded_state.state, now);
    for w in lost {
        tracing::warn!(warning = %w, "daemon state");
    }
    // Always, and decisive when the file was lost: a run directory is named
    // after its run's id, so a counter that restarted below one on disk would
    // send the next run into an old run's transcript.
    let floor = daemon.floor_run_counter_from_disk();
    if loaded_state.failed {
        tracing::warn!(floor, "run ids rebuilt from the run directories on disk");
    }
    // After `restore`, never before: the sweep removes leaves that belong to no
    // run this daemon knows about, and until the state file has been read it
    // does not know about any. Run first, it would delete the leaf of every
    // agent that survived the restart.
    let swept = daemon.sweep_cgroups();
    if swept > 0 {
        tracing::info!(swept, "stale run cgroups removed at startup");
    }

    serve::block_on_serve(
        daemon,
        lock,
        serve::ServeConfig {
            runtime_dir: paths.runtime,
            state_dir,
            session_name: args.session.clone(),
            loader,
        },
        deferred_rx,
        removed_rx,
        sample_rx,
    )
}

/// Write to a duplicate of fd 2, for the one failure with nowhere else to go.
fn write_stderr(text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let owned = rustix::io::dup(rustix::stdio::stderr())?;
    std::fs::File::from(owned).write_all(text.as_bytes())
}

/// Where logging is to go, decided before anything is installed.
///
/// A separate value because `try_init` installs a **process-global**
/// subscriber: a test that called the installer twice would be asserting on
/// whichever call won, so the decision is what is tested and the installation
/// is three lines with nothing to get wrong. See
/// [`a_configured_file_and_the_flag_compose_rather_than_one_winning`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sink {
    Nowhere,
    File,
    Stderr,
    /// Both, which is what `--log-stderr` beside a log file always promised.
    FileAndStderr,
}

/// What logging should do, and what it has to complain about on the way.
///
/// **Three silent failures used to live here**, sharing one shape: logging that
/// could not report on itself.
///
/// 1. `--log-stderr` alongside a file did nothing, because the file branch
///    returned before the stderr branch was reached. A user with
///    `daemon.log_file` set who followed `start_daemon`'s own recovery advice
///    -- *"Run it in a terminal to see why: `artmd --session work
///    --log-stderr`"* -- saw nothing at all, on exactly the path the client
///    sends them down when the daemon will not bind.
/// 2. A log file that could not be opened left the daemon with no logging and
///    nothing said, so the thing the user then debugged was an empty file. An
///    **explicit** `--log-file` is now an error -- it was asked for by name on
///    this command line -- and a configured one is a warning, because a
///    configuration written for another machine must still start a daemon.
/// 3. An unrecognised `daemon.log_level` silently became `info`. The comment
///    here said "a typo should cost the default rather than silence"; it cost
///    both, since nothing said so. It still costs the default, and now says so.
fn logging_plan(
    path: Option<&std::path::Path>,
    explicit: bool,
    level: &str,
    stderr: bool,
) -> Result<(tracing::Level, Sink, Vec<String>)> {
    let mut complaints = Vec::new();
    let level = match level.to_ascii_lowercase().as_str() {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "info" => tracing::Level::INFO,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        other => {
            complaints.push(format!(
                "daemon.log_level is {other:?}, which is not a level, so this daemon is logging \
                 at info; the levels are trace, debug, info, warn and error"
            ));
            tracing::Level::INFO
        }
    };

    let have_file = match path {
        Some(path) => match std::fs::OpenOptions::new().create(true).append(true).open(path) {
            Ok(_) => true,
            Err(e) if explicit => {
                return Err(artm_core::Error::Io(std::io::Error::new(
                    e.kind(),
                    format!("--log-file {}: {e}", path.display()),
                )));
            }
            Err(e) => {
                complaints.push(format!(
                    "daemon.log_file {} cannot be opened ({e}), so this daemon is logging {}",
                    path.display(),
                    if stderr { "to stderr only" } else { "nowhere" }
                ));
                false
            }
        },
        None => false,
    };

    let sink = match (have_file, stderr) {
        (true, true) => Sink::FileAndStderr,
        (true, false) => Sink::File,
        (false, true) => Sink::Stderr,
        (false, false) => Sink::Nowhere,
    };
    Ok((level, sink, complaints))
}

/// Install the subscriber the plan asks for.
///
/// `with_ansi(false)` wherever a file is involved, including the pair: half of
/// that output is read with `cat` later, and colour that is right on a terminal
/// is escape bytes in a log.
fn init_logging(
    path: Option<&std::path::Path>,
    explicit: bool,
    level: &str,
    stderr: bool,
) -> Result<Vec<String>> {
    use tracing_subscriber::fmt::writer::MakeWriterExt as _;

    let (level, sink, complaints) = logging_plan(path, explicit, level, stderr)?;
    let open = |path: Option<&std::path::Path>| {
        path.and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok())
            .map(std::sync::Mutex::new)
    };
    match sink {
        Sink::FileAndStderr => {
            if let Some(file) = open(path) {
                let _ = tracing_subscriber::fmt()
                    .with_max_level(level)
                    .with_writer(file.and(std::io::stderr))
                    .with_ansi(false)
                    .try_init();
            }
        }
        Sink::File => {
            if let Some(file) = open(path) {
                let _ = tracing_subscriber::fmt()
                    .with_max_level(level)
                    .with_writer(file)
                    .with_ansi(false)
                    .try_init();
            }
        }
        Sink::Stderr => {
            let _ = tracing_subscriber::fmt()
                .with_max_level(level)
                .with_writer(std::io::stderr)
                .try_init();
        }
        Sink::Nowhere => {}
    }
    Ok(complaints)
}

#[cfg(test)]
mod tests {
    use super::{Sink, logging_plan};

    fn tmpdir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("artmd-log-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// The flag's help has always said "as well as". The code did one or the
    /// other, and it bit on the exact path `start_daemon`'s refusal sends a
    /// user down.
    #[test]
    fn a_configured_file_and_the_flag_compose_rather_than_one_winning() {
        let dir = tmpdir("compose");
        let file = dir.join("artmd.log");
        let (_level, sink, complaints) =
            logging_plan(Some(&file), false, "info", true).expect("an openable file is fine");
        assert_eq!(sink, Sink::FileAndStderr, "both, or the flag is a lie");
        assert!(complaints.is_empty(), "and nothing to complain about: {complaints:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path the user named on the command line and artm cannot open is a
    /// refusal, not an empty file for them to debug.
    #[test]
    fn an_explicit_log_file_that_cannot_be_opened_is_an_error() {
        let bad = std::path::Path::new("/proc/self/artm-cannot-be-created/artmd.log");
        let err = logging_plan(Some(bad), true, "info", false)
            .expect_err("an explicit --log-file must not fail silently");
        let text = err.to_string();
        assert!(text.contains("--log-file"), "and it names the flag: {text}");
    }

    /// A *configured* one is a warning instead: a config written for another
    /// machine must still start a daemon.
    #[test]
    fn a_configured_log_file_that_cannot_be_opened_warns_and_still_starts() {
        let bad = std::path::Path::new("/proc/self/artm-cannot-be-created/artmd.log");
        let (_level, sink, complaints) =
            logging_plan(Some(bad), false, "info", true).expect("a configured file never refuses");
        assert_eq!(sink, Sink::Stderr, "what is left is what is used");
        assert_eq!(complaints.len(), 1, "and the user is told: {complaints:?}");
        assert!(complaints[0].contains("cannot be opened"), "{:?}", complaints[0]);
    }

    /// "A typo should cost the default rather than silence" -- the comment was
    /// right and the code charged both.
    #[test]
    fn an_unrecognised_log_level_costs_the_default_and_says_so() {
        let (level, _sink, complaints) =
            logging_plan(None, false, "verbose", true).expect("a bad level never refuses");
        assert_eq!(level, tracing::Level::INFO, "the default, as the comment promised");
        assert_eq!(complaints.len(), 1, "and it is no longer silent: {complaints:?}");
        assert!(complaints[0].contains("verbose"), "naming what was written: {:?}", complaints[0]);
        assert!(complaints[0].contains("trace"), "and what the levels are: {:?}", complaints[0]);
    }

    /// Every level the schema documents is accepted, `info` included -- it used
    /// to fall through the same arm a typo did, which is how the typo went
    /// unnoticed.
    #[test]
    fn every_documented_level_is_recognised() {
        for name in ["trace", "debug", "info", "warn", "error", "INFO", "Warn"] {
            let (_level, _sink, complaints) =
                logging_plan(None, false, name, false).expect("no file, no refusal");
            assert!(complaints.is_empty(), "{name} is a level: {complaints:?}");
        }
    }
}
