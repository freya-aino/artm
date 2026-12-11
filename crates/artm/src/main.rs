//! The `artm` binary.
//!
//! Deliberately thin. Everything testable lives in the library beside this
//! file; what is here is the part that *cannot* be tested, and it is here
//! precisely so that the untestable part is small enough to read in one sitting
//! and small enough to review.
//!
//! Two things in particular belong only here:
//!
//! - **`RealTerminal::claim_from_main`.** artm-term requires a witness value to
//!   reach `TtyGuard::enter_stdin`, and its constructor is compiled out of
//!   artm-term's own test build so that a unit test there cannot name one. That
//!   protection does not extend to *this* crate — a dependency is never built
//!   with `cfg(test)` — so the discipline here has to be local: the witness is
//!   constructed in exactly one function, which no test calls, and
//!   `tests/safety.rs` fails the build if it appears anywhere else.
//! - **Logging setup.** A client in raw mode must not write a log line onto the
//!   composed screen: artm-term's compositor would have no idea the front
//!   buffer was wrong, and every subsequent frame would diff against a lie. So
//!   logs go to a file, or nowhere. Not to stderr, because stderr is the
//!   terminal.

use std::process::ExitCode;

use artm::cli::{Cli, Verb};
use artm::out::Output;
use clap::Parser;

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.log_file.as_deref());

    let mut out = match Output::standard() {
        Ok(o) => o,
        Err(e) => {
            // No Output to report through, so this is the one place a write
            // goes straight to a descriptor. Not `eprintln!`: the point of
            // Output is that errors are returned, and this path has nowhere to
            // return one to.
            let _ = write_fd(2, &format!("artm: cannot open standard output: {e}\n"));
            return ExitCode::from(1);
        }
    };

    // Four routes. `cli::needs_daemon` makes the first cut; the two verbs
    // that are not one request and one reply are named before it, because
    // what distinguishes them is their *shape* rather than whether they need
    // a socket. `attach` owns the terminal; `dash` subscribes and then reads
    // a stream that has no reply to wait for.
    let result = match &cli.command {
        Verb::Attach { .. } => attach(&cli),
        Verb::Dash => artm::dash::watch(&mut out, &cli),
        v if artm::cli::needs_daemon(v) => artm::cli::run_remote(&mut out, &cli),
        _ => artm::cli::run_local(&mut out, &cli),
    };

    let flushed = out.flush();
    match result.and(flushed) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = write_fd(2, &format!("artm: {e}\n"));
            // 124 for a timed-out wait, as `timeout(1)` uses, so a script can
            // tell "it is still working" from "it failed".
            if matches!(&cli.command, Verb::Wait(_)) && e.to_string().contains("timed out") {
                return ExitCode::from(124);
            }
            ExitCode::from(1)
        }
    }
}

/// Attach: the one path that owns the terminal.
///
/// It stops at the connection, because the loop that would use it is not
/// written. The connection is still made rather than skipped: a user who runs
/// `artm attach` with no daemon should hear *that* first, and
/// [`artm::transport::connect`]'s error already says both things it could
/// mean.
fn attach(cli: &Cli) -> artm_core::Result<()> {
    // The tty check comes first, before anything is claimed, so running `artm
    // attach` from a pipe gets a sentence instead of a half-initialised client.
    if !rustix::termios::isatty(rustix::stdio::stdin()) {
        return Err(artm_core::Error::Unsupported(
            "`artm attach` needs a terminal; stdin is not one. Try `artm ls`.".into(),
        ));
    }

    let caps = artm_term::TermCaps::from_env();
    let runtime = artm_config::Paths::from_env().runtime;
    let name = cli.session.clone().unwrap_or_else(|| artm_proto::DEFAULT_SESSION.to_owned());

    // Everything above is cheap and reversible. The terminal is claimed only
    // once there is something to attach to, so a failed connect never leaves a
    // terminal to restore.
    let stream = artm::transport::connect(&runtime, &name)?;

    let _permission = artm_term::RealTerminal::claim_from_main();
    let _ = (stream, caps);
    Err(artm_core::Error::Unsupported(
        "the attach loop is not written: this connected to the daemon and stopped there. \
         The client half — handshake, delta application, compositing, input routing — is \
         implemented and tested, but nothing drives it off one poll yet. `artm ls` and \
         `artm dash` report run state meanwhile; see crates/artm/README.md."
            .into(),
    ))
}

/// Write to a raw descriptor, for the two failure paths with nowhere else to go.
fn write_fd(fd: i32, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let borrowed = match fd {
        2 => rustix::stdio::stderr(),
        _ => rustix::stdio::stdout(),
    };
    let owned = rustix::io::dup(borrowed)?;
    std::fs::File::from(owned).write_all(text.as_bytes())
}

/// Send logs to a file, or nowhere.
///
/// Never to the terminal. A client that logs onto its own composed screen has
/// corrupted the compositor's front buffer, and nothing downstream can detect
/// it.
fn init_logging(path: Option<&std::path::Path>) {
    let Some(path) = path else { return };
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(file))
        .with_ansi(false)
        .try_init();
}
