//! Putting text on the user's clipboard: an OSC 52, and a local command beside
//! it.
//!
//! Three decisions, and the first is why this module exists at all.
//!
//! - **OSC 52 rather than a clipboard library.** artm is routinely a client at
//!   the far end of an ssh connection, where there is no X display, no Wayland
//!   socket and no `pbcopy` — and where the clipboard the user means is the one
//!   on the machine in front of them. OSC 52 asks the *terminal* to set it, so
//!   it crosses ssh, screen and another multiplexer for free, and it needs
//!   nothing but the terminal artm already owns. A clipboard crate would be a
//!   dependency, a platform matrix, and wrong over ssh.
//! - **Nothing comes back.** A terminal that does not implement OSC 52 — or
//!   has it switched off, which is the default in xterm and in several others
//!   for the obvious reason that a remote program must not be able to *read*
//!   your clipboard — ignores the sequence silently. There is no reply and no
//!   error. So a caller must report what artm *did*, not that the clipboard was
//!   set: see [`Copied`].
//! - **Too much text is refused, not truncated.** The sequence is a single
//!   escape, and terminals bound how long one may be; past that bound the tail
//!   is dropped and whatever is left of the base64 is pasted as garbage, or the
//!   terminal resynchronises mid-sequence and prints the rest on the screen.
//!   Truncating to fit would be the other option and it is worse: half a
//!   command on the clipboard looks like a whole one, and the user finds out by
//!   running it. A refusal the status row names is recoverable.
//!
//! The base64 is written here rather than taken from a crate because the
//! workspace has a dependency ceiling (`scripts/check-deps.sh`) and this is
//! twenty lines against a known test vector.
//!
//! ## And a local command beside it, because the sequence is not always enough
//!
//! The second decision above is also the complaint: a terminal with OSC 52
//! switched off is indistinguishable from one that obliged, so a user whose
//! terminal has it off sees artm report a copy every time and finds an
//! unchanged clipboard every time. [`Helper`] is the other route — `wl-copy`,
//! `xclip`, `xsel`, `pbcopy`, or whatever `ui.clipboard_command` names — and
//! the two are used **together** rather than as alternatives, because they fail
//! in opposite situations and neither failure is visible from here.
//!
//! The division of labour is exactly the one the first decision describes:
//!
//! - A **helper always works and only on the machine it runs on.** In a remote
//!   session that machine is the wrong one, so [`candidates`] offers none —
//!   putting the text on a far-end clipboard nobody can paste from, while
//!   reporting success, is worse than not trying.
//! - An **OSC 52 crosses ssh and needs nothing installed**, and may be ignored.
//!
//! Still a clipboard tool rather than a clipboard crate, for the reason above
//! and one more: the text goes to the command's standard input, so there is no
//! platform matrix in this tree, nothing to link, and a selection containing a
//! quote cannot become part of a command line.

/// The longest escape sequence this module will emit, in bytes.
///
/// There is no standard figure. xterm's own limit is a resource
/// (`maxStringParmLen`, 150 bytes by default for *parsing*, far more once
/// `allowC1Printable`-style limits are lifted), tmux accepts about a megabyte,
/// and several terminals sit near 100 kB. 100 000 is the figure the ecosystem
/// has settled on as "generally safe", and a selection that large is not a
/// selection anyone made with a mouse.
pub const MAX_SEQUENCE_BYTES: usize = 100_000;

/// The most text that fits in one sequence.
///
/// Derived from [`MAX_SEQUENCE_BYTES`] rather than chosen, so the two cannot
/// drift: the wrapper is `ESC ] 5 2 ; c ;` and a `BEL`, nine bytes, and base64
/// is four bytes out for every three in.
pub const MAX_BYTES: usize = ((MAX_SEQUENCE_BYTES - 9) / 4) * 3;

/// What happened when a caller asked for text to be copied.
///
/// Deliberately not a `bool` and deliberately not a `Result`: the interesting
/// outcome is "artm emitted the sequence and cannot know whether the terminal
/// obliged", which is neither success nor failure, and a caller that has to
/// write a status line needs to be able to say exactly that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copied {
    /// The sequence was written, carrying this many bytes of text. Whether the
    /// terminal took it is unknowable from here — nothing replies to an OSC 52
    /// — so what is reported is what artm *sent*.
    Sent(usize),
    /// Nothing was written because there was nothing to write. An empty
    /// selection must not clear a clipboard the user filled earlier.
    Nothing,
    /// Over [`MAX_BYTES`]; nothing was written. Carries what was asked for, so
    /// a caller can say how much too large it was.
    TooLarge(usize),
}

impl Copied {
    /// A line for the status row.
    ///
    /// It says what artm did and stops. "Copied" would be a claim about the
    /// terminal that nothing in this process is in a position to make.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::Sent(n) => format!(
                "{n} bytes sent to the clipboard (OSC 52; nothing replies, so artm cannot \
                 confirm your terminal took it)"
            ),
            Self::Nothing => "nothing selected; the clipboard was left alone".to_owned(),
            Self::TooLarge(n) => format!(
                "{n} bytes is too much for one OSC 52 (the limit is {MAX_BYTES}); nothing was \
                 sent, because half a selection on the clipboard looks like a whole one"
            ),
        }
    }
}

/// Base64, RFC 4648 with padding.
#[must_use]
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        // Widened to 24 bits with the missing bytes zero, which is what the
        // padding then stands in for.
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        let idx = |shift: u32| ALPHABET[((n >> shift) & 0x3f) as usize] as char;
        out.push(idx(18));
        out.push(idx(12));
        out.push(if chunk.len() > 1 { idx(6) } else { '=' });
        out.push(if chunk.len() > 2 { idx(0) } else { '=' });
    }
    out
}

/// The OSC 52 sequence that sets the clipboard to `text`, if it fits.
///
/// `c` is the selection name: the clipboard proper rather than the X primary
/// selection, because copy-on-select on a remote machine is meant to let the
/// user paste with `C-v` in whatever is in front of them.
///
/// Terminated with `BEL` rather than `ESC \`: both are legal and BEL is
/// accepted by every terminal that implements this at all, while a couple of
/// older ones mishandle the two-byte form inside a long string.
#[must_use]
pub fn osc52(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() > MAX_BYTES {
        return None;
    }
    let mut v = Vec::with_capacity(text.len().div_ceil(3) * 4 + 9);
    v.extend_from_slice(b"\x1b]52;c;");
    v.extend_from_slice(base64(text.as_bytes()).as_bytes());
    v.push(0x07);
    Some(v)
}

/// Which outcome `text` has, without building the sequence.
#[must_use]
pub const fn verdict(text: &str) -> Copied {
    if text.is_empty() {
        Copied::Nothing
    } else if text.len() > MAX_BYTES {
        Copied::TooLarge(text.len())
    } else {
        Copied::Sent(text.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 4648 section 10, verbatim. The whole reason to write an encoder
    /// rather than take one is that it can be checked against the document.
    #[test]
    fn the_encoder_matches_the_vectors_in_rfc_4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    /// The whole alphabet, including the two characters that differ between
    /// base64 and base64url — getting those wrong is the classic way a
    /// hand-written encoder passes the short vectors and corrupts real data.
    #[test]
    fn every_sextet_maps_to_its_own_character_including_plus_and_slash() {
        // 0xfb 0xff encodes the sextets 62 and 63: `+` and `/`.
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
        let all: Vec<u8> = (0..=255u8).collect();
        let encoded = base64(&all);
        assert_eq!(encoded.len(), 344, "256 bytes is 86 groups: 344 characters with padding");
        assert!(encoded.contains('+') && encoded.contains('/'));
        assert!(encoded.is_ascii(), "base64 is ASCII or it is not base64");
    }

    /// Non-ASCII text must survive, because a shell's output is full of it and
    /// a selection is bytes rather than characters.
    #[test]
    fn utf8_is_encoded_as_its_bytes() {
        assert_eq!(base64("é".as_bytes()), "w6k=");
        assert_eq!(base64("…".as_bytes()), "4oCm");
    }

    #[test]
    fn the_sequence_is_an_osc_52_for_the_clipboard_proper() {
        let seq = osc52("hi").expect("two bytes fit");
        assert_eq!(seq, b"\x1b]52;c;aGk=\x07".to_vec());
    }

    /// An empty selection is not a request to empty the clipboard. Clicking
    /// once in a pane must not lose what the user copied a minute ago.
    #[test]
    fn empty_text_produces_no_sequence_at_all() {
        assert!(osc52("").is_none());
        assert_eq!(verdict(""), Copied::Nothing);
    }

    /// Past the limit the terminal drops the tail and pastes garbage, so artm
    /// refuses rather than emitting it. Truncating would be worse: half a
    /// command looks like a whole one.
    #[test]
    fn text_too_long_for_one_sequence_is_refused_rather_than_truncated() {
        let big = "x".repeat(MAX_BYTES + 1);
        assert!(osc52(&big).is_none(), "nothing may be emitted for a payload that cannot fit");
        assert_eq!(verdict(&big), Copied::TooLarge(MAX_BYTES + 1));
        assert!(verdict(&big).describe().contains("too much"));

        let biggest = "x".repeat(MAX_BYTES);
        let seq = osc52(&biggest).expect("exactly the limit must fit");
        assert!(
            seq.len() <= MAX_SEQUENCE_BYTES,
            "the derived limit must keep the sequence inside the budget: {} > {MAX_SEQUENCE_BYTES}",
            seq.len()
        );
    }

    /// The status line must not claim the clipboard was set: nothing replies to
    /// an OSC 52, so artm genuinely does not know.
    #[test]
    fn what_is_reported_is_what_artm_did_and_not_that_the_clipboard_was_set() {
        let line = Copied::Sent(12).describe();
        assert!(line.contains("sent"), "{line}");
        assert!(line.contains("cannot confirm"), "{line}");
        assert!(!line.contains("copied to"), "a claim about the terminal artm cannot make: {line}");
    }
}

// ----------------------------------------------------------------- the helper
//
// The second half of the module, and the one that spawns a process. Everything
// above sends an escape sequence and nothing more; what follows exists because
// an escape sequence is not always enough.

/// What a copy was handed to, besides the terminal.
///
/// Reported alongside [`Copied`] rather than folded into it, because the two
/// answer different questions and only one of them is knowable: `Copied` says
/// what artm *sent* to a terminal that never replies, and this says what a
/// program on this machine *did*, which is a fact with an exit status behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handoff {
    /// No helper was asked: none is configured, none was detected, or the text
    /// was empty.
    None,
    /// The text was written to this program's standard input and it took it.
    Handed { bytes: usize, via: String },
    /// The program was asked and something went wrong. Carries the sentence to
    /// show, which names the program: a user whose copy silently stopped
    /// working needs to know which thing to run by hand.
    Failed { via: String, why: String },
}

impl Handoff {
    /// A phrase to join to [`Copied::describe`], or nothing.
    ///
    /// Nothing for [`Self::None`], because a user with no helper is not having
    /// a problem and does not need a line about it on every copy.
    #[must_use]
    pub fn describe(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Handed { bytes, via } => Some(format!("{bytes} bytes taken by {via}")),
            Self::Failed { via, why } => Some(format!("{via} did not take it: {why}")),
        }
    }
}

/// What this machine is, as far as choosing a clipboard command goes.
///
/// A snapshot of four facts rather than a set of `std::env::var` calls spread
/// through the decision, so that [`candidates`] is a pure function of the
/// situation and every branch of it is testable without a display server, a
/// Mac, or an ssh connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Place {
    /// `WAYLAND_DISPLAY` is set.
    pub wayland: bool,
    /// `DISPLAY` is set.
    pub x11: bool,
    /// This session arrived over ssh.
    pub remote: bool,
    /// This is macOS.
    pub macos: bool,
}

impl Place {
    /// Read the situation out of this process's environment.
    #[must_use]
    pub fn from_env() -> Self {
        let set = |var: &str| std::env::var(var).is_ok_and(|v| !v.trim().is_empty());
        Self {
            wayland: set("WAYLAND_DISPLAY"),
            x11: set("DISPLAY"),
            // Either variable, because sshd sets `SSH_TTY` only for an
            // interactive session and `SSH_CONNECTION` more widely, and a
            // session that is remote by either measure is one whose local
            // clipboard belongs to the wrong machine.
            remote: set("SSH_CONNECTION") || set("SSH_TTY"),
            macos: cfg!(target_os = "macos"),
        }
    }
}

/// The clipboard commands worth trying here, in order.
///
/// **A remote session gets none, and that is the important case.** artm is
/// routinely a client at the far end of an ssh connection; the clipboard the
/// user means is on the machine in front of them, and `wl-copy` on the far side
/// would put the text on a clipboard nobody can paste from while *looking* like
/// it had worked. The `OSC 52` is the only thing that crosses, so over ssh it
/// is the only thing that is tried.
///
/// Wayland is offered the X11 tools after `wl-copy` because XWayland is
/// usually there and `wl-clipboard` is sometimes not. Each entry is a program
/// and its arguments; the text always goes to standard input, which is the one
/// interface all of them agree on.
#[must_use]
pub fn candidates(place: Place) -> Vec<Vec<&'static str>> {
    if place.remote {
        return Vec::new();
    }
    let mut out: Vec<Vec<&'static str>> = Vec::new();
    if place.macos {
        out.push(vec!["pbcopy"]);
    }
    if place.wayland {
        out.push(vec!["wl-copy"]);
    }
    if place.wayland || place.x11 {
        out.push(vec!["xclip", "-selection", "clipboard"]);
        out.push(vec!["xsel", "--clipboard", "--input"]);
    }
    out
}

/// Whether a program can be found on `PATH`.
///
/// A `PATH` walk rather than running `which`: this is asked before a copy is
/// ever made, and answering "can I spawn a process" by spawning a process is
/// the kind of thing that makes a program slow to start for no reason.
#[must_use]
pub fn on_path(program: &str) -> bool {
    if program.contains('/') {
        return std::path::Path::new(program).is_file();
    }
    let Ok(path) = std::env::var("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| dir.join(program).is_file())
}

/// A command that takes text on its standard input and puts it on a clipboard.
///
/// Built once and kept, because the alternative is a `PATH` walk per keystroke
/// and because the children it spawns have to be reaped somewhere — see
/// [`Helper::write`].
#[derive(Debug)]
pub struct Helper {
    argv: Vec<String>,
    /// Children that have not been waited for yet. See [`Helper::write`].
    running: Vec<std::process::Child>,
}

/// How many unreaped children one helper will hold before it stops spawning.
///
/// A clipboard tool that holds the selection stays alive by design, so a
/// session's worth of copies is a session's worth of live children. Sixteen is
/// enough that nothing a person does by hand reaches it, and small enough that
/// a helper which never exits cannot turn a long session into a process table.
const MAX_RUNNING: usize = 16;

impl Helper {
    /// The helper a configuration asks for, if any.
    ///
    /// `command` is `ui.clipboard_command`: when it is non-empty it is used as
    /// written, including a program that is not installed — a command somebody
    /// typed is not something to second-guess, and the error when it fails to
    /// spawn names it. When it is empty the situation decides, and only a
    /// program that is actually on `PATH` is chosen.
    #[must_use]
    pub fn detect(command: &[String], place: Place) -> Option<Self> {
        let argv = if command.is_empty() {
            candidates(place)
                .into_iter()
                .find(|argv| argv.first().copied().is_some_and(on_path))?
                .into_iter()
                .map(ToOwned::to_owned)
                .collect()
        } else {
            command.to_vec()
        };
        (!argv.is_empty()).then_some(Self { argv, running: Vec::new() })
    }

    /// A helper built from an explicit argv, for a caller that has one.
    #[must_use]
    pub fn from_argv(argv: Vec<String>) -> Option<Self> {
        (!argv.is_empty()).then_some(Self { argv, running: Vec::new() })
    }

    /// What this helper runs, for a status line and for a test.
    #[must_use]
    pub fn program(&self) -> &str {
        self.argv.first().map_or("", String::as_str)
    }

    /// Hand text to the helper.
    ///
    /// **It is not waited for, and that is deliberate.** `xclip` and `xsel` own
    /// the X selection by staying alive until something else takes it, so a
    /// `wait()` here would block the interface until the user's next copy —
    /// which is to say forever, from the point of view of somebody watching a
    /// frozen screen. `wl-copy` and `pbcopy` exit immediately, and the
    /// difference is not something this can know in advance.
    ///
    /// So the contract is the honest one: the text is written to the child's
    /// standard input, the pipe is closed, and the child is asked **once**
    /// whether it has already finished. A child that has is reported with its
    /// status; a child that has not is reported as having taken the text,
    /// because it has — it read the pipe. Unreaped children are collected on
    /// the next copy, so a session of copying does not accumulate zombies.
    ///
    /// Standard output and standard error are discarded rather than inherited.
    /// This process holds a terminal in raw mode, and a child that printed a
    /// warning into it would scribble over the frame.
    pub fn write(&mut self, text: &str) -> Handoff {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        if text.is_empty() {
            return Handoff::None;
        }
        // Collect whatever has finished since the last copy, and refuse to add
        // to a queue that is not draining.
        self.running.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
        let via = self.program().to_owned();
        if self.running.len() >= MAX_RUNNING {
            return Handoff::Failed {
                via,
                why: format!("{MAX_RUNNING} earlier copies are still running"),
            };
        }

        let mut child = match Command::new(&self.argv[0])
            .args(&self.argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => return Handoff::Failed { via, why: e.to_string() },
        };
        let wrote = child
            .stdin
            .take()
            .ok_or_else(|| "its standard input could not be opened".to_owned())
            .and_then(|mut pipe| pipe.write_all(text.as_bytes()).map_err(|e| e.to_string()));
        // The pipe is dropped by the end of that expression either way, which is
        // what tells the helper the text is complete.
        if let Err(why) = wrote {
            let _ = child.kill();
            let _ = child.wait();
            return Handoff::Failed { via, why };
        }
        match child.try_wait() {
            // Already finished, and badly. `pbcopy` and `wl-copy` end this
            // quickly enough that this is a real case rather than a race.
            Ok(Some(status)) if !status.success() => {
                Handoff::Failed { via, why: format!("it exited with {status}") }
            }
            Ok(Some(_)) => Handoff::Handed { bytes: text.len(), via },
            // Still running: it has the text and is holding the selection,
            // which is what an X11 tool does for as long as it owns it.
            Ok(None) => {
                self.running.push(child);
                Handoff::Handed { bytes: text.len(), via }
            }
            Err(e) => Handoff::Failed { via, why: e.to_string() },
        }
    }
}

#[cfg(test)]
mod helper_tests {
    use super::*;

    /// **The case that matters most, because getting it wrong is invisible.**
    /// Over ssh the local clipboard is the wrong machine's, so nothing is run
    /// and the `OSC 52` — which crosses — is left to do the job.
    #[test]
    fn a_remote_session_is_offered_no_local_clipboard_command() {
        let remote =
            Place { wayland: true, x11: true, remote: true, macos: false };
        assert!(candidates(remote).is_empty());
        assert!(Helper::detect(&[], remote).is_none());
    }

    /// Wayland gets `wl-copy` first and the X11 tools after it, because
    /// XWayland is usually there and `wl-clipboard` is sometimes not.
    #[test]
    fn wayland_prefers_wl_copy_and_still_offers_the_x11_tools() {
        let place = Place { wayland: true, ..Place::default() };
        let order: Vec<&str> =
            candidates(place).iter().filter_map(|argv| argv.first().copied()).collect();
        assert_eq!(order, vec!["wl-copy", "xclip", "xsel"]);
        // And the arguments are the ones that mean the clipboard proper rather
        // than the X primary selection, which is the same choice `osc52` makes
        // with its `c`.
        assert!(candidates(place)[1].contains(&"clipboard"));
    }

    /// A machine with no display server and no Mac has nothing to offer, and
    /// says so rather than guessing at a tool.
    #[test]
    fn a_session_with_no_display_is_offered_nothing() {
        assert!(candidates(Place::default()).is_empty());
        assert!(Helper::detect(&[], Place::default()).is_none());
    }

    /// A command somebody wrote down is used as written, whatever the situation
    /// says — including in a remote session, where they may well have an agent
    /// forwarding it, and including a program that is not installed, because
    /// the error then names it.
    #[test]
    fn a_configured_command_beats_every_detection() {
        let argv = vec!["my-clip".to_owned(), "--set".to_owned()];
        let remote = Place { remote: true, ..Place::default() };
        let helper = Helper::detect(&argv, remote).expect("the configured command");
        assert_eq!(helper.program(), "my-clip");
        assert_eq!(helper.argv, argv, "arguments and all");
    }

    /// An empty argv is not a helper. `Vec::new()` is how "detect for me" is
    /// spelled, and it must not become a spawn of the empty program.
    #[test]
    fn an_empty_command_is_not_a_helper() {
        assert!(Helper::from_argv(Vec::new()).is_none());
    }

    /// Nothing is spawned for nothing. An empty selection must not run a
    /// clipboard tool that would then clear the clipboard.
    #[test]
    fn empty_text_is_handed_to_nothing() {
        let mut helper = Helper::from_argv(vec!["definitely-not-a-program".to_owned()])
            .expect("a helper");
        assert_eq!(helper.write(""), Handoff::None);
        assert!(helper.running.is_empty(), "and no child was made");
    }

    /// What the status row says, and what it says when there is nothing to say:
    /// a user with no helper is not having a problem.
    #[test]
    fn a_handoff_describes_itself_and_silence_is_a_valid_answer() {
        assert_eq!(Handoff::None.describe(), None);
        let handed = Handoff::Handed { bytes: 12, via: "wl-copy".to_owned() };
        assert_eq!(handed.describe().as_deref(), Some("12 bytes taken by wl-copy"));
        let failed =
            Handoff::Failed { via: "xclip".to_owned(), why: "No such file".to_owned() };
        assert!(failed.describe().is_some_and(|d| d.contains("xclip")));
    }

    /// `on_path` answers without spawning anything. The negative is the half
    /// worth asserting: a program nobody has must not be chosen, or the first
    /// copy of the session reports a failure.
    #[test]
    fn a_program_nobody_has_is_not_on_the_path() {
        assert!(!on_path("artm-definitely-not-a-real-program"));
        assert!(!on_path("/artm/definitely/not/a/real/path"));
    }
}
