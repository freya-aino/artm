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
//!
//! Both a row cap and a byte budget are enforced. The row cap alone cannot bound
//! memory: with a grapheme-interning arena behind [`crate::cell::CellText`], a
//! row of eighty ASCII characters and a row of eighty interned ZWJ sequences
//! differ in cost by more than an order of magnitude. The byte budget is what
//! bounds memory; the row cap stays because it is what bounds a *pathological*
//! row count, and because it is the number a user actually thinks in.

use std::collections::VecDeque;

use crate::cell::{Cell, GraphemeArena};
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

    /// What this row is charged against the byte budget.
    ///
    /// Three terms, and the third is the one that matters:
    ///
    /// - **the row's own overhead** — `size_of::<ScrollRow>()`, which is the
    ///   boxed-slice pointer, its length and the wrap flag, sitting in a chunk's
    ///   ring slot;
    /// - **the cells** — `runs.len() * size_of::<Run>()`, the boxed slice's
    ///   payload, already trailing-blank-trimmed and coalesced;
    /// - **the arena** —
    ///   [`GraphemeArena::ESTIMATED_BYTES_PER_ENTRY`] for every run whose cell is
    ///   interned. One run means one arena entry: runs coalesce only on cell
    ///   equality and two interned cells are equal only when they name the *same*
    ///   index, so counting per run rather than per cell is exact in the entry
    ///   count and approximate only in each entry's length.
    ///
    /// Without the third term a row of interned ZWJ sequences is charged roughly
    /// half of what it costs, which is precisely the case the budget exists for.
    /// What is *not* counted is listed in this crate's `SPEC.md`: the allocator's
    /// own per-allocation header, `Vec`/`String` over-allocation, and the fact
    /// that an arena entry outlives the row that charged for it.
    #[must_use]
    pub fn bytes(&self) -> usize {
        let interned = self.runs.iter().filter(|r| r.cell.text.is_interned()).count();
        std::mem::size_of::<Self>()
            + self.runs.len() * std::mem::size_of::<Run>()
            + interned * GraphemeArena::ESTIMATED_BYTES_PER_ENTRY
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
    /// Rows ever admitted, which is what seals a chunk — not `rows.len()`.
    ///
    /// Row-granular eviction takes from the front of the oldest chunk, so a
    /// chunk's length can fall back below [`CHUNK_ROWS`] after it was full. Were
    /// the seal keyed on the current length, that chunk would re-open and keep
    /// accepting rows for ever, and the ring would degenerate to a single chunk.
    admitted: usize,
}

/// Scrollback limits. Both are enforced: rows alone cannot bound memory because
/// row cost varies by an order of magnitude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most rows retained, whatever they cost. A backstop against a
    /// pathological *count* — ten million near-empty rows are cheap each and
    /// expensive together.
    pub max_rows: usize,
    /// The most bytes retained, as [`ScrollRow::bytes`] accounts for them. This
    /// is the bound that actually bounds memory.
    pub max_bytes: usize,
}

impl Default for Limits {
    /// Fifty thousand rows and ten mebibytes.
    ///
    /// The byte figure is the one that binds. This module opens by arguing that
    /// 32 MiB of scrollback per pane is untenable with eight agents running, and
    /// a default of 64 MiB contradicted that in the same file: twelve panes at
    /// 64 MiB is three quarters of a gigabyte of history alone. Ten mebibytes
    /// per pane is a figure a daemon can hold a dozen of, and it is herdr's own
    /// default for the same decision.
    ///
    /// It does mean the row cap is no longer reachable for a chatty pane — real
    /// output runs a few hundred bytes to a couple of kilobytes a row, so ten
    /// mebibytes is some thousands of rows, not fifty thousand. That is the
    /// point rather than a regression: fifty thousand rows of wide output was
    /// never a promise this process could keep, and a cap that silently meant
    /// "fifty thousand rows or half a gigabyte, whichever arrives" was a cap in
    /// name only.
    fn default() -> Self {
        Self { max_rows: 50_000, max_bytes: 10 * 1024 * 1024 }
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
        let need_new_chunk = self.chunks.back().is_none_or(|c| c.admitted >= CHUNK_ROWS);
        if need_new_chunk {
            self.chunks.push_back(Chunk::default());
        }
        let chunk = self.chunks.back_mut().expect("just ensured a chunk exists");
        chunk.rows.push_back(sr);
        chunk.bytes += cost;
        chunk.admitted += 1;
        self.rows += 1;
        self.bytes += cost;
        self.evict();
    }

    /// True while either limit is exceeded.
    const fn over_budget(&self) -> bool {
        self.rows > self.limits.max_rows || self.bytes > self.limits.max_bytes
    }

    /// True when dropping the oldest chunk entirely would still leave the
    /// scrollback over budget — so none of it was wanted.
    fn front_chunk_is_wholly_surplus(&self) -> bool {
        let Some(front) = self.chunks.front() else { return false };
        self.rows.saturating_sub(front.rows.len()) > self.limits.max_rows
            || self.bytes.saturating_sub(front.bytes) > self.limits.max_bytes
    }

    /// Evict from the oldest end until both limits are satisfied, or one row is
    /// left.
    ///
    /// Two phases, and the second exists because the first is not a bound.
    ///
    /// **Whole chunks while a whole chunk is surplus.** This is the bulk path and
    /// it causes no per-row churn: dropping a chunk is a `pop_front` and two
    /// subtractions however many rows it held. The guard is that dropping it must
    /// leave the scrollback *still* over budget — otherwise part of that chunk
    /// was wanted, and dropping all of it would throw away history the limits
    /// allowed. A cap of ten rows used to mean "between ten and five hundred and
    /// twelve rows" for exactly that reason.
    ///
    /// **Then single rows, from the front of the oldest chunk.** Chunk
    /// granularity alone overshoots a budget by up to a chunk's worth of rows,
    /// and a chunk's worth of rows has no cost ceiling — 512 rows of interned ZWJ
    /// sequences on a wide pane is megabytes. A budget that can be exceeded by an
    /// unbounded amount is not a budget. The cost of fixing it is that in steady
    /// state, with a pane sitting at its cap, eviction is row-granular rather
    /// than chunked: one `pop_front` and one cost recomputation per push, which
    /// is still O(1) per row, but it is no longer the amortised-free operation
    /// the chunking was introduced for.
    ///
    /// **One row always survives.** A row larger than the entire budget is
    /// retained alone rather than evicted: the alternative is a pane that holds
    /// nothing and reports a gap for everything it was given, and a loop with no
    /// floor. So the post-condition is *both limits satisfied, or exactly one row
    /// retained* — not *both limits satisfied*.
    ///
    /// Every row removed by either phase is counted in [`Self::dropped`], which
    /// is what keeps `Snapshot::dropped` truthful: a reader numbering rows back
    /// from the newest learns from that counter, and from nothing else, how many
    /// lines sit below the oldest one it can still be served.
    fn evict(&mut self) {
        while self.chunks.len() > 1 && self.over_budget() && self.front_chunk_is_wholly_surplus() {
            let Some(front) = self.chunks.pop_front() else { break };
            let n = front.rows.len();
            self.rows -= n;
            self.bytes -= front.bytes;
            self.dropped += n as u64;
            tracing::debug!(rows = n, total_dropped = self.dropped, "evicted scrollback chunk");
        }
        while self.rows > 1 && self.over_budget() {
            let cost = self.chunks.front_mut().and_then(|c| {
                let row = c.rows.pop_front()?;
                let cost = row.bytes();
                c.bytes = c.bytes.saturating_sub(cost);
                Some(cost)
            });
            match cost {
                Some(cost) => {
                    self.rows -= 1;
                    self.bytes = self.bytes.saturating_sub(cost);
                    self.dropped += 1;
                }
                // An exhausted front chunk: discard it and carry on. Each turn
                // removes a chunk, so this terminates.
                None if self.chunks.pop_front().is_some() => {}
                None => break,
            }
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

    /// Visit every retained run's cell, oldest first, so the grid can remap
    /// grapheme-arena indices when it compacts the arena. Returns the number
    /// of runs visited.
    ///
    /// Byte accounting is unaffected: a remap changes which index a run names,
    /// never whether it names one.
    pub(crate) fn for_each_cell_mut(&mut self, mut f: impl FnMut(&mut Cell)) -> usize {
        let mut visited = 0;
        for chunk in &mut self.chunks {
            for row in &mut chunk.rows {
                for run in &mut row.runs {
                    f(&mut run.cell);
                    visited += 1;
                }
            }
        }
        visited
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

    /// `cols` cells each naming a *different* arena entry: the expensive row.
    ///
    /// Distinct indices on purpose — two interned cells coalesce into one run
    /// only when they name the same entry, so this is the shape that both
    /// defeats run-length encoding and fills the arena.
    fn interned_row(cols: u16, first_index: u32) -> Row {
        let mut r = Row::new(cols);
        for col in 0..cols {
            let text = CellText::interned(first_index + u32::from(col));
            r.set(col, Cell { text, ..Cell::BLANK });
        }
        r
    }

    /// xorshift64*, so a failure is reproducible from the seed in this file
    /// rather than from a stored corpus.
    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next_u64() % n
        }
    }

    /// A row of random width and a random mix of blanks, repeated characters,
    /// distinct characters and distinct interned clusters — so the generator
    /// spans both ends of the order of magnitude the budget exists for.
    fn random_row(rng: &mut Rng, cols: u16, next_index: &mut u32) -> Row {
        let mut r = Row::new(cols);
        let used = u16::try_from(rng.below(u64::from(cols) + 1)).unwrap_or(cols);
        for col in 0..used {
            let text = match rng.below(4) {
                0 => CellText::BLANK,
                1 => CellText::from_char('='),
                2 => {
                    CellText::from_char(char::from(b'a' + u8::try_from(rng.below(26)).unwrap_or(0)))
                }
                _ => {
                    let i = *next_index;
                    *next_index = next_index.wrapping_add(1);
                    CellText::interned(i)
                }
            };
            r.set(col, Cell { text, ..Cell::BLANK });
        }
        r.wrapped = rng.below(2) == 0;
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
        let pushed = CHUNK_ROWS + 20;
        for i in 0..pushed {
            sb.push(&row_of(20, &format!("l{i}")));
        }
        assert!(
            sb.dropped() >= CHUNK_ROWS as u64,
            "the oldest chunk was wholly surplus, so it left in one piece"
        );
        assert_eq!(sb.len(), 10, "and the cap means what it says, down to the row");
        assert_eq!(usize::try_from(sb.dropped()).unwrap(), pushed - 10, "every row is counted");
        assert_eq!(
            sb.row_from_end(9).unwrap().to_row(20).text(|_| None),
            format!("l{}", pushed - 10),
            "the ten that survived are the newest ten"
        );
    }

    /// The guard on the bulk path. A cap of 520 with 532 rows pushed wants 12
    /// rows gone, not 512: dropping the oldest chunk would leave 20 rows where
    /// the limits allowed 520, so the chunk is trimmed instead of discarded.
    #[test]
    fn a_chunk_is_not_dropped_when_only_part_of_it_is_surplus() {
        let cap = CHUNK_ROWS + 8;
        let mut sb = Scrollback::new(Limits { max_rows: cap, max_bytes: usize::MAX });
        let pushed = CHUNK_ROWS + 20;
        for i in 0..pushed {
            sb.push(&row_of(20, &format!("l{i}")));
        }
        assert_eq!(sb.len(), cap, "exactly the cap, not the cap rounded down to a chunk");
        assert_eq!(usize::try_from(sb.dropped()).unwrap(), pushed - cap);
        assert_eq!(
            sb.iter().next().unwrap().to_row(20).text(|_| None),
            format!("l{}", pushed - cap),
            "and what went was the oldest end"
        );
    }

    #[test]
    fn byte_limit_also_triggers_eviction() {
        let mut sb = Scrollback::new(Limits { max_rows: usize::MAX, max_bytes: 4096 });
        for i in 0..(CHUNK_ROWS * 2 + 5) {
            sb.push(&row_of(80, &format!("some text {i}")));
        }
        assert!(sb.dropped() > 0, "byte budget must evict even with unlimited rows");
        assert!(sb.bytes() <= 4096, "and must actually hold, not merely trigger");
    }

    /// The floor. A row nothing can make fit is kept alone rather than evicted:
    /// a pane that retains nothing and reports a gap for everything would be
    /// worse than one that is over budget by a single row, and an eviction loop
    /// with no floor does not terminate.
    #[test]
    fn a_row_larger_than_the_whole_budget_is_retained_alone() {
        let mut sb = Scrollback::new(Limits { max_rows: 1000, max_bytes: 16 });
        let big = interned_row(200, 0);
        assert!(big.encode_trimmed().len() > 1, "the fixture must be the expensive shape");
        sb.push(&big);
        assert_eq!(sb.len(), 1, "the row survives");
        assert!(sb.bytes() > 16, "knowingly over budget, and honest about it");
        assert_eq!(sb.dropped(), 0);

        // And a second such row evicts the first rather than accumulating.
        sb.push(&interned_row(200, 1000));
        assert_eq!(sb.len(), 1, "still one, so the overshoot is one row and not a trend");
        assert_eq!(sb.dropped(), 1);
    }

    #[test]
    fn a_zero_byte_budget_keeps_exactly_one_row() {
        let mut sb = Scrollback::new(Limits { max_rows: 0, max_bytes: 0 });
        for i in 0..40 {
            sb.push(&row_of(20, &format!("l{i}")));
        }
        assert_eq!(sb.len(), 1, "the floor is one row, at every budget");
        assert_eq!(sb.dropped(), 39);
        assert_eq!(
            sb.row_from_end(0).unwrap().to_row(20).text(|_| None),
            "l39",
            "and it is the newest row, not the oldest"
        );
    }

    /// The finding, as arithmetic: one budget, two kinds of row, row counts an
    /// order of magnitude apart. A row cap could not tell these two apart.
    #[test]
    fn wide_graphemes_hit_the_byte_cap_at_a_far_lower_row_count_than_ascii() {
        let budget = 64 * 1024;
        let limits = Limits { max_rows: usize::MAX, max_bytes: budget };

        let mut ascii = Scrollback::new(limits);
        let mut wide = Scrollback::new(limits);
        for i in 0..2000u32 {
            ascii.push(&row_of(200, &"=".repeat(200)));
            wide.push(&interned_row(200, i * 200));
        }

        assert!(ascii.bytes() <= budget, "{} over {budget}", ascii.bytes());
        assert!(wide.bytes() <= budget, "{} over {budget}", wide.bytes());
        assert!(
            ascii.len() > 10 * wide.len(),
            "a byte budget must retain far more cheap rows ({}) than expensive ones ({})",
            ascii.len(),
            wide.len()
        );
    }

    /// Without the arena term a row of distinct clusters is charged for its runs
    /// alone, which is roughly half of what it costs — and the arena half is the
    /// half that is never given back.
    #[test]
    fn an_interned_row_is_charged_for_its_arena_entries() {
        let runs_only = |r: &ScrollRow| r.runs.len() * std::mem::size_of::<Run>();
        // Cycling letters, so no two neighbours coalesce and the run counts match.
        let letters: String = (0..80).map(|i| char::from(b'a' + (i % 26))).collect();
        let plain = ScrollRow::from_row(&row_of(80, &letters));
        let fancy = ScrollRow::from_row(&interned_row(80, 0));
        assert_eq!(fancy.runs.len(), plain.runs.len(), "the same number of runs");
        assert!(
            fancy.bytes() > plain.bytes() + 80 * 8,
            "an interned row must cost strictly more: {} vs {}",
            fancy.bytes(),
            plain.bytes()
        );
        assert!(
            fancy.bytes() > runs_only(&fancy) * 2,
            "the runs alone under-count it by more than half"
        );
    }

    #[test]
    fn a_single_chunk_is_not_evicted_away_by_a_budget_it_fits_in() {
        let mut sb = Scrollback::new(Limits::tiny());
        for i in 0..5 {
            sb.push(&row_of(20, &format!("l{i}")));
        }
        assert_eq!(sb.dropped(), 0, "nothing is evicted while both limits are satisfied");
        assert_eq!(sb.len(), 5);
    }

    /// The whole invariant, over random content and every shape of budget.
    ///
    /// Arithmetic rather than behaviour, so it is worth a property test: the
    /// running byte total must equal the cost of what is retained, what is
    /// retained must be a contiguous suffix of what was pushed, and `dropped`
    /// must account for the difference exactly. A drift in any of the three is
    /// how `Snapshot::dropped` would start lying.
    #[test]
    fn retained_rows_and_bytes_stay_within_both_budgets_and_only_the_oldest_leave() {
        let configs = [
            Limits { max_rows: usize::MAX, max_bytes: 8 * 1024 },
            Limits { max_rows: 64, max_bytes: usize::MAX },
            Limits { max_rows: 300, max_bytes: 32 * 1024 },
            Limits { max_rows: 0, max_bytes: 0 },
            Limits::tiny(),
            Limits::default(),
        ];
        for (seed, limits) in configs.into_iter().enumerate() {
            let mut rng = Rng(0x5eed_0000 + seed as u64 + 1);
            let mut next_index = 0u32;
            let mut sb = Scrollback::new(limits);
            let mut pushed: Vec<ScrollRow> = Vec::new();

            for n in 1..=800usize {
                let row = random_row(&mut rng, 120, &mut next_index);
                pushed.push(ScrollRow::from_row(&row));
                sb.push(&row);

                let retained = sb.len();
                let dropped = usize::try_from(sb.dropped()).unwrap();
                assert_eq!(retained + dropped, n, "{limits:?}: rows unaccounted for at push {n}");
                assert!(retained >= 1, "{limits:?}: the scrollback emptied itself");
                assert!(
                    retained <= limits.max_rows || retained == 1,
                    "{limits:?}: {retained} rows at push {n}"
                );
                assert!(
                    sb.bytes() <= limits.max_bytes || retained == 1,
                    "{limits:?}: {} bytes at push {n}",
                    sb.bytes()
                );
                assert_eq!(
                    sb.bytes(),
                    sb.iter().map(ScrollRow::bytes).sum::<usize>(),
                    "{limits:?}: the running total drifted from what is retained at push {n}"
                );
                // Eviction takes from the oldest end and nowhere else, so what
                // is retained is exactly the tail of what was pushed.
                if n % 8 == 0 || n == 800 {
                    let tail: Vec<&ScrollRow> = pushed[dropped..].iter().collect();
                    let have: Vec<&ScrollRow> = sb.iter().collect();
                    assert_eq!(have, tail, "{limits:?}: retained rows are not the newest at {n}");
                }
            }
        }
    }

    #[test]
    fn marker_row_reports_the_gap() {
        let r = truncation_marker(1234, 60);
        assert!(r.text(|_| None).contains("1234"));
    }
}
