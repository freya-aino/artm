//! What a renderer is asked to do.

use artm_core::{Pos, Size};
use artm_grid::{CursorShape, Run};
use smallvec_shim::SmallVec;

/// A tiny local stand-in so this module does not need another dependency.
mod smallvec_shim {
    pub(super) type SmallVec<T> = Vec<T>;
}

/// What this client's terminal can do.
///
/// Negotiated at attach rather than guessed from `$TERM`, because artm is
/// routinely run inside ssh inside another multiplexer, where `$TERM` says very
/// little about the real terminal at the other end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TermCaps {
    pub truecolor: bool,
    /// DECSET 2026. Without it, a fast agent produces visible tearing.
    pub sync_output: bool,
    pub kitty_kbd: bool,
    pub mouse: bool,
    /// The terminal honours a scroll region, so streaming output can be drawn as
    /// a scroll plus one new line instead of a full repaint.
    pub scroll_region: bool,
    /// The terminal can draw the glyphs artm's own chrome is spelled with.
    ///
    /// **The capability this struct was missing.** It detected truecolor,
    /// synchronized output, the kitty keyboard protocol, mouse and scroll
    /// regions, and had no notion of whether `◐ ◆ ● ○ ✓ ✗ ⊘ ◌ ◍` and the box
    /// drawing would render at all. On a Linux VT, in a non-UTF-8 locale, or in
    /// a terminal whose font lacks the geometric shapes block, the central
    /// signal of the product degraded to replacement boxes and the frames to
    /// garbage.
    ///
    /// The project's own standard makes this a gap rather than a nitpick: there
    /// is a test asserting every status is distinguishable with **colour**
    /// stripped. The same argument applies with **Unicode** stripped. See
    /// `artm_core::TaskState::ascii_glyph`.
    pub unicode: bool,
}

impl TermCaps {
    /// Everything off: the safe assumption for an unknown terminal.
    #[must_use]
    pub const fn minimal() -> Self {
        Self {
            truecolor: false,
            sync_output: false,
            kitty_kbd: false,
            mouse: false,
            scroll_region: false,
            // The one capability whose safe assumption is *true*: a terminal
            // that cannot draw these is rare, and assuming it cannot would ship
            // the ASCII fallback to everybody as the default.
            unicode: true,
        }
    }

    /// Guess from the environment.
    ///
    /// A starting point only; a real client confirms synchronized output and the
    /// kitty keyboard protocol by querying the terminal with a timeout, because
    /// `$TERM` is frequently a lie.
    #[must_use]
    pub fn from_env() -> Self {
        let colorterm = std::env::var("COLORTERM").unwrap_or_default();
        let term = std::env::var("TERM").unwrap_or_default();
        let truecolor = colorterm.contains("truecolor")
            || colorterm.contains("24bit")
            || term.contains("direct");
        Self {
            truecolor,
            // Conservatively off until queried: claiming it and being wrong means
            // frames that never get presented.
            sync_output: false,
            kitty_kbd: false,
            mouse: !term.is_empty() && term != "dumb",
            scroll_region: !term.is_empty() && term != "dumb",
            // `$TERM` plus the locale, which is all the evidence there is:
            // nothing replies to a query about a font. The Linux VT draws a
            // handful of line-drawing characters from its own font and nothing
            // from the geometric shapes block, and a locale that is not UTF-8
            // cannot encode them at all.
            unicode: term != "linux"
                && term != "dumb"
                && ["LC_ALL", "LC_CTYPE", "LANG"]
                    .iter()
                    .filter_map(|k| std::env::var(k).ok())
                    .find(|v| !v.is_empty())
                    // No locale set at all is the C locale, which is not UTF-8;
                    // but it is also what a bare container has, where the
                    // terminal on the other end is usually fine. Absence is
                    // therefore not evidence either way, and the default holds.
                    .is_none_or(|v| {
                        v.to_ascii_uppercase().contains("UTF-8")
                            || v.to_ascii_uppercase().contains("UTF8")
                    }),
        }
    }
}

/// One drawing instruction.
///
/// Deliberately coarse: a backend turns these into bytes, and a test backend
/// records them so a test can assert on *what* was drawn rather than on an ANSI
/// byte string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderOp {
    MoveTo(Pos),
    /// Cells at the current position, run-length encoded.
    Cells(SmallVec<Run>),
    ClearToEol,
    ClearScreen,
    /// Shift rows `[top, bot)` by `n`, positive meaning up.
    ScrollRegion {
        top: u16,
        bot: u16,
        n: i16,
    },
    Cursor {
        pos: Pos,
        shape: CursorShape,
        visible: bool,
    },
    /// Begin a synchronized update, so the frame appears atomically.
    SyncBegin,
    SyncEnd,
}

/// Something that can present frames.
///
/// A trait so the compositor can be tested against a recorder rather than
/// against a real terminal.
pub trait RenderBackend: std::fmt::Debug {
    fn caps(&self) -> TermCaps;
    fn size(&self) -> Size;
    fn resize(&mut self, size: Size);

    /// Put the terminal's **input reporting** where the pane's child wants it.
    ///
    /// Mouse tracking, bracketed paste and focus events are modes a program in
    /// a pane turns on for itself with a DECSET — and inside artm that DECSET
    /// reaches the *daemon's* emulator, not the real terminal, so the client
    /// has to re-emit it or the program never sees a report.
    ///
    /// Which makes this the other half of a bargain the client used to break.
    /// It enabled drag tracking unconditionally at attach and then discarded
    /// every drag, so the terminal stopped making its own selection — the user
    /// lost select-and-copy and gained nothing. Tracking is now enabled only
    /// while something is asking for it.
    ///
    /// Written outside a frame and flushed at once: it is not part of what the
    /// screen looks like, and a mode arriving one frame late is a lost click.
    /// Implementations diff against what they last emitted, so calling this
    /// every frame with an unchanged value costs nothing.
    fn set_input_modes(&mut self, modes: artm_grid::ModeFlags) -> artm_core::Result<()>;

    /// Ask the terminal to put `text` on the user's clipboard, by OSC 52.
    ///
    /// Returns what artm *did*, because that is all that can be known: nothing
    /// replies to an OSC 52, so a terminal that does not implement it — or has
    /// it switched off, which is a sensible default and a common one — is
    /// indistinguishable from one that quietly obliged. A caller reports
    /// [`crate::clipboard::Copied`] rather than announcing a copy.
    ///
    /// The size limit lives in [`crate::clipboard`] and is enforced here, so a
    /// caller cannot emit a sequence long enough for the terminal to truncate
    /// into garbage by forgetting to check. Like `set_input_modes` this is
    /// written outside a frame and flushed at once: it is not part of what the
    /// screen looks like.
    fn set_clipboard(&mut self, text: &str) -> artm_core::Result<crate::clipboard::Copied>;

    /// Ask the terminal to show a desktop notification, and ring the bell.
    ///
    /// **The product's one promise, off-screen.** `AwaitingInput` is "the state
    /// the whole product exists to surface" and the compositor surfaces it
    /// superbly -- to a user who is looking. This is the channel for the user
    /// who is not. See [`crate::notify`] for why it is an escape sequence from
    /// the client rather than a D-Bus call from the daemon.
    ///
    /// Returns what artm *did*, for [`set_clipboard`](Self::set_clipboard)'s
    /// reason: no terminal replies to any of these sequences, so a caller that
    /// claimed the user had been notified would be claiming something no code
    /// in this process can know.
    ///
    /// Written outside a frame and flushed at once, like the other two: a
    /// notification is not part of what the screen looks like, and a pane with
    /// nothing happening in it may not present a frame for seconds -- which is
    /// precisely the case this exists for.
    fn notify(
        &mut self,
        protocol: crate::notify::Protocol,
        title: &str,
        body: &str,
        bell: bool,
    ) -> artm_core::Result<crate::notify::Notified>;

    fn begin_frame(&mut self) -> artm_core::Result<()>;
    fn present(&mut self, ops: &[RenderOp]) -> artm_core::Result<()>;
    /// Flush the whole frame in a single write, so a slow terminal never shows a
    /// half-drawn screen.
    fn end_frame(&mut self) -> artm_core::Result<()>;
}

/// A backend that records ops instead of drawing them.
#[derive(Debug, Default)]
pub struct NullBackend {
    pub ops: Vec<RenderOp>,
    pub frames: usize,
    /// The modes last asked for, so a test can assert what the terminal would
    /// have been told rather than what bytes it would have been sent.
    pub input_modes: artm_grid::ModeFlags,
    /// How many times that was asked for, which is how a test catches a client
    /// re-emitting an unchanged mode every frame.
    pub mode_writes: usize,
    /// Every text the clipboard was asked to hold, in order, so a test can
    /// assert what a selection would have put there without a terminal to
    /// read it back from — there is none, OSC 52 having no reply.
    pub clipboard: Vec<String>,
    /// Every notification the terminal would have been asked for, in order, so
    /// a test can assert on what artm sent without a terminal to read it back
    /// from -- there is none, nothing replying to an OSC 99 or an OSC 777.
    pub notifications: Vec<(String, String)>,
    /// How many times the bell would have been rung.
    pub bells: usize,
    size: Size,
    caps: TermCaps,
}

impl NullBackend {
    #[must_use]
    pub fn new(size: Size) -> Self {
        Self {
            ops: Vec::new(),
            frames: 0,
            input_modes: artm_grid::ModeFlags::empty(),
            mode_writes: 0,
            clipboard: Vec::new(),
            notifications: Vec::new(),
            bells: 0,
            size,
            caps: TermCaps::minimal(),
        }
    }

    #[must_use]
    pub fn with_caps(size: Size, caps: TermCaps) -> Self {
        Self {
            ops: Vec::new(),
            frames: 0,
            input_modes: artm_grid::ModeFlags::empty(),
            mode_writes: 0,
            clipboard: Vec::new(),
            notifications: Vec::new(),
            bells: 0,
            size,
            caps,
        }
    }

    pub fn clear(&mut self) {
        self.ops.clear();
    }

    /// How many `Cells` ops were emitted, as a proxy for drawing work.
    #[must_use]
    pub fn cell_ops(&self) -> usize {
        self.ops.iter().filter(|o| matches!(o, RenderOp::Cells(_))).count()
    }
}

impl RenderBackend for NullBackend {
    fn caps(&self) -> TermCaps {
        self.caps
    }

    fn size(&self) -> Size {
        self.size
    }

    fn resize(&mut self, size: Size) {
        self.size = size;
    }

    fn set_input_modes(&mut self, modes: artm_grid::ModeFlags) -> artm_core::Result<()> {
        self.input_modes = modes;
        self.mode_writes += 1;
        Ok(())
    }

    fn set_clipboard(&mut self, text: &str) -> artm_core::Result<crate::clipboard::Copied> {
        let verdict = crate::clipboard::verdict(text);
        // Recorded only when a real backend would have written something, so a
        // test asserting on this list is asserting about the terminal rather
        // than about the call.
        if matches!(verdict, crate::clipboard::Copied::Sent(_)) {
            self.clipboard.push(text.to_owned());
        }
        Ok(verdict)
    }

    fn notify(
        &mut self,
        protocol: crate::notify::Protocol,
        title: &str,
        body: &str,
        bell: bool,
    ) -> artm_core::Result<crate::notify::Notified> {
        if bell {
            self.bells += 1;
        }
        // Recorded only when a real backend would have written something, for
        // the reason `set_clipboard` gives: a test asserting on this list is
        // asserting about the terminal rather than about the call.
        match crate::notify::sequence(protocol, title, body) {
            Some(_) => {
                self.notifications.push((title.to_owned(), body.to_owned()));
                Ok(crate::notify::Notified::Sent(protocol))
            }
            None if matches!(protocol, crate::notify::Protocol::None) => {
                Ok(crate::notify::Notified::Disabled)
            }
            None => Ok(crate::notify::Notified::Nothing),
        }
    }

    fn begin_frame(&mut self) -> artm_core::Result<()> {
        Ok(())
    }

    fn present(&mut self, ops: &[RenderOp]) -> artm_core::Result<()> {
        self.ops.extend_from_slice(ops);
        Ok(())
    }

    fn end_frame(&mut self) -> artm_core::Result<()> {
        self.frames += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_caps_assume_nothing() {
        let c = TermCaps::minimal();
        assert!(!c.truecolor && !c.sync_output && !c.kitty_kbd);
    }

    /// Claiming synchronized output and being wrong means frames that never
    /// appear, so it must default off and be confirmed by querying.
    #[test]
    fn sync_output_is_not_assumed_from_the_environment() {
        assert!(!TermCaps::from_env().sync_output);
    }

    #[test]
    fn the_null_backend_records_what_it_was_asked_to_draw() {
        let mut b = NullBackend::new(Size::new(80, 24));
        b.present(&[RenderOp::MoveTo(Pos::new(1, 2)), RenderOp::ClearToEol]).unwrap();
        b.end_frame().unwrap();
        assert_eq!(b.ops.len(), 2);
        assert_eq!(b.frames, 1);
        assert_eq!(b.size(), Size::new(80, 24));
        b.clear();
        assert!(b.ops.is_empty());
    }
}
