//! The backends: `bwrap` for real, and an honest passthrough for machines
//! without it.
//!
//! Shelling out to `bwrap` rather than calling `clone3` and `mount` directly is
//! the same decision `artm-worktree` made about `git` (ADR-0006), for the same
//! reasons: bubblewrap's argument list *is* the specification for what artm
//! wants, it needs no new Rust dependency, every invocation is one a user can
//! retype, and reimplementing it would mean maintaining a second opinion about
//! user namespaces. It also keeps the setuid question where it belongs — in a
//! binary a distribution audits — rather than in artm.
//!
//! # Degrading honestly
//!
//! Bubblewrap is absent on some machines and unusable on others: hardened
//! kernels disable unprivileged user namespaces outright, and a container
//! without `CAP_SYS_ADMIN` cannot nest one. There are three possible stances and
//! this crate implements all three, chosen by [`Requirement`]: *required* (a run
//! fails rather than running unisolated), *preferred* (fall back and say so
//! loudly, carrying the reason), *disabled*. What the crate never does is
//! pretend: [`NullSandbox`] cannot be built without a reason string, and it
//! reports its own name as `none`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use artm_core::{Error, Result};

use crate::argv::{build_argv, render_argv};
use crate::profile::Environment;
use crate::rails::{ProfileContext, check_profile, refusal_error};

/// Everything needed to start the sandboxed process.
///
/// The output of the pure part of this crate and the input to whatever spawns:
/// `artm-pty`'s `PtyConfig` for the run's shell, `std::process::Command` for a
/// one-shot. It carries no file descriptors and no state, so it can be logged,
/// stored with the run, and compared in a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    /// The complete argv, `argv[0]` included.
    pub argv: Vec<OsString>,
    /// The working directory for the **launcher** — the host side. The working
    /// directory *inside* is `--chdir` in the argv.
    pub host_cwd: PathBuf,
    /// Environment for the launcher itself. Empty for `bwrap`, which needs
    /// nothing: the sandbox's own environment is built with `--setenv`.
    pub host_env: Vec<(OsString, OsString)>,
    /// Which backend produced this, for logs and for `artm doctor`.
    pub backend: &'static str,
}

impl LaunchSpec {
    /// The program to execute.
    pub fn program(&self) -> Result<&OsString> {
        self.argv.first().ok_or_else(|| Error::Config("LaunchSpec.argv is empty".into()))
    }

    /// The invocation as a human would retype it.
    #[must_use]
    pub fn display(&self) -> String {
        render_argv(&self.argv)
    }
}

/// What a probe found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub backend: &'static str,
    /// The binary that answered, if any.
    pub binary: Option<PathBuf>,
    pub version: Option<(u32, u32, u32)>,
    /// Whether the kernel permits unprivileged user namespaces, as far as
    /// `/proc/sys` admits. `None` where the knobs do not exist, which is the
    /// normal case on a kernel built without them.
    pub user_namespaces: Option<bool>,
}

/// Building and launching isolated processes.
///
/// A trait for the same reason `GitBackend` is one: so the rails and the argv
/// builder are testable without spawning anything, and so `artm doctor` can
/// report a missing or too-old `bwrap` instead of failing obscurely at the first
/// run.
pub trait SandboxBackend: std::fmt::Debug {
    /// `"bwrap"` or `"none"`.
    fn name(&self) -> &'static str;

    /// Whether this backend can actually be used here.
    ///
    /// `Err(Error::Unsupported)` names exactly what is missing — an absent
    /// binary, a version below the floor, a kernel with user namespaces turned
    /// off — because "sandboxing unavailable" is not an actionable sentence.
    fn probe(&self) -> Result<Probe>;

    /// Check the rails and render the launch, without spawning.
    ///
    /// Refuses with [`Error::Refused`] listing **every** rule the profile
    /// broke.
    fn plan(&self, ctx: &ProfileContext<'_>, parent: &Environment) -> Result<LaunchSpec>;

    /// Spawn the planned process, with stdio as given.
    ///
    /// The run's shell does not come through here — it is spawned on a pty by
    /// `artm-pty` from [`LaunchSpec::argv`]. This is for the one-shot calls: a
    /// probe, a sandboxed formatter, `artm doctor`.
    fn spawn(&self, spec: &LaunchSpec, stdio: StdioPolicy) -> Result<std::process::Child> {
        let program = spec.program()?;
        let mut cmd = command_for(spec)?;
        match stdio {
            StdioPolicy::Null => {
                cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
            }
            StdioPolicy::Piped => {
                cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            }
        }
        tracing::debug!(backend = self.name(), argv = %spec.display(), "sandbox spawn");
        cmd.spawn().map_err(|e| launch_io_error(program, &e))
    }

    /// Run to completion and collect the output.
    ///
    /// A **non-zero exit from the command** is returned in [`Captured`], not as
    /// an error: a command failing is the command's business. A failure to
    /// *build the sandbox* is an [`Error::Subprocess`] carrying `bwrap`'s
    /// stderr, which is the only thing that ever explains a failed bind.
    fn run(&self, spec: &LaunchSpec) -> Result<Captured> {
        let program = spec.program()?;
        let mut cmd = command_for(spec)?;
        cmd.stdin(Stdio::null());
        tracing::debug!(backend = self.name(), argv = %spec.display(), "sandbox run");
        let out = cmd.output().map_err(|e| launch_io_error(program, &e))?;
        let captured = Captured {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        if let Some(message) = setup_failure(&captured) {
            return Err(Error::Subprocess {
                program: spec.display(),
                status: captured.code.map_or_else(|| "signal".to_owned(), |c| c.to_string()),
                stderr: message,
            });
        }
        Ok(captured)
    }
}

/// The `Command` for a spec, with the one subtlety that bit on first contact
/// with a real `bwrap`.
///
/// `env_clear` is right — the launcher must not hand its own environment to
/// anything — but it also removes the `PATH` that `Command` uses to *find* a
/// program named without a slash, so `Command::new("bwrap").env_clear()` fails
/// with `NotFound` on a machine that has bubblewrap installed. The parent's
/// `PATH` is therefore restored for the lookup when the spec does not set one
/// and the program is not absolute. This says nothing about the sandbox's own
/// environment, which comes from `--clearenv` and `--setenv` inside the argv.
fn command_for(spec: &LaunchSpec) -> Result<Command> {
    let program = spec.program()?;
    let mut cmd = Command::new(program);
    cmd.args(&spec.argv[1..]);
    cmd.current_dir(&spec.host_cwd);
    cmd.env_clear();
    cmd.envs(spec.host_env.iter().map(|(k, v)| (k, v)));
    let needs_lookup = !Path::new(program).is_absolute();
    let sets_path = spec.host_env.iter().any(|(k, _)| k == "PATH");
    if let Some(path) = std::env::var_os("PATH").filter(|_| needs_lookup && !sets_path) {
        cmd.env("PATH", path);
    }
    Ok(cmd)
}

/// What to do with the child's streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdioPolicy {
    /// stdout to `/dev/null`, stderr kept: enough to explain a failure and
    /// nothing else. The default for anything artm runs on its own behalf,
    /// because a sandboxed child must never inherit artm's terminal.
    Null,
    /// Both piped.
    Piped,
}

/// The result of running a sandboxed command to completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    /// `None` means it was signalled.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Captured {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// Whether a captured failure is `bwrap` failing to build the sandbox, rather
/// than the command inside failing.
///
/// Measured against 0.13.1: a setup failure exits 1 and writes a line beginning
/// `bwrap: ` — `bwrap: Can't find source path /nonexistent: No such file or
/// directory`. That line is the entire diagnosis of a bad bind, and folding it
/// into an `Io` error would throw it away.
#[must_use]
pub fn setup_failure(captured: &Captured) -> Option<String> {
    if captured.ok() {
        return None;
    }
    let line = captured.stderr.lines().find(|l| l.trim_start().starts_with("bwrap: "))?;
    Some(line.trim().to_owned())
}

fn launch_io_error(program: &OsString, e: &std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::NotFound => Error::Unsupported(format!(
            "sandbox binary {program:?} not found; artm needs bubblewrap >= {}.{}.{}",
            MIN_BWRAP_VERSION.0, MIN_BWRAP_VERSION.1, MIN_BWRAP_VERSION.2
        )),
        std::io::ErrorKind::PermissionDenied => {
            Error::Unsupported(format!("sandbox binary {program:?} is not executable by this user"))
        }
        _ => Error::Io(std::io::Error::new(e.kind(), format!("spawning {program:?}: {e}"))),
    }
}

/// The oldest `bwrap` artm will drive.
///
/// 0.4.0 is where `--die-with-parent` landed, and the default profile uses it:
/// without it a sandbox can outlive the daemon that made it, which is the one
/// failure mode an *ephemeral* per-run sandbox must not have. An older binary is
/// refused by name rather than producing a usage error at the first launch.
pub const MIN_BWRAP_VERSION: (u32, u32, u32) = (0, 4, 0);

/// Parse a `bwrap --version` string: `bubblewrap 0.13.1`.
///
/// Shaped after `artm-worktree::parse_git_version` — find the first
/// numeric-looking word and read dotted components, tolerating a missing patch
/// level and trailing text.
#[must_use]
pub fn parse_bwrap_version(s: &str) -> Option<(u32, u32, u32)> {
    let word = s.split_whitespace().find(|w| w.chars().next().is_some_and(char::is_numeric))?;
    let mut parts = word.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    // A distribution patch suffix (`1-2ubuntu3`) must not sink the parse.
    let patch = parts
        .next()
        .map(|p| p.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("0"))
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    Some((major, minor, patch))
}

/// Whether a `bwrap` version is new enough.
#[must_use]
pub fn bwrap_version_ok(v: (u32, u32, u32)) -> bool {
    v >= MIN_BWRAP_VERSION
}

/// Read a `/proc/sys` knob as a boolean, `None` if it does not exist.
fn sysctl_bool(path: &str) -> Option<bool> {
    let text = std::fs::read_to_string(path).ok()?;
    let n: i64 = text.trim().parse().ok()?;
    Some(n != 0)
}

/// Whether the kernel admits to allowing unprivileged user namespaces.
///
/// Two knobs, neither universal: Debian's `kernel.unprivileged_userns_clone`
/// and the mainline `user.max_user_namespaces`. A `None` is not a failure — most
/// kernels expose only one of them — so this is evidence, not proof. The only
/// proof is building a sandbox, which is what [`BwrapSandbox::selftest`] does.
#[must_use]
pub fn user_namespaces_available() -> Option<bool> {
    let clone = sysctl_bool("/proc/sys/kernel/unprivileged_userns_clone");
    let max = sysctl_bool("/proc/sys/user/max_user_namespaces");
    match (clone, max) {
        // Either knob at zero is a definite no.
        (Some(false), _) | (_, Some(false)) => Some(false),
        (None, None) => None,
        _ => Some(true),
    }
}

/// The real backend: bubblewrap as a subprocess.
#[derive(Debug, Clone)]
pub struct BwrapSandbox {
    pub binary: PathBuf,
}

impl Default for BwrapSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl BwrapSandbox {
    #[must_use]
    pub fn new() -> Self {
        Self { binary: PathBuf::from("bwrap") }
    }

    /// Use a specific binary, for a test or an unusual installation.
    #[must_use]
    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self { binary: binary.into() }
    }

    /// `bwrap --version`, verbatim.
    pub fn version_string(&self) -> Result<String> {
        let out = Command::new(&self.binary)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| launch_io_error(&self.binary.clone().into_os_string(), &e))?;
        if !out.status.success() {
            return Err(Error::Subprocess {
                program: format!("{} --version", self.binary.display()),
                status: out.status.code().map_or_else(|| "signal".to_owned(), |c| c.to_string()),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// Prove a sandbox can actually be built, by building one.
    ///
    /// [`Self::probe`] reads a version and two sysctls; neither proves anything.
    /// This runs `program` inside a minimal sandbox and reports what `bwrap`
    /// said if it could not. `program` must be an absolute path to something
    /// harmless that exits 0 — in practice a shell with `-c true`, since the
    /// sandbox may contain no coreutils at all.
    ///
    /// Never called implicitly: it spawns a process, and this crate's callers
    /// decide when that is acceptable.
    pub fn selftest(&self, program: &Path, args: &[&str]) -> Result<()> {
        let mut argv: Vec<OsString> = vec![
            self.binary.clone().into_os_string(),
            "--unshare-user".into(),
            "--ro-bind".into(),
            "/".into(),
            "/".into(),
            "--chdir".into(),
            "/".into(),
            "--clearenv".into(),
            "--".into(),
            program.to_owned().into_os_string(),
        ];
        argv.extend(args.iter().map(OsString::from));

        let spec = LaunchSpec {
            argv,
            host_cwd: PathBuf::from("/"),
            host_env: Vec::new(),
            backend: "bwrap",
        };
        let captured = self.run(&spec)?;
        if captured.ok() {
            Ok(())
        } else {
            Err(Error::Unsupported(format!(
                "bubblewrap is installed but a minimal sandbox exited {}: {}",
                captured.code.map_or_else(|| "on a signal".to_owned(), |c| c.to_string()),
                captured.stderr.trim()
            )))
        }
    }
}

impl SandboxBackend for BwrapSandbox {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn probe(&self) -> Result<Probe> {
        let raw = self.version_string()?;
        let version = parse_bwrap_version(&raw).ok_or_else(|| {
            Error::Unsupported(format!("cannot read a version out of `bwrap --version`: {raw:?}"))
        })?;
        if !bwrap_version_ok(version) {
            return Err(Error::Unsupported(format!(
                "bubblewrap {}.{}.{} is too old; artm needs >= {}.{}.{} for --die-with-parent, \
                 without which a sandbox can outlive the daemon that made it",
                version.0,
                version.1,
                version.2,
                MIN_BWRAP_VERSION.0,
                MIN_BWRAP_VERSION.1,
                MIN_BWRAP_VERSION.2
            )));
        }
        let user_namespaces = user_namespaces_available();
        if user_namespaces == Some(false) {
            return Err(Error::Unsupported(
                "the kernel does not allow unprivileged user namespaces \
                 (kernel.unprivileged_userns_clone or user.max_user_namespaces is 0), so \
                 bubblewrap cannot build a sandbox as this user"
                    .to_owned(),
            ));
        }
        Ok(Probe {
            backend: "bwrap",
            binary: Some(self.binary.clone()),
            version: Some(version),
            user_namespaces,
        })
    }

    fn plan(&self, ctx: &ProfileContext<'_>, parent: &Environment) -> Result<LaunchSpec> {
        let refusals = check_profile(ctx);
        if !refusals.is_empty() {
            return Err(refusal_error(&refusals));
        }
        let mut argv = vec![self.binary.clone().into_os_string()];
        argv.extend(build_argv(ctx.profile, parent));
        Ok(LaunchSpec {
            argv,
            // The host side starts somewhere that certainly exists; what the
            // command sees is `--chdir` inside.
            host_cwd: PathBuf::from("/"),
            host_env: Vec::new(),
            backend: "bwrap",
        })
    }
}

/// No isolation at all.
///
/// For a machine where bubblewrap is absent or the kernel refuses user
/// namespaces. It runs the profile's command directly, with the profile's
/// environment — the allow-list still applies, so the provider's API key still
/// does not cross — but **every path on the machine is writable** and the
/// refusals it reports are about the profile rather than about what the command
/// can reach.
///
/// It cannot be constructed without a reason, so no code path can quietly end
/// up unsandboxed: the reason is what `artm doctor` and the status bar show.
#[derive(Debug, Clone)]
pub struct NullSandbox {
    reason: String,
}

impl NullSandbox {
    /// Build a passthrough backend, stating why there is no sandbox.
    #[must_use]
    pub fn because(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        tracing::warn!(%reason, "running without a sandbox");
        Self { reason }
    }

    /// Why there is no sandbox.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl SandboxBackend for NullSandbox {
    fn name(&self) -> &'static str {
        "none"
    }

    fn probe(&self) -> Result<Probe> {
        Ok(Probe {
            backend: "none",
            binary: None,
            version: None,
            user_namespaces: user_namespaces_available(),
        })
    }

    fn plan(&self, ctx: &ProfileContext<'_>, parent: &Environment) -> Result<LaunchSpec> {
        // The rails still run. A profile that is illegal under a real sandbox is
        // illegal here too: the rails are about what the profile *claims*, and
        // letting them through unsandboxed would mean the fallback silently
        // accepted more than the real thing.
        let refusals = check_profile(ctx);
        if !refusals.is_empty() {
            return Err(refusal_error(&refusals));
        }
        let profile = ctx.profile;
        tracing::warn!(
            reason = %self.reason,
            cwd = %profile.effective_cwd().display(),
            "launching unsandboxed: the command can reach the whole filesystem"
        );
        Ok(LaunchSpec {
            argv: profile.argv.clone(),
            host_cwd: profile.effective_cwd().to_owned(),
            host_env: profile.env.resolve(parent),
            backend: "none",
        })
    }
}

/// How much the caller insists on isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Requirement {
    /// No sandbox, no run. The right answer when the command is written by a
    /// model and the machine holds anything the user cares about.
    #[default]
    Required,
    /// Use a sandbox if there is one, otherwise run without and say so.
    Preferred,
    /// Deliberately unsandboxed.
    Disabled,
}

/// Choose a backend, reporting honestly what was chosen and why.
///
/// `Required` returns the probe's own `Unsupported` error, which names what is
/// missing. `Preferred` falls back to [`NullSandbox`] carrying that error as its
/// reason, so the fallback can be displayed rather than merely logged.
pub fn detect(requirement: Requirement) -> Result<Box<dyn SandboxBackend>> {
    detect_with(requirement, &BwrapSandbox::new())
}

/// [`detect`] against a specific `bwrap`, for tests and unusual installations.
pub fn detect_with(
    requirement: Requirement,
    bwrap: &BwrapSandbox,
) -> Result<Box<dyn SandboxBackend>> {
    if requirement == Requirement::Disabled {
        return Ok(Box::new(NullSandbox::because("sandboxing is disabled by configuration")));
    }
    match bwrap.probe() {
        Ok(probe) => {
            tracing::info!(?probe, "sandbox backend selected");
            Ok(Box::new(bwrap.clone()))
        }
        Err(e) if requirement == Requirement::Required => Err(e),
        Err(e) => Ok(Box::new(NullSandbox::because(e.to_string()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Bind, SandboxProfile};
    use crate::rails::PathFacts;

    const WT: &str = "/w/proj/feat";
    const RUN: &str = "/state/run/7";

    fn profile() -> SandboxProfile {
        SandboxProfile::for_run(WT, RUN, vec!["bash".into()])
    }

    fn facts() -> Vec<PathFacts> {
        vec![
            PathFacts::plain(WT),
            PathFacts::plain(format!("{RUN}/home")),
            PathFacts::plain(format!("{RUN}/shell")),
        ]
    }

    #[test]
    fn bwrap_versions_are_parsed_and_gated() {
        assert_eq!(parse_bwrap_version("bubblewrap 0.13.1"), Some((0, 13, 1)));
        assert_eq!(parse_bwrap_version("bubblewrap 0.4"), Some((0, 4, 0)));
        assert_eq!(parse_bwrap_version("bubblewrap 0.6.1-2ubuntu3"), Some((0, 6, 1)));
        assert_eq!(parse_bwrap_version("nonsense"), None);
        assert!(bwrap_version_ok((0, 13, 1)));
        assert!(bwrap_version_ok((0, 4, 0)));
        assert!(!bwrap_version_ok((0, 3, 3)), "below the --die-with-parent floor");
        assert!(!bwrap_version_ok((0, 1, 0)));
    }

    #[test]
    fn a_plan_puts_the_binary_first_and_the_command_last() {
        let p = profile();
        let f = facts();
        let ctx = ProfileContext::new(&p, None).with_facts(&f);
        let spec = BwrapSandbox::with_binary("/usr/bin/bwrap")
            .plan(&ctx, &Environment::default())
            .expect("the default profile must plan");
        assert_eq!(spec.argv[0], OsString::from("/usr/bin/bwrap"));
        assert_eq!(spec.argv.last().unwrap(), &OsString::from("bash"));
        assert_eq!(spec.backend, "bwrap");
        assert!(spec.host_env.is_empty(), "bwrap needs no environment of its own");
        assert!(spec.display().starts_with("/usr/bin/bwrap "));
    }

    #[test]
    fn a_refused_profile_never_becomes_a_launch() {
        let p = profile().with_bind(Bind::rw("/srv/elsewhere/deep/tree"));
        let mut f = facts();
        f.push(PathFacts::plain("/srv/elsewhere/deep/tree"));
        let ctx = ProfileContext::new(&p, None).with_facts(&f);
        for backend in [
            Box::new(BwrapSandbox::new()) as Box<dyn SandboxBackend>,
            Box::new(NullSandbox::because("test")),
        ] {
            let err = backend.plan(&ctx, &Environment::default()).unwrap_err();
            assert!(matches!(err, Error::Refused(_)), "{} returned {err:?}", backend.name());
            assert!(err.to_string().contains("rule 2"), "{err}");
        }
    }

    #[test]
    fn the_null_backend_cannot_exist_without_saying_why() {
        let null = NullSandbox::because("bubblewrap is not installed");
        assert_eq!(null.name(), "none");
        assert!(null.reason().contains("not installed"));

        let p = profile();
        let f = facts();
        let ctx = ProfileContext::new(&p, None).with_facts(&f);
        let spec = null.plan(&ctx, &Environment::default()).expect("plan");
        assert_eq!(spec.argv, vec![OsString::from("bash")], "no wrapper at all");
        assert_eq!(spec.host_cwd, Path::new(WT));
        assert_eq!(spec.backend, "none");
        // The environment allow-list still applies: that part is not the
        // sandbox's doing.
        let parent = Environment::from_pairs([("PATH", "/bin"), ("ANTHROPIC_API_KEY", "sk-x")]);
        let spec = null.plan(&ctx, &parent).expect("plan");
        assert!(spec.host_env.iter().any(|(k, _)| k == "PATH"));
        assert!(!spec.host_env.iter().any(|(k, _)| k == "ANTHROPIC_API_KEY"));
    }

    #[test]
    fn a_missing_binary_reports_what_is_missing_rather_than_panicking() {
        let bwrap = BwrapSandbox::with_binary("/nonexistent/bwrap-xyz");
        let err = bwrap.probe().unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("not found"), "{text}");
        assert!(text.contains("bubblewrap >= 0.4.0"), "{text}");
    }

    #[test]
    fn a_required_sandbox_fails_the_run_while_a_preferred_one_falls_back_with_the_reason() {
        let absent = BwrapSandbox::with_binary("/nonexistent/bwrap-xyz");

        let err = detect_with(Requirement::Required, &absent).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)));

        let backend = detect_with(Requirement::Preferred, &absent).expect("fallback");
        assert_eq!(backend.name(), "none", "a preferred sandbox degrades rather than failing");

        let backend = detect_with(Requirement::Disabled, &absent).expect("disabled");
        assert_eq!(backend.name(), "none");
    }

    /// `bwrap`'s stderr is the only thing that explains a failed bind, so it
    /// must survive as an `Error::Subprocess` rather than being folded into
    /// `Io`.
    #[test]
    fn a_sandbox_setup_failure_is_distinguished_from_a_command_failure() {
        let setup = Captured {
            code: Some(1),
            stdout: String::new(),
            stderr: "bwrap: Can't find source path /nope: No such file or directory\n".to_owned(),
        };
        let message = setup_failure(&setup).expect("a bwrap: line is a setup failure");
        assert!(message.contains("Can't find source path"));

        // A command that merely failed is not a sandbox failure.
        let command_failed = Captured {
            code: Some(2),
            stdout: String::new(),
            stderr: "cc: no such file".to_owned(),
        };
        assert_eq!(setup_failure(&command_failed), None);
        assert_eq!(
            setup_failure(&Captured {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new()
            }),
            None
        );
    }

    #[test]
    fn the_subprocess_error_carries_the_stderr_that_explains_the_failure() {
        // The shape the backend produces, asserted directly: the mapping is the
        // contract, and `Error::Subprocess` exists in artm-core for exactly
        // this.
        let err = Error::Subprocess {
            program: "bwrap --ro-bind /nope /nope -- bash".to_owned(),
            status: "1".to_owned(),
            stderr: "bwrap: Can't find source path /nope".to_owned(),
        };
        let text = err.to_string();
        assert!(text.contains("Can't find source path"), "{text}");
        assert!(text.contains("bwrap"), "{text}");
    }

    /// Whatever this machine is, the probe must answer rather than hang or
    /// panic — and if bubblewrap is here, it must be new enough.
    #[test]
    fn probing_this_machine_gives_a_definite_answer() {
        match BwrapSandbox::new().probe() {
            Ok(probe) => {
                assert_eq!(probe.backend, "bwrap");
                let v = probe.version.expect("a successful probe knows the version");
                assert!(bwrap_version_ok(v), "{v:?} passed the probe but is below the floor");
            }
            Err(e) => assert!(
                matches!(e, Error::Unsupported(_) | Error::Subprocess { .. }),
                "a failed probe must explain itself, got {e:?}"
            ),
        }
    }
}
