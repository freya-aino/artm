//! Terminal-safety invariants, checked over this crate's own source.
//!
//! `AGENT.md` closes with the rule these tests exist to enforce: *a test or
//! guard that writes to the real terminal is a bug in this project, not an
//! environment quirk*. This crate is the one that forks shells onto PTYs, so
//! the rule is not advisory here.
//!
//! Source-scanning tests are unusual and deliberate. The failures being guarded
//! against cannot be observed from inside the process that commits them — a
//! `stdout().write_all` that reaches the session's terminal looks, from the
//! test binary, exactly like a test that passed — and they are reintroduced by
//! edits that are individually reasonable. A grep that runs on every
//! `cargo test` is the only mechanism available that notices before the damage.
//!
//! These tests fork nothing, open no PTY, and are not `#[ignore]`d.

use std::path::{Path, PathBuf};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every Rust file in the crate, with its path, in a stable order.
fn sources() -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for sub in ["src", "tests", "examples"] {
        collect(&crate_dir().join(sub), &mut out);
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(out.len() >= 12, "the scan found almost nothing, so it is testing nothing");
    out
}

fn collect(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        // This file is the one place that has to name the forbidden patterns in
        // order to forbid them, so it is the one file exempt from them.
        if p.file_name().is_some_and(|n| n == "safety.rs") {
            continue;
        }
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            let text = std::fs::read_to_string(&p).expect("read a source file");
            out.push((p, text));
        }
    }
}

/// Lines that are plainly commentary, so a rule can be *described* in prose
/// without the description tripping it.
fn is_comment(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("//") || t.starts_with("/*") || t.starts_with('*')
}

fn offending_lines(text: &str, needle: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !is_comment(l))
        .filter(|l| l.contains(needle))
        .map(|l| l.trim().to_owned())
        .collect()
}

#[test]
fn no_source_file_in_this_crate_writes_to_the_real_terminal() {
    // `TtyGuard` in artm-term used to write its leave-sequences to
    // `std::io::stdout()`, and libtest's capture does not intercept a direct
    // `stdout().write_all` — only the `print!` macros — so they reached the
    // real terminal. This crate must never acquire that shape: everything it
    // writes goes to a PTY it owns, through the supervisor seam, and everything
    // it reports goes to `tracing`.
    for (path, text) in sources() {
        for needle in [
            "std::io::stdout",
            "std::io::stderr",
            "std::io::stdin",
            "io::stdout(",
            "io::stderr(",
            "io::stdin(",
            "print!(",
            "println!(",
            "eprint!(",
            "eprintln!(",
        ] {
            let bad = offending_lines(&text, needle);
            assert!(
                bad.is_empty(),
                "{} uses {needle}: {bad:?} -- write to the fd this crate owns, or to tracing",
                path.display()
            );
        }
    }
}

#[test]
fn no_source_file_in_this_crate_touches_terminal_modes_or_a_tty_it_does_not_own() {
    // `tcsetattr` on fd 0 leaves the session's terminal in raw mode: no echo,
    // no newline translation, no visible cursor. The one legitimate place for
    // it is artm-pty, on the PTY it just allocated, and it stays there.
    for (path, text) in sources() {
        for needle in ["tcsetattr", "tcgetattr", "enter_stdin", "set_panic_hook", "isatty"] {
            let bad = offending_lines(&text, needle);
            assert!(
                bad.is_empty(),
                "{} touches {needle}: {bad:?} -- terminal modes belong to artm-pty and artm-term",
                path.display()
            );
        }
    }
}

#[test]
fn no_documented_command_in_this_crate_suggests_nocapture() {
    // Capture is the only thing keeping this crate's PTY tests quiet, and
    // `AGENT.md` rule 3 forbids `--nocapture` and `--show-output` outright. A
    // suggestion in a doc comment is the dangerous form, because it will be
    // obeyed, so comments are scanned here rather than skipped.
    for (path, text) in sources() {
        for needle in ["--nocapture", "--show-output"] {
            let mentions: Vec<&str> = text
                .lines()
                .filter(|l| l.contains(needle))
                // The prohibition may be stated; it may not be offered.
                .filter(|l| !l.contains("Never") && !l.contains("never") && !l.contains("forbid"))
                .collect();
            assert!(
                mentions.is_empty(),
                "{} suggests {needle}: {mentions:?}",
                path.display()
            );
        }
    }
    let script = std::fs::read_to_string(crate_dir().join("ci/real-bash.sh")).expect("ci script");
    assert!(
        !script.contains("-- --nocapture"),
        "the one supported invocation must not pass --nocapture"
    );
}

#[test]
fn every_command_this_crate_spawns_accounts_for_all_three_streams() {
    // A `Command` that inherits stdio inherits the session's terminal. The
    // crate spawns exactly one external program — `bash -n`, to check the
    // rendered rc file parses — and it says what happens to each stream rather
    // than relying on a default that could change.
    for (path, text) in sources() {
        for (at, _) in text.match_indices("Command::new") {
            let window = &text[at..(at + 600).min(text.len())];
            assert!(
                window.contains(".stdin(") && window.contains(".stdout(")
                    && window.contains(".stderr("),
                "{} spawns a command without redirecting all three streams",
                path.display()
            );
        }
    }
}

#[test]
fn no_test_in_this_crate_uses_a_fixed_path_under_tmp() {
    // Two agents, or two runs of the suite, sharing `/tmp/artm-test` is a FIFO
    // one of them created and the other is reading. Every scratch directory is
    // uniquely named and removed on drop; the `Scratch` struct is the pattern.
    for (path, text) in sources() {
        let bad = offending_lines(&text, "\"/tmp/");
        assert!(
            bad.is_empty(),
            "{} uses a fixed path under /tmp: {bad:?} -- use a Scratch",
            path.display()
        );
    }
}

#[test]
fn the_real_bash_suite_has_exactly_one_supported_invocation_and_it_is_safe() {
    // The script is the entry point CI uses and the only one this crate's docs
    // offer. Each of these four is load-bearing, and each has been left out by
    // somebody at some point.
    let script = std::fs::read_to_string(crate_dir().join("ci/real-bash.sh")).expect("ci script");
    for required in ["setsid", "timeout", "--ignored", "--color never", "</dev/null", "2>&1"] {
        assert!(script.contains(required), "ci/real-bash.sh is missing {required:?}");
    }

    let real = std::fs::read_to_string(crate_dir().join("tests/real_bash.rs")).expect("the suite");
    let pty_tests = real.matches("#[ignore").count();
    assert!(pty_tests >= 7, "found {pty_tests} ignored tests; the suite shrank unexpectedly");
    assert_eq!(
        real.matches("#[test]").count(),
        pty_tests,
        "every test in real_bash.rs forks a shell and must therefore be ignored by default"
    );
}

#[test]
fn the_pty_fixture_kills_and_reaps_rather_than_only_signalling() {
    // `kill_tree` sends SIGHUP and schedules the escalation on a tick no test
    // runs, so a fixture whose cleanup stops there can leak an interactive bash
    // holding a pty. The accompanying behavioural test
    // `the_fixture_kills_and_reaps_its_shell_even_when_a_test_panics` forks a
    // bash and is therefore ignored by default; this one always runs, because
    // the regression is an edit to four lines of cleanup code.
    let real = std::fs::read_to_string(crate_dir().join("tests/real_bash.rs")).expect("the suite");
    let drop_impl = real
        .split_once("impl Drop for Real")
        .expect("the fixture has a Drop impl")
        .1;
    let body = &drop_impl[..drop_impl.find("\n}").unwrap_or(drop_impl.len())];
    assert!(body.contains("kill_tree"), "the fixture must signal the process group");
    assert!(
        body.contains("close("),
        "the fixture must also close the handle, which kills and waits"
    );
}
