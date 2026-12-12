//! What the daemon remembers about the worktrees it made.
//!
//! Creating one was wired before any of this existed: `SpawnHarness` called
//! `git worktree add` and recorded the path as the pane's `cwd`, and that was
//! the only trace. It is enough to *work in* a worktree and not enough to
//! reason about one — and `WorktreeId` on `SessionSummary` and `AgentSummary`
//! was therefore always `None`, a field on the wire that had never once
//! carried a value.
//!
//! This table is the missing half. It exists because **removal takes an
//! identity**: `artm-worktree`'s rails are a pure function of a
//! [`artm_worktree::Worktree`] — its origin, its branch, whether git is locking
//! it, when it was last seen — and a path is not an identity. Two branches of
//! one repository have paths that differ by one component, and a daemon that
//! removed by path would be one typo away from removing the wrong one.
//!
//! Nothing here does I/O. The table is a record of what this daemon did, and
//! every question that needs to ask *git* anything is asked by
//! [`crate::remove`], off this thread.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use artm_core::WorktreeId;

/// One worktree this daemon made, and where it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct WorktreeRecord {
    /// The model `artm-worktree`'s rails take. Carried whole rather than
    /// rebuilt at the call site, so the rails see what this daemon recorded
    /// instead of something assembled from fields that drifted apart.
    pub worktree: artm_worktree::Worktree,
    /// The repository `git worktree add` was run in.
    ///
    /// Needed because `git worktree remove` is run in the *repository*, not in
    /// the worktree — removing a directory from inside it is how a shell ends
    /// up with a cwd that no longer exists — and because a worktree does not
    /// name its own origin anywhere artm can read cheaply.
    pub repo: PathBuf,
}

impl WorktreeRecord {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.worktree.path
    }
}

/// Every worktree this daemon knows of.
#[derive(Debug, Clone, Default)]
pub struct WorktreeTable {
    worktrees: BTreeMap<WorktreeId, WorktreeRecord>,
    next_slot: u32,
}

impl WorktreeTable {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint the next worktree id.
    ///
    /// The same discipline as [`crate::runs::RunTable::next_id`], and for a
    /// sharper reason: these ids are what `artm worktree rm` takes. An id that
    /// came to mean a different worktree across a restart would be a removal
    /// request pointed at something the user never looked at.
    pub fn next_id(&mut self) -> WorktreeId {
        let slot = self.next_slot;
        self.next_slot = self.next_slot.saturating_add(1);
        <WorktreeId as artm_core::Key>::from_parts(slot, 1)
    }

    #[must_use]
    pub const fn next_slot(&self) -> u32 {
        self.next_slot
    }

    /// Resume numbering where a previous daemon left off, never backwards.
    pub fn restore_slot(&mut self, slot: u32) {
        self.next_slot = self.next_slot.max(slot);
    }

    pub fn insert(&mut self, record: WorktreeRecord) {
        self.worktrees.insert(record.worktree.id, record);
    }

    #[must_use]
    pub fn get(&self, id: WorktreeId) -> Option<&WorktreeRecord> {
        self.worktrees.get(&id)
    }

    /// Forget one, because it is gone from disk.
    ///
    /// Called when a removal succeeded, and never speculatively: a record
    /// dropped before the removal was confirmed would be a worktree artm had
    /// made and could no longer name.
    pub fn forget(&mut self, id: WorktreeId) -> Option<WorktreeRecord> {
        self.worktrees.remove(&id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.worktrees.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.worktrees.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &WorktreeRecord> {
        self.worktrees.values()
    }

    /// The worktree a path is inside, if this daemon made one.
    ///
    /// Prefix matching on components rather than on strings, so
    /// `/wt/artm-fix` does not match `/wt/artm-fix-2`. That distinction is the
    /// whole reason this is a function rather than a `starts_with` at three
    /// call sites.
    #[must_use]
    pub fn containing(&self, path: &Path) -> Option<&WorktreeRecord> {
        self.worktrees.values().find(|r| is_inside(path, r.path()))
    }
}

/// Whether `path` is `root` or below it, by component.
#[must_use]
pub fn is_inside(path: &Path, root: &Path) -> bool {
    let mut p = path.components();
    for c in root.components() {
        if p.next() != Some(c) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Key, WorkspaceId};
    use artm_worktree::worktree::Origin;

    fn record(table: &mut WorktreeTable, path: &str, branch: &str) -> WorktreeId {
        let id = table.next_id();
        table.insert(WorktreeRecord {
            worktree: artm_worktree::Worktree {
                id,
                workspace: WorkspaceId::from_parts(0, 1),
                path: PathBuf::from(path),
                branch: Some(branch.to_owned()),
                head: String::new(),
                origin: Origin::CreatedByArtm { from_ref: "main".to_owned() },
                locked: false,
                created_ms: 0,
                last_seen_ms: 0,
                status: None,
            },
            repo: PathBuf::from("/repo"),
        });
        id
    }

    #[test]
    fn an_id_is_never_handed_out_twice_even_after_the_worktree_is_forgotten() {
        let mut t = WorktreeTable::new();
        let first = record(&mut t, "/wt/one", "one");
        t.forget(first);
        let second = record(&mut t, "/wt/two", "two");
        assert_ne!(first, second, "an id a user may still be holding must not be reused");
        assert!(t.get(first).is_none());
        assert!(t.get(second).is_some());
    }

    #[test]
    fn restoring_a_slot_never_goes_backwards() {
        let mut t = WorktreeTable::new();
        let _ = record(&mut t, "/wt/one", "one");
        let _ = record(&mut t, "/wt/two", "two");
        t.restore_slot(1);
        assert_eq!(t.next_slot(), 2, "a stale state file must not rewind the counter");
        t.restore_slot(9);
        assert_eq!(t.next_slot(), 9);
    }

    /// The reason `containing` is not a `starts_with`.
    #[test]
    fn a_sibling_whose_name_is_a_prefix_is_not_inside() {
        let mut t = WorktreeTable::new();
        let fix = record(&mut t, "/wt/artm-fix", "fix");
        let _ = record(&mut t, "/wt/artm-fix-2", "fix-2");

        assert_eq!(
            t.containing(Path::new("/wt/artm-fix/crates/artmd")).map(|r| r.worktree.id),
            Some(fix),
            "a path below a worktree is inside it"
        );
        assert!(
            t.containing(Path::new("/wt/artm-fix-2")).is_some(),
            "and the sibling is found as itself"
        );
        assert!(
            !is_inside(Path::new("/wt/artm-fix-2"), Path::new("/wt/artm-fix")),
            "and a sibling whose name starts with the same text is not"
        );
    }

    #[test]
    fn a_path_outside_every_worktree_belongs_to_none_of_them() {
        let mut t = WorktreeTable::new();
        let _ = record(&mut t, "/wt/one", "one");
        assert!(t.containing(Path::new("/home/fey/Programming/artm")).is_none());
    }
}
