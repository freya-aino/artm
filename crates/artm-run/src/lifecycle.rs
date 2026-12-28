//! Composition: a worktree, a sandbox profile, a framed shell, and a teardown
//! that answers to the rails.
//!
//! Create a worktree (`artm-worktree`) → build a profile and plan a sandbox
//! (`artm-sandbox`) → launch the framed shell inside it (`artm-shell`) → drive
//! turns (`artm-provider`). Four crates, each of which is complete and none of
//! which knows about the others. What this module adds is the handful of facts
//! that fall between them, and two of those were handed over explicitly.
//!
//! ## The scratch `$HOME` that something must create
//!
//! [`SandboxProfile::for_run`] points `$HOME` at `run_dir/home` and binds it,
//! and `run_dir/shell`, read-write on their own — the run directory around
//! them is not mounted, so `run.json` and the transcript stay host-only. The
//! caller must create both, because `bwrap` fails the **launch** rather than
//! the command when a bind source, `--chdir` or a binary's `$HOME` is missing.
//! That distinction is the whole reason this is worth a named function. A missing `$HOME` does not produce a command that fails with
//! a sensible error; it produces a shell that never starts, and a run that is
//! `Unknown` before its first turn. [`prepare_run_dir`] creates it, and
//! `the_scratch_home_is_created_because_a_missing_one_fails_the_launch_not_the_command`
//! holds it there.
//!
//! ## The control FIFO that `ShellPlan::prepare` does not make
//!
//! `ShellPlan::prepare` writes the rc file and names `ctl_path`, and its
//! doc comment says it creates the FIFO. It does not: the `mknod` lives in
//! [`artm_shell::ctl::open_fifo`], which has to be the one doing it because the
//! FIFO must be opened **read-write** before the shell that writes to it exists
//! — a read-only open blocks until a writer arrives, and once open would see
//! EOF every time a subshell exits. So the order is fixed and this module fixes
//! it: `prepare`, then `open_fifo`, then launch, and the fd lives as long as the
//! run. [`open_control_fifo`] is that step, and
//! `the_control_fifo_is_created_by_open_fifo_and_not_by_shell_plan_prepare`
//! records the discrepancy so the next reader does not trust the comment.
//!
//! ## Teardown
//!
//! [`check_teardown`] consults `artm_worktree::check_removable` and reports
//! **every** refusal, which is that function's own contract and worth restating
//! because the temptation at a call site is to take the first one and stop. A
//! user with three reasons not to delete their work should be told three.

use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use artm_core::{Error, Result};
use artm_sandbox::{
    Environment, LaunchSpec, PathFacts, ProfileContext, SandboxBackend, SandboxProfile,
};
use artm_shell::{Budget, ShellConfig, ShellPlan};
use artm_worktree::{RemovalContext, check_removable};

use crate::settings::RunSettings;

/// Create the run directory and everything inside it the launch depends on.
///
/// Returns the scratch `$HOME`, so a caller that wants to put something in it
/// does not have to recompute the path.
pub fn prepare_run_dir(run_dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(run_dir)?;
    let home = SandboxProfile::scratch_home(run_dir);
    // Created even though nothing in artm writes to it: `bwrap --chdir` and a
    // binary resolving `$HOME` both fail the launch, not the command — and it
    // is a bind source of its own now, which `bwrap` refuses to find missing.
    std::fs::create_dir_all(&home)?;
    // The other bind source under the run directory. `ShellPlan::prepare`
    // would create it too, but the profile names it whether or not a shell plan
    // was made, so it is made here where the profile's obligations are kept.
    std::fs::create_dir_all(SandboxProfile::shell_dir(run_dir))?;
    tracing::debug!(dir = %run_dir.display(), home = %home.display(), "run directory prepared");
    Ok(home)
}

/// Create and open the control FIFO.
///
/// Must happen **after** `ShellPlan::prepare` (which names the path) and
/// **before** the shell is launched (which writes to it). The returned fd is
/// what `ShellDriver::attach` wants, and it must outlive the run: it is also
/// artm's own permanent writer, which is what stops the FIFO reporting EOF
/// every time a subshell exits.
pub fn open_control_fifo(plan: &ShellPlan) -> Result<OwnedFd> {
    artm_shell::ctl::open_fifo(&plan.ctl_path)
}

/// Everything artm needs to put a shell on a pty, with every file in place.
#[derive(Debug)]
pub struct LaunchedShell {
    pub plan: ShellPlan,
    pub spec: LaunchSpec,
    /// The read end of the control FIFO, which is also artm's permanent writer.
    pub ctl: OwnedFd,
    /// The scratch `$HOME` that was created.
    pub home: PathBuf,
}

/// Plan a run's shell: rc file, FIFO, sandbox profile, argv.
///
/// Stops one step short of spawning. The pty belongs to `artm-pty` and the
/// decision to fork belongs to the daemon, which is why this returns a
/// [`LaunchSpec`] rather than a handle — and why this function can be tested
/// without forking anything.
///
/// `backend` runs its own rails first, so a profile that would expose the user's
/// credentials is refused here with **every** rule it broke named, rather than
/// discovered by the command that reads them.
pub fn plan_shell(
    worktree: &Path,
    run_dir: &Path,
    settings: &RunSettings,
    user_rc: Option<&Path>,
    cols: u16,
    backend: &dyn SandboxBackend,
) -> Result<LaunchedShell> {
    let home = prepare_run_dir(run_dir)?;
    let shell_dir = SandboxProfile::shell_dir(run_dir);
    let mut plan = ShellPlan::prepare(&shell_dir, user_rc, settings.budget, settings.shell, cols)?;
    let ctl = open_control_fifo(&plan)?;

    let profile = run_profile(worktree, run_dir, &plan);
    // Whether the pids the shell reports mean anything on the host is the
    // sandbox's answer, not configuration's. `artm-shell` watches and signals
    // detached jobs by pid only when this is true.
    plan.config.host_pids = profile.host_pids_visible();
    // Every bind source observed, read-only ones too, so rule 4 judges a
    // symlinked bind by what it resolves to.
    let facts = PathFacts::observe_binds(&profile);
    // The real `$HOME`, so rule 4's `$HOME` clauses and SECRET_HOME_ENTRIES
    // actually run. Canonical, because the resolved bind paths are.
    let user_home = user_home();
    let ctx = ProfileContext::new(&profile, user_home.as_deref()).with_facts(&facts);
    let spec = backend.plan(&ctx, &Environment::from_parent())?;
    tracing::info!(
        backend = spec.backend,
        argv = %spec.display(),
        "the run's shell is planned"
    );
    Ok(LaunchedShell { plan, spec, ctl, home })
}

/// The user's real home directory, canonicalised where it exists.
///
/// `None` only when `$HOME` is unset or empty, in which case rule 4's `$HOME`
/// clause cannot fire and the explicit system credential paths still do.
#[must_use]
pub fn user_home() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)?;
    Some(std::fs::canonicalize(&home).unwrap_or(home))
}

/// The sandbox profile for a run's shell.
///
/// `bash_argv` comes from the shell plan and goes inside: `artm-shell` says
/// *"`argv` for the shell itself. The caller wraps this in a sandbox."* and this
/// is the wrapping. The run directory's `shell` subdirectory holds the rc file,
/// the turn scripts and the spill logs, and it is bound writable on its own;
/// the run directory around it is not mounted, so `run.json` and the
/// transcript stay out of the sandbox's reach.
#[must_use]
pub fn run_profile(worktree: &Path, run_dir: &Path, plan: &ShellPlan) -> SandboxProfile {
    let argv: Vec<OsString> = plan.bash_argv();
    SandboxProfile::for_run(worktree, run_dir, argv)
}

/// Whether a worktree may be removed, and every reason it may not.
///
/// A thin wrapper, deliberately: the rails are a pure function in
/// `artm-worktree` and this adds nothing to them except the one sentence that
/// matters at the call site, which is that the result is a list and all of it
/// gets reported.
#[must_use]
pub fn check_teardown(ctx: &RemovalContext<'_>) -> Vec<artm_worktree::Refusal> {
    let refusals = check_removable(ctx);
    for r in &refusals {
        tracing::info!(worktree = %ctx.worktree.path.display(), refusal = %r, "teardown refused");
    }
    refusals
}

/// Turn a refusal list into one error naming all of them.
///
/// `None` when the list is empty, so a caller writes
/// `if let Some(e) = teardown_error(&refusals) { return Err(e) }` and cannot
/// accidentally report the first.
#[must_use]
pub fn teardown_error(refusals: &[artm_worktree::Refusal]) -> Option<Error> {
    if refusals.is_empty() {
        return None;
    }
    let mut s = String::from("this worktree cannot be removed:");
    for r in refusals {
        s.push_str("\n  - ");
        s.push_str(&r.to_string());
    }
    Some(Error::Refused(s))
}

/// A budget for a one-off shell, for a caller that has no configuration yet.
pub fn default_plan(dir: &Path, cols: u16) -> Result<ShellPlan> {
    ShellPlan::prepare(dir, None, Budget::default(), ShellConfig::default(), cols)
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_sandbox::NullSandbox;
    use artm_worktree::worktree::{Origin, Status, Worktree};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let p = std::env::temp_dir().join(format!("artm-run-{tag}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&p).expect("scratch");
            Self(p)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The obligation artm-sandbox handed over, in one test.
    #[test]
    fn the_scratch_home_is_created_because_a_missing_one_fails_the_launch_not_the_command() {
        let s = Scratch::new("home");
        let run_dir = s.0.join("run/7");
        let home = prepare_run_dir(&run_dir).expect("prepared");
        assert_eq!(home, SandboxProfile::scratch_home(&run_dir));
        assert!(home.is_dir(), "bwrap fails the launch, not the command, without it");
        assert!(
            SandboxProfile::shell_dir(&run_dir).is_dir(),
            "the shell directory is a bind source of its own and must exist too"
        );
    }

    #[test]
    fn preparing_a_run_directory_twice_is_not_an_error() {
        let s = Scratch::new("twice");
        let run_dir = s.0.join("run/7");
        prepare_run_dir(&run_dir).expect("first");
        prepare_run_dir(&run_dir).expect("relaunching into the same run directory works");
    }

    /// The second obligation: `ShellPlan::prepare`'s comment says it creates the
    /// FIFO and it does not. Pinned here so the next reader does not trust it.
    #[test]
    fn the_control_fifo_is_created_by_open_fifo_and_not_by_shell_plan_prepare() {
        let s = Scratch::new("fifo");
        let plan = default_plan(&s.0.join("shell"), 80).expect("prepared");
        assert!(plan.rc_path.is_file(), "prepare does write the rc file");
        assert!(
            !plan.ctl_path.exists(),
            "and does NOT create the FIFO, whatever its doc comment says"
        );
        let fd = open_control_fifo(&plan).expect("opened");
        assert!(plan.ctl_path.exists(), "open_fifo is what makes it");
        // Opening it twice is how a relaunch into the same run directory works.
        let again = open_control_fifo(&plan).expect("reopened");
        drop(again);
        drop(fd);
    }

    #[test]
    fn a_planned_shell_wraps_the_bash_argv_the_shell_plan_produced() {
        let s = Scratch::new("plan");
        let worktree = s.0.join("wt");
        std::fs::create_dir_all(&worktree).expect("wt");
        let run_dir = s.0.join("run");
        let settings = RunSettings::default();
        let backend = NullSandbox::because("a test; no bwrap is spawned");
        let launched =
            plan_shell(&worktree, &run_dir, &settings, None, 80, &backend).expect("planned");

        // The null backend passes the argv through, so what comes out is
        // exactly what artm-shell asked for -- which is the thing to check,
        // because the bwrap form is pinned by artm-sandbox's own golden tests.
        let argv: Vec<String> =
            launched.spec.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(argv[0], "bash");
        assert!(argv.contains(&"--rcfile".to_owned()), "{argv:?}");
        assert!(argv.contains(&"-i".to_owned()), "job control is the detach mechanism");
        assert!(launched.home.is_dir());
        assert!(launched.plan.ctl_path.exists());
        assert_eq!(
            launched.plan.config.host_pids,
            run_profile(&worktree, &run_dir, &launched.plan).host_pids_visible(),
            "the shell is told whether its pids are host pids by the profile it runs in"
        );
    }

    #[test]
    fn the_run_profile_keeps_the_worktree_and_the_run_directory_writable_and_nothing_else() {
        let s = Scratch::new("profile");
        let plan = default_plan(&s.0.join("shell"), 80).expect("prepared");
        let p = run_profile(Path::new("/w/proj/feat"), Path::new("/state/run/7"), &plan);
        assert!(p.is_writable_root(Path::new("/w/proj/feat/src/main.rs")));
        assert!(p.is_writable_root(Path::new("/state/run/7/shell/rc")));
        assert!(p.is_writable_root(Path::new("/state/run/7/home/.cache")));
        assert!(!p.is_writable_root(Path::new("/home/u/.ssh/id_ed25519")));
        // C3: artm's own record of the run is not the run's to rewrite.
        assert!(!p.is_writable_root(Path::new("/state/run/7/run.json")));
        assert!(!p.is_writable_root(Path::new("/state/run/7/conversation.jsonl")));
        assert!(p.host_pids_visible(), "ADR-0016: the shell's pgrp must mean something");
        assert!(p.on_pty, "the shell is on a pty and must keep its controlling terminal");
    }

    fn worktree(path: &Path) -> Worktree {
        Worktree {
            id: <artm_core::WorktreeId as artm_core::Key>::from_parts(0, 1),
            workspace: <artm_core::WorkspaceId as artm_core::Key>::from_parts(0, 1),
            path: path.to_owned(),
            branch: Some("feat/login".into()),
            head: "deadbeef".into(),
            origin: Origin::CreatedByArtm { from_ref: "origin/HEAD".into() },
            locked: false,
            created_ms: 0,
            last_seen_ms: 0,
            status: None,
        }
    }

    /// `check_removable`'s own contract, restated at the call site because the
    /// temptation here is to take the first refusal and stop.
    #[test]
    fn all_applicable_refusals_are_reported_together() {
        let path = PathBuf::from("/w/proj/feat");
        let wt = worktree(&path);
        let ctx = RemovalContext {
            worktree: &wt,
            status: Some(Status {
                modified: 3,
                staged: 1,
                untracked: 2,
                ahead: 4,
                has_upstream: true,
                unmerged_commits: 1,
                stash_count: 2,
                ..Status::default()
            }),
            active_sessions: 1,
            processes_inside: Some("cargo build".into()),
            listed_by_git: true,
            configured_root: Path::new("/w/proj"),
            now_ms: 0,
            min_age_ms: 0,
            explicit: true,
            include_adopted: true,
        };
        let refusals = check_teardown(&ctx);
        assert!(refusals.len() >= 4, "every reason, not the first: {refusals:?}");

        let e = teardown_error(&refusals).expect("an error naming all of them");
        let text = e.to_string();
        for r in &refusals {
            assert!(text.contains(&r.to_string()), "{text} is missing {r}");
        }
    }

    #[test]
    fn a_clean_worktree_produces_no_refusals_and_therefore_no_error() {
        let s = Scratch::new("clean");
        let path = s.0.join("deep/proj/feat");
        std::fs::create_dir_all(&path).expect("mk");
        let wt = worktree(&path);
        let ctx = RemovalContext {
            worktree: &wt,
            status: Some(Status { has_upstream: true, ..Status::default() }),
            active_sessions: 0,
            processes_inside: None,
            listed_by_git: true,
            configured_root: &s.0,
            now_ms: 0,
            min_age_ms: 0,
            explicit: true,
            include_adopted: false,
        };
        let refusals = check_teardown(&ctx);
        assert!(refusals.is_empty(), "{refusals:?}");
        assert!(teardown_error(&refusals).is_none());
    }
}
