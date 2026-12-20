//! `state.json`: what survives a daemon restart, and what cannot.
//!
//! Ids are safe to persist precisely because [they are never
//! reused](../artm-core/SPEC.md#typed-ids): a `RunId` in a state file cannot
//! later denote a different run, so a journal entry and a roster line written
//! weeks apart still agree.
//!
//! ## What a restart cannot restore, and why it says so
//!
//! A pty is a file descriptor and a child is a process. Neither survives the
//! process that owned them, so a session read back from disk has panes with no
//! children and runs with no turn loop. That is not a gap in this module — it
//! is what `daemon.on_exit = "keep"` means: the children are *reparented*, not
//! inherited.
//!
//! So loading is deliberately not re-attachment. A run that was live when the
//! daemon stopped comes back as [`RunEvent::Orphaned`](artm_proto::RunEvent),
//! which exists for exactly this: "the daemon restarted and this run's process
//! is gone". The alternative — presenting a run as `Working` when nothing is
//! working on it — would be artm asserting something it did not observe.
//!
//! Writes are atomic: a temporary file in the same directory, then a rename. A
//! corrupt file degrades to "no prior state" with a warning rather than
//! stopping startup, because a daemon that will not start is worse than a
//! daemon that has forgotten.

use std::path::{Path, PathBuf};

use artm_core::{OutcomeClass, PaneId, Result, RunId, SessionId, Size, TaskState, WorktreeId};
use serde::{Deserialize, Serialize};

/// The format version of `state.json`.
///
/// A mismatch is treated exactly like corruption: the file is ignored with a
/// warning. Migrating daemon state across an incompatible schema would mean
/// maintaining a migration per version for data whose whole value is that it is
/// recent.
pub const STATE_VERSION: u32 = 1;

/// One session, as much of it as outlives the process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    pub id: SessionId,
    pub name: String,
    pub cwd: PathBuf,
    pub size: Size,
    pub created_ms: u64,
    pub last_activity_ms: u64,
    pub panes: Vec<PaneState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneState {
    pub id: PaneId,
    pub size: Size,
    pub cwd: PathBuf,
    /// The run that was in this pane, if there was one.
    ///
    /// There used to be an `agent: bool` beside it, from when a pane's *kind*
    /// said whether an agent was in it. It said the same thing as
    /// `run.is_some()` and could disagree with it, so it is gone; an older
    /// `state.json` that still carries it reads fine, because serde ignores a
    /// field nothing asks for.
    pub run: Option<RunId>,
}

/// One run's record, without its live half.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub id: RunId,
    pub session: SessionId,
    pub pane: PaneId,
    pub label: Option<String>,
    /// The `[[harness]]` entry this agent came from, if artm started it.
    ///
    /// `default` so a `state.json` written before harnesses existed still
    /// reads: every run in such a file was one the daemon's own turn loop
    /// drove, and that loop does not exist any more, so there is no harness
    /// name to invent for it.
    #[serde(default)]
    pub harness: Option<String>,
    /// Where the run writes its transcript, when this daemon named it.
    /// `default` so an older `state.json` reads: its runs were named by their
    /// own pid, which nothing recorded, and they cannot be resumed with `R`.
    #[serde(default)]
    pub run_dir: Option<std::path::PathBuf>,
    pub state: TaskState,
    pub started_ms: u64,
    pub summary: Option<String>,
    pub stop_reason: Option<String>,
    pub exit_code: Option<i32>,
    pub outcome: Option<OutcomeClass>,
}

impl RunState {
    /// Whether this run was still live when the daemon stopped.
    ///
    /// These are the runs that come back `Orphaned`. `Finished` is not among
    /// them even though it is not terminal: a finished run has no turn in
    /// flight, so nothing was lost with the process.
    #[must_use]
    pub const fn was_live(&self) -> bool {
        matches!(
            self.state,
            TaskState::Starting
                | TaskState::Working
                | TaskState::Idle
                | TaskState::AwaitingInput
                | TaskState::Stalled
        )
    }
}

/// Everything the daemon writes down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub saved_ms: u64,
    pub sessions: Vec<SessionState>,
    pub runs: Vec<RunState>,
    /// The next run slot to hand out, so a restart cannot mint a `RunId` that
    /// a previous one already used.
    pub next_run_slot: u32,
    /// The worktrees this daemon made.
    ///
    /// Persisted because a worktree outlives the daemon: it is a directory on
    /// disk, and a restart that forgot it would leave a worktree artm created
    /// and can no longer name — which is to say, one `artm worktree rm` cannot
    /// remove. `#[serde(default)]` so a `state.json` written before this
    /// existed still reads, and the worktrees in it are simply unknown.
    #[serde(default)]
    pub worktrees: Vec<WorktreeState>,
    /// The next worktree slot, for the same reason as `next_run_slot` and with
    /// a sharper consequence: this id is what a removal request names.
    #[serde(default)]
    pub next_worktree_slot: u32,
    /// The next pane slot, for the third time and the same reason.
    ///
    /// Sessions do not come back, so no pane in this file is ever recreated —
    /// which is exactly why the counter has to: every `RunState` above names
    /// the `PaneId` its run was in, and a daemon that restarted pane numbering
    /// would have those ids denote panes it creates afterwards. A stale id must
    /// resolve to "that pane is gone" for as long as the id is written down
    /// anywhere, and this file is where it is written down.
    ///
    /// `#[serde(default)]` so a `state.json` written before this existed still
    /// reads. Such a file is from a daemon whose pane ids restarted at 0 in
    /// every session anyway, so there is no number in it to honour.
    #[serde(default)]
    pub next_pane_slot: u32,
}

/// One worktree's record, as the state file keeps it.
///
/// Flat strings rather than `artm_worktree::Worktree`, which is this crate's
/// choice and not an accident: the state file is a format this daemon has to be
/// able to read from an older version of itself, and a struct owned by another
/// crate would make every field that crate adds a silent change to the format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeState {
    pub id: WorktreeId,
    pub path: PathBuf,
    pub repo: PathBuf,
    pub branch: Option<String>,
    pub from_ref: Option<String>,
    pub created_ms: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            saved_ms: 0,
            sessions: Vec::new(),
            runs: Vec::new(),
            next_run_slot: 0,
            worktrees: Vec::new(),
            next_worktree_slot: 0,
            next_pane_slot: 0,
        }
    }
}

/// Where the state file lives under the state directory.
#[must_use]
pub fn state_file(state_dir: &Path) -> PathBuf {
    state_dir.join("state.json")
}

/// Write state atomically: temp file beside the target, then rename.
///
/// Beside, not in `/tmp`: `rename` is only atomic within a filesystem, and a
/// state directory on a different mount from the temp directory would turn this
/// into a copy that can be interrupted half-way.
pub fn save(state_dir: &Path, state: &State) -> Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let target = state_file(state_dir);
    let tmp = target.with_extension(format!("tmp{}", std::process::id()));
    let json = serde_json::to_vec_pretty(state)
        .map_err(|e| artm_core::Error::Config(format!("serialising daemon state: {e}")))?;
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, &target)?;
    Ok(())
}

/// Read state back, degrading to none.
///
/// Returns `(state, warnings)`. A missing file is not a warning — a first start
/// is the normal case — but a corrupt or future-versioned one is, because
/// silently forgetting a user's sessions is the kind of thing they should be
/// told about.
#[must_use]
pub fn load(state_dir: &Path) -> (State, Vec<String>) {
    let path = state_file(state_dir);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (State::default(), Vec::new());
        }
        Err(e) => {
            return (
                State::default(),
                vec![format!(
                    "{} could not be read ({e}); starting with no prior state",
                    path.display()
                )],
            );
        }
    };
    match serde_json::from_slice::<State>(&bytes) {
        Ok(s) if s.version == STATE_VERSION => (s, Vec::new()),
        Ok(s) => (
            State::default(),
            vec![format!(
                "{} is version {} and this daemon writes version {STATE_VERSION}; starting with \
                 no prior state",
                path.display(),
                s.version
            )],
        ),
        Err(e) => (
            State::default(),
            vec![format!(
                "{} is not valid daemon state ({e}); starting with no prior state",
                path.display()
            )],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn scratch(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("artmd-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).expect("scratch");
        p
    }

    fn sample() -> State {
        State {
            version: STATE_VERSION,
            saved_ms: 1_700_000_000_000,
            sessions: vec![SessionState {
                id: SessionId::from_parts(0, 1),
                name: "work".into(),
                cwd: PathBuf::from("/tmp"),
                size: Size::new(120, 40),
                created_ms: 1,
                last_activity_ms: 2,
                panes: vec![PaneState {
                    id: PaneId::from_parts(0, 1),
                    size: Size::new(120, 40),
                    cwd: PathBuf::from("/tmp"),
                    run: Some(RunId::from_parts(0, 1)),
                }],
            }],
            runs: vec![RunState {
                id: RunId::from_parts(0, 1),
                session: SessionId::from_parts(0, 1),
                pane: PaneId::from_parts(0, 1),
                label: Some("review".into()),
                harness: None,
                run_dir: None,
                state: TaskState::Working,
                started_ms: 1,
                summary: None,
                stop_reason: None,
                exit_code: None,
                outcome: None,
            }],
            next_run_slot: 1,
            worktrees: vec![WorktreeState {
                id: WorktreeId::from_parts(0, 1),
                path: PathBuf::from("/home/fey/.local/share/artm/wt/artm/review"),
                repo: PathBuf::from("/home/fey/Programming/artm"),
                branch: Some("artm/review".into()),
                from_ref: Some("main".into()),
                created_ms: 1,
            }],
            next_worktree_slot: 1,
            next_pane_slot: 1,
        }
    }

    #[test]
    fn state_survives_a_round_trip_through_the_file() {
        let dir = scratch("persist-round");
        save(&dir, &sample()).expect("save");
        let (back, warnings) = load(&dir);
        assert_eq!(back, sample());
        assert!(warnings.is_empty(), "{warnings:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_first_start_finds_nothing_and_says_nothing() {
        let dir = scratch("persist-empty");
        let (state, warnings) = load(&dir);
        assert_eq!(state, State::default());
        assert!(warnings.is_empty(), "a missing state file is the normal first start");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_state_file_warns_and_does_not_stop_a_start() {
        let dir = scratch("persist-corrupt");
        std::fs::write(state_file(&dir), b"{ this is not json").expect("write");
        let (state, warnings) = load(&dir);
        assert_eq!(state, State::default(), "degraded to no prior state");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("not valid daemon state"), "{:?}", warnings[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_state_file_from_a_future_daemon_is_refused_rather_than_guessed_at() {
        let dir = scratch("persist-future");
        let mut future = sample();
        future.version = STATE_VERSION + 7;
        save(&dir, &future).expect("save");
        let (state, warnings) = load(&dir);
        assert_eq!(state, State::default());
        assert!(warnings[0].contains("version"), "{:?}", warnings[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The write must not be able to leave a half-file where the state was. A
    /// reader can only ever see the old file or the new one.
    #[test]
    fn saving_twice_leaves_one_file_and_no_temporaries() {
        let dir = scratch("persist-atomic");
        save(&dir, &sample()).expect("first");
        let mut second = sample();
        second.saved_ms = 9;
        save(&dir, &second).expect("second");
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .expect("read_dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json".to_owned()], "{entries:?}");
        assert_eq!(load(&dir).0.saved_ms, 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_that_was_working_comes_back_orphaned_and_a_finished_one_does_not() {
        let live = sample().runs.remove(0);
        assert!(live.was_live(), "a Working run lost its process with the daemon");
        let finished = RunState { state: TaskState::Finished, ..live.clone() };
        assert!(!finished.was_live(), "a finished run had no turn in flight to lose");
        let killed = RunState { state: TaskState::Killed, ..live };
        assert!(!killed.was_live());
    }
}
