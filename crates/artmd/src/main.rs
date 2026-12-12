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
use artmd::{Daemon, SingleInstance, persist, runs, serve};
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

    /// Serve clients but refuse to start runs.
    ///
    /// Not a debugging flag: a daemon with no provider credential cannot take a
    /// turn, and saying so at `artm run` is better than failing per run.
    #[arg(long)]
    no_runs: bool,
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
    let (update_tx, update_rx) = tokio::sync::mpsc::unbounded_channel();
    let (deferred_tx, deferred_rx) = tokio::sync::mpsc::unbounded_channel();
    let shared = std::rc::Rc::new(loaded);
    let launcher: Box<dyn runs::Launcher> = if args.no_runs {
        Box::new(runs::RefusingLauncher)
    } else {
        Box::new(artmd::RealLauncher::new(
            std::rc::Rc::clone(&shared),
            update_tx,
            deferred_tx,
            &state_dir,
        ))
    };
    let mut daemon = Daemon::new((*shared).clone(), supervisor, launcher, now);

    let (state, warnings) = persist::load(&state_dir);
    for w in warnings {
        tracing::warn!(warning = %w, "daemon state");
    }
    let (_, lost) = daemon.restore(&state, now);
    for w in lost {
        tracing::warn!(warning = %w, "daemon state");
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
        update_rx,
        deferred_rx,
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
