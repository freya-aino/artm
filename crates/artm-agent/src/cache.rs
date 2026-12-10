//! Agent caches.
//!
//! The stance that shapes everything here: **artm tracks only what it created or
//! was told to manage, and reports everything else.** An agent's `.claude`
//! directory is memory, not garbage; `~/.cache/uv` belongs to uv. Deleting either
//! because it looked big would be worse than leaving the disk full.
//!
//! The sharing verdict is **redirect, don't link**: point a tool at a shared
//! store with its own environment variable and it keeps its own locking, nothing
//! on the filesystem is tricked, and unsetting the variable undoes it. Symlink
//! and hardlink strategies exist but are opt-in behind `allow_unsafe_share`,
//! because a tool that writes in place will corrupt the donor. Overlayfs and bind
//! mounts are out of scope: they need privileges, and a multiplexer should not be
//! mounting filesystems. See ADR-0009.
//!
//! As with worktrees, the GC rails are pure logic and fully implemented; the
//! filesystem walk is not yet.

use std::path::{Path, PathBuf};

use artm_config::schema::{CacheRule, CacheScope, CacheTier, ShareStrategy};
use artm_core::{CacheRootId, Error, Result, WorkspaceId, WorktreeId};
use serde::{Deserialize, Serialize};

/// What a measurement found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Measure {
    /// Sum of file sizes.
    pub apparent: u64,
    /// Blocks actually occupied, counting each inode once — so a hardlink farm
    /// is not double-counted.
    pub disk: u64,
    pub files: u64,
    pub dirs: u64,
    /// Newest mtime found. The `last_used` proxy, because `atime` is unreliable
    /// under `relatime`.
    pub max_mtime_ms: u64,
    pub sampled_ms: u64,
    /// True when the walk hit its depth or time budget, so the numbers are a
    /// lower bound rather than the truth.
    pub partial: bool,
}

impl Measure {
    /// Bytes saved by hardlinking, as a difference between the two totals.
    #[must_use]
    pub const fn dedup_saved(&self) -> u64 {
        self.apparent.saturating_sub(self.disk)
    }
}

/// A cache directory artm knows about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheRoot {
    pub id: CacheRootId,
    pub workspace: WorkspaceId,
    pub path: PathBuf,
    /// Which discovery rule matched.
    pub class: String,
    pub scope: CacheScope,
    pub worktree: Option<WorktreeId>,
    pub tier: CacheTier,
    pub strategy: Option<ShareStrategy>,
    #[serde(skip)]
    pub measured: Option<Measure>,
}

/// Why a GC candidate was refused.
///
/// One variant per numbered rail in `docs/spec/14-cache.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GcRefusal {
    /// Rule 1: the tier does not permit deletion.
    TierForbids { tier: CacheTier },
    /// Rule 1: an `Observed` path needs an explicit per-path confirmation.
    NeedsExplicitConsent,
    /// Rule 2: the rule's marker file is gone, so this may not be what it looks
    /// like — a `target` directory with no sibling manifest is not a build cache.
    MarkerMissing { marker: String },
    /// Rule 3: outside everywhere artm is allowed to delete.
    OutsideManagedRoots,
    /// Rule 3: on the hard denylist.
    DenylistedPath { reason: String },
    /// Rule 4: git tracks it. Someone committed their `target/`, and that is
    /// their business.
    GitTracked,
    /// Rule 5: a symlink, or it would cross a filesystem boundary.
    UnsafeTraversal { reason: String },
    /// Rule 6: a live run is working in there.
    InUse { detail: String },
    /// Rule 7: too new or too small to be worth it.
    BelowThreshold { age_ms: u64, min_age_ms: u64, bytes: u64, min_bytes: u64 },
    /// Rule 7: one of the N most recently used of its class.
    KeptAsRecent { keep_last: u32 },
    /// Rule 8: the trash is on another filesystem, so the rename-first step
    /// cannot be atomic.
    TrashOnOtherDevice,
    /// Never measured, so there is no basis for a decision.
    NotMeasured,
}

impl std::fmt::Display for GcRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TierForbids { tier } => {
                write!(f, "tier is {tier:?}; artm only ever deletes what it manages")
            }
            Self::NeedsExplicitConsent => {
                f.write_str("discovered rather than created by artm; confirm this path explicitly")
            }
            Self::MarkerMissing { marker } => {
                write!(f, "marker {marker} is missing, so this may not be what it looks like")
            }
            Self::OutsideManagedRoots => {
                f.write_str("outside every workspace, worktree and artm cache root")
            }
            Self::DenylistedPath { reason } => write!(f, "denylisted path: {reason}"),
            Self::GitTracked => f.write_str("tracked by git; someone committed this deliberately"),
            Self::UnsafeTraversal { reason } => write!(f, "unsafe to walk: {reason}"),
            Self::InUse { detail } => write!(f, "in use: {detail}"),
            Self::BelowThreshold { age_ms, min_age_ms, bytes, min_bytes } => write!(
                f,
                "{} MiB and {} days old, below the {} MiB / {} day threshold",
                bytes / 1_048_576,
                age_ms / 86_400_000,
                min_bytes / 1_048_576,
                min_age_ms / 86_400_000
            ),
            Self::KeptAsRecent { keep_last } => {
                write!(f, "among the {keep_last} most recently used of its class")
            }
            Self::TrashOnOtherDevice => {
                f.write_str("the trash directory is on another filesystem, so a safe rename is impossible")
            }
            Self::NotMeasured => f.write_str("never measured, so there is no basis to delete it"),
        }
    }
}

/// What the caller knows when deciding.
#[derive(Debug, Clone)]
pub struct GcContext<'a> {
    pub root: &'a CacheRoot,
    pub rule: &'a CacheRule,
    /// The rule's marker file currently exists.
    pub marker_present: bool,
    /// Inside a registered workspace, worktree, or artm's own cache root.
    pub inside_managed_root: bool,
    /// Git tracks this path (as opposed to ignoring it).
    pub git_tracked: bool,
    /// The path or an ancestor is a symlink.
    pub is_symlink: bool,
    /// Walking it would cross a filesystem boundary.
    pub crosses_device: bool,
    /// The trash directory is on the same device, so `renameat` can be atomic.
    pub trash_same_device: bool,
    /// A live run whose cwd or process is inside.
    pub in_use_by: Option<String>,
    /// Rank among its class by recency, 0 being most recent.
    pub recency_rank: u32,
    /// The user named this exact path.
    pub explicit_consent: bool,
    pub now_ms: u64,
}

/// Paths artm will never delete inside, whatever any rule says.
const DENYLIST_COMPONENTS: &[&str] = &[".git", ".ssh", ".gnupg"];

/// Minimum path depth, as for worktrees.
const MIN_PATH_DEPTH: usize = 3;

fn denylisted(path: &Path) -> Option<GcRefusal> {
    if !path.is_absolute() {
        return Some(GcRefusal::DenylistedPath { reason: "not an absolute path".into() });
    }
    if path.components().any(|c| c.as_os_str() == "..") {
        return Some(GcRefusal::DenylistedPath { reason: "contains a `..` component".into() });
    }
    let depth = path.components().filter(|c| matches!(c, std::path::Component::Normal(_))).count();
    if depth < MIN_PATH_DEPTH {
        return Some(GcRefusal::DenylistedPath {
            reason: format!("only {depth} components deep"),
        });
    }
    for bad in DENYLIST_COMPONENTS {
        if path.components().any(|c| c.as_os_str() == *bad) {
            return Some(GcRefusal::DenylistedPath { reason: format!("inside {bad}") });
        }
    }
    for root in ["/", "/usr", "/etc", "/var", "/bin", "/lib", "/boot", "/nix"] {
        if path == Path::new(root) {
            return Some(GcRefusal::DenylistedPath { reason: format!("{root} itself") });
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if path == Path::new(&home) {
            return Some(GcRefusal::DenylistedPath { reason: "this is $HOME".into() });
        }
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        if path.starts_with(Path::new(&config)) {
            return Some(GcRefusal::DenylistedPath { reason: "inside the config directory".into() });
        }
    }
    None
}

/// Decide whether a cache may be collected.
///
/// Returns every reason it may not. An empty list means it may be moved to the
/// trash — never unlinked directly, so `artm cache restore` can undo it.
#[must_use]
pub fn check_collectable(ctx: &GcContext<'_>) -> Vec<GcRefusal> {
    let mut refusals = Vec::new();
    let root = ctx.root;

    // Rule 1: tier.
    match root.tier {
        CacheTier::Reported => refusals.push(GcRefusal::TierForbids { tier: root.tier }),
        CacheTier::Observed if !ctx.explicit_consent => {
            refusals.push(GcRefusal::NeedsExplicitConsent);
        }
        _ => {}
    }

    // Rule 2: the marker must still be there.
    if !ctx.marker_present {
        if let Some(marker) = &ctx.rule.marker {
            refusals.push(GcRefusal::MarkerMissing { marker: marker.clone() });
        }
    }

    // Rule 3: location.
    if !ctx.inside_managed_root {
        refusals.push(GcRefusal::OutsideManagedRoots);
    }
    if let Some(r) = denylisted(&root.path) {
        refusals.push(r);
    }

    // Rule 4: git-tracked content is never garbage.
    if ctx.git_tracked {
        refusals.push(GcRefusal::GitTracked);
    }

    // Rule 5: traversal safety.
    if ctx.is_symlink {
        refusals.push(GcRefusal::UnsafeTraversal { reason: "the path is a symlink".into() });
    }
    if ctx.crosses_device {
        refusals.push(GcRefusal::UnsafeTraversal {
            reason: "walking it would cross a filesystem boundary".into(),
        });
    }

    // Rule 6: liveness.
    if let Some(detail) = &ctx.in_use_by {
        refusals.push(GcRefusal::InUse { detail: detail.clone() });
    }

    // Rule 7: thresholds. Both must be satisfied, not either.
    match root.measured {
        None => refusals.push(GcRefusal::NotMeasured),
        Some(m) => {
            let age = ctx.now_ms.saturating_sub(m.max_mtime_ms);
            let min_age = ctx.rule.gc.min_age.as_millis();
            let min_bytes = ctx.rule.gc.min_size.0;
            if age < min_age || m.disk < min_bytes {
                refusals.push(GcRefusal::BelowThreshold {
                    age_ms: age,
                    min_age_ms: min_age,
                    bytes: m.disk,
                    min_bytes,
                });
            }
        }
    }
    if ctx.recency_rank < ctx.rule.gc.keep_last {
        refusals.push(GcRefusal::KeptAsRecent { keep_last: ctx.rule.gc.keep_last });
    }

    // Rule 8: trash-first requires a same-device rename.
    if !ctx.trash_same_device {
        refusals.push(GcRefusal::TrashOnOtherDevice);
    }

    refusals
}

/// A proposal the user is shown before anything is deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcProposal {
    pub path: PathBuf,
    pub class: String,
    pub tier: CacheTier,
    pub disk_bytes: u64,
    pub age_ms: u64,
    pub reason: String,
}

/// Build proposals from the candidates that passed every rail.
///
/// GC is only ever *proposed* automatically. Even with `cache.autogc = true` it
/// is confined to the `Managed` tier.
#[must_use]
pub fn propose(candidates: &[(CacheRoot, CacheRule, u64)], now_ms: u64) -> Vec<GcProposal> {
    candidates
        .iter()
        .filter_map(|(root, rule, age)| {
            let m = root.measured?;
            Some(GcProposal {
                path: root.path.clone(),
                class: rule.class.clone(),
                tier: root.tier,
                disk_bytes: m.disk,
                age_ms: *age,
                reason: if root.tier == CacheTier::Managed {
                    "managed and past its thresholds".to_owned()
                } else {
                    "confirmed explicitly".to_owned()
                },
            })
        })
        .filter(|_| now_ms > 0)
        .collect()
}

/// The environment variable that redirects a class of cache to a shared store.
///
/// The preferred strategy: the tool keeps its own locking and the change is
/// reversible by unsetting a variable.
#[must_use]
pub fn redirect_env(strategy: &ShareStrategy, store_root: &Path) -> Option<(String, PathBuf)> {
    match strategy {
        ShareStrategy::EnvRedirect { var, store } => {
            Some((var.clone(), store_root.join(store)))
        }
        _ => None,
    }
}

/// Measuring and collecting caches.
///
/// A trait so the rails above are testable against scripted state.
pub trait CacheBackend: std::fmt::Debug {
    /// Walk a directory, counting each inode once.
    ///
    /// Must use `O_NOFOLLOW` at every level and must not cross `st_dev`.
    fn measure(&self, path: &Path, max_depth: u32) -> Result<Measure>;
    /// Move a directory into the trash with a same-device rename, returning the
    /// trash id. Never unlinks directly, so a mistake is recoverable.
    fn trash(&self, path: &Path, trash_dir: &Path) -> Result<String>;
    fn restore(&self, trash_id: &str, trash_dir: &Path) -> Result<PathBuf>;
    /// Delete trashed entries older than the TTL.
    fn sweep(&self, trash_dir: &Path, ttl_ms: u64, now_ms: u64) -> Result<u64>;
}

/// Not yet implemented; reports rather than panicking.
#[derive(Debug, Default)]
pub struct FsCacheBackend;

fn not_yet(what: &str) -> Error {
    Error::Unsupported(format!("{what} is specified but not yet implemented"))
}

impl CacheBackend for FsCacheBackend {
    fn measure(&self, _path: &Path, _max_depth: u32) -> Result<Measure> {
        Err(not_yet("cache measurement (statx walk)"))
    }

    fn trash(&self, _path: &Path, _trash_dir: &Path) -> Result<String> {
        Err(not_yet("cache trash"))
    }

    fn restore(&self, _trash_id: &str, _trash_dir: &Path) -> Result<PathBuf> {
        Err(not_yet("cache restore"))
    }

    fn sweep(&self, _trash_dir: &Path, _ttl_ms: u64, _now_ms: u64) -> Result<u64> {
        Err(not_yet("trash sweep"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_config::schema::{Bytes, CacheGcRule, Millis};
    use artm_core::Key;

    const DAY: u64 = 86_400_000;

    fn rule() -> CacheRule {
        CacheRule {
            class: "rust_target".into(),
            matcher: "dir:target".into(),
            marker: Some("file:../Cargo.toml".into()),
            scope: CacheScope::Worktree,
            tier: CacheTier::Observed,
            share: None,
            gc: CacheGcRule {
                min_age: Millis(14 * DAY),
                min_size: Bytes(1024 * 1024 * 1024),
                keep_last: 1,
            },
        }
    }

    fn root(tier: CacheTier) -> CacheRoot {
        CacheRoot {
            id: CacheRootId::from_parts(1, 1),
            workspace: WorkspaceId::from_parts(1, 1),
            path: PathBuf::from("/home/u/.cache/artm/shared/proj/cargo-target"),
            class: "rust_target".into(),
            scope: CacheScope::Shared,
            worktree: None,
            tier,
            strategy: None,
            measured: Some(Measure {
                apparent: 12 * 1024 * 1024 * 1024,
                disk: 12 * 1024 * 1024 * 1024,
                files: 50_000,
                dirs: 2_000,
                max_mtime_ms: 0,
                sampled_ms: 0,
                partial: false,
            }),
        }
    }

    fn ctx<'a>(root: &'a CacheRoot, rule: &'a CacheRule) -> GcContext<'a> {
        GcContext {
            root,
            rule,
            marker_present: true,
            inside_managed_root: true,
            git_tracked: false,
            is_symlink: false,
            crosses_device: false,
            trash_same_device: true,
            in_use_by: None,
            // Past keep_last, so not protected as recent.
            recency_rank: 5,
            explicit_consent: true,
            now_ms: 30 * DAY,
        }
    }

    #[test]
    fn a_managed_stale_large_cache_may_be_collected() {
        let r = root(CacheTier::Managed);
        let rl = rule();
        let refusals = check_collectable(&ctx(&r, &rl));
        assert!(refusals.is_empty(), "expected collectable, got {refusals:?}");
    }

    /// The central stance: agent memory and other tools' caches are reported,
    /// never deleted.
    #[test]
    fn the_reported_tier_is_never_collectable() {
        let r = root(CacheTier::Reported);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.explicit_consent = true;
        let refusals = check_collectable(&c);
        assert!(
            refusals.iter().any(|x| matches!(x, GcRefusal::TierForbids { .. })),
            "even with consent, Reported must be refused: {refusals:?}"
        );
    }

    #[test]
    fn an_observed_cache_needs_explicit_consent() {
        let r = root(CacheTier::Observed);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.explicit_consent = false;
        assert!(
            check_collectable(&c).iter().any(|x| *x == GcRefusal::NeedsExplicitConsent)
        );
        c.explicit_consent = true;
        assert!(check_collectable(&c).is_empty(), "consent should unlock it");
    }

    /// A `target` directory with no sibling manifest is not a build cache.
    #[test]
    fn a_missing_marker_blocks_collection() {
        let r = root(CacheTier::Managed);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.marker_present = false;
        let refusals = check_collectable(&c);
        assert!(refusals.iter().any(|x| matches!(x, GcRefusal::MarkerMissing { .. })));
        assert!(refusals[0].to_string().contains("may not be what it looks like"));
    }

    #[test]
    fn git_tracked_paths_are_never_collected() {
        let r = root(CacheTier::Managed);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.git_tracked = true;
        assert!(check_collectable(&c).iter().any(|x| *x == GcRefusal::GitTracked));
    }

    #[test]
    fn dangerous_paths_are_denylisted() {
        let rl = rule();
        for (path, why) in [
            ("/", "root"),
            ("/usr", "a system directory"),
            ("/home", "too shallow"),
            ("/home/u/proj/.git/objects", "inside .git"),
            ("/home/u/.ssh/keys", "inside .ssh"),
            ("relative", "not absolute"),
            ("/home/u/../../etc", "a traversal"),
        ] {
            let mut r = root(CacheTier::Managed);
            r.path = PathBuf::from(path);
            let refusals = check_collectable(&ctx(&r, &rl));
            assert!(
                refusals.iter().any(|x| matches!(x, GcRefusal::DenylistedPath { .. })),
                "{path} ({why}) must be refused, got {refusals:?}"
            );
        }
    }

    #[test]
    fn symlinks_and_device_crossings_are_refused() {
        let r = root(CacheTier::Managed);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.is_symlink = true;
        assert!(check_collectable(&c).iter().any(|x| matches!(x, GcRefusal::UnsafeTraversal { .. })));

        let mut c = ctx(&r, &rl);
        c.crosses_device = true;
        assert!(check_collectable(&c).iter().any(|x| matches!(x, GcRefusal::UnsafeTraversal { .. })));
    }

    #[test]
    fn a_cache_in_use_by_a_live_run_is_refused() {
        let r = root(CacheTier::Managed);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.in_use_by = Some("run 55 (claude) cwd".into());
        let refusals = check_collectable(&c);
        assert!(refusals.iter().any(|x| matches!(x, GcRefusal::InUse { .. })));
        assert!(refusals[0].to_string().contains("run 55"));
    }

    /// Both thresholds must be met, not either.
    #[test]
    fn age_and_size_thresholds_must_both_be_satisfied() {
        let rl = rule();

        // Big enough but too new.
        let mut r = root(CacheTier::Managed);
        if let Some(m) = &mut r.measured {
            m.max_mtime_ms = 29 * DAY;
        }
        assert!(
            check_collectable(&ctx(&r, &rl))
                .iter()
                .any(|x| matches!(x, GcRefusal::BelowThreshold { .. })),
            "a cache used yesterday must not be collected"
        );

        // Old enough but too small.
        let mut r = root(CacheTier::Managed);
        if let Some(m) = &mut r.measured {
            m.disk = 1024;
        }
        assert!(
            check_collectable(&ctx(&r, &rl))
                .iter()
                .any(|x| matches!(x, GcRefusal::BelowThreshold { .. })),
            "reclaiming a kilobyte is not worth the risk"
        );
    }

    #[test]
    fn the_most_recent_instances_of_a_class_are_kept() {
        let r = root(CacheTier::Managed);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.recency_rank = 0;
        assert!(
            check_collectable(&c).iter().any(|x| matches!(x, GcRefusal::KeptAsRecent { .. })),
            "keep_last must protect the newest"
        );
    }

    /// Trash-first is what makes a mistake recoverable, so it is a precondition
    /// rather than a nicety.
    #[test]
    fn a_trash_on_another_filesystem_blocks_collection() {
        let r = root(CacheTier::Managed);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.trash_same_device = false;
        assert!(check_collectable(&c).iter().any(|x| *x == GcRefusal::TrashOnOtherDevice));
    }

    #[test]
    fn an_unmeasured_cache_is_not_collectable() {
        let mut r = root(CacheTier::Managed);
        r.measured = None;
        let rl = rule();
        assert!(check_collectable(&ctx(&r, &rl)).iter().any(|x| *x == GcRefusal::NotMeasured));
    }

    #[test]
    fn a_cache_outside_every_managed_root_is_refused() {
        let r = root(CacheTier::Managed);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.inside_managed_root = false;
        assert!(check_collectable(&c).iter().any(|x| *x == GcRefusal::OutsideManagedRoots));
    }

    #[test]
    fn hardlink_savings_are_reported_as_a_difference() {
        let m = Measure { apparent: 1000, disk: 400, ..Default::default() };
        assert_eq!(m.dedup_saved(), 600);
        let no_links = Measure { apparent: 400, disk: 400, ..Default::default() };
        assert_eq!(no_links.dedup_saved(), 0);
    }

    #[test]
    fn env_redirection_resolves_a_store_path() {
        let s = ShareStrategy::EnvRedirect {
            var: "CARGO_TARGET_DIR".into(),
            store: "shared/proj/cargo-target".into(),
        };
        let (var, path) = redirect_env(&s, Path::new("/home/u/.cache/artm")).unwrap();
        assert_eq!(var, "CARGO_TARGET_DIR");
        assert_eq!(path, PathBuf::from("/home/u/.cache/artm/shared/proj/cargo-target"));

        // Linking strategies are not redirections.
        assert!(redirect_env(&ShareStrategy::Hardlink, Path::new("/x")).is_none());
        assert!(redirect_env(&ShareStrategy::None, Path::new("/x")).is_none());
    }

    #[test]
    fn proposals_carry_what_the_user_needs_to_decide() {
        let r = root(CacheTier::Managed);
        let props = propose(&[(r, rule(), 20 * DAY)], 30 * DAY);
        assert_eq!(props.len(), 1);
        let p = &props[0];
        assert_eq!(p.class, "rust_target");
        assert_eq!(p.disk_bytes, 12 * 1024 * 1024 * 1024);
        assert!(!p.reason.is_empty(), "a proposal must say why");
    }

    #[test]
    fn unimplemented_backend_methods_report_rather_than_panic() {
        let b = FsCacheBackend;
        let err = b.measure(Path::new("/tmp"), 4).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)));
        assert!(b.trash(Path::new("/tmp/x"), Path::new("/tmp/t")).is_err());
        assert!(b.sweep(Path::new("/tmp/t"), 1000, 2000).is_err());
    }

    /// Every refusal must be explicable, since the user has to act on it.
    #[test]
    fn every_refusal_explains_itself() {
        let r = root(CacheTier::Reported);
        let rl = rule();
        let mut c = ctx(&r, &rl);
        c.marker_present = false;
        c.git_tracked = true;
        c.is_symlink = true;
        c.in_use_by = Some("x".into());
        c.trash_same_device = false;
        c.inside_managed_root = false;
        let refusals = check_collectable(&c);
        assert!(refusals.len() >= 6, "expected the whole picture: {refusals:?}");
        for r in &refusals {
            assert!(!r.to_string().is_empty(), "{r:?} has no explanation");
        }
    }
}
