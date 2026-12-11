//! Cross-crate integration tests for artm. There is deliberately no library
//! here.
//!
//! The tests live in `tests/`, and this file exists only because cargo needs a
//! package in order to find them. See this crate's `README.md` for what belongs
//! in `tests/` and what does not.
//!
//! Resist the temptation to put shared test helpers here. A helper in this file
//! becomes part of a published-shaped crate's public surface, and a helper that
//! several integration tests share is usually a sign the thing being helped with
//! belongs in the crate that owns it. Put helpers in the test file that needs
//! them, or in `tests/common/mod.rs` if two files genuinely share one.
