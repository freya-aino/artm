//! The build identity, shared by `artm` and `artmd` (artmd's manifest names
//! this file as its own build script).
//!
//! Both binaries report `CARGO_PKG_VERSION`, which does not move between
//! commits, so a client could not tell that the daemon it was driving was built
//! twelve days and forty commits earlier. This sets `ARTM_BUILD_ID` for the
//! crate being compiled, and each binary appends it to its version as
//! `0.1.3+<id>`. See "Build identity" in `crates/artm/SPEC.md`.
//!
//! The id, in order of preference:
//!
//! 1. `ARTM_BUILD_ID` from the environment. The flake sets it from
//!    `self.shortRev`, because a Nix build sees no `.git`.
//! 2. The first seven hex digits of `HEAD` -- seven so a cargo build and a
//!    Nix build of one commit agree -- with `-dirty` when tracked files under
//!    `crates/`, `Cargo.toml` or `Cargo.lock` differ from it.
//! 3. `unknown`, which a client never raises an alarm about.
//!
//! **Both binaries rerun this on exactly the same triggers**, which is what
//! keeps one `cargo build` from producing an `artm` and an `artmd` that call
//! each other different builds. The triggers are the commit (`HEAD`, its
//! reflog, the branch ref, `packed-refs`) and the sources (`crates/`, the
//! workspace manifest and lock). Only paths that exist are named: cargo reruns
//! a script every time when a named path is missing.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=ARTM_BUILD_ID");
    let id = std::env::var("ARTM_BUILD_ID")
        .ok()
        .map(|s| sanitize(&s))
        .filter(|s| !s.is_empty())
        .or_else(from_git)
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=ARTM_BUILD_ID={id}");
}

/// Keep what a semver build-metadata field may hold, so a stray newline or
/// space in an environment variable cannot break the version string.
fn sanitize(s: &str) -> String {
    s.trim().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '.').collect()
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_owned())
}

fn rerun_if_exists(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn from_git() -> Option<String> {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
    let top = PathBuf::from(git(&manifest, &["rev-parse", "--show-toplevel"])?);
    let absolute = |p: String| {
        let p = PathBuf::from(p);
        if p.is_absolute() { p } else { top.join(p) }
    };
    let git_dir = absolute(git(&top, &["rev-parse", "--git-dir"])?);
    let common = absolute(git(&top, &["rev-parse", "--git-common-dir"])?);

    rerun_if_exists(&git_dir.join("HEAD"));
    rerun_if_exists(&git_dir.join("logs").join("HEAD"));
    rerun_if_exists(&common.join("packed-refs"));
    if let Some(branch) = git(&top, &["symbolic-ref", "-q", "HEAD"]) {
        rerun_if_exists(&common.join(branch));
    }
    for source in ["crates", "Cargo.toml", "Cargo.lock"] {
        rerun_if_exists(&top.join(source));
    }

    let head = git(&top, &["rev-parse", "HEAD"])?;
    let short: String = head.chars().take(7).collect();
    if short.len() < 7 || !short.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    // `git diff --quiet` exits 1 for a difference and 0 for none; anything
    // else (no git, a broken repository) leaves the flag off rather than
    // guessing.
    let dirty = Command::new("git")
        .arg("-C")
        .arg(&top)
        .args(["diff", "--quiet", "HEAD", "--", "crates", "Cargo.toml", "Cargo.lock"])
        .status()
        .ok()
        .and_then(|s| s.code())
        == Some(1);
    Some(if dirty { format!("{short}-dirty") } else { short })
}
