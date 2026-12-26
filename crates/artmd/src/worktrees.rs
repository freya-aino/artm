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
    /// What the last sample said, and `None` while nobody has asked.
    ///
    /// **Unknown is not clean.** A record that has never been sampled carries
    /// `None`, a worktree git could not be asked about keeps whatever it last
    /// carried, and only a successful sample ever writes a number here. The
    /// listing omits a `None` entirely, so there is no way for the absence of
    /// an answer to arrive at a client looking like an answer.
    pub changes: Option<artm_worktree::Changes>,
    /// When the last sample *finished*, for the debounce in
    /// [`crate::changes::POLL_INTERVAL_MS`]. Measured at the finish rather than
    /// at the start, so a slow sample lengthens the gap after it instead of
    /// being asked for again the moment it lands.
    pub sampled_ms: u64,
    /// Whether a sample is out. The one case where asking again is worst is a
    /// sample that is slow, so this is what stops it.
    pub sampling: bool,
}

impl WorktreeRecord {
    /// A record of a worktree that has just been made, with nothing sampled.
    #[must_use]
    pub const fn new(worktree: artm_worktree::Worktree, repo: PathBuf) -> Self {
        Self { worktree, repo, changes: None, sampled_ms: 0, sampling: false }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.worktree.path
    }

    /// Whether this worktree is due a sample at `now_ms`.
    ///
    /// Pure, so the whole poll policy is testable without a repository, a clock
    /// or a thread. A record sampled at 0 that has never been sampled is due,
    /// which is what makes the first sweep after a client attaches do work.
    #[must_use]
    pub const fn due(&self, now_ms: u64, interval_ms: u64) -> bool {
        if self.sampling {
            return false;
        }
        if self.changes.is_none() && self.sampled_ms == 0 {
            return true;
        }
        now_ms.saturating_sub(self.sampled_ms) >= interval_ms
    }
}

/// Every worktree this daemon knows of.
#[derive(Debug, Clone, Default)]
pub struct WorktreeTable {
    worktrees: BTreeMap<WorktreeId, WorktreeRecord>,
    next_slot: u32,
    /// The last id a sweep took, so the next one starts after it. See
    /// [`Self::due_for_sampling`].
    sample_cursor: Option<WorktreeId>,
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

    /// Take up to `max` worktrees that are due a sample, and mark them out.
    ///
    /// The whole poll policy, as a pure function of the table and a clock
    /// reading: who is due, how many go at once, and the flag that stops a slow
    /// one being asked twice. Marking them here rather than at the call site is
    /// deliberate — a caller that forgot would turn the cap into a cap per
    /// *tick* on a queue that never drains.
    ///
    /// Round-robin by id. `BTreeMap` iterates in id order and the cap would
    /// otherwise always take the same low ids, so the cursor moves past
    /// whatever was taken and wraps: with forty worktrees and a cap of four,
    /// the fortieth is sampled on the tenth sweep rather than never.
    pub fn due_for_sampling(
        &mut self,
        now_ms: u64,
        interval_ms: u64,
        max: usize,
    ) -> Vec<crate::changes::Job> {
        if max == 0 {
            return Vec::new();
        }
        let ids: Vec<WorktreeId> = self.worktrees.keys().copied().collect();
        let start = self.sample_cursor.and_then(|c| ids.iter().position(|id| *id > c)).unwrap_or(0);
        let mut jobs = Vec::new();
        for i in 0..ids.len() {
            let id = ids[(start + i) % ids.len()];
            let Some(r) = self.worktrees.get_mut(&id) else { continue };
            if !r.due(now_ms, interval_ms) {
                continue;
            }
            r.sampling = true;
            jobs.push(crate::changes::Job {
                worktree: id,
                path: r.worktree.path.clone(),
                repo: r.repo.clone(),
                // The base is the ref artm branched from, and it exists only
                // for a worktree artm made. An adopted one gets `None`, which
                // the backend reads as "count against no remote" rather than
                // as a guess at what somebody branched from.
                base: match &r.worktree.origin {
                    artm_worktree::Origin::CreatedByArtm { from_ref } => Some(from_ref.clone()),
                    artm_worktree::Origin::Adopted | artm_worktree::Origin::PrimaryRepo => None,
                },
            });
            self.sample_cursor = Some(id);
            if jobs.len() >= max {
                break;
            }
        }
        jobs
    }

    /// Absorb a finished sample.
    ///
    /// A failed sample clears `sampling` and updates `sampled_ms` without
    /// touching `changes`: the next sweep may try again after the debounce, and
    /// in the meantime whatever was last known stays. Overwriting it with `None`
    /// would make one unreadable moment erase a fact that is still true.
    pub fn sampled(&mut self, sample: crate::changes::Sample, now_ms: u64) {
        let Some(r) = self.worktrees.get_mut(&sample.worktree) else {
            // The worktree was removed while its sample was out, which is the
            // ordinary race rather than a fault.
            return;
        };
        r.sampling = false;
        r.sampled_ms = now_ms;
        if let Some(changes) = sample.changes {
            r.changes = Some(changes);
        }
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
        table.insert(WorktreeRecord::new(
            artm_worktree::Worktree {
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
            PathBuf::from("/repo"),
        ));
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

    // ---- the poll policy ----

    const INTERVAL: u64 = crate::changes::POLL_INTERVAL_MS;

    /// The first sweep after a client turns up must do work, or the sidebar
    /// stays blank until fifteen seconds after the daemon started.
    #[test]
    fn a_worktree_nobody_has_sampled_is_due_at_once() {
        let mut t = WorktreeTable::new();
        let id = record(&mut t, "/wt/one", "one");
        let jobs = t.due_for_sampling(0, INTERVAL, 4);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].worktree, id);
        assert_eq!(
            jobs[0].base.as_deref(),
            Some("main"),
            "the base is the ref artm branched from, not a guess"
        );
    }

    /// The debounce, and the flag under it. A sample that is slow is exactly
    /// the case where asking again is worst, so an outstanding one is never
    /// asked twice -- and a finished one waits out the interval.
    #[test]
    fn an_outstanding_sample_is_never_asked_twice_and_a_finished_one_waits() {
        let mut t = WorktreeTable::new();
        let id = record(&mut t, "/wt/one", "one");

        assert_eq!(t.due_for_sampling(0, INTERVAL, 4).len(), 1);
        assert!(t.due_for_sampling(0, INTERVAL, 4).is_empty(), "it is still out");
        assert!(
            t.due_for_sampling(INTERVAL * 10, INTERVAL, 4).is_empty(),
            "and time passing does not make an outstanding sample askable again"
        );

        t.sampled(
            crate::changes::Sample {
                worktree: id,
                changes: Some(artm_worktree::Changes { uncommitted: 2, commits: 0 }),
            },
            1_000,
        );
        assert!(t.due_for_sampling(1_000, INTERVAL, 4).is_empty(), "inside the debounce");
        assert_eq!(
            t.due_for_sampling(1_000 + INTERVAL, INTERVAL, 4).len(),
            1,
            "and due again once it has passed"
        );
    }

    /// The cap is per sweep and the cursor is what keeps it from being a cap on
    /// which worktrees are ever sampled at all.
    #[test]
    fn the_cap_spreads_the_work_across_sweeps_rather_than_starving_the_last_one() {
        let mut t = WorktreeTable::new();
        let ids: Vec<WorktreeId> =
            (0..10).map(|i| record(&mut t, &format!("/wt/w{i}"), &format!("w{i}"))).collect();

        let mut taken: Vec<WorktreeId> = Vec::new();
        for _ in 0..3 {
            let jobs = t.due_for_sampling(0, INTERVAL, 4);
            assert!(jobs.len() <= 4, "the cap is a cap: {}", jobs.len());
            taken.extend(jobs.iter().map(|j| j.worktree));
        }
        assert_eq!(taken.len(), 10, "every worktree went out within three sweeps");
        for id in ids {
            assert!(taken.contains(&id), "{id} starved");
        }
    }

    /// A failed sample must not overwrite what was last known with nothing, and
    /// must not leave the flag set: one unreadable moment would otherwise erase
    /// a fact that is still true, or stop the worktree being asked about ever
    /// again.
    #[test]
    fn a_failed_sample_keeps_the_last_answer_and_clears_the_flag() {
        let mut t = WorktreeTable::new();
        let id = record(&mut t, "/wt/one", "one");
        let _ = t.due_for_sampling(0, INTERVAL, 4);
        t.sampled(
            crate::changes::Sample {
                worktree: id,
                changes: Some(artm_worktree::Changes { uncommitted: 4, commits: 1 }),
            },
            0,
        );

        let _ = t.due_for_sampling(INTERVAL, INTERVAL, 4);
        t.sampled(crate::changes::Sample { worktree: id, changes: None }, INTERVAL);
        let r = t.get(id).expect("still recorded");
        assert_eq!(
            r.changes,
            Some(artm_worktree::Changes { uncommitted: 4, commits: 1 }),
            "the last answer stands"
        );
        assert!(!r.sampling, "and the worktree may be asked about again");
    }

    /// A worktree removed while its sample was out. The ordinary race, and it
    /// must not panic or resurrect a record this daemon has forgotten.
    #[test]
    fn a_sample_for_a_worktree_that_has_gone_is_dropped() {
        let mut t = WorktreeTable::new();
        let id = record(&mut t, "/wt/one", "one");
        let _ = t.due_for_sampling(0, INTERVAL, 4);
        t.forget(id);
        t.sampled(
            crate::changes::Sample {
                worktree: id,
                changes: Some(artm_worktree::Changes { uncommitted: 9, commits: 9 }),
            },
            0,
        );
        assert!(t.get(id).is_none(), "a forgotten worktree stays forgotten");
    }

    /// An adopted worktree has no recorded base, and inventing one would be a
    /// heuristic. `None` is what the backend reads as "count against no
    /// remote".
    #[test]
    fn an_adopted_worktree_is_sampled_with_no_base_ref() {
        let mut t = WorktreeTable::new();
        let id = t.next_id();
        t.insert(WorktreeRecord::new(
            artm_worktree::Worktree {
                id,
                workspace: WorkspaceId::from_parts(0, 1),
                path: PathBuf::from("/wt/adopted"),
                branch: Some("somebody-elses".to_owned()),
                head: String::new(),
                origin: Origin::Adopted,
                locked: false,
                created_ms: 0,
                last_seen_ms: 0,
                status: None,
            },
            PathBuf::from("/repo"),
        ));
        let jobs = t.due_for_sampling(0, INTERVAL, 4);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].base, None);
    }
}
