//! Whether the compositor's diff is actually working.
//!
//! The compositor's whole claim is that a one-character change costs a
//! one-character write, and nothing in this crate could tell you whether that
//! held on a real screen. A test asserts it for a frame somebody wrote by hand;
//! this answers it for the frames an agent is producing right now.
//!
//! **Four numbers, and they are the four.** Scanned cells say how much screen
//! was considered. Changed cells say how much of it moved. Changed **runs** say
//! how fragmented the movement was — the number that separates "one word
//! changed" from "one cell in each of forty rows changed", which cost the same
//! in changed cells and nothing like the same in bytes. Bytes emitted is the
//! answer the other three are predicting, and the only one the terminal
//! actually sees. A diff that is working keeps the ratio of bytes to scanned
//! cells small; a diff that has regressed tells you so in one line.
//!
//! ## What this costs when it is off
//!
//! Recording is behind one atomic load — a `OnceLock<bool>` read, resolved
//! once from the environment and never again. [`timer`] returns an `Option`
//! that is `None` when disabled, so an instrumented call site is two lines with
//! no `if` in it and a dropped `None` compiles to nothing.
//!
//! The four counts themselves are gathered **unconditionally**, and that is a
//! deliberate departure from guarding everything. None of them needs a per-cell
//! counter: scanned cells is the screen's area, and changed cells and changed
//! runs accumulate once per emitted span, of which a quiet frame has none and a
//! busy frame has a few dozen. Putting a branch inside the diff's inner loop to
//! save four additions per frame would cost more than it saved and would put a
//! conditional in the hot path this exists to measure.
//!
//! ## Where it goes
//!
//! Through `tracing`, at `info`, on the target `artm_term::render_prof`, one
//! line per second. **Never to `stdout`.** This crate owns a terminal file
//! descriptor; a `print!` here lands in the middle of the frame it was
//! measuring, and a direct `stdout()` write escapes libtest's capture into the
//! developer's own terminal — which this crate has done before, and
//! [AGENT.md](../../../AGENT.md) forbids for exactly that reason.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The environment variable that turns this on.
///
/// Any value but the empty string and `0`, so `=1`, `=true` and `=yes` all
/// work and nobody has to remember which.
pub const ENV_VAR: &str = "ARTM_RENDER_PROF";

/// How often the accumulated figures are emitted.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// How long [`Compositor::encode`](crate::Compositor::encode) took, in
/// microseconds.
pub const ENCODE: &str = "render.encode_us";

/// Cells the diff looked at.
pub const SCANNED_CELLS: &str = "render.scanned_cells";

/// Cells the diff decided to write.
pub const CHANGED_CELLS: &str = "render.changed_cells";

/// Contiguous spans those cells fell into — the fragmentation, which is what
/// turns a small `changed_cells` into a large `bytes_emitted`.
pub const CHANGED_RUNS: &str = "render.changed_runs";

/// Bytes the backend actually wrote to the terminal.
pub const BYTES_EMITTED: &str = "render.bytes_emitted";

/// Every metric this module reports, in the order a flushed line lists them.
///
/// A fixed order so two runs of the same workload produce lines that can be
/// diffed, and a fixed list so the names stay greppable: these strings are the
/// interface, and renaming one silently breaks every saved comparison.
pub const METRICS: [&str; 5] = [ENCODE, SCANNED_CELLS, CHANGED_CELLS, CHANGED_RUNS, BYTES_EMITTED];

/// What has been recorded for one metric.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stat {
    /// How many times it was recorded.
    pub count: u64,
    /// The sum of the values.
    pub total: u64,
    /// The largest single value, which is the one that made the screen stutter.
    pub max: u64,
}

impl Stat {
    /// The mean, or zero for a metric nothing was recorded for.
    #[must_use]
    pub const fn mean(self) -> u64 {
        match self.total.checked_div(self.count) {
            Some(mean) => mean,
            None => 0,
        }
    }
}

/// An accumulator.
///
/// A type rather than only the global one, so a test can drive an accumulator
/// nobody else is writing to. The global is a process-wide singleton and the
/// process-wide singleton in this crate's other module is the one that bought
/// `tty.rs` its `TEST_GLOBALS` mutex; a plain struct avoids repeating that.
#[derive(Debug, Default)]
pub struct Metrics {
    stats: BTreeMap<&'static str, Stat>,
}

impl Metrics {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one observation in.
    pub fn record(&mut self, metric: &'static str, value: u64) {
        let stat = self.stats.entry(metric).or_default();
        stat.count += 1;
        stat.total += value;
        stat.max = stat.max.max(value);
    }

    /// What has been recorded for `metric`, or `None` if nothing has.
    #[must_use]
    pub fn get(&self, metric: &'static str) -> Option<Stat> {
        self.stats.get(metric).copied()
    }

    /// Whether nothing has been recorded at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stats.is_empty()
    }

    /// One line's worth of text, in [`METRICS`] order.
    ///
    /// Built as a string rather than as structured `tracing` fields because the
    /// field set would have to be a literal: a name cannot be computed at a
    /// `tracing` macro, so five fields would mean five hardcoded names in a
    /// second place to keep in step with [`METRICS`].
    #[must_use]
    pub fn line(&self) -> String {
        let mut line = String::new();
        for metric in METRICS {
            let Some(stat) = self.get(metric) else { continue };
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(&format!(
                "{metric}={{n:{},mean:{},max:{}}}",
                stat.count,
                stat.mean(),
                stat.max
            ));
        }
        line
    }
}

/// Resolved once from the environment.
static ENABLED: OnceLock<bool> = OnceLock::new();

/// The global accumulator, and when it was last emptied.
static GLOBAL: Mutex<Option<(Metrics, Instant)>> = Mutex::new(None);

/// Whether the profiler is on.
///
/// Off unless [`ENV_VAR`] is set to something other than the empty string or
/// `0`. Read once; a later `set_var` does not turn it on, which is the point of
/// a `OnceLock` here — a call site must cost the same load every time rather
/// than a string lookup.
#[must_use]
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| match std::env::var(ENV_VAR) {
        Ok(value) => !value.is_empty() && value != "0",
        Err(_) => false,
    })
}

/// Record one observation, if the profiler is on.
pub fn count(metric: &'static str, value: u64) {
    if !enabled() {
        return;
    }
    let now = Instant::now();
    let mut guard = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    let (metrics, since) = guard.get_or_insert_with(|| (Metrics::new(), now));
    metrics.record(metric, value);
    if now.duration_since(*since) < FLUSH_INTERVAL {
        return;
    }
    let line = metrics.line();
    *metrics = Metrics::new();
    *since = now;
    // The lock is dropped before the log, so a subscriber that takes its time
    // does not block the frame that triggered the flush.
    drop(guard);
    tracing::info!(target: "artm_term::render_prof", "{line}");
}

/// Start a timer, if the profiler is on.
///
/// The `Option` is the ergonomic trick and it is worth stating: because `None`
/// is what a disabled profiler returns, an instrumented call site is
///
/// ```ignore
/// let _t = render_prof::timer(render_prof::ENCODE);
/// ```
///
/// with no `if`, no block and no second code path to get wrong. A `None` has no
/// `Drop` work to do.
#[must_use]
pub fn timer(metric: &'static str) -> Option<Timer> {
    enabled().then(|| Timer { metric, started: Instant::now() })
}

/// Records its lifetime in microseconds when dropped.
#[derive(Debug)]
pub struct Timer {
    metric: &'static str,
    started: Instant,
}

impl Drop for Timer {
    fn drop(&mut self) {
        let micros = self.started.elapsed().as_micros();
        count(self.metric, u64::try_from(micros).unwrap_or(u64::MAX));
    }
}

/// What the global accumulator holds right now, for a test or a diagnostic.
#[must_use]
pub fn snapshot(metric: &'static str) -> Option<Stat> {
    GLOBAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|(metrics, _)| metrics.get(metric))
}

/// Whether the global accumulator has anything in it at all.
#[must_use]
pub fn is_empty() -> bool {
    GLOBAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_none_or(|(metrics, _)| metrics.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The requirement that comes before every other one: a profiler nobody
    /// asked for must do nothing. Driving the public call sites and then
    /// finding the accumulator still empty is the assertion — not that
    /// `enabled()` is false, which would only test the environment.
    #[test]
    fn the_profiler_records_nothing_when_it_is_disabled() {
        assert!(!enabled(), "the test environment must not set {ENV_VAR}");

        for metric in METRICS {
            count(metric, 1_000);
        }
        {
            let _t = timer(ENCODE);
            assert!(_t.is_none(), "a disabled timer is None, so a call site needs no `if`");
        }

        assert!(is_empty(), "a disabled profiler must not allocate a single counter");
        for metric in METRICS {
            assert_eq!(snapshot(metric), None, "{metric} was recorded while disabled");
        }
    }

    /// The arithmetic the flushed line reports. `count` is observations, `total`
    /// is their sum and `max` is the worst one — the worst frame being the one
    /// that made the screen stutter, which a mean hides.
    #[test]
    fn the_accumulator_reports_count_total_and_the_worst_value() {
        let mut m = Metrics::new();
        assert!(m.is_empty());
        for value in [10, 40, 25] {
            m.record(CHANGED_CELLS, value);
        }
        let stat = m.get(CHANGED_CELLS).expect("recorded");
        assert_eq!(stat.count, 3);
        assert_eq!(stat.total, 75);
        assert_eq!(stat.max, 40);
        assert_eq!(stat.mean(), 25);
        assert_eq!(m.get(BYTES_EMITTED), None, "an unrecorded metric is absent, not zero");
    }

    /// The names are the interface. A run profiled today is compared against a
    /// run profiled next month by grepping for these strings, so a rename is a
    /// silent break of every saved comparison.
    #[test]
    fn the_metric_names_are_stable_and_greppable() {
        assert_eq!(
            METRICS,
            [
                "render.encode_us",
                "render.scanned_cells",
                "render.changed_cells",
                "render.changed_runs",
                "render.bytes_emitted",
            ]
        );
        let mut m = Metrics::new();
        for metric in METRICS {
            m.record(metric, 7);
        }
        let line = m.line();
        for metric in METRICS {
            assert!(line.contains(metric), "{metric} missing from {line:?}");
        }
        // In order, so two runs' lines diff cleanly.
        let positions: Vec<usize> = METRICS.iter().map(|m| line.find(m).unwrap()).collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{line:?}");
    }

    /// This crate owns a terminal file descriptor, so a write to `stdout` here
    /// lands in the middle of the frame it was measuring — and under test it
    /// escapes libtest's capture into the developer's own terminal, which is a
    /// bug this crate has already shipped once. A source-level check, because
    /// the damage is to a terminal the test binary does not own and cannot
    /// inspect; the forbidden spellings are assembled so this test's own source
    /// does not trip it.
    #[test]
    fn the_profiler_never_writes_to_stdout() {
        let src = include_str!("render_prof.rs");
        for forbidden in
            [concat!("print", "!("), concat!("std::io::", "stdout"), concat!("eprint", "ln!")]
        {
            assert!(
                !src.contains(forbidden),
                "`{forbidden}` is in render_prof.rs; a profiler for a crate that owns a \
                 terminal fd reports through tracing or not at all"
            );
        }
        assert!(src.contains("tracing::info!"), "and it does have to report somewhere");
    }
}
