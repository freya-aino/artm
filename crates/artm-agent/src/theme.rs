//! artm's own colours, and the rule that stops them being load-bearing.
//!
//! ## The rule
//!
//! **Every distinction a reader must not miss is a glyph. Colour only ever
//! agrees with a glyph that is already there.** A user on a terminal artm
//! cannot see the colours of — a Linux VT, a pipe, a colour-blind reader, a
//! light theme where half a dark palette vanishes — must lose nothing but
//! polish. So `✓` and `✗` are different characters before they are different
//! hues, and the test that asserts a transcript's meaning asserts it on
//! [`artm_term::StyledLine::text`], which has no colour in it at all.
//!
//! That is why this module is a table of *reinforcements* rather than a theme.
//! Nothing here is the only carrier of anything.
//!
//! ## Why indices, and why two columns
//!
//! The colours are SGR **indices**, so the hue comes from the user's own
//! terminal theme and artm never fights a theme it cannot see. But an index is
//! not theme-independent, and the two places that bite are known:
//!
//! - **Bright yellow (11) is the obvious attention colour on dark and is
//!   unreadable on white.** So the attention colour is 3, not 11.
//! - **Grey (8) vanishes on both.** So text that is merely quiet uses the
//!   `DIM` *attribute* against the terminal's own foreground rather than a grey
//!   index — the terminal then dims its own colour, which is the only thing
//!   that cannot clash with its own background.
//!
//! Both of those were learned in the multiplexer's sidebar and are written down
//! in `artm-term`'s appearance work; this module is the same conclusions
//! applied to one agent's chat, and it is deliberately **one** palette rather
//! than a light one and a dark one. A second table would be a second thing to
//! keep in step, and every index below was chosen to read against either
//! background.

use crate::chat::Entry;

/// Which glyph vocabulary to spell the interface with.
///
/// The companion to [`Palette`], and the more important of the two. Colour is
/// reinforcement; a glyph is the distinction itself, so a terminal that cannot
/// draw a guillemet has to be given something that still tells a reader who
/// spoke. `artm_core::TaskState` already draws this distinction with `glyph`
/// and `ascii_glyph`; this is the same idea for everything else artm spells.
///
/// It is a struct over one `bool` rather than a bare `bool` passed around, so
/// that the fallbacks live in one place and a test can walk all of them — which
/// is what caught the rules and the output rail being Unicode-only after the
/// ASCII path had supposedly been handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyphs {
    unicode: bool,
}

impl Glyphs {
    #[must_use]
    pub const fn new(unicode: bool) -> Self {
        Self { unicode }
    }

    #[must_use]
    pub const fn unicode(self) -> bool {
        self.unicode
    }

    /// The rail a command's output hangs behind.
    #[must_use]
    pub const fn rail(self) -> &'static str {
        if self.unicode { "  \u{2502} " } else { "  | " }
    }

    /// One cell of a horizontal rule.
    #[must_use]
    pub const fn rule(self) -> &'static str {
        if self.unicode { "\u{2500}" } else { "-" }
    }

    /// The wordmark's bar.
    #[must_use]
    pub const fn mark(self) -> &'static str {
        if self.unicode { "\u{258c}" } else { "|" }
    }

    /// The composer's prompt.
    #[must_use]
    pub const fn prompt(self) -> &'static str {
        if self.unicode { "\u{203a} " } else { "> " }
    }

    /// The mark on the command the menu would accept.
    ///
    /// Two columns, the same two every other menu row spends on its indent, so
    /// the names stay in one column whether or not a row is the selected one.
    #[must_use]
    pub const fn select(self) -> &'static str {
        if self.unicode { "\u{25b8} " } else { "> " }
    }

    /// The pane's left edge: one column of vertical rule.
    ///
    /// A rule rather than blank columns, because the pane is a different
    /// *surface* from the transcript and not a wide margin of it. Two spaces
    /// read as a gap in the prose; a line reads as an edge.
    #[must_use]
    pub const fn divider(self) -> &'static str {
        if self.unicode { "\u{2502}" } else { "|" }
    }

    /// The separator between status-row tokens.
    #[must_use]
    pub const fn separator(self) -> &'static str {
        if self.unicode { " \u{b7} " } else { " | " }
    }

    /// The elision marker's leader.
    #[must_use]
    pub const fn ellipsis(self) -> &'static str {
        if self.unicode { "\u{2026}" } else { "..." }
    }

    /// A vendor's readiness mark: ready, needs no key, waiting on one.
    #[must_use]
    pub const fn vendor_marks(self) -> (&'static str, &'static str, &'static str) {
        if self.unicode { ("\u{25cf}", "\u{25d0}", "\u{25cb}") } else { ("*", "o", "-") }
    }

    /// Who an entry came from, in one column.
    #[must_use]
    pub const fn marker(self, entry: &Entry) -> char {
        if self.unicode { entry.marker() } else { entry.ascii_marker() }
    }
}

impl Default for Glyphs {
    /// Unicode. The same default `TermCaps::minimal` takes, and for the same
    /// reason: a terminal that cannot draw these is rare, and assuming it
    /// cannot would ship the ASCII fallback to everybody.
    fn default() -> Self {
        Self { unicode: true }
    }
}

/// The colour vocabulary, as SGR indices.
///
/// A struct rather than a set of constants so a test can assert a property of
/// the whole palette — that no two roles collide, that nothing uses the bright
/// range — rather than of each colour one at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// artm speaking as itself: the wordmark, the rails, its own voice.
    pub accent: u8,
    /// What the person typed.
    pub you: u8,
    /// A command the agent ran.
    pub command: u8,
    /// A question. The state the whole product exists to surface.
    pub attention: u8,
    /// A finish.
    pub success: u8,
    /// A failure, a stop, a refusal.
    pub failure: u8,
    /// An elision marker: a fact about what is missing.
    pub elision: u8,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            // Cyan. Distinct from every state colour below, which is what makes
            // artm's own chrome recognisably not a status.
            accent: 6,
            // Blue.
            you: 4,
            // Magenta, so a command does not read as a success or a warning
            // before its result is known.
            command: 5,
            // Yellow, and deliberately 3 rather than bright 11: see the module
            // header. This is the one colour whose readability is a
            // requirement rather than a preference.
            attention: 3,
            success: 2,
            failure: 1,
            // The same yellow as attention, because an elision is the same kind
            // of fact: something you need to know that is easy to read past.
            elision: 3,
        }
    }
}

impl Palette {
    /// The colour an entry's marker is drawn in.
    ///
    /// `None` for the model's own prose, which is the bulk of a transcript and
    /// should be the terminal's own foreground: colouring the common case
    /// leaves nothing for the uncommon one to stand out against.
    #[must_use]
    pub const fn entry_colour(self, entry: &Entry) -> Option<u8> {
        match entry {
            Entry::You { .. } => Some(self.you),
            Entry::Said { .. } => None,
            Entry::Ran { .. } => Some(self.command),
            Entry::Asked { .. } => Some(self.attention),
            Entry::Done { .. } => Some(self.success),
            Entry::Stopped { .. } => Some(self.failure),
            Entry::Note { .. } => Some(self.accent),
        }
    }

    /// The colour a task state is drawn in on the status row.
    #[must_use]
    pub const fn state_colour(self, state: artm_core::TaskState) -> Option<u8> {
        use artm_core::TaskState;
        match state {
            TaskState::AwaitingInput => Some(self.attention),
            TaskState::Finished => Some(self.success),
            TaskState::Failed => Some(self.failure),
            TaskState::Stalled => Some(self.elision),
            // Working, Starting, Unknown and anything else: the terminal's own
            // foreground. A run that is simply getting on with it does not need
            // a colour, and spending one here would devalue the three above.
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::TaskState;

    /// One of every kind of entry.
    fn every_kind() -> Vec<Entry> {
        vec![
            Entry::You { text: String::new() },
            Entry::Said { text: String::new() },
            Entry::Ran { command: String::new(), outcome: String::new(), failed: false },
            Entry::Asked { question: String::new() },
            Entry::Done { summary: String::new() },
            Entry::Stopped { reason: String::new() },
            Entry::Note { text: String::new() },
        ]
    }

    /// Two roles sharing a colour is two things a reader cannot tell apart by
    /// the one channel colour provides. `elision` and `attention` share
    /// deliberately and are excused by name.
    #[test]
    fn no_two_roles_share_a_colour_except_the_pair_that_means_to() {
        let p = Palette::default();
        let roles = [p.accent, p.you, p.command, p.attention, p.success, p.failure];
        let unique: std::collections::BTreeSet<u8> = roles.iter().copied().collect();
        assert_eq!(unique.len(), roles.len(), "{roles:?}");
        assert_eq!(p.elision, p.attention, "the one deliberate sharing");
    }

    /// The bright range is where a palette stops working on a light terminal.
    /// Bright yellow on white is the specific failure this excludes.
    #[test]
    fn nothing_in_the_palette_uses_the_bright_range() {
        let p = Palette::default();
        for (name, colour) in [
            ("accent", p.accent),
            ("you", p.you),
            ("command", p.command),
            ("attention", p.attention),
            ("success", p.success),
            ("failure", p.failure),
            ("elision", p.elision),
        ] {
            assert!(colour < 8, "{name} = {colour} is in the bright range");
        }
    }

    /// Grey is the colour that vanishes on both backgrounds, so quiet text uses
    /// the DIM attribute instead and nothing here may reach for 8.
    #[test]
    fn nothing_in_the_palette_is_grey() {
        let p = Palette::default();
        for colour in [p.accent, p.you, p.command, p.attention, p.success, p.failure, p.elision] {
            assert_ne!(colour, 8, "grey vanishes on both backgrounds; use DIM");
            assert_ne!(colour, 7, "the foreground colour is not a role");
        }
    }

    /// The model's prose is the bulk of a transcript and must not be coloured,
    /// or there is nothing for the rest to stand out against.
    #[test]
    fn the_models_prose_takes_the_terminals_own_foreground() {
        let p = Palette::default();
        assert_eq!(p.entry_colour(&Entry::Said { text: String::new() }), None);
        assert!(p.entry_colour(&Entry::Asked { question: String::new() }).is_some());
    }

    /// Only the three states a user has to act on get a colour.
    #[test]
    fn a_run_that_is_merely_working_spends_no_colour() {
        let p = Palette::default();
        assert_eq!(p.state_colour(TaskState::Working), None);
        assert_eq!(p.state_colour(TaskState::Starting), None);
        assert_eq!(p.state_colour(TaskState::AwaitingInput), Some(p.attention));
        assert_eq!(p.state_colour(TaskState::Failed), Some(p.failure));
        assert_eq!(p.state_colour(TaskState::Finished), Some(p.success));
    }

    /// The fallback that was missing until the ASCII test caught it: every
    /// glyph artm spells has a stand-in, and none of the stand-ins is
    /// non-ASCII.
    #[test]
    fn every_glyph_has_an_ascii_stand_in() {
        let g = Glyphs::new(false);
        let (a, b, c) = g.vendor_marks();
        let mut all: Vec<String> =
            [g.rail(), g.rule(), g.mark(), g.prompt(), g.separator(), g.ellipsis(), a, b, c]
                .into_iter()
                .map(ToOwned::to_owned)
                .collect();
        all.extend(every_kind().iter().map(|e| g.marker(e).to_string()));
        for text in all {
            assert!(text.is_ascii(), "{text:?} is not drawable without Unicode");
        }
    }

    /// And the stand-ins stay distinguishable from one another, which is the
    /// property a fallback is most likely to quietly lose.
    #[test]
    fn the_ascii_markers_are_still_all_different() {
        let g = Glyphs::new(false);
        let marks: std::collections::BTreeSet<char> =
            every_kind().iter().map(|e| g.marker(e)).collect();
        assert_eq!(marks.len(), every_kind().len(), "two kinds share a stand-in: {marks:?}");
    }

    /// The rule the whole module is a footnote to: every entry kind is a
    /// different glyph before it is a different colour.
    #[test]
    fn every_entry_kind_is_distinguishable_with_colour_stripped() {
        let markers: std::collections::BTreeSet<char> =
            every_kind().iter().map(Entry::marker).collect();
        assert_eq!(markers.len(), every_kind().len(), "two kinds share a glyph: {markers:?}");
    }
}
