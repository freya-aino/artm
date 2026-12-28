//! Turning a terminal byte stream into text worth spending context on.
//!
//! The same bytes go to two places: `artm-grid`, which renders a faithful pane
//! for the human, and this module, which produces plain text for the model.
//!
//! The model's text does **not** come from the grid's scrollback, and that is a
//! deliberate choice rather than a convenience. `artm-grid` clips to the pane's
//! column count and refuses reflow by design, so a 300-byte JSON line in a
//! 100-column pane becomes three rows with no soft-wrap flag and rejoining them
//! is guesswork. Its scrollback also evicts in chunks, which can drop a turn's
//! output before the turn is assembled. The grid is right to behave that way —
//! it is modelling a screen. A model is not reading a screen.
//!
//! The grid wins in exactly one case: output drawn with cursor addressing, which
//! is incoherent as a byte stream and correct as a rendered screen. That case is
//! detected here and handed back to the caller as [`TextSource::Rendered`].

use std::collections::VecDeque;

use artm_core::Confidence;

use crate::decode::Event;

use crate::budget::{Budget, Elision};

/// Where a turn's text came from, and therefore how much to trust it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSource {
    /// Stripped from the byte stream. Exact.
    Captured,
    /// Substituted from the rendered screen because the command drew with
    /// cursor addressing and its byte stream means nothing in order.
    Rendered,
    /// Captured, but with cursor motion present that was resolved rather than
    /// honoured — a progress bar collapsed to its final state.
    Mixed,
}

/// One turn's output, cleaned, bounded, and able to describe what it dropped.
///
/// Memory is two fixed buffers: a head that stops filling and a tail ring that
/// overwrites. A command producing a hundred megabytes a second costs a bounded
/// amount of memory, never a growing `Vec`.
#[derive(Debug)]
pub struct Capture {
    budget: Budget,

    /// The line being built, with a cursor so `\r` and `\b` overwrite rather
    /// than append. This is what collapses a progress bar to its last state.
    line: Vec<u8>,
    col: usize,

    head: Vec<u8>,
    head_lines: u64,
    /// Set by the first line that did not fit the head. Every later line goes
    /// to the tail even if it would fit, or a short line after a long one would
    /// jump ahead of it and the body would no longer be in stream order.
    head_closed: bool,
    tail: VecDeque<u8>,
    /// Completed lines produced by the most recent `feed`, for the spill log.
    emitted: Vec<u8>,

    total_bytes: u64,
    total_lines: u64,
    /// Counts of cursor-positioning sequences seen, which decide `TextSource`.
    positioning: u64,
    alt_screen: bool,
    /// Lines held in the tail ring, maintained incrementally.
    tail_lines: u64,
}

/// A single line may never grow without bound: a command emitting one endless
/// line must not outgrow the ring that is supposed to cap it.
const MAX_LINE: usize = 128 * 1024;

impl Capture {
    #[must_use]
    pub fn new(budget: Budget) -> Self {
        Self {
            budget,
            line: Vec::with_capacity(256),
            col: 0,
            head: Vec::with_capacity(budget.head_bytes.min(8 * 1024)),
            head_lines: 0,
            head_closed: false,
            tail: VecDeque::with_capacity(budget.tail_bytes.min(8 * 1024)),
            emitted: Vec::new(),
            total_bytes: 0,
            total_lines: 0,
            positioning: 0,
            alt_screen: false,
            tail_lines: 0,
        }
    }

    /// Start a new batch. Call before pushing a chunk's events, so
    /// [`Self::emitted`] describes exactly that chunk.
    pub fn begin_batch(&mut self) {
        self.emitted.clear();
    }

    /// Consume one decoder event.
    ///
    /// [`Event::Mark`] is deliberately ignored here: marks decide *whether*
    /// bytes belong to this turn, which is the shell's judgement, not the
    /// capture's. The shell simply stops pushing when the fence closes.
    pub fn push(&mut self, e: Event) {
        match e {
            Event::Text(b) => self.text_byte(b),
            Event::Positioning => self.positioning += 1,
            Event::AltScreen => {
                self.alt_screen = true;
                self.positioning += 1;
            }
            Event::Mark(_) => {}
        }
    }

    fn text_byte(&mut self, b: u8) {
        match b {
            b'\n' => self.flush_line(),
            // A carriage return rewinds within the line; the next write
            // overwrites. This is exactly what collapses a progress bar.
            b'\r' => self.col = 0,
            0x08 => self.col = self.col.saturating_sub(1),
            _ => self.put(b),
        }
    }

    /// Clean, completed lines produced by the current batch: everything
    /// [`Self::push`]ed since the last [`Self::begin_batch`].
    ///
    /// Append-only and already `\r`-resolved, so the log on disk is the text a
    /// human would want to `grep`, not a replay of every progress-bar redraw.
    #[must_use]
    pub fn emitted(&self) -> &[u8] {
        &self.emitted
    }

    #[must_use]
    pub const fn alt_screen(&self) -> bool {
        self.alt_screen
    }

    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    #[must_use]
    pub const fn total_lines(&self) -> u64 {
        self.total_lines
    }

    /// What the text is worth, given what was seen.
    #[must_use]
    pub const fn source(&self) -> TextSource {
        if self.alt_screen {
            TextSource::Rendered
        } else if self.positioning > 0 {
            TextSource::Mixed
        } else {
            TextSource::Captured
        }
    }

    /// How much to trust the text.
    ///
    /// `Captured` is `Certain` because the bytes were observed directly.
    /// `Rendered` is `Medium` because a screen is a summary of what happened,
    /// not a record of it; `Mixed` is `Medium` because resolving cursor motion
    /// within a line is right for progress bars and merely plausible for
    /// anything else.
    #[must_use]
    pub const fn confidence(&self) -> Confidence {
        match self.source() {
            TextSource::Captured => Confidence::Certain,
            TextSource::Rendered | TextSource::Mixed => Confidence::Medium,
        }
    }

    fn put(&mut self, b: u8) {
        if self.col < self.line.len() {
            self.line[self.col] = b;
        } else {
            // A `\b` or `\r` can leave the cursor beyond the text; pad so the
            // byte lands where it was written rather than being appended early.
            while self.line.len() < self.col {
                self.line.push(b' ');
            }
            self.line.push(b);
        }
        self.col += 1;
        if self.line.len() >= MAX_LINE {
            self.flush_line();
        }
    }

    fn flush_line(&mut self) {
        // Trailing whitespace is pure context cost: it survives no decision.
        while matches!(self.line.last(), Some(b' ' | b'\t')) {
            self.line.pop();
        }
        self.line.push(b'\n');
        self.total_lines += 1;
        self.total_bytes += self.line.len() as u64;
        self.emitted.extend_from_slice(&self.line);

        if !self.head_closed
            && self.head.len() + self.line.len() <= self.budget.head_bytes
            && self.head_lines < self.budget.head_lines() as u64
        {
            self.head.extend_from_slice(&self.line);
            self.head_lines += 1;
        } else {
            self.head_closed = true;
            for &b in &self.line {
                self.tail.push_back(b);
            }
            self.tail_lines += 1;
            self.evict_tail();
        }

        self.line.clear();
        self.col = 0;
    }

    /// Hold the tail ring to both caps by dropping whole lines from its front.
    fn evict_tail(&mut self) {
        while self.tail.len() > self.budget.tail_bytes
            || self.tail_lines > self.budget.tail_lines() as u64
        {
            // Drop up to and including the next newline, so the tail always
            // starts at a line boundary rather than mid-token.
            let mut dropped_line = false;
            while let Some(b) = self.tail.pop_front() {
                if b == b'\n' {
                    dropped_line = true;
                    break;
                }
            }
            if dropped_line {
                self.tail_lines = self.tail_lines.saturating_sub(1);
            }
            if self.tail.is_empty() {
                self.tail_lines = 0;
                break;
            }
        }
    }

    /// Finish the capture and produce the text, inserting an elision marker when
    /// anything was dropped.
    ///
    /// `log_path` and `log_truncated` describe the spill log the caller wrote
    /// from [`Self::emitted`]; they appear in the marker so the agent can go and
    /// read the rest with bash.
    pub fn finish(
        mut self,
        log_path: Option<std::path::PathBuf>,
        log_truncated: bool,
    ) -> (String, Option<Elision>) {
        // An unterminated final line is still output; a command that does not
        // end with a newline must not lose its last line.
        if !self.line.is_empty() || self.col > 0 {
            self.flush_line();
        }

        let kept_bytes = (self.head.len() + self.tail.len()) as u64;
        let kept_lines = self.head_lines + self.tail_lines;
        let elided_bytes = self.total_bytes.saturating_sub(kept_bytes);
        let elided_lines = self.total_lines.saturating_sub(kept_lines);

        let mut body = String::with_capacity(self.head.len() + self.tail.len() + 128);
        body.push_str(&String::from_utf8_lossy(&self.head));

        let elision = if elided_bytes > 0 || elided_lines > 0 {
            let e = Elision { bytes: elided_bytes, lines: elided_lines, log_path, log_truncated };
            body.push_str(&e.marker());
            Some(e)
        } else {
            None
        };

        let tail: Vec<u8> = self.tail.into_iter().collect();
        body.push_str(&String::from_utf8_lossy(&tail));
        (body, elision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Decoder;

    /// A decoder wired to a capture, which is how they are used in production.
    /// Keeping the tests in terms of raw terminal bytes is the point: that is
    /// what arrives, and a test written in terms of events would not catch a
    /// sequence being classified wrongly.
    struct Pipe {
        d: Decoder,
        c: Capture,
    }

    impl Pipe {
        fn new(budget: Budget) -> Self {
            Self { d: Decoder::new(None), c: Capture::new(budget) }
        }
        fn feed(&mut self, bytes: &[u8]) {
            self.c.begin_batch();
            let c = &mut self.c;
            self.d.feed(bytes, &mut |e| c.push(e));
        }
        fn text(self) -> String {
            self.c.finish(None, false).0
        }
    }

    fn cap() -> Pipe {
        Pipe::new(Budget::default())
    }

    fn text(p: Pipe) -> String {
        p.text()
    }

    #[test]
    fn a_line_too_long_for_the_head_closes_it_so_later_lines_keep_their_order() {
        // Before the head was closed, `short` fitted the head's remaining room
        // and jumped ahead of the long line that had gone to the tail.
        let budget = Budget { head_bytes: 16, tail_bytes: 4096, ..Budget::default() };
        let mut c = Pipe::new(budget);
        c.feed(b"first\n");
        c.feed(b"a line much longer than the head allows\n");
        c.feed(b"short\n");
        let body = text(c);
        let long = body.find("a line much longer").expect("the long line is kept");
        let short = body.find("short").expect("the short line is kept");
        assert!(body.starts_with("first\n"), "{body:?}");
        assert!(long < short, "stream order survives the head filling: {body:?}");
    }

    #[test]
    fn plain_lines_pass_through_unchanged() {
        let mut c = cap();
        c.feed(b"hello\nworld\n");
        assert_eq!(c.c.source(), TextSource::Captured);
        assert_eq!(c.c.confidence(), Confidence::Certain);
        assert_eq!(text(c), "hello\nworld\n");
    }

    #[test]
    fn a_final_line_without_a_newline_is_not_lost() {
        let mut c = cap();
        c.feed(b"no trailing newline");
        assert_eq!(text(c), "no trailing newline\n");
    }

    #[test]
    fn colour_is_stripped_without_touching_the_text() {
        let mut c = cap();
        c.feed(b"\x1b[31merror\x1b[0m: it broke\n");
        // Colour alone is not cursor motion, so this is still exact.
        assert_eq!(c.c.source(), TextSource::Captured);
        assert_eq!(text(c), "error: it broke\n");
    }

    #[test]
    fn a_progress_bar_collapses_to_its_final_state() {
        // This is the single most common shape of wasted context: a build tool
        // redrawing one line a thousand times.
        let mut c = cap();
        c.feed(b"  0% [          ]\r 50% [=====     ]\r100% [==========]\ndone\n");
        assert_eq!(text(c), "100% [==========]\ndone\n");
    }

    #[test]
    fn a_progress_bar_that_clears_its_line_stays_high_confidence() {
        // `CSI K` with no parameter is a progress bar tidying up after itself.
        // Degrading confidence for that would make Medium meaningless.
        let mut c = cap();
        c.feed(b"50%\r\x1b[K100%\n");
        assert_eq!(c.c.source(), TextSource::Captured);
        assert_eq!(text(c), "100%\n");
    }

    #[test]
    fn backspace_rubs_out_the_previous_character() {
        let mut c = cap();
        c.feed(b"abcx\x08\x08cd\n");
        assert_eq!(text(c), "abcd\n");
    }

    #[test]
    fn cursor_positioning_marks_the_text_as_mixed() {
        let mut c = cap();
        c.feed(b"a\x1b[2;5Hb\n");
        assert_eq!(c.c.source(), TextSource::Mixed);
        assert_eq!(c.c.confidence(), Confidence::Medium);
    }

    #[test]
    fn entering_the_alt_screen_means_the_bytes_are_a_redraw() {
        // vim, top, less. The byte stream is meaningless in order; the caller
        // must substitute the rendered screen instead.
        let mut c = cap();
        c.feed(b"\x1b[?1049h\x1b[2Jsome redraw\x1b[?1049l");
        assert!(c.c.alt_screen());
        assert_eq!(c.c.source(), TextSource::Rendered);
    }

    #[test]
    fn osc_sequences_are_swallowed_including_our_own_marks() {
        let mut c = cap();
        c.feed(b"before\x1b]133;C;artm=deadbeef:7\x07after\n");
        assert_eq!(text(c), "beforeafter\n");
    }

    #[test]
    fn osc_terminated_by_st_is_also_swallowed() {
        let mut c = cap();
        c.feed(b"a\x1b]0;a title\x1b\\b\n");
        assert_eq!(text(c), "ab\n");
    }

    #[test]
    fn an_escape_inside_an_osc_ends_it_as_a_terminal_would() {
        // `ESC t` is a complete two-byte escape; what follows is text again.
        // Resuming the string instead let one unterminated OSC swallow the
        // rest of a turn.
        let mut c = cap();
        c.feed(b"a\x1b]0;ti\x1btle\x07b\n");
        assert_eq!(text(c), "aleb\n");
    }

    #[test]
    fn control_bytes_that_carry_no_text_are_dropped() {
        let mut c = cap();
        c.feed(b"a\x00b\x07c\x7fd\te\n");
        assert_eq!(text(c), "abcd\te\n", "tab survives; NUL, BEL and DEL do not");
    }

    #[test]
    fn trailing_whitespace_is_trimmed_because_it_survives_no_decision() {
        let mut c = cap();
        c.feed(b"text   \t\nmore\n");
        assert_eq!(text(c), "text\nmore\n");
    }

    #[test]
    fn a_runaway_csi_does_not_swallow_the_stream() {
        let mut c = cap();
        let mut input = b"a\x1b[".to_vec();
        input.extend(std::iter::repeat_n(b'1', 64));
        input.extend_from_slice(b"b\n");
        c.feed(&input);
        let out = text(c);
        assert!(out.contains('b'), "recovered after the runaway: {out:?}");
    }

    #[test]
    fn output_over_budget_keeps_the_head_and_the_tail_and_says_what_it_dropped() {
        let b = Budget { head_bytes: 32, tail_bytes: 64, max_lines: 400, spill_bytes: 1 << 20 };
        let mut c = Pipe::new(b);
        for i in 0..200 {
            c.feed(format!("line {i}\n").as_bytes());
        }
        let (body, elision) = c.c.finish(Some("/run/artm/turn.7.txt".into()), false);
        let e = elision.expect("something was dropped");
        assert!(e.bytes > 0 && e.lines > 0);
        assert!(body.starts_with("line 0\n"), "the head is the start: {body:?}");
        assert!(body.ends_with("line 199\n"), "the tail is the end: {body:?}");
        assert!(body.contains("elided"), "the gap is never silent");
        assert!(body.contains("/run/artm/turn.7.txt"), "and it says where to look");
        // The budget is a promise about memory, not a suggestion.
        assert!(body.len() <= b.total_bytes() + 512, "body was {} bytes", body.len());
    }

    #[test]
    fn the_tail_starts_at_a_line_boundary_not_mid_token() {
        let b = Budget { head_bytes: 8, tail_bytes: 40, max_lines: 100, spill_bytes: 1 << 20 };
        let mut c = Pipe::new(b);
        for i in 0..50 {
            c.feed(format!("aaaaaaaaaa{i}\n").as_bytes());
        }
        let (body, _) = c.c.finish(None, false);
        // Everything after the marker must be whole lines.
        let tail = body.rsplit_once("]\n").expect("marker present").1;
        for line in tail.lines() {
            assert!(line.starts_with("aaaaaaaaaa"), "partial line in tail: {line:?}");
        }
    }

    #[test]
    fn the_line_cap_bounds_output_even_when_the_byte_cap_would_not() {
        // Short lines: bytes stay well under budget, so only the line cap bites.
        let b = Budget {
            head_bytes: 1 << 20,
            tail_bytes: 1 << 20,
            max_lines: 20,
            spill_bytes: 1 << 20,
        };
        let mut c = Pipe::new(b);
        for _ in 0..500 {
            c.feed(b"x\n");
        }
        let (body, elision) = c.c.finish(None, false);
        assert!(elision.is_some(), "the line cap must bite");
        let lines = body.lines().filter(|l| *l == "x").count();
        assert!(lines <= 20, "kept {lines} lines, cap is 20");
    }

    #[test]
    fn output_under_budget_has_no_marker_at_all() {
        let mut c = cap();
        c.feed(b"small\noutput\n");
        let (body, elision) = c.c.finish(Some("/x".into()), false);
        assert!(elision.is_none());
        assert_eq!(body, "small\noutput\n", "no marker when nothing was dropped");
    }

    #[test]
    fn emitted_lines_are_append_only_and_already_resolved() {
        // This is what the spill log is written from: a human grepping the log
        // wants the resolved text, not a replay of every redraw.
        let mut c = cap();
        c.feed(b"0%\r50%\r100%\n");
        assert_eq!(c.c.emitted(), b"100%\n");
        c.feed(b"next\n");
        assert_eq!(c.c.emitted(), b"next\n", "emitted is per-feed, not cumulative");
    }

    #[test]
    fn a_mark_split_across_two_feeds_is_still_swallowed() {
        // The daemon reads in arbitrary chunks, so every sequence must survive
        // being cut anywhere. This is the bug the chunked transcript tests hunt.
        for split in 1..24 {
            let input = b"a\x1b]133;D;0;artm=ff:1\x07b\n";
            let (l, r) = input.split_at(split.min(input.len()));
            let mut c = cap();
            c.feed(l);
            c.feed(r);
            assert_eq!(text(c), "ab\n", "split at {split}");
        }
    }

    #[test]
    fn a_csi_split_across_feeds_is_still_stripped() {
        for split in 1..10 {
            let input = b"x\x1b[31mred\n";
            let (l, r) = input.split_at(split.min(input.len()));
            let mut c = cap();
            c.feed(l);
            c.feed(r);
            assert_eq!(text(c), "xred\n", "split at {split}");
        }
    }

    #[test]
    fn invalid_utf8_does_not_panic() {
        let mut c = cap();
        c.feed(&[0xff, 0xfe, b'a', b'\n']);
        let _ = text(c);
    }

    #[test]
    fn one_endless_line_cannot_outgrow_the_rings() {
        let b = Budget { head_bytes: 1024, tail_bytes: 1024, max_lines: 100, spill_bytes: 1 << 20 };
        let mut c = Pipe::new(b);
        for _ in 0..40 {
            c.feed(&vec![b'z'; 16 * 1024]);
        }
        let (body, _) = c.c.finish(None, false);
        assert!(body.len() <= b.total_bytes() + 512, "body was {} bytes", body.len());
    }
}
