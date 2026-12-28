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

/// A line-oriented text sink, with a second one beside it for diagnostics.
pub struct Output {
    sink: Box<dyn Write>,
    /// Where [`Self::warn`] goes: a duplicate of fd 2, or a buffer of its own.
    ///
    /// **Separate from `sink`, and that is the whole point.** A warning is prose
    /// for whoever is reading the terminal; `sink` is a contract a script
    /// parses. `artm config dump` printed its warnings as `# warning:` lines
    /// into its own output and so mixed the two -- a user piping the dump into
    /// a file got prose in it, and a user reading it on screen could not tell
    /// the warning from the configuration.
    diagnostic: Box<dyn Write>,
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
        let dup = |fd| {
            rustix::io::fcntl_dupfd_cloexec(fd, 0)
                .map(|fd| Box::new(std::fs::File::from(fd)) as Box<dyn Write>)
                .map_err(|e| Error::Io(std::io::Error::from(e)))
        };
        Ok(Self {
            sink: dup(rustix::stdio::stdout())?,
            diagnostic: dup(rustix::stdio::stderr())?,
            buffered: false,
        })
    }

    /// An in-memory sink and a handle to read it back.
    ///
    /// Diagnostics are discarded: a caller that wants to assert on them uses
    /// [`Self::buffer_both`], and every other test would otherwise have to say
    /// so to ignore them.
    #[must_use]
    pub fn buffer() -> (Self, Captured) {
        let (out, captured, _) = Self::buffer_both();
        (out, captured)
    }

    /// Both sinks in memory, read back separately.
    ///
    /// Two handles rather than one interleaved transcript, because what is
    /// being asserted is precisely that a warning did *not* land in the other
    /// stream.
    #[must_use]
    pub fn buffer_both() -> (Self, Captured, Captured) {
        let sink = Shared::default();
        let diagnostic = Shared::default();
        (
            Self {
                sink: Box::new(sink.clone()),
                diagnostic: Box::new(diagnostic.clone()),
                buffered: true,
            },
            Captured(sink),
            Captured(diagnostic),
        )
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

    /// Write one diagnostic line to stderr.
    ///
    /// **Infallible by design, unlike [`Self::line`].** A warning is something
    /// artm is saying on the way to doing what it was asked; a closed stderr
    /// must not turn a verb that was going to succeed into one that failed, and
    /// there is nothing a caller could usefully do about the error anyway. The
    /// warning is lost and the command still runs, which is the right way
    /// round. Flushed each time for the same reason: it is the last thing that
    /// should be dropped on the way out.
    pub fn warn(&mut self, text: &str) {
        let _ = self.diagnostic.write_all(text.as_bytes());
        let _ = self.diagnostic.write_all(b"\n");
        let _ = self.diagnostic.flush();
    }

    pub fn flush(&mut self) -> Result<()> {
        let _ = self.diagnostic.flush();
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
        let mut out =
            Output { sink: Box::new(Broken), diagnostic: Box::new(Broken), buffered: false };
        let err = out.line("anything").unwrap_err();
        assert!(matches!(err, Error::Io(_)), "{err}");

        // And the diagnostic channel swallows the same failure rather than
        // propagating it: losing a warning is better than failing a command
        // that was going to work.
        out.warn("a warning nobody will see");
    }

    /// The split this exists for: a warning is readable on a terminal and
    /// absent from the stream a script parses.
    #[test]
    fn a_warning_goes_to_stderr_and_leaves_stdout_alone() {
        let (mut out, stdout, stderr) = Output::buffer_both();
        out.warn("artm: warning: ui.status_right is set and artm does not honour it yet");
        out.line("ui.scrollback_lines = 100000").unwrap();

        assert_eq!(stdout.lines(), vec!["ui.scrollback_lines = 100000"]);
        assert_eq!(stderr.lines().len(), 1);
        assert!(stderr.lines()[0].contains("status_right"), "{:?}", stderr.lines());
    }
}
