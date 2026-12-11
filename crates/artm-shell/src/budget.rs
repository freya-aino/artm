//! How much of a command's output the model is allowed to see.
//!
//! A single command can emit megabytes; a turn must cost kilobytes. The policy
//! here is deliberately crude, because the alternative — deciding which lines
//! matter — is a judgement artm is in no position to make and would be wrong
//! about silently.

use serde::{Deserialize, Serialize};

/// Caps on one turn's output.
///
/// Both a byte cap and a line cap, for the same reason `artm_grid::Limits`
/// carries both: rows alone cannot bound memory, and bytes alone cannot bound
/// readability. Two thousand lines of base64 is not two thousand useful lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    /// Bytes kept from the start of the output.
    pub head_bytes: usize,
    /// Bytes kept from the end of the output.
    pub tail_bytes: usize,
    /// Lines kept in total, split in the same 1:3 proportion as the bytes.
    pub max_lines: usize,
    /// Ceiling on the on-disk log. Beyond this the log itself is truncated,
    /// and says so.
    pub spill_bytes: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            // Tail-weighted 3:1 on purpose. The head carries the invocation and
            // the first compiler error; the tail carries the failure and the
            // summary. The middle of a five-megabyte build log is never the
            // interesting part.
            head_bytes: 16 * 1024,
            tail_bytes: 48 * 1024,
            max_lines: 2_000,
            spill_bytes: 16 * 1024 * 1024,
        }
    }
}

impl Budget {
    /// Total bytes this budget will ever hand the model, excluding the marker.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.head_bytes + self.tail_bytes
    }

    /// Lines kept from the head. The remainder come from the tail.
    #[must_use]
    pub const fn head_lines(&self) -> usize {
        self.max_lines / 4
    }

    /// Lines kept from the tail.
    #[must_use]
    pub const fn tail_lines(&self) -> usize {
        self.max_lines - self.head_lines()
    }

    /// Reject a nonsensical budget rather than silently producing empty turns.
    pub fn validate(&self) -> Result<(), String> {
        if self.head_bytes == 0 && self.tail_bytes == 0 {
            return Err("agent.shell budget keeps no output at all".into());
        }
        if self.max_lines < 4 {
            return Err(format!(
                "agent.shell max_lines = {} is too small to split",
                self.max_lines
            ));
        }
        Ok(())
    }
}

/// What a budget threw away, so the elision can describe itself honestly.
///
/// A gap in what the model sees is never silent — the same rule `artm-grid`
/// applies to scrollback it had to drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elision {
    pub bytes: u64,
    pub lines: u64,
    /// Where the whole output can still be read, if it was spilled.
    pub log_path: Option<std::path::PathBuf>,
    /// Set when the log hit `spill_bytes` and is itself incomplete.
    pub log_truncated: bool,
}

impl Elision {
    /// The marker inserted between the head and the tail.
    ///
    /// It names the log path because that path *is* the retrieval mechanism:
    /// the agent's only tool is bash, the log is readable from its shell, and so
    /// `grep` is the whole API. No second tool, no protocol addition.
    #[must_use]
    pub fn marker(&self) -> String {
        let mut s =
            format!("\n[artm: elided {} bytes / {} lines.", group(self.bytes), group(self.lines));
        if let Some(p) = &self.log_path {
            let p = p.display();
            if self.log_truncated {
                s.push_str(&format!(
                    " Partial output: {p} (this log hit its size limit and is itself truncated)"
                ));
            } else {
                s.push_str(&format!(
                    " Full output: {p}\n (readable from your shell, e.g. `grep -n error {p}`)"
                ));
            }
        } else {
            s.push_str(" The full output was not retained.");
        }
        s.push_str("]\n");
        s
    }
}

/// `4812003` as `4_812_003`. Large numbers are the point of the marker, and
/// unreadable ones undersell how much was dropped.
fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    let len = s.len();
    for (i, c) in s.chars().enumerate() {
        // Group from the right: a separator goes before every position whose
        // distance to the end is a multiple of three.
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push('_');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_budget_is_tail_weighted() {
        let b = Budget::default();
        assert!(b.tail_bytes > b.head_bytes, "the failure is at the end");
        assert_eq!(b.tail_bytes, b.head_bytes * 3);
        assert_eq!(b.head_lines() + b.tail_lines(), b.max_lines);
        assert!(b.tail_lines() > b.head_lines());
        b.validate().expect("the default budget is valid");
    }

    #[test]
    fn a_budget_that_keeps_nothing_is_rejected() {
        let b = Budget { head_bytes: 0, tail_bytes: 0, ..Budget::default() };
        assert!(b.validate().is_err(), "a turn that shows the model nothing is a bug");
    }

    #[test]
    fn a_line_cap_too_small_to_split_is_rejected() {
        let b = Budget { max_lines: 2, ..Budget::default() };
        assert!(b.validate().is_err());
    }

    #[test]
    fn numbers_are_grouped_for_reading() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1_000), "1_000");
        assert_eq!(group(4_812_003), "4_812_003");
        assert_eq!(group(10_000), "10_000");
        assert_eq!(group(100_000), "100_000");
    }

    #[test]
    fn the_marker_names_the_log_and_how_to_read_it() {
        let e = Elision {
            bytes: 4_812_003,
            lines: 61_204,
            log_path: Some("/run/artm/turn.7.txt".into()),
            log_truncated: false,
        };
        let m = e.marker();
        assert!(m.contains("4_812_003 bytes"), "{m}");
        assert!(m.contains("61_204 lines"), "{m}");
        assert!(m.contains("/run/artm/turn.7.txt"), "{m}");
        assert!(m.contains("grep"), "the marker teaches the retrieval: {m}");
    }

    #[test]
    fn a_truncated_log_says_so_rather_than_promising_the_whole_output() {
        let e = Elision {
            bytes: 1,
            lines: 1,
            log_path: Some("/run/artm/turn.7.txt".into()),
            log_truncated: true,
        };
        let m = e.marker();
        assert!(m.contains("truncated"), "{m}");
        assert!(!m.contains("Full output"), "it must not claim completeness: {m}");
    }

    #[test]
    fn with_no_log_the_marker_admits_the_output_is_gone() {
        let e = Elision { bytes: 10, lines: 2, log_path: None, log_truncated: false };
        assert!(e.marker().contains("not retained"));
    }
}
