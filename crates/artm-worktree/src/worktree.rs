//! Git worktrees.
//!
//! Mutations and reads both go through the `git` binary rather than a Rust git
//! library. `gix` would roughly triple artm's dependency count to avoid a fork
//! per status sample — a sample that is debounced to once every 15 seconds for a
//! status bar. The CLI also honours user hooks, config, credential helpers, LFS
//! and sparse-checkout for free, and `git worktree`'s registration and prune
//! bookkeeping *is* the specification. See ADR-0006, which also records the one
//! argument it has lost: `libgit2` used to be ruled out "by the zero-C rule",
//! and that invariant was retired with ADR-0034. None of the reasons above
//! mentions C, which is why the decision stands without it.
//!
//! The removal safety rules in [`check_removable`] are the part that matters most
//! here. They are pure functions of observed state, which is exactly what makes
//! them testable; they report *every* applicable refusal rather than the first;
//! and there is no `--force` anywhere in this crate. The caller is what places
//! the `worktree.pre_remove` hook between the decision and the deletion — see
//! `artmd`'s `remove.rs` — so a hook that exists to save something still can.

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
    /// Stashes made from this worktree's branch or `HEAD` -- not every stash
    /// in the repository, which `refs/stash` is shared across.
    pub stash_count: u32,
    /// Gitignored paths in the tree: `.env`, a local database, build output.
    /// An ignored directory is one entry, not its contents. `git worktree
    /// remove` deletes all of them without a word, which is why the rails count
    /// them.
    #[serde(default)]
    pub ignored: u32,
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

    /// How many paths are uncommitted, counting every kind of uncommitted.
    ///
    /// The numerator of [`Changes::uncommitted`]. A path can be counted twice —
    /// a file staged *and* then modified again is one path with both an index
    /// and a worktree state — and that is deliberate: this is a magnitude for a
    /// sidebar, not an inventory, and a number that is sometimes one too high
    /// is better than a parse that has to decide which half of `MM` to believe.
    #[must_use]
    pub const fn uncommitted(&self) -> u32 {
        self.modified
            .saturating_add(self.staged)
            .saturating_add(self.untracked)
            .saturating_add(self.conflicted)
    }
}

/// Whether an agent has actually done something in a worktree.
///
/// A deliberately different question from [`Status`], which exists to answer
/// *may this be deleted*. This one answers *is there anything here to look at*,
/// which is what somebody pressing `}` is asking, and the two definitions come
/// apart in both directions:
///
/// - **Uncommitted changes count, untracked files included.** A file an agent
///   has only just written is the most interesting thing it could have done, and
///   it is invisible to every commit-based measure.
/// - **Commits count, but only the ones this worktree added.** `Status` asks
///   whether committed work exists *nowhere else* — the right question for a
///   deletion, and the wrong one here, because an agent whose branch is pushed
///   has still done the work. [`Changes::commits`] is counted against the ref
///   the worktree was branched from, so it is the agent's own output rather
///   than the repository's history.
/// - **Stashes and `behind` do not count.** A stash is work somebody deliberately
///   put aside, and being behind the base ref is something the *base* did.
///
/// There is no `is_clean`: the absence of a `Changes` is the absence of an
/// answer, and a caller that treats "not sampled" as "clean" is the bug this
/// type is shaped to prevent. See [`GitBackend::changes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Changes {
    /// Uncommitted paths: modified, staged, untracked and conflicted together.
    pub uncommitted: u32,
    /// Commits this worktree has and the ref it was branched from does not.
    pub commits: u32,
}

impl Changes {
    /// What a sampled [`Status`] and a commit count say together.
    #[must_use]
    pub const fn of(status: &Status, commits: u32) -> Self {
        Self { uncommitted: status.uncommitted(), commits }
    }

    /// Whether anything at all has happened here.
    #[must_use]
    pub const fn any(&self) -> bool {
        self.uncommitted > 0 || self.commits > 0
    }

    /// One number for a one-column slot: everything, added up.
    #[must_use]
    pub const fn total(&self) -> u32 {
        self.uncommitted.saturating_add(self.commits)
    }
}

/// How one file in a worktree differs from the last commit.
///
/// The per-file companion to [`Changes`], which is a magnitude and nothing
/// more. A sidebar that can say *which* files an agent has touched answers the
/// question a count only raises, and it answers it without showing a diff:
/// three columns, no hunks, no content. Nothing here is parsed by anything --
/// it is drawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// The path as git prints it, relative to the worktree root. Still quoted
    /// when git quoted it: de-quoting is a display decision and this is the
    /// parser.
    pub path: String,
    pub kind: FileKind,
    /// Lines added and removed against `HEAD`. `None` where git has no line
    /// count to give: a binary file, or an untracked one, which no diff
    /// covers.
    pub lines: Option<(u32, u32)>,
}

/// What happened to a file, in the one column a narrow pane has room for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileKind {
    /// Tracked and changed, staged or not. The common case, and the one the
    /// line counts are for.
    Modified,
    Added,
    Deleted,
    Renamed,
    /// Not in the index at all. An agent's newest file, and the most
    /// interesting thing in the list.
    Untracked,
    /// A merge artm is sitting in the middle of.
    Conflicted,
}

impl FileKind {
    /// The one-column marker, in git's own vocabulary so it needs no key.
    #[must_use]
    pub const fn marker(self) -> char {
        match self {
            Self::Modified => 'M',
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Renamed => 'R',
            Self::Untracked => '?',
            Self::Conflicted => 'U',
        }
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
/// Each variant is one of the numbered rules in this crate's `SPEC.md`.
/// Returning them as data rather than a string means the UI can explain the
/// refusal and offer the right remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Rule 2: uncommitted work, including untracked files.
    Dirty {
        modified: u32,
        staged: u32,
        untracked: u32,
        conflicted: u32,
    },
    /// Rule 3: commits that exist nowhere else.
    UnpushedWork {
        ahead: u32,
        unmerged: u32,
    },
    /// Rule 4: a process is working in there.
    InUse {
        detail: String,
    },
    /// Rule 5: not created by artm.
    NotArtmCreated,
    Locked,
    /// Rule 5: the repository's own main worktree.
    PrimaryWorktree,
    /// Rule 1 / 6: the path fails a sanity check.
    UnsafePath {
        reason: String,
    },
    /// A live session still references it.
    SessionActive {
        sessions: usize,
    },
    /// Younger than `--older-than`.
    TooRecent {
        age_ms: u64,
        required_ms: u64,
    },
    /// Stashes made from this worktree's branch or `HEAD`.
    HasStashes {
        count: u32,
    },
    /// Gitignored files that `git worktree remove` would delete without
    /// asking. `paths` names some of them where the caller sampled them; it
    /// may be empty, and `count` is the fact the rail acts on.
    IgnoredFiles {
        count: u32,
        paths: Vec<String>,
    },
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
            Self::HasStashes { count } => write!(
                f,
                "{count} stash entries were made on this worktree's branch; apply or drop them \
                 first (`git stash list`)"
            ),
            Self::IgnoredFiles { count, paths } => {
                write!(f, "{count} gitignored path(s) would be deleted with it")?;
                if !paths.is_empty() {
                    write!(f, ", including {}", paths.join(", "))?;
                    if paths.len() < *count as usize {
                        f.write_str(", ...")?;
                    }
                }
                f.write_str(". Move or delete them first; `git status --ignored` lists them.")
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
    if let Some(home) = std::env::var_os("HOME")
        && path == Path::new(&home)
    {
        return Some(Refusal::UnsafePath { reason: "this is $HOME".into() });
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
        refusals.push(Refusal::UnsafePath { reason: "not listed by `git worktree list`".into() });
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
                refusals
                    .push(Refusal::UnpushedWork { ahead: st.ahead, unmerged: st.unmerged_commits });
            }
            if st.stash_count > 0 {
                refusals.push(Refusal::HasStashes { count: st.stash_count });
            }
            // `git worktree remove` deletes ignored files without asking, and
            // they are exactly the ones that exist nowhere else: `.env`, a
            // local database. No `--force` here either -- the user moves them.
            if st.ignored > 0 {
                refusals.push(Refusal::IgnoredFiles { count: st.ignored, paths: Vec::new() });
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

/// Name the gitignored paths behind an [`Refusal::IgnoredFiles`], at most
/// `limit` of them, so the message says which files rather than how many.
pub fn name_ignored(refusals: &mut [Refusal], paths: &[String], limit: usize) {
    for r in refusals {
        if let Refusal::IgnoredFiles { paths: named, .. } = r {
            *named = paths.iter().take(limit).cloned().collect();
        }
    }
}

/// Where artm would put a worktree for `branch`.
///
/// **The expansion is checked by the same rules the removal rails apply**:
/// absolute, no `..`, deep enough, not `$HOME`, not inside a `.git`, and
/// strictly below `worktree_root`. A template is configuration and a branch
/// name is input, and either could otherwise send `git worktree add` -- and
/// later automatic pruning, which trusts "under the root" -- somewhere else.
///
/// # Errors
///
/// A template that does not expand, or an expansion the rules refuse.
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
    let path = PathBuf::from(crate::template::expand(template, &vars)?);
    let refuse = |reason: String| {
        Error::Config(format!(
            "worktree.path_template expands to {}, which is refused: {reason}",
            path.display()
        ))
    };
    if !worktree_root.is_absolute() {
        return Err(refuse(format!(
            "the worktree root {} is not absolute",
            worktree_root.display()
        )));
    }
    if let Some(Refusal::UnsafePath { reason }) = check_path(&path, worktree_root, false) {
        return Err(refuse(reason));
    }
    if path == worktree_root {
        return Err(refuse("it is the worktree root itself".into()));
    }
    Ok(path)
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
    /// Whether anything has been done in this worktree, against `base`.
    ///
    /// Separate from [`Self::status`] because it is a different question asked
    /// at a different rate: a status sample is taken once, before a deletion,
    /// and must miss nothing; this one is **polled** while somebody watches a
    /// sidebar, and pays for that by asking a cheaper question.
    ///
    /// `base` is the ref the worktree was branched from, which only the caller
    /// knows — the daemon records it as
    /// [`Origin::CreatedByArtm::from_ref`](Origin::CreatedByArtm). `None`, or a
    /// base git cannot resolve, falls back to "commits reachable from no
    /// remote", which is [`Status::has_unpushed_work`]'s measure and the best
    /// available for a worktree artm did not create.
    ///
    /// An error means **unknown**, and a caller must not render it as clean:
    /// a path that is not a repository, a worktree removed from under the
    /// daemon, and a `git` that is not installed all arrive here.
    fn changes(&self, worktree: &Path, base: Option<&str>) -> Result<Changes>;
    /// [`Self::status`], with the worktree **pinned to `repo`**.
    ///
    /// The worktree is writable by the sandboxed agent, so its `.git` file is
    /// not evidence of anything. A backend that can should check it against
    /// the repository's own record of the worktree and refuse when they
    /// disagree; [`GitCli`] does. The default ignores `repo`, which is right
    /// for a scripted backend and nothing else.
    fn status_in(&self, repo: &Path, worktree: &Path) -> Result<Status> {
        let _ = repo;
        self.status(worktree)
    }
    /// [`Self::changes`], pinned to `repo` like [`Self::status_in`].
    fn changes_in(&self, repo: &Path, worktree: &Path, base: Option<&str>) -> Result<Changes> {
        let _ = repo;
        self.changes(worktree, base)
    }
    /// The gitignored paths in a worktree, for naming them in a refusal. An
    /// ignored directory is one entry. The default knows of none.
    fn ignored_in(&self, repo: &Path, worktree: &Path) -> Result<Vec<String>> {
        let _ = (repo, worktree);
        Ok(Vec::new())
    }
    fn add_worktree(
        &self,
        repo: &Path,
        path: &Path,
        branch: &str,
        from: Option<&str>,
    ) -> Result<()>;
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

// ------------------------------------------------------------------ parsing
//
// The parsers are pure functions of git's porcelain output, so every format
// quirk below is pinned by a unit test that needs no repository. The I/O layer
// underneath them is deliberately dumb: run, check status, hand over stdout.

/// Parse `git worktree list --porcelain`.
///
/// The format is stanzas separated by blank lines, each led by `worktree <path>`
/// and carrying `HEAD <sha>` plus either `branch refs/heads/<name>`, `detached`,
/// or `bare`. A bare stanza is the repository itself rather than a worktree, and
/// is skipped: artm manages worktrees, and listing the repo as one of them would
/// make the primary checkout look removable.
#[must_use]
pub fn parse_worktree_list(porcelain: &str) -> Vec<(PathBuf, Option<String>, String)> {
    let mut out = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch: Option<String> = None;
    let mut head = String::new();
    let mut bare = false;

    // A stanza ends at a blank line or at EOF; flush on both.
    let mut flush = |path: &mut Option<PathBuf>,
                     branch: &mut Option<String>,
                     head: &mut String,
                     bare: &mut bool| {
        if let Some(p) = path.take()
            && !*bare
        {
            out.push((p, branch.take(), std::mem::take(head)));
        }
        *branch = None;
        head.clear();
        *bare = false;
    };

    for line in porcelain.lines() {
        if line.is_empty() {
            flush(&mut path, &mut branch, &mut head, &mut bare);
        } else if let Some(p) = line.strip_prefix("worktree ") {
            // Defensive: a missing blank line must not merge two stanzas.
            flush(&mut path, &mut branch, &mut head, &mut bare);
            path = Some(PathBuf::from(p));
        } else if let Some(h) = line.strip_prefix("HEAD ") {
            head = h.to_owned();
        } else if let Some(b) = line.strip_prefix("branch ") {
            branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_owned());
        } else if line == "bare" {
            bare = true;
        }
        // `detached`, `locked`, `prunable` and anything git adds later are
        // ignored here: lock state is sampled separately, and an unknown key
        // must not drop the stanza.
    }
    flush(&mut path, &mut branch, &mut head, &mut bare);
    out
}

/// Parse `git status --porcelain=v2 --branch --untracked-files=all`.
///
/// `sampled_ms` is passed in rather than read from the clock so the parser stays
/// pure and the caller owns the one notion of "now".
#[must_use]
pub fn parse_status_v2(out: &str, sampled_ms: u64) -> Status {
    let mut s = Status { sampled_ms, ..Default::default() };

    for line in out.lines() {
        let mut f = line.split(' ');
        match f.next() {
            // `# branch.upstream origin/feat` -- absent entirely when unset,
            // which is exactly what has_upstream must mean.
            Some("#") => match f.next() {
                Some("branch.upstream") => s.has_upstream = true,
                Some("branch.ab") => {
                    for tok in f {
                        let (sign, num) = tok.split_at(1);
                        let n: u32 = num.parse().unwrap_or(0);
                        match sign {
                            "+" => s.ahead = n,
                            "-" => s.behind = n,
                            _ => {}
                        }
                    }
                }
                _ => {}
            },
            // Ordinary (`1`) and renamed/copied (`2`) entries both carry an XY
            // pair: X is the index state, Y the worktree state.
            Some("1" | "2") => {
                if let Some(xy) = f.next() {
                    let mut c = xy.chars();
                    if c.next().is_some_and(|x| x != '.') {
                        s.staged += 1;
                    }
                    if c.next().is_some_and(|y| y != '.') {
                        s.modified += 1;
                    }
                }
            }
            Some("u") => s.conflicted += 1,
            Some("?") => s.untracked += 1,
            // Only present when `--ignored` was asked for.
            Some("!") => s.ignored += 1,
            _ => {}
        }
    }
    s
}

/// Parse `git status --porcelain=v2` into one entry per path.
///
/// The format is positional and the path is last, so each kind of line is split
/// a fixed number of times and whatever is left over is the path. That is the
/// only way to read it without `-z`: a path may contain spaces, and splitting
/// on every space would truncate exactly the filenames a user most needs to
/// see.
///
/// Renames carry two paths separated by a tab, the new one first. The new one
/// is what is shown, because it is where the file is now.
#[must_use]
pub fn parse_status_files(out: &str) -> Vec<FileChange> {
    let mut files = Vec::new();
    for line in out.lines() {
        // How many fields precede the path, and the kind the line *is* where
        // its own first field says so rather than its `XY` pair.
        let (fields, fixed) = match line.split(' ').next() {
            // `1 XY sub mH mI mW hH hI <path>`
            Some("1") => (8, None),
            // `2 XY sub mH mI mW hH hI X<score> <path>\t<orig>`
            Some("2") => (9, Some(FileKind::Renamed)),
            // `u XY sub m1 m2 m3 mW h1 h2 h3 <path>`
            Some("u") => (10, Some(FileKind::Conflicted)),
            // `? <path>`
            Some("?") => (1, Some(FileKind::Untracked)),
            _ => continue,
        };
        let xy = line.split(' ').nth(1).unwrap_or("..").to_owned();
        let Some(path) = line.splitn(fields + 1, ' ').nth(fields) else { continue };
        // A rename's second path is where the file came from, which is not
        // what the row is about.
        let path = path.split('\t').next().unwrap_or(path);
        if path.is_empty() {
            continue;
        }
        files.push(FileChange {
            path: path.to_owned(),
            kind: fixed.unwrap_or_else(|| kind_of(&xy)),
            lines: None,
        });
    }
    files
}

/// What an ordinary entry's `XY` pair says happened.
///
/// `X` is the index and `Y` the working tree; the working tree wins when both
/// have something to say, because it is the more recent of the two and the one
/// a person watching an agent work is looking at.
fn kind_of(xy: &str) -> FileKind {
    let mut c = xy.chars();
    let x = c.next().unwrap_or('.');
    let y = c.next().unwrap_or('.');
    match if y == '.' { x } else { y } {
        'A' => FileKind::Added,
        'D' => FileKind::Deleted,
        'R' | 'C' => FileKind::Renamed,
        _ => FileKind::Modified,
    }
}

/// Parse `git diff --numstat`, pairing each path with its added and removed
/// line counts.
///
/// A binary file is `-\t-\t<path>` and yields `None`, which is why the counts
/// are an `Option` rather than a zero: *nothing changed* and *not countable*
/// are different facts, and a pane that drew `+0 -0` against a replaced image
/// would be lying about a file that certainly changed.
#[must_use]
pub fn parse_numstat(out: &str) -> Vec<(String, Option<(u32, u32)>)> {
    let mut rows = Vec::new();
    for line in out.lines() {
        let mut f = line.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let lines = match (added.parse::<u32>(), removed.parse::<u32>()) {
            (Ok(a), Ok(r)) => Some((a, r)),
            _ => None,
        };
        rows.push((numstat_path(path), lines));
    }
    rows
}

/// Where a `--numstat` row's file is *now*.
///
/// A rename is printed in one of two shapes, and both have to be read because
/// git picks between them by how much of the path changed:
///
/// - `old.rs => new.rs`, when the whole path differs.
/// - `{old => new}/rest.rs`, when only part of it does -- the braces delimit
///   the part that moved, and the rest is shared.
///
/// Anything with no arrow in it is already the answer. Reading these wrongly
/// would not crash: it would silently fail to match the status entry for the
/// same file, and the file would be listed with no line counts, which looks
/// exactly like a binary.
fn numstat_path(raw: &str) -> String {
    if let Some(open) = raw.find('{')
        && let Some(offset) = raw[open..].find('}')
    {
        let close = open + offset;
        let inner = &raw[open + 1..close];
        let new = inner.rsplit(" => ").next().unwrap_or(inner);
        return format!("{}{new}{}", &raw[..open], &raw[close + 1..]);
    }
    raw.rsplit(" => ").next().unwrap_or(raw).to_owned()
}

/// The real backend: `git` as a subprocess, per ADR-0006.
///
/// Shelling out rather than linking a git library is a deliberate choice. It
/// keeps artm honest about what it did (every invocation is one you can retype),
/// and `git worktree remove` already implements the bookkeeping that unlinking a
/// directory would silently skip.
#[derive(Debug, Clone)]
pub struct GitCli {
    pub binary: PathBuf,
}

impl Default for GitCli {
    fn default() -> Self {
        Self::new()
    }
}

impl GitCli {
    #[must_use]
    pub fn new() -> Self {
        Self { binary: PathBuf::from("git") }
    }

    /// Run git in `cwd` against the repository found there, and return stdout,
    /// or a `Subprocess` error carrying stderr.
    ///
    /// For the **user's repository** only: `list`, `add`, `remove`, `prune`.
    /// Anything aimed at a worktree goes through [`Self::run_pinned`], because
    /// a worktree is writable from inside the sandbox and this function would
    /// read whatever `.git` it found there.
    fn run(&self, cwd: Option<&Path>, args: &[&str]) -> Result<String> {
        self.exec(cwd, &[], args)
    }

    /// Run git against a worktree whose git directory has been [pinned](Pin).
    ///
    /// `--git-dir` and `--work-tree` are explicit, so `<worktree>/.git` is
    /// never consulted -- the sandbox can rewrite it, and a gitfile pointing at
    /// a directory whose `config` sets `core.fsmonitor` would otherwise run a
    /// program of the agent's choosing **on the host, outside bwrap**, on every
    /// status poll. The `-c` overrides are defence in depth against config
    /// that reaches git some other way; command-line config wins over every
    /// file, and git hands it on to any git it runs itself.
    fn run_pinned(&self, pin: &Pin, args: &[&str]) -> Result<String> {
        let mut prefix: Vec<std::ffi::OsString> = Vec::new();
        for c in HARDENING {
            prefix.push("-c".into());
            prefix.push((*c).into());
        }
        let mut git_dir = std::ffi::OsString::from("--git-dir=");
        git_dir.push(&pin.git_dir);
        let mut work_tree = std::ffi::OsString::from("--work-tree=");
        work_tree.push(&pin.work_tree);
        prefix.push(git_dir);
        prefix.push(work_tree);
        self.exec(Some(&pin.work_tree), &prefix, args)
    }

    fn exec(
        &self,
        cwd: Option<&Path>,
        prefix: &[std::ffi::OsString],
        args: &[&str],
    ) -> Result<String> {
        let mut cmd = std::process::Command::new(&self.binary);
        cmd.arg("--no-pager").args(prefix).args(args);
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        // `GIT_*` overrides are cleared so a worktree an agent is sitting in
        // cannot steer artm's own git calls through its environment.
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_EXTERNAL_DIFF")
            .env("GIT_OPTIONAL_LOCKS", "0")
            // A partial clone fetches missing objects on demand, which means a
            // network round trip and a transport helper from a status poll.
            // Ignored by a git older than 2.44.
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");

        tracing::debug!(binary = ?self.binary, ?prefix, ?args, cwd = ?cwd, "git");
        let out = cmd.output().map_err(|e| match e.kind() {
            // ENOENT from a spawn is ambiguous: it is the binary *or* the
            // directory it was told to run in. Naming the wrong one sends a
            // user to install a git they already have, and the directory case
            // is routine now that a worktree's status is polled — a removal
            // between the poll being scheduled and the fork is exactly this.
            std::io::ErrorKind::NotFound => match cwd {
                Some(d) if !d.is_dir() => gone(d),
                _ => Error::NotFound(format!(
                    "git binary {:?} not found; artm needs git >= {}.{}",
                    self.binary, MIN_GIT_VERSION.0, MIN_GIT_VERSION.1
                )),
            },
            _ => Error::Io(e),
        })?;

        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(Error::Subprocess {
                program: format!("git {}", args.join(" ")),
                status: out.status.code().map_or_else(|| "signal".into(), |c| c.to_string()),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            })
        }
    }

    /// The repository's common git directory, canonical.
    fn common_dir(&self, repo: &Path) -> Result<PathBuf> {
        let out =
            self.run(Some(repo), &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        std::fs::canonicalize(out.trim()).map_err(Error::Io)
    }

    /// Work out, and check, which git directory a worktree belongs to.
    ///
    /// `repo` is the anchor: the repository artm ran `git worktree add` in,
    /// which the sandbox cannot write. With it, the worktree's `.git` must be a
    /// plain file naming `<repo's common dir>/worktrees/<name>`, and that admin
    /// directory's own `gitdir` -- git's record of where the worktree is --
    /// must name this worktree back. A primary checkout's `.git` directory must
    /// *be* the common dir. Anything else is refused: a symlink, a directory
    /// where a gitfile belongs, a gitfile naming another repository or a
    /// directory inside the worktree.
    ///
    /// Without `repo` the same structural checks run, but nothing anchors the
    /// common directory, so a forgery placed somewhere else the sandbox can
    /// write would pass them. The hardening flags still apply. Callers that
    /// know the repository -- the daemon always does -- use the `_in` methods.
    fn pin(&self, repo: Option<&Path>, worktree: &Path) -> Result<Pin> {
        let wt = std::fs::canonicalize(worktree).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => gone(worktree),
            _ => Error::Io(e),
        })?;
        let refuse = |why: String| {
            Error::Refused(format!(
                "{}: {why}; artm will not run git there until it is repaired",
                wt.display()
            ))
        };
        let anchor = repo.map(|r| self.common_dir(r)).transpose()?;
        let dotgit = wt.join(".git");
        let meta = std::fs::symlink_metadata(&dotgit)
            .map_err(|_| refuse("not a git worktree: it has no .git".into()))?;

        if meta.is_dir() {
            let git_dir = std::fs::canonicalize(&dotgit).map_err(Error::Io)?;
            if let Some(common) = &anchor
                && git_dir != *common
            {
                return Err(refuse(format!(
                    ".git is a directory, and the repository's git directory is {}",
                    common.display()
                )));
            }
            return Ok(Pin { git_dir, work_tree: wt });
        }
        if !meta.is_file() {
            return Err(refuse(".git is neither a file nor a directory (a symlink?)".into()));
        }

        // Gitfiles are one short line. Anything long is not one.
        let text = read_small(&dotgit).map_err(|_| refuse(".git cannot be read".into()))?;
        let Some(named) = text.strip_prefix("gitdir:").map(str::trim) else {
            return Err(refuse(".git is not a gitfile".into()));
        };
        let named = wt.join(named);
        let admin = std::fs::canonicalize(&named)
            .map_err(|_| refuse(format!(".git names {}, which does not exist", named.display())))?;
        if admin.starts_with(&wt) {
            return Err(refuse(".git names a directory inside the worktree".into()));
        }
        let common = match admin.parent() {
            Some(p) if p.file_name().is_some_and(|n| n == "worktrees") => {
                p.parent().map(Path::to_path_buf)
            }
            _ => None,
        };
        let Some(common) = common else {
            return Err(refuse(format!(
                ".git names {}, which is not a worktree's git directory",
                admin.display()
            )));
        };
        if let Some(anchor) = &anchor
            && common != *anchor
        {
            return Err(refuse(format!(
                ".git names {}, which belongs to a different repository than {}",
                admin.display(),
                anchor.display()
            )));
        }
        // `commondir` is what git itself follows from the admin directory.
        let commondir = read_small(&admin.join("commondir"))
            .ok()
            .and_then(|c| std::fs::canonicalize(admin.join(c.trim())).ok());
        if commondir.as_deref() != Some(common.as_path()) {
            return Err(refuse(format!(
                "{} does not lead back to {}",
                admin.display(),
                common.display()
            )));
        }
        // Git's own record of where this worktree is, kept where the sandbox
        // cannot reach it. It must name this worktree's `.git`.
        let back = read_small(&admin.join("gitdir"))
            .ok()
            .and_then(|b| std::fs::canonicalize(b.trim()).ok());
        if back.as_deref() != Some(dotgit.as_path()) {
            return Err(refuse(format!(
                "the repository records {} as belonging to a different worktree",
                admin.display()
            )));
        }
        Ok(Pin { git_dir: admin, work_tree: wt })
    }

    /// Whether `refs/heads/<branch>` already exists.
    fn branch_exists(&self, repo: &Path, branch: &str) -> Result<bool> {
        let r = format!("refs/heads/{branch}");
        match self.run(Some(repo), &["rev-parse", "--verify", "--quiet", &r]) {
            Ok(_) => Ok(true),
            // `--verify --quiet` exits 1 with empty stderr when the ref is
            // absent, which is an answer rather than a failure.
            Err(Error::Subprocess { ref stderr, .. }) if stderr.is_empty() => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The removal sample, against a pinned worktree.
    ///
    /// Every part of it must be read or the whole is an error: the rails turn
    /// an error into [`Refusal::StatusUnknown`], and a part that failed and
    /// was counted as zero is how the only copy of some commits gets deleted.
    fn sample_status(&self, pin: &Pin) -> Result<Status> {
        // `--ignored=matching` lists an ignored directory as one entry rather
        // than walking it. `--ignore-submodules=all` because a submodule's
        // status is read through *its* `.git`, which lives in the worktree;
        // `git worktree remove` refuses a worktree with submodules anyway.
        let out = self.run_pinned(
            pin,
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=all",
            ],
        )?;
        let mut st = parse_status_v2(&out, 0);
        let (head_oid, branch) = parse_branch_head(&out);

        let stashes = self.run_pinned(pin, &["stash", "list", "--format=%P%x09%gs"])?;
        st.stash_count = count_own_stashes(&stashes, head_oid.as_deref(), branch.as_deref());

        if !st.has_upstream {
            // Commits reachable from HEAD but from no remote-tracking ref: the
            // work that would vanish with the worktree.
            let s = self.run_pinned(pin, &["rev-list", "--count", "HEAD", "--not", "--remotes"])?;
            st.unmerged_commits = s.trim().parse().map_err(|_| Error::Subprocess {
                program: "git rev-list --count HEAD --not --remotes".into(),
                status: "0".into(),
                stderr: format!("not a count: {:?}", s.trim()),
            })?;
        }
        Ok(st)
    }

    fn sample_changes(&self, pin: &Pin, base: Option<&str>) -> Result<Changes> {
        // Two differences from `status`, and both are about what a poll may
        // cost. `--branch` is dropped: the ahead/behind pair it computes is not
        // the number this question wants. And `--untracked-files=normal`
        // replaces `=all`, so an untracked directory is reported as one entry
        // instead of being walked to the leaves — a `target/` nobody has
        // ignored is the difference between one line and two hundred thousand.
        // The removal rails keep `=all`, because they must not lose a file;
        // this is a magnitude for a sidebar and a directory is a change either
        // way.
        let out = self.run_pinned(
            pin,
            &["status", "--porcelain=v2", "--untracked-files=normal", "--ignore-submodules=all"],
        )?;
        let status = parse_status_v2(&out, 0);

        // The commit count, from the base ref where there is one. A base git
        // cannot resolve — a branch somebody deleted, a worktree artm adopted —
        // falls back rather than failing: the fallback is a worse answer than
        // the range and a far better one than reporting no changes at all.
        // `--end-of-options` so a base that looks like an option is a revision.
        let range = base.filter(|b| !b.starts_with('-')).map(|b| format!("{b}..HEAD"));
        let counted = match &range {
            Some(r) => self.run_pinned(pin, &["rev-list", "--count", "--end-of-options", r]).ok(),
            None => None,
        };
        let counted = match counted {
            Some(s) => Some(s),
            None => {
                self.run_pinned(pin, &["rev-list", "--count", "HEAD", "--not", "--remotes"]).ok()
            }
        };
        let commits = counted.and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        Ok(Changes::of(&status, commits))
    }

    fn sample_ignored(&self, pin: &Pin) -> Result<Vec<String>> {
        let out = self.run_pinned(
            pin,
            &[
                "status",
                "--porcelain=v2",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=all",
            ],
        )?;
        Ok(out.lines().filter_map(|l| l.strip_prefix("! ")).map(ToOwned::to_owned).collect())
    }

    /// Every uncommitted file in `worktree`, with its line counts where git has
    /// them.
    ///
    /// Two subprocesses, the same pair [`GitBackend::changes`] costs and for
    /// the same reason: a status walks the tree and a diff counts the lines,
    /// and neither can answer the other's half. `--untracked-files=normal`
    /// again, so an unignored `target/` is one row rather than two hundred
    /// thousand.
    ///
    /// Deliberately not on [`GitBackend`]. This is a display sample rather
    /// than a fact the rails act on, and putting it on the trait would oblige
    /// every fake in the workspace to implement a list nothing but a pane
    /// reads.
    ///
    /// # Errors
    ///
    /// When the status cannot be read, or the worktree's `.git` fails the
    /// structural checks in [`GitCli`]'s pinning. A missing *diff* is not an
    /// error: the files are still worth listing without their line counts, and
    /// a repository with no commit yet has no `HEAD` to diff against.
    pub fn file_changes(&self, worktree: &Path) -> Result<Vec<FileChange>> {
        self.file_changes_pinned(None, worktree)
    }

    /// [`Self::file_changes`], with the worktree's `.git` checked against the
    /// repository it was made in. What a caller that knows the repository uses:
    /// see [`GitBackend::status_in`] for why the anchor matters.
    ///
    /// # Errors
    ///
    /// As [`Self::file_changes`], and when the worktree does not belong to
    /// `repo`.
    pub fn file_changes_in(&self, repo: &Path, worktree: &Path) -> Result<Vec<FileChange>> {
        self.file_changes_pinned(Some(repo), worktree)
    }

    fn file_changes_pinned(&self, repo: Option<&Path>, worktree: &Path) -> Result<Vec<FileChange>> {
        let pin = self.pin(repo, worktree)?;
        let out = self.run_pinned(
            &pin,
            &["status", "--porcelain=v2", "--untracked-files=normal", "--ignore-submodules=all"],
        )?;
        let mut files = parse_status_files(&out);

        // Staged and unstaged together, which is what "uncommitted" means
        // everywhere else in this module. No external diff and no textconv:
        // both are programs, and both are chosen by attributes in the tree.
        if let Ok(numstat) = self.run_pinned(
            &pin,
            &[
                "diff",
                "--numstat",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=all",
                "HEAD",
            ],
        ) {
            for (path, lines) in parse_numstat(&numstat) {
                if let Some(f) = files.iter_mut().find(|f| f.path == path) {
                    f.lines = lines;
                }
            }
        }
        Ok(files)
    }
}

/// Config forced on every git run against a worktree. See
/// [`GitCli::run_pinned`].
const HARDENING: &[&str] = &[
    // A program run on every status, named by config.
    "core.fsmonitor=false",
    // Hooks are programs; none of the commands run here should fire one, and
    // if one does it must not be one the worktree chose.
    "core.hooksPath=/dev/null",
    // No transport at all: a status poll has no business on the network, and
    // `ext::` and friends are commands.
    "protocol.allow=never",
    "core.sshCommand=false",
    "core.pager=cat",
    "core.askPass=false",
    "credential.helper=",
];

/// A worktree whose git directory has been checked. See [`GitCli::pin`].
#[derive(Debug)]
struct Pin {
    git_dir: PathBuf,
    work_tree: PathBuf,
}

fn gone(d: &Path) -> Error {
    Error::NotFound(format!(
        "{} is gone: git cannot be run in a directory that no longer exists",
        d.display()
    ))
}

/// Read a file that should be a line or two, refusing anything larger.
fn read_small(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut s = String::new();
    std::fs::File::open(path)?.take(4096).read_to_string(&mut s)?;
    Ok(s)
}

/// `# branch.oid` and `# branch.head` from a `--branch` status, as
/// `(HEAD's commit, branch name)`. Either is `None` when git says there is
/// none: `(initial)` and `(detached)`.
fn parse_branch_head(out: &str) -> (Option<String>, Option<String>) {
    let mut oid = None;
    let mut head = None;
    for line in out.lines() {
        if let Some(o) = line.strip_prefix("# branch.oid ") {
            oid = (o != "(initial)").then(|| o.to_owned());
        } else if let Some(h) = line.strip_prefix("# branch.head ") {
            head = (h != "(detached)").then(|| h.to_owned());
        }
    }
    (oid, head)
}

/// Count the stashes, from `git stash list --format=%P%x09%gs`, that were made
/// on this worktree: on its branch, or on its current `HEAD`.
///
/// `refs/stash` is shared by every worktree of a repository, so counting all
/// of it refused every removal in a repository where anyone had ever stashed.
/// A stash's subject records the branch it was made on (`WIP on <branch>:` or
/// `On <branch>:`) and its first parent is the commit it was made on.
#[must_use]
pub fn count_own_stashes(list: &str, head_oid: Option<&str>, branch: Option<&str>) -> u32 {
    let n = list
        .lines()
        .filter(|line| {
            let (parents, subject) = line.split_once('\t').unwrap_or((line, ""));
            let base = parents.split(' ').next().unwrap_or("");
            let on_head = head_oid.is_some_and(|h| !base.is_empty() && h == base);
            let on_branch = branch.is_some_and(|b| {
                let made_on =
                    subject.strip_prefix("WIP on ").or_else(|| subject.strip_prefix("On "));
                made_on.and_then(|r| r.split_once(": ")).is_some_and(|(name, _)| name == b)
            });
            on_head || on_branch
        })
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Refuse a ref name that git would read as an option.
fn check_ref_arg(what: &str, r: &str) -> Result<()> {
    if r.starts_with('-') || r.is_empty() {
        return Err(Error::Config(format!("{what} {r:?} is not a usable ref name")));
    }
    Ok(())
}

impl GitBackend for GitCli {
    fn version(&self) -> Result<String> {
        Ok(self.run(None, &["--version"])?.trim().to_owned())
    }

    fn list_worktrees(&self, repo: &Path) -> Result<Vec<(PathBuf, Option<String>, String)>> {
        let out = self.run(Some(repo), &["worktree", "list", "--porcelain"])?;
        Ok(parse_worktree_list(&out))
    }

    fn status(&self, worktree: &Path) -> Result<Status> {
        let pin = self.pin(None, worktree)?;
        self.sample_status(&pin)
    }

    fn status_in(&self, repo: &Path, worktree: &Path) -> Result<Status> {
        let pin = self.pin(Some(repo), worktree)?;
        self.sample_status(&pin)
    }

    fn changes(&self, worktree: &Path, base: Option<&str>) -> Result<Changes> {
        let pin = self.pin(None, worktree)?;
        self.sample_changes(&pin, base)
    }

    fn changes_in(&self, repo: &Path, worktree: &Path, base: Option<&str>) -> Result<Changes> {
        let pin = self.pin(Some(repo), worktree)?;
        self.sample_changes(&pin, base)
    }

    fn ignored_in(&self, repo: &Path, worktree: &Path) -> Result<Vec<String>> {
        let pin = self.pin(Some(repo), worktree)?;
        self.sample_ignored(&pin)
    }

    fn add_worktree(
        &self,
        repo: &Path,
        path: &Path,
        branch: &str,
        from: Option<&str>,
    ) -> Result<()> {
        check_ref_arg("branch", branch)?;
        if let Some(base) = from {
            check_ref_arg("base ref", base)?;
        }
        let p = path.to_string_lossy();
        // Creating the branch and checking out an existing one are different
        // commands, and guessing wrong fails with a confusing git error. Ask
        // first, so the invocation matches the intent. `--end-of-options`
        // (git 2.24) before the positional arguments, so nothing in them is
        // ever read as a flag.
        let mut args: Vec<&str> = vec!["worktree", "add"];
        if self.branch_exists(repo, branch)? {
            args.extend(["--end-of-options", &p, branch]);
        } else {
            args.extend(["-b", branch, "--end-of-options", &p]);
            if let Some(base) = from {
                args.push(base);
            }
        }
        self.run(Some(repo), &args).map(|_| ())
    }

    fn remove_worktree(&self, repo: &Path, path: &Path) -> Result<()> {
        // No `--force`, ever. The rails in `check_removable` decide whether a
        // worktree may go; git's own refusal is the second line of defence, and
        // overriding it here would make those rails advisory.
        let p = path.to_string_lossy();
        self.run(Some(repo), &["worktree", "remove", "--end-of-options", &p]).map(|_| ())
    }

    fn prune(&self, repo: &Path) -> Result<()> {
        self.run(Some(repo), &["worktree", "prune"]).map(|_| ())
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
        let no_upstream = Status { has_upstream: false, unmerged_commits: 2, ..Default::default() };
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
        assert!(check_removable(&ctx(&adopted, Some(clean()))).contains(&Refusal::NotArtmCreated));

        let primary = worktree(Origin::PrimaryRepo);
        let refusals = check_removable(&ctx(&primary, Some(clean())));
        assert!(refusals.contains(&Refusal::PrimaryWorktree));

        // Even explicitly, the primary worktree is exempt.
        let mut c = ctx(&primary, Some(clean()));
        c.explicit = true;
        assert!(check_removable(&c).contains(&Refusal::PrimaryWorktree));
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
        assert!(check_removable(&ctx(&wt, Some(clean()))).contains(&Refusal::Locked));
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
            check_removable(&ctx(&wt, None)).contains(&Refusal::StatusUnknown),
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
        let mut c = ctx(
            &wt,
            Some(Status { modified: 1, ahead: 1, has_upstream: true, ..Default::default() }),
        );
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

    /// A template, or a raw branch name in one, must not place a worktree --
    /// and with it the prune rails' idea of "under the root" -- anywhere else.
    #[test]
    fn a_worktree_path_that_leaves_the_root_is_refused() {
        let root = Path::new(ROOT);
        for (template, branch) in [
            ("/home/u/elsewhere/${branch_slug}", "feat"),
            ("${worktree_root}/../../${branch_slug}", "feat"),
            ("${worktree_root}/${branch}", "../../../../etc"),
            ("relative/${branch_slug}", "feat"),
            ("${worktree_root}", "feat"),
            ("${worktree_root}/.git/${branch_slug}", "feat"),
            ("/${branch_slug}", "feat"),
        ] {
            let got = worktree_path(template, root, "proj", branch);
            assert!(
                matches!(got, Err(Error::Config(_))),
                "{template} with {branch:?} must be refused, got {got:?}"
            );
        }
        assert!(
            worktree_path("${worktree_root}/${branch_slug}", Path::new("rel/root"), "p", "b")
                .is_err(),
            "a relative root is refused"
        );
        assert!(worktree_path("${worktree_root}/${branch}", root, "p", "feat/auth").is_ok());
    }

    #[test]
    fn ignored_files_block_removal_and_are_named_when_known() {
        let wt = worktree(Origin::CreatedByArtm { from_ref: "main".into() });
        let st = Status { ignored: 3, ..clean() };
        let mut refusals = check_removable(&ctx(&wt, Some(st)));
        assert!(refusals.iter().any(|r| matches!(r, Refusal::IgnoredFiles { count: 3, .. })));

        name_ignored(&mut refusals, &[".env".into(), "db.sqlite".into(), "target/".into()], 2);
        let text = refusals.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
        assert!(text.contains(".env") && text.contains("db.sqlite"), "{text}");
        assert!(!text.contains("target/"), "only the first `limit`: {text}");
    }

    #[test]
    fn status_v2_counts_ignored_entries() {
        let out = "# branch.oid abc\n# branch.head main\n! .env\n! target/\n? new.rs\n";
        let st = parse_status_v2(out, 0);
        assert_eq!((st.ignored, st.untracked), (2, 1));
        assert_eq!(parse_branch_head(out), (Some("abc".to_owned()), Some("main".to_owned())));
        assert_eq!(
            parse_branch_head("# branch.oid (initial)\n# branch.head (detached)\n"),
            (None, None)
        );
    }

    /// `refs/stash` is shared by every worktree; only this one's count.
    #[test]
    fn only_stashes_made_on_this_worktree_are_counted() {
        let list = "aaa\tWIP on feat/x: aaa msg\n\
                    bbb\tOn feat/x: saved by hand\n\
                    ccc\tWIP on main: ccc other worktree\n\
                    ddd eee\tWIP on (no branch): ddd detached here\n\
                    fff\tWIP on feat/x-longer: fff similar name\n";
        assert_eq!(count_own_stashes(list, Some("zzz"), Some("feat/x")), 2);
        assert_eq!(count_own_stashes(list, Some("ddd"), None), 1, "detached: by HEAD");
        assert_eq!(count_own_stashes(list, Some("ccc"), Some("feat/x")), 3);
        assert_eq!(count_own_stashes("", Some("aaa"), Some("main")), 0);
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

    /// A missing git must say so, and say what version artm needs. This is the
    /// first thing that fails on a fresh machine, so it is the error most worth
    /// getting right.
    #[test]
    fn a_missing_git_binary_is_reported_as_not_found() {
        let git = GitCli { binary: PathBuf::from("/nonexistent/git-does-not-exist") };
        let err = git.version().unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "{err}");
        assert!(err.to_string().contains("2.31"), "names the minimum version: {err}");
    }

    /// Git failing is not the same as git being absent, and the difference
    /// matters to the caller: one is a setup problem, the other is a real
    /// refusal whose stderr explains itself.
    #[test]
    fn a_git_failure_carries_its_stderr() {
        let git = GitCli::new();
        if git.version().is_err() {
            return; // no git here; the version test above covers that case
        }
        let err = git.list_worktrees(Path::new("/nonexistent/definitely-not-a-repo")).unwrap_err();
        match err {
            Error::Subprocess { ref program, ref stderr, .. } => {
                assert!(program.starts_with("git worktree list"), "{program}");
                assert!(!stderr.is_empty(), "stderr must survive the call");
            }
            // A missing directory can surface as an io error before git runs.
            Error::Io(_) | Error::NotFound(_) => {}
            other => panic!("unexpected error: {other}"),
        }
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

    // ---------------------------------------------------------- git parsing
    //
    // These pin the two porcelain formats artm depends on. They are the reason
    // the parsers are separate from the subprocess layer: a format change should
    // fail here, loudly, rather than in a half-built worktree.

    #[test]
    fn worktree_list_reads_path_branch_and_head() {
        let out = "\
worktree /home/u/proj
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /home/u/.local/share/artm/wt/proj/feat-auth
HEAD 2222222222222222222222222222222222222222
branch refs/heads/feat/auth
";
        let got = parse_worktree_list(out);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, PathBuf::from("/home/u/proj"));
        assert_eq!(got[0].1.as_deref(), Some("main"));
        assert_eq!(got[0].2, "1".repeat(40));
        // The slash in the branch name survives; only the path is slugged.
        assert_eq!(got[1].1.as_deref(), Some("feat/auth"));
    }

    #[test]
    fn worktree_list_skips_the_bare_repository() {
        // A bare stanza is the repository, not a worktree. Listing it would make
        // the primary checkout look like something artm could remove.
        let out = "\
worktree /home/u/proj.git
bare

worktree /home/u/wt/feat
HEAD 3333333333333333333333333333333333333333
branch refs/heads/feat
";
        let got = parse_worktree_list(out);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, PathBuf::from("/home/u/wt/feat"));
    }

    #[test]
    fn worktree_list_handles_detached_and_unknown_keys() {
        // `detached` has no branch; `locked`/`prunable` and anything git adds
        // later must not drop the stanza.
        let out = "\
worktree /home/u/wt/detached
HEAD 4444444444444444444444444444444444444444
detached
locked reason here
some-future-key value
";
        let got = parse_worktree_list(out);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, None);
        assert_eq!(got[0].2, "4".repeat(40));
    }

    #[test]
    fn worktree_list_tolerates_a_missing_blank_line() {
        let out = "worktree /a\nHEAD aaaa\nworktree /b\nHEAD bbbb\n";
        let got = parse_worktree_list(out);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].0, PathBuf::from("/b"));
        // The second stanza must not inherit the first one's HEAD.
        assert_eq!(got[1].2, "bbbb");
    }

    #[test]
    fn worktree_list_of_nothing_is_empty_not_an_error() {
        assert!(parse_worktree_list("").is_empty());
    }

    /// The per-file list, against output of each shape git emits. Pinned the
    /// same way the counting parser above is pinned, and for the same reason:
    /// the format is an interface artm does not control.
    #[test]
    fn status_v2_lists_each_file_with_what_happened_to_it() {
        let out = "\
1 .M N... 100644 100644 100644 aaa bbb src/screen.rs
1 A. N... 000000 100644 100644 000 ccc src/new file.rs
1 .D N... 100644 100644 000000 ddd ddd gone.txt
2 R. N... 100644 100644 100644 eee eee R100 after.rs\tbefore.rs
u UU N... 100644 100644 100644 100644 fff ggg hhh clash.rs
? untracked.md
# branch.head main
";
        let files = parse_status_files(out);
        let seen: Vec<(&str, FileKind)> = files.iter().map(|f| (f.path.as_str(), f.kind)).collect();
        assert_eq!(
            seen,
            vec![
                ("src/screen.rs", FileKind::Modified),
                // A space in a path survives, which is the whole reason this
                // parser splits a fixed number of times.
                ("src/new file.rs", FileKind::Added),
                ("gone.txt", FileKind::Deleted),
                // The name it has now, not the one it had.
                ("after.rs", FileKind::Renamed),
                ("clash.rs", FileKind::Conflicted),
                ("untracked.md", FileKind::Untracked),
            ],
            "{files:#?}"
        );
        assert!(files.iter().all(|f| f.lines.is_none()), "a status carries no line counts");
    }

    #[test]
    fn numstat_pairs_paths_with_their_line_counts() {
        let out = "\
227\t12\tcrates/artm-agent/src/screen.rs
-\t-\tlogo.png
3\t0\t{src => lib}/moved.rs
9\t9\told.rs => new.rs
";
        assert_eq!(
            parse_numstat(out),
            vec![
                ("crates/artm-agent/src/screen.rs".to_owned(), Some((227, 12))),
                // A binary file is not zero lines changed; it is no answer.
                ("logo.png".to_owned(), None),
                ("lib/moved.rs".to_owned(), Some((3, 0))),
                ("new.rs".to_owned(), Some((9, 9))),
            ]
        );
    }

    #[test]
    fn status_v2_counts_staged_modified_untracked_and_conflicts() {
        // XY: X is the index state, Y the worktree state. `MM` is both.
        let out = "\
# branch.oid 5555555555555555555555555555555555555555
# branch.head feat/auth
1 M. N... 100644 100644 100644 aaa bbb staged-only.rs
1 .M N... 100644 100644 100644 aaa bbb modified-only.rs
1 MM N... 100644 100644 100644 aaa bbb both.rs
2 R. N... 100644 100644 100644 aaa bbb R100 new.rs\told.rs
u UU N... 100644 100644 100644 100644 aaa bbb ccc conflict.rs
? untracked.rs
? also-untracked.rs
";
        let st = parse_status_v2(out, 1234);
        assert_eq!(st.staged, 3, "M., MM and R. each stage something");
        assert_eq!(st.modified, 2, ".M and MM each dirty the worktree");
        assert_eq!(st.conflicted, 1);
        assert_eq!(st.untracked, 2);
        assert_eq!(st.sampled_ms, 1234);
        assert!(st.is_dirty());
    }

    #[test]
    fn status_v2_reads_ahead_behind_and_upstream() {
        let out = "\
# branch.oid 6666666666666666666666666666666666666666
# branch.head feat
# branch.upstream origin/feat
# branch.ab +3 -2
";
        let st = parse_status_v2(out, 0);
        assert!(st.has_upstream);
        assert_eq!(st.ahead, 3);
        assert_eq!(st.behind, 2);
        assert!(!st.is_dirty());
        assert!(st.has_unpushed_work(), "3 commits ahead of upstream");
    }

    #[test]
    fn status_v2_without_an_upstream_line_has_no_upstream() {
        // git omits `# branch.upstream` entirely rather than emitting an empty
        // value, so absence is the signal. With no upstream, `ahead` is
        // meaningless and `unmerged_commits` is what matters -- and the parser
        // leaves it at zero for the caller to fill from `rev-list`.
        let out = "# branch.oid 7777777777777777777777777777777777777777\n# branch.head solo\n";
        let st = parse_status_v2(out, 0);
        assert!(!st.has_upstream);
        assert_eq!(st.ahead, 0);
        assert!(!st.has_unpushed_work(), "nothing known to be unmerged yet");
    }

    #[test]
    fn status_v2_of_a_clean_tree_is_clean() {
        let out = "# branch.oid 8888888888888888888888888888888888888888\n# branch.head main\n# branch.upstream origin/main\n# branch.ab +0 -0\n";
        let st = parse_status_v2(out, 0);
        assert!(!st.is_dirty());
        assert!(!st.has_unpushed_work());
    }

    /// `Changes` must count every kind of uncommitted work, because a sidebar
    /// that only noticed modified files would say nothing about an agent whose
    /// entire output so far is files it has just written.
    #[test]
    fn changes_count_every_kind_of_uncommitted_work_and_the_commits_too() {
        let out = "\
1 M. N... 100644 100644 100644 aaa bbb staged.rs
1 .M N... 100644 100644 100644 aaa bbb modified.rs
u UU N... 100644 100644 100644 100644 aaa bbb ccc conflict.rs
? untracked.rs
";
        let st = parse_status_v2(out, 0);
        let ch = Changes::of(&st, 2);
        assert_eq!(ch.uncommitted, 4, "staged, modified, conflicted and untracked all count");
        assert_eq!(ch.commits, 2);
        assert!(ch.any());
        assert_eq!(ch.total(), 6);
    }

    /// The one case that must render as nothing at all. A `Changes` that
    /// reports zero is a *sample*, so `any` is false; the "not sampled" case is
    /// the absence of a `Changes`, which this type cannot represent on purpose.
    #[test]
    fn a_sampled_clean_worktree_has_no_changes_and_still_is_an_answer() {
        let ch = Changes::of(&Status::default(), 0);
        assert!(!ch.any());
        assert_eq!(ch.total(), 0);
        assert_eq!(Some(ch).map(|c| c.any()), Some(false), "an answer, unlike None");
    }

    /// A stash and being behind are not things the agent did, and counting
    /// either would send `}` to a worktree whose only news is somebody else's.
    #[test]
    fn a_stash_and_being_behind_are_not_changes() {
        let st = Status { stash_count: 3, behind: 9, has_upstream: true, ..Default::default() };
        assert!(!Changes::of(&st, 0).any());
    }

    /// `MM` is one path with two states, and both are counted. Pinned because
    /// it is the one place the count is deliberately not a path count, and a
    /// future "fix" that dedupes would be changing the contract rather than a
    /// bug.
    #[test]
    fn a_path_both_staged_and_modified_is_counted_twice_on_purpose() {
        let st = parse_status_v2("1 MM N... 100644 100644 100644 aaa bbb both.rs\n", 0);
        assert_eq!(Changes::of(&st, 0).uncommitted, 2);
    }
}
