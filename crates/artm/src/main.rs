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

use artm::cli::{Cli, Outcome, Verb};
use artm::out::Output;
use clap::Parser;

fn main() -> ExitCode {
    // Before `parse`, because a completion request is not a valid command line:
    // the shell runs `COMPLETE=<shell> artm <words so far>` and expects
    // candidates on stdout. One environment read on an ordinary run.
    if artm::cli::maybe_complete() {
        return ExitCode::SUCCESS;
    }
    let cli = Cli::parse();
    if let Err(e) = init_logging(cli.log_file.as_deref()) {
        // Before `Output`, because this is about a path the user named and the
        // answer is to stop rather than to run without the logging they asked
        // for. The write goes straight to the descriptor for the reason the one
        // below does.
        let path = cli.log_file.as_deref().unwrap_or(std::path::Path::new("-"));
        let _ = write_fd(2, &format!("artm: --log-file {}: {e}\n", path.display()));
        return ExitCode::from(1);
    }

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

    // Starting the daemon, which only this file may do: see `start_daemon` and
    // `tests/safety.rs`. Passed to the verbs rather than called by them, so
    // that *which* verbs may start one stays beside the verbs.
    let runtime = artm_config::Paths::from_env().runtime;
    let start = |name: &str| start_daemon(name, &runtime);

    // Four routes. `cli::needs_daemon` makes the first cut; the two verbs
    // that are not one request and one reply are named before it, because
    // what distinguishes them is their *shape* rather than whether they need
    // a socket. `attach` owns the terminal; `dash` subscribes and then reads
    // a stream that has no reply to wait for.
    let result = match cli.verb() {
        Verb::Attach { .. } => attach(&mut out, &cli, &start).map(|()| Outcome::Done),
        Verb::Dash => artm::dash::watch(&mut out, &cli).map(|()| Outcome::Done),
        v if artm::cli::needs_daemon(v) => artm::cli::run_remote(&mut out, &cli, Some(&start)),
        _ => artm::cli::run_local(&mut out, &cli).map(|()| Outcome::Done),
    };

    let flushed = out.flush();
    match result.and_then(|o| flushed.map(|()| o)) {
        // The exit code is now a function of what the verb *returned*, not of
        // how an error message happened to be worded. See `cli::Outcome`.
        Ok(Outcome::Done) => ExitCode::SUCCESS,
        Ok(Outcome::TimedOut) => ExitCode::from(artm::cli::EXIT_TIMED_OUT),
        Err(e) => {
            // An error can quote the daemon, and the daemon can quote an
            // agent: sanitized line by line, so artm's own multi-line errors
            // keep their shape and nothing in them steers the terminal.
            let text = e.to_string();
            let safe: Vec<String> = text.split('\n').map(artm::paint::sanitize).collect();
            let _ = write_fd(2, &format!("artm: {}\n", safe.join("\n")));
            ExitCode::from(1)
        }
    }
}

/// Attach: the one path that owns the terminal.
///
/// Everything here is sequencing, in the order the crate's `SPEC.md` lays out,
/// and the order is load-bearing twice over:
///
/// - **The cheap, reversible work comes first.** The tty check, the
///   capabilities, the configuration and the connection all happen before the
///   terminal is claimed, so a missing daemon or an unreadable config is a
///   sentence on an untouched terminal rather than a restore path.
/// - **Nesting is refused before a daemon can even be started.** `artm` inside
///   one of its own panes is the one input that used to leave a user with a
///   terminal they could not type into, so the check sits beside the tty check
///   where nothing has been claimed yet.
/// - **The terminal is restored before anything is printed.** The exit line
///   goes out through [`artm::Output`] after the `TtyGuard` has put the
///   terminal back, because a line written while the alternate screen is still
///   up is a line nobody ever sees.
///
/// The descriptor handed to `TtyGuard` is a duplicate of stdin rather than
/// artm-term's own `enter_stdin`. That is not a preference: `tests/safety.rs`
/// forbids naming `enter_stdin` anywhere in this crate, because a dependency is
/// never compiled with `cfg(test)` and the witness artm-term uses to make it
/// unreachable from *its* tests is always available here. So the claim is
/// recorded by constructing the witness — [`artm_term::RealTerminal::claim_from_main`],
/// at the one site a reviewer has to read — and the raw-mode entry goes through
/// `enter_raw` on a descriptor this process was handed.
fn attach(
    out: &mut Output,
    cli: &Cli,
    start: &dyn Fn(&str) -> artm_core::Result<()>,
) -> artm_core::Result<()> {
    let Verb::Attach { target, passthrough } = cli.verb() else {
        return Err(artm_core::Error::Unsupported("attach() was called for another verb".into()));
    };

    // The tty check comes first, before anything is claimed, so running `artm
    // attach` from a pipe gets a sentence instead of a half-initialised client.
    if !rustix::termios::isatty(rustix::stdio::stdin()) {
        return Err(artm_core::Error::Unsupported(
            "`artm attach` needs a terminal; stdin is not one. Try `artm ls`.".into(),
        ));
    }

    // Before the configuration, before the connection, and before any daemon
    // is started: attaching a terminal to the session that terminal is a pane
    // of cannot work, and `artm::attach::nesting_refusal` carries the three
    // reasons why. Reading the environment is this function's job rather than
    // the library's so the decision itself stays a pure function with tests.
    let inside = std::env::var(artm_proto::SESSION_ENV).ok();
    if let Some(refusal) = artm::attach::nesting_refusal(target.as_deref(), inside.as_deref()) {
        return Err(artm_core::Error::Refused(refusal));
    }

    let mut caps = artm_term::TermCaps::from_env();
    let loaded = artm::cli::load_config()?;
    // `ui.glyphs` overrides the detection in both directions, because detection
    // can only ever be a guess about a font: a terminal artm reads as a Linux
    // VT may draw everything, and one whose `$TERM` says `xterm-256color` may
    // be a console that draws none of it. See `artm_term::TermCaps::unicode`.
    caps.unicode = match loaded.config.ui.glyphs {
        artm_config::schema::GlyphSet::Detect => caps.unicode,
        artm_config::schema::GlyphSet::Unicode => true,
        artm_config::schema::GlyphSet::Ascii => false,
    };
    let runtime = artm_config::Paths::from_env().runtime;
    let name = cli.session.clone().unwrap_or_else(|| artm_proto::DEFAULT_SESSION.to_owned());

    // Everything above is cheap and reversible. The terminal is claimed only
    // once there is something to attach to, so a failed connect never leaves a
    // terminal to restore.
    let stream = artm::cli::connect_for(&runtime, &name, cli.verb(), Some(start))?;
    stream.set_read_timeout(Some(artm::cli::REPLY_TIMEOUT)).map_err(artm_core::Error::Io)?;
    // A duplicate for the poll: the loop holds the client by `&mut` and so
    // cannot also borrow the socket out of it, and a poll keyed on a borrowed
    // descriptor number is the bug class artm-term's panic hook was rewritten
    // to remove.
    let wire = dup(std::os::fd::AsFd::as_fd(&stream))?;
    let mut client = artm::Client::new(stream, artm_proto::AnyCodec::default());
    client.handshake(artm::client::features_for(caps))?;
    // Whether the daemon is the build this client came with. The age comes
    // from the socket file, which the daemon created when it started.
    let other_build = client.daemon_version().and_then(|daemon| {
        let socket = artm_proto::socket_path(&runtime, &name);
        let age = artm::build::socket_age(&socket, std::time::SystemTime::now());
        artm::build::mismatch_note(artm::CLIENT_VERSION, daemon, age)
    });

    // From here the terminal is ours and must be given back on every path,
    // including a panic: that is the `TtyGuard`'s job and the reason it holds
    // the descriptor rather than naming it. Nothing is drawn on it until the
    // backend enters the alternate screen below, so an error between here and
    // there is reported on a terminal the guard has already put back.
    let _permission = artm_term::RealTerminal::claim_from_main();
    let guard = artm_term::TtyGuard::enter_raw(dup(rustix::stdio::stdin())?)?;
    let screen = guard.size()?;

    // Attach to what was named, to whatever the daemon thinks is current, or
    // to a session created for the purpose. After the guard, because the size
    // a session is created at comes from the terminal and `guard.size()` is
    // the one place that reads it.
    let cwd = std::env::current_dir().ok();
    let session = artm::attach::session_to_attach(
        &mut client,
        target.as_deref(),
        cwd.as_deref(),
        artm::Workbench::new().view_size(screen)?,
    )?;

    // The spaces pane's baseline, while a reply is still the next thing on the
    // socket: after the attach everything arriving is unsolicited.
    let sessions = artm::attach::list_sessions(&mut client);

    let frames = std::fs::File::from(dup(guard.fd())?);
    let keys = dup(guard.fd())?;

    let mut backend = artm_term::AnsiBackend::new(frames, screen, caps);
    let mut driver = artm::Terminal::new(keys, wire);
    let mut attached = artm::Attachment::new(client, &loaded, screen, caps);

    let result = (|| {
        backend.enter()?;
        attached.attach(session, *passthrough)?;
        attached.set_spaces(&sessions);
        attached.set_daemon_build(other_build);
        // The reply timeout has nothing left to protect: past the `Attach`
        // every message is unsolicited, and the loop's own poll is what waits.
        attached
            .client()
            .connection()
            .channel()
            .set_read_timeout(Some(artm::attach::LOOP_READ_TIMEOUT))
            .map_err(artm_core::Error::Io)?;
        attached.run(&mut driver, &mut backend)
    })();

    // The guard restores the terminal here rather than at drop, so the exit
    // line below is written to a terminal that is already back in its own mode.
    //
    // The loop's own error wins over a failed restore, deliberately: by this
    // point the restore has been *attempted* on every path, and "the daemon
    // died" is what the user needs to read, not "and also tcsetattr failed".
    let restored = guard.restore();
    let exit = result?;
    restored?;
    out.line(&exit.describe())
}

/// How long a freshly started daemon gets to bind its socket.
///
/// It binds before it awaits, so this is a bound on fork and dynamic linking
/// rather than on any real work. Five seconds is long enough that a cold page
/// cache cannot fail it and short enough that a daemon which is never going to
/// bind says so while the user is still watching.
const DAEMON_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Start `artmd` for this socket and wait until it has bound it.
///
/// `daemon.autostart` has defaulted to `true` since the configuration schema
/// was written and nothing honoured it, so typing `artm` on a machine with no
/// daemon reported a missing socket — which is true, and not what a user who
/// typed the name of a multiplexer wanted to read.
///
/// Three things about this that are decisions rather than details:
///
/// - **The daemon beside this binary first.** `current_exe`'s directory, then
///   `artmd` on `PATH`. A client and a daemon that disagree about `PROTO_MAJOR`
///   cannot talk to each other at all, and the pair installed together is the
///   pair that agrees. Falling back to `PATH` keeps a development build working
///   from `cargo run`.
/// - **Its own process group.** Without this the daemon joins the client's
///   foreground group, and the `^C` that interrupts the client would reach the
///   daemon too — killing every session in it, which is the one thing the
///   daemon exists to prevent. `process_group` rather than `setsid`, because
///   `setsid` needs `pre_exec` and this crate forbids `unsafe`; the daemon
///   claims no terminal, so it does not need to lead a session.
/// - **stdio goes to `/dev/null`.** The daemon logs to a file or nowhere, and a
///   log line written onto the composed screen corrupts the compositor's front
///   buffer with nothing downstream able to detect it.
///
/// This is the only place in the client that spawns anything, and
/// `tests/safety.rs` fails the build if a second one appears.
fn start_daemon(name: &str, runtime: &std::path::Path) -> artm_core::Result<()> {
    use std::os::unix::process::CommandExt as _;

    // Read late, and only here: a verb that connected to a running daemon
    // never loads the configuration at all, so a typo in `provider.toml`
    // cannot break `artm ls`. By this point the configuration is the thing
    // being consulted, so its errors are the right ones to report.
    let loaded = artm::cli::load_config()?;
    if !loaded.config.daemon.autostart {
        return Err(artm_core::Error::NotFound(format!(
            "no daemon is running for session {name:?} and `daemon.autostart` is off, so artm \
             did not start one. Start it with `artmd --session {name}`."
        )));
    }
    tracing::info!(session = %name, "no daemon; starting one");

    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("artmd")))
        .filter(|p| p.is_file());
    let program = beside.unwrap_or_else(|| std::path::PathBuf::from("artmd"));

    let mut cmd = std::process::Command::new(&program);
    cmd.arg("--session").arg(name);
    if let Some(log) = &loaded.config.daemon.log_file {
        cmd.arg("--log-file").arg(log);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    cmd.spawn().map_err(|e| {
        artm_core::Error::Unsupported(format!(
            "could not start `{}`: {e}. Start it yourself with `artmd --session {name}`, \
             or set `daemon.autostart = false` to be told about a missing socket instead.",
            program.display()
        ))
    })?;

    // It binds before it awaits, so waiting for the socket is waiting for the
    // daemon to be ready rather than a guess at how long a fork takes.
    let path = artm_proto::socket_path(runtime, name);
    let deadline = std::time::Instant::now() + DAEMON_START_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Err(artm_core::Error::Unsupported(format!(
        "started `{}` and it did not bind {} within {}s. Run it in a terminal to see why: \
         `artmd --session {name} --log-stderr`.",
        program.display(),
        path.display(),
        DAEMON_START_TIMEOUT.as_secs(),
    )))
}

/// Duplicate a descriptor **close-on-exec**, as an `artm_core::Error` rather
/// than an `Errno`.
///
/// Four call sites need the same conversion, and `rustix`'s error type is not
/// one `?` can turn into this workspace's.
///
/// `fcntl_dupfd_cloexec` and not `dup`, because this process spawns `artmd`:
/// the terminal, the socket and the keyboard are all duplicated here, and a
/// daemon that inherited any of them would outlive the client still holding it.
/// With the socket that means a connection the daemon thinks is alive; with the
/// terminal it means a handle to a tty the client has already restored. The
/// client got that wrong once, for `Output`'s duplicate of fd 1, and the symptom
/// was `artm new | cat` hanging forever on an end-of-file the daemon was
/// holding.
fn dup(fd: std::os::fd::BorrowedFd<'_>) -> artm_core::Result<std::os::fd::OwnedFd> {
    rustix::io::fcntl_dupfd_cloexec(fd, 0)
        .map_err(|e| artm_core::Error::Io(std::io::Error::from(e)))
}

/// Write to a raw descriptor, for the two failure paths with nowhere else to go.
fn write_fd(fd: i32, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let borrowed = match fd {
        2 => rustix::stdio::stderr(),
        _ => rustix::stdio::stdout(),
    };
    let owned = rustix::io::fcntl_dupfd_cloexec(borrowed, 0)?;
    std::fs::File::from(owned).write_all(text.as_bytes())
}

/// Send logs to a file, or nowhere.
///
/// Never to the terminal, whatever goes wrong. A client that logs onto its own
/// composed screen has corrupted the compositor's front buffer, and nothing
/// downstream can detect it -- which is why a failure here is reported by the
/// **exit code and one line before the terminal is claimed**, rather than by a
/// warning the attach loop would have to find somewhere to put.
///
/// `--log-file` is explicit by construction here: the client has no configured
/// log file, so a path means a user named one on this command line, and a path
/// that cannot be opened is a refusal rather than a shrug. It used to return
/// silently, leaving the user to debug an empty file.
fn init_logging(path: Option<&std::path::Path>) -> std::io::Result<()> {
    let Some(path) = path else { return Ok(()) };
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let _ = tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(file))
        .with_ansi(false)
        .try_init();
    Ok(())
}
