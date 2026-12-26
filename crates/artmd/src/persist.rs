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
//! Writes are atomic **and durable**: a temporary file in the same directory,
//! `fsync`ed, renamed over the target, and the directory `fsync`ed after the
//! rename. Without the two syncs a crash can leave a zero-length or torn
//! `state.json` behind a rename the kernel had already reported done.
//!
//! A corrupt file degrades to "no prior state" with a warning rather than
//! stopping startup, because a daemon that will not start is worse than a
//! daemon that has forgotten. It is **moved aside** to
//! `state-<session>.json.corrupt-<ms>` rather than left to be overwritten, so
//! whatever it still holds can be read by a person. And forgetting must not
//! mean renumbering: a run's directory is named after its id, so the daemon
//! rebuilds its run counter from the `artmd-*` directories on disk
//! ([`run_slot_floor`]) — otherwise the next run would land in an old run's
//! directory and resume a conversation that is not its own.
//!
//! ## One file per daemon
//!
//! The file is named after the daemon's `--session`
//! ([`state_file`]), because two daemons with different session names are two
//! independent sets of sessions, runs and counters, and sharing one file made
//! each overwrite the other's every ten seconds. A `state.json` from before
//! this is adopted by the default session's daemon on its first start, and by
//! no other.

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
    /// The next session slot, for the pane counter's reason: every `RunState`
    /// names the session it ran in, and session ids used to come from a slot
    /// map that started at 0 on every start — so a restored run's session id
    /// denoted the first session the new daemon made.
    ///
    /// `#[serde(default)]` so an older file still reads.
    #[serde(default)]
    pub next_session_slot: u32,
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
            next_session_slot: 0,
        }
    }
}

/// The file every daemon shared before the session name was in the path.
#[must_use]
pub fn legacy_state_file(state_dir: &Path) -> PathBuf {
    state_dir.join("state.json")
}

/// Where the state file of the daemon serving `session` lives.
///
/// `state-<session>.json`, with every byte outside `[A-Za-z0-9._-]`
/// percent-encoded so a session name can neither leave the directory nor
/// collide with another name: `a/b` and `a_b` are two files.
#[must_use]
pub fn state_file(state_dir: &Path, session: &str) -> PathBuf {
    use std::fmt::Write as _;
    let mut name = String::from("state-");
    for b in session.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
            name.push(char::from(b));
        } else {
            let _ = write!(name, "%{b:02X}");
        }
    }
    name.push_str(".json");
    state_dir.join(name)
}

/// Write state atomically and durably: temp file beside the target, `fsync`,
/// rename, `fsync` the directory.
///
/// Beside, not in `/tmp`: `rename` is only atomic within a filesystem, and a
/// state directory on a different mount from the temp directory would turn this
/// into a copy that can be interrupted half-way. The file is synced before the
/// rename so the name never points at blocks that were not written, and the
/// directory after it so the rename itself survives a crash.
pub fn save(state_dir: &Path, session: &str, state: &State) -> Result<()> {
    use std::io::Write as _;
    std::fs::create_dir_all(state_dir)?;
    let target = state_file(state_dir, session);
    let tmp = target.with_extension(format!("tmp{}", std::process::id()));
    let json = serde_json::to_vec_pretty(state)
        .map_err(|e| artm_core::Error::Config(format!("serialising daemon state: {e}")))?;
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &target)?;
        std::fs::File::open(state_dir)?.sync_all()
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written?;
    Ok(())
}

/// Move a state file that could not be used out of the way, keeping it.
///
/// Returns where it went. The next save would otherwise overwrite the only
/// copy of whatever the file still held.
fn set_aside(path: &Path, now_ms: u64) -> Option<PathBuf> {
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!(".corrupt-{now_ms}"));
    let aside = PathBuf::from(aside);
    std::fs::rename(path, &aside).ok().map(|()| aside)
}

/// The run slot a daemon must start at, given the run directories on disk.
///
/// One past the highest slot of any `artmd-<raw id>` directory under
/// `runs_dir`, or 0. This is the counter that matters when the state file is
/// lost: a run directory is named after the run's id, so a counter that
/// restarted below an existing directory would send the next run into an old
/// run's transcript. A directory whose name does not parse is ignored; an
/// unreadable `runs_dir` is 0, and the per-mint check in the daemon still
/// refuses to reuse a directory that exists.
#[must_use]
pub fn run_slot_floor(runs_dir: &Path) -> u32 {
    let Ok(entries) = std::fs::read_dir(runs_dir) else { return 0 };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let raw: u64 = name.to_str()?.strip_prefix("artmd-")?.parse().ok()?;
            let id = RunId::from_raw(raw)?;
            artm_core::Key::slot(id).checked_add(1)
        })
        .max()
        .unwrap_or(0)
}

/// What [`load`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub state: State,
    /// Things a person should be told, for the log.
    pub warnings: Vec<String>,
    /// Whether a state file existed and could not be used — torn, corrupt,
    /// unreadable or from another version. The counters in `state` are then
    /// zero and must be rebuilt from what is on disk.
    pub failed: bool,
}

/// Read state back, degrading to none.
///
/// A missing file is not a warning — a first start is the normal case — but a
/// corrupt or future-versioned one is, because silently forgetting a user's
/// sessions is the kind of thing they should be told about. Such a file is
/// moved aside (to `state-<session>.json.corrupt-<ms>`) rather than left for the next save to
/// overwrite.
///
/// The default session adopts the pre-session-name `state.json` when its own
/// file does not exist yet. No other session does: that file was written by
/// whichever daemon saved last, and only the default one can claim it without
/// guessing.
#[must_use]
pub fn load(state_dir: &Path, session: &str, now_ms: u64) -> Loaded {
    let path = state_file(state_dir, session);
    let mut warnings = Vec::new();
    if session == artm_proto::DEFAULT_SESSION && !path.exists() {
        let legacy = legacy_state_file(state_dir);
        if legacy.exists() {
            match std::fs::rename(&legacy, &path) {
                Ok(()) => warnings.push(format!(
                    "{} was adopted as {}; state is now kept per session",
                    legacy.display(),
                    path.display()
                )),
                Err(e) => warnings.push(format!(
                    "{} could not be moved to {} ({e}); starting with no prior state",
                    legacy.display(),
                    path.display()
                )),
            }
        }
    }
    let fail = |mut warnings: Vec<String>, why: String| {
        let kept = set_aside(&path, now_ms)
            .map_or_else(String::new, |aside| format!("; it was kept as {}", aside.display()));
        warnings.push(format!("{why}; starting with no prior state{kept}"));
        Loaded { state: State::default(), warnings, failed: true }
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Loaded { state: State::default(), warnings, failed: false };
        }
        Err(e) => {
            // Not set aside: a file that cannot be read cannot be moved
            // knowingly either, and the error may be transient.
            warnings.push(format!(
                "{} could not be read ({e}); starting with no prior state",
                path.display()
            ));
            return Loaded { state: State::default(), warnings, failed: true };
        }
    };
    match serde_json::from_slice::<State>(&bytes) {
        Ok(s) if s.version == STATE_VERSION => Loaded { state: s, warnings, failed: false },
        Ok(s) => fail(
            warnings,
            format!(
                "{} is version {} and this daemon writes version {STATE_VERSION}",
                path.display(),
                s.version
            ),
        ),
        Err(e) => fail(warnings, format!("{} is not valid daemon state ({e})", path.display())),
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
            next_session_slot: 1,
        }
    }

    const S: &str = artm_proto::DEFAULT_SESSION;

    #[test]
    fn state_survives_a_round_trip_through_the_file() {
        let dir = scratch("persist-round");
        save(&dir, S, &sample()).expect("save");
        let loaded = load(&dir, S, 0);
        assert_eq!(loaded.state, sample());
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert!(!loaded.failed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_first_start_finds_nothing_and_says_nothing() {
        let dir = scratch("persist-empty");
        let loaded = load(&dir, S, 0);
        assert_eq!(loaded.state, State::default());
        assert!(loaded.warnings.is_empty(), "a missing state file is the normal first start");
        assert!(!loaded.failed, "and nothing failed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A corrupt file is kept, under a name the next save will not write to.
    /// It used to stay where it was and be overwritten ten seconds later, which
    /// destroyed the only copy of whatever it still held.
    #[test]
    fn a_corrupt_state_file_is_set_aside_rather_than_overwritten() {
        let dir = scratch("persist-corrupt");
        std::fs::write(state_file(&dir, S), b"{ this is not json").expect("write");
        let loaded = load(&dir, S, 1234);
        assert_eq!(loaded.state, State::default(), "degraded to no prior state");
        assert!(loaded.failed, "and says the counters must be rebuilt");
        assert_eq!(loaded.warnings.len(), 1);
        assert!(loaded.warnings[0].contains("not valid daemon state"), "{:?}", loaded.warnings);
        let aside = dir.join(format!("state-{S}.json.corrupt-1234"));
        assert_eq!(std::fs::read(&aside).expect("kept"), b"{ this is not json");
        assert!(loaded.warnings[0].contains("corrupt-1234"), "and says where");
        assert!(!state_file(&dir, S).exists(), "the next save writes a fresh file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_state_file_from_a_future_daemon_is_refused_rather_than_guessed_at() {
        let dir = scratch("persist-future");
        let mut future = sample();
        future.version = STATE_VERSION + 7;
        save(&dir, S, &future).expect("save");
        let loaded = load(&dir, S, 5);
        assert_eq!(loaded.state, State::default());
        assert!(loaded.failed);
        assert!(loaded.warnings[0].contains("version"), "{:?}", loaded.warnings[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two daemons with different `--session` names keep two files, and only
    /// the default one adopts the file they all used to share.
    #[test]
    fn state_is_kept_per_session_and_the_default_adopts_the_old_shared_file() {
        let dir = scratch("persist-session");
        let mut shared = sample();
        shared.next_run_slot = 77;
        std::fs::write(legacy_state_file(&dir), serde_json::to_vec(&shared).unwrap()).unwrap();

        let other = load(&dir, "work", 0);
        assert_eq!(other.state, State::default(), "another session does not claim it");
        assert!(legacy_state_file(&dir).exists(), "and does not move it");

        let default = load(&dir, S, 0);
        assert_eq!(default.state.next_run_slot, 77, "the default session adopts it");
        assert!(!legacy_state_file(&dir).exists());
        assert!(state_file(&dir, S).exists());

        let mut mine = sample();
        mine.next_run_slot = 5;
        save(&dir, "work", &mine).unwrap();
        assert_eq!(load(&dir, "work", 0).state.next_run_slot, 5);
        assert_eq!(load(&dir, S, 0).state.next_run_slot, 77, "neither overwrote the other");

        assert_ne!(state_file(&dir, "a/b"), state_file(&dir, "a_b"));
        assert_eq!(state_file(&dir, "../x").parent(), Some(dir.as_path()), "it stays put");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The run counter is rebuilt from the run directories, so a lost state
    /// file cannot send a new run into an old run's directory.
    #[test]
    fn the_run_counter_floor_is_one_past_the_highest_run_directory() {
        let dir = scratch("persist-floor");
        assert_eq!(run_slot_floor(&dir.join("absent")), 0);
        for slot in [0u32, 4, 2] {
            let raw = RunId::from_parts(slot, 1).raw();
            std::fs::create_dir_all(dir.join(format!("artmd-{raw}"))).unwrap();
        }
        std::fs::create_dir_all(dir.join("12345")).unwrap();
        std::fs::create_dir_all(dir.join("artmd-junk")).unwrap();
        std::fs::create_dir_all(dir.join("artmd-0")).unwrap();
        assert_eq!(run_slot_floor(&dir), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The write must not be able to leave a half-file where the state was. A
    /// reader can only ever see the old file or the new one.
    #[test]
    fn saving_twice_leaves_one_file_and_no_temporaries() {
        let dir = scratch("persist-atomic");
        save(&dir, S, &sample()).expect("first");
        let mut second = sample();
        second.saved_ms = 9;
        save(&dir, S, &second).expect("second");
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .expect("read_dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![format!("state-{S}.json")], "{entries:?}");
        assert_eq!(load(&dir, S, 0).state.saved_ms, 9);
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
