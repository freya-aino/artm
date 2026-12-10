//! Raw mode, and getting out of it.
//!
//! The single most user-hostile failure a terminal program can have is exiting
//! without restoring the terminal: no echo, no newline translation, no visible
//! cursor. [`TtyGuard`] restores on `Drop` **and** installs a panic hook, because
//! `Drop` does not run if the process aborts and a panic in a raw terminal would
//! otherwise leave the user typing blind into a shell they cannot see.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Mutex;

use artm_core::{Error, Result, Size};
use rustix::termios::{OptionalActions, Termios};

/// Saved terminal state, kept globally so the panic hook can reach it.
///
/// A `Mutex<Option<..>>` rather than a thread local: the panic hook may run on a
/// different thread than the one that entered raw mode.
static SAVED: Mutex<Option<(i32, Termios)>> = Mutex::new(None);

/// Sequences that must be undone on exit, in reverse order of how a client sets
/// them.
const LEAVE_SEQUENCES: &str = concat!(
    "\x1b[?2004l", // bracketed paste off
    "\x1b[?1006l", // SGR mouse off
    "\x1b[?1003l", // motion tracking off
    "\x1b[?1002l", // drag tracking off
    "\x1b[?1000l", // click tracking off
    "\x1b[?1004l", // focus reporting off
    "\x1b[?25h",   // cursor visible
    "\x1b[?1049l", // leave the alternate screen
    "\x1b[0m",     // reset attributes
);

/// Owns the terminal's raw mode for as long as it lives.
#[derive(Debug)]
pub struct TtyGuard {
    fd: OwnedFd,
    original: Termios,
    restored: bool,
}

impl TtyGuard {
    /// Put `fd` into raw mode.
    ///
    /// Fails if `fd` is not a terminal, which is how `artm attach` discovers it
    /// is being run from a pipe rather than producing an unusable session.
    pub fn enter_raw(fd: OwnedFd) -> Result<Self> {
        if !rustix::termios::isatty(&fd) {
            return Err(Error::Unsupported(
                "not a terminal; `artm attach` needs a tty (try `artm ls` instead)".into(),
            ));
        }
        let original = rustix::termios::tcgetattr(&fd).map_err(io_err)?;

        let mut raw = original.clone();
        // cfmakeraw: no echo, no canonical mode, no signal generation, no input
        // or output translation. artm needs every byte exactly as typed, because
        // insert mode forwards them to the pane unchanged.
        raw.make_raw();
        rustix::termios::tcsetattr(&fd, OptionalActions::Flush, &raw).map_err(io_err)?;

        let raw_fd = rustix::fd::AsRawFd::as_raw_fd(&fd);
        *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = Some((raw_fd, original.clone()));
        install_panic_hook();

        Ok(Self { fd, original, restored: false })
    }

    /// Raw mode on this process's controlling terminal.
    pub fn enter_stdin() -> Result<Self> {
        let fd = rustix::stdio::stdin();
        let owned = rustix::io::dup(fd).map_err(io_err)?;
        Self::enter_raw(owned)
    }

    #[must_use]
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// The terminal's current size.
    pub fn size(&self) -> Result<Size> {
        let ws = rustix::termios::tcgetwinsize(&self.fd).map_err(io_err)?;
        // A zero size happens in some CI and tmux-nesting cases; a usable default
        // beats a grid that cannot be indexed.
        if ws.ws_col == 0 || ws.ws_row == 0 {
            return Ok(Size::new(80, 24));
        }
        Ok(Size::new(ws.ws_col, ws.ws_row))
    }

    /// Restore the terminal now rather than at drop.
    pub fn restore(mut self) -> Result<()> {
        self.restore_inner()
    }

    fn restore_inner(&mut self) -> Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = None;

        // Undo the modes first, while still in raw mode, so the sequences are not
        // mangled by output processing. They go to the fd this guard owns, never
        // to `std::io::stdout()`: see `write_all_fd`.
        write_all_fd(self.fd.as_fd(), LEAVE_SEQUENCES.as_bytes());

        rustix::termios::tcsetattr(&self.fd, OptionalActions::Flush, &self.original)
            .map_err(io_err)
    }
}

impl Drop for TtyGuard {
    fn drop(&mut self) {
        let _ = self.restore_inner();
    }
}

/// Install a panic hook that restores the terminal before the default handler
/// prints the message.
///
/// Without this, a panic leaves the user in a terminal with no echo, and the
/// panic message itself is unreadable because newlines are not translated.
fn install_panic_hook() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some((fd, original)) = SAVED.lock().unwrap_or_else(|e| e.into_inner()).take() {
                // SAFETY-free: borrowing a raw fd we know was a live terminal when
                // it was saved. A failure here is ignored because we are already
                // panicking and there is nothing better to do.
                let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
                write_all_fd(borrowed, LEAVE_SEQUENCES.as_bytes());
                let _ = rustix::termios::tcsetattr(borrowed, OptionalActions::Flush, &original);
            }
            previous(info);
        }));
    });
}

/// Write every byte of `bytes` to `fd`, retrying short writes and `EINTR`.
///
/// Deliberately not `std::io::stdout()`. These sequences belong to the terminal
/// a guard owns, and stdout is not reliably that terminal: it may be a pipe, and
/// under the test harness it is the developer's own terminal while the guard
/// holds a PTY fixture. Writing them there corrupts a terminal no one asked us
/// to touch. The fd is unbuffered, so there is nothing to flush.
fn write_all_fd(fd: BorrowedFd<'_>, bytes: &[u8]) {
    let mut rest = bytes;
    while !rest.is_empty() {
        match rustix::io::write(fd, rest) {
            // A zero-length write means no progress is possible; stop rather
            // than spin.
            Ok(0) => break,
            Ok(n) => rest = &rest[n..],
            Err(rustix::io::Errno::INTR) => {}
            // Nothing useful remains to be done: the caller is either tearing
            // down or already panicking.
            Err(_) => break,
        }
    }
}

fn io_err(e: rustix::io::Errno) -> Error {
    Error::Io(std::io::Error::from(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opening a PTY gives a terminal to test against without touching the real
    /// one, which matters because a test that broke the developer's terminal
    /// would be its own kind of bug.
    fn pty() -> (OwnedFd, OwnedFd) {
        let pair = artm_pty::open_pty(Size::new(80, 24)).expect("openpty");
        (pair.controller, pair.user)
    }

    #[test]
    fn entering_raw_mode_changes_the_settings_and_restores_them() {
        let (_controller, user) = pty();
        let before = rustix::termios::tcgetattr(&user).unwrap();
        assert!(
            before.local_modes.contains(rustix::termios::LocalModes::ECHO),
            "a fresh pty should start with echo on"
        );

        let guard = TtyGuard::enter_raw(user.try_clone().unwrap()).expect("raw mode");
        let during = rustix::termios::tcgetattr(&user).unwrap();
        assert!(
            !during.local_modes.contains(rustix::termios::LocalModes::ECHO),
            "raw mode must turn echo off"
        );
        assert!(
            !during.local_modes.contains(rustix::termios::LocalModes::ICANON),
            "raw mode must turn canonical mode off"
        );
        assert!(
            !during.local_modes.contains(rustix::termios::LocalModes::ISIG),
            "artm needs Ctrl-C as a byte, not as a signal"
        );

        guard.restore().unwrap();
        let after = rustix::termios::tcgetattr(&user).unwrap();
        assert_eq!(
            after.local_modes, before.local_modes,
            "the terminal must be left exactly as it was found"
        );
    }

    #[test]
    fn dropping_the_guard_restores_the_terminal() {
        let (_controller, user) = pty();
        let before = rustix::termios::tcgetattr(&user).unwrap();
        {
            let _guard = TtyGuard::enter_raw(user.try_clone().unwrap()).unwrap();
            let during = rustix::termios::tcgetattr(&user).unwrap();
            assert_ne!(during.local_modes, before.local_modes);
        }
        let after = rustix::termios::tcgetattr(&user).unwrap();
        assert_eq!(after.local_modes, before.local_modes, "Drop must restore");
    }

    #[test]
    fn restoring_twice_is_harmless() {
        let (_controller, user) = pty();
        let mut guard = TtyGuard::enter_raw(user).unwrap();
        guard.restore_inner().unwrap();
        guard.restore_inner().expect("a second restore must not fail");
    }

    #[test]
    fn size_is_read_from_the_terminal() {
        let pair = artm_pty::open_pty(Size::new(132, 50)).unwrap();
        let guard = TtyGuard::enter_raw(pair.user.try_clone().unwrap()).unwrap();
        assert_eq!(guard.size().unwrap(), Size::new(132, 50));
        drop(guard);
    }

    #[test]
    fn a_zero_size_falls_back_to_something_usable() {
        let pair = artm_pty::open_pty(Size::new(0, 0)).unwrap();
        let guard = TtyGuard::enter_raw(pair.user.try_clone().unwrap()).unwrap();
        assert_eq!(
            guard.size().unwrap(),
            Size::new(80, 24),
            "a zero-size terminal would break every index"
        );
        drop(guard);
    }

    /// Running `artm attach` from a pipe must say so rather than producing an
    /// unusable session.
    #[test]
    fn a_non_terminal_is_refused_with_a_useful_message() {
        let (reader, _writer) = rustix::pipe::pipe().unwrap();
        let err = TtyGuard::enter_raw(reader).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)));
        assert!(err.to_string().contains("needs a tty"), "{err}");
    }

    #[test]
    fn the_leave_sequences_undo_what_a_client_turns_on() {
        for seq in ["?2004l", "?1006l", "?1000l", "?25h", "?1049l", "0m"] {
            assert!(
                LEAVE_SEQUENCES.contains(seq),
                "leaving the terminal must undo {seq}"
            );
        }
    }

    /// The leave-sequences must reach the terminal the guard owns and nothing
    /// else. Writing them to `std::io::stdout()` instead would corrupt whatever
    /// stdout points at — under the test harness, the developer's own terminal.
    #[test]
    fn the_leave_sequences_are_written_to_the_owned_fd_not_stdout() {
        let (controller, user) = pty();

        TtyGuard::enter_raw(user.try_clone().unwrap())
            .expect("raw mode")
            .restore()
            .expect("restore");

        // Read back whatever the user side emitted; it surfaces on the
        // controller.
        // Polled rather than a bare blocking read: if the fix ever regresses and
        // nothing is written to the pty, this test must fail rather than hang.
        let mut seen = Vec::new();
        let mut buf = [0_u8; 256];
        while seen.len() < LEAVE_SEQUENCES.len() {
            let mut fds = [rustix::event::PollFd::new(
                &controller,
                rustix::event::PollFlags::IN,
            )];
            match rustix::event::poll(&mut fds, Some(&rustix::event::Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            })) {
                Ok(0) => break,
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => panic!("polling the controller side: {e}"),
            }
            match rustix::io::read(&controller, &mut buf) {
                Ok(0) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => panic!("reading the controller side: {e}"),
            }
        }

        let seen = String::from_utf8_lossy(&seen);
        // The pty is in canonical-off raw mode by now, but output post-processing
        // may still have translated newlines; the sequences contain none, so a
        // substring check is exact.
        for seq in ["\x1b[?1049l", "\x1b[?25h", "\x1b[0m"] {
            assert!(
                seen.contains(seq),
                "the guard's own terminal should have received {}: got {:?}",
                seq.escape_debug(),
                seen
            );
        }
    }
}
