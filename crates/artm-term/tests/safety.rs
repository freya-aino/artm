//! Terminal-safety invariants, checked over this crate's own source.
//!
//! This crate owns the real terminal: it puts it in raw mode, writes escape
//! sequences to a descriptor nobody else holds, and restores it from a panic
//! hook. `AGENT.md` records what happened the last two times something here
//! reached a terminal it had not been handed, and closes with the rule these
//! tests enforce: *a test or guard that writes to the real terminal is a bug in
//! this project, not an environment quirk*.
//!
//! Source-scanning tests are unusual and deliberate, for the reason
//! `artm-shell`'s copy of this file gives: the failures cannot be observed from
//! inside the process that commits them, and they are reintroduced by edits that
//! are individually reasonable. A grep that runs on every `cargo test` notices
//! before the damage.
//!
//! **The specific hazard this file was written for**: `clipboard.rs` now spawns
//! a process. That is new, and it is the only one in the crate. A child of a
//! process holding a terminal in raw mode inherits that terminal unless it is
//! told not to, and a clipboard tool that printed one warning into it would
//! scribble over the frame — or, worse, read the keystrokes meant for artm. The
//! redirection is therefore not a detail of that function; it is the condition
//! under which the spawn is allowed to exist at all, and this is what fails the
//! build when it goes away.
//!
//! These tests fork nothing, open no terminal, and are not `#[ignore]`d.

use std::path::{Path, PathBuf};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every Rust file in the crate, with its path, in a stable order.
fn sources() -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    collect(&crate_dir().join("src"), &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(out.len() >= 8, "the scan found almost nothing, so it is testing nothing");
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

fn is_comment(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("//") || t.starts_with("/*") || t.starts_with('*')
}

fn offending_lines(text: &str, needle: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !is_comment(l) && l.contains(needle))
        .map(|l| l.trim().to_owned())
        .collect()
}

/// **One spawn in the crate, in the clipboard, with the terminal kept away from
/// it.**
///
/// Each clause earns its place:
///
/// - **Only `clipboard.rs` spawns.** A second place that forks from a process
///   holding a terminal in raw mode is a second place to get the stdio wrong,
///   and this crate's whole job is that terminal.
/// - **Standard output and standard error go to `null`.** Inherited, they are
///   the terminal artm is drawing on, and a `Warning: ...` from a clipboard
///   tool would land in the middle of a frame.
/// - **Standard input is a pipe.** It is how the text is delivered, and it is
///   also what keeps the child off the real stdin: a child that inherited it
///   would be competing for the user's keystrokes.
/// - **No `pre_exec`, no `setsid`, no `fork(`.** All three need `unsafe`, which
///   this crate forbids outright — see `Cargo.toml`, where the forbid was
///   restored after the last hazard here was removed structurally.
#[test]
fn the_only_process_this_crate_spawns_is_the_clipboard_helper_with_its_stdio_redirected() {
    let mut spawning: Vec<PathBuf> = Vec::new();
    for (path, text) in sources() {
        for forbidden in ["pre_exec", "setsid", "fork("] {
            let lines = offending_lines(&text, forbidden);
            assert!(
                lines.is_empty(),
                "{} uses {forbidden}, which needs unsafe; this crate forbids it: {lines:?}",
                path.display()
            );
        }
        if !offending_lines(&text, "Command::new").is_empty() {
            spawning.push(path.clone());
        }
    }

    let names: Vec<String> = spawning
        .iter()
        .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["clipboard.rs".to_owned()],
        "only the clipboard helper may spawn a process from a crate that owns a terminal"
    );

    let helper = std::fs::read_to_string(crate_dir().join("src/clipboard.rs")).expect("read");
    for required in [".stdout(Stdio::null())", ".stderr(Stdio::null())", ".stdin(Stdio::piped())"] {
        assert!(
            helper.contains(required),
            "the clipboard helper must set {required}: a child of a process in raw mode \
             inherits the terminal otherwise"
        );
    }
}

/// The helper must not be waited for, and the reason is a hang rather than a
/// terminal.
///
/// `xclip` and `xsel` own the X selection by **staying alive** until something
/// else takes it. A `wait()` on one blocks until the user's next copy, which
/// from the far side of a frozen screen is indistinguishable from a crash. The
/// code uses `try_wait` and says so at length; this is what notices if somebody
/// "fixes" it to the blocking call.
#[test]
fn the_clipboard_helper_is_never_waited_on_in_a_way_that_can_block() {
    let helper = std::fs::read_to_string(crate_dir().join("src/clipboard.rs")).expect("read");
    let blocking: Vec<String> = helper
        .lines()
        .filter(|l| !is_comment(l))
        .filter(|l| l.contains(".wait()") && !l.contains("try_wait"))
        // The one legitimate wait: a child that is being killed because its
        // pipe failed is a child that is about to exit, and reaping it there is
        // what keeps it from becoming a zombie.
        .filter(|l| !l.contains("kill") && !l.contains("let _ = child.wait()"))
        .map(|l| l.trim().to_owned())
        .collect();
    assert!(
        blocking.is_empty(),
        "a clipboard tool that holds the selection never exits, so this would hang the \
         interface: {blocking:?}"
    );
}

/// **Every descriptor this crate duplicates is close-on-exec.**
///
/// `TtyGuard::enter_stdin` duplicates the real terminal, and the clipboard
/// helper is a child forked while that duplicate is alive. A plain `dup` would
/// hand the helper a second, untracked handle on the terminal artm is drawing
/// on. `enter_stdin` is unreachable from tests by construction, so this is
/// checked over the source rather than by calling it.
#[test]
fn no_descriptor_is_duplicated_without_close_on_exec() {
    for (path, text) in sources() {
        for needle in ["io::dup(", "io::dup2(", "fcntl_dupfd("] {
            let bad = offending_lines(&text, needle);
            assert!(bad.is_empty(), "{} duplicates an fd without CLOEXEC: {bad:?}", path.display());
        }
    }
}
