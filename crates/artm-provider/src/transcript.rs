//! The on-disk form of a conversation: one JSON object per line, appended.
//!
//! [ADR-0040] requires a conversation to survive the process holding it. This
//! module owns the **format** and nothing else: no paths, no `fs`, no clock.
//! The writer takes an [`io::Write`], the reader takes an [`io::BufRead`], and
//! the file — where it lives, when it is created, when it is reclaimed — is
//! `artm-run`'s and `artm-agent`'s. That split is the same one `artm-shell`
//! makes between its state machine and its driver, for the same reason: a
//! format you can test with no filesystem is a format whose rails are actually
//! covered.
//!
//! ## Why append-only, in a second medium
//!
//! [`Conversation`] is append-only *by construction* — no `remove`, no
//! `truncate`, no `messages_mut` — because an edit to an earlier turn
//! invalidates every signed thinking block after it. A file that is appended to
//! one record at a time is the same invariant expressed on disk, so this layer
//! cannot violate the in-memory one even by accident. A format that rewrote the
//! file each turn could.
//!
//! ## Why the blocks survive the round trip
//!
//! A [`Message`]'s content is `Vec<Value>` so that a turn can be replayed to
//! the API unchanged. That makes it writable to disk unchanged for free, and the
//! rule this module inherits is strict: a record is written as it arrived and
//! read as it was written. Nothing here normalises, reorders or re-serialises a
//! block on the way through.
//!
//! [ADR-0040]: ../../../SPEC.md

use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};

use crate::conv::{Conversation, Message, SystemPrompt};
use crate::model::Model;

/// The format version written into every transcript's header.
///
/// A version this build does not understand is a refusal naming both numbers,
/// rather than a best-effort read: a conversation half-understood is worse than
/// one honestly unreadable, which is the stance `schema_version` takes in
/// `artm-config`.
pub const TRANSCRIPT_VERSION: u32 = 1;

/// The first line of a transcript, which is **not** a message.
///
/// The system prompt lives here rather than in the message stream because
/// `Conversation::new` puts the human's task first and the first message must be
/// a user message. A system prompt written as a message would read back as a
/// conversation the API rejects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub version: u32,
    pub model: Model,
    /// The contract half of the system prompt: identical for every turn.
    pub static_part: String,
    /// The per-run half.
    pub volatile_part: String,
}

impl Header {
    /// The header for a conversation about to be written.
    #[must_use]
    pub fn new(model: Model, system: &SystemPrompt) -> Self {
        Self {
            version: TRANSCRIPT_VERSION,
            model,
            static_part: system.static_part.clone(),
            volatile_part: system.volatile_part.clone(),
        }
    }

    /// The system prompt this header carries.
    #[must_use]
    pub fn system(&self) -> SystemPrompt {
        SystemPrompt {
            static_part: self.static_part.clone(),
            volatile_part: self.volatile_part.clone(),
        }
    }
}

/// What a transcript could not be read as.
///
/// Separate from [`artm_core::Error`] because every variant here is a case a
/// caller may reasonably act on differently: a torn tail is resumable, a torn
/// middle is not, and an unknown version is a build problem rather than a data
/// problem.
#[derive(Debug)]
pub enum TranscriptError {
    /// The file was empty. Not an error at the format level — a caller that
    /// just created one will see this — but never a conversation.
    Empty,
    /// The header line did not parse.
    BadHeader(String),
    /// `version` is not one this build understands.
    UnknownVersion { found: u32, understood: u32 },
    /// A record other than the last did not parse. The file is damaged rather
    /// than interrupted, and skipping a turn would be worse than stopping —
    /// especially for a signed block, where a gap invalidates what follows.
    TornRecord { line: usize, detail: String },
    /// The records parsed but do not form a conversation the API would accept.
    /// Carries `Conversation::validate`'s own sentence.
    NotSendable(String),
    /// The reader failed.
    Io(io::Error),
}

impl std::fmt::Display for TranscriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "the transcript is empty"),
            Self::BadHeader(d) => write!(f, "the transcript header did not parse: {d}"),
            Self::UnknownVersion { found, understood } => write!(
                f,
                "transcript format {found} is not one this build understands; it reads {understood}"
            ),
            Self::TornRecord { line, detail } => {
                write!(f, "transcript record on line {line} is damaged: {detail}")
            }
            Self::NotSendable(d) => write!(f, "the restored conversation cannot be sent: {d}"),
            Self::Io(e) => write!(f, "reading the transcript: {e}"),
        }
    }
}

impl std::error::Error for TranscriptError {}

impl From<io::Error> for TranscriptError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// What a read recovered.
#[derive(Debug)]
pub struct Restored {
    pub conversation: Conversation,
    pub model: Model,
    /// `tool_use` ids from a trailing assistant turn that nothing answered.
    ///
    /// Non-empty when the process died **mid-turn**: the model had answered
    /// and the tool results had not been appended. A resumed run owes these an
    /// answer, which is what keeps a question asked just before a crash from
    /// being discarded — see [`Conversation::restore_suspended`].
    pub pending: Vec<String>,
    /// True when the final line was a partial write that was dropped.
    ///
    /// Surfaced rather than swallowed: the caller is the only thing that knows
    /// whether a lost final turn matters, and a run that silently lost one is a
    /// run reporting something artm did not observe.
    pub dropped_partial_tail: bool,
}

/// Appends records to a transcript.
///
/// Holds no buffer of its own beyond the writer's: every [`Self::append`] is a
/// complete line, so an interrupted process can only ever leave a partial final
/// line, which the reader drops.
#[derive(Debug)]
pub struct Writer<W: Write> {
    inner: W,
}

impl<W: Write> Writer<W> {
    /// Begin a transcript by writing its header.
    pub fn create(mut inner: W, header: &Header) -> io::Result<Self> {
        write_line(&mut inner, header)?;
        Ok(Self { inner })
    }

    /// Continue an existing transcript, writing no header.
    ///
    /// The caller is asserting that `inner` is positioned at the end of a file
    /// that already has one. Nothing here can check that, which is why it is a
    /// differently-named constructor rather than a flag.
    #[must_use]
    pub const fn resume(inner: W) -> Self {
        Self { inner }
    }

    /// Append one message, exactly as it is.
    pub fn append(&mut self, message: &Message) -> io::Result<()> {
        write_line(&mut self.inner, message)?;
        self.inner.flush()
    }

    /// Append every message a conversation holds. For writing one out whole.
    pub fn append_all(&mut self, conversation: &Conversation) -> io::Result<()> {
        for m in conversation.messages() {
            write_line(&mut self.inner, m)?;
        }
        self.inner.flush()
    }

    /// The writer back, for a caller that needs to sync or close it.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.inner
    }
}

fn write_line<T: Serialize, W: Write>(w: &mut W, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *w, value).map_err(io::Error::other)?;
    w.write_all(b"\n")
}

/// Read a transcript back into a conversation.
///
/// The rails, in the order they matter, because a transcript is read after a
/// crash and every one of these is a case that will happen:
///
/// 1. A **trailing** partial line is dropped and reported. The last append may
///    have been interrupted; one lost turn is recoverable, refusing to load the
///    run is not.
/// 2. A partial line **anywhere else** is [`TranscriptError::TornRecord`].
/// 3. The result is validated before it is handed back.
/// 4. An unknown header version is refused rather than guessed at.
///
/// The conversation is rebuilt through [`Conversation::restore`], never through
/// a derived `Deserialize`: a blanket one would be a back door around
/// append-only, since it can construct any shape including a truncated one.
pub fn read<R: BufRead>(mut reader: R) -> std::result::Result<Restored, TranscriptError> {
    let mut lines: Vec<String> = Vec::new();
    loop {
        let mut buf = String::new();
        let n = reader.read_line(&mut buf)?;
        if n == 0 {
            break;
        }
        lines.push(buf);
    }

    // A final line with no newline is a write that did not finish. Anything
    // else that fails to parse is damage, which rail 2 refuses.
    let mut dropped_partial_tail = false;
    if let Some(last) = lines.last()
        && !last.ends_with('\n')
    {
        lines.pop();
        dropped_partial_tail = true;
    }

    let mut lines = lines.into_iter();
    let Some(header_line) = lines.next() else {
        return Err(TranscriptError::Empty);
    };
    let header: Header = serde_json::from_str(header_line.trim_end())
        .map_err(|e| TranscriptError::BadHeader(e.to_string()))?;
    if header.version != TRANSCRIPT_VERSION {
        return Err(TranscriptError::UnknownVersion {
            found: header.version,
            understood: TRANSCRIPT_VERSION,
        });
    }

    let mut messages = Vec::new();
    for (i, line) in lines.enumerate() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let m: Message =
            serde_json::from_str(trimmed).map_err(|e| TranscriptError::TornRecord {
                // +2: one for the header, one for 1-based numbering.
                line: i + 2,
                detail: e.to_string(),
            })?;
        messages.push(m);
    }

    // `restore_suspended` rather than `restore`: a transcript may legitimately
    // end on an assistant turn, and refusing one meant a run killed mid-turn
    // could not be recovered at all.
    let (conversation, pending) = Conversation::restore_suspended(header.system(), messages)
        .map_err(TranscriptError::NotSendable)?;
    Ok(Restored { conversation, model: header.model, pending, dropped_partial_tail })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::conv::Role;

    fn system() -> SystemPrompt {
        SystemPrompt {
            static_part: "the contract".to_owned(),
            volatile_part: "this run".to_owned(),
        }
    }

    /// The case recovery exists for, and the one that could not be read back
    /// at all: the process died after the model answered and before the tool
    /// results were appended, so the transcript ends on an assistant turn.
    #[test]
    fn a_transcript_that_ends_mid_turn_is_recovered_with_its_question_intact() {
        let mut out = Vec::new();
        let mut w = Writer::create(&mut out, &Header::new(Model::default(), &system()))
            .expect("created");
        w.append(&Message::user_text("fix the build")).expect("appended");
        w.append(&Message::assistant(vec![
            json!({"type": "text", "text": "I need a decision."}),
            json!({"type": "tool_use", "id": "toolu_9", "name": "ask_user",
                   "input": {"question": "May I force-push?"}}),
        ]))
        .expect("appended");
        // and then the process died.

        let restored = read(std::io::Cursor::new(out)).expect("a mid-turn transcript recovers");
        assert_eq!(restored.conversation.len(), 2, "both messages survive");
        assert_eq!(
            restored.pending,
            vec!["toolu_9".to_owned()],
            "the unanswered call is reported, so the resumed run can answer it"
        );
        assert!(!restored.dropped_partial_tail, "nothing was torn");
        // The question itself is still there to be shown to the person.
        let last = restored.conversation.messages().last().expect("a message");
        assert_eq!(last.content[1]["input"]["question"], "May I force-push?");
        // And it is not sendable as it stands, which is exactly right: it is
        // suspended until somebody answers.
        assert!(restored.conversation.validate().is_err());
    }

    /// A conversation that ends on a user message owes nothing.
    #[test]
    fn a_transcript_that_ends_between_turns_has_nothing_pending() {
        let mut out = Vec::new();
        let mut w = Writer::create(&mut out, &Header::new(Model::default(), &system()))
            .expect("created");
        w.append(&Message::user_text("fix the build")).expect("appended");
        let restored = read(std::io::Cursor::new(out)).expect("recovered");
        assert!(restored.pending.is_empty());
        assert!(restored.conversation.validate().is_ok(), "and it can be sent as it stands");
    }

    /// Damage is still damage. Recovering a suspended conversation must not
    /// become a way to accept a conversation with holes in it.
    #[test]
    fn a_transcript_whose_roles_do_not_alternate_is_still_refused() {
        let mut out = Vec::new();
        let mut w = Writer::create(&mut out, &Header::new(Model::default(), &system()))
            .expect("created");
        w.append(&Message::user_text("one")).expect("appended");
        w.append(&Message::user_text("two")).expect("appended");
        let e = read(std::io::Cursor::new(out)).expect_err("two user messages in a row");
        assert!(matches!(e, TranscriptError::NotSendable(_)), "{e:?}");
    }

    /// A thinking block's signature is bound to the conversation, so a
    /// transcript that does not return the block byte-identical has corrupted
    /// the run it was meant to save. This is the test the whole module exists
    /// for.
    #[test]
    fn an_opaque_block_survives_the_round_trip_unchanged() {
        let thinking = json!({
            "type": "thinking",
            "thinking": "weighing two approaches",
            "signature": "c2lnbmF0dXJlLWJvdW5kLXRvLXRoaXMtY29udmVyc2F0aW9u",
            "a_field_this_build_has_never_heard_of": { "nested": [1, 2, 3] },
        });
        let mut conv = Conversation::new(system(), "do the thing");
        conv.push_assistant(vec![thinking.clone()]);
        conv.push(Message::tool_result("tu_1", "ok", false));

        let mut buf = Vec::new();
        let mut w = Writer::create(&mut buf, &Header::new(Model::default(), conv.system()))
            .expect("create");
        w.append_all(&conv).expect("append");

        let back = read(buf.as_slice()).expect("read");
        assert_eq!(back.conversation.messages(), conv.messages(), "every block, verbatim");
        assert_eq!(
            back.conversation.messages()[1].content[0],
            thinking,
            "the unknown field and the signature both survived"
        );
        assert!(!back.dropped_partial_tail);
    }

    #[test]
    fn the_system_prompt_round_trips_and_is_not_a_message() {
        let conv = Conversation::new(system(), "task");
        let mut buf = Vec::new();
        let mut w = Writer::create(&mut buf, &Header::new(Model::default(), conv.system()))
            .expect("create");
        w.append_all(&conv).expect("append");

        let back = read(buf.as_slice()).expect("read");
        assert_eq!(back.conversation.system(), &system());
        assert_eq!(back.conversation.len(), 1, "the header is not counted as a message");
        assert_eq!(back.conversation.messages()[0].role, Role::User);
    }

    /// Rail 1: the process died mid-append. One turn is lost and the run loads.
    #[test]
    fn a_torn_final_line_is_dropped_and_reported() {
        let mut conv = Conversation::new(system(), "task");
        conv.push_assistant(vec![json!({ "type": "text", "text": "thinking" })]);
        conv.push(Message::tool_result("tu_1", "ok", false));

        let mut buf = Vec::new();
        let mut w = Writer::create(&mut buf, &Header::new(Model::default(), conv.system()))
            .expect("create");
        w.append_all(&conv).expect("append");
        // A partial record, as an interrupted write leaves it.
        buf.extend_from_slice(br#"{"role":"assistant","content":[{"type":"te"#);

        let back = read(buf.as_slice()).expect("a torn tail must still load");
        assert!(back.dropped_partial_tail, "the caller is told a turn was lost");
        assert_eq!(back.conversation.len(), 3);
    }

    /// Rail 2: damage in the middle would silently skip a turn, and a gap
    /// invalidates every signed block after it.
    #[test]
    fn a_torn_record_in_the_middle_is_refused_rather_than_skipped() {
        let mut buf = Vec::new();
        let mut w =
            Writer::create(&mut buf, &Header::new(Model::default(), &system())).expect("create");
        w.append(&Message::user_text("task")).expect("append");
        buf.extend_from_slice(b"{\"role\":\"assistant\",\"conte\n");
        buf.extend_from_slice(b"{\"role\":\"user\",\"content\":[]}\n");

        let e = read(buf.as_slice()).expect_err("damage in the middle must stop the read");
        match e {
            TranscriptError::TornRecord { line, .. } => assert_eq!(line, 3),
            other => panic!("expected a torn record, got {other:?}"),
        }
    }

    /// Rail 3: the shape the API rejects is caught here, not as a 400 mid-turn.
    #[test]
    fn a_conversation_that_could_not_be_sent_is_refused_on_read() {
        let mut buf = Vec::new();
        let mut w =
            Writer::create(&mut buf, &Header::new(Model::default(), &system())).expect("create");
        w.append(&Message::user_text("task")).expect("append");
        w.append(&Message::user_text("two user messages in a row")).expect("append");

        let e = read(buf.as_slice()).expect_err("alternation is a requirement");
        match e {
            TranscriptError::NotSendable(d) => {
                assert!(d.contains("alternate"), "carries validate's own sentence: {d}");
            }
            other => panic!("expected NotSendable, got {other:?}"),
        }
    }

    /// Rail 4: a version from the future is a refusal naming both numbers.
    #[test]
    fn an_unknown_format_version_is_refused_naming_both_numbers() {
        let mut buf = Vec::new();
        let header = Header { version: 99, ..Header::new(Model::default(), &system()) };
        let mut w = Writer::create(&mut buf, &header).expect("create");
        w.append(&Message::user_text("task")).expect("append");

        let e = read(buf.as_slice()).expect_err("an unknown version must not be guessed at");
        match e {
            TranscriptError::UnknownVersion { found, understood } => {
                assert_eq!((found, understood), (99, TRANSCRIPT_VERSION));
            }
            other => panic!("expected UnknownVersion, got {other:?}"),
        }
        assert!(e.to_string().contains("99"), "the message names what it found");
    }

    #[test]
    fn an_empty_transcript_is_empty_rather_than_a_parse_failure() {
        let e = read(&b""[..]).expect_err("no header, no conversation");
        assert!(matches!(e, TranscriptError::Empty), "got {e:?}");
    }

    #[test]
    fn a_header_alone_is_not_a_conversation() {
        let mut buf = Vec::new();
        Writer::create(&mut buf, &Header::new(Model::default(), &system())).expect("create");
        let e = read(buf.as_slice()).expect_err("a conversation needs a message");
        assert!(matches!(e, TranscriptError::NotSendable(_)), "got {e:?}");
    }

    /// `resume` writes no header, so an append after a restart continues the
    /// file rather than starting a second transcript inside it.
    #[test]
    fn resume_appends_without_writing_a_second_header() {
        let mut buf = Vec::new();
        let mut w =
            Writer::create(&mut buf, &Header::new(Model::default(), &system())).expect("create");
        w.append(&Message::user_text("task")).expect("append");

        let mut w = Writer::resume(&mut buf);
        w.append(&Message::assistant(vec![json!({ "type": "text", "text": "hi" })]))
            .expect("append");
        w.append(&Message::user_text("and back")).expect("append");

        let back = read(buf.as_slice()).expect("read");
        assert_eq!(back.conversation.len(), 3);
        assert_eq!(buf.iter().filter(|b| **b == b'\n').count(), 4, "one header, three messages");
    }

    #[test]
    fn every_append_is_one_whole_line_so_a_crash_can_only_tear_the_last() {
        let mut buf = Vec::new();
        let mut w =
            Writer::create(&mut buf, &Header::new(Model::default(), &system())).expect("create");
        for i in 0..5 {
            w.append(&Message::user_text(format!("message {i}"))).expect("append");
        }
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(text.lines().count(), 6);
        for line in text.lines() {
            serde_json::from_str::<serde_json::Value>(line).expect("every line parses on its own");
        }
    }
}
