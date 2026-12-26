//! The 16-byte cell.
//!
//! Size matters: a 200x50 viewport is 10 000 cells, and a daemon may hold a
//! dozen panes plus scrollback. Every field here is hand-packed to keep `Cell`
//! at 16 bytes, which `cell_is_sixteen_bytes` pins as a test.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// A cell's glyph, packed into 4 bytes.
///
/// Encoding, by value:
/// - `SPACER` — the right half of a double-width glyph. Carries no glyph of its
///   own; cursor and erase logic treat the pair atomically.
/// - top bit set — an index into the grid's [`GraphemeArena`], used when combining
///   marks or ZWJ sequences mean one cell holds more than a single `char`.
/// - anything else — a Unicode scalar value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CellText(u32);

const SPACER_BITS: u32 = 0xffff_ffff;
const INTERNED_FLAG: u32 = 0x8000_0000;

impl CellText {
    /// The right half of a wide glyph.
    pub const SPACER: Self = Self(SPACER_BITS);
    /// An empty cell.
    pub const BLANK: Self = Self(b' ' as u32);

    #[must_use]
    pub const fn from_char(c: char) -> Self {
        Self(c as u32)
    }

    /// An index into the grid's grapheme arena.
    ///
    /// Indices above 2^31 are not representable; the arena refuses to grow that
    /// far and compacts instead.
    #[must_use]
    pub const fn interned(idx: u32) -> Self {
        Self(idx | INTERNED_FLAG)
    }

    #[must_use]
    pub const fn is_spacer(self) -> bool {
        self.0 == SPACER_BITS
    }

    #[must_use]
    pub const fn is_interned(self) -> bool {
        !self.is_spacer() && self.0 & INTERNED_FLAG != 0
    }

    #[must_use]
    pub const fn intern_index(self) -> Option<u32> {
        if self.is_interned() { Some(self.0 & !INTERNED_FLAG) } else { None }
    }

    /// The single `char` this cell holds, if it holds exactly one.
    #[must_use]
    pub fn as_char(self) -> Option<char> {
        if self.is_spacer() || self.is_interned() { None } else { char::from_u32(self.0) }
    }

    #[must_use]
    pub const fn is_blank(self) -> bool {
        self.0 == b' ' as u32
    }
}

impl Default for CellText {
    fn default() -> Self {
        Self::BLANK
    }
}

impl std::fmt::Debug for CellText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_spacer() {
            f.write_str("Spacer")
        } else if let Some(i) = self.intern_index() {
            write!(f, "Interned({i})")
        } else {
            match self.as_char() {
                Some(c) => write!(f, "{c:?}"),
                None => write!(f, "Invalid({:#x})", self.0),
            }
        }
    }
}

/// How a colour is specified. Stored as a tag plus three bytes so `Color` is 4
/// bytes rather than the 5-with-padding an enum would cost.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Color {
    tag: u8,
    a: u8,
    b: u8,
    c: u8,
}

const TAG_DEFAULT: u8 = 0;
const TAG_INDEXED: u8 = 1;
const TAG_RGB: u8 = 2;

impl Color {
    /// The terminal's own default foreground or background.
    pub const DEFAULT: Self = Self { tag: TAG_DEFAULT, a: 0, b: 0, c: 0 };

    #[must_use]
    pub const fn indexed(i: u8) -> Self {
        Self { tag: TAG_INDEXED, a: i, b: 0, c: 0 }
    }

    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { tag: TAG_RGB, a: r, b: g, c: b }
    }

    #[must_use]
    pub const fn is_default(self) -> bool {
        self.tag == TAG_DEFAULT
    }

    #[must_use]
    pub const fn as_indexed(self) -> Option<u8> {
        if self.tag == TAG_INDEXED { Some(self.a) } else { None }
    }

    #[must_use]
    pub const fn as_rgb(self) -> Option<(u8, u8, u8)> {
        if self.tag == TAG_RGB { Some((self.a, self.b, self.c)) } else { None }
    }
}

impl std::fmt::Debug for Color {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.tag {
            TAG_DEFAULT => f.write_str("Default"),
            TAG_INDEXED => write!(f, "Indexed({})", self.a),
            _ => write!(f, "Rgb({},{},{})", self.a, self.b, self.c),
        }
    }
}

bitflags::bitflags! {
    /// Character attributes. `UNDERLINE_*` form a 3-bit style field rather than
    /// separate flags so curly/dotted/dashed underlines fit without widening.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct Attrs: u16 {
        const BOLD        = 1 << 0;
        const DIM         = 1 << 1;
        const ITALIC      = 1 << 2;
        const BLINK       = 1 << 3;
        const REVERSE     = 1 << 4;
        const HIDDEN      = 1 << 5;
        const STRIKE      = 1 << 6;
        /// This cell is the left half of a double-width glyph.
        const WIDE        = 1 << 7;
        /// There is an entry for this cell in its row's side table.
        const HAS_EXTRA   = 1 << 8;
        const UNDERLINE_1 = 1 << 9;
        const UNDERLINE_2 = 1 << 10;
        const UNDERLINE_4 = 1 << 11;
    }
}

/// The underline style packed into [`Attrs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Underline {
    #[default]
    None = 0,
    Single = 1,
    Double = 2,
    Curly = 3,
    Dotted = 4,
    Dashed = 5,
}

const UNDERLINE_MASK: u16 =
    Attrs::UNDERLINE_1.bits() | Attrs::UNDERLINE_2.bits() | Attrs::UNDERLINE_4.bits();
const UNDERLINE_SHIFT: u32 = 9;

impl Attrs {
    #[must_use]
    pub const fn underline(self) -> Underline {
        match (self.bits() & UNDERLINE_MASK) >> UNDERLINE_SHIFT {
            1 => Underline::Single,
            2 => Underline::Double,
            3 => Underline::Curly,
            4 => Underline::Dotted,
            5 => Underline::Dashed,
            _ => Underline::None,
        }
    }

    pub fn set_underline(&mut self, u: Underline) {
        let cleared = self.bits() & !UNDERLINE_MASK;
        *self = Self::from_bits_retain(cleared | ((u as u16) << UNDERLINE_SHIFT));
    }
}

/// One terminal cell. Exactly 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Cell {
    pub text: CellText,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    /// Index into the row's side table for a hyperlink id or underline colour.
    /// Zero means none; meaningful only when [`Attrs::HAS_EXTRA`] is set.
    pub extra: u16,
}

impl Cell {
    pub const BLANK: Self = Self {
        text: CellText::BLANK,
        fg: Color::DEFAULT,
        bg: Color::DEFAULT,
        attrs: Attrs::empty(),
        extra: 0,
    };

    /// A cell carrying no glyph and no styling: what `erase` writes, and what
    /// trailing-blank trimming looks for before run-length encoding a row.
    #[must_use]
    pub fn is_default_blank(self) -> bool {
        self == Self::BLANK
    }

    /// True when two cells differ only in glyph, so a renderer can keep its
    /// current SGR state and just emit text.
    #[must_use]
    pub fn same_style(self, other: Self) -> bool {
        self.fg == other.fg
            && self.bg == other.bg
            && self.attrs == other.attrs
            && self.extra == other.extra
    }
}

/// Interned multi-`char` graphemes for a single grid.
///
/// Combining marks and ZWJ emoji are rare enough that paying 4 bytes per cell for
/// them would be wasteful; instead the cell stores an index and the string lives
/// here.
///
/// Three properties keep it bounded, and each answers a way it used to grow
/// without limit:
///
/// - **A cluster is at most [`Self::MAX_CLUSTER_BYTES`].** Each combining mark
///   interns a fresh copy of the cluster so far, so with no cap `e` followed by
///   N marks cost about N² bytes and some sixty thousand marks reached the 4 GiB
///   ceiling. [`Self::intern`] refuses a longer cluster and the grid drops the
///   mark instead.
/// - **Interning deduplicates.** The same cluster written a thousand times is one
///   entry, not a thousand.
/// - **The grid compacts it.** Entries are never removed one at a time — a cell's
///   index must stay valid for as long as the cell exists, in the viewport or in
///   scrollback — but `Grid` periodically rebuilds the arena from the indices its
///   rows and scrollback still name, and remaps them. So the arena tracks what
///   is *referenced*, which the scrollback byte budget already charges for,
///   rather than everything ever written.
#[derive(Debug, Default)]
pub struct GraphemeArena {
    buf: String,
    /// `(offset, len)` into `buf`.
    index: Vec<(u32, u32)>,
    /// Cluster to index, so a repeated cluster reuses its entry.
    dedup: HashMap<Box<str>, u32>,
}

impl GraphemeArena {
    /// What one interned cluster is charged against a scrollback byte budget.
    ///
    /// Eight bytes for the `(offset, len)` index entry plus twenty-four for the
    /// cluster's own UTF-8 — enough for a seven-scalar ZWJ sequence, and a
    /// deliberate over-charge for a two-scalar combining pair. Over-charging is
    /// the safe direction: an entry a scrolled-out row named stays allocated
    /// until the grid next compacts the arena, so charging for it while the row
    /// is retained is what keeps the process near its budget in between.
    pub const ESTIMATED_BYTES_PER_ENTRY: usize = 32;

    /// The longest cluster, in UTF-8 bytes, one cell may hold.
    ///
    /// A base letter and fifteen two-byte combining marks, or a seven-scalar ZWJ
    /// family sequence with room to spare. Text that stacks more marks than that
    /// ("zalgo") has the excess dropped, which is what a per-cell cap means in
    /// every terminal that has one.
    pub const MAX_CLUSTER_BYTES: usize = 32;

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Intern a cluster, returning its index, or `None` if it cannot be.
    ///
    /// `None` means the cluster is longer than [`Self::MAX_CLUSTER_BYTES`], or
    /// the arena already holds 2^31 entries or a 4 GiB buffer; either way the
    /// caller drops the combining mark rather than corrupting the grid. A
    /// cluster that is already present returns its existing index.
    pub fn intern(&mut self, s: &str) -> Option<u32> {
        if s.len() > Self::MAX_CLUSTER_BYTES {
            return None;
        }
        if let Some(&idx) = self.dedup.get(s) {
            return Some(idx);
        }
        let offset = u32::try_from(self.buf.len()).ok()?;
        let len = u32::try_from(s.len()).ok()?;
        offset.checked_add(len)?;
        let idx = u32::try_from(self.index.len()).ok()?;
        if idx & 0x8000_0000 != 0 {
            return None;
        }
        self.buf.push_str(s);
        self.index.push((offset, len));
        self.dedup.insert(s.into(), idx);
        Some(idx)
    }

    /// Number of entries, referenced or not.
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    #[must_use]
    pub fn get(&self, idx: u32) -> Option<&str> {
        let &(off, len) = self.index.get(idx as usize)?;
        let start = off as usize;
        self.buf.get(start..start + len as usize)
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.index.clear();
        self.dedup.clear();
    }

    /// Approximate heap cost: the buffer, the index, and the dedup map's slots
    /// and keys (each key is a second copy of its cluster). Allocator overhead
    /// and spare capacity are not counted.
    #[must_use]
    pub fn bytes(&self) -> usize {
        2 * self.buf.len()
            + self.index.len() * std::mem::size_of::<(u32, u32)>()
            + self.dedup.len() * std::mem::size_of::<(Box<str>, u32)>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_is_sixteen_bytes() {
        assert_eq!(std::mem::size_of::<Cell>(), 16, "Cell must stay at 16 bytes");
        assert_eq!(std::mem::size_of::<CellText>(), 4);
        assert_eq!(std::mem::size_of::<Color>(), 4);
        assert_eq!(std::mem::size_of::<Attrs>(), 2);
    }

    #[test]
    fn cell_text_discriminates_its_three_forms() {
        let c = CellText::from_char('a');
        assert_eq!(c.as_char(), Some('a'));
        assert!(!c.is_spacer() && !c.is_interned());

        assert!(CellText::SPACER.is_spacer());
        assert_eq!(CellText::SPACER.as_char(), None);
        assert_eq!(CellText::SPACER.intern_index(), None);

        let i = CellText::interned(7);
        assert_eq!(i.intern_index(), Some(7));
        assert_eq!(i.as_char(), None);
        assert!(i.is_interned());
    }

    #[test]
    fn highest_char_does_not_collide_with_the_interned_flag() {
        let max = CellText::from_char('\u{10FFFF}');
        assert!(!max.is_interned(), "max scalar value must not look interned");
        assert_eq!(max.as_char(), Some('\u{10FFFF}'));
    }

    #[test]
    fn colors_roundtrip_each_form() {
        assert!(Color::DEFAULT.is_default());
        assert_eq!(Color::indexed(200).as_indexed(), Some(200));
        assert_eq!(Color::rgb(1, 2, 3).as_rgb(), Some((1, 2, 3)));
        assert_eq!(Color::indexed(5).as_rgb(), None);
    }

    #[test]
    fn underline_style_packs_into_attrs_without_disturbing_flags() {
        let mut a = Attrs::BOLD | Attrs::ITALIC;
        a.set_underline(Underline::Curly);
        assert_eq!(a.underline(), Underline::Curly);
        assert!(a.contains(Attrs::BOLD) && a.contains(Attrs::ITALIC));
        a.set_underline(Underline::None);
        assert_eq!(a.underline(), Underline::None);
        assert_eq!(a, Attrs::BOLD | Attrs::ITALIC, "clearing underline leaves flags alone");
    }

    #[test]
    fn arena_interns_and_retrieves() {
        let mut a = GraphemeArena::new();
        let i = a.intern("e\u{301}").unwrap();
        let j = a.intern("\u{1F469}\u{200D}\u{1F4BB}").unwrap();
        assert_eq!(a.get(i), Some("e\u{301}"));
        assert_eq!(a.get(j), Some("\u{1F469}\u{200D}\u{1F4BB}"));
        assert_eq!(a.get(999), None);
        a.clear();
        assert_eq!(a.get(i), None);
    }

    #[test]
    fn arena_interning_deduplicates() {
        let mut a = GraphemeArena::new();
        let i = a.intern("e\u{301}").unwrap();
        let j = a.intern("e\u{301}").unwrap();
        assert_eq!(i, j, "the same cluster must reuse its entry");
        assert_eq!(a.len(), 1);
    }

    #[test]
    fn arena_refuses_a_cluster_over_the_cap() {
        let mut a = GraphemeArena::new();
        let at_cap = "a".repeat(GraphemeArena::MAX_CLUSTER_BYTES);
        assert!(a.intern(&at_cap).is_some());
        let over = "a".repeat(GraphemeArena::MAX_CLUSTER_BYTES + 1);
        assert_eq!(a.intern(&over), None);
        assert_eq!(a.len(), 1);
    }
}
