//! The control channel: what the shell tells artm out of band.
//!
//! Exit status, working directory and job identity do not travel in the terminal
//! stream. They come down a FIFO instead, for one reason: the terminal stream
//! can be wrong. A command can leave the cursor anywhere, clear the screen,
//! enter the alternate screen, or stop mid-line, and a human attached to the
//! same shell can interleave output of their own at any moment. Scraping `$?`
//! out of that is guesswork; reading it off a pipe is not.
//!
//! A FIFO rather than a unix socket because bash can `exec {fd}>path` on a FIFO
//! and cannot connect to an `AF_UNIX` socket, and the integration is restricted
//! to shell builtins — the sandbox may have no coreutils to call.
//!
//! The grammar is one record per line, space separated, with any field that can
//! contain a space emitted through bash's `${var@Q}` and unquoted here:
//!
//! ```text
//! A <seq> <actor> <cwd@Q> <envhash> [<pid> <pgid|->]
//!                                        prompt drawn; the shell is idle
//! C <seq|-> <actor> <cmd@Q|->            a command is starting
//! E <seq> <exit> <flags>                 a turn finished
//! J <job> <pgid> <leader> <state>        a job was backgrounded
//! ```
//!
//! Trailing fields are optional on purpose: a record from an older rc, which
//! lacks the shell's own `$$` and process group on `A`, still parses, and the
//! fields it lacks read as unknown rather than as an error.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use crate::framing::TurnSeq;

/// Create the control FIFO and open artm's end of it.
///
/// Opened **read-write**, which looks odd and is load-bearing twice over. A
/// read-only open blocks until a writer arrives, so artm could not open the
/// FIFO before launching the shell that writes to it; and once open it would
/// see EOF every time the shell's last writer closed, which happens whenever a
/// subshell exits. With a writer of artm's own permanently present there is
/// neither problem, and the fd stays readable-or-empty for the life of the run.
///
/// Mode 0600: control records carry the working directory and every command a
/// human typed in the shell.
///
/// **Never through a symlink.** The directory the FIFO lives in is writable
/// from inside the sandbox, so whatever is at `path` may have been planted
/// there: a symlink to a file artm can write would turn this open into a write
/// primitive outside the sandbox. So the entry is created and opened relative
/// to a descriptor on its directory: any existing entry is unlinked (a
/// relaunch into the same run directory gets a fresh FIFO), the FIFO is made
/// with `mknodat`, opened with `O_NOFOLLOW`, and the opened descriptor is
/// `fstat`ed and refused unless it is a FIFO. An entry planted between the
/// unlink and the `mknodat` makes the `mknodat` fail, which is refused too.
pub fn open_fifo(path: &Path) -> Result<OwnedFd, artm_core::Error> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};

    let io = |e: rustix::io::Errno| artm_core::Error::Io(std::io::Error::from(e));
    let name = path.file_name().ok_or_else(|| {
        artm_core::Error::Config(format!("{} names no file for a FIFO", path.display()))
    })?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let dir = rustix::fs::open(
        parent,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(io)?;

    match rustix::fs::unlinkat(&dir, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
        Err(e) => return Err(io(e)),
    }
    rustix::fs::mknodat(&dir, name, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).map_err(io)?;

    // Non-blocking from the start: this fd is read from an event loop, and one
    // blocking read would stall every other shell in the daemon.
    let fd = rustix::fs::openat(
        &dir,
        name,
        OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io)?;
    let st = rustix::fs::fstat(&fd).map_err(io)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Fifo {
        return Err(artm_core::Error::Refused(format!(
            "{} is not the FIFO artm just made; refusing to use it",
            path.display()
        )));
    }
    Ok(fd)
}

/// Who is driving the shell for this record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// artm dispatched this on the model's behalf.
    Agent,
    /// A human typed it while attached to the pane.
    Human,
}

/// One line of the control channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// A prompt was drawn: the shell is at rest and ready for the next turn.
    /// Carries the cwd and an environment fingerprint, so a turn can be told
    /// that its shell moved under it.
    ///
    /// `shell` is bash's own `$$` and process group **as bash sees them**,
    /// which is in whatever PID namespace the sandbox gave it. `None` from an
    /// rc that does not report them.
    Prompt {
        seq: Option<TurnSeq>,
        actor: Actor,
        cwd: PathBuf,
        env_hash: u64,
        shell: Option<ShellIds>,
    },
    /// A command is about to run. For a human's command the text comes from
    /// `$BASH_COMMAND`, never from parsing the echo off the screen.
    Began { seq: Option<TurnSeq>, actor: Actor, command: Option<String> },
    /// A turn ended, with the exit status read directly rather than inferred.
    ///
    /// `stopped` is reported by the shell rather than deduced from the exit
    /// code: a suspended command yields 148 (`128 + SIGTSTP`), but so does a
    /// command that genuinely chose to exit 148, and confusing the two would
    /// background a command that had simply finished.
    Ended { seq: TurnSeq, exit: i32, stopped: bool },
    /// A job was put in the background and is now artm's to track.
    Job { job: u64, pgid: i32, leader: i32, state: String },
}

/// The shell's own process identity, as reported by the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellIds {
    /// `$$`.
    pub pid: i32,
    /// Its process group, read from `/proc/$$/stat`. `None` where `/proc` was
    /// not readable.
    pub pgid: Option<i32>,
}

/// Why a control line could not be read.
///
/// A malformed record is never guessed at: the caller degrades the turn's
/// confidence and says so, which is strictly better than inventing an exit
/// status for a command whose fate is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtlError {
    Empty,
    UnknownKind(char),
    MissingField { kind: char, field: &'static str },
    BadField { kind: char, field: &'static str, got: String },
}

impl std::fmt::Display for CtlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "empty control line"),
            Self::UnknownKind(c) => write!(f, "unknown control record {c:?}"),
            Self::MissingField { kind, field } => {
                write!(f, "control record {kind:?} is missing {field}")
            }
            Self::BadField { kind, field, got } => {
                write!(f, "control record {kind:?} has a bad {field}: {got:?}")
            }
        }
    }
}

/// Parse one control line.
pub fn parse(line: &[u8]) -> Result<Record, CtlError> {
    let s = String::from_utf8_lossy(line);
    let s = s.trim_end_matches(['\n', '\r']);
    if s.is_empty() {
        return Err(CtlError::Empty);
    }
    let mut rest = s;
    let kind_tok = take(&mut rest).ok_or(CtlError::Empty)?;
    let kind = kind_tok.chars().next().ok_or(CtlError::Empty)?;

    match kind {
        'A' => {
            let seq = opt_seq(&mut rest, 'A')?;
            let actor = actor(&mut rest, 'A')?;
            let cwd = field(&mut rest, 'A', "cwd")?;
            // A missing or unreadable fingerprint is not worth failing the
            // record over: it only drives "N variables changed".
            let env_hash = take(&mut rest).and_then(|t| t.parse().ok()).unwrap_or(0);
            // Likewise the shell's identity: absent from an older rc, and a
            // garbled one is unknown rather than fatal.
            let shell = opt_i32(&mut rest)
                .filter(|p| *p > 0)
                .map(|pid| ShellIds { pid, pgid: opt_i32(&mut rest).filter(|g| *g > 0) });
            Ok(Record::Prompt { seq, actor, cwd: PathBuf::from(cwd), env_hash, shell })
        }
        'C' => {
            let seq = opt_seq(&mut rest, 'C')?;
            let actor = actor(&mut rest, 'C')?;
            let command = field(&mut rest, 'C', "command").ok().filter(|c| c != "-");
            Ok(Record::Began { seq, actor, command })
        }
        'E' => {
            let seq = opt_seq(&mut rest, 'E')?
                .ok_or(CtlError::MissingField { kind: 'E', field: "seq" })?;
            let exit_tok =
                take(&mut rest).ok_or(CtlError::MissingField { kind: 'E', field: "exit" })?;
            let exit = exit_tok.parse().map_err(|_| CtlError::BadField {
                kind: 'E',
                field: "exit",
                got: exit_tok.clone(),
            })?;
            // An absent flags field means "not stopped": an older or partially
            // installed integration must not look like a suspended job.
            let stopped = take(&mut rest).as_deref() == Some("stopped");
            Ok(Record::Ended { seq, exit, stopped })
        }
        'J' => {
            let job = num(&mut rest, 'J', "job")?;
            let pgid =
                opt_i32(&mut rest).ok_or(CtlError::MissingField { kind: 'J', field: "pgid" })?;
            let leader =
                opt_i32(&mut rest).ok_or(CtlError::MissingField { kind: 'J', field: "leader" })?;
            let state = take(&mut rest).unwrap_or_else(|| "running".into());
            Ok(Record::Job { job, pgid, leader, state })
        }
        other => Err(CtlError::UnknownKind(other)),
    }
}

fn actor(rest: &mut &str, kind: char) -> Result<Actor, CtlError> {
    match take(rest).as_deref() {
        Some("agent") => Ok(Actor::Agent),
        Some("human") => Ok(Actor::Human),
        Some(got) => Err(CtlError::BadField { kind, field: "actor", got: got.to_owned() }),
        None => Err(CtlError::MissingField { kind, field: "actor" }),
    }
}

/// A sequence number, or `-` for "not part of a turn" — which is what a human's
/// own command at the prompt reports.
fn opt_seq(rest: &mut &str, kind: char) -> Result<Option<TurnSeq>, CtlError> {
    let tok = take(rest).ok_or(CtlError::MissingField { kind, field: "seq" })?;
    if tok == "-" {
        return Ok(None);
    }
    tok.parse().map(|n| Some(TurnSeq(n))).map_err(|_| CtlError::BadField {
        kind,
        field: "seq",
        got: tok,
    })
}

fn num(rest: &mut &str, kind: char, field: &'static str) -> Result<u64, CtlError> {
    let tok = take(rest).ok_or(CtlError::MissingField { kind, field })?;
    tok.parse().map_err(|_| CtlError::BadField { kind, field, got: tok })
}

fn opt_i32(rest: &mut &str) -> Option<i32> {
    let t = take(rest)?;
    if t == "-" { None } else { t.parse().ok() }
}

fn field(rest: &mut &str, kind: char, field: &'static str) -> Result<String, CtlError> {
    take(rest).ok_or(CtlError::MissingField { kind, field })
}

/// Take the next token, honouring bash's two quoting forms.
///
/// `${var@Q}` emits `'plain'` when it can and `$'ansi\nc'` when the value needs
/// escapes — a cwd with a newline in it, for instance. Both must be understood,
/// because the choice is bash's and not ours.
fn take(rest: &mut &str) -> Option<String> {
    let s = rest.trim_start_matches(' ');
    if s.is_empty() {
        *rest = "";
        return None;
    }
    if let Some(body) = s.strip_prefix("$'") {
        let (raw, after) = scan_single(body, Quoting::AnsiC);
        *rest = after;
        return Some(unescape_ansi_c(&raw));
    }
    if let Some(body) = s.strip_prefix('\'') {
        let (raw, after) = scan_single(body, Quoting::Plain);
        *rest = after;
        return Some(raw);
    }
    let end = s.find(' ').unwrap_or(s.len());
    let (tok, after) = s.split_at(end);
    *rest = after;
    Some(tok.to_owned())
}

/// Which of bash's two single-quote forms a token is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quoting {
    /// `'...'`: every character is literal, a backslash included. The only way
    /// to embed a quote is to close, escape and reopen: `'\''`.
    Plain,
    /// `$'...'`: a backslash escapes the character after it, a quote included.
    AnsiC,
}

/// Scan to the closing single quote.
///
/// In the plain form a backslash is an ordinary character: a cwd of `/srv/x\`
/// is rendered `'/srv/x\'`, and treating that backslash as an escape would
/// swallow the closing quote. The `'\''` idiom is recognised at the quote
/// instead. Inside `$'...'` a backslash escapes whatever follows it, and the
/// pair is kept verbatim for [`unescape_ansi_c`].
///
/// Walks by `char_indices`, never by byte arithmetic, so no slice can start
/// inside a multi-byte character. Returns the rest of the line after the
/// closing quote. An unterminated token yields what there is rather than
/// dropping the record.
fn scan_single(body: &str, quoting: Quoting) -> (String, &str) {
    let mut out = String::with_capacity(body.len());
    let mut it = body.char_indices();
    while let Some((i, c)) = it.next() {
        match c {
            '\\' if quoting == Quoting::AnsiC => {
                out.push('\\');
                if let Some((_, escaped)) = it.next() {
                    out.push(escaped);
                }
            }
            '\'' => {
                // `'\''` -- a closing quote, an escaped quote, a reopening quote.
                if quoting == Quoting::Plain && body[i..].starts_with(r"'\''") {
                    out.push('\'');
                    // The three ASCII characters after this one.
                    it.nth(2);
                    continue;
                }
                return (out, &body[i + 1..]);
            }
            other => out.push(other),
        }
    }
    (out, "")
}

/// Decode bash's ANSI-C quoting, as produced by `$'...'`.
fn unescape_ansi_c(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('a') => out.push('\u{7}'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('v') => out.push('\u{b}'),
            Some('e' | 'E') => out.push('\u{1b}'),
            Some('\\') => out.push('\\'),
            Some('\'') => out.push('\''),
            Some('"') => out.push('"'),
            Some('x') => {
                let mut v = 0u32;
                let mut n = 0;
                while n < 2 {
                    match it.peek().and_then(|c| c.to_digit(16)) {
                        Some(d) => {
                            v = v * 16 + d;
                            it.next();
                            n += 1;
                        }
                        None => break,
                    }
                }
                if n > 0 {
                    push_byte_or_char(&mut out, v);
                } else {
                    out.push_str("\\x");
                }
            }
            Some(d @ '0'..='7') => {
                let mut v = d.to_digit(8).unwrap_or(0);
                let mut n = 1;
                while n < 3 {
                    match it.peek().and_then(|c| c.to_digit(8)) {
                        Some(d) => {
                            v = v * 8 + d;
                            it.next();
                            n += 1;
                        }
                        None => break,
                    }
                }
                push_byte_or_char(&mut out, v);
            }
            Some('u' | 'U') => {
                let mut v = 0u32;
                let mut n = 0;
                while n < 8 {
                    match it.peek().and_then(|c| c.to_digit(16)) {
                        Some(d) => {
                            v = v * 16 + d;
                            it.next();
                            n += 1;
                        }
                        None => break,
                    }
                }
                if let Some(c) = char::from_u32(v) {
                    out.push(c);
                }
            }
            // An unknown escape keeps its backslash rather than vanishing: the
            // value is a path, and silently dropping a character from a path is
            // how you delete the wrong directory.
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// A `\x`/octal escape names a byte, not a code point. Bytes above 0x7f are not
/// valid UTF-8 on their own, so they are replaced rather than mangled.
fn push_byte_or_char(out: &mut String, v: u32) {
    if v < 0x80 {
        if let Some(c) = char::from_u32(v) {
            out.push(c);
        }
    } else {
        out.push(char::REPLACEMENT_CHARACTER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These are lines captured from a real bash running the rendered rc file,
    /// not lines invented to match the parser.
    #[test]
    fn a_real_prompt_record_parses() {
        let line = b"A 0 human '/home/u/proj' 744819276";
        assert_eq!(
            parse(line).unwrap(),
            Record::Prompt {
                seq: Some(TurnSeq(0)),
                actor: Actor::Human,
                cwd: PathBuf::from("/home/u/proj"),
                env_hash: 744_819_276,
                shell: None,
            }
        );
    }

    #[test]
    fn a_real_turn_begin_and_end_parse() {
        assert_eq!(
            parse(b"C 1 agent -").unwrap(),
            Record::Began { seq: Some(TurnSeq(1)), actor: Actor::Agent, command: None }
        );
        assert_eq!(
            parse(b"E 1 0 -").unwrap(),
            Record::Ended { seq: TurnSeq(1), exit: 0, stopped: false }
        );
    }

    #[test]
    fn a_humans_command_has_no_seq_and_carries_its_text() {
        let r = parse(b"C - human 'echo hello'").unwrap();
        assert_eq!(
            r,
            Record::Began { seq: None, actor: Actor::Human, command: Some("echo hello".into()) }
        );
    }

    #[test]
    fn a_command_with_embedded_quotes_survives_bash_quoting() {
        // bash renders an embedded single quote as `'\''`. Getting this wrong
        // truncates the command text at the first apostrophe.
        let r = parse(br"C - human 'echo '\''hi there'\'' now'").unwrap();
        let Record::Began { command: Some(c), .. } = r else { panic!("{r:?}") };
        assert_eq!(c, "echo 'hi there' now");
    }

    #[test]
    fn an_ansi_c_quoted_field_is_decoded() {
        // bash switches to `$'...'` when the value needs escapes. This record
        // is the shape real bash emitted for a PS1 assignment.
        let r = parse(b"C - human $'PS1=\\'\\E]133;A\\a\\''").unwrap();
        let Record::Began { command: Some(c), .. } = r else { panic!("{r:?}") };
        assert!(c.contains('\u{1b}'), "\\E became a real escape: {c:?}");
        assert!(c.starts_with("PS1="), "{c:?}");
    }

    #[test]
    fn a_cwd_containing_a_space_is_one_field() {
        let r = parse(b"A 3 agent '/home/u/my project' 42").unwrap();
        let Record::Prompt { cwd, env_hash, .. } = r else { panic!("{r:?}") };
        assert_eq!(cwd, PathBuf::from("/home/u/my project"));
        assert_eq!(env_hash, 42, "the field after a quoted one is still found");
    }

    #[test]
    fn a_cwd_containing_a_newline_round_trips() {
        // Legal on Linux, and exactly the case `${var@Q}` switches quoting for.
        let r = parse(b"A 1 agent $'/home/u/we\\nird' 7").unwrap();
        let Record::Prompt { cwd, .. } = r else { panic!("{r:?}") };
        assert_eq!(cwd, PathBuf::from("/home/u/we\nird"));
    }

    #[test]
    fn a_detached_job_record_parses() {
        assert_eq!(
            parse(b"J 1 41231 41232 running").unwrap(),
            Record::Job { job: 1, pgid: 41231, leader: 41232, state: "running".into() }
        );
    }

    #[test]
    fn a_suspended_turn_says_so_rather_than_relying_on_its_exit_code() {
        // 148 is `128 + SIGTSTP`, but a command may also exit 148 of its own
        // accord. Only the flag distinguishes "suspended, background it" from
        // "finished, move on".
        assert_eq!(
            parse(b"E 7 148 stopped").unwrap(),
            Record::Ended { seq: TurnSeq(7), exit: 148, stopped: true }
        );
        assert_eq!(
            parse(b"E 7 148 -").unwrap(),
            Record::Ended { seq: TurnSeq(7), exit: 148, stopped: false }
        );
    }

    #[test]
    fn a_negative_exit_from_a_signal_parses() {
        let Record::Ended { exit, .. } = parse(b"E 2 -1 -").unwrap() else { panic!() };
        assert_eq!(exit, -1);
    }

    #[test]
    fn malformed_records_are_errors_not_guesses() {
        // Inventing an exit status for a command whose fate is unknown is worse
        // than admitting the record was unreadable.
        assert_eq!(parse(b"").unwrap_err(), CtlError::Empty);
        assert_eq!(parse(b"   ").unwrap_err(), CtlError::Empty);
        assert_eq!(parse(b"Z 1 2 3").unwrap_err(), CtlError::UnknownKind('Z'));
        assert!(matches!(parse(b"E 1 notanumber -"), Err(CtlError::BadField { .. })));
        assert!(matches!(parse(b"E").unwrap_err(), CtlError::MissingField { .. }));
        assert!(matches!(
            parse(b"A 1 robot '/x' 0"),
            Err(CtlError::BadField { field: "actor", .. })
        ));
    }

    #[test]
    fn a_trailing_newline_is_not_part_of_the_last_field() {
        let Record::Prompt { env_hash, .. } = parse(b"A 0 human '/x' 99\n").unwrap() else {
            panic!()
        };
        assert_eq!(env_hash, 99);
    }

    #[test]
    fn a_missing_env_hash_degrades_rather_than_failing() {
        // The fingerprint only drives "N variables changed". Losing it must not
        // cost us the cwd, which drives much more.
        let r = parse(b"A 0 human '/x'").unwrap();
        let Record::Prompt { cwd, env_hash, .. } = r else { panic!("{r:?}") };
        assert_eq!(cwd, PathBuf::from("/x"));
        assert_eq!(env_hash, 0);
    }

    #[test]
    fn ansi_c_escapes_decode() {
        assert_eq!(unescape_ansi_c(r"a\nb"), "a\nb");
        assert_eq!(unescape_ansi_c(r"a\tb"), "a\tb");
        assert_eq!(unescape_ansi_c(r"\E["), "\u{1b}[");
        assert_eq!(unescape_ansi_c(r"\x41\x42"), "AB");
        assert_eq!(unescape_ansi_c(r"\101"), "A");
        assert_eq!(unescape_ansi_c(r"A"), "A");
        assert_eq!(unescape_ansi_c(r"\\"), "\\");
        assert_eq!(unescape_ansi_c(r"\'"), "'");
        // An unknown escape keeps its backslash: this is a path, and silently
        // dropping a character from a path is how you touch the wrong file.
        assert_eq!(unescape_ansi_c(r"\q"), r"\q");
        assert_eq!(unescape_ansi_c("trailing\\"), "trailing\\");
    }

    #[test]
    fn an_unterminated_quote_yields_what_there_is() {
        let r = parse(b"C - human 'echo unterminated").unwrap();
        let Record::Began { command: Some(c), .. } = r else { panic!("{r:?}") };
        assert_eq!(c, "echo unterminated");
    }

    #[test]
    fn invalid_utf8_does_not_panic() {
        let _ = parse(&[b'A', b' ', b'0', b' ', b'h', b'u', b'm', b'a', b'n', b' ', 0xff, 0xfe]);
    }

    #[test]
    fn a_multibyte_path_is_not_split_mid_character() {
        let r = parse("A 0 human '/home/u/프로젝트' 1".as_bytes()).unwrap();
        let Record::Prompt { cwd, .. } = r else { panic!("{r:?}") };
        assert_eq!(cwd, PathBuf::from("/home/u/프로젝트"));
    }

    fn cwd_of(line: &str) -> PathBuf {
        match parse(line.as_bytes()).unwrap() {
            Record::Prompt { cwd, .. } => cwd,
            r => panic!("{r:?}"),
        }
    }

    #[test]
    fn a_backslash_before_a_multibyte_character_does_not_panic() {
        // `cd 'a\é'`: bash renders the cwd as `'/a\é'`, plain-quoted, and the
        // backslash in it is a literal character. Stepping two bytes past it
        // landed inside `é` and the next slice panicked.
        assert_eq!(cwd_of(r"A 0 human '/a\é' 1"), PathBuf::from(r"/a\é"));
        assert_eq!(cwd_of("A 0 human '/x\\\u{1F600}y' 1"), PathBuf::from("/x\\\u{1F600}y"));
    }

    #[test]
    fn a_trailing_backslash_in_a_plain_quoted_value_does_not_swallow_the_quote() {
        // `${PWD@Q}` for `/srv/x\` is `'/srv/x\'`. If the backslash escaped the
        // quote, the env hash would be read as part of the path.
        let r = parse(br"A 0 human '/srv/x\' 42 100 100").unwrap();
        let Record::Prompt { cwd, env_hash, shell, .. } = r else { panic!("{r:?}") };
        assert_eq!(cwd, PathBuf::from(r"/srv/x\"));
        assert_eq!(env_hash, 42);
        assert_eq!(shell, Some(ShellIds { pid: 100, pgid: Some(100) }));
    }

    #[test]
    fn the_quote_idiom_still_works_next_to_a_literal_backslash() {
        // The value `x\'y` renders as `'x\'\''y'`: a literal backslash, then the
        // close-escape-reopen idiom.
        assert_eq!(cwd_of(r"A 0 human 'x\'\''y' 1"), PathBuf::from(r"x\'y"));
        assert_eq!(cwd_of(r"A 0 human ''\''' 1"), PathBuf::from("'"));
    }

    #[test]
    fn ansi_c_quoting_escapes_quotes_and_backslashes() {
        assert_eq!(cwd_of(r"A 0 human $'/a\'b' 1"), PathBuf::from("/a'b"));
        assert_eq!(cwd_of(r"A 0 human $'/a\\' 1"), PathBuf::from(r"/a\"));
        assert_eq!(cwd_of("A 0 human $'/\u{e9}\\n\u{e9}' 1"), PathBuf::from("/\u{e9}\n\u{e9}"));
        // A backslash before a multi-byte character inside `$'...'` keeps both.
        assert_eq!(cwd_of("A 0 human $'/a\\\u{e9}' 1"), PathBuf::from("/a\\\u{e9}"));
        // An escape cut off by the end of the line keeps its backslash.
        assert_eq!(cwd_of(r"A 0 human $'/a\"), PathBuf::from(r"/a\"));
    }

    #[test]
    fn the_shells_own_ids_are_optional_on_a_prompt_record() {
        let ids = |line: &[u8]| match parse(line).unwrap() {
            Record::Prompt { shell, .. } => shell,
            r => panic!("{r:?}"),
        };
        assert_eq!(ids(b"A 0 human '/x' 7 321 321"), Some(ShellIds { pid: 321, pgid: Some(321) }));
        assert_eq!(ids(b"A 0 human '/x' 7 321 -"), Some(ShellIds { pid: 321, pgid: None }));
        assert_eq!(ids(b"A 0 human '/x' 7"), None, "an older rc");
        assert_eq!(ids(b"A 0 human '/x' 7 junk 5"), None, "garbled is unknown, not fatal");
        assert_eq!(ids(b"A 0 human '/x' 7 0 0"), None, "pid 0 is never a shell");
    }

    /// A tiny deterministic generator: no dependency, and the same inputs every
    /// run so a failure reproduces.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(self.0 >> 33).unwrap_or(0)
        }
    }

    #[test]
    fn no_control_line_panics_the_parser() {
        // The FIFO is writable by anything in the sandbox. Every input must be
        // a record or an error, never a panic. Built from the alphabet that
        // matters: quotes, backslashes, `$`, spaces, and multi-byte characters
        // of every width.
        const ATOMS: &[&str] = &[
            "'",
            "\\",
            "$",
            "$'",
            " ",
            "a",
            "A",
            "C",
            "E",
            "J",
            "-",
            "0",
            "7",
            "\u{e9}",
            "\u{20ac}",
            "\u{1F600}",
            "\n",
            "'\\''",
            "\\'",
            "human",
            "agent",
        ];
        let mut rng = Lcg(0x5eed);
        for _ in 0..20_000 {
            let len = rng.next() % 24;
            let mut line = String::new();
            for _ in 0..len {
                line.push_str(ATOMS[rng.next() % ATOMS.len()]);
            }
            let _ = parse(line.as_bytes());
            let _ = parse(format!("A 0 human {line}").as_bytes());
            let _ = parse(format!("C - human {line}").as_bytes());
        }
        // And raw bytes, including truncated UTF-8 sequences.
        for _ in 0..20_000 {
            let len = rng.next() % 24;
            let mut line = b"A 0 human '".to_vec();
            for _ in 0..len {
                line.push(u8::try_from(rng.next() & 0xff).unwrap_or(0));
            }
            let _ = parse(&line);
        }
    }

    #[test]
    fn a_symlink_planted_at_the_fifo_path_is_never_followed() {
        let dir = std::env::temp_dir().join(format!(
            "artm-ctl-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim");
        std::fs::write(&victim, b"precious").unwrap();
        let ctl = dir.join("ctl");
        std::os::unix::fs::symlink(&victim, &ctl).unwrap();

        let fd = open_fifo(&ctl).expect("a fresh FIFO replaces the planted link");
        let st = rustix::fs::fstat(&fd).unwrap();
        assert_eq!(rustix::fs::FileType::from_raw_mode(st.st_mode), rustix::fs::FileType::Fifo);
        assert!(
            !std::fs::symlink_metadata(&ctl).unwrap().file_type().is_symlink(),
            "the link is gone"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious", "its target untouched");
        assert!(
            rustix::fs::fstat(
                rustix::fs::open(&victim, rustix::fs::OFlags::RDONLY, rustix::fs::Mode::empty())
                    .unwrap()
            )
            .map(|s| rustix::fs::FileType::from_raw_mode(s.st_mode))
            .unwrap()
                == rustix::fs::FileType::RegularFile
        );

        // And reopening — a relaunch into the same directory — still works.
        drop(fd);
        let again = open_fifo(&ctl).expect("reopened");
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
