//! Scrollback: run-length encoded rows in a chunked ring.
//!
//! A naive `Vec<Row>` of 10 000 rows at 200 columns is 32 MiB *per pane*, which
//! is untenable with eight agents running. Rows leaving the viewport are therefore
//! trailing-blank-trimmed and run-length encoded, which agent output compresses
//! well (long same-attribute runs, mostly-blank right margins).
//!
//! Eviction drops whole chunks rather than individual rows, so it is O(1) and
//! causes no per-row churn — and it inserts a marker so truncation is never
//! silent.

use std::collections::VecDeque;

use crate::cell::Cell;
use crate::row::{Row, Run};

/// Rows per chunk. Eviction granularity: dropping one chunk discards this many
/// of the oldest lines at once.
const CHUNK_ROWS: usize = 512;

/// A scrolled-out row, stored compressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollRow {
    pub runs: Box<[Run]>,
    pub wrapped: bool,
}

impl ScrollRow {
    #[must_use]
    pub fn from_row(row: &Row) -> Self {
        Self { runs: row.encode_trimmed().into_boxed_slice(), wrapped: row.wrapped }
    }

    /// Decompress into a row of `cols` width.
    #[must_use]
    pub fn to_row(&self, cols: u16) -> Row {
        let mut r = Row::new(cols);
        r.apply_runs(0, &self.runs);
        r.wrapped = self.wrapped;
        r.damage.reset();
        r
    }

    /// Approximate heap cost, used for the byte budget.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.runs.len() * std::mem::size_of::<Run>()
    }

    /// Number of columns this row decodes to.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.runs.iter().map(|r| u32::from(r.len)).sum()
    }
}

#[derive(Debug, Default)]
struct Chunk {
    rows: VecDeque<ScrollRow>,
    bytes: usize,
}

/// Scrollback limits. Both are enforced: rows alone cannot bound memory because
/// row cost varies by an order of magnitude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_rows: usize,
    pub max_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_rows: 50_000, max_bytes: 64 * 1024 * 1024 }
    }
}

impl Limits {
    /// Limits small enough to make eviction testable.
    #[must_use]
    pub const fn tiny() -> Self {
        Self { max_rows: 8, max_bytes: 1024 }
    }
}

/// The compressed history behind a grid's viewport.
#[derive(Debug)]
pub struct Scrollback {
    chunks: VecDeque<Chunk>,
    limits: Limits,
    rows: usize,
    bytes: usize,
    /// How many rows have ever been evicted. Non-zero means the oldest visible
    /// line is preceded by a gap, which the UI renders as a marker.
    dropped: u64,
}

impl Scrollback {
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self { chunks: VecDeque::new(), limits, rows: 0, bytes: 0, dropped: 0 }
    }

    #[must_use]
    pub const fn limits(&self) -> Limits {
        self.limits
    }

    /// Change the limits, evicting immediately if the new ones are tighter.
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
        self.evict();
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.rows
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rows == 0
    }

    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Rows evicted over this grid's lifetime.
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Push a row that has just left the viewport.
    pub fn push(&mut self, row: &Row) {
        let sr = ScrollRow::from_row(row);
        let cost = sr.bytes();
        let need_new_chunk = self.chunks.back().is_none_or(|c| c.rows.len() >= CHUNK_ROWS);
        if need_new_chunk {
            self.chunks.push_back(Chunk::default());
        }
        let chunk = self.chunks.back_mut().expect("just ensured a chunk exists");
        chunk.rows.push_back(sr);
        chunk.bytes += cost;
        self.rows += 1;
        self.bytes += cost;
        self.evict();
    }

    /// Drop whole chunks until both limits are satisfied.
    ///
    /// The newest chunk is never dropped, so a single absurd row cannot empty the
    /// scrollback entirely.
    fn evict(&mut self) {
        while self.chunks.len() > 1
            && (self.rows > self.limits.max_rows || self.bytes > self.limits.max_bytes)
        {
            let Some(front) = self.chunks.pop_front() else { break };
            let n = front.rows.len();
            self.rows -= n;
            self.bytes -= front.bytes;
            self.dropped += n as u64;
            tracing::debug!(rows = n, total_dropped = self.dropped, "evicted scrollback chunk");
        }
    }

    /// Row by age, where 0 is the row that most recently left the viewport.
    #[must_use]
    pub fn row_from_end(&self, back: usize) -> Option<&ScrollRow> {
        if back >= self.rows {
            return None;
        }
        let mut remaining = back;
        for chunk in self.chunks.iter().rev() {
            if remaining < chunk.rows.len() {
                return chunk.rows.get(chunk.rows.len() - 1 - remaining);
            }
            remaining -= chunk.rows.len();
        }
        None
    }

    /// Oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &ScrollRow> + '_ {
        self.chunks.iter().flat_map(|c| c.rows.iter())
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.rows = 0;
        self.bytes = 0;
    }
}

impl Default for Scrollback {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

/// The marker row shown where scrollback was truncated, so a gap is always
/// visible rather than silently papered over.
#[must_use]
pub fn truncation_marker(dropped: u64, cols: u16) -> Row {
    use crate::cell::CellText;
    let text = format!("--- {dropped} earlier lines dropped ---");
    let mut row = Row::new(cols);
    for (i, c) in text.chars().enumerate() {
        let Ok(col) = u16::try_from(i) else { break };
        if col >= cols {
            break;
        }
        row.set(
            col,
            Cell { text: CellText::from_char(c), attrs: crate::cell::Attrs::DIM, ..Cell::BLANK },
        );
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::CellText;

    fn row_of(cols: u16, text: &str) -> Row {
        let mut r = Row::new(cols);
        for (i, c) in text.chars().enumerate() {
            r.set(u16::try_from(i).unwrap(), Cell { text: CellText::from_char(c), ..Cell::BLANK });
        }
        r
    }

    #[test]
    fn push_then_read_back_in_age_order() {
        let mut sb = Scrollback::new(Limits::default());
        for i in 0..5 {
            sb.push(&row_of(20, &format!("line{i}")));
        }
        assert_eq!(sb.len(), 5);
        assert_eq!(sb.row_from_end(0).unwrap().to_row(20).text(|_| None), "line4");
        assert_eq!(sb.row_from_end(4).unwrap().to_row(20).text(|_| None), "line0");
        assert!(sb.row_from_end(5).is_none());
    }

    #[test]
    fn roundtrip_preserves_content_and_wrap_flag() {
        let mut r = row_of(30, "wrapped line");
        r.wrapped = true;
        let sr = ScrollRow::from_row(&r);
        let back = sr.to_row(30);
        assert_eq!(back.text(|_| None), "wrapped line");
        assert!(back.wrapped, "the wrap flag must survive compression");
    }

    #[test]
    fn mostly_blank_rows_compress_hard() {
        // The case that justifies run-length encoding: agent output on a wide
        // terminal is a short line followed by a long blank margin.
        let r = row_of(200, "cargo build");
        let sr = ScrollRow::from_row(&r);
        let uncompressed = 200 * std::mem::size_of::<Cell>();
        assert!(
            sr.bytes() * 10 < uncompressed,
            "expected >10x compression, got {} vs {uncompressed}",
            sr.bytes()
        );
    }

    #[test]
    fn eviction_drops_whole_chunks_and_counts_them() {
        let mut sb = Scrollback::new(Limits { max_rows: 10, max_bytes: usize::MAX });
        // Two chunks' worth, so eviction has something to drop.
        for i in 0..(CHUNK_ROWS + 20) {
            sb.push(&row_of(20, &format!("l{i}")));
        }
        assert!(sb.dropped() > 0, "should have evicted");
        assert_eq!(sb.dropped() % CHUNK_ROWS as u64, 0, "eviction is chunk-granular");
        // The newest chunk is retained even though it exceeds max_rows.
        assert!(sb.len() <= CHUNK_ROWS);
    }

    #[test]
    fn byte_limit_also_triggers_eviction() {
        let mut sb = Scrollback::new(Limits { max_rows: usize::MAX, max_bytes: 64 });
        for i in 0..(CHUNK_ROWS * 2 + 5) {
            sb.push(&row_of(80, &format!("some text {i}")));
        }
        assert!(sb.dropped() > 0, "byte budget must evict even with unlimited rows");
    }

    #[test]
    fn a_single_chunk_is_never_evicted_away() {
        let mut sb = Scrollback::new(Limits::tiny());
        for i in 0..5 {
            sb.push(&row_of(20, &format!("l{i}")));
        }
        assert_eq!(sb.dropped(), 0, "one chunk must survive regardless of limits");
        assert_eq!(sb.len(), 5);
    }

    #[test]
    fn marker_row_reports_the_gap() {
        let r = truncation_marker(1234, 60);
        assert!(r.text(|_| None).contains("1234"));
    }
}
