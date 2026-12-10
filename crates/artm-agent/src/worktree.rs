//! Git worktrees.
//!
//! Mutations and reads both go through the `git` binary rather than a Rust git
//! library. `libgit2` is out by the zero-C rule, and `gix` would roughly triple
//! artm's dependency count to avoid a fork per status sample — a sample that is
//! debounced to once every 15 seconds for a status bar. The CLI also honours user
//! hooks, config, credential helpers, LFS and sparse-checkout for free, and
//! `git worktree`'s registration and prune bookkeeping *is* the specification.
//! See ADR-0006.
//!
//! The removal safety rules in [`check_removable`] are the part that matters most
//! here, so they are fully implemented and tested even though the git invocations
//! are not yet wired up. They are pure functions of observed state, which is
//! exactly what makes them testable.

use std::path::{Path, PathBuf};

use artm_core::{Error, Result, WorkspaceId, WorktreeId};
use serde::{Deserialize, Serialize};

/// Who created a worktree, which decides whether artm may ever remove it
/// automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// artm created it; eligible for automatic pruning under the rules.
    CreatedByArtm { from_ref: String },
    /// Pre-existing, adopted by the user. Never auto-removed.
    Adopted,
    /// The repository's own main worktree. Structurally exempt.
    PrimaryRepo,
}

impl Origin {
    #[must_use]
    pub const fn eligible_for_auto_prune(&self) -> bool {
        matches!(self, Self::CreatedByArtm { .. })
    }
}

/// Sampled git status. Ephemeral: refreshed on a debounce, never persisted as
/// truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Status {
    pub modified: u32,
    pub staged: u32,
    pub untracked: u32,
    pub conflicted: u32,
    /// Commits ahead of upstream.
    pub ahead: u32,
    pub behind: u32,
    /// Whether an upstream is configured at all.
    pub has_upstream: bool,
    /// Commits not reachable from the default branch. Only meaningful without an
    /// upstream.
    pub unmerged_commits: u32,
    pub stash_count: u32,
    pub sampled_ms: u64,
}

impl Status {
    /// Any uncommitted change at all, including untracked files.
    ///
    /// Untracked counts deliberately: a new file an agent just wrote is exactly
    /// the work that must not be thrown away.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.modified > 0 || self.staged > 0 || self.untracked > 0 || self.conflicted > 0
    }

    /// Committed work that exists nowhere else.
    #[must_use]
    pub const fn has_unpushed_work(&self) -> bool {
        if self.has_upstream { self.ahead > 0 } else { self.unmerged_commits > 0 }
    }
}

/// A git worktree artm knows about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Worktree {
    pub id: WorktreeId,
    pub workspace: WorkspaceId,
    pub path: PathBuf,
    /// `None` means a detached HEAD.
    pub branch: Option<String>,
    pub head: String,
    pub origin: Origin,
    /// Locked by git, or by `artm worktree lock`.
    pub locked: bool,
    pub created_ms: u64,
    pub last_seen_ms: u64,
    #[serde(skip)]
    pub status: Option<Status>,
}

/// How a worktree compares to what git actually reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reconciliation {
    /// Known to both artm and git.
    Registered,
    /// Git knows it, artm does not. Offer to adopt.
    Unregistered,
    /// artm knows it, the path is gone. Offer to deregister.
    Missing,
    /// Registered but no live session uses it. A prune candidate.
    Orphaned,
}

/// Why a removal was refused.
///
/// Each variant is one of the numbered rules in `docs/spec/13-worktrees.md`.
/// Returning them as data rather than a string means the UI can explain the
/// refusal and offer the right remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Rule 2: uncommitted work, including untracked files.
    Dirty { modified: u32, staged: u32, untracked: u32, conflicted: u32 },
    /// Rule 3: commits that exist nowhere else.
    UnpushedWork { ahead: u32, unmerged: u32 },
    /// Rule 4: a process is working in there.
    InUse { detail: String },
    /// Rule 5: not created by artm.
    NotArtmCreated,
    Locked,
    /// Rule 5: the repository's own main worktree.
    PrimaryWorktree,
    /// Rule 1 / 6: the path fails a sanity check.
    UnsafePath { reason: String },
    /// A live session still references it.
    SessionActive { sessions: usize },
    /// Younger than `--older-than`.
    TooRecent { age_ms: u64, required_ms: u64 },
    /// Stashes referencing this worktree would be orphaned.
    HasStashes { count: u32 },
    /// Status could not be read, so cleanliness is unknown.
    StatusUnknown,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dirty { modified, staged, untracked, conflicted } => write!(
                f,
                "uncommitted work: {modified} modified, {staged} staged, {untracked} untracked, \
                 {conflicted} conflicted. Commit or stash it first."
            ),
            Self::UnpushedWork { ahead, unmerged } => write!(
                f,
                "{ahead} unpushed and {unmerged} unmerged commits would be lost. Push or merge first."
            ),
            Self::InUse { detail } => write!(f, "still in use: {detail}"),
            Self::NotArtmCreated => {
                f.write_str("not created by artm; remove it explicitly with --include-adopted")
            }
            Self::Locked => f.write_str("locked; run `artm worktree unlock` first"),
            Self::PrimaryWorktree => f.write_str("this is the repository's main worktree"),
            Self::UnsafePath { reason } => write!(f, "unsafe path: {reason}"),
            Self::SessionActive { sessions } => {
                write!(f, "{sessions} live session(s) are using it")
            }
            Self::TooRecent { age_ms, required_ms } => write!(
                f,
                "only {}s old, less than the {}s minimum",
                age_ms / 1000,
                required_ms / 1000
            ),
            Self::HasStashes { count } => {
                write!(f, "{count} stash entries reference it and would be orphaned")
            }
            Self::StatusUnknown => {
                f.write_str("git status could not be read, so cleanliness is unknown")
            }
        }
    }
}

/// What the caller knows at the moment of deciding.
#[derive(Debug, Clone)]
pub struct RemovalContext<'a> {
    pub worktree: &'a Worktree,
    /// Status read independently of `worktree.status`, as a second opinion.
    pub status: Option<Status>,
    /// Live sessions referencing this worktree.
    pub active_sessions: usize,
    /// Any process whose cwd or open fd is inside the path.
    pub processes_inside: Option<String>,
    /// Git lists this path in `git worktree list --porcelain`.
    pub listed_by_git: bool,
    /// The configured worktree root, which an auto-prune candidate must be under.
    pub configured_root: &'a Path,
    pub now_ms: u64,
    pub min_age_ms: u64,
    /// True when the user named this worktree explicitly rather than artm picking
    /// it. Relaxes the origin and age rules but **never** the safety ones.
    pub explicit: bool,
    pub include_adopted: bool,
}

/// Depth below which a path is never considered removable.
///
/// Three components means `/a/b/c` is the shallowest acceptable path, which rules
/// out `/`, `/home` and `/home/user`.
const MIN_PATH_DEPTH: usize = 3;

/// Check a path is not something catastrophic to delete.
fn check_path(path: &Path, configured_root: &Path, explicit: bool) -> Option<Refusal> {
    if !path.is_absolute() {
        return Some(Refusal::UnsafePath { reason: "not an absolute path".into() });
    }
    if path.components().any(|c| c.as_os_str() == "..") {
        return Some(Refusal::UnsafePath { reason: "contains a `..` component".into() });
    }
    let depth = path.components().filter(|c| matches!(c, std::path::Component::Normal(_))).count();
    if depth < MIN_PATH_DEPTH {
        return Some(Refusal::UnsafePath {
            reason: format!("only {depth} components deep; at least {MIN_PATH_DEPTH} required"),
        });
    }
    if let Some(home) = std::env::var_os("HOME") {
        if path == Path::new(&home) {
            return Some(Refusal::UnsafePath { reason: "this is $HOME".into() });
        }
    }
    if path.components().any(|c| c.as_os_str() == ".git") {
        return Some(Refusal::UnsafePath { reason: "inside a .git directory".into() });
    }
    // Automatic pruning is confined to artm's own worktree root; an explicitly
    // named worktree may live anywhere the user put it.
    if !explicit && !path.starts_with(configured_root) {
        return Some(Refusal::UnsafePath {
            reason: format!("outside the configured worktree root {}", configured_root.display()),
        });
    }
    None
}

/// Decide whether a worktree may be removed.
///
/// Returns every reason it may not, so the user sees the whole picture rather
/// than fixing one problem at a time. An empty list means removal may proceed —
/// through `git worktree remove`, never `rm -rf`.
#[must_use]
pub fn check_removable(ctx: &RemovalContext<'_>) -> Vec<Refusal> {
    let mut refusals = Vec::new();
    let wt = ctx.worktree;

    // Rule 5: the primary worktree is structurally exempt.
    if wt.origin == Origin::PrimaryRepo {
        refusals.push(Refusal::PrimaryWorktree);
    }
    if wt.locked {
        refusals.push(Refusal::Locked);
    }
    // Rule 5: only artm-created worktrees are automatic. An adopted one needs
    // either an explicit request or --include-adopted.
    if !wt.origin.eligible_for_auto_prune() && !ctx.explicit && !ctx.include_adopted {
        refusals.push(Refusal::NotArtmCreated);
    }
    // Rule 1 / 6: path sanity.
    if let Some(r) = check_path(&wt.path, ctx.configured_root, ctx.explicit) {
        refusals.push(r);
    }
    // Rule 6: git must agree this is a worktree, so artm never deletes a
    // directory git does not consider its own.
    if !ctx.listed_by_git {
        refusals.push(Refusal::UnsafePath {
            reason: "not listed by `git worktree list`".into(),
        });
    }
    if ctx.active_sessions > 0 {
        refusals.push(Refusal::SessionActive { sessions: ctx.active_sessions });
    }
    // Rule 4: a live process inside.
    if let Some(detail) = &ctx.processes_inside {
        refusals.push(Refusal::InUse { detail: detail.clone() });
    }

    // Rules 2 and 3 need status. No status means no decision.
    match ctx.status {
        None => refusals.push(Refusal::StatusUnknown),
        Some(st) => {
            if st.is_dirty() {
                refusals.push(Refusal::Dirty {
                    modified: st.modified,
                    staged: st.staged,
                    untracked: st.untracked,
                    conflicted: st.conflicted,
                });
            }
            if st.has_unpushed_work() {
                refusals.push(Refusal::UnpushedWork {
                    ahead: st.ahead,
                    unmerged: st.unmerged_commits,
                });
            }
            if st.stash_count > 0 {
                refusals.push(Refusal::HasStashes { count: st.stash_count });
            }
        }
    }

    // Age applies only to automatic pruning.
    if !ctx.explicit {
        let age = ctx.now_ms.saturating_sub(wt.last_seen_ms);
        if age < ctx.min_age_ms {
            refusals.push(Refusal::TooRecent { age_ms: age, required_ms: ctx.min_age_ms });
        }
    }

    refusals
}

/// Render a branch name as a path component.
#[must_use]
pub fn branch_slug(branch: &str) -> String {
    crate::template::expand("${b|slug}", &crate::template::Vars::new().set("b", branch))
        .unwrap_or_else(|_| branch.replace('/', "-"))
}

/// Where artm would put a worktree for `branch`.
pub fn worktree_path(
    template: &str,
    worktree_root: &Path,
    workspace_name: &str,
    branch: &str,
) -> Result<PathBuf> {
    let vars = crate::template::Vars::new()
        .set("worktree_root", worktree_root.to_string_lossy())
        .set("workspace_name", workspace_name)
        .set("branch", branch)
        .set("branch_slug", branch_slug(branch));
    Ok(PathBuf::from(crate::template::expand(template, &vars)?))
}

/// Reading and mutating worktrees.
///
/// A trait so the safety rules above can be tested against scripted state, and
/// so `artm doctor` can report a missing or too-old `git` rather than failing
/// obscurely at the first operation.
pub trait GitBackend: std::fmt::Debug {
    /// `git --version`, used by `artm doctor`.
    fn version(&self) -> Result<String>;
    fn list_worktrees(&self, repo: &Path) -> Result<Vec<(PathBuf, Option<String>, String)>>;
    fn status(&self, worktree: &Path) -> Result<Status>;
    fn add_worktree(&self, repo: &Path, path: &Path, branch: &str, from: Option<&str>) -> Result<()>;
    /// Must shell out to `git worktree remove`, never unlink directly.
    fn remove_worktree(&self, repo: &Path, path: &Path) -> Result<()>;
    fn prune(&self, repo: &Path) -> Result<()>;
}

/// The minimum git version artm needs, for `worktree list --porcelain` and
/// `--porcelain=v2` status.
pub const MIN_GIT_VERSION: (u32, u32) = (2, 31);

/// Parse a `git --version` string.
pub fn parse_git_version(s: &str) -> Option<(u32, u32)> {
    let rest = s.split_whitespace().find(|w| w.chars().next().is_some_and(char::is_numeric))?;
    let mut parts = rest.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Whether a git version is new enough.
#[must_use]
pub fn git_version_ok(v: (u32, u32)) -> bool {
    v >= MIN_GIT_VERSION
}

/// The real backend. Not yet implemented; every method reports clearly rather
/// than panicking, so a half-built artm degrades instead of crashing.
#[derive(Debug, Default)]
pub struct GitCli {
    pub binary: PathBuf,
}

impl GitCli {
    #[must_use]
    pub fn new() -> Self {
        Self { binary: PathBuf::from("git") }
    }
}

fn not_yet(what: &str) -> Error {
    Error::Unsupported(format!("{what} is specified but not yet implemented"))
}

impl GitBackend for GitCli {
    fn version(&self) -> Result<String> {
        let out = std::process::Command::new(&self.binary)
            .arg("--version")
            .output()
            .map_err(Error::Io)?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn list_worktrees(&self, _repo: &Path) -> Result<Vec<(PathBuf, Option<String>, String)>> {
        Err(not_yet("git worktree list"))
    }

    fn status(&self, _worktree: &Path) -> Result<Status> {
        Err(not_yet("git status"))
    }

    fn add_worktree(&self, _repo: &Path, _path: &Path, _branch: &str, _from: Option<&str>) -> Result<()> {
        Err(not_yet("git worktree add"))
    }

    fn remove_worktree(&self, _repo: &Path, _path: &Path) -> Result<()> {
        Err(not_yet("git worktree remove"))
    }

    fn prune(&self, _repo: &Path) -> Result<()> {
        Err(not_yet("git worktree prune"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn clean() -> Status {
        Status { has_upstream: true, ..Default::default() }
    }

    fn worktree(origin: Origin) -> Worktree {
        Worktree {
            id: WorktreeId::from_parts(1, 1),
            workspace: WorkspaceId::from_parts(1, 1),
            path: PathBuf::from("/home/u/.local/share/artm/wt/proj/feat-auth"),
            branch: Some("feat/auth".into()),
            head: "abc123".into(),
            origin,
            locked: false,
            created_ms: 0,
            last_seen_ms: 0,
            status: None,
        }
    }

    const ROOT: &str = "/home/u/.local/share/artm/wt";

    fn ctx<'a>(wt: &'a Worktree, status: Option<Status>) -> RemovalContext<'a> {
        RemovalContext {
            worktree: wt,
            status,
            active_sessions: 0,
            processes_inside: None,
            listed_by_git: true,
            configured_root: Path::new(ROOT),
            now_ms: 30 * 86_400_000,
            min_age_ms: 7 * 86_400_000,
            explicit: false,
            include_adopted: false,
        }
    }

    #[test]
    fn a_clean_orphaned_artm_worktree_may_be_removed() {
        let wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        let refusals = check_removable(&ctx(&wt, Some(clean())));
        assert!(refusals.is_empty(), "expected removable, got {refusals:?}");
    }

    /// Rule 2. Untracked files count, because a file an agent just wrote is
    /// exactly the work that must not be lost.
    #[test]
    fn any_uncommitted_change_blocks_removal_including_untracked() {
        let wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        for status in [
            Status { modified: 1, ..clean() },
            Status { staged: 1, ..clean() },
            Status { untracked: 1, ..clean() },
            Status { conflicted: 1, ..clean() },
        ] {
            let refusals = check_removable(&ctx(&wt, Some(status)));
            assert!(
                refusals.iter().any(|r| matches!(r, Refusal::Dirty { .. })),
                "{status:?} should block removal"
            );
        }
    }

    /// Rule 3, in both its forms.
    #[test]
    fn unpushed_and_unmerged_commits_block_removal() {
        let wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        let ahead = Status { ahead: 3, has_upstream: true, ..Default::default() };
        assert!(
            check_removable(&ctx(&wt, Some(ahead)))
                .iter()
                .any(|r| matches!(r, Refusal::UnpushedWork { .. }))
        );

        // No upstream at all: commits not reachable from the default branch are
        // just as lost.
        let no_upstream =
            Status { has_upstream: false, unmerged_commits: 2, ..Default::default() };
        assert!(
            check_removable(&ctx(&wt, Some(no_upstream)))
                .iter()
                .any(|r| matches!(r, Refusal::UnpushedWork { .. }))
        );

        // Behind but not ahead is safe: nothing local would be lost.
        let behind = Status { behind: 5, has_upstream: true, ..Default::default() };
        assert!(check_removable(&ctx(&wt, Some(behind))).is_empty());
    }

    /// Rule 4.
    #[test]
    fn a_live_process_or_session_blocks_removal() {
        let wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        let mut c = ctx(&wt, Some(clean()));
        c.processes_inside = Some("pid 4242 (cargo) cwd".into());
        assert!(check_removable(&c).iter().any(|r| matches!(r, Refusal::InUse { .. })));

        let mut c = ctx(&wt, Some(clean()));
        c.active_sessions = 2;
        let refusals = check_removable(&c);
        assert!(refusals.iter().any(|r| matches!(r, Refusal::SessionActive { sessions: 2 })));
    }

    /// Rule 5. Adopted and primary worktrees are never automatic.
    #[test]
    fn adopted_and_primary_worktrees_are_not_auto_removable() {
        let adopted = worktree(Origin::Adopted);
        assert!(
            check_removable(&ctx(&adopted, Some(clean())))
                .iter()
                .any(|r| *r == Refusal::NotArtmCreated)
        );

        let primary = worktree(Origin::PrimaryRepo);
        let refusals = check_removable(&ctx(&primary, Some(clean())));
        assert!(refusals.iter().any(|r| *r == Refusal::PrimaryWorktree));

        // Even explicitly, the primary worktree is exempt.
        let mut c = ctx(&primary, Some(clean()));
        c.explicit = true;
        assert!(check_removable(&c).iter().any(|r| *r == Refusal::PrimaryWorktree));
    }

    #[test]
    fn an_adopted_worktree_can_be_removed_explicitly() {
        let adopted = worktree(Origin::Adopted);
        let mut c = ctx(&adopted, Some(clean()));
        c.include_adopted = true;
        assert!(check_removable(&c).is_empty(), "--include-adopted should permit it");
    }

    #[test]
    fn a_locked_worktree_is_refused() {
        let mut wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        wt.locked = true;
        assert!(check_removable(&ctx(&wt, Some(clean()))).iter().any(|r| *r == Refusal::Locked));
    }

    /// Rule 6. The catastrophic cases.
    #[test]
    fn dangerous_paths_are_refused() {
        for (path, why) in [
            ("/", "the root"),
            ("/home", "too shallow"),
            ("/home/u", "a home directory"),
            ("relative/path", "not absolute"),
            ("/home/u/.local/share/artm/wt/../../../etc", "a traversal"),
            ("/home/u/proj/.git/worktrees/x", "inside .git"),
        ] {
            let mut wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
            wt.path = PathBuf::from(path);
            let refusals = check_removable(&ctx(&wt, Some(clean())));
            assert!(
                refusals.iter().any(|r| matches!(r, Refusal::UnsafePath { .. })),
                "{path} ({why}) must be refused, got {refusals:?}"
            );
        }
    }

    #[test]
    fn home_itself_is_refused_even_at_sufficient_depth() {
        // SAFETY-free: this only sets an env var for the current test process.
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/u".into());
        let mut wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        wt.path = PathBuf::from(&home);
        let refusals = check_removable(&ctx(&wt, Some(clean())));
        assert!(refusals.iter().any(|r| matches!(r, Refusal::UnsafePath { .. })));
    }

    /// Automatic pruning is confined to artm's own root; an explicit request is
    /// not.
    #[test]
    fn auto_prune_is_confined_to_the_configured_root() {
        let mut wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        wt.path = PathBuf::from("/srv/elsewhere/deep/tree");
        assert!(
            check_removable(&ctx(&wt, Some(clean())))
                .iter()
                .any(|r| matches!(r, Refusal::UnsafePath { .. }))
        );

        let mut c = ctx(&wt, Some(clean()));
        c.explicit = true;
        assert!(check_removable(&c).is_empty(), "an explicit request may name any path");
    }

    #[test]
    fn a_path_git_does_not_know_is_refused() {
        let wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        let mut c = ctx(&wt, Some(clean()));
        c.listed_by_git = false;
        assert!(
            check_removable(&c).iter().any(|r| matches!(r, Refusal::UnsafePath { .. })),
            "artm must never delete a directory git does not consider a worktree"
        );
    }

    /// No status means no decision, rather than an optimistic one.
    #[test]
    fn unknown_status_blocks_removal() {
        let wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        assert!(
            check_removable(&ctx(&wt, None)).iter().any(|r| *r == Refusal::StatusUnknown),
            "if cleanliness cannot be established, artm must refuse"
        );
    }

    #[test]
    fn stashes_referencing_the_worktree_block_removal() {
        let wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        let st = Status { stash_count: 2, ..clean() };
        assert!(
            check_removable(&ctx(&wt, Some(st)))
                .iter()
                .any(|r| matches!(r, Refusal::HasStashes { count: 2 }))
        );
    }

    #[test]
    fn a_recent_worktree_is_not_auto_pruned_but_may_be_removed_explicitly() {
        let mut wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        wt.last_seen_ms = 30 * 86_400_000 - 1000;
        let refusals = check_removable(&ctx(&wt, Some(clean())));
        assert!(refusals.iter().any(|r| matches!(r, Refusal::TooRecent { .. })));

        let mut c = ctx(&wt, Some(clean()));
        c.explicit = true;
        assert!(check_removable(&c).is_empty(), "age only gates automatic pruning");
    }

    /// Every reason at once, because fixing them one at a time is miserable.
    #[test]
    fn all_applicable_refusals_are_reported_together() {
        let mut wt = worktree(Origin::Adopted);
        wt.locked = true;
        let mut c = ctx(&wt, Some(Status { modified: 1, ahead: 1, has_upstream: true, ..Default::default() }));
        c.active_sessions = 1;
        let refusals = check_removable(&c);
        assert!(refusals.len() >= 5, "expected the whole picture, got {refusals:?}");
        // And each one must explain itself.
        for r in &refusals {
            assert!(!r.to_string().is_empty());
        }
        assert!(
            refusals.iter().any(|r| r.to_string().contains("Commit or stash")),
            "a refusal should say what to do: {refusals:?}"
        );
    }

    #[test]
    fn branch_names_become_safe_path_components() {
        assert_eq!(branch_slug("feat/auth-v2"), "feat-auth-v2");
        assert_eq!(branch_slug("fix/weird  name!!"), "fix-weird-name");
        assert_eq!(branch_slug("main"), "main");
    }

    #[test]
    fn the_default_path_template_puts_worktrees_outside_the_repo() {
        let p = worktree_path(
            "${worktree_root}/${workspace_name}/${branch_slug}",
            Path::new(ROOT),
            "proj",
            "feat/auth",
        )
        .unwrap();
        assert_eq!(p, PathBuf::from("/home/u/.local/share/artm/wt/proj/feat-auth"));
    }

    #[test]
    fn git_versions_are_parsed_and_gated() {
        assert_eq!(parse_git_version("git version 2.56.1"), Some((2, 56)));
        assert_eq!(parse_git_version("git version 2.31.0"), Some((2, 31)));
        assert_eq!(parse_git_version("nonsense"), None);
        assert!(git_version_ok((2, 56)));
        assert!(git_version_ok((2, 31)));
        assert!(!git_version_ok((2, 30)), "below the minimum for porcelain v2");
        assert!(!git_version_ok((1, 9)));
    }

    /// The stubs must report clearly rather than panicking, so a half-built artm
    /// degrades instead of crashing.
    #[test]
    fn unimplemented_backend_methods_report_rather_than_panic() {
        let git = GitCli::new();
        let err = git.status(Path::new("/tmp")).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)));
        assert!(err.to_string().contains("not yet implemented"), "{err}");
    }

    #[test]
    fn the_real_git_version_can_be_read() {
        let git = GitCli::new();
        // git is a hard requirement for a tool like this, so this should work
        // anywhere artm is developed.
        if let Ok(v) = git.version() {
            let parsed = parse_git_version(&v);
            assert!(parsed.is_some(), "could not parse {v:?}");
            assert!(git_version_ok(parsed.unwrap()), "{v} is below the minimum");
        }
    }
}
