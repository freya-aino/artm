//! The transcript **file**: where it lives, how it is opened, what it costs.
//!
//! [`artm_provider::transcript`] owns the format and deliberately owns nothing
//! else — no paths, no `fs`, no clock. This module is the other half: it puts
//! the file in the run directory, opens it for append, and reads it back when a
//! run is recovered.
//!
//! The split follows the one `artm-shell` makes between its state machine and
//! its driver. A format that can be tested with no filesystem has rails that
//! are actually covered; a file that can be opened without a conversation in
//! hand can be tested for the things files get wrong.
//!
//! ## Why the run directory
//!
//! [ADR-0040] argues it at length and the short version is three facts.
//! `state.json` treats a version mismatch as corruption and migrates nothing,
//! so a transcript sharing that file would be discarded by an upgrade;
//! [ADR-0039] designates the run directory as the surface that is *reclaimed on
//! a policy rather than discarded on a namespace exit*, which is exactly what
//! evidence needs; and one file per run means a damaged transcript
//! costs one agent rather than every session the daemon was holding.
//!
//! ## The one way this can destroy something
//!
//! `run.retain` sweeps run directories, so **reclamation and recovery are the
//! same mechanism pointed in opposite directions**. A sweep must not reclaim a
//! directory whose agent is live or intended to resume, and `Finished` is *not
//! terminal* — answering a finished run puts it back to work. The sweep lives
//! in `artmd` and does not exist yet; [`is_sweepable`] is here so that when it
//! does, the predicate it needs is one function with a test rather than a
//! `matches!` at a call site.
//!
//! [ADR-0040]: ../../../SPEC.md
//! [ADR-0039]: ../../../SPEC.md

use std::fs::{File, OpenOptions};
use std::io::BufReader;
use std::path::{Path, PathBuf};

use artm_core::{Error, Result, TaskState};
use artm_provider::conv::{Conversation, Message, SystemPrompt};
use artm_provider::model::Model;
use artm_provider::transcript::{self, Header, Restored, TranscriptError};

/// The transcript's name inside a run directory.
///
/// `.jsonl` rather than `.json` because it is not one document: a reader that
/// tried to parse the whole file as JSON would fail on the second line, and
/// saying so in the extension is cheaper than saying it in a comment somebody
/// has to find.
pub const TRANSCRIPT_FILE: &str = "conversation.jsonl";

/// Where a run's transcript lives.
#[must_use]
pub fn transcript_path(run_dir: &Path) -> PathBuf {
    run_dir.join(TRANSCRIPT_FILE)
}

/// The first `conversation.N.jsonl` in `run_dir` that does not exist.
///
/// Probed rather than counted, so a directory somebody has tidied does not
/// make this overwrite the one file it was asked to preserve. The ceiling is
/// arbitrary and generous; a run that has been cleared a thousand times has a
/// different problem.
fn next_free_rotation(run_dir: &Path) -> Result<PathBuf> {
    for n in 1..=1000u32 {
        let candidate = run_dir.join(format!("conversation.{n}.jsonl"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(Error::Capacity(format!(
        "{} already holds a thousand put-aside transcripts",
        run_dir.display()
    )))
}

/// Truncate `path` to the end of its last complete line, if it does not end on
/// one.
///
/// The same rule [`artm_provider::transcript::read`] applies when it reports
/// `dropped_partial_tail`: a final line without a newline is a write that did
/// not finish. Found by scanning back from the end rather than reading the
/// whole file, because the fragment is at most one record.
fn drop_torn_tail(path: &Path) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let mut end = len;
    let mut buf = [0u8; 4096];
    // Walk back in blocks until a newline is found or the start is reached.
    while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let n = usize::try_from(end - start).unwrap_or(buf.len());
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..n])?;
        if let Some(i) = buf[..n].iter().rposition(|&b| b == b'\n') {
            end = start + i as u64 + 1;
            break;
        }
        end = start;
    }
    if end < len {
        tracing::warn!(
            path = %path.display(),
            dropped = len - end,
            "cutting a torn final record off the transcript before appending to it"
        );
        file.set_len(end)?;
        file.sync_all()?;
    }
    Ok(())
}

/// An open transcript, appended to as the conversation grows.
///
/// Holds the file rather than a path, so an append cannot silently land in a
/// directory that was swept out from under it — the descriptor keeps the inode
/// alive, and a reclaimed-mid-run transcript ends up written to a file nobody
/// can find rather than written somewhere wrong. That is the better of the two
/// failures and it is deliberate.
#[derive(Debug)]
pub struct RunTranscript {
    writer: transcript::Writer<File>,
    path: PathBuf,
    /// Where [`Self::restart`] moved the transcript this one replaced, so the
    /// note about throwing a turn away can say where it went.
    put_aside: Option<PathBuf>,
}

impl RunTranscript {
    /// Start a run's transcript, writing the header.
    ///
    /// Fails if one already exists. A second `create` on the same run directory
    /// means two agents believe they own one run, which is worse to paper over
    /// than to refuse: the file is the thing recovery trusts.
    pub fn create(run_dir: &Path, model: Model, system: &SystemPrompt) -> Result<Self> {
        let path = transcript_path(run_dir);
        let file = OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                Error::Refused(format!(
                    "a transcript already exists at {}: two agents cannot share one run \
                     directory, and overwriting it would discard the conversation recovery \
                     depends on",
                    path.display()
                ))
            } else {
                Error::Io(e)
            }
        })?;
        let writer = transcript::Writer::create(file, &Header::new(model, system))?;
        tracing::debug!(path = %path.display(), "transcript created");
        Ok(Self { writer, path, put_aside: None })
    }

    /// Start a run's transcript and write the conversation it already holds.
    ///
    /// The pairing this exists for: a transcript handed to
    /// [`crate::Run::attach_transcript`] must already hold **every** message
    /// the run does, because from then on the run appends only what it pushes.
    /// `begin` is how a fresh run gets one — the file ends up holding the task
    /// message — and [`Self::resume`] is how a recovered one does, where the
    /// file is where the conversation came from. Pairing them the other way
    /// round writes the start of the conversation twice or not at all.
    pub fn begin(run_dir: &Path, model: Model, conversation: &Conversation) -> Result<Self> {
        let mut t = Self::create(run_dir, model, conversation.system())?;
        for m in conversation.messages() {
            t.append(m)?;
        }
        Ok(t)
    }

    /// Put the existing transcript aside and start a new one.
    ///
    /// For the two commands that replace a run's conversation without replacing
    /// the run: `/clear`, which starts a new conversation in the same worktree,
    /// and `/retry`, which rewinds to just before the last turn. Both need the
    /// file on disk to agree with the conversation in memory afterwards —
    /// otherwise a restart would recover a conversation containing the turn the
    /// user had just thrown away, which is worse than no recovery at all.
    ///
    /// **The old transcript is kept, not deleted.** It is renamed to
    /// `conversation.1.jsonl`, `conversation.2.jsonl` and so on, taking the
    /// first free number, because the whole value of a transcript is that it
    /// records what happened and a command named `clear` should clear the
    /// *context* rather than the evidence. The numbering is found by probing
    /// rather than stored, so it survives anything else having removed one.
    ///
    /// A rotation that cannot be done is an error and not a silent overwrite:
    /// `create` refuses an existing file by design, and this is the one caller
    /// allowed to get past that refusal — by moving the file, never by
    /// truncating it.
    pub fn restart(run_dir: &Path, model: Model, conversation: &Conversation) -> Result<Self> {
        let path = transcript_path(run_dir);
        let mut moved = None;
        if path.exists() {
            let put_aside = next_free_rotation(run_dir)?;
            std::fs::rename(&path, &put_aside).map_err(|e| {
                Error::Io(std::io::Error::new(
                    e.kind(),
                    format!(
                        "could not put {} aside as {}: {e}",
                        path.display(),
                        put_aside.display()
                    ),
                ))
            })?;
            tracing::info!(
                from = %path.display(),
                to = %put_aside.display(),
                "the transcript was put aside; a new conversation starts here"
            );
            moved = Some(put_aside);
        }
        let mut fresh = Self::begin(run_dir, model, conversation)?;
        fresh.put_aside = moved;
        Ok(fresh)
    }

    /// Where the transcript this one replaced was put, if this one was started
    /// by [`Self::restart`] and there was one to move.
    #[must_use]
    pub fn put_aside(&self) -> Option<&Path> {
        self.put_aside.as_deref()
    }

    /// Continue an existing transcript after a restart.
    ///
    /// Opens for append and writes no second header. The file must exist:
    /// resuming a run whose transcript is missing is not resuming, and
    /// [`read`] is what a caller uses to find out whether there is one.
    ///
    /// **A torn final line is cut off first.** [`read`] drops a final line with
    /// no newline — the append a crash interrupted — but the bytes are still in
    /// the file, and appending after them would glue the next record onto the
    /// fragment. That line is then no longer last, so every later `read` would
    /// refuse it as [`TranscriptError::TornRecord`] and the run would be
    /// unrecoverable for good. So the file is truncated to the end of its last
    /// complete line before it is reopened: exactly what `read` already
    /// discarded, and nothing else.
    pub fn resume(run_dir: &Path) -> Result<Self> {
        let path = transcript_path(run_dir);
        drop_torn_tail(&path)?;
        let file = OpenOptions::new().append(true).open(&path)?;
        tracing::debug!(path = %path.display(), "transcript reopened for append");
        Ok(Self { writer: transcript::Writer::resume(file), path, put_aside: None })
    }

    /// Append one message, then flush.
    ///
    /// Flushed per message on purpose. The cost is one small write per turn,
    /// measured against the thing it buys: a crash loses at most the turn in
    /// flight, and the reader drops a torn final line rather than refusing the
    /// run. A buffered writer would trade that for throughput nobody needs —
    /// a turn is a network round trip, so the write is never the slow part.
    pub fn append(&mut self, message: &Message) -> Result<()> {
        self.writer.append(message)?;
        Ok(())
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A transcript pointed at `/dev/full`, whose every append is `ENOSPC`.
    ///
    /// The fault path — a disk that fills mid-run — is the one thing about this
    /// module that cannot be provoked with an ordinary file, because the
    /// descriptor is already open and no permission change reaches it. A real
    /// `File` on a real device that really refuses writes is closer to the case
    /// than a mock writer would be, and it is why `RunTranscript` can stay
    /// `File`-shaped rather than generic for the sake of a test. `None` where
    /// there is no `/dev/full` to open.
    #[cfg(test)]
    pub(crate) fn to_dev_full() -> Option<Self> {
        // Absent is a skip; present and unopenable is a failure worth seeing,
        // because a test that quietly stops testing is the thing being avoided.
        if !Path::new("/dev/full").exists() {
            return None;
        }
        let file = OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("/dev/full exists, so it opens for writing");
        Some(Self {
            writer: transcript::Writer::resume(file),
            path: PathBuf::from("/dev/full"),
            put_aside: None,
        })
    }
}

/// Read a run's transcript back, for recovery.
///
/// `Ok(None)` means there is no transcript: a run that never started one, or a
/// run directory from before transcripts existed. That is a different answer
/// from a damaged one and callers act on it differently — no transcript is
/// `RunEvent::Orphaned`'s case, which it has always been, while a damaged one
/// is a run that *should* have been recoverable and is not.
pub fn read(run_dir: &Path) -> Result<Option<Restored>> {
    let path = transcript_path(run_dir);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Io(e)),
    };
    match transcript::read(BufReader::new(file)) {
        Ok(restored) => {
            if restored.dropped_partial_tail {
                tracing::warn!(
                    path = %path.display(),
                    "the transcript's final record was a partial write and was dropped; \
                     the run lost the turn that was in flight"
                );
            }
            Ok(Some(restored))
        }
        // An empty file is a `create` that got no further. Nothing was lost,
        // and reporting it as damage would send a user looking for a problem
        // that is just an absence with a different shape.
        Err(TranscriptError::Empty) => Ok(None),
        Err(e) => Err(Error::Config(format!("{}: {e}", path.display()))),
    }
}

/// Whether a run directory may be reclaimed by the `run.retain` sweep.
///
/// Two conditions, and the second is the one that will be got wrong:
///
/// 1. The run is past the retention horizon.
/// 2. The run is **terminal** — and `Finished` is not. Answering a finished run
///    puts it back to work, which `artm-core` states and `artmd`'s `RunTable`
///    relies on. A sweep that treated `Finished` as done would delete the
///    transcript of the agent the human was about to answer.
///
/// This exists as a function rather than a `matches!` at the sweep's call site
/// because the sweep does not exist yet and this is the part of it worth
/// writing down early: the failure is silent, destroys the only copy, and looks
/// correct in review.
#[must_use]
pub fn is_sweepable(state: TaskState, age_ms: u64, retain_ms: u64) -> bool {
    terminal_for_retention(state) && age_ms >= retain_ms
}

/// Whether a state means "nothing will ever be added to this conversation".
#[must_use]
pub fn terminal_for_retention(state: TaskState) -> bool {
    match state {
        // Answerable, so not done with. `Finished` is the trap.
        TaskState::Finished
        | TaskState::AwaitingInput
        | TaskState::Working
        | TaskState::Starting
        | TaskState::Idle
        | TaskState::Stalled
        | TaskState::Unknown => false,
        TaskState::Failed | TaskState::Killed => true,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use artm_provider::conv::Role;
    use serde_json::json;

    use super::*;

    /// A directory of its own, removed when it goes out of scope.
    ///
    /// `pub(crate)` because `state`'s tests write a run's conversation to a
    /// real file too, and two definitions of "a scratch directory" is two
    /// things that can leak.
    pub(crate) struct Scratch(pub(crate) PathBuf);

    impl Scratch {
        pub(crate) fn new(tag: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let p = std::env::temp_dir()
                .join(format!("artm-transcript-{tag}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&p).expect("scratch");
            Self(p)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn system() -> SystemPrompt {
        SystemPrompt { static_part: "contract".into(), volatile_part: "this run".into() }
    }

    fn conversation() -> Conversation {
        let mut c = Conversation::new(system(), "do the thing");
        c.push_assistant(vec![json!({
            "type": "thinking",
            "thinking": "a plan",
            "signature": "YmluZC10by10aGlzLWNvbnZlcnNhdGlvbg==",
        })]);
        c.push(Message::tool_result("tu_1", "ok", false));
        c
    }

    #[test]
    fn a_conversation_written_out_reads_back_identical() {
        let s = Scratch::new("roundtrip");
        let c = conversation();
        RunTranscript::begin(&s.0, Model::default(), &c).expect("write");

        let back = read(&s.0).expect("read").expect("a transcript exists");
        assert_eq!(back.conversation.messages(), c.messages(), "every block, verbatim");
        assert_eq!(back.conversation.system(), &system());
        assert!(!back.dropped_partial_tail);
    }

    #[test]
    fn the_transcript_lands_in_the_run_directory_under_a_known_name() {
        let s = Scratch::new("path");
        RunTranscript::begin(&s.0, Model::default(), &conversation()).expect("write");
        assert!(s.0.join(TRANSCRIPT_FILE).is_file());
        assert_eq!(transcript_path(&s.0), s.0.join("conversation.jsonl"));
    }

    /// No transcript is a different answer from a damaged one, and the caller
    /// acts on it differently.
    #[test]
    fn a_run_directory_with_no_transcript_reads_as_none_not_an_error() {
        let s = Scratch::new("absent");
        assert!(read(&s.0).expect("not an error").is_none());
    }

    /// `/clear` and `/retry` both land here: the file on disk has to agree with
    /// the conversation in memory afterwards, or a restart recovers the turn
    /// the user had just thrown away.
    #[test]
    fn a_restart_puts_the_old_transcript_aside_rather_than_deleting_it() {
        let s = Scratch::new("restart");
        let first = RunTranscript::begin(&s.0, Model::default(), &conversation())
            .expect("the first transcript");
        assert_eq!(first.path(), transcript_path(&s.0));
        drop(first);

        let fresh = Conversation::new(system(), "a different objective");
        let second = RunTranscript::restart(&s.0, Model::default(), &fresh).expect("the second");
        assert_eq!(second.path(), transcript_path(&s.0), "the live one keeps the name");

        let aside = s.0.join("conversation.1.jsonl");
        assert!(aside.exists(), "the old one is kept: {:?}", std::fs::read_dir(&s.0));
        assert_eq!(second.put_aside(), Some(aside.as_path()), "and says where it went");

        // And what each file holds is the conversation it belongs to.
        let now = read(&s.0).expect("readable").expect("present");
        assert_eq!(now.conversation.len(), 1);
        assert_eq!(now.conversation.messages()[0].content[0]["text"], "a different objective");
    }

    /// Cleared twice, two files put aside, neither overwriting the other.
    #[test]
    fn a_second_restart_takes_the_next_free_number() {
        let s = Scratch::new("restart-twice");
        drop(RunTranscript::begin(&s.0, Model::default(), &conversation()).expect("first"));
        drop(
            RunTranscript::restart(&s.0, Model::default(), &Conversation::new(system(), "two"))
                .expect("second"),
        );
        drop(
            RunTranscript::restart(&s.0, Model::default(), &Conversation::new(system(), "three"))
                .expect("third"),
        );
        assert!(s.0.join("conversation.1.jsonl").exists());
        assert!(s.0.join("conversation.2.jsonl").exists());
        assert!(transcript_path(&s.0).exists());
    }

    /// A run directory with no transcript yet is not an error to restart: it is
    /// the ordinary case for a run nobody asked to persist.
    #[test]
    fn a_restart_with_nothing_to_put_aside_simply_begins() {
        let s = Scratch::new("restart-empty");
        let t = RunTranscript::restart(&s.0, Model::default(), &conversation())
            .expect("nothing to rotate is not a failure");
        assert_eq!(t.path(), transcript_path(&s.0));
        assert!(!s.0.join("conversation.1.jsonl").exists(), "nothing was put aside");
        assert_eq!(t.put_aside(), None, "and it does not claim otherwise");
    }

    /// A `create` that got no further is an absence with a different shape, not
    /// damage to report.
    #[test]
    fn an_empty_transcript_file_reads_as_none() {
        let s = Scratch::new("empty");
        std::fs::write(transcript_path(&s.0), b"").expect("touch");
        assert!(read(&s.0).expect("not an error").is_none());
    }

    #[test]
    fn a_damaged_transcript_is_an_error_naming_the_file() {
        let s = Scratch::new("damaged");
        std::fs::write(transcript_path(&s.0), b"not json at all\n").expect("write");
        let e = read(&s.0).expect_err("damage is not an absence");
        let msg = e.to_string();
        assert!(msg.contains("conversation.jsonl"), "names the file: {msg}");
    }

    /// Two agents cannot share one run directory, and the file is the thing
    /// recovery trusts.
    #[test]
    fn creating_a_second_transcript_in_one_run_directory_is_refused() {
        let s = Scratch::new("twice");
        RunTranscript::begin(&s.0, Model::default(), &conversation()).expect("first");
        let e = RunTranscript::create(&s.0, Model::default(), &system())
            .expect_err("the second must be refused");
        assert!(matches!(e, Error::Refused(_)), "got {e:?}");
        assert!(e.to_string().contains("two agents cannot share one run directory"));
    }

    /// The restart path: reopen, append, and get one transcript rather than two
    /// concatenated.
    #[test]
    fn resume_continues_the_same_transcript_rather_than_starting_a_second() {
        let s = Scratch::new("resume");
        RunTranscript::begin(&s.0, Model::default(), &conversation()).expect("write");

        let mut t = RunTranscript::resume(&s.0).expect("resume");
        t.append(&Message::assistant(vec![json!({ "type": "text", "text": "back" })]))
            .expect("append");
        t.append(&Message::user_text("and on")).expect("append");

        let back = read(&s.0).expect("read").expect("exists");
        assert_eq!(back.conversation.len(), 5);
        assert_eq!(back.conversation.messages()[4].role, Role::User);
    }

    /// H3: a crash mid-append leaves a torn final line. Resuming must cut it
    /// off, or the next record is glued to the fragment and the file is
    /// unreadable from then on.
    #[test]
    fn a_torn_tail_is_cut_off_on_resume_so_the_next_append_stays_readable() {
        use std::io::Write as _;

        let s = Scratch::new("resume-torn");
        RunTranscript::begin(&s.0, Model::default(), &conversation()).expect("write");
        let whole = std::fs::read(transcript_path(&s.0)).expect("read bytes");
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(transcript_path(&s.0))
                .expect("open for the torn write");
            f.write_all(br#"{"role":"assistant","content":[{"type":"te"#).expect("tear");
        }
        let torn = read(&s.0).expect("a torn tail is readable").expect("exists");
        assert!(torn.dropped_partial_tail);

        let mut t = RunTranscript::resume(&s.0).expect("resume");
        assert_eq!(
            std::fs::read(transcript_path(&s.0)).expect("read bytes"),
            whole,
            "exactly the fragment was removed"
        );
        t.append(&Message::assistant(vec![json!({ "type": "text", "text": "back" })]))
            .expect("append");
        t.append(&Message::user_text("and on")).expect("append");
        drop(t);

        let back = read(&s.0).expect("still readable after the append").expect("exists");
        assert!(!back.dropped_partial_tail);
        assert_eq!(back.conversation.len(), 5);
        assert_eq!(back.conversation.messages()[3].content[0]["text"], "back");
    }

    #[test]
    fn resuming_a_run_with_no_transcript_fails_rather_than_creating_one() {
        let s = Scratch::new("resume-absent");
        assert!(RunTranscript::resume(&s.0).is_err());
        assert!(!transcript_path(&s.0).exists(), "a failed resume leaves no file behind");
    }

    /// The trap this module exists to not fall into. `Finished` is answerable,
    /// so sweeping it deletes the conversation the human was about to continue.
    #[test]
    fn a_finished_run_is_never_sweepable_because_answering_it_resumes_it() {
        let past = u64::MAX;
        assert!(
            !is_sweepable(TaskState::Finished, past, 0),
            "answering a finished run puts it back to work; its transcript is live"
        );
        assert!(!terminal_for_retention(TaskState::Finished));
    }

    #[test]
    fn only_failed_and_killed_are_terminal_for_retention() {
        for s in [TaskState::Failed, TaskState::Killed] {
            assert!(terminal_for_retention(s), "{s:?}");
        }
        for s in [
            TaskState::Starting,
            TaskState::Working,
            TaskState::Idle,
            TaskState::AwaitingInput,
            TaskState::Stalled,
            TaskState::Finished,
            TaskState::Unknown,
        ] {
            assert!(!terminal_for_retention(s), "{s:?}");
        }
    }

    #[test]
    fn a_terminal_run_is_swept_only_once_it_is_past_the_horizon() {
        let day = 86_400_000;
        assert!(!is_sweepable(TaskState::Failed, day, 14 * day), "inside the horizon");
        assert!(is_sweepable(TaskState::Failed, 14 * day, 14 * day), "exactly at it");
        assert!(is_sweepable(TaskState::Killed, 20 * day, 14 * day), "past it");
    }
}
