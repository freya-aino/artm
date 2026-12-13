//! `GitCli` against a real `git`, in a throwaway repository.
//!
//! The unit tests in `worktree.rs` pin the porcelain formats; these check that
//! artm's invocations are the right ones, which no amount of parser testing can
//! tell you. Every test skips cleanly when `git` is absent so the suite stays
//! runnable on a machine without it.

use std::path::{Path, PathBuf};
use std::process::Command;

use artm_worktree::worktree::{GitBackend, GitCli};

/// A unique scratch directory, removed on drop even if a test fails.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        // Nanos plus pid: unique enough for concurrent test binaries, and no
        // dependency on a tempdir crate.
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("artm-git-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).expect("create scratch dir");
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A repository with one commit on `main`, or `None` when git is unusable.
fn repo(tag: &str) -> Option<(Scratch, PathBuf, GitCli)> {
    let git = GitCli::new();
    git.version().ok()?;

    let s = Scratch::new(tag);
    let repo = s.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let run = |args: &[&str]| {
        let ok = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("run git")
            .status
            .success();
        assert!(ok, "git {args:?} failed during setup");
    };
    run(&["init", "-q", "-b", "main", "."]);
    run(&["config", "user.email", "artm@test.invalid"]);
    run(&["config", "user.name", "artm test"]);
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    run(&["add", "a.txt"]);
    run(&["commit", "-qm", "init"]);

    Some((s, repo, git))
}

#[test]
fn version_parses_and_is_new_enough() {
    let Some((_s, _repo, git)) = repo("version") else { return };
    let v = git.version().expect("git --version");
    let parsed = artm_worktree::worktree::parse_git_version(&v)
        .unwrap_or_else(|| panic!("unparseable version {v:?}"));
    assert!(
        artm_worktree::worktree::git_version_ok(parsed),
        "artm needs git >= 2.31, found {parsed:?}"
    );
}

#[test]
fn a_fresh_repo_lists_exactly_itself() {
    let Some((_s, repo, git)) = repo("list-self") else { return };
    let got = git.list_worktrees(&repo).expect("list");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].1.as_deref(), Some("main"));
    assert_eq!(got[0].2.len(), 40, "a full sha: {:?}", got[0].2);
}

#[test]
fn adding_a_worktree_creates_the_branch_and_lists_it() {
    let Some((s, repo, git)) = repo("add") else { return };
    let wt = s.path().join("wt-feat");

    git.add_worktree(&repo, &wt, "feat/auth", Some("main")).expect("add");
    assert!(wt.join("a.txt").is_file(), "the worktree is checked out");

    let got = git.list_worktrees(&repo).expect("list");
    assert_eq!(got.len(), 2);
    let found = got.iter().find(|(p, ..)| p == &wt).expect("the new worktree is listed");
    // The branch name keeps its slash; only the path is slugged.
    assert_eq!(found.1.as_deref(), Some("feat/auth"));
}

#[test]
fn adding_a_worktree_for_an_existing_branch_checks_it_out() {
    let Some((s, repo, git)) = repo("add-existing") else { return };
    // Pre-create the branch, so `-b` would fail. add_worktree must notice.
    assert!(
        Command::new("git")
            .args(["branch", "already-here"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );

    let wt = s.path().join("wt-existing");
    git.add_worktree(&repo, &wt, "already-here", None)
        .expect("an existing branch is checked out, not recreated");
    let got = git.list_worktrees(&repo).expect("list");
    assert!(got.iter().any(|(p, b, _)| p == &wt && b.as_deref() == Some("already-here")));
}

#[test]
fn status_sees_modified_untracked_and_unmerged_work() {
    let Some((s, repo, git)) = repo("status") else { return };
    let wt = s.path().join("wt-status");
    git.add_worktree(&repo, &wt, "feat/status", Some("main")).expect("add");

    // Clean to start with.
    let st = git.status(&wt).expect("status");
    assert!(!st.is_dirty(), "a fresh worktree is clean: {st:?}");

    std::fs::write(wt.join("a.txt"), "hello\nchanged\n").unwrap();
    std::fs::write(wt.join("b.txt"), "new\n").unwrap();
    let st = git.status(&wt).expect("status");
    assert_eq!(st.modified, 1);
    assert_eq!(st.untracked, 1, "an untracked file is work that must not be lost");
    assert!(st.is_dirty());
    assert!(!st.has_upstream, "no remote was ever configured");

    // A commit with no remote anywhere is unpushed work by definition, and that
    // is what stops the removal rails from reclaiming the worktree.
    let run = |args: &[&str]| {
        assert!(
            Command::new("git").args(args).current_dir(&wt).output().unwrap().status.success(),
            "git {args:?}"
        );
    };
    run(&["add", "-A"]);
    run(&["-c", "user.email=a@b", "-c", "user.name=t", "commit", "-qm", "work"]);

    let st = git.status(&wt).expect("status");
    assert!(!st.is_dirty(), "everything is committed now");
    assert!(st.unmerged_commits >= 1, "commits exist on no remote: {st:?}");
    assert!(st.has_unpushed_work(), "the rails must see this as work worth keeping");
}

#[test]
fn removing_a_clean_worktree_works_and_a_dirty_one_is_refused_by_git() {
    let Some((s, repo, git)) = repo("remove") else { return };

    let clean = s.path().join("wt-clean");
    git.add_worktree(&repo, &clean, "feat/clean", Some("main")).expect("add");
    git.remove_worktree(&repo, &clean).expect("a clean worktree removes");
    assert!(!clean.exists());
    assert_eq!(git.list_worktrees(&repo).expect("list").len(), 1);

    // artm never passes --force, so git's own refusal is the second line of
    // defence behind `check_removable`. Losing that would make the rails
    // advisory rather than binding.
    let dirty = s.path().join("wt-dirty");
    git.add_worktree(&repo, &dirty, "feat/dirty", Some("main")).expect("add");
    std::fs::write(dirty.join("a.txt"), "uncommitted\n").unwrap();
    let err = git.remove_worktree(&repo, &dirty).expect_err("git refuses a dirty worktree");
    assert!(dirty.exists(), "the refusal left the work in place");
    assert!(
        matches!(err, artm_core::Error::Subprocess { .. }),
        "the refusal carries git's reason: {err}"
    );
}

/// A worktree nobody has touched must report an answer that says *nothing*, not
/// an error and not an absence. The sidebar draws no marker for this case, and
/// it can only tell it apart from "not sampled yet" if a clean sample is still
/// a sample.
#[test]
fn a_clean_worktree_reports_an_answer_of_no_changes() {
    let Some((s, repo, git)) = repo("changes-clean") else { return };
    let wt = s.path().join("wt-clean-changes");
    git.add_worktree(&repo, &wt, "feat/clean-changes", Some("main")).expect("add");

    let ch = git.changes(&wt, Some("main")).expect("a clean worktree still has an answer");
    assert_eq!(ch.uncommitted, 0);
    assert_eq!(ch.commits, 0, "branched from main and nothing done since");
    assert!(!ch.any());
}

/// An untracked file is the most common thing an agent's first minute produces,
/// and it is invisible to every commit-based measure. If this regresses, `] w`
/// skips exactly the agent that has just started writing.
#[test]
fn an_untracked_file_is_a_change() {
    let Some((s, repo, git)) = repo("changes-untracked") else { return };
    let wt = s.path().join("wt-untracked");
    git.add_worktree(&repo, &wt, "feat/untracked", Some("main")).expect("add");

    std::fs::write(wt.join("brand-new.rs"), "fn main() {}\n").unwrap();
    let ch = git.changes(&wt, Some("main")).expect("changes");
    assert_eq!(ch.uncommitted, 1);
    assert_eq!(ch.commits, 0);
    assert!(ch.any());
}

/// A staged change is uncommitted work too. `--porcelain=v2` reports it in the
/// X column of an ordinary entry, and a parser that only read Y would call a
/// fully staged commit-in-progress clean.
#[test]
fn a_staged_change_is_a_change() {
    let Some((s, repo, git)) = repo("changes-staged") else { return };
    let wt = s.path().join("wt-staged");
    git.add_worktree(&repo, &wt, "feat/staged", Some("main")).expect("add");

    std::fs::write(wt.join("a.txt"), "hello\nstaged\n").unwrap();
    assert!(
        Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(&wt)
            .output()
            .unwrap()
            .status
            .success()
    );
    let ch = git.changes(&wt, Some("main")).expect("changes");
    assert_eq!(ch.uncommitted, 1, "staged, with nothing left in the worktree");
    assert!(ch.any());
}

/// The half that `is_dirty` cannot see: an agent that finished and committed has
/// done the most work of anybody, and a worktree whose tree is identical to its
/// base's is clean by every uncommitted measure.
#[test]
fn a_branch_ahead_of_its_base_has_changes_with_a_clean_tree() {
    let Some((s, repo, git)) = repo("changes-ahead") else { return };
    let wt = s.path().join("wt-ahead");
    git.add_worktree(&repo, &wt, "feat/ahead", Some("main")).expect("add");

    let run = |args: &[&str]| {
        assert!(
            Command::new("git").args(args).current_dir(&wt).output().unwrap().status.success(),
            "git {args:?}"
        );
    };
    std::fs::write(wt.join("a.txt"), "hello\ncommitted\n").unwrap();
    run(&["add", "-A"]);
    run(&["-c", "user.email=a@b", "-c", "user.name=t", "commit", "-qm", "one"]);
    std::fs::write(wt.join("a.txt"), "hello\n").unwrap();
    run(&["add", "-A"]);
    run(&["-c", "user.email=a@b", "-c", "user.name=t", "commit", "-qm", "two: back to the start"]);

    let ch = git.changes(&wt, Some("main")).expect("changes");
    assert_eq!(ch.uncommitted, 0, "the tree matches main again");
    assert_eq!(ch.commits, 2, "two commits main does not have");
    assert!(ch.any(), "work that is committed is still work");
}

/// A base ref that does not resolve must not be reported as "no changes". It
/// falls back to the no-remote measure, which in a repository with no remote at
/// all counts every commit — a worse answer than the range and a far better one
/// than silence.
#[test]
fn an_unresolvable_base_falls_back_rather_than_reporting_nothing() {
    let Some((s, repo, git)) = repo("changes-bad-base") else { return };
    let wt = s.path().join("wt-bad-base");
    git.add_worktree(&repo, &wt, "feat/bad-base", Some("main")).expect("add");

    let ch = git.changes(&wt, Some("refs/heads/deleted-by-somebody")).expect("changes");
    assert!(ch.commits >= 1, "the fallback counted the history, not nothing: {ch:?}");
}

/// Not a repository is **unknown**, not clean. A client that drew an error as a
/// clean worktree would be asserting a fact nobody established, which is the one
/// thing the sidebar must never do.
#[test]
fn a_path_that_is_not_a_repository_is_an_error_rather_than_no_changes() {
    let Some((s, _repo, git)) = repo("changes-not-a-repo") else { return };
    let plain = s.path().join("just-a-directory");
    std::fs::create_dir_all(&plain).unwrap();

    let err = git.changes(&plain, None).expect_err("git must refuse a non-repository");
    assert!(
        matches!(err, artm_core::Error::Subprocess { .. }),
        "the refusal carries git's own reason: {err}"
    );
}

/// A worktree removed between the poll being scheduled and the fork. The spawn
/// fails with ENOENT, which also means "git is not installed" — and naming the
/// wrong one sends somebody to install a git they already have.
#[test]
fn a_worktree_removed_under_the_daemons_feet_says_the_directory_is_gone() {
    let Some((s, repo, git)) = repo("changes-vanished") else { return };
    let wt = s.path().join("wt-vanished");
    git.add_worktree(&repo, &wt, "feat/vanished", Some("main")).expect("add");
    git.remove_worktree(&repo, &wt).expect("a clean worktree removes");
    assert!(!wt.exists());

    let err = git.changes(&wt, Some("main")).expect_err("there is nothing to ask about");
    let msg = err.to_string();
    assert!(msg.contains("is gone"), "the message names the directory, not the binary: {msg}");
    assert!(!msg.contains("not found; artm needs git"), "it is not git that is missing: {msg}");
}

#[test]
fn prune_succeeds_on_a_healthy_repo() {
    let Some((_s, repo, git)) = repo("prune") else { return };
    git.prune(&repo).expect("prune is a no-op on a healthy repo");
}
