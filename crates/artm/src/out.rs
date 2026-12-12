//! Where plain text goes.
//!
//! `artm ls`, `artm config dump` and the other scriptable verbs print lines.
//! They do it through this type rather than `println!` or `std::io::stdout()`,
//! for three reasons that each cost something real:
//!
//! - **Errors are returned.** `println!` panics on a broken pipe in a release
//!   build and swallows every other error. `artm ls | head -1` closes the pipe
//!   on line two, and a client that panics there is a client that cannot be put
//!   in a shell pipeline.
//! - **The descriptor is owned.** A duplicate of fd 1, taken once. Nothing here
//!   borrows the process-global handle that artm-term's renderer may also be
//!   holding, and the workspace has already had one bug from a stray
//!   `stdout()` write.
//! - **It is substitutable.** [`Output::buffer`] writes to memory, so every
//!   command's rendering is asserted in a unit test without a terminal
//!   anywhere near it. That is the only reason this crate has tests for its CLI
//!   output at all.
//!
//! Composed frames do **not** come through here. They go through artm-term's
//! `AnsiBackend` over the `TtyGuard`'s descriptor, which is a different fd with
//! a different lifetime.

use std::fmt;
use std::io::Write;

use artm_core::{Error, Result};

/// A line-oriented text sink.
pub struct Output {
    sink: Box<dyn Write>,
    /// Set when `sink` is an in-memory buffer, so [`Self::take`] can be
    /// refused on a real descriptor instead of returning nothing silently.
    buffered: bool,
}

impl fmt::Debug for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Output").field("buffered", &self.buffered).finish_non_exhaustive()
    }
}

/// An in-memory sink that can be read back after the fact.
#[derive(Debug, Default, Clone)]
struct Shared(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The readable half of an [`Output::buffer`].
#[derive(Debug, Clone)]
pub struct Captured(Shared);

impl Captured {
    /// Everything written so far, as text.
    ///
    /// Lossy on purpose: this exists for assertions, and a test that fails on
    /// invalid UTF-8 rather than showing what was written is a worse test.
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.0.borrow()).into_owned()
    }

    /// Written lines, with the trailing newline removed.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let text = self.text();
        if text.is_empty() {
            return Vec::new();
        }
        text.trim_end_matches('\n').split('\n').map(str::to_owned).collect()
    }
}

impl Output {
    /// Take an owned duplicate of this process's standard output.
    ///
    /// A duplicate rather than fd 1 itself, so dropping this does not close the
    /// descriptor the rest of the process — or a parent shell — is still using.
    ///
    /// **Close-on-exec, and that is load-bearing.** `dup` does not set it, and
    /// this duplicate is whatever fd 1 is — a terminal, or the write end of a
    /// shell's pipe. The client spawns `artmd` when `daemon.autostart` says to,
    /// and a daemon that inherited this descriptor would hold that pipe open
    /// for as long as it lives: `artm new | cat` printed its line and then hung
    /// forever, because `cat` was waiting for an end-of-file that a daemon on
    /// the other side of the pipe was never going to give it. It is also how a
    /// daemon ends up holding a handle to the terminal a client is drawing on.
    pub fn standard() -> Result<Self> {
        let fd = rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdout(), 0)
            .map_err(|e| Error::Io(std::io::Error::from(e)))?;
        Ok(Self { sink: Box::new(std::fs::File::from(fd)), buffered: false })
    }

    /// An in-memory sink and a handle to read it back.
    #[must_use]
    pub fn buffer() -> (Self, Captured) {
        let shared = Shared::default();
        (Self { sink: Box::new(shared.clone()), buffered: true }, Captured(shared))
    }

    /// Write one line.
    pub fn line(&mut self, text: &str) -> Result<()> {
        self.sink.write_all(text.as_bytes())?;
        self.sink.write_all(b"\n")?;
        Ok(())
    }

    /// Write several lines.
    pub fn lines<'a>(&mut self, lines: impl IntoIterator<Item = &'a str>) -> Result<()> {
        for l in lines {
            self.line(l)?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.sink.flush()?;
        Ok(())
    }

    /// Whether this sink is in memory, which only a test should care about.
    #[must_use]
    pub const fn is_buffered(&self) -> bool {
        self.buffered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buffered_output_can_be_read_back_line_by_line() {
        let (mut out, cap) = Output::buffer();
        out.line("first").unwrap();
        out.lines(["second", "third"]).unwrap();
        assert_eq!(cap.lines(), vec!["first", "second", "third"]);
        assert!(out.is_buffered());
    }

    #[test]
    fn an_empty_output_has_no_lines_rather_than_one_empty_line() {
        let (_out, cap) = Output::buffer();
        assert!(cap.lines().is_empty(), "nothing written must read back as nothing");
        assert_eq!(cap.text(), "");
    }

    /// A broken pipe has to come back as an error the caller can choose to
    /// ignore, because `println!` turning it into a panic is precisely what
    /// stops a client from being usable in a pipeline.
    #[test]
    fn a_write_failure_is_returned_rather_than_panicking() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut out = Output { sink: Box::new(Broken), buffered: false };
        let err = out.line("anything").unwrap_err();
        assert!(matches!(err, Error::Io(_)), "{err}");
    }
}
