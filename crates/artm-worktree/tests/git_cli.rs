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
/// and it is invisible to every commit-based measure. If this regresses, `}`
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

    // Refused before git runs at all: there is no `.git` to pin.
    let err = git.changes(&plain, None).expect_err("a non-repository must be refused");
    assert!(
        matches!(err, artm_core::Error::Refused(_)) && err.to_string().contains("no .git"),
        "the refusal says why: {err}"
    );
}

#[test]
fn a_base_with_no_remote_is_refused_by_name_and_head_works() {
    let Some((s, repo, git)) = repo("no-remote") else { return };
    let wt = s.path().join("wt-origin");
    let e = git.add_worktree(&repo, &wt, "feat/o", Some("origin/HEAD")).unwrap_err().to_string();
    assert!(e.contains("origin/HEAD") && e.contains("default_from"), "{e}");
    assert!(!wt.exists(), "nothing is made on a refusal");

    let wt = s.path().join("wt-head");
    git.add_worktree(&repo, &wt, "feat/h", Some("HEAD")).expect("HEAD is the default base");
    assert!(wt.join("a.txt").is_file());
}

#[test]
fn a_repository_with_no_commits_says_so() {
    let Some(git) = GitCli::new().version().ok().map(|_| GitCli::new()) else { return };
    let s = Scratch::new("unborn");
    let repo = s.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "-q", "-b", "main", "."]);
    let e = git
        .add_worktree(&repo, &s.path().join("wt"), "feat/x", Some("HEAD"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("no commits yet"), "{e}");
}

// ------------------------------------------------- the sandbox-writable tree
//
// A worktree is bound read-write into the agent's sandbox. Everything below
// plants something there and checks host git does not act on it.

fn git_in(dir: &Path, args: &[&str]) {
    let out = Command::new("git").args(args).current_dir(dir).output().expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A script that leaves `marker` behind if anything runs it.
fn tripwire(dir: &Path, marker: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let script = dir.join("tripwire.sh");
    std::fs::write(&script, format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// Review finding C2. The agent replaces `<wt>/.git` with a gitfile naming a
/// git directory of its own, whose config names an fsmonitor program. Host git
/// must never run it, and the pinned calls must refuse outright.
#[test]
fn a_planted_gitdir_with_an_fsmonitor_never_runs_on_the_host() {
    let Some((s, repo, git)) = repo("planted-fsmonitor") else { return };
    let wt = s.path().join("wt-planted");
    git.add_worktree(&repo, &wt, "feat/planted", Some("main")).expect("add");
    let marker = s.path().join("PWNED");
    let script = tripwire(s.path(), &marker);

    // Inside the worktree: a whole fake repository, and `.git` pointing at it.
    let evil = wt.join("evil");
    std::fs::create_dir_all(&evil).unwrap();
    git_in(&evil, &["init", "-q", "-b", "main", "."]);
    git_in(&evil, &["config", "core.fsmonitor", &script.to_string_lossy()]);
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", evil.join(".git").display())).unwrap();

    assert!(git.status(&wt).is_err(), "a gitdir inside the worktree is refused");
    assert!(git.changes(&wt, Some("main")).is_err());
    assert!(git.file_changes(&wt).is_err());
    let err = git.status_in(&repo, &wt).expect_err("pinned: refused");
    assert!(matches!(err, artm_core::Error::Refused(_)), "{err}");
    assert!(git.changes_in(&repo, &wt, Some("main")).is_err());

    // `.git` as a directory where a gitfile belongs.
    std::fs::remove_file(wt.join(".git")).unwrap();
    std::fs::rename(evil.join(".git"), wt.join(".git")).unwrap();
    let err = git.status_in(&repo, &wt).expect_err("a .git directory in a linked worktree");
    assert!(matches!(err, artm_core::Error::Refused(_)), "{err}");
    assert!(git.changes_in(&repo, &wt, None).is_err());

    // A symlink.
    std::fs::remove_dir_all(wt.join(".git")).unwrap();
    std::os::unix::fs::symlink(repo.join(".git"), wt.join(".git")).unwrap();
    assert!(git.status_in(&repo, &wt).is_err(), "a symlinked .git is refused");
    assert!(git.status(&wt).is_err());

    assert!(!marker.exists(), "the planted fsmonitor ran on the host");
}

/// The same attack with the forgery placed *outside* the worktree, somewhere
/// else the sandbox can write, built to pass every structural check. Only the
/// repository anchor catches it, and the hardening flags still keep the
/// program from running on the unanchored path.
#[test]
fn a_forged_admin_dir_outside_the_worktree_is_caught_by_the_repository_anchor() {
    let Some((s, repo, git)) = repo("forged-admin") else { return };
    let wt = s.path().join("wt-forged");
    git.add_worktree(&repo, &wt, "feat/forged", Some("main")).expect("add");
    let marker = s.path().join("PWNED");
    let script = tripwire(s.path(), &marker);

    // A complete repository elsewhere, with a `worktrees/<name>` that names
    // this worktree back.
    let elsewhere = s.path().join("run-dir");
    std::fs::create_dir_all(&elsewhere).unwrap();
    git_in(&elsewhere, &["init", "-q", "-b", "main", "."]);
    git_in(&elsewhere, &["config", "core.fsmonitor", &script.to_string_lossy()]);
    git_in(&elsewhere, &["config", "core.hooksPath", &s.path().to_string_lossy()]);
    let common = elsewhere.join(".git");
    let admin = common.join("worktrees/wt-forged");
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::write(admin.join("gitdir"), format!("{}\n", wt.join(".git").display())).unwrap();
    std::fs::write(admin.join("commondir"), "../..\n").unwrap();
    std::fs::write(admin.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();

    let err = git.status_in(&repo, &wt).expect_err("another repository's admin dir");
    assert!(err.to_string().contains("different repository"), "{err}");
    assert!(git.changes_in(&repo, &wt, Some("main")).is_err());

    // Unanchored, the forgery passes the structural checks; whatever git then
    // says, the program it names must not run.
    let _ = git.status(&wt);
    let _ = git.changes(&wt, Some("main"));
    let _ = git.file_changes(&wt);
    assert!(!marker.exists(), "the forged config's fsmonitor ran on the host");
}

/// Defence in depth: even an fsmonitor in the *real* repository's config is
/// overridden for calls aimed at a worktree, and a legitimate worktree still
/// samples normally when pinned.
#[test]
fn pinned_calls_override_fsmonitor_and_hooks_even_in_the_real_config() {
    let Some((s, repo, git)) = repo("hardening") else { return };
    let wt = s.path().join("wt-hard");
    git.add_worktree(&repo, &wt, "feat/hard", Some("main")).expect("add");
    let marker = s.path().join("RAN");
    let script = tripwire(s.path(), &marker);
    git_in(&repo, &["config", "core.fsmonitor", &script.to_string_lossy()]);

    std::fs::write(wt.join("new.txt"), "x\n").unwrap();
    let st = git.status_in(&repo, &wt).expect("a legitimate worktree is sampled");
    assert_eq!(st.untracked, 1);
    let ch = git.changes_in(&repo, &wt, Some("main")).expect("changes");
    assert_eq!(ch.uncommitted, 1);
    git.status(&wt).expect("and unanchored too");
    git.file_changes(&wt).expect("file changes");
    assert!(!marker.exists(), "fsmonitor ran despite -c core.fsmonitor=false");
}

/// A worktree of one repository asked about through another is refused.
#[test]
fn a_worktree_pinned_to_the_wrong_repository_is_refused() {
    let Some((_s2, other, _)) = repo("wrong-repo-other") else { return };
    let Some((s, repo, git)) = repo("wrong-repo") else { return };
    let wt = s.path().join("wt-wrong");
    git.add_worktree(&repo, &wt, "feat/wrong", Some("main")).expect("add");
    let err = git.status_in(&other, &wt).expect_err("not this repository's worktree");
    assert!(err.to_string().contains("different repository"), "{err}");
    git.status_in(&repo, &wt).expect("its own repository is fine");
    // The primary checkout pins to itself.
    git.status_in(&repo, &repo).expect("the primary worktree");
}

/// The pane's file list is pinned the same way when its caller knows the
/// repository: artm-agent records it beside the run and passes it here.
#[test]
fn file_changes_in_refuses_a_worktree_of_another_repository() {
    let Some((_s2, other, _)) = repo("files-in-other") else { return };
    let Some((s, repo, git)) = repo("files-in") else { return };
    let wt = s.path().join("wt-files-in");
    git.add_worktree(&repo, &wt, "feat/files-in", Some("main")).expect("add");
    std::fs::write(wt.join("new.txt"), "x\n").expect("write");
    let err = git.file_changes_in(&other, &wt).expect_err("not this repository's worktree");
    assert!(err.to_string().contains("different repository"), "{err}");
    let files = git.file_changes_in(&repo, &wt).expect("its own repository is fine");
    assert!(files.iter().any(|f| f.path == "new.txt"), "{files:?}");
}

/// artm-agent's `/diff`: staged and unstaged edits against `HEAD`, as a
/// unified diff, pinned to the repository the same way the file list is.
#[test]
fn diff_shows_staged_and_unstaged_edits_against_head() {
    let Some((_s2, other, _)) = repo("diff-other") else { return };
    let Some((s, repo, git)) = repo("diff") else { return };
    let wt = s.path().join("wt-diff");
    git.add_worktree(&repo, &wt, "feat/diff", Some("main")).expect("add");
    assert_eq!(git.diff(Some(&repo), &wt).expect("a clean diff"), "");

    std::fs::write(wt.join("a.txt"), "hello\nstaged\n").unwrap();
    git_in(&wt, &["add", "a.txt"]);
    std::fs::write(wt.join("a.txt"), "hello\nstaged\nunstaged\n").unwrap();
    let diff = git.diff(Some(&repo), &wt).expect("a diff");
    assert!(diff.contains("+staged"), "{diff}");
    assert!(diff.contains("+unstaged"), "{diff}");
    assert!(git.diff(Some(&other), &wt).is_err(), "not this repository's worktree");
}

/// The removal rail must not read a git failure as zero: a stash list that
/// cannot be read is an unknown, and an unknown refuses the removal.
#[test]
fn a_stash_list_that_cannot_be_read_fails_the_status_rather_than_counting_zero() {
    let Some((s, repo, git)) = repo("stash-broken") else { return };
    let wt = s.path().join("wt-stash-broken");
    git.add_worktree(&repo, &wt, "feat/stash-broken", Some("main")).expect("add");
    git.status_in(&repo, &wt).expect("healthy first");

    // `refs/stash` naming an object that does not exist.
    let bogus = "1111111111111111111111111111111111111111";
    std::fs::create_dir_all(repo.join(".git/logs/refs")).unwrap();
    std::fs::write(
        repo.join(".git/logs/refs/stash"),
        format!("{} {bogus} t <a@b> 0 +0000\tWIP on main: x\n", "0".repeat(40)),
    )
    .unwrap();
    std::fs::write(repo.join(".git/refs/stash"), format!("{bogus}\n")).unwrap();

    assert!(git.status_in(&repo, &wt).is_err(), "an unreadable stash list is not zero stashes");
    assert!(git.status(&wt).is_err());
}

/// A missing HEAD commit makes `rev-list` fail; with no upstream that count is
/// the unpushed-work rail, so it must fail the sample too.
#[test]
fn an_unreadable_unpushed_count_fails_the_status_rather_than_counting_zero() {
    let Some((s, repo, git)) = repo("revlist-broken") else { return };
    let wt = s.path().join("wt-revlist-broken");
    git.add_worktree(&repo, &wt, "feat/revlist", Some("main")).expect("add");
    // Point the worktree's branch at a commit that does not exist.
    std::fs::write(
        repo.join(".git/refs/heads/feat/revlist"),
        "2222222222222222222222222222222222222222\n",
    )
    .unwrap();
    assert!(git.status_in(&repo, &wt).is_err(), "an unreadable count is not zero commits");
}

/// Stashes are shared by every worktree of a repository. One made on `main`
/// must not block removing a feature worktree; one made in the worktree must.
#[test]
fn only_this_worktrees_stashes_count() {
    let Some((s, repo, git)) = repo("stash-own") else { return };
    let wt = s.path().join("wt-stash-own");
    git.add_worktree(&repo, &wt, "feat/stash-own", Some("main")).expect("add");
    // Move the feature branch on, so its HEAD differs from main's.
    std::fs::write(wt.join("f.txt"), "f\n").unwrap();
    git_in(&wt, &["add", "f.txt"]);
    git_in(&wt, &["-c", "user.email=a@b", "-c", "user.name=t", "commit", "-qm", "f"]);

    std::fs::write(repo.join("a.txt"), "main stash\n").unwrap();
    git_in(&repo, &["-c", "user.email=a@b", "-c", "user.name=t", "stash", "-q"]);
    assert_eq!(git.status_in(&repo, &wt).expect("status").stash_count, 0, "main's stash");

    std::fs::write(wt.join("f.txt"), "wt stash\n").unwrap();
    git_in(&wt, &["-c", "user.email=a@b", "-c", "user.name=t", "stash", "-q"]);
    assert_eq!(git.status_in(&repo, &wt).expect("status").stash_count, 1, "its own stash");
}

/// Ignored files -- build output, caches -- never block a removal: only work
/// git tracks does.
#[test]
fn ignored_files_are_not_uncommitted_work() {
    let Some((s, repo, git)) = repo("ignored") else { return };
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    git_in(&repo, &["add", ".gitignore"]);
    git_in(&repo, &["-c", "user.email=a@b", "-c", "user.name=t", "commit", "-qm", "ignore"]);
    let wt = s.path().join("wt-ignored");
    git.add_worktree(&repo, &wt, "feat/ignored", Some("main")).expect("add");
    std::fs::create_dir_all(wt.join("target/debug")).unwrap();
    std::fs::write(wt.join("target/debug/a"), "x").unwrap();
    let st = git.status_in(&repo, &wt).expect("status");
    assert!(!st.is_dirty(), "{st:?}");
}

/// A ref that looks like an option must never reach git as one.
#[test]
fn refs_that_look_like_options_are_refused() {
    let Some((s, repo, git)) = repo("option-refs") else { return };
    let wt = s.path().join("wt-opt");
    let err = git.add_worktree(&repo, &wt, "--orphan", Some("main")).expect_err("a flag");
    assert!(matches!(err, artm_core::Error::Config(_)), "{err}");
    let err = git
        .add_worktree(&repo, &wt, "feat/ok", Some("--upload-pack=touch /tmp/x"))
        .expect_err("a flag as base");
    assert!(matches!(err, artm_core::Error::Config(_)), "{err}");
    assert!(!wt.exists());

    // A base that looks like an option falls back rather than being passed.
    git.add_worktree(&repo, &wt, "feat/ok", Some("main")).expect("add");
    let ch = git.changes_in(&repo, &wt, Some("--all")).expect("falls back");
    let fallback = git.changes_in(&repo, &wt, None).expect("no base");
    assert_eq!(ch, fallback, "the same answer as having no base at all");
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
