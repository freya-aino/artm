//! Raw mode, and getting out of it.
//!
//! The single most user-hostile failure a terminal program can have is exiting
//! without restoring the terminal: no echo, no newline translation, no visible
//! cursor. [`TtyGuard`] restores on `Drop` **and** installs a panic hook, because
//! `Drop` does not run if the process aborts and a panic in a raw terminal would
//! otherwise leave the user typing blind into a shell they cannot see.
//!
//! The hook is the dangerous half, and the reason this module reads the way it
//! does. A panic hook is **process-global** and outlives any individual guard,
//! so whatever it reaches for has to still be the terminal the guard meant. The
//! first version of this module stored a bare `i32` file descriptor in a global
//! and borrowed it back inside the hook. A file descriptor number is not an
//! identity: close it and the kernel hands the same number to the next `open`.
//! In a test binary — many threads, pty fixtures opened and dropped constantly,
//! a panic possible from any test — that meant a panic could make the hook write
//! escape sequences and call `tcsetattr` on *whatever that number now was*,
//! which under `cargo test` plausibly includes the developer's own terminal.
//! That was an open bug, suspected in two killed agent sessions.
//!
//! So the global now holds a [`Weak<OwnedFd>`](std::sync::Weak) rather than a
//! number. The only strong reference lives in the guard, so the upgrade inside
//! the hook succeeds **if and only if** the guard is still alive; and while the
//! upgrade holds, the descriptor cannot be closed underneath it. A dead guard is
//! observably dead and the hook does nothing. There is no `unsafe` left in this
//! module, and a recycled descriptor number is no longer reachable from it at
//! all. A generation number is carried alongside so that a guard's `Drop` clears
//! only its *own* registration and never discards a newer guard's.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use artm_core::{Error, Result, Size};
use rustix::termios::{OptionalActions, Termios};

/// Saved terminal state, kept globally so the panic hook can reach it.
///
/// A `Mutex<Option<..>>` rather than a thread local: the panic hook may run on a
/// different thread than the one that entered raw mode.
static SAVED: Mutex<Option<Saved>> = Mutex::new(None);

/// Hands out a fresh identity to every guard, so a `Drop` can tell its own
/// registration apart from one a later guard installed over the top of it.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// What the panic hook needs in order to put a terminal back.
#[derive(Debug)]
struct Saved {
    /// A non-owning handle to the live guard's descriptor.
    ///
    /// Deliberately not a raw `i32` and not an `OwnedFd`: a raw number can be
    /// recycled by a later `open` after the guard closes it, and an owned copy
    /// here would keep a descriptor open for the life of the process. A `Weak`
    /// is exactly the "use it only if it is still the thing I meant" semantics
    /// this needs.
    fd: Weak<OwnedFd>,
    original: Termios,
    generation: u64,
}

/// Sequences that must be undone on exit, in reverse order of how a client sets
/// them.
const LEAVE_SEQUENCES: &str = concat!(
    // Appearance reports off. First, because it is the one mode here that makes
    // the terminal keep *sending* rather than merely keep displaying: a
    // multiplexer that left it on hands the shell underneath a stream of
    // `CSI ? 997 ; n` that it will read as keystrokes, every time the user
    // changes their theme, forever. This crate takes one entry on the
    // terminal's mode stack and gives it back.
    "\x1b[?2031l",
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

/// Permission to put this process's **real** controlling terminal into raw mode.
///
/// [`TtyGuard::enter_stdin`] is the one entry point in this crate that can touch
/// the terminal the caller is actually sitting in, rather than a pty fixture it
/// opened for itself. Reaching it by accident from a test leaves that session
/// with no echo, no newline translation and no visible cursor — which is to say,
/// it breaks the terminal of whoever ran the suite, and `cargo test`'s own
/// output capture does nothing to contain it.
///
/// Requiring a witness makes that unreachable rather than merely discouraged:
/// the only constructor is [`RealTerminal::claim_from_main`], and it is compiled
/// out of this crate's test build, so a unit test here cannot name a value of
/// this type at all. Tests use [`TtyGuard::enter_raw`] over a pty instead, which
/// is what they wanted in the first place.
#[derive(Debug)]
pub struct RealTerminal(());

impl RealTerminal {
    /// Claim this process's controlling terminal, from a real entry point.
    ///
    /// Call this once, from `main`, in a process whose whole job is to own a
    /// terminal — `artm attach` and nothing else. The name is deliberately
    /// awkward: it should be obvious in review that a call site is asserting
    /// "this process is a terminal client", and obvious that a test asserting
    /// the same thing is lying.
    #[cfg(not(test))]
    #[must_use]
    pub const fn claim_from_main() -> Self {
        Self(())
    }
}

/// Owns the terminal's raw mode for as long as it lives.
#[derive(Debug)]
pub struct TtyGuard {
    /// The sole strong reference to the descriptor. The panic hook holds a
    /// `Weak` to this `Arc`; dropping the guard is therefore what makes the
    /// hook inert, with no window in between.
    fd: Arc<OwnedFd>,
    original: Termios,
    generation: u64,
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

        let fd = Arc::new(fd);
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        *SAVED.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Saved { fd: Arc::downgrade(&fd), original: original.clone(), generation });
        install_panic_hook();

        Ok(Self { fd, original, generation, restored: false })
    }

    /// Raw mode on this process's controlling terminal.
    ///
    /// Takes a [`RealTerminal`] witness, and then checks the claim rather than
    /// trusting it: stdin must be a terminal *and* must be the same device as
    /// `/dev/tty`. A redirected stdin — a pipe, a pty fixture, another session's
    /// terminal — is refused with [`Error::Unsupported`] instead of being put
    /// into raw mode and restored later, maybe, by somebody else's `Drop`.
    pub fn enter_stdin(_permission: &RealTerminal) -> Result<Self> {
        let stdin = rustix::stdio::stdin();
        if !is_the_controlling_terminal(stdin) {
            return Err(Error::Unsupported(
                "stdin is not this process's controlling terminal; \
                 pass the terminal's fd to `TtyGuard::enter_raw` instead"
                    .into(),
            ));
        }
        // Close-on-exec, like every other descriptor artm owns: a child forked
        // while the guard is alive must not inherit a second handle on the
        // real terminal under a number nobody tracks.
        let owned = rustix::io::fcntl_dupfd_cloexec(stdin, 0).map_err(io_err)?;
        Self::enter_raw(owned)
    }

    #[must_use]
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// The terminal's current size.
    pub fn size(&self) -> Result<Size> {
        let ws = rustix::termios::tcgetwinsize(self.fd.as_fd()).map_err(io_err)?;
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
        self.clear_registration();

        // Undo the modes first, while still in raw mode, so the sequences are not
        // mangled by output processing. They go to the fd this guard owns, never
        // to `std::io::stdout()`: see `write_all_fd`.
        write_all_fd(self.fd.as_fd(), LEAVE_SEQUENCES.as_bytes());

        rustix::termios::tcsetattr(self.fd.as_fd(), OptionalActions::Flush, &self.original)
            .map_err(io_err)
    }

    /// Withdraw this guard's state from the panic hook's reach.
    ///
    /// Only if it is still *this* guard's state. Two guards can overlap — a
    /// second `enter_raw` overwrites the registration while the first is still
    /// alive — and clearing unconditionally would mean the older guard's `Drop`
    /// silently disarming the newer guard's panic restore.
    fn clear_registration(&self) {
        let mut saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
        if saved.as_ref().is_some_and(|s| s.generation == self.generation) {
            *saved = None;
        }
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
            restore_saved_terminal();
            previous(info);
        }));
    });
}

/// Put the registered terminal back, if there still is one.
///
/// Returns whether it did anything, which is the whole point: the answer is
/// `false` once the registering [`TtyGuard`] is gone, and that is what makes a
/// recycled descriptor number unreachable from here.
///
/// A free function rather than the hook's body inline so it can be tested
/// directly. Testing it through an actual panic would mean a test whose failure
/// mode is corrupting the terminal it is run from, which is the class of bug
/// this code exists to prevent.
///
/// The registration is left in place rather than taken. Restoring twice is
/// harmless — the sequences are idempotent and the descriptor is held open by
/// the upgrade for as long as the writes take — whereas taking it would mean a
/// second panic, or an abort after a caught panic, finding nothing to restore.
fn restore_saved_terminal() -> bool {
    // The lock is released before the hook chains onward, so a panic in the
    // previous hook cannot deadlock against it.
    let saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(saved) = saved.as_ref() else { return false };
    // This upgrade is the safety property. It succeeds only while the guard that
    // registered the descriptor still holds it, so the descriptor is open and is
    // still the terminal that was saved; it fails once the guard is dropped, and
    // the number it used to have — now possibly some unrelated file, or the real
    // terminal — is never named here.
    let Some(fd) = saved.fd.upgrade() else { return false };
    write_all_fd(fd.as_fd(), LEAVE_SEQUENCES.as_bytes());
    let _ = rustix::termios::tcsetattr(fd.as_fd(), OptionalActions::Flush, &saved.original);
    true
}

/// Whether `fd` is this process's controlling terminal, and not merely *a*
/// terminal.
///
/// Compares the device behind `fd` with the device behind `/dev/tty`, which the
/// kernel resolves to the caller's controlling terminal. `O_NOCTTY` so that the
/// check itself never acquires one. Any failure answers "no": a process with no
/// controlling terminal, or an `fd` that is a pipe, must take the refusal path.
fn is_the_controlling_terminal(fd: BorrowedFd<'_>) -> bool {
    use rustix::fs::{Mode, OFlags};

    if !rustix::termios::isatty(fd) {
        return false;
    }
    let Ok(ctty) = rustix::fs::open("/dev/tty", OFlags::RDONLY | OFlags::NOCTTY, Mode::empty())
    else {
        return false;
    };
    let (Ok(a), Ok(b)) = (rustix::fs::fstat(fd), rustix::fs::fstat(&ctty)) else {
        return false;
    };
    a.st_rdev == b.st_rdev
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

    /// Serialises every test that touches the process-global registration.
    ///
    /// `SAVED` is one slot shared by the whole process, and libtest runs these
    /// tests on parallel threads: two guards entering raw mode at once, or a
    /// test inspecting the slot while another installs into it, is a race by
    /// construction. Before this lock existed the races were merely invisible,
    /// because no test looked at the slot. Now that some do, the lock is what
    /// keeps them honest — and a flaky test in a suite nobody dares to run is
    /// worse than no test at all.
    static TEST_GLOBALS: Mutex<()> = Mutex::new(());

    fn exclusive() -> std::sync::MutexGuard<'static, ()> {
        TEST_GLOBALS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opening a PTY gives a terminal to test against without touching the real
    /// one, which matters because a test that broke the developer's terminal
    /// would be its own kind of bug.
    fn pty() -> (OwnedFd, OwnedFd) {
        let pair = artm_pty::open_pty(Size::new(80, 24)).expect("openpty");
        (pair.controller, pair.user)
    }

    #[test]
    fn entering_raw_mode_changes_the_settings_and_restores_them() {
        let _globals = exclusive();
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
        let _globals = exclusive();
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
        let _globals = exclusive();
        let (_controller, user) = pty();
        let mut guard = TtyGuard::enter_raw(user).unwrap();
        guard.restore_inner().unwrap();
        guard.restore_inner().expect("a second restore must not fail");
    }

    #[test]
    fn size_is_read_from_the_terminal() {
        let _globals = exclusive();
        let pair = artm_pty::open_pty(Size::new(132, 50)).unwrap();
        let guard = TtyGuard::enter_raw(pair.user.try_clone().unwrap()).unwrap();
        assert_eq!(guard.size().unwrap(), Size::new(132, 50));
        drop(guard);
    }

    #[test]
    fn a_zero_size_falls_back_to_something_usable() {
        let _globals = exclusive();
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
        for seq in ["?2031l", "?2004l", "?1006l", "?1000l", "?25h", "?1049l", "0m"] {
            assert!(LEAVE_SEQUENCES.contains(seq), "leaving the terminal must undo {seq}");
        }
    }

    /// The appearance subscription is the one mode here that makes the terminal
    /// keep **sending**. A multiplexer that exited without undoing it leaves
    /// the shell underneath reading `CSI ? 997 ; n` as keystrokes every time
    /// the user changes their theme — so this asserts against the terminal,
    /// not against the constant: the bytes have to reach the fd.
    #[test]
    fn the_appearance_subscription_is_given_back_on_exit() {
        let _globals = exclusive();
        let (controller, user) = pty();

        TtyGuard::enter_raw(user.try_clone().unwrap())
            .expect("raw mode")
            .restore()
            .expect("restore");

        let seen = drain(&controller);
        assert!(
            seen.contains(std::str::from_utf8(crate::appearance::UNSUBSCRIBE).expect("ascii")),
            "the terminal must be unsubscribed from appearance reports: got {seen:?}"
        );
    }

    /// The pair that makes the subscription a loan rather than a change: this
    /// crate takes exactly one entry on the terminal's mode stack for it, and
    /// the leave sequences give that one entry back.
    #[test]
    fn the_subscription_set_at_entry_is_the_one_undone_at_exit() {
        let backend =
            crate::AnsiBackend::new(Vec::new(), Size::new(80, 24), crate::TermCaps::minimal());
        let enter = backend.enter_sequences();
        let subscribe = crate::appearance::SUBSCRIBE;
        assert_eq!(
            enter.windows(subscribe.len()).filter(|w| *w == subscribe).count(),
            1,
            "one entry on the mode stack, not two"
        );
        assert_eq!(
            LEAVE_SEQUENCES
                .as_bytes()
                .windows(crate::appearance::UNSUBSCRIBE.len())
                .filter(|w| *w == crate::appearance::UNSUBSCRIBE)
                .count(),
            1,
            "and exactly one give-back"
        );
    }

    /// The leave-sequences must reach the terminal the guard owns and nothing
    /// else. Writing them to `std::io::stdout()` instead would corrupt whatever
    /// stdout points at — under the test harness, the developer's own terminal.
    #[test]
    fn the_leave_sequences_are_written_to_the_owned_fd_not_stdout() {
        let _globals = exclusive();
        let (controller, user) = pty();

        TtyGuard::enter_raw(user.try_clone().unwrap())
            .expect("raw mode")
            .restore()
            .expect("restore");

        let seen = drain(&controller);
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

    /// Read whatever the user side emitted; it surfaces on the controller.
    ///
    /// Polled rather than a bare blocking read: if a fix ever regresses and
    /// nothing is written to the pty, the caller must fail rather than hang.
    fn drain(controller: &OwnedFd) -> String {
        let mut seen = Vec::new();
        let mut buf = [0_u8; 256];
        while seen.len() < LEAVE_SEQUENCES.len() {
            let mut fds = [rustix::event::PollFd::new(controller, rustix::event::PollFlags::IN)];
            match rustix::event::poll(
                &mut fds,
                Some(&rustix::event::Timespec { tv_sec: 1, tv_nsec: 0 }),
            ) {
                Ok(0) => break,
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => panic!("polling the controller side: {e}"),
            }
            match rustix::io::read(controller, &mut buf) {
                Ok(0) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => panic!("reading the controller side: {e}"),
            }
        }
        String::from_utf8_lossy(&seen).into_owned()
    }

    /// The bug this module was rewritten for.
    ///
    /// The old hook kept a raw `i32`. Dropping the guard closed that descriptor
    /// and the number went back to the kernel's free list, so the very next
    /// `open` in the process — in a test binary, constantly — took it over. A
    /// panic after that point made the hook write escape sequences and call
    /// `tcsetattr` on a file it had never been given, with the real terminal a
    /// realistic candidate.
    ///
    /// This test reproduces the aliasing deliberately: register a descriptor,
    /// close it, grab the freed number back with a fresh `open`, and then ask
    /// the restore path to run. It must decline, and the recycled descriptor
    /// must be untouched.
    #[test]
    fn the_panic_hook_does_nothing_once_the_guard_that_registered_the_fd_is_gone() {
        let _globals = exclusive();
        let (_controller, user) = pty();
        let original = rustix::termios::tcgetattr(&user).unwrap();
        let number = rustix::fd::AsRawFd::as_raw_fd(&user);

        {
            let fd = Arc::new(user);
            *SAVED.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Saved { fd: Arc::downgrade(&fd), original, generation: 0 });
            // Closes the descriptor while the registration stays behind, which
            // is exactly the state the old code could reach.
        }

        // Claim the freed number back. `open` hands out the lowest free
        // descriptor, so this is usually the same integer the hook used to
        // hold; other threads in the test binary may race us for it, hence a
        // report rather than an assertion on the number itself.
        let recycled = rustix::fs::open(
            "/dev/null",
            rustix::fs::OFlags::RDWR | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let recycled_number = rustix::fd::AsRawFd::as_raw_fd(&recycled);

        assert!(
            !restore_saved_terminal(),
            "the restore path must decline once the registering guard is gone \
             (fd {number} was recycled as fd {recycled_number})"
        );

        *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The other half of the property: declining must not be the *only* thing
    /// the restore path ever does, or the panic hook would be decoration.
    #[test]
    fn the_panic_hook_restores_the_terminal_while_its_guard_is_alive() {
        let _globals = exclusive();
        let (controller, user) = pty();
        let before = rustix::termios::tcgetattr(&user).unwrap();
        let guard = TtyGuard::enter_raw(user.try_clone().unwrap()).unwrap();

        assert!(
            restore_saved_terminal(),
            "a live guard's terminal must be restorable from the hook"
        );
        let after = rustix::termios::tcgetattr(&user).unwrap();
        assert_eq!(
            after.local_modes, before.local_modes,
            "the hook must undo raw mode, not merely write bytes"
        );
        let seen = drain(&controller);
        assert!(
            seen.contains("\x1b[?1049l"),
            "the hook's sequences must reach the guard's own fd: got {seen:?}"
        );

        drop(guard);
    }

    #[test]
    fn a_dropped_guard_leaves_no_registration_behind() {
        let _globals = exclusive();
        let (_controller, user) = pty();
        drop(TtyGuard::enter_raw(user.try_clone().unwrap()).unwrap());
        assert!(
            SAVED.lock().unwrap_or_else(|e| e.into_inner()).is_none(),
            "Drop must withdraw the guard's state from the hook's reach"
        );
    }

    /// Guards can overlap, and the older one's `Drop` must not disarm the newer
    /// one's panic restore. A single global slot plus unconditional clearing
    /// would do exactly that.
    #[test]
    fn dropping_an_older_guard_does_not_discard_a_newer_guards_registration() {
        let _globals = exclusive();
        let (_c1, user1) = pty();
        let (_c2, user2) = pty();

        let older = TtyGuard::enter_raw(user1).unwrap();
        let newer = TtyGuard::enter_raw(user2).unwrap();
        let newer_generation = newer.generation;

        drop(older);

        let saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            saved.as_ref().map(|s| s.generation),
            Some(newer_generation),
            "the live guard's registration must survive an older guard's Drop"
        );
        drop(saved);
        drop(newer);
    }

    /// A source-level regression test, because the failure it guards against
    /// cannot be observed from inside the process it would corrupt: by the time
    /// a recycled descriptor has been written to, the damage is to a terminal
    /// this test binary does not own and cannot inspect.
    ///
    /// The forbidden spellings are assembled with `concat!` so that this test's
    /// own source does not trip it.
    #[test]
    fn the_restore_path_names_no_raw_descriptor_and_opens_no_unchecked_block() {
        let src = include_str!("tty.rs");
        for forbidden in
            [concat!("borrow", "_raw"), concat!("from", "_raw_fd"), concat!("un", "safe {")]
        {
            assert!(
                !src.contains(forbidden),
                "`{forbidden}` is back in tty.rs; the panic hook must reach its \
                 terminal through an owned handle, never through a descriptor number"
            );
        }
    }

    /// `enter_stdin` is the one call here that can reach the terminal the suite
    /// is being run from, so this crate's tests must not be able to reach *it*.
    /// The guarantee is a compile-time one — [`RealTerminal::claim_from_main`]
    /// does not exist in a `cfg(test)` build of this crate — and this test
    /// records that intent so a well-meaning `#[cfg(not(test))]` deletion shows
    /// up as a failure rather than a silently re-armed hazard.
    #[test]
    fn this_crates_tests_cannot_construct_the_permission_enter_stdin_requires() {
        let src = include_str!("tty.rs");
        let claim = src
            .find("fn claim_from_main")
            .expect("RealTerminal must still have exactly one constructor");
        // Everything between the end of the doc comment and the signature: the
        // attribute list, whichever order it happens to be written in.
        let attributes = &src[claim.saturating_sub(120)..claim];
        assert!(
            attributes.contains("#[cfg(not(test))]"),
            "claim_from_main must stay gated out of this crate's test build, \
             or `enter_stdin` becomes reachable from a unit test again; \
             attributes were {attributes:?}"
        );
    }
}
