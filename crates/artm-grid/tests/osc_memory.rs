//! An unterminated OSC must not grow the process without bound.
//!
//! `vte` with its `std` feature buffers an OSC payload in a `Vec` with no cap,
//! so `printf '\e]0;'; yes` used to grow `artmd` until it was killed. This is
//! its own test binary, holding one test, so that the resident-set figure it
//! reads is not disturbed by other tests allocating on sibling threads.

use artm_core::Size;
use artm_grid::Grid;

/// Resident set size in KiB, from `/proc/self/status`.
#[cfg(target_os = "linux")]
fn rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .expect("VmRSS line")
}

#[cfg(target_os = "linux")]
#[test]
fn a_hundred_megabyte_osc_does_not_grow_memory() {
    let mut g = Grid::with_size(Size::new(80, 24));
    let chunk = vec![b'y'; 64 * 1024];
    // Warm up: let the parser and the grid reach their steady-state size.
    g.feed(b"\x1b]0;");
    for _ in 0..4 {
        g.feed(&chunk);
    }
    let before = rss_kib();
    for _ in 0..(100 * 1024 * 1024 / chunk.len()) {
        g.feed(&chunk);
    }
    let grown = rss_kib().saturating_sub(before);
    assert!(grown < 16 * 1024, "feeding a 100 MB OSC grew the resident set by {grown} KiB");

    g.feed(b"\x07after");
    assert_eq!(g.title(), "", "the aborted OSC must not set a title");
    assert_eq!(g.line_text(0).as_deref(), Some("after"));
}
