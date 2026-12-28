//! Telling the user something happened when they are not looking at artm.
//!
//! **The one thing artm exists to do, which it could not do off-screen.** The
//! README's framing is that artm exists to tell you an agent is waiting on you,
//! and `crate::compositor` does that superbly for a user who is looking at the
//! screen. The moment they look at another window there was no channel at all:
//! no bell, no notification, nothing. `[notify]` was fully specified in the
//! schema, with considered defaults, and had no consumer anywhere in the
//! workspace -- so a user configured it, watched `artm config dump` echo it
//! back, and got silence for ever.
//!
//! Four decisions, and the first is the one the rest follow from.
//!
//! - **From the client, by escape sequence.** The same argument that already
//!   won for OSC 52 in [`crate::clipboard`]: artm is routinely a client at the
//!   far end of an ssh connection, and the notification the user wants is on
//!   the machine in front of them. A D-Bus call or a `notify-rust` dependency
//!   would fire on the wrong machine, and `NotifyConfig`'s own comment already
//!   settled that question -- an argv template "works under any notification
//!   daemon or none".
//! - **One sequence, not three.** OSC 99 is kitty's native, extensible code and
//!   is the one to send where it is understood; OSC 777 is the sequence most
//!   widely reported elsewhere. Sending both would be two notifications on a
//!   terminal that understands both, which is worse than one on a terminal that
//!   understands neither. See [`Protocol`].
//! - **Nothing comes back.** No terminal replies to any of these. So, exactly
//!   as [`Copied`](crate::Copied) does, a caller reports what artm *sent*
//!   rather than claiming the user was notified.
//! - **The text is data, and it is escaped here.** A title or body is built
//!   from a run's label, which a user typed or a model chose. A label
//!   containing `ESC \` would terminate the sequence early and print the rest
//!   of it on the screen, and one containing `BEL` would do the same to the
//!   OSC 777 form. Both terminators are stripped, along with every other
//!   control byte, before anything is composed. This is the same reasoning as
//!   `artm::paint::sanitize`, one layer lower: text artm did not write must not
//!   be able to steer the terminal.

/// Which escape sequence to notify with.
///
/// `$TERM` is the only evidence available and it is frequently a lie, so this
/// is a configuration answer with a detected default rather than a probe: there
/// is nothing to probe *with*, no terminal replying to any of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Protocol {
    /// `ESC ] 99 ; ; <body> ESC \\` -- kitty's own, and the only one of the
    /// three with a specification behind it.
    Kitty,
    /// `ESC ] 777 ; notify ; <title> ; <body> ESC \` -- urxvt's, adopted by
    /// several others, and the broadest answer where kitty's is not understood.
    #[default]
    Osc777,
    /// Send nothing. For a terminal that prints unknown sequences rather than
    /// swallowing them, where a notification would be worse than none.
    None,
}

impl Protocol {
    /// Guess from `$TERM` and `$TERM_PROGRAM`.
    ///
    /// Kitty sets `TERM=xterm-kitty`; ghostty sets `TERM_PROGRAM=ghostty` and
    /// implements OSC 99 as well. Everything else gets [`Protocol::Osc777`],
    /// which is the one most likely to be understood and is silently ignored
    /// where it is not -- the same bet OSC 52 makes.
    #[must_use]
    pub fn from_env() -> Self {
        let term = std::env::var("TERM").unwrap_or_default();
        let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
        if term.contains("kitty") || program.eq_ignore_ascii_case("ghostty") {
            Self::Kitty
        } else {
            Self::Osc777
        }
    }
}

/// What happened when a caller asked for a notification.
///
/// Not a `bool` and not a `Result`, for [`Copied`](crate::Copied)'s reason: the
/// interesting outcome is "artm emitted the sequence and cannot know whether
/// the terminal did anything with it", which is neither success nor failure,
/// and a caller writing a status line has to be able to say exactly that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notified {
    /// The sequence was written, in this protocol.
    Sent(Protocol),
    /// Nothing was written because [`Protocol::None`] is configured.
    Disabled,
    /// Nothing was written because there was nothing to say.
    Nothing,
}

impl Notified {
    /// A line for the status row.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::Sent(Protocol::Kitty) => {
                "notification sent (OSC 99; nothing replies, so artm cannot confirm your \
                 terminal showed it)"
                    .to_owned()
            }
            Self::Sent(Protocol::Osc777) => {
                "notification sent (OSC 777; nothing replies, so artm cannot confirm your \
                 terminal showed it)"
                    .to_owned()
            }
            Self::Sent(Protocol::None) | Self::Disabled => {
                "notifications are off (`ui.notify_protocol`)".to_owned()
            }
            Self::Nothing => "nothing to notify about".to_owned(),
        }
    }
}

/// Strip everything that could end the sequence early or steer the terminal.
///
/// `ESC`, `BEL` and every other control byte, plus the `;` that separates OSC
/// 777's own fields -- a title containing one would otherwise push the body
/// into a field the terminal reads as something else. Semicolons become spaces
/// rather than being dropped, so a label reads as a label.
#[must_use]
pub fn escape(text: &str) -> String {
    text.chars().map(|c| if c == ';' { ' ' } else { c }).filter(|c| !c.is_control()).collect()
}

/// The bytes that ask the terminal to show a notification.
///
/// `None` when there is nothing to say or nothing to say it with. The title and
/// the body are escaped here rather than by the caller, because a caller that
/// forgot is a caller that emitted a sequence a label could cut in half.
#[must_use]
pub fn sequence(protocol: Protocol, title: &str, body: &str) -> Option<Vec<u8>> {
    let (title, body) = (escape(title), escape(body));
    // Whitespace counts as nothing: a label that was entirely control bytes
    // escapes down to spaces, and a notification showing a blank box is worse
    // than no notification. `trim` rather than `is_empty` for that reason.
    if title.trim().is_empty() && body.trim().is_empty() {
        return None;
    }
    let mut v = Vec::with_capacity(title.len() + body.len() + 24);
    match protocol {
        Protocol::None => return None,
        // `d=0` would mean "more to come"; the default is a complete
        // notification, so only the body field is used. Kitty takes the title
        // and the body as one text by default, which is why they are joined
        // here rather than sent as two fields: the two-field form needs a
        // second sequence with `p=body`, and a notification split across two
        // escapes is one that half-arrives on a terminal that drops either.
        Protocol::Kitty => {
            v.extend_from_slice(b"\x1b]99;;");
            v.extend_from_slice(title.as_bytes());
            if !title.is_empty() && !body.is_empty() {
                v.extend_from_slice(b" \xe2\x80\x94 ");
            }
            v.extend_from_slice(body.as_bytes());
            v.extend_from_slice(b"\x1b\\");
        }
        Protocol::Osc777 => {
            v.extend_from_slice(b"\x1b]777;notify;");
            v.extend_from_slice(title.as_bytes());
            v.push(b';');
            v.extend_from_slice(body.as_bytes());
            v.extend_from_slice(b"\x1b\\");
        }
    }
    Some(v)
}

/// The bell, which is the other half of the attention channel.
///
/// One byte, understood by every terminal there is, and the only signal that
/// reaches a user whose terminal is on another workspace with notifications
/// switched off. `crate::compositor` cannot carry it: it is not a cell.
pub const BEL: &[u8] = b"\x07";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kitty_sequence_is_osc_99_terminated_by_st() {
        let seq = sequence(Protocol::Kitty, "artm: work/4", "fix-parser is waiting")
            .expect("something to say");
        let text = String::from_utf8(seq).expect("utf-8");
        assert!(text.starts_with("\x1b]99;;"), "{text:?}");
        assert!(text.ends_with("\x1b\\"), "{text:?}");
        assert!(text.contains("artm: work/4"), "{text:?}");
        assert!(text.contains("fix-parser is waiting"), "{text:?}");
    }

    #[test]
    fn the_osc_777_sequence_carries_the_title_and_body_as_two_fields() {
        let seq = sequence(Protocol::Osc777, "artm", "waiting").expect("something to say");
        assert_eq!(seq, b"\x1b]777;notify;artm;waiting\x1b\\".to_vec());
    }

    /// **The injection this module escapes for.** A label is typed by a user or
    /// chosen by a model. One containing `ESC \` would end the sequence early
    /// and print the rest of it on the screen; one containing `;` would push
    /// the body into a field the terminal reads as something else.
    #[test]
    fn a_label_cannot_terminate_the_sequence_or_add_a_field() {
        let nasty = "fix\x1b\\; rm -rf /\x07;extra";
        let seq = sequence(Protocol::Osc777, "artm", nasty).expect("something to say");
        let text = String::from_utf8(seq).expect("utf-8");
        assert_eq!(
            text.matches('\x1b').count(),
            2,
            "one to open, one to close, and none from the label: {text:?}"
        );
        assert!(!text.contains('\x07'), "no BEL from the label either: {text:?}");
        assert_eq!(
            text.matches(';').count(),
            3,
            "`777;notify;title;body` has exactly its own three separators and no fourth \
             from the label: {text:?}"
        );
    }

    /// The same for the kitty form, whose terminator is the one a label is most
    /// likely to carry.
    #[test]
    fn a_label_cannot_terminate_the_kitty_sequence_either() {
        let seq = sequence(Protocol::Kitty, "artm", "fix\x1b\\done").expect("something to say");
        let text = String::from_utf8(seq).expect("utf-8");
        assert_eq!(text.matches('\x1b').count(), 2, "{text:?}");
    }

    #[test]
    fn nothing_to_say_sends_nothing_and_so_does_a_disabled_protocol() {
        assert!(sequence(Protocol::Osc777, "", "").is_none());
        assert!(sequence(Protocol::Osc777, "   \x07", "").is_none(), "control bytes are not text");
        assert!(sequence(Protocol::None, "artm", "waiting").is_none());
    }

    /// What is reported is what artm sent, never that the user was notified.
    #[test]
    fn describe_says_what_was_sent_rather_than_what_arrived() {
        let text = Notified::Sent(Protocol::Kitty).describe();
        assert!(text.contains("OSC 99"), "{text}");
        assert!(text.contains("cannot confirm"), "the honest half: {text}");
    }
}
