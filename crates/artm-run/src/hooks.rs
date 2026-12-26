//! The hook executor `artm-config` says artm-run owes.
//!
//! `artm-config`'s `SPEC.md § Hooks` is unusually specific about the debt:
//!
//! > `artm-run` owes: resolving the argv (no shell, no quoting), applying
//! > `timeout`, applying `on_failure`, running the hook **inside the run's
//! > sandbox** for the `run.*` points, and journalling what it did.
//! > `worktree.*` and `session.*` hooks run outside a run's sandbox, which is
//! > why they are gated behind `allow_exec` rather than merely sandboxed.
//!
//! All five are here. What follows is what each one came to.
//!
//! **Argv resolution, with no shell.** The argv is an argv: there is no `sh -c`,
//! nothing to quote and nothing to inject into. What resolution means is
//! substituting `${run_id}`-style variables, which is done with
//! `artm_worktree::template::expand` — the same expander the worktree path
//! template uses, so a user learns one syntax. An unknown variable is an error
//! rather than an empty string, because a hook that silently ran
//! `direnv allow ""` is worse than one that did not run.
//!
//! **The timeout is polled, not threaded.** `std::process::Child` has no
//! deadline, and the daemon is single-threaded with a `LocalSet`, so this
//! module polls `try_wait` on a short interval and escalates `SIGTERM` then
//! `SIGKILL`. A hook is rare and short; the alternative was a watchdog thread
//! per hook, and a thread that outlives its hook is a thread that signals a
//! recycled pid.
//!
//! **`on_failure`.** `Warn` journals and carries on; `Fail` returns
//! [`artm_core::Error`] so the caller's lifecycle step aborts. Both journal.
//! A hook whose failure is ignored *and* unjournalled would be the silence the
//! whole closed-list exercise in `artm-config` existed to prevent.
//!
//! **Sandboxing.** A `run.*` hook is planned through the same
//! `SandboxBackend::plan` the run's shell goes through, with the run's own
//! worktree and run directory — so a `post_finish` hook that tries to read
//! `~/.ssh` finds nothing, exactly as the run's commands do. A `worktree.*`,
//! `session.*` or `daemon.post_start` hook *cannot* be sandboxed meaningfully:
//! `worktree.pre_remove` has to be able to touch the worktree artm is about to
//! remove, and `daemon.post_start` has no run to borrow a profile from. Those
//! run on the host, and this module **refuses to run one at all unless
//! `allow_exec` was granted**, which is the gate `artm-config`'s trust store
//! establishes and the reason those points exist behind it.
//!
//! **What is not here.** Nothing in this module spawns anything in artm's own
//! test run; every test is about the pure half — argv resolution, the point
//! classification, the gate, the journal shape — and the two that would fork are
//! `#[ignore]`d with a reason. That is the same discipline
//! `crates/artm-shell/tests/real_bash.rs` and
//! `crates/artm-sandbox/tests/real_bwrap.rs` follow, for the same reason.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use artm_config::schema::{HOOK_POINTS, HookFailure, HookSpec};
use artm_core::{Error, Result};
use artm_sandbox::{Environment, ProfileContext, SandboxBackend, SandboxProfile};
use artm_worktree::template::{Vars, expand};
use serde::{Deserialize, Serialize};

/// How long to wait between `try_wait` polls while a hook runs.
///
/// Fifty milliseconds: far below any timeout a human would configure, far above
/// the cost of a wait4 that returns nothing.
const POLL: Duration = Duration::from_millis(50);

/// How long a hook gets between `SIGTERM` and `SIGKILL`.
const GRACE: Duration = Duration::from_millis(500);

/// Where a hook runs.
///
/// Derived from the point's name rather than configured, because it is not a
/// preference: a `run.*` hook has a sandbox to borrow and the others do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Venue {
    /// Inside the run's own sandbox, with its worktree writable and the rest of
    /// the filesystem read-only or absent.
    RunSandbox,
    /// On the host, as the user. Gated behind `allow_exec`.
    Host,
}

/// Where each hook point runs. A total function over the closed list.
#[must_use]
pub fn venue_for(point: &str) -> Venue {
    if point.starts_with("run.") { Venue::RunSandbox } else { Venue::Host }
}

/// What happened to one hook, for the journal.
///
/// Serialisable because the daemon writes it beside the run's transcript: "the
/// hook ran and failed" is exactly the kind of thing a user discovers an hour
/// later, and a journal is the only place they can discover it from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRecord {
    pub point: String,
    /// The resolved argv, which is what actually ran. Logged in full: a hook is
    /// a command the user wrote, and the point of the journal is to show it.
    pub argv: Vec<String>,
    pub venue: Venue,
    pub outcome: HookOutcome,
    pub elapsed_ms: u64,
}

/// How one hook ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HookOutcome {
    Ok,
    /// Ran and exited non-zero. `stderr` is trimmed and capped: it is a
    /// diagnostic, not a transcript.
    Failed {
        code: Option<i32>,
        stderr: String,
    },
    /// Outlived `timeout` and was signalled.
    TimedOut {
        after_ms: u64,
    },
    /// Never ran: the argv would not resolve, the gate refused it, or the
    /// sandbox would not build.
    NotRun {
        reason: String,
    },
}

impl HookOutcome {
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// How much of a failing hook's stderr is kept.
pub const MAX_STDERR: usize = 4 * 1024;

/// Resolve a hook's argv, substituting `${name}` from `vars`.
///
/// A pure function, which is the point: the argv a hook will run is decidable
/// without running anything, and `artm hooks check` — when it exists — is a
/// call to this.
///
/// An unknown variable is an error. The expander's own failure message names
/// it.
pub fn resolve_argv(spec: &HookSpec, vars: &Vars) -> Result<Vec<String>> {
    spec.validate().map_err(Error::Config)?;
    let mut out = Vec::with_capacity(spec.run.len());
    for word in &spec.run {
        out.push(
            expand(word, vars).map_err(|e| Error::Config(format!("hook on {:?}: {e}", spec.on)))?,
        );
    }
    if out.iter().all(|w| w.trim().is_empty()) {
        return Err(Error::Config(format!("hook on {:?} resolved to an empty command", spec.on)));
    }
    Ok(out)
}

/// The facts a hook's argv may refer to.
///
/// A fixed set rather than the whole environment: a hook is a command the user
/// wrote against a documented vocabulary, and a template that could reach any
/// variable would be a template whose meaning changes with the daemon's
/// environment.
#[derive(Debug, Clone, Default)]
pub struct HookVars {
    pub run_id: String,
    pub session: String,
    pub worktree: PathBuf,
    pub run_dir: PathBuf,
    pub branch: String,
    pub state: String,
    /// Anything the caller wants to add, for a point this list does not cover.
    pub extra: BTreeMap<String, String>,
}

impl HookVars {
    #[must_use]
    pub fn to_vars(&self) -> Vars {
        let mut v = Vars::new()
            .set("run_id", &self.run_id)
            .set("session", &self.session)
            .set("worktree", self.worktree.to_string_lossy())
            .set("run_dir", self.run_dir.to_string_lossy())
            .set("branch", &self.branch)
            .set("state", &self.state);
        for (k, value) in &self.extra {
            v = v.set(k, value);
        }
        v
    }
}

/// Runs hooks and remembers what it did.
#[derive(Debug)]
pub struct HookExecutor {
    /// Whether the user granted `allow_exec` to the layer that set these hooks.
    ///
    /// A host hook is arbitrary code running as the user, which is why
    /// `artm-config`'s trust store gates `[[hook]]` behind an explicit grant and
    /// why this is not defaulted to `true` anywhere.
    allow_exec: bool,
    journal: Vec<HookRecord>,
}

impl HookExecutor {
    /// An executor that may run host hooks only if `allow_exec` was granted.
    #[must_use]
    pub const fn new(allow_exec: bool) -> Self {
        Self { allow_exec, journal: Vec::new() }
    }

    /// What this executor has done, in order.
    #[must_use]
    pub fn journal(&self) -> &[HookRecord] {
        &self.journal
    }

    /// Whether any hook has failed.
    #[must_use]
    pub fn had_failures(&self) -> bool {
        self.journal.iter().any(|r| !r.outcome.is_ok())
    }

    /// Run every hook attached to `point`, in configuration order.
    ///
    /// A `Fail` hook stops at the first failure and returns it; a `Warn` hook
    /// journals and the next one runs. Returns the number that succeeded.
    ///
    /// `sandbox` and `profile` are needed only for the `run.*` points. Passing
    /// `None` for a `run.*` hook does not silently run it on the host: it is
    /// journalled as [`HookOutcome::NotRun`], because an unsandboxed hook
    /// written for a sandbox is exactly the quiet downgrade `artm-sandbox`'s
    /// `NullSandbox::because` exists to prevent.
    pub fn run_point(
        &mut self,
        point: &str,
        hooks: &[HookSpec],
        vars: &HookVars,
        sandbox: Option<&dyn SandboxBackend>,
        profile: Option<&SandboxProfile>,
    ) -> Result<usize> {
        if !HOOK_POINTS.contains(&point) {
            return Err(Error::Config(format!(
                "{point:?} is not a hook point artm reaches; it knows {}",
                HOOK_POINTS.join(", ")
            )));
        }
        let resolved = vars.to_vars();
        let mut ran = 0usize;
        for spec in hooks.iter().filter(|h| h.on == point) {
            let record = self.run_one(spec, point, &resolved, vars, sandbox, profile);
            let ok = record.outcome.is_ok();
            let failure = spec.on_failure;
            let summary = format!("{:?}", record.outcome);
            self.journal.push(record);
            if ok {
                ran += 1;
            } else if failure == HookFailure::Fail {
                return Err(Error::Refused(format!(
                    "hook on {point:?} failed and its on_failure is \"fail\": {summary}"
                )));
            } else {
                tracing::warn!(point, %summary, "hook failed; on_failure is \"warn\"");
            }
        }
        Ok(ran)
    }

    fn run_one(
        &self,
        spec: &HookSpec,
        point: &str,
        resolved: &Vars,
        vars: &HookVars,
        sandbox: Option<&dyn SandboxBackend>,
        profile: Option<&SandboxProfile>,
    ) -> HookRecord {
        let venue = venue_for(point);
        let started = Instant::now();
        let argv = match resolve_argv(spec, resolved) {
            Ok(a) => a,
            Err(e) => {
                return HookRecord {
                    point: point.to_owned(),
                    argv: spec.run.clone(),
                    venue,
                    outcome: HookOutcome::NotRun { reason: e.to_string() },
                    elapsed_ms: 0,
                };
            }
        };
        let timeout = spec.timeout.to_duration();

        let outcome = match venue {
            Venue::Host if !self.allow_exec => HookOutcome::NotRun {
                reason: format!(
                    "a {point} hook runs on the host as you, and this configuration layer was \
                     not granted allow_exec. Approve it with `artm trust approve \
                     --allow-exec`."
                ),
            },
            Venue::Host => spawn_and_wait(&argv, &vars.worktree, timeout, None),
            Venue::RunSandbox => match (sandbox, profile) {
                (Some(backend), Some(base)) => match plan_sandboxed_hook(backend, base, &argv) {
                    Ok(spec) => {
                        let host_argv: Vec<String> =
                            spec.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
                        spawn_and_wait(&host_argv, &spec.host_cwd, timeout, Some(&spec.host_env))
                    }
                    Err(e) => HookOutcome::NotRun { reason: e.to_string() },
                },
                _ => HookOutcome::NotRun {
                    reason: format!(
                        "a {point} hook runs inside the run's sandbox, and no sandbox was \
                         available. It was not run on the host instead."
                    ),
                },
            },
        };

        HookRecord {
            point: point.to_owned(),
            argv,
            venue,
            outcome,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    }
}

/// Plan a `run.*` hook inside the run's sandbox: the run's profile with the
/// hook's argv, off the pty, and every writable bind observed.
///
/// The observation is what rule 7 requires — an unobserved writable bind is
/// refused — and planning without it refused **every** sandboxed hook. Each
/// writable source is checked against the tree it belongs to (the worktree or
/// the run directory), the same pairing `lifecycle::plan_shell` uses for the
/// shell itself.
fn plan_sandboxed_hook(
    backend: &dyn SandboxBackend,
    base: &SandboxProfile,
    argv: &[String],
) -> Result<artm_sandbox::LaunchSpec> {
    let mut hook_profile = base.clone();
    hook_profile.argv = argv.iter().map(OsString::from).collect();
    // A hook is not on a pty and wants no controlling terminal.
    hook_profile.on_pty = false;
    // TODO(merge): the sandbox branch adds `PathFacts::observe_binds`, which is
    // this; prefer it once both have landed, and pass the user's home here as
    // `lifecycle` does for the shell.
    let facts = observe_writable_binds(&hook_profile);
    let ctx = ProfileContext::new(&hook_profile, None).with_facts(&facts);
    backend.plan(&ctx, &Environment::from_parent())
}

/// [`artm_sandbox::PathFacts`] for every writable bind in `profile`, each
/// observed against the tree it lives in.
fn observe_writable_binds(profile: &SandboxProfile) -> Vec<artm_sandbox::PathFacts> {
    profile
        .binds
        .iter()
        .filter(|b| !matches!(b.mode, artm_sandbox::BindMode::ReadOnly))
        .map(|b| {
            let tree = if b.src.starts_with(&profile.worktree) {
                profile.worktree.as_path()
            } else if b.src.starts_with(&profile.run_dir) {
                profile.run_dir.as_path()
            } else {
                b.src.as_path()
            };
            artm_sandbox::PathFacts::observe(&b.src, tree)
        })
        .collect()
}

/// Spawn an argv with no shell and wait for it, bounded by `timeout`.
///
/// Separate from the executor so the signalling ladder is one function with one
/// description. stdin is `/dev/null`: a hook that reads from the terminal would
/// be reading from the daemon's, which it does not have.
///
/// Three things here are load-bearing:
///
/// - **stderr is drained while the hook runs**, on a thread, into a buffer
///   bounded at [`MAX_STDERR`]. Read only after exit, a hook that printed more
///   than a pipe holds (64 KiB) blocked on its write, never exited, and was
///   reported as timed out.
/// - **The hook gets a process group of its own**, and a timeout signals the
///   group — `SIGTERM`, then `SIGKILL` after [`GRACE`] — so a hook that
///   started children does not leave them behind.
/// - **Waiting for stderr after exit is bounded.** A background child that
///   inherited the pipe keeps it open after the hook itself is gone; the
///   outcome is reported with what had been read by then rather than waiting
///   on a process artm did not start directly.
fn spawn_and_wait(
    argv: &[String],
    cwd: &Path,
    timeout: Duration,
    env: Option<&[(OsString, OsString)]>,
) -> HookOutcome {
    use std::os::unix::process::CommandExt as _;

    let Some((program, args)) = argv.split_first() else {
        return HookOutcome::NotRun { reason: "an empty argv".into() };
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    // A group of its own, so a timeout can reach everything the hook started.
    cmd.process_group(0);
    if cwd.is_dir() {
        cmd.current_dir(cwd);
    }
    if let Some(pairs) = env {
        cmd.env_clear();
        for (k, v) in pairs {
            cmd.env(k, v);
        }
    }
    tracing::info!(?program, ?args, "running a hook");

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return HookOutcome::NotRun { reason: format!("{program}: {e}") },
    };
    let group = rustix::process::Pid::from_child(&child);
    let stderr = StderrDrain::start(child.stderr.take());

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stderr = stderr.finish(GRACE);
                return if status.success() {
                    HookOutcome::Ok
                } else {
                    HookOutcome::Failed { code: status.code(), stderr }
                };
            }
            Ok(None) => {}
            Err(e) => {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
                let _ = child.wait();
                return HookOutcome::NotRun { reason: e.to_string() };
            }
        }
        if Instant::now() >= deadline {
            // The gentle rung first, to the whole group: a hook holding a lock
            // file gets the chance to remove it.
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
            let termed = Instant::now();
            while termed.elapsed() < GRACE && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(POLL);
            }
            // Then everything left in the group, the hook or its children.
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            let _ = child.kill();
            let _ = child.wait();
            drop(stderr);
            return HookOutcome::TimedOut {
                after_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            };
        }
        std::thread::sleep(POLL);
    }
}

/// A hook's stderr, read on a thread of its own into a bounded buffer.
///
/// Concurrent because a pipe holds 64 KiB and a hook that writes more than
/// that blocks until somebody reads; bounded because what is kept is a journal
/// line, not a log. Everything past [`MAX_STDERR`] is read and discarded, so
/// the hook is never blocked by it.
struct StderrDrain {
    kept: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: Option<std::sync::mpsc::Receiver<()>>,
}

impl StderrDrain {
    fn start(pipe: Option<std::process::ChildStderr>) -> Self {
        let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let Some(pipe) = pipe else { return Self { kept, done: None } };
        let (tx, rx) = std::sync::mpsc::channel();
        let sink = std::sync::Arc::clone(&kept);
        let spawned =
            std::thread::Builder::new().name("artm-hook-stderr".into()).spawn(move || {
                drain_bounded(pipe, &sink);
                let _ = tx.send(());
            });
        // A thread that could not be started leaves the pipe unread, which is
        // the deadlock this exists to avoid -- but only for a hook that
        // writes 64 KiB, and the timeout still bounds it.
        Self { kept, done: spawned.ok().map(|_| rx) }
    }

    /// What was kept, waiting at most `grace` for the pipe to close. A pipe
    /// still open after that is held by something the hook left behind, and
    /// its reader is left to finish on its own.
    fn finish(self, grace: Duration) -> String {
        if let Some(done) = &self.done {
            let _ = done.recv_timeout(grace);
        }
        let raw = self.kept.lock().map(|k| k.clone()).unwrap_or_default();
        clip_stderr(&raw)
    }
}

/// Read `pipe` to its end, keeping the first [`MAX_STDERR`] bytes in `kept`.
fn drain_bounded(mut pipe: impl std::io::Read, kept: &std::sync::Mutex<Vec<u8>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                if let Ok(mut k) = kept.lock() {
                    let room = MAX_STDERR.saturating_sub(k.len());
                    k.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Trim and clip to [`MAX_STDERR`] at a char boundary, so a multi-byte
/// sequence is never cut in half.
fn clip_stderr(raw: &[u8]) -> String {
    let mut buf = String::from_utf8_lossy(raw).trim().to_owned();
    if buf.len() > MAX_STDERR {
        let cut = (0..=MAX_STDERR).rev().find(|i| buf.is_char_boundary(*i)).unwrap_or(0);
        buf.truncate(cut);
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_config::Millis;

    fn spec(on: &str, run: &[&str]) -> HookSpec {
        HookSpec {
            on: on.to_owned(),
            run: run.iter().map(|s| (*s).to_owned()).collect(),
            timeout: Millis(1_000),
            on_failure: HookFailure::Warn,
        }
    }

    fn vars() -> HookVars {
        HookVars {
            run_id: "run:7".into(),
            session: "sess:1".into(),
            worktree: PathBuf::from("/w/proj/feat"),
            run_dir: PathBuf::from("/state/run/7"),
            branch: "feat/login".into(),
            state: "finished".into(),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn an_argv_is_an_argv_and_its_variables_are_substituted_word_by_word() {
        let s = spec("run.post_finish", &["notify-send", "artm", "${run_id} ${state}"]);
        let argv = resolve_argv(&s, &vars().to_vars()).expect("resolved");
        assert_eq!(argv, ["notify-send", "artm", "run:7 finished"]);
        assert_eq!(argv.len(), 3, "no word was split and nothing was quoted");
    }

    #[test]
    fn a_hook_may_name_the_worktree_and_the_run_directory() {
        let s = spec("worktree.post_create", &["direnv", "allow", "${worktree}"]);
        let argv = resolve_argv(&s, &vars().to_vars()).expect("resolved");
        assert_eq!(argv, ["direnv", "allow", "/w/proj/feat"]);
    }

    /// A hook that silently ran `direnv allow ""` is worse than one that did
    /// not run.
    #[test]
    fn an_unknown_variable_is_an_error_rather_than_an_empty_word() {
        let s = spec("run.pre_start", &["echo", "${not_a_variable}"]);
        let e = resolve_argv(&s, &vars().to_vars()).expect_err("unknown variable");
        assert!(matches!(e, Error::Config(_)), "{e:?}");
        assert!(e.to_string().contains("run.pre_start"), "{e}");
    }

    #[test]
    fn a_hook_on_a_point_artm_does_not_reach_is_refused_with_the_list() {
        let s = spec("run.half_time", &["echo", "hi"]);
        let e = resolve_argv(&s, &vars().to_vars()).expect_err("unknown point");
        let text = e.to_string();
        assert!(text.contains("run.pre_start"), "the message lists the points: {text}");
    }

    #[test]
    fn a_hook_with_no_command_is_refused() {
        let s = spec("run.pre_start", &[]);
        assert!(resolve_argv(&s, &vars().to_vars()).is_err());
    }

    #[test]
    fn a_hook_whose_words_all_resolve_to_nothing_is_refused() {
        let v = HookVars { branch: String::new(), ..vars() };
        let s = spec("run.pre_start", &["${branch}"]);
        let e = resolve_argv(&s, &v.to_vars()).expect_err("empty command");
        assert!(e.to_string().contains("empty command"), "{e}");
    }

    /// The classification `artm-config`'s SPEC asks for: `run.*` inside the
    /// run's sandbox, everything else on the host behind `allow_exec`.
    #[test]
    fn run_hooks_go_in_the_sandbox_and_every_other_point_runs_on_the_host() {
        assert_eq!(venue_for("run.pre_start"), Venue::RunSandbox);
        assert_eq!(venue_for("run.post_finish"), Venue::RunSandbox);
        assert_eq!(venue_for("worktree.post_create"), Venue::Host);
        assert_eq!(venue_for("worktree.pre_remove"), Venue::Host);
        assert_eq!(venue_for("session.post_create"), Venue::Host);
        assert_eq!(venue_for("daemon.post_start"), Venue::Host);
        // Every point in the closed list is classified; none falls through.
        for p in HOOK_POINTS {
            let _ = venue_for(p);
        }
    }

    #[test]
    fn a_host_hook_without_allow_exec_is_not_run_and_says_how_to_allow_it() {
        let mut x = HookExecutor::new(false);
        let hooks = vec![spec("worktree.post_create", &["direnv", "allow", "${worktree}"])];
        let ran = x
            .run_point("worktree.post_create", &hooks, &vars(), None, None)
            .expect("a warn hook does not fail the point");
        assert_eq!(ran, 0);
        let rec = &x.journal()[0];
        assert_eq!(rec.venue, Venue::Host);
        match &rec.outcome {
            HookOutcome::NotRun { reason } => {
                assert!(reason.contains("allow_exec"), "{reason}");
                assert!(reason.contains("artm trust"), "{reason}");
            }
            other => panic!("expected NotRun, got {other:?}"),
        }
        assert!(x.had_failures(), "a hook that did not run is a failure worth seeing");
    }

    /// The quiet downgrade this must never make.
    #[test]
    fn a_run_hook_with_no_sandbox_is_not_run_on_the_host_instead() {
        let mut x = HookExecutor::new(true);
        let hooks = vec![spec("run.pre_start", &["echo", "hi"])];
        x.run_point("run.pre_start", &hooks, &vars(), None, None).expect("warn");
        match &x.journal()[0].outcome {
            HookOutcome::NotRun { reason } => {
                assert!(reason.contains("not run on the host"), "{reason}");
            }
            other => panic!("expected NotRun, got {other:?}"),
        }
    }

    #[test]
    fn a_failing_hook_whose_on_failure_is_fail_stops_the_point_and_is_still_journalled() {
        let mut x = HookExecutor::new(false);
        let hooks = vec![HookSpec {
            on_failure: HookFailure::Fail,
            ..spec("session.post_create", &["true"])
        }];
        let e = x
            .run_point("session.post_create", &hooks, &vars(), None, None)
            .expect_err("on_failure = fail");
        assert!(matches!(e, Error::Refused(_)), "{e:?}");
        assert_eq!(x.journal().len(), 1, "journalled even though it aborted the point");
    }

    #[test]
    fn hooks_run_in_configuration_order_and_only_for_their_own_point() {
        let mut x = HookExecutor::new(false);
        let hooks = vec![
            spec("run.pre_start", &["a"]),
            spec("worktree.post_create", &["b"]),
            spec("run.pre_start", &["c"]),
        ];
        x.run_point("run.pre_start", &hooks, &vars(), None, None).expect("warn");
        let argv0: Vec<_> = x.journal().iter().map(|r| r.argv[0].clone()).collect();
        assert_eq!(argv0, ["a", "c"], "configuration order, and nothing else's point");
    }

    #[test]
    fn an_unknown_point_passed_to_the_executor_is_a_config_error() {
        let mut x = HookExecutor::new(true);
        assert!(x.run_point("run.half_time", &[], &vars(), None, None).is_err());
    }

    #[test]
    fn the_journal_is_serialisable_so_the_daemon_can_write_it_beside_the_transcript() {
        let rec = HookRecord {
            point: "run.post_finish".into(),
            argv: vec!["notify-send".into(), "done".into()],
            venue: Venue::RunSandbox,
            outcome: HookOutcome::TimedOut { after_ms: 30_000 },
            elapsed_ms: 30_004,
        };
        let json = serde_json::to_string(&rec).expect("serialises");
        assert!(json.contains("\"timed_out\""), "{json}");
        let back: HookRecord = serde_json::from_str(&json).expect("round trips");
        assert_eq!(back, rec);
    }

    /// Ignored because it forks. Run it deliberately:
    /// `cargo test -p artm-run hooks -- --ignored`.
    #[test]
    #[ignore = "spawns a process; nothing in artm-run's default test run forks"]
    fn a_host_hook_with_allow_exec_runs_and_a_failing_one_keeps_its_stderr() {
        let mut x = HookExecutor::new(true);
        let hooks =
            vec![spec("session.post_create", &["true"]), spec("session.post_create", &["false"])];
        let ran = x.run_point("session.post_create", &hooks, &vars(), None, None).expect("warn");
        assert_eq!(ran, 1);
        assert_eq!(x.journal()[0].outcome, HookOutcome::Ok);
        assert!(matches!(x.journal()[1].outcome, HookOutcome::Failed { code: Some(1), .. }));
    }

    /// Ignored because it forks and then has to be killed.
    #[test]
    #[ignore = "spawns a process; nothing in artm-run's default test run forks"]
    fn a_hook_that_outlives_its_timeout_is_signalled_and_journalled_as_timed_out() {
        let mut x = HookExecutor::new(true);
        let hooks = vec![HookSpec {
            timeout: Millis(200),
            ..spec("session.post_create", &["sleep", "30"])
        }];
        x.run_point("session.post_create", &hooks, &vars(), None, None).expect("warn");
        assert!(matches!(x.journal()[0].outcome, HookOutcome::TimedOut { .. }));
    }

    /// Rule 7 refuses an unobserved writable bind, and sandboxed hooks used to
    /// be planned with no observations at all, so every one was refused. The
    /// plan now observes them; `NullSandbox` still runs every rail and forks
    /// nothing.
    #[test]
    fn a_sandboxed_hook_is_planned_with_its_writable_binds_observed() {
        let root = std::env::temp_dir().join(format!("artm-hook-plan-{}", std::process::id()));
        let (wt, run_dir) = (root.join("wt"), root.join("run"));
        std::fs::create_dir_all(&wt).expect("worktree");
        std::fs::create_dir_all(&run_dir).expect("run dir");
        let base = SandboxProfile::for_run(&wt, &run_dir, vec!["bash".into()]);
        let backend = artm_sandbox::NullSandbox::because("a test plans, it does not run");

        let unobserved = ProfileContext::new(&base, None);
        assert!(backend.plan(&unobserved, &Environment::from_parent()).is_err(), "rule 7");

        let spec = plan_sandboxed_hook(&backend, &base, &["true".to_owned()])
            .expect("observed binds pass rule 7");
        assert_eq!(spec.argv, [OsString::from("true")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The drain keeps a bounded prefix and still reads to the end, so a
    /// writer is never left blocked on a full pipe.
    #[test]
    fn the_stderr_drain_reads_everything_and_keeps_a_bounded_prefix() {
        let big = vec![b'e'; 1024 * 1024];
        let kept = std::sync::Mutex::new(Vec::new());
        let mut reader = std::io::Cursor::new(big);
        drain_bounded(&mut reader, &kept);
        assert_eq!(reader.position(), 1024 * 1024, "read to the end");
        assert_eq!(kept.lock().expect("unpoisoned").len(), MAX_STDERR);
        assert_eq!(clip_stderr("  é \n".as_bytes()), "é");
    }

    /// A hook that writes more than a pipe holds to stderr used to block on
    /// the write, never exit, and be reported as timed out.
    #[test]
    #[ignore = "spawns a process; nothing in artm-run's default test run forks"]
    fn a_hook_that_floods_stderr_still_finishes_and_keeps_a_bounded_prefix() {
        let mut x = HookExecutor::new(true);
        let hooks = vec![HookSpec {
            timeout: Millis(10_000),
            ..spec("session.post_create", &["sh", "-c", "head -c 300000 /dev/zero >&2; exit 3"])
        }];
        x.run_point("session.post_create", &hooks, &vars(), None, None).expect("warn");
        let HookOutcome::Failed { code, stderr } = &x.journal()[0].outcome else {
            panic!("{:?}", x.journal()[0].outcome)
        };
        assert_eq!(*code, Some(3));
        assert_eq!(stderr.len(), MAX_STDERR);
    }

    /// A background child that inherits stderr keeps the pipe open after the
    /// hook exits; the executor must not wait on it for ever.
    #[test]
    #[ignore = "spawns a process; nothing in artm-run's default test run forks"]
    fn a_background_child_holding_stderr_does_not_hold_the_hook_open() {
        let mut x = HookExecutor::new(true);
        let hooks = vec![HookSpec {
            timeout: Millis(10_000),
            ..spec("session.post_create", &["sh", "-c", "sleep 5 & echo bye >&2; exit 1"])
        }];
        let started = Instant::now();
        x.run_point("session.post_create", &hooks, &vars(), None, None).expect("warn");
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        assert!(
            matches!(&x.journal()[0].outcome, HookOutcome::Failed { stderr, .. } if stderr == "bye")
        );
    }

    /// A timeout reaches the hook's whole process group, not only its first
    /// process.
    #[test]
    #[ignore = "spawns a process; nothing in artm-run's default test run forks"]
    fn a_timeout_kills_the_hooks_whole_process_group() {
        let dir = std::env::temp_dir().join(format!("artm-hook-pg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch");
        let marker = dir.join("survived");
        let script = format!("(sleep 2; touch {}) & sleep 30", marker.display());
        let mut x = HookExecutor::new(true);
        let hooks = vec![HookSpec {
            timeout: Millis(300),
            ..spec("session.post_create", &["sh", "-c", &script])
        }];
        x.run_point("session.post_create", &hooks, &vars(), None, None).expect("warn");
        assert!(matches!(x.journal()[0].outcome, HookOutcome::TimedOut { .. }));
        std::thread::sleep(Duration::from_secs(3));
        assert!(!marker.exists(), "the background child was killed with the group");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
