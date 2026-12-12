//! Terminal-safety invariants, checked over this crate's own source.
//!
//! artm-shell has a suite like this and the reason generalises: the dangerous
//! things a terminal client can do are dangerous *because* a test cannot
//! safely exercise them. A test that put stdin into raw mode to prove raw mode
//! works would be the bug. So these tests read the source instead, and they
//! are blunt on purpose — a string match on a file is a crude check that
//! nonetheless fails loudly the day somebody moves a call, which is the day it
//! matters.
//!
//! What they protect:
//!
//! - `TtyGuard::enter_stdin` calls `tcsetattr` on **fd 0**. Reaching it from a
//!   test leaves the session that ran `cargo test` with no echo, no newline
//!   translation and no visible cursor. artm-term made it unreachable from its
//!   own tests by requiring a witness whose constructor is
//!   `#[cfg(not(test))]` — but a dependency is never compiled with
//!   `cfg(test)`, so from *this* crate the witness is always available and the
//!   protection has to be local.
//! - **Nothing spawns the `artm` binary**, which takes over a terminal and runs
//!   until signalled: AGENT.md rule 5 forbids it outright, and a test that did
//!   it would hang at best. The client does spawn **`artmd`**, which is a
//!   different claim — a daemon claims no terminal — and it does it from one
//!   place, `main.rs`, which is where the untestable things live. The guard
//!   therefore counts rather than forbids: exactly one spawn, in that file, of
//!   that program, into its own process group.
//! - Plain text output must go through `out::Output`, not `println!` or
//!   `std::io::stdout()`. A `stdout()` write in this project has already been a
//!   real bug once.
//! - **Every descriptor this crate duplicates is close-on-exec.** The client
//!   spawns `artmd`, and a duplicate of the terminal, the socket or fd 1 that
//!   survived the exec would be held by a daemon that outlives the client. That
//!   was a real bug: `artm new | cat` printed its line and hung, because the
//!   daemon it had just started was holding the write end of the pipe.
//!
//! They scan *code*, not comments. [`sources`] strips whole-line `//` comments
//! before matching, because the file that performs a dangerous call is exactly
//! the file whose module doc should explain it, and a guard that forbids
//! naming `enter_stdin` in prose is a guard that forbids documenting the one
//! call it exists to protect. A `//` that trails code on the same line is left
//! alone: stripping it would mean parsing string literals, and `"https://"` is
//! not a comment.

use std::path::{Path, PathBuf};

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every Rust file in this crate, with its path and its whole-line comments
/// removed. See the module doc for why they are removed.
fn sources() -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for dir in ["src", "tests"] {
        collect(&crate_root().join(dir), &mut out);
    }
    assert!(
        out.len() >= 8,
        "the source scan found only {} files, which cannot be right",
        out.len()
    );
    for (_, text) in &mut out {
        *text = code_only(text);
    }
    out
}

/// A file's lines with the ones that are nothing but a comment dropped.
fn code_only(text: &str) -> String {
    text.lines().filter(|line| !line.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
}

fn collect(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).expect("a source file must be readable");
            out.push((path, text));
        }
    }
}

/// The real terminal may be claimed from exactly one place.
///
/// Not "from the binary": from `main.rs`, in one function, which is short
/// enough that a reviewer can see what it does. Anywhere else is a test or a
/// library path, and neither has any business asserting that this process is a
/// terminal client. One *call*: `main.rs` is also where the witness is
/// explained, and the module doc there names it.
#[test]
fn the_real_terminal_is_claimed_only_from_the_binarys_entry_point() {
    for (path, text) in sources() {
        let hits = text.matches("claim_from_main").count();
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if name == "main.rs" {
            assert_eq!(
                hits, 1,
                "main.rs must claim the terminal exactly once, found {hits} mentions"
            );
        } else if name == "safety.rs" {
            // This file names it in prose and in this test.
        } else {
            assert_eq!(hits, 0, "{} names claim_from_main; only main.rs may", path.display());
        }
    }
}

/// `enter_stdin` is the one call in artm-term that can touch fd 0.
#[test]
fn nothing_in_this_crate_puts_file_descriptor_zero_into_raw_mode() {
    for (path, text) in sources() {
        if path.file_name().is_some_and(|n| n == "safety.rs") {
            continue;
        }
        assert!(
            !text.contains("enter_stdin"),
            "{} calls TtyGuard::enter_stdin, which would put the caller's own terminal into \
             raw mode. A client gets its descriptor from claim_from_main in main.rs.",
            path.display()
        );
        assert!(
            !text.contains("tcsetattr"),
            "{} calls tcsetattr directly; terminal state belongs to artm-term",
            path.display()
        );
    }
}

/// AGENT.md rule 5: the `artm` binary is never run, and `artmd` is run from
/// exactly one place.
///
/// The rule used to be "nothing in the client spawns anything", which was the
/// right rule while nothing needed to. `daemon.autostart` has defaulted to
/// `true` since the schema was written, and honouring it means the client
/// starts the daemon when no socket is there — so the guard now draws the line
/// where the danger actually is rather than where it was easiest to draw.
///
/// What it still protects, and each clause earns its place:
///
/// - **One spawn, in `main.rs`.** A second one anywhere is a second place that
///   can fork from a client holding a terminal in raw mode.
/// - **It spawns the daemon.** `artmd` claims no terminal; `artm` does, and a
///   client that could spawn itself is a fork bomb one typo away.
/// - **Into its own process group.** Without `process_group`, the `^C` that
///   interrupts the client reaches the daemon too and kills every session in
///   it — the one thing the daemon exists to prevent.
/// - **No `setsid`, no `fork(` anywhere**, including `main.rs`: both need
///   `pre_exec`, and `unsafe` is forbidden in this crate.
#[test]
fn only_the_entry_point_spawns_a_process_and_only_the_daemon() {
    for (path, text) in sources() {
        if path.file_name().is_some_and(|n| n == "safety.rs") {
            continue;
        }
        for forbidden in ["setsid", "fork("] {
            assert!(
                !text.contains(forbidden),
                "{} mentions {forbidden}, which needs pre_exec; this crate forbids unsafe",
                path.display()
            );
        }
        let is_entry = path.file_name().is_some_and(|n| n == "main.rs");
        let spawns = text.matches("Command::new").count();
        if is_entry {
            assert_eq!(
                spawns, 1,
                "main.rs must spawn exactly once, found {spawns}: the one spawn is the \
                 daemon, for `daemon.autostart`"
            );
            assert!(
                text.contains("\"artmd\""),
                "the only program the client may spawn is the daemon"
            );
            assert!(
                text.contains("process_group(0)"),
                "a daemon spawned into the client's process group dies with the client's \
                 terminal, taking every session with it"
            );
        } else {
            assert_eq!(
                spawns,
                0,
                "{} spawns a process; only main.rs may, and only the daemon",
                path.display()
            );
            assert!(
                !text.contains("std::process::Command"),
                "{} names std::process::Command; only main.rs may spawn",
                path.display()
            );
        }
    }
}

/// Plain text goes through `Output`, which owns a duplicate of fd 1 and returns
/// its errors. The lints make these warnings; this makes them unmissable, and
/// covers `std::io::stdout()`, which no lint catches.
#[test]
fn plain_text_output_goes_through_the_owned_sink_and_not_through_stdout() {
    for (path, text) in sources() {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if name == "safety.rs" {
            continue;
        }
        // `std::io::stdout(`, not `io::stdout()`: the latter also matches
        // `rustix::stdio::stdout()`, which is how `Output::standard` gets the
        // descriptor it duplicates -- the sanctioned path, flagged by the guard
        // meant to protect it.
        for forbidden in
            ["println!", "print!", "eprintln!", "eprint!", "std::io::stdout(", "std::io::stderr("]
        {
            assert!(
                !text.contains(forbidden),
                "{} uses {forbidden}; plain text goes through out::Output and frames go \
                 through artm-term's backend",
                path.display()
            );
        }
    }
}

/// A duplicated descriptor must not survive an exec.
///
/// `rustix::io::dup` does not set close-on-exec, and this crate duplicates the
/// terminal, the keyboard, the socket and fd 1. It also spawns the daemon. The
/// combination is what made `artm new | cat` hang: `Output`'s duplicate of fd 1
/// was the pipe, the daemon inherited it, and `cat` waited for an end-of-file
/// that a process outliving the client was holding.
///
/// `fcntl_dupfd_cloexec` is the same syscall with the flag set atomically,
/// which is why this is a ban on the plain spelling rather than a rule about
/// calling `fcntl` afterwards: a gap between the dup and the flag is a gap a
/// spawn can land in.
#[test]
fn every_duplicated_descriptor_is_close_on_exec() {
    for (path, text) in sources() {
        if path.file_name().is_some_and(|n| n == "safety.rs") {
            continue;
        }
        assert!(
            !text.contains("io::dup("),
            "{} calls rustix::io::dup, which leaves the duplicate open across an exec. \
             Use fcntl_dupfd_cloexec: this client spawns the daemon.",
            path.display()
        );
    }
}

/// The workspace denies these three, and a client is exactly where a
/// half-finished path is tempting. The convention is `Error::Unsupported`
/// naming what is missing.
#[test]
fn no_placeholder_macros_survive_in_the_client() {
    for (path, text) in sources() {
        if path.file_name().is_some_and(|n| n == "safety.rs") {
            continue;
        }
        for forbidden in ["todo!", "unimplemented!", "dbg!"] {
            assert!(!text.contains(forbidden), "{} contains {forbidden}", path.display());
        }
    }
}

/// The stripping these guards rely on, checked directly.
///
/// Without this, a later change that made `code_only` a no-op would turn every
/// guard above green by accident rather than red, and nothing would say so.
#[test]
fn the_source_scan_reads_code_and_not_comments() {
    let sample = "// enter_stdin in a doc line\nlet x = 1;\n    //! and in an inner one\n";
    let stripped = code_only(sample);
    assert_eq!(stripped.trim(), "let x = 1;");
    assert!(!stripped.contains("enter_stdin"));
    assert!(
        !code_only("let fd = rustix::io::dup(rustix::stdio::stdout())?;")
            .contains("std::io::stdout("),
        "the descriptor `Output` duplicates is not a `std::io::stdout()` write"
    );
    assert_eq!(
        code_only("let url = \"https://example.invalid\"; // trailing"),
        "let url = \"https://example.invalid\"; // trailing",
        "only whole-line comments go"
    );
}

/// The workspace forbids `unsafe` outside artm-pty, and this crate adds none.
#[test]
fn this_crate_contains_no_unsafe_at_all() {
    for (path, text) in sources() {
        if path.file_name().is_some_and(|n| n == "safety.rs") {
            continue;
        }
        assert!(
            !text.contains("unsafe "),
            "{} contains unsafe; the workspace forbids it here",
            path.display()
        );
    }
}
