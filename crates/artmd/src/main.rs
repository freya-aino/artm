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
//! 3. Read `state.json`, degrading to "no prior state" with a warning.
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
#[command(name = "artmd", version, about = "The artm daemon")]
struct Args {
    /// The session socket to serve. One daemon per name.
    #[arg(long, default_value = artm_proto::DEFAULT_SESSION)]
    session: String,

    /// Log to stderr as well as to the configured log file.
    ///
    /// Off by default because stderr may be a terminal a client is drawing on.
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

    init_logging(
        args.log_file.as_deref().or(loaded.config.daemon.log_file.as_deref()),
        &loaded.config.daemon.log_level,
        args.log_stderr,
    );
    for w in &loaded.warnings {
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
        .with_cgroups(cgroups);

    let (state, warnings) = persist::load(&state_dir);
    for w in warnings {
        tracing::warn!(warning = %w, "daemon state");
    }
    let (_, lost) = daemon.restore(&state, now);
    for w in lost {
        tracing::warn!(warning = %w, "daemon state");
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

/// Send logs to a file, to stderr only if asked, or nowhere.
fn init_logging(path: Option<&std::path::Path>, level: &str, stderr: bool) {
    let level = match level.to_ascii_lowercase().as_str() {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        // Including anything unrecognised: `daemon.log_level` is a string in
        // the schema, and a typo should cost the default rather than silence.
        _ => tracing::Level::INFO,
    };
    if let Some(path) = path {
        let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
            return;
        };
        let _ = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_writer(std::sync::Mutex::new(file))
            .with_ansi(false)
            .try_init();
        return;
    }
    if stderr {
        let _ =
            tracing_subscriber::fmt().with_max_level(level).with_writer(std::io::stderr).try_init();
    }
}
