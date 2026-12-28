//! The sandbox rails: twelve numbered rules, checked as a pure function.
//!
//! The workspace rule is *"destructive operations answer to numbered rules.
//! Removal and collection decisions are pure functions of observed state, they
//! report all applicable refusals at once, and each refusal names the rule that
//! produced it."* Building a sandbox is not destructive, but getting it wrong is
//! worse than a bad deletion: a profile that exposes `~/.ssh` hands a private
//! key to a command a language model wrote, and nothing about that failure is
//! visible afterwards. So the same discipline applies, with the same shape as
//! `artm-worktree`'s `check_removable` and the same vocabulary in its
//! [`Refusal`].
//!
//! [`check_profile`] is a pure function of the profile plus whatever the caller
//! has observed about the filesystem ([`PathFacts`]). It returns **every**
//! applicable refusal, because a profile is edited by hand and discovering the
//! next problem by launching again is how people end up passing `--force`.

use std::path::{Component, Path, PathBuf};

use crate::profile::{
    Bind, BindMode, DevPolicy, PidPolicy, SandboxProfile, Supervision, TmpPolicy,
};

/// Why a profile was refused.
///
/// One variant per numbered rule in this crate's `SPEC.md`. Data rather than a
/// string, so `artm doctor` can explain a refusal and offer the right remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Rule 1: a bind path that cannot be reasoned about.
    UnsafePath { path: PathBuf, reason: String },
    /// Rule 2: a writable bind that escapes the run.
    WritableEscapesRun { dst: PathBuf, src: PathBuf },
    /// Rule 3: something that must be writable is not.
    NotWritable { what: String, path: PathBuf },
    /// Rule 4: a bind that would expose credentials.
    SecretExposed { src: PathBuf, secret: PathBuf },
    /// Rule 5: the parent's whole environment.
    EnvironmentInherited,
    /// Rule 6: an allow-listed variable whose name says it is a credential.
    SecretEnvPassed { name: String },
    /// Rule 7: a symlink or a device boundary where one was not expected.
    UnsafeTraversal { path: PathBuf, reason: String },
    /// Rule 8: a mask that would hide the run's own directories.
    MaskHidesRun { mask: PathBuf },
    /// Rule 9: a PID namespace artm cannot supervise through. See ADR-0016.
    PidNamespaceDefeatsSupervision,
    /// Rule 10: `--new-session` would drop the pty's controlling terminal.
    NewSessionBreaksControllingTerminal,
    /// Rule 11: nothing to run.
    NoCommand,
    /// Rule 12: two mounts on one destination, where the later silently wins.
    DuplicateDestination { dst: PathBuf },
    /// Rule 2: a host `/tmp` or `/dev` shared writable without an explicit
    /// opt-out naming it in [`ProfileContext::host_shares`].
    HostShared { share: HostShare },
}

/// A host tree a profile may share writable only when the caller names it.
///
/// [`crate::TmpPolicy::HostTmp`] and [`crate::DevPolicy::HostDev`] are writable
/// binds that land outside every writable root, so rule 2 refuses them like any
/// other — unless the context carries the matching opt-out. Two places have to
/// agree (the profile asks, the caller allows), which is what makes it explicit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostShare {
    /// The host's `/tmp`.
    Tmp,
    /// The host's `/dev`, device nodes and all.
    Dev,
}

impl HostShare {
    const fn path(self) -> &'static str {
        match self {
            Self::Tmp => "/tmp",
            Self::Dev => "/dev",
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsafePath { path, reason } => {
                write!(f, "rule 1: unsafe bind path {}: {reason}", path.display())
            }
            Self::WritableEscapesRun { dst, src } => write!(
                f,
                "rule 2: {} would be writable at {}, which is outside the worktree and the run \
                 directory. Bind it read-only, or widen the run.",
                src.display(),
                dst.display()
            ),
            Self::NotWritable { what, path } => write!(
                f,
                "rule 3: the {what} ({}) must be bound read-write; a run that cannot write it \
                 cannot do anything",
                path.display()
            ),
            Self::SecretExposed { src, secret } => write!(
                f,
                "rule 4: binding {} exposes {}, which holds credentials. Nothing in this crate \
                 can make that safe; remove the bind.",
                src.display(),
                secret.display()
            ),
            Self::EnvironmentInherited => f.write_str(
                "rule 5: the parent's whole environment holds the provider API key. Name the \
                 variables the run needs instead.",
            ),
            Self::SecretEnvPassed { name } => write!(
                f,
                "rule 6: {name} reads as a credential, so a profile may neither pass it \
                 through (sandbox.env_allow) nor set it (sandbox.env_set) - a value set there \
                 sits in plain text in the config, which is worse than passing it. There is no \
                 way to hand a run a credential yet; remove the variable from both lists.",
            ),
            Self::UnsafeTraversal { path, reason } => {
                write!(f, "rule 7: {} is unsafe to bind: {reason}", path.display())
            }
            Self::MaskHidesRun { mask } => write!(
                f,
                "rule 8: the mask on {} would hide the worktree or the run's home or shell directory",
                mask.display()
            ),
            Self::PidNamespaceDefeatsSupervision => f.write_str(
                "rule 9: a private PID namespace renumbers every process inside it, and host-pgrp \
                 supervision compares host pids. Use PidPolicy::Shared, or Supervision::InBand. \
                 See ADR-0016.",
            ),
            Self::NewSessionBreaksControllingTerminal => f.write_str(
                "rule 10: --new-session calls setsid, which drops the controlling terminal the \
                 pty just gave the shell. Leave it off for a shell on a pty.",
            ),
            Self::NoCommand => f.write_str("rule 11: the profile names no command to run"),
            Self::DuplicateDestination { dst } => write!(
                f,
                "rule 12: {} is mounted twice; the later mount would silently win",
                dst.display()
            ),
            Self::HostShared { share } => write!(
                f,
                "rule 2: the host's {} would be shared writable with the run, which is outside \
                 the worktree and the run's own directories. Use the private default, or name \
                 it as an explicit opt-out.",
                share.path()
            ),
        }
    }
}

/// What the caller observed about one bind's source path.
///
/// Supplied rather than read, exactly as `artm-agent`'s cache rails take
/// `is_symlink` and `crosses_device` from their context: the decision stays a
/// pure function and the tests need no filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathFacts {
    /// The bind source this describes.
    pub path: PathBuf,
    /// The path itself, or an ancestor, is a symlink.
    pub is_symlink: bool,
    /// Resolving it leaves the tree it is supposed to be inside.
    pub resolves_outside_tree: bool,
    /// It is on a different filesystem than the worktree.
    pub crosses_device: bool,
    /// The fully resolved path, if it exists. Rule 4 checks this as well as the
    /// path the profile names, so a read-only bind of an innocent-looking
    /// symlink to `~/.ssh` is refused for what it *is*.
    pub resolved: Option<PathBuf>,
}

impl PathFacts {
    /// A clean bill of health, for tests and for paths known to be plain.
    #[must_use]
    pub fn plain(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            is_symlink: false,
            resolves_outside_tree: false,
            crosses_device: false,
            resolved: None,
        }
    }

    /// Observe every bind source a profile names, read-only ones included.
    ///
    /// A writable bind is observed against the writable root it lands in, so
    /// rule 7 can see it leave that tree; a read-only one against itself, since
    /// only its resolved path (rule 4) matters. This is what a production caller
    /// should hand [`ProfileContext::with_facts`].
    #[must_use]
    pub fn observe_binds(profile: &SandboxProfile) -> Vec<Self> {
        let roots = profile.writable_roots();
        profile
            .binds
            .iter()
            .map(|b| {
                let tree = if b.mode.is_writable() {
                    roots.iter().find(|r| b.dst.starts_with(r)).map_or(b.src.as_path(), |r| r)
                } else {
                    b.src.as_path()
                };
                Self::observe(&b.src, tree)
            })
            .collect()
    }

    /// Observe a real path. The only function in this module that does I/O.
    ///
    /// `tree` is the directory the path is expected to stay inside — the
    /// worktree, for a writable bind. A path that does not exist is reported as
    /// plain: its absence is `bwrap`'s problem (and becomes an
    /// `Error::Subprocess` naming the missing source), not a rail's.
    #[must_use]
    pub fn observe(path: &Path, tree: &Path) -> Self {
        use std::os::unix::fs::MetadataExt as _;

        let mut facts = Self::plain(path);
        facts.is_symlink =
            std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
                || path.ancestors().skip(1).any(|a| {
                    std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())
                });
        if let Ok(real) = std::fs::canonicalize(path) {
            let tree = std::fs::canonicalize(tree).unwrap_or_else(|_| tree.to_owned());
            facts.resolves_outside_tree = !real.starts_with(&tree);
            facts.resolved = Some(real);
        }
        if let (Ok(a), Ok(b)) = (std::fs::metadata(path), std::fs::metadata(tree)) {
            facts.crosses_device = a.dev() != b.dev();
        }
        facts
    }
}

/// What the caller knows at the moment of deciding.
#[derive(Debug, Clone)]
pub struct ProfileContext<'a> {
    pub profile: &'a SandboxProfile,
    /// The user's home directory. `None` means it could not be determined, in
    /// which case rule 4's `$HOME` clause cannot fire and says so by not firing
    /// — the explicit credential paths below still do.
    pub home: Option<&'a Path>,
    /// Observations for bind sources, by path. A **writable** bind with no entry
    /// is refused under rule 7: an unobserved writable bind is exactly the one
    /// whose symlink nobody checked.
    pub facts: &'a [PathFacts],
    /// Extra paths the user or configuration declares secret, beyond
    /// [`SECRET_HOME_ENTRIES`] and [`SECRET_SYSTEM_PATHS`].
    pub extra_secrets: &'a [PathBuf],
    /// Host trees the caller explicitly allows the profile to share writable.
    /// Empty by default, so [`crate::TmpPolicy::HostTmp`] and
    /// [`crate::DevPolicy::HostDev`] are refused under rule 2 unless named here.
    pub host_shares: &'a [HostShare],
}

impl<'a> ProfileContext<'a> {
    /// A context with no observations and the given `$HOME`.
    ///
    /// Suitable for checking a profile whose binds are all read-only system
    /// paths; a profile with a writable bind needs [`PathFacts`] for it.
    #[must_use]
    pub fn new(profile: &'a SandboxProfile, home: Option<&'a Path>) -> Self {
        Self { profile, home, facts: &[], extra_secrets: &[], host_shares: &[] }
    }

    /// Allow the named host trees to be shared writable. See [`HostShare`].
    #[must_use]
    pub fn with_host_shares(mut self, shares: &'a [HostShare]) -> Self {
        self.host_shares = shares;
        self
    }

    #[must_use]
    pub fn with_facts(mut self, facts: &'a [PathFacts]) -> Self {
        self.facts = facts;
        self
    }

    #[must_use]
    pub fn with_extra_secrets(mut self, secrets: &'a [PathBuf]) -> Self {
        self.extra_secrets = secrets;
        self
    }

    fn facts_for(&self, path: &Path) -> Option<&PathFacts> {
        self.facts.iter().find(|f| f.path == path)
    }
}

/// Paths under `$HOME` that hold credentials.
///
/// Not an exhaustive list of secrets — no such list exists — but these are the
/// ones whose exposure is unrecoverable: an SSH key, a cloud credential, a
/// forge token, the git credential store. A profile naming any of them is
/// refused outright rather than masked, because a mask is one editing mistake
/// from being absent.
pub const SECRET_HOME_ENTRIES: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".config/gh",
    ".config/gcloud",
    ".config/git/credentials",
    ".git-credentials",
    ".netrc",
    ".docker",
    ".kube",
    ".npmrc",
    ".pypirc",
    ".config/anthropic",
    ".claude/.credentials.json",
    ".local/share/gh",
    ".password-store",
];

/// Absolute paths that hold credentials regardless of `$HOME`.
pub const SECRET_SYSTEM_PATHS: &[&str] =
    &["/etc/shadow", "/etc/gshadow", "/etc/ssh", "/etc/sudoers", "/etc/sudoers.d", "/root"];

/// Name fragments that mark an environment variable as a credential.
pub const SECRET_ENV_FRAGMENTS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "API_KEY",
    "APIKEY",
    "PRIVATE_KEY",
    "SESSION_KEY",
];

/// Name prefixes that mark an environment variable as a credential.
///
/// `SSH_` catches `SSH_AUTH_SOCK`, which is not a secret itself but is a handle
/// to every key the agent holds — the exact thing this boundary exists to keep
/// out.
pub const SECRET_ENV_PREFIXES: &[&str] = &[
    "AWS_",
    "GH_",
    "GITHUB_",
    "GOOGLE_",
    "GCP_",
    "ANTHROPIC_",
    "OPENAI_",
    "AZURE_",
    "NPM_",
    "SSH_",
    "GPG_",
    "DOCKER_",
    "KUBE_",
    "CARGO_REGISTRY_",
];

/// Whether a variable name reads as a credential.
#[must_use]
pub fn env_name_is_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_ENV_PREFIXES.iter().any(|p| upper.starts_with(p))
        || SECRET_ENV_FRAGMENTS.iter().any(|frag| upper.contains(frag))
}

/// Whether two paths are in an ancestor-or-equal relation, either way round.
///
/// Binding `~/.ssh` exposes it; so does binding `~` or `/home`. One predicate
/// covers both directions, which is why rule 4 needs no case analysis.
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Minimum path depth for a bind source, as in `artm-worktree`.
///
/// Three `Normal` components, so `/a/b/c` is the shallowest writable thing a
/// profile can name. System roots are read-only and exempt: `/usr` is the whole
/// point of binding it.
const MIN_WRITABLE_DEPTH: usize = 3;

fn depth(path: &Path) -> usize {
    path.components().filter(|c| matches!(c, Component::Normal(_))).count()
}

/// Rule 1, applied to one path.
fn check_path(path: &Path, label: &str) -> Option<Refusal> {
    if path.as_os_str().is_empty() {
        return Some(Refusal::UnsafePath {
            path: path.to_owned(),
            reason: format!("empty {label}"),
        });
    }
    if !path.is_absolute() {
        return Some(Refusal::UnsafePath {
            path: path.to_owned(),
            reason: format!(
                "{label} is relative; a bind is resolved in two namespaces and a \
                             relative path means something different in each"
            ),
        });
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Some(Refusal::UnsafePath {
            path: path.to_owned(),
            reason: format!("{label} contains a `..` component"),
        });
    }
    None
}

/// Decide whether a profile may be built into a sandbox.
///
/// Returns every reason it may not. An empty list means
/// [`crate::argv::build_argv`] may be called; the backends refuse to launch a
/// profile that has not passed this, so the rails cannot be skipped by
/// accident.
#[must_use]
pub fn check_profile(ctx: &ProfileContext<'_>) -> Vec<Refusal> {
    let mut refusals = Vec::new();
    let p = ctx.profile;

    // Rule 11 first: a profile with no command is a configuration mistake, and
    // saying so before twelve mount complaints is kinder.
    if p.argv.is_empty() || p.argv[0].is_empty() {
        refusals.push(Refusal::NoCommand);
    }

    // Rule 1 on the structural paths, before anything that reasons about them.
    for (path, label) in [
        (p.worktree.as_path(), "worktree path"),
        (p.run_dir.as_path(), "run directory"),
        (p.effective_cwd(), "cwd"),
    ] {
        if let Some(r) = check_path(path, label) {
            refusals.push(r);
        }
    }

    let secrets = collect_secrets(ctx);

    for bind in &p.binds {
        check_bind(ctx, bind, &secrets, &mut refusals);
    }

    // Rule 2, for the two host trees a policy rather than a bind can share.
    for (asked, share) in [
        (p.tmp == TmpPolicy::HostTmp, HostShare::Tmp),
        (p.dev == DevPolicy::HostDev, HostShare::Dev),
    ] {
        if asked && !ctx.host_shares.contains(&share) {
            refusals.push(Refusal::HostShared { share });
        }
    }

    // Rule 3: the three trees the run must be able to write. The run directory
    // itself is not one of them: it holds artm's record of the run.
    let [worktree, home, shell] = p.writable_roots();
    for (what, path) in [("worktree", worktree), ("scratch home", home), ("shell directory", shell)]
    {
        let bound_writable = p.binds.iter().any(|b| b.mode.is_writable() && b.dst == path);
        if !bound_writable {
            refusals.push(Refusal::NotWritable { what: what.to_owned(), path });
        }
    }

    // Rule 8: a mask over the run's own directories.
    for mask in &p.masks {
        if let Some(r) = check_path(mask.path(), "mask path") {
            refusals.push(r);
        }
        if p.writable_roots().iter().any(|root| overlaps(mask.path(), root)) {
            refusals.push(Refusal::MaskHidesRun { mask: mask.path().to_owned() });
        }
    }

    // Rule 12: one destination, one mount.
    let mut seen: Vec<&Path> = Vec::new();
    for dst in p
        .binds
        .iter()
        .map(|b| b.dst.as_path())
        .chain(p.masks.iter().map(crate::profile::Mask::path))
    {
        if seen.contains(&dst) {
            refusals.push(Refusal::DuplicateDestination { dst: dst.to_owned() });
        } else {
            seen.push(dst);
        }
    }

    // Rule 5 and rule 6: the environment.
    if p.env.inherit_all {
        refusals.push(Refusal::EnvironmentInherited);
    }
    for name in p.env.pass.iter().chain(p.env.set.iter().map(|(k, _)| k)) {
        if env_name_is_secret(name) {
            refusals.push(Refusal::SecretEnvPassed { name: name.clone() });
        }
    }

    // Rule 9: ADR-0016.
    if p.pid == PidPolicy::Isolated && p.supervision == Supervision::HostPgrp {
        refusals.push(Refusal::PidNamespaceDefeatsSupervision);
    }

    // Rule 10: the controlling terminal.
    if p.new_session && p.on_pty {
        refusals.push(Refusal::NewSessionBreaksControllingTerminal);
    }

    refusals
}

/// Every path this profile treats as secret, as absolute paths.
fn collect_secrets(ctx: &ProfileContext<'_>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = SECRET_SYSTEM_PATHS.iter().map(PathBuf::from).collect();
    if let Some(home) = ctx.home {
        out.extend(SECRET_HOME_ENTRIES.iter().map(|e| home.join(e)));
    }
    out.extend(ctx.extra_secrets.iter().cloned());
    out
}

fn check_bind(
    ctx: &ProfileContext<'_>,
    bind: &Bind,
    secrets: &[PathBuf],
    refusals: &mut Vec<Refusal>,
) {
    let p = ctx.profile;

    // Rule 1.
    let mut path_ok = true;
    for (path, label) in [(&bind.src, "bind source"), (&bind.dst, "bind destination")] {
        if let Some(r) = check_path(path, label) {
            refusals.push(r);
            path_ok = false;
        }
    }
    if !path_ok {
        // Everything below reasons about prefixes, which is meaningless for a
        // relative or traversing path. One refusal per defect, not two.
        return;
    }

    // Rule 4, at every mode. A read-only bind of `~/.ssh` leaks the key just as
    // completely as a writable one. Checked against the path as named *and*
    // as resolved, when the caller observed it: `bwrap` follows a symlink at
    // a bind source, so `/opt/innocent -> ~/.ssh` binds the key.
    let resolved = ctx
        .facts_for(&bind.src)
        .and_then(|f| f.resolved.as_deref())
        .filter(|r| *r != bind.src.as_path());
    let mut exposed: Vec<&Path> = Vec::new();
    for src in std::iter::once(bind.src.as_path()).chain(resolved) {
        for secret in secrets {
            if overlaps(src, secret) && !exposed.contains(&secret.as_path()) {
                exposed.push(secret);
            }
        }
        // `$HOME` itself, or anything above it. A worktree *under* `$HOME` is
        // ordinary and must stay allowed, which is why this is one-directional
        // where the secret-path check above is not.
        if let Some(home) = ctx.home.filter(|h| h.starts_with(src))
            && !exposed.contains(&home)
        {
            exposed.push(home);
        }
    }
    for secret in exposed {
        refusals.push(Refusal::SecretExposed { src: bind.src.clone(), secret: secret.to_owned() });
    }

    if !bind.mode.is_writable() {
        return;
    }

    // Rule 2.
    if !p.is_writable_root(&bind.dst) {
        refusals.push(Refusal::WritableEscapesRun { dst: bind.dst.clone(), src: bind.src.clone() });
    }

    // Rule 1's depth clause, writable binds only.
    if depth(&bind.src) < MIN_WRITABLE_DEPTH {
        refusals.push(Refusal::UnsafePath {
            path: bind.src.clone(),
            reason: format!(
                "only {} components deep; a writable bind needs at least {MIN_WRITABLE_DEPTH}",
                depth(&bind.src)
            ),
        });
    }

    // Rule 7. A writable bind is where a symlink out of the tree becomes an
    // escape, so this is where observation is mandatory.
    match ctx.facts_for(&bind.src) {
        None => refusals.push(Refusal::UnsafeTraversal {
            path: bind.src.clone(),
            reason: "not observed; a writable bind must be checked for symlinks and device \
                     boundaries before it is made"
                .to_owned(),
        }),
        Some(facts) => {
            if facts.is_symlink {
                refusals.push(Refusal::UnsafeTraversal {
                    path: bind.src.clone(),
                    reason: "the path or an ancestor is a symlink, so what is bound is not what \
                             the profile names"
                        .to_owned(),
                });
            }
            if facts.resolves_outside_tree {
                refusals.push(Refusal::UnsafeTraversal {
                    path: bind.src.clone(),
                    reason: "resolves outside the tree it is supposed to be inside".to_owned(),
                });
            }
            // A device crossing is suspicious rather than wrong: the run
            // directory legitimately lives on a different filesystem than the
            // worktree. Only a bind that is *inside* the worktree and yet on
            // another device is reported, which is the mount-under-a-worktree
            // case nobody intends.
            if facts.crosses_device && bind.dst.starts_with(&p.worktree) {
                refusals.push(Refusal::UnsafeTraversal {
                    path: bind.src.clone(),
                    reason: "inside the worktree but on another filesystem".to_owned(),
                });
            }
        }
    }

    // A device bind is read-write *and* lets the command open device nodes.
    // Inside the run's own directories that is meaningless, so it is only ever a
    // mistake or a deliberate escape hatch under `/dev`.
    if bind.mode == BindMode::Device && !bind.dst.starts_with("/dev") {
        refusals.push(Refusal::UnsafePath {
            path: bind.dst.clone(),
            reason: "a device bind outside /dev; use a read-write bind".to_owned(),
        });
    }
}

/// Turn a refusal list into the one error the rest of artm sees.
///
/// Every refusal is named, in order, because a caller that logs only the first
/// defeats the point of reporting them together.
#[must_use]
pub fn refusal_error(refusals: &[Refusal]) -> artm_core::Error {
    let joined = refusals.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    artm_core::Error::Refused(format!("sandbox profile refused: {joined}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Bind, Environment, Mask, Network, SandboxProfile};
    use std::ffi::OsString;

    const WT: &str = "/home/u/.local/share/artm/wt/proj/feat";
    const RUN: &str = "/home/u/.local/state/artm/run/7";
    const HOME: &str = "/home/u";

    fn profile() -> SandboxProfile {
        SandboxProfile::for_run(WT, RUN, vec![OsString::from("bash")])
    }

    /// Facts for everything the default profile binds writable.
    fn plain_facts() -> Vec<PathFacts> {
        vec![
            PathFacts::plain(WT),
            PathFacts::plain(format!("{RUN}/home")),
            PathFacts::plain(format!("{RUN}/shell")),
        ]
    }

    fn check(p: &SandboxProfile, facts: &[PathFacts]) -> Vec<Refusal> {
        check_profile(&ProfileContext::new(p, Some(Path::new(HOME))).with_facts(facts))
    }

    #[test]
    fn the_default_profile_passes_its_own_rails() {
        let refusals = check(&profile(), &plain_facts());
        assert!(refusals.is_empty(), "the default profile must be legal, got {refusals:?}");
    }

    #[test]
    fn a_writable_bind_outside_the_worktree_and_run_dir_is_refused() {
        let p = profile().with_bind(Bind::rw("/home/u/other/project"));
        let mut facts = plain_facts();
        facts.push(PathFacts::plain("/home/u/other/project"));
        let refusals = check(&p, &facts);
        assert!(
            refusals.iter().any(|r| matches!(r, Refusal::WritableEscapesRun { .. })),
            "got {refusals:?}"
        );
    }

    #[test]
    fn the_worktree_must_be_writable() {
        let mut p = profile();
        p.binds.retain(|b| b.dst != Path::new(WT));
        p.binds.push(Bind::ro(WT));
        let refusals = check(&p, &plain_facts());
        assert!(
            refusals
                .iter()
                .any(|r| matches!(r, Refusal::NotWritable { what, .. } if what == "worktree")),
            "got {refusals:?}"
        );
    }

    #[test]
    fn the_shell_directory_must_be_writable_because_the_shell_writes_its_fifo() {
        let mut p = profile();
        p.binds.retain(|b| b.dst != Path::new(RUN).join("shell"));
        let refusals = check(&p, &plain_facts());
        assert!(
            refusals.iter().any(
                |r| matches!(r, Refusal::NotWritable { what, .. } if what == "shell directory")
            ),
            "got {refusals:?}"
        );
    }

    /// Review finding C3 (2026-12-26): `run.json` and the transcript live in
    /// the run directory and are trusted on resume. Binding it writable puts
    /// them in the agent's reach, and rule 2 refuses that.
    #[test]
    fn binding_the_whole_run_directory_writable_is_refused() {
        let p = profile().with_bind(Bind::rw(RUN));
        let mut facts = plain_facts();
        facts.push(PathFacts::plain(RUN));
        let refusals = check(&p, &facts);
        assert!(
            refusals.iter().any(
                |r| matches!(r, Refusal::WritableEscapesRun { dst, .. } if dst == Path::new(RUN))
            ),
            "got {refusals:?}"
        );
    }

    /// Rule 2 covers the host trees a policy can share, not just binds.
    #[test]
    fn host_tmp_and_host_dev_are_refused_unless_explicitly_opted_out() {
        let mut p = profile();
        p.tmp = crate::profile::TmpPolicy::HostTmp;
        p.dev = crate::profile::DevPolicy::HostDev;
        let refusals = check(&p, &plain_facts());
        assert!(refusals.contains(&Refusal::HostShared { share: HostShare::Tmp }), "{refusals:?}");
        assert!(refusals.contains(&Refusal::HostShared { share: HostShare::Dev }), "{refusals:?}");

        let facts = plain_facts();
        let only_tmp = [HostShare::Tmp];
        let ctx = ProfileContext::new(&p, Some(Path::new(HOME)))
            .with_facts(&facts)
            .with_host_shares(&only_tmp);
        assert_eq!(check_profile(&ctx), vec![Refusal::HostShared { share: HostShare::Dev }]);

        let both = [HostShare::Tmp, HostShare::Dev];
        let ctx = ProfileContext::new(&p, Some(Path::new(HOME)))
            .with_facts(&facts)
            .with_host_shares(&both);
        assert!(check_profile(&ctx).is_empty());
    }

    /// A read-only bind is checked against what it resolves to, when observed:
    /// `bwrap` follows a symlink at a bind source.
    #[test]
    fn a_read_only_bind_that_resolves_to_a_secret_is_refused() {
        let p = profile().with_bind(Bind::ro("/opt/innocent"));
        let mut facts = plain_facts();
        facts.push(PathFacts {
            is_symlink: true,
            resolved: Some(PathBuf::from("/home/u/.ssh")),
            ..PathFacts::plain("/opt/innocent")
        });
        let refusals = check(&p, &facts);
        assert!(
            refusals.iter().any(|r| matches!(r, Refusal::SecretExposed { secret, .. }
                if secret == Path::new("/home/u/.ssh"))),
            "got {refusals:?}"
        );

        // And one resolving to `$HOME` itself.
        let mut facts = plain_facts();
        facts.push(PathFacts {
            resolved: Some(PathBuf::from(HOME)),
            ..PathFacts::plain("/opt/innocent")
        });
        assert!(check(&p, &facts).iter().any(|r| matches!(r, Refusal::SecretExposed { .. })));
    }

    /// The same, observed for real: a symlink on disk to a directory standing
    /// in for `~/.ssh`.
    #[test]
    fn observing_every_bind_catches_a_symlink_to_a_secret() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("artm-rails-{}-{n}", std::process::id()));
        std::fs::create_dir_all(base.join("home/.ssh")).expect("fake home");
        // Canonical, as a production caller passes it: the resolved bind is.
        let base = std::fs::canonicalize(&base).expect("canonical");
        let home = base.join("home");
        let link = base.join("innocent");
        std::os::unix::fs::symlink(home.join(".ssh"), &link).expect("link");

        let p = profile().with_bind(Bind::ro(&link));
        let facts = PathFacts::observe_binds(&p);
        let refusals = check_profile(&ProfileContext::new(&p, Some(&home)).with_facts(&facts));
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            refusals
                .iter()
                .any(|r| matches!(r, Refusal::SecretExposed { src, .. } if *src == link)),
            "got {refusals:?}"
        );
    }

    /// Rule 4, the whole list, at read-only — the mode makes no difference to a
    /// private key.
    #[test]
    fn every_credential_path_is_refused_even_read_only() {
        for entry in SECRET_HOME_ENTRIES {
            let p = profile().with_bind(Bind::ro(Path::new(HOME).join(entry)));
            let refusals = check(&p, &plain_facts());
            assert!(
                refusals.iter().any(|r| matches!(r, Refusal::SecretExposed { .. })),
                "{entry} must be refused, got {refusals:?}"
            );
        }
        for entry in SECRET_SYSTEM_PATHS {
            let p = profile().with_bind(Bind::ro(*entry));
            let refusals = check(&p, &plain_facts());
            assert!(
                refusals.iter().any(|r| matches!(r, Refusal::SecretExposed { .. })),
                "{entry} must be refused, got {refusals:?}"
            );
        }
    }

    /// The bidirectional clause: binding a *parent* of a secret exposes it just
    /// as well.
    #[test]
    fn a_bind_above_a_credential_directory_is_refused_too() {
        for parent in ["/home/u/.config", "/etc/sudoers.d/.."] {
            let p = profile().with_bind(Bind::ro(parent));
            let refusals = check(&p, &plain_facts());
            assert!(!refusals.is_empty(), "{parent} must be refused");
        }
    }

    #[test]
    fn home_itself_is_refused_but_a_worktree_under_home_is_not() {
        let p = profile().with_bind(Bind::ro(HOME));
        let refusals = check(&p, &plain_facts());
        assert!(
            refusals.iter().any(|r| matches!(r, Refusal::SecretExposed { .. })),
            "$HOME wholesale must be refused, got {refusals:?}"
        );

        // And the default profile's worktree is under $HOME, which must stay
        // perfectly ordinary.
        assert!(Path::new(WT).starts_with(HOME));
        assert!(check(&profile(), &plain_facts()).is_empty());
    }

    #[test]
    fn a_bind_above_home_is_refused_as_well() {
        for above in ["/home", "/"] {
            let p = profile().with_bind(Bind::ro(above));
            let refusals = check(&p, &plain_facts());
            assert!(
                refusals.iter().any(|r| matches!(r, Refusal::SecretExposed { .. })),
                "{above} contains $HOME and must be refused, got {refusals:?}"
            );
        }
    }

    #[test]
    fn an_empty_or_relative_bind_path_is_refused() {
        for path in ["", "relative/path", "/w/../etc"] {
            let p = profile().with_bind(Bind::ro(path));
            let refusals = check(&p, &plain_facts());
            assert!(
                refusals.iter().any(|r| matches!(r, Refusal::UnsafePath { .. })),
                "{path:?} must be refused, got {refusals:?}"
            );
        }
    }

    #[test]
    fn inheriting_the_parent_environment_is_refused() {
        let mut p = profile();
        p.env.inherit_all = true;
        let refusals = check(&p, &plain_facts());
        assert!(refusals.contains(&Refusal::EnvironmentInherited));
    }

    #[test]
    fn an_api_key_cannot_be_allow_listed() {
        for name in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "SSH_AUTH_SOCK",
            "MY_SERVICE_PASSWORD",
            "npm_token",
        ] {
            let mut p = profile();
            p.env.pass.push(name.to_owned());
            let refusals = check(&p, &plain_facts());
            assert!(
                refusals.iter().any(|r| matches!(r, Refusal::SecretEnvPassed { .. })),
                "{name} must be refused, got {refusals:?}"
            );
        }
        // And the allow-list the default profile uses must survive.
        for name in crate::profile::DEFAULT_ENV_PASS {
            assert!(!env_name_is_secret(name), "{name} must stay allowable");
        }
    }

    /// Rule 6 covers both arms: a value written into the profile is a
    /// credential in plain text in a config file, which is worse than one
    /// passed through, not better. The message used to recommend this.
    #[test]
    fn an_api_key_cannot_be_set_either() {
        for name in ["GITHUB_TOKEN", "OPENAI_API_KEY", "MY_SERVICE_PASSWORD"] {
            let mut p = profile();
            p.env.set.push((name.to_owned(), "fake".to_owned()));
            let refusals = check(&p, &plain_facts());
            let refusal = refusals
                .iter()
                .find(|r| matches!(r, Refusal::SecretEnvPassed { .. }))
                .unwrap_or_else(|| panic!("{name} must be refused, got {refusals:?}"));
            let said = refusal.to_string();
            assert!(said.contains("nor set it"), "the message names the set arm: {said}");
            assert!(!said.contains("Set an explicit value"), "and does not recommend it: {said}");
        }
        // Setting an ordinary variable is still fine.
        let mut p = profile();
        p.env.set.push(("CARGO_TERM_COLOR".to_owned(), "never".to_owned()));
        assert!(
            !check(&p, &plain_facts()).iter().any(|r| matches!(r, Refusal::SecretEnvPassed { .. })),
            "an ordinary variable may be set"
        );
    }

    #[test]
    fn a_writable_bind_that_is_a_symlink_or_crosses_a_device_is_refused() {
        let inner = format!("{WT}/vendor");
        let mut p = profile();
        p.binds.push(Bind::rw(&inner));

        let mut facts = plain_facts();
        facts.push(PathFacts { is_symlink: true, ..PathFacts::plain(&inner) });
        assert!(
            check(&p, &facts).iter().any(|r| matches!(r, Refusal::UnsafeTraversal { .. })),
            "a symlinked writable bind must be refused"
        );

        let mut facts = plain_facts();
        facts.push(PathFacts { resolves_outside_tree: true, ..PathFacts::plain(&inner) });
        assert!(
            check(&p, &facts).iter().any(|r| matches!(r, Refusal::UnsafeTraversal { .. })),
            "a writable bind resolving out of the tree must be refused"
        );

        let mut facts = plain_facts();
        facts.push(PathFacts { crosses_device: true, ..PathFacts::plain(&inner) });
        assert!(
            check(&p, &facts).iter().any(|r| matches!(r, Refusal::UnsafeTraversal { .. })),
            "a device crossing inside the worktree must be refused"
        );
    }

    #[test]
    fn an_unobserved_writable_bind_is_refused_rather_than_assumed_safe() {
        let refusals = check(&profile(), &[]);
        let unobserved =
            refusals.iter().filter(|r| matches!(r, Refusal::UnsafeTraversal { .. })).count();
        assert_eq!(unobserved, 3, "every writable bind must be observed, got {refusals:?}");
    }

    #[test]
    fn a_mask_over_the_worktree_is_refused() {
        for mask in
            [Mask::Dir(PathBuf::from(WT)), Mask::File(PathBuf::from(format!("{RUN}/shell/ctl")))]
        {
            let p = profile().with_mask(mask);
            let refusals = check(&p, &plain_facts());
            assert!(
                refusals.iter().any(|r| matches!(r, Refusal::MaskHidesRun { .. })),
                "got {refusals:?}"
            );
        }
    }

    #[test]
    fn mounting_one_destination_twice_is_refused() {
        let p = profile().with_bind(Bind::ro("/usr"));
        let refusals = check(&p, &plain_facts());
        assert!(
            refusals.iter().any(|r| matches!(r, Refusal::DuplicateDestination { .. })),
            "got {refusals:?}"
        );
    }

    /// Rule 9, ADR-0016.
    #[test]
    fn a_private_pid_namespace_is_refused_while_artm_supervises_through_host_pids() {
        let mut p = profile();
        p.pid = PidPolicy::Isolated;
        let refusals = check(&p, &plain_facts());
        assert!(refusals.contains(&Refusal::PidNamespaceDefeatsSupervision));

        // With the alternative mechanism selected it is allowed.
        p.supervision = Supervision::InBand;
        assert!(check(&p, &plain_facts()).is_empty(), "InBand supervision permits --unshare-pid");
        assert!(!p.host_pids_visible());
    }

    /// Rule 10.
    #[test]
    fn new_session_is_refused_for_a_shell_on_a_pty() {
        let mut p = profile();
        p.new_session = true;
        assert!(check(&p, &plain_facts()).contains(&Refusal::NewSessionBreaksControllingTerminal));

        // Off a pty it is fine, and worth having.
        p.on_pty = false;
        assert!(check(&p, &plain_facts()).is_empty());
    }

    #[test]
    fn a_profile_with_no_command_is_refused() {
        let mut p = profile();
        p.argv.clear();
        assert!(check(&p, &plain_facts()).contains(&Refusal::NoCommand));
    }

    #[test]
    fn a_device_bind_outside_dev_is_refused() {
        let p = profile().with_bind(Bind::dev(format!("{WT}/thing")));
        let mut facts = plain_facts();
        facts.push(PathFacts::plain(format!("{WT}/thing")));
        let refusals = check(&p, &facts);
        assert!(
            refusals.iter().any(|r| matches!(r, Refusal::UnsafePath { reason, .. }
                if reason.contains("device bind"))),
            "got {refusals:?}"
        );
    }

    #[test]
    fn all_applicable_refusals_are_reported_together() {
        let mut p = profile();
        p.env.inherit_all = true;
        p.env.pass.push("GITHUB_TOKEN".to_owned());
        p.pid = PidPolicy::Isolated;
        p.new_session = true;
        p.argv.clear();
        p.binds.push(Bind::ro(Path::new(HOME).join(".ssh")));
        p.binds.push(Bind::rw("/srv/elsewhere"));
        p.masks.push(Mask::Dir(PathBuf::from(WT)));
        let refusals = check(&p, &plain_facts());
        assert!(refusals.len() >= 8, "expected the whole picture, got {refusals:?}");
    }

    #[test]
    fn every_refusal_explains_itself_and_names_its_rule() {
        let mut p = profile();
        p.env.inherit_all = true;
        p.pid = PidPolicy::Isolated;
        p.new_session = true;
        p.argv.clear();
        p.binds.push(Bind::ro(Path::new(HOME).join(".aws")));
        p.binds.push(Bind::rw("/srv/elsewhere"));
        p.binds.push(Bind::ro("rel/ative"));
        p.binds.push(Bind::dev("/w/x/y"));
        p.masks.push(Mask::Dir(PathBuf::from(RUN)));
        p.masks.push(Mask::Dir(PathBuf::from(RUN)));
        p.env.pass.push("AWS_PROFILE".to_owned());
        let refusals = check(&p, &[]);
        for r in &refusals {
            let text = r.to_string();
            assert!(text.starts_with("rule "), "a refusal must name its rule: {text:?}");
            assert!(text.len() > 20, "a refusal must explain itself: {text:?}");
        }
        // And the aggregated error keeps every one of them.
        let err = refusal_error(&refusals);
        let text = err.to_string();
        for r in &refusals {
            assert!(text.contains(&r.to_string()), "the error dropped {r:?}");
        }
    }

    #[test]
    fn the_rails_are_a_pure_function_of_the_profile() {
        // Same input twice, same answer, in the same order: the rails never
        // consult the clock, the filesystem or the environment.
        let p = profile().with_bind(Bind::rw("/srv/x")).with_network(Network::Shared);
        let a = check(&p, &plain_facts());
        let b = check(&p, &plain_facts());
        assert_eq!(a, b);
        assert!(!Environment::from_pairs([("X", "1")]).is_empty());
    }
}
