//! What a run was, beside the conversation it had.
//!
//! The transcript records the conversation, the model and the system prompt —
//! everything the *model* needs to carry on. It records nothing about the
//! machine: which worktree the commands ran in, which branch that worktree was
//! on. A recovered agent needs those, because a run resumed into a different
//! worktree is not the same run; it is a conversation about one tree replayed
//! against another, which is worse than refusing to resume.
//!
//! So a run writes a second, small file beside its transcript. Four decisions:
//!
//! - **In the run directory**, which [ADR-0040] already designates as the
//!   surface reclaimed on a policy rather than discarded on a namespace exit,
//!   with the reason that *a run whose evidence vanished cannot report
//!   honestly*. This is that evidence's other half.
//! - **Not in the transcript.** The transcript is append-only one record at a
//!   time, deliberately, because that mirrors `Conversation`'s own invariant.
//!   These facts are a fixed header that would have to be rewritten if a run
//!   ever moved, and a rewritable record in an append-only file is how the
//!   append-only property gets quietly lost.
//! - **Versioned, and a version this build does not know is an error rather
//!   than a guess.** Resuming on the wrong assumption about which tree the
//!   commands ran in is the failure this file exists to prevent, so it fails
//!   loudly instead.
//! - **No secrets and no model.** The credential is resolved per process from
//!   a reference, which is [ADR-0021], and the model is already in the
//!   transcript's header where the conversation it priced can be seen next to
//!   it.
//!
//! [ADR-0040]: ../../../SPEC.md
//! [ADR-0021]: ../../artm-config/SPEC.md

use std::path::{Path, PathBuf};

use artm_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// The file's name inside a run directory.
pub const FACTS_FILE: &str = "run.json";

/// The schema this build writes and understands.
pub const FACTS_VERSION: u32 = 1;

/// Where a run's facts live.
#[must_use]
pub fn facts_path(run_dir: &Path) -> PathBuf {
    run_dir.join(FACTS_FILE)
}

/// What a run was, for a process that wants to become it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFacts {
    pub version: u32,
    /// The directory the agent's commands ran in.
    pub worktree: PathBuf,
    /// The branch that worktree was on. Empty when the agent did not choose
    /// one, which is the honest value rather than whatever `HEAD` happened to
    /// be — the same rule the hook vocabulary follows.
    pub branch: String,
    /// Whether [`Self::worktree`] is a worktree artm made, or the directory the
    /// agent was simply started in.
    ///
    /// Resuming must not delete or re-create a tree it did not make, and this
    /// is how it knows which it is looking at.
    pub is_worktree: bool,
}

impl RunFacts {
    #[must_use]
    pub fn new(worktree: PathBuf, branch: String, is_worktree: bool) -> Self {
        Self { version: FACTS_VERSION, worktree, branch, is_worktree }
    }

    /// Write them, replacing whatever was there.
    ///
    /// Replacing rather than appending because these are facts about one run
    /// and there is one of each. Written once at start; a run that moved its
    /// worktree mid-flight is not a thing artm can do.
    pub fn write(&self, run_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(run_dir).map_err(|e| {
            Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", run_dir.display())))
        })?;
        let path = facts_path(run_dir);
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| Error::Config(format!("a run's facts could not be rendered: {e}")))?;
        std::fs::write(&path, format!("{body}\n")).map_err(|e| {
            Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))
        })
    }

    /// Read them back, or `None` when a run directory has none.
    ///
    /// `None` rather than an error for an absent file: a run directory written
    /// by a build older than this file is a run that can still be *read* —
    /// its transcript is intact — and the caller is the one that knows whether
    /// it can proceed without knowing the worktree. A file that exists and
    /// cannot be understood is a different thing and is an error.
    pub fn read(run_dir: &Path) -> Result<Option<Self>> {
        let path = facts_path(run_dir);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(Error::Io(std::io::Error::new(
                    e.kind(),
                    format!("{}: {e}", path.display()),
                )));
            }
        };
        let facts: Self = serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        if facts.version != FACTS_VERSION {
            return Err(Error::Config(format!(
                "{} is version {}; this build writes and understands {FACTS_VERSION}. \
                 Resuming on the wrong assumption about which tree a run's commands ran in \
                 is the failure this file exists to prevent, so it is refused rather than \
                 guessed at.",
                path.display(),
                facts.version
            )));
        }
        Ok(Some(facts))
    }
}

/// Every run directory that holds a transcript, newest first.
///
/// What a bare `--resume` picks from. Ordered by the transcript's own
/// modification time rather than by the directory's name: run directories are
/// named by the pid that made them, and a pid is not a clock — it wraps, and
/// the highest number is routinely the oldest run on the machine.
///
/// A directory that cannot be read is skipped rather than failing the listing,
/// because one unreadable run must not hide every other.
pub fn resumable(runs_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(runs_dir) else { return Vec::new() };
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter_map(|dir| {
            let transcript = crate::transcript::transcript_path(&dir);
            let at = std::fs::metadata(&transcript).and_then(|m| m.modified()).ok()?;
            Some((at, dir))
        })
        .collect();
    // Newest first, so a bare `--resume` takes the run you were just in.
    found.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    found.into_iter().map(|(_, dir)| dir).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p =
            std::env::temp_dir().join(format!("artm-facts-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).expect("scratch");
        p
    }

    #[test]
    fn a_runs_facts_round_trip() {
        let dir = scratch("roundtrip");
        let facts = RunFacts::new("/tmp/wt".into(), "artm/fix".into(), true);
        facts.write(&dir).expect("written");
        assert_eq!(RunFacts::read(&dir).expect("read"), Some(facts));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A run directory with no facts file is readable, because its transcript
    /// may still be: the caller decides whether it can proceed.
    #[test]
    fn a_run_directory_without_facts_is_an_absence_and_not_a_failure() {
        let dir = scratch("absent");
        assert_eq!(RunFacts::read(&dir).expect("not an error"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Resuming into the wrong tree is the failure this file prevents, so a
    /// version it cannot understand is refused rather than guessed at.
    #[test]
    fn a_version_this_build_does_not_know_is_refused_with_the_reason() {
        let dir = scratch("version");
        std::fs::write(
            facts_path(&dir),
            r#"{"version":99,"worktree":"/tmp/x","branch":"b","is_worktree":true}"#,
        )
        .expect("written");
        let e = RunFacts::read(&dir).expect_err("a future version must be refused");
        let msg = e.to_string();
        assert!(msg.contains("version 99"), "{msg}");
        assert!(msg.contains("which tree"), "it must say what is at stake: {msg}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn damage_is_a_config_error_naming_the_file() {
        let dir = scratch("damage");
        std::fs::write(facts_path(&dir), "{not json").expect("written");
        let e = RunFacts::read(&dir).expect_err("damage");
        assert!(e.to_string().contains(FACTS_FILE), "{e}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Ordered by the transcript's mtime, because run directories are named by
    /// pid and a pid is not a clock.
    #[test]
    fn resumable_runs_come_back_newest_first_and_skip_directories_with_no_transcript() {
        let root = scratch("resumable");
        for name in ["900", "100"] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).expect("dir");
            std::fs::write(crate::transcript::transcript_path(&dir), "{}\n").expect("write");
            // Make the later-written one unambiguously newer.
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // A directory with no transcript is not resumable.
        std::fs::create_dir_all(root.join("empty")).expect("dir");

        let found = resumable(&root);
        let names: Vec<String> = found
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert_eq!(names, vec!["100", "900"], "newest first, by mtime and not by name");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_runs_dir_that_does_not_exist_lists_nothing() {
        assert!(resumable(Path::new("/nonexistent/artm/runs")).is_empty());
    }
}
