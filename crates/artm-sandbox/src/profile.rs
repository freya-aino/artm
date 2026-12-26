//! The profile: a declarative description of one run's isolation.
//!
//! A profile is data, not behaviour. It says what is bound where, what is
//! masked, whether there is a network, and which environment variables survive.
//! Nothing here reads the filesystem or the environment — that is what makes
//! [`crate::argv::build_argv`] a pure function and the golden argv tests
//! possible.
//!
//! The one piece of state the builder genuinely needs from outside is the
//! parent's environment, and it arrives as an explicit [`Environment`] snapshot
//! rather than being read behind the caller's back.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How a path is attached inside the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindMode {
    /// `--ro-bind`. The overwhelming majority of a profile.
    ReadOnly,
    /// `--bind`. Confined to the run's worktree and run directory by rule 2.
    ReadWrite,
    /// `--dev-bind`: read-write *and* permits device nodes. Only ever wanted for
    /// specific entries under `/dev`, so it answers to rule 2 as well.
    Device,
}

impl BindMode {
    /// Whether this mode lets the command change the host filesystem.
    #[must_use]
    pub const fn is_writable(self) -> bool {
        matches!(self, Self::ReadWrite | Self::Device)
    }

    /// The `bwrap` flag, in its plain and `-try` spellings.
    #[must_use]
    pub const fn flag(self, optional: bool) -> &'static str {
        match (self, optional) {
            (Self::ReadOnly, false) => "--ro-bind",
            (Self::ReadOnly, true) => "--ro-bind-try",
            (Self::ReadWrite, false) => "--bind",
            (Self::ReadWrite, true) => "--bind-try",
            (Self::Device, false) => "--dev-bind",
            (Self::Device, true) => "--dev-bind-try",
        }
    }
}

/// One path made visible inside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bind {
    /// The host path.
    pub src: PathBuf,
    /// Where it appears inside. Usually the same, so a path a model prints is a
    /// path a human can `cd` to.
    pub dst: PathBuf,
    pub mode: BindMode,
    /// Tolerate a missing source (`--ro-bind-try`).
    ///
    /// Load-bearing for the system roots: `/nix` exists on one developer's
    /// machine and `/lib64` on another's, and a profile that refuses to start
    /// because `/opt` is absent would be useless.
    #[serde(default)]
    pub optional: bool,
}

impl Bind {
    /// A read-only bind at the same path inside and out.
    #[must_use]
    pub fn ro(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self { src: path.clone(), dst: path, mode: BindMode::ReadOnly, optional: false }
    }

    /// A read-write bind at the same path inside and out.
    #[must_use]
    pub fn rw(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self { src: path.clone(), dst: path, mode: BindMode::ReadWrite, optional: false }
    }

    /// A device bind (read-write, device nodes permitted) at the same path.
    #[must_use]
    pub fn dev(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self { src: path.clone(), dst: path, mode: BindMode::Device, optional: false }
    }

    /// Mount `src` at a different path inside.
    #[must_use]
    pub fn at(mut self, dst: impl Into<PathBuf>) -> Self {
        self.dst = dst.into();
        self
    }

    /// Tolerate a missing source.
    #[must_use]
    pub const fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
}

/// Something hidden from the command entirely.
///
/// Masking is how a profile denies a path that would otherwise be visible
/// through a wider bind — a credential file inside a directory tree that is
/// legitimately read-only, say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mask {
    /// An empty `tmpfs` over a directory.
    Dir(PathBuf),
    /// `/dev/null` bound read-only over a file.
    ///
    /// `bwrap` has no file-masking primitive, and this is the idiom: the source
    /// is resolved in the host namespace, where `/dev/null` always exists, so it
    /// works regardless of what the sandbox's own `/dev` looks like.
    File(PathBuf),
}

impl Mask {
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Dir(p) | Self::File(p) => p,
        }
    }
}

/// Whether the command can reach the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    /// A new, empty network namespace: loopback only, no route out.
    #[default]
    Isolated,
    /// The host's network. Needed by a run that fetches dependencies, and it is
    /// the user's call, not artm's.
    Shared,
}

/// Whether the command gets its own PID namespace.
///
/// See ADR-0016 in this crate's `SPEC.md`. The short version: a new PID
/// namespace renumbers every process inside it, and artm supervises the shell
/// through host pids and the pty's foreground process group, so the two cannot
/// both be true at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PidPolicy {
    /// Share the host PID namespace. The default.
    #[default]
    Shared,
    /// `--unshare-pid`. Only valid with [`Supervision::InBand`].
    Isolated,
}

/// How the layers above learn what the shell is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Supervision {
    /// `tcgetpgrp` on the pty plus `kill` on host process groups, which is what
    /// `artm-shell`'s interrupt ladder and stdin-block detection use today.
    /// Requires [`PidPolicy::Shared`].
    #[default]
    HostPgrp,
    /// Terminal control bytes through the line discipline, plus pids that are
    /// only ever compared with other pids from the same namespace. Works under
    /// [`PidPolicy::Isolated`], at the cost of the ladder's last rung.
    InBand,
}

/// What `/dev` looks like inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevPolicy {
    /// `--dev /dev`: a fresh devtmpfs with the handful of nodes a shell needs.
    #[default]
    Minimal,
    /// `--dev-bind /dev /dev`: the host's `/dev`, device nodes and all. An
    /// escape hatch for a run that genuinely needs a GPU, not a default.
    HostDev,
}

/// What `/tmp` looks like inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TmpPolicy {
    /// A private `tmpfs`, which vanishes with the run. "Ephemeral per-run
    /// isolation" is this crate's whole description, and a shared `/tmp` is the
    /// commonest way for one run to see another's leftovers.
    #[default]
    PrivateTmpfs,
    /// Bind the host's `/tmp`.
    HostTmp,
}

/// Whether `/proc` is mounted inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcPolicy {
    /// `--proc /proc`. Measured on Linux 6.18: this works with
    /// [`PidPolicy::Shared`], so mounting `/proc` is not a reason to unshare
    /// pids.
    #[default]
    Mount,
    /// No `/proc` at all. Breaks more than it sounds like it should — `bash`
    /// reads `/proc/self/fd` — so it exists for completeness rather than use.
    Omit,
}

/// Which environment variables cross the boundary.
///
/// Allow-list, never inheritance: the daemon's environment holds the provider
/// API key, and the command inside the sandbox is written by a model.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnvPolicy {
    /// Names copied from the parent **if present**. An absent name is simply not
    /// set, not an error: `COLORTERM` is not worth failing a run over.
    pub pass: Vec<String>,
    /// Names set to an exact value, which wins over a pass-through of the same
    /// name.
    pub set: Vec<(String, String)>,
    /// Inherit the parent's whole environment. Refused by rule 5; the field
    /// exists so that a configuration asking for it gets an explanation rather
    /// than being quietly ignored.
    pub inherit_all: bool,
}

impl EnvPolicy {
    /// Resolve the policy against a parent environment.
    ///
    /// Pure: the parent arrives as data. Output is sorted by name and holds no
    /// duplicates, so the argv it produces is stable enough to pin in a golden
    /// test.
    #[must_use]
    pub fn resolve(&self, parent: &Environment) -> Vec<(OsString, OsString)> {
        let mut out: Vec<(OsString, OsString)> = Vec::new();
        let mut push = |k: OsString, v: OsString| match out.iter_mut().find(|(n, _)| *n == k) {
            Some(slot) => slot.1 = v,
            None => out.push((k, v)),
        };
        for name in &self.pass {
            if let Some(v) = parent.get(name) {
                push(OsString::from(name), v.to_owned());
            }
        }
        for (k, v) in &self.set {
            push(OsString::from(k), OsString::from(v));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Add a pass-through name.
    #[must_use]
    pub fn passing(mut self, name: impl Into<String>) -> Self {
        self.pass.push(name.into());
        self
    }

    /// Add a fixed value.
    #[must_use]
    pub fn setting(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.set.push((name.into(), value.into()));
        self
    }
}

/// A snapshot of an environment, passed to the builder as data.
///
/// [`Environment::from_parent`] is the only function in this crate that reads
/// the process environment, and it is deliberately not called from anywhere the
/// argv builder can reach.
#[derive(Debug, Clone, Default)]
pub struct Environment(Vec<(OsString, OsString)>);

impl Environment {
    /// The current process's environment.
    #[must_use]
    pub fn from_parent() -> Self {
        Self(std::env::vars_os().collect())
    }

    /// A fixed environment, for tests and for a caller that knows better.
    pub fn from_pairs<K, V>(pairs: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Self(pairs.into_iter().map(|(k, v)| (k.into(), v.into())).collect())
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&OsStr> {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_os_str())
    }

    /// Every variable name present, which is what rule 6 inspects.
    pub fn names(&self) -> impl Iterator<Item = &OsStr> {
        self.0.iter().map(|(k, _)| k.as_os_str())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// System paths bound read-only by [`SandboxProfile::for_run`].
///
/// All optional, because no two Linux installations agree on this list: `/nix`
/// is a NixOS machine, `/lib64` a glibc multilib one, `/run/current-system` the
/// toolchain on the former. A profile that refused to start over an absent
/// `/opt` would be useless.
pub const DEFAULT_SYSTEM_ROOTS: &[&str] = &[
    "/nix",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt",
    "/run/current-system",
    "/run/opengl-driver",
];

/// Entries under `/etc` bound read-only by [`SandboxProfile::for_run`].
///
/// Deliberately **not** `/etc` wholesale. `/etc/ssh` holds host private keys and
/// `/etc/shadow` holds hashes; binding the parent directory and then masking
/// them would be one editing mistake away from exposing both. Naming what is
/// needed instead means rule 4 and the default profile agree, which is pinned by
/// `the_default_profile_passes_its_own_rails`.
pub const DEFAULT_ETC_ENTRIES: &[&str] = &[
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/localtime",
    "/etc/ssl",
    "/etc/pki",
    "/etc/ca-certificates",
    "/etc/static",
];

/// Environment variables [`SandboxProfile::for_run`] passes through.
///
/// Every one of these is about rendering text or finding a program. None of them
/// is a credential, and the list is short enough to audit by eye — which is the
/// point of an allow-list.
pub const DEFAULT_ENV_PASS: &[&str] =
    &["PATH", "TERM", "COLORTERM", "LANG", "LC_ALL", "LC_CTYPE", "TZ"];

/// One run's isolation, in full.
///
/// Built once per run and then read-only. It is built around two paths:
///
/// - `worktree` — the git worktree the run works in, from `artm-worktree`.
///   Bound read-write.
/// - `run_dir` — artm's own record of the run: `run.json`, the transcript, the
///   spend. **Not bound at all.** Only two subdirectories of it are, read-write:
///   [`Self::scratch_home`] (`$HOME` inside) and [`Self::shell_dir`], where the
///   shell's rc file, control FIFO, turn scripts and spill logs live —
///   `artm-shell`'s `ShellPlan::prepare` writes into it and the shell inside the
///   sandbox writes to the FIFO, so it is writable of necessity.
///
/// The run directory itself stays out of reach because artm trusts what it
/// reads back from there: a resumed run takes its worktree from `run.json` and
/// its history from `conversation.jsonl`. A run that could rewrite either could
/// name `$HOME` as its next worktree, or forge a user's approval into its own
/// history (review finding C3, 2026-12-26).
///
/// Rule 2 says [`Self::writable_roots`] are the *only* writable places, and
/// rule 3 says they must actually be writable. Between them, "what can this
/// run damage?" has a three-line answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProfile {
    pub worktree: PathBuf,
    pub run_dir: PathBuf,
    /// The working directory inside. Defaults to the worktree.
    pub cwd: Option<PathBuf>,
    pub binds: Vec<Bind>,
    pub masks: Vec<Mask>,
    pub network: Network,
    pub pid: PidPolicy,
    pub supervision: Supervision,
    pub dev: DevPolicy,
    pub tmp: TmpPolicy,
    pub proc_fs: ProcPolicy,
    pub env: EnvPolicy,
    /// A hostname inside, which implies a UTS namespace.
    pub hostname: Option<String>,
    pub unshare_ipc: bool,
    pub unshare_uts: bool,
    pub unshare_cgroup: bool,
    /// `--die-with-parent`: the sandbox cannot outlive the daemon that made it.
    pub die_with_parent: bool,
    /// `--new-session`. Refused on a pty by rule 10; see [`Self::on_pty`].
    pub new_session: bool,
    /// This sandbox will be launched on a pty, with the shell as its session
    /// leader. Not a `bwrap` flag — it is how rule 10 knows that `--new-session`
    /// would take the controlling terminal away.
    pub on_pty: bool,
    /// The command to run inside. `argv[0]` is the program.
    pub argv: Vec<OsString>,
}

impl SandboxProfile {
    /// The default profile for an agent run.
    ///
    /// Network **off**, pids **shared** (ADR-0016), `/tmp` private, environment
    /// allow-listed, `$HOME` pointed at a scratch directory inside the run
    /// directory rather than at the user's real home. The worktree, the scratch
    /// home and the shell directory are writable; the rest of the run directory
    /// is not mounted; everything else the run can see is read-only.
    #[must_use]
    pub fn for_run(
        worktree: impl Into<PathBuf>,
        run_dir: impl Into<PathBuf>,
        argv: Vec<OsString>,
    ) -> Self {
        let worktree = worktree.into();
        let run_dir = run_dir.into();

        let mut binds: Vec<Bind> = DEFAULT_SYSTEM_ROOTS
            .iter()
            .chain(DEFAULT_ETC_ENTRIES)
            .map(|p| Bind::ro(*p).optional())
            .collect();
        binds.push(Bind::rw(worktree.clone()));

        // A home of its own. Tools that insist on writing to `$HOME` get a
        // directory that dies with the run; nothing in the real one is visible,
        // so there is no credential there to leak in the first place. The
        // caller must create it, because `bwrap` fails the launch rather than
        // the command when a bind source, `--chdir` or a binary's `$HOME` is
        // missing.
        //
        // The run directory itself is deliberately *not* bound: `run.json` and
        // the transcript are artm's record of the run, read back on resume, and
        // must not be writable by the thing they describe. `bwrap` creates the
        // intermediate directories on its own root, so the two binds below
        // stand alone.
        let home = Self::scratch_home(&run_dir);
        binds.push(Bind::rw(home.clone()));
        binds.push(Bind::rw(Self::shell_dir(&run_dir)));

        let mut env = EnvPolicy::default();
        for name in DEFAULT_ENV_PASS {
            env.pass.push((*name).to_owned());
        }
        env.set.push(("HOME".to_owned(), home.to_string_lossy().into_owned()));
        env.set.push(("TMPDIR".to_owned(), "/tmp".to_owned()));

        Self {
            cwd: Some(worktree.clone()),
            worktree,
            run_dir,
            binds,
            masks: Vec::new(),
            network: Network::Isolated,
            pid: PidPolicy::Shared,
            supervision: Supervision::HostPgrp,
            dev: DevPolicy::Minimal,
            tmp: TmpPolicy::PrivateTmpfs,
            proc_fs: ProcPolicy::Mount,
            env,
            hostname: None,
            unshare_ipc: true,
            unshare_uts: true,
            unshare_cgroup: true,
            die_with_parent: true,
            // Would call `setsid` and drop the controlling terminal the pty just
            // gave the shell. See rule 10.
            new_session: false,
            on_pty: true,
            argv,
        }
    }

    /// The scratch `$HOME` [`Self::for_run`] gives the command.
    ///
    /// The caller creates it. artm-sandbox does no I/O, and a missing directory
    /// here is a failed *launch* rather than a failed command, so it is worth
    /// naming rather than leaving implicit in the environment policy.
    #[must_use]
    pub fn scratch_home(run_dir: &Path) -> PathBuf {
        run_dir.join("home")
    }

    /// The shell directory [`Self::for_run`] binds read-write: the rc file, the
    /// control FIFO, turn scripts and spill logs. The caller creates it, for the
    /// same reason as [`Self::scratch_home`].
    #[must_use]
    pub fn shell_dir(run_dir: &Path) -> PathBuf {
        run_dir.join("shell")
    }

    /// The working directory inside: `cwd` if set, else the worktree.
    #[must_use]
    pub fn effective_cwd(&self) -> &Path {
        self.cwd.as_deref().unwrap_or(&self.worktree)
    }

    /// The three trees a run may write to: the worktree, the scratch home and
    /// the shell directory. Not the run directory itself.
    #[must_use]
    pub fn writable_roots(&self) -> [PathBuf; 3] {
        [self.worktree.clone(), Self::scratch_home(&self.run_dir), Self::shell_dir(&self.run_dir)]
    }

    /// Whether `path` is inside something the run may write.
    #[must_use]
    pub fn is_writable_root(&self, path: &Path) -> bool {
        self.writable_roots().iter().any(|r| path.starts_with(r))
    }

    /// Whether host pids and process groups mean anything inside.
    ///
    /// `artm-shell` compares `PtySupervisor::pid` with `foreground_pgrp`, and
    /// `artm-pty::PtySupervisor::watch_pid` opens a pidfd for a pid the shell
    /// reported. Both are nonsense across a PID namespace boundary, so this is
    /// the predicate the run loop should branch on rather than inspecting
    /// [`Self::pid`] directly.
    #[must_use]
    pub const fn host_pids_visible(&self) -> bool {
        matches!(self.pid, PidPolicy::Shared)
    }

    /// Add a bind.
    #[must_use]
    pub fn with_bind(mut self, bind: Bind) -> Self {
        self.binds.push(bind);
        self
    }

    /// Add a mask.
    #[must_use]
    pub fn with_mask(mut self, mask: Mask) -> Self {
        self.masks.push(mask);
        self
    }

    /// Turn the network on or off.
    #[must_use]
    pub const fn with_network(mut self, network: Network) -> Self {
        self.network = network;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> SandboxProfile {
        SandboxProfile::for_run("/w/proj/feat", "/state/run/7", vec!["bash".into()])
    }

    #[test]
    fn the_default_profile_has_no_network_and_shares_the_pid_namespace() {
        let p = profile();
        assert_eq!(p.network, Network::Isolated);
        assert_eq!(p.pid, PidPolicy::Shared, "ADR-0016");
        assert!(p.host_pids_visible());
        assert!(p.die_with_parent);
        assert!(!p.new_session, "a pty shell must keep its controlling terminal");
    }

    /// Review finding C3 (2026-12-26): `run.json` names the worktree a resume
    /// mounts read-write, and `conversation.jsonl` is replayed as history. Only
    /// `home/` and `shell/` may be writable; the run directory is not mounted.
    #[test]
    fn only_the_scratch_home_and_the_shell_dir_of_the_run_directory_are_bound() {
        let p = profile();
        let run = Path::new("/state/run/7");
        let under_run: Vec<(&Path, bool)> = p
            .binds
            .iter()
            .filter(|b| b.dst.starts_with(run))
            .map(|b| (b.dst.as_path(), b.mode.is_writable()))
            .collect();
        assert_eq!(
            under_run,
            [(Path::new("/state/run/7/home"), true), (Path::new("/state/run/7/shell"), true)]
        );
        for host_only in ["run.json", "conversation.jsonl", "spend.json"] {
            assert!(!p.is_writable_root(&run.join(host_only)), "{host_only} must be host-only");
        }
        assert!(!p.is_writable_root(run));
        assert!(p.is_writable_root(Path::new("/state/run/7/shell/turn.1.txt")));
    }

    #[test]
    fn the_worktree_and_the_run_directory_are_the_only_writable_binds() {
        let p = profile();
        let writable: Vec<&Path> =
            p.binds.iter().filter(|b| b.mode.is_writable()).map(|b| b.dst.as_path()).collect();
        assert!(!writable.is_empty());
        for dst in writable {
            assert!(p.is_writable_root(dst), "{} is writable but escapes the run", dst.display());
        }
    }

    #[test]
    fn home_is_pointed_at_a_scratch_directory_rather_than_the_real_one() {
        let p = profile();
        let home = p.env.set.iter().find(|(k, _)| k == "HOME").expect("HOME must be set");
        assert_eq!(
            Path::new(&home.1),
            SandboxProfile::scratch_home(Path::new("/state/run/7")),
            "HOME must be the scratch home the caller is told to create"
        );
        assert!(p.is_writable_root(Path::new(&home.1)), "the scratch home must be writable");
        assert!(
            !p.env.pass.iter().any(|n| n == "HOME"),
            "HOME must never be passed through from the parent"
        );
    }

    #[test]
    fn etc_is_named_entry_by_entry_rather_than_bound_wholesale() {
        let p = profile();
        assert!(
            !p.binds.iter().any(|b| b.src == Path::new("/etc")),
            "/etc holds host keys and password hashes; it is never bound as a whole"
        );
        assert!(p.binds.iter().any(|b| b.src == Path::new("/etc/resolv.conf")));
    }

    #[test]
    fn an_absent_name_is_simply_not_set_and_a_fixed_value_wins() {
        let policy = EnvPolicy::default().passing("PATH").passing("NOPE").setting("PATH", "/fixed");
        let parent = Environment::from_pairs([("PATH", "/host/bin"), ("SECRET", "x")]);
        let resolved = policy.resolve(&parent);
        assert_eq!(resolved, vec![(OsString::from("PATH"), OsString::from("/fixed"))]);
    }

    #[test]
    fn the_resolved_environment_is_sorted_so_the_argv_is_stable() {
        let policy = EnvPolicy::default().setting("ZZ", "1").setting("AA", "2").setting("MM", "3");
        let names: Vec<_> = policy
            .resolve(&Environment::default())
            .into_iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["AA", "MM", "ZZ"]);
    }

    #[test]
    fn bind_modes_map_to_their_plain_and_try_flags() {
        assert_eq!(BindMode::ReadOnly.flag(false), "--ro-bind");
        assert_eq!(BindMode::ReadOnly.flag(true), "--ro-bind-try");
        assert_eq!(BindMode::ReadWrite.flag(false), "--bind");
        assert_eq!(BindMode::Device.flag(true), "--dev-bind-try");
        assert!(!BindMode::ReadOnly.is_writable());
        assert!(BindMode::Device.is_writable());
    }
}
