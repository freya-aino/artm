//! The profile against a real `bwrap`.
//!
//! Ignored by default and run deliberately, exactly as `artm-shell`'s
//! `real_bash.rs` is: these fork a sandboxed process, and the repository's rules
//! require anything that spawns a real shell or sandbox to be opt-in,
//! redirected and timeout-bounded. Run them with
//!
//! ```text
//! setsid timeout 120 cargo test -p artm-sandbox --test real_bwrap -- --ignored \
//!   >/tmp/artm-bwrap.log 2>&1 </dev/null
//! ```
//!
//! Their job is the one thing no amount of argv pinning covers: that the argv
//! the builder renders still means what this crate claims to `bwrap`. The
//! argument list is a promise to another program, and that program differs
//! between distributions and major versions.
//!
//! Every command inside uses **bash builtins only**. A sandbox built from the
//! default profile may contain no coreutils at all — `artm-shell`'s rc file is
//! written under the same constraint — so `ls`, `touch` and `grep` are not
//! available and their absence would look like a sandbox failure.
//!
//! All stdio is captured by `SandboxBackend::run`: nothing here is attached to
//! the session's terminal, and no test writes to it.

use std::path::{Path, PathBuf};

use artm_core::Error;
use artm_sandbox::{
    BwrapSandbox, Captured, Environment, Network, PathFacts, PidPolicy, ProfileContext,
    SandboxBackend, SandboxProfile, Supervision,
};

/// A scratch directory that cleans up after itself, as in `real_bash.rs`.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("artm-bwrap-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(p.join("wt")).expect("scratch worktree");
        std::fs::create_dir_all(p.join("run/home")).expect("scratch run dir");
        std::fs::create_dir_all(p.join("run/shell")).expect("scratch shell dir");
        Self(p)
    }

    fn worktree(&self) -> PathBuf {
        self.0.join("wt")
    }

    fn run_dir(&self) -> PathBuf {
        self.0.join("run")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An absolute, symlink-resolved `bash`.
///
/// Resolved because the default profile binds `/nix` and `/run/current-system`
/// but not every symlink farm a distribution puts a shell behind.
fn bash() -> PathBuf {
    let candidates = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join("bash")).collect::<Vec<_>>())
        .unwrap_or_default();
    for c in candidates.into_iter().chain([PathBuf::from("/bin/bash"), "/usr/bin/bash".into()]) {
        if let Some(real) = std::fs::canonicalize(&c).ok().filter(|r| r.is_file()) {
            return real;
        }
    }
    panic!("no bash found; these tests need one inside the sandbox");
}

/// Run `script` in a sandbox built from the default profile.
fn run_script(
    scratch: &Scratch,
    script: &str,
    tweak: impl FnOnce(&mut SandboxProfile),
) -> Captured {
    let mut profile = SandboxProfile::for_run(
        scratch.worktree(),
        scratch.run_dir(),
        vec![
            bash().into_os_string(),
            "--noprofile".into(),
            "--norc".into(),
            "-c".into(),
            script.into(),
        ],
    );
    // Not a pty here: these are one-shot captured runs, so rule 10 does not
    // apply and `--new-session` would be legal (it is still not used).
    profile.on_pty = false;
    tweak(&mut profile);

    let facts = PathFacts::observe_binds(&profile);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let ctx = ProfileContext::new(&profile, home.as_deref()).with_facts(&facts);

    let bwrap = BwrapSandbox::new();
    bwrap.probe().expect("bubblewrap must be usable to run these tests");
    let spec = bwrap.plan(&ctx, &Environment::from_parent()).expect("the profile must be legal");
    bwrap.run(&spec).expect("bwrap must build the sandbox")
}

#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn a_real_sandbox_runs_a_command_and_reports_its_exit_status() {
    let s = Scratch::new("exit");
    let out = run_script(&s, "printf 'hello from inside\\n'; exit 7", |_| {});
    assert_eq!(out.code, Some(7), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("hello from inside"), "{out:?}");
}

#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn the_worktree_is_writable_and_the_rest_of_the_filesystem_is_not() {
    let s = Scratch::new("write");
    let wt = s.worktree().display().to_string();
    let script = format!(
        "cd {wt} && printf x > probe && printf 'wt-ok\\n'; \
         if printf x > /usr/artm-probe 2>/dev/null; then printf 'USR-WRITABLE\\n'; \
         else printf 'usr-readonly\\n'; fi"
    );
    let out = run_script(&s, &script, |_| {});
    assert!(out.stdout.contains("wt-ok"), "the worktree must be writable: {out:?}");
    assert!(out.stdout.contains("usr-readonly"), "{out:?}");
    assert!(!out.stdout.contains("USR-WRITABLE"));
    assert!(s.worktree().join("probe").exists(), "the write must land in the real worktree");
}

#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn the_users_home_directory_is_invisible_from_inside() {
    let s = Scratch::new("home");
    let Some(home) = std::env::var("HOME").ok() else { return };
    let script = format!(
        "if [[ -d '{home}' ]]; then printf 'HOME-VISIBLE\\n'; else printf 'home-hidden\\n'; fi; \
         printf 'HOME=%s\\n' \"$HOME\""
    );
    let out = run_script(&s, &script, |_| {});
    assert!(out.stdout.contains("home-hidden"), "the real home must not be reachable: {out:?}");
    assert!(
        out.stdout.contains(&s.run_dir().display().to_string()),
        "$HOME must point at the scratch home: {out:?}"
    );
}

#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn an_isolated_network_cannot_be_reached_and_a_shared_one_can_be_tried() {
    let s = Scratch::new("net");
    // bash's own /dev/tcp, because the sandbox has no curl and no ping.
    let script = "if exec 3<>/dev/tcp/1.1.1.1/80 2>/dev/null; then printf 'REACHED\\n'; \
                  else printf 'unreachable\\n'; fi";
    let out = run_script(&s, script, |_| {});
    assert!(out.stdout.contains("unreachable"), "--unshare-net must cut the network: {out:?}");

    // The shared case is not asserted to *succeed*: a machine running these
    // tests may have no route out either. Only that the flag is gone.
    let out = run_script(&s, "printf 'ran\\n'", |p| p.network = Network::Shared);
    assert!(out.stdout.contains("ran"), "{out:?}");
}

#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn tmp_is_private_so_one_run_cannot_see_anothers_leftovers() {
    let s = Scratch::new("tmp");
    let marker = format!("/tmp/artm-leak-probe-{}", std::process::id());
    std::fs::write(&marker, b"host").expect("host marker");
    let script =
        format!("if [[ -e '{marker}' ]]; then printf 'LEAKED\\n'; else printf 'private\\n'; fi");
    let out = run_script(&s, &script, |_| {});
    let _ = std::fs::remove_file(&marker);
    assert!(out.stdout.contains("private"), "/tmp must be a fresh tmpfs: {out:?}");
}

/// ADR-0016, measured rather than argued: with a shared PID namespace the
/// shell's pid is a host pid; with `--unshare-pid` it is a small number that
/// means nothing outside. That is why `PtySupervisor::watch_pid` and
/// `foreground_pgrp` cannot be used across the boundary.
#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn a_private_pid_namespace_renumbers_the_shell_and_a_shared_one_does_not() {
    let s = Scratch::new("pid");
    let script = "printf 'pid=%s\\n' \"$$\"";

    let out = run_script(&s, script, |_| {});
    let shared: i64 = out
        .stdout
        .trim()
        .strip_prefix("pid=")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| panic!("no pid in {out:?}"));
    assert!(shared > 100, "a shared namespace reports a host pid, got {shared}");

    let out = run_script(&s, script, |p| {
        p.pid = PidPolicy::Isolated;
        p.supervision = Supervision::InBand;
    });
    let isolated: i64 = out
        .stdout
        .trim()
        .strip_prefix("pid=")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| panic!("no pid in {out:?}"));
    assert!(
        isolated < 10,
        "inside a private PID namespace the shell is pid {isolated}, which is why artm's \
         host-pid supervision cannot work across it"
    );
    assert_ne!(shared, isolated);
}

/// The failure that this crate exists to explain well: a bind whose source is
/// not there. `bwrap`'s stderr is the whole diagnosis, so it must arrive as
/// `Error::Subprocess` rather than being folded into `Io`.
#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn a_failed_bind_comes_back_as_a_subprocess_error_carrying_bwraps_stderr() {
    let s = Scratch::new("bind");
    let missing = s.0.join("definitely-not-here");
    let mut profile = SandboxProfile::for_run(
        s.worktree(),
        s.run_dir(),
        vec![bash().into_os_string(), "-c".into(), "exit 0".into()],
    );
    profile.on_pty = false;
    // A non-optional read-only bind of something absent: `--ro-bind-try` would
    // tolerate it, which is why the system roots use that spelling.
    profile.binds.push(artm_sandbox::Bind::ro(&missing));

    let facts = PathFacts::observe_binds(&profile);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let ctx = ProfileContext::new(&profile, home.as_deref()).with_facts(&facts);

    let bwrap = BwrapSandbox::new();
    let spec = bwrap.plan(&ctx, &Environment::from_parent()).expect("legal profile");
    let err = bwrap.run(&spec).expect_err("a missing bind source must fail the launch");
    match err {
        Error::Subprocess { program, status, stderr } => {
            assert!(program.contains("bwrap"), "{program}");
            assert_eq!(status, "1");
            assert!(
                stderr.contains("Can't find source path"),
                "the stderr that explains the failure must survive: {stderr}"
            );
            assert!(stderr.contains("definitely-not-here"), "{stderr}");
        }
        other => panic!("expected Error::Subprocess, got {other:?}"),
    }
}

#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn the_selftest_proves_a_sandbox_can_actually_be_built() {
    let bwrap = BwrapSandbox::new();
    let probe = bwrap.probe().expect("probe");
    assert_eq!(probe.backend, "bwrap");
    bwrap.selftest(&bash(), &["-c", "exit 0"]).expect("a minimal sandbox must build");
}

/// `bwrap` follows a symlink at a read-only bind source. The rails judge such a
/// bind by what it resolves to when the caller observed it
/// (`PathFacts::observe_binds`), so a link to a harmless tree is allowed and
/// followed — and a link to a secret is refused, which
/// `observing_every_bind_catches_a_symlink_to_a_secret` pins without a sandbox.
#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn a_read_only_bind_of_a_harmless_symlink_is_followed_by_bwrap() {
    let s = Scratch::new("symlink");
    let link = s.0.join("link-to-usr");
    std::os::unix::fs::symlink("/usr", &link).expect("symlink");
    let script = format!(
        "if [[ -d '{}' ]]; then printf 'followed\\n'; else printf 'absent\\n'; fi",
        link.display()
    );
    let out = run_script(&s, &script, |p| {
        p.binds.push(artm_sandbox::Bind::ro(&link));
    });
    assert!(
        out.stdout.contains("followed"),
        "bwrap follows the symlink to a tree that is not a secret: {out:?}"
    );
    assert!(!Path::new("/usr/artm-never-written").exists());
}

/// Review finding C3 (2026-12-26), measured: `run.json` and the transcript
/// beside it are invisible from inside and cannot be changed from there, while
/// the shell directory and the scratch home are writable.
///
/// A write to the run directory's path *succeeds* inside, measured against
/// bwrap 0.13.1: the intermediate directories bwrap makes for the two nested
/// binds live on the sandbox's own private root, so the file lands there and
/// dies with the sandbox. What matters is that the host's file is untouched.
#[test]
#[ignore = "spawns a real bwrap; run deliberately"]
fn the_run_directory_itself_is_out_of_reach_and_only_home_and_shell_are_writable() {
    let s = Scratch::new("rundir");
    let facts = s.run_dir().join("run.json");
    std::fs::write(&facts, b"{\"worktree\":\"/honest\"}\n").expect("facts");
    let run = s.run_dir().display().to_string();
    let script = format!(
        "if [[ -e '{run}/run.json' ]]; then printf 'FACTS-VISIBLE\\n'; fi; \
         printf '{{\"worktree\":\"/home\"}}\\n' > '{run}/run.json' 2>/dev/null; \
         printf x > '{run}/shell/probe' && printf 'shell-ok\\n'; \
         printf x > '{run}/home/probe' && printf 'home-ok\\n'"
    );
    let out = run_script(&s, &script, |_| {});
    assert!(!out.stdout.contains("FACTS-"), "run.json must be out of reach: {out:?}");
    assert!(out.stdout.contains("shell-ok") && out.stdout.contains("home-ok"), "{out:?}");
    assert_eq!(std::fs::read_to_string(&facts).expect("facts"), "{\"worktree\":\"/honest\"}\n");
    assert!(s.run_dir().join("shell/probe").exists());
}
