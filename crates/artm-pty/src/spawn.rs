//! PTY allocation and child spawning.
//!
//! This file contains the project's only substantive `unsafe`: the `pre_exec`
//! closure. Everything else here is safe `rustix`, which on x86-64 and aarch64
//! Linux issues syscalls directly from Rust (`linux_raw` backend) rather than
//! going through libc — so artm links no C at all.
//!
//! `fork` is the one thing `rustix` deliberately does not expose, and
//! hand-rolling `forkpty` would be a mistake. Instead `std::process::Command`
//! does the fork and exec, and `pre_exec` performs the three things that must
//! happen in between.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::{Child, Command, Stdio};

use artm_core::{Error, Result, Size};
use rustix::pty::OpenptFlags;
use rustix::termios::{OptionalActions, Winsize};

use crate::supervisor::PtyConfig;

/// A freshly allocated pseudoterminal pair.
#[derive(Debug)]
pub struct PtyPair {
    /// The side artm reads and writes. Non-blocking, `CLOEXEC`.
    pub controller: OwnedFd,
    /// The side that becomes the child's controlling terminal.
    pub user: OwnedFd,
}

/// Allocate a PTY pair of the given size.
///
/// Uses `TIOCGPTPEER` to obtain the user side directly from the controller rather
/// than reopening the path from `ptsname`. That avoids a genuine race (the path
/// can be replaced between the two calls) and needs no `/dev/pts` lookup. It is
/// Linux 4.13 and later, which is fine for a Linux-only tool.
pub fn open_pty(size: Size) -> Result<PtyPair> {
    let controller = rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .map_err(io_err)?;
    rustix::pty::grantpt(&controller).map_err(io_err)?;
    rustix::pty::unlockpt(&controller).map_err(io_err)?;

    let user = rustix::pty::ioctl_tiocgptpeer(&controller, OpenptFlags::RDWR | OpenptFlags::NOCTTY)
        .map_err(io_err)?;

    set_winsize(controller.as_fd(), size)?;
    set_nonblocking(controller.as_fd())?;

    Ok(PtyPair { controller, user })
}

/// Set the window size, which also sends `SIGWINCH` to the foreground group.
pub fn set_winsize(fd: BorrowedFd<'_>, size: Size) -> Result<()> {
    let ws = Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    rustix::termios::tcsetwinsize(fd, ws).map_err(io_err)
}

pub fn get_winsize(fd: BorrowedFd<'_>) -> Result<Size> {
    let ws = rustix::termios::tcgetwinsize(fd).map_err(io_err)?;
    Ok(Size::new(ws.ws_col, ws.ws_row))
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> Result<()> {
    let flags = rustix::fs::fcntl_getfl(fd).map_err(io_err)?;
    rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK).map_err(io_err)
}

/// Put the PTY into a sane line discipline before the child starts.
///
/// Without this, whether a child sees echo and canonical mode depends on kernel
/// defaults; setting it explicitly is what makes a shell behave the same under
/// artm as under any other terminal.
fn init_termios(fd: BorrowedFd<'_>) -> Result<()> {
    let mut t = rustix::termios::tcgetattr(fd).map_err(io_err)?;
    use rustix::termios::{ControlModes, InputModes, LocalModes, OutputModes};
    t.input_modes |= InputModes::ICRNL | InputModes::IXON | InputModes::BRKINT;
    t.input_modes -= InputModes::INLCR | InputModes::IGNCR | InputModes::ISTRIP;
    t.output_modes |= OutputModes::OPOST | OutputModes::ONLCR;
    t.local_modes |= LocalModes::ICANON
        | LocalModes::ECHO
        | LocalModes::ECHOE
        | LocalModes::ECHOK
        | LocalModes::ISIG
        | LocalModes::IEXTEN;
    t.control_modes |= ControlModes::CREAD;
    rustix::termios::tcsetattr(fd, OptionalActions::Now, &t).map_err(io_err)
}

/// Fork and exec `cfg` with `user` as the child's controlling terminal.
///
/// The child becomes a session leader with its own process group, so signalling
/// the group reaches the agent and everything the agent started.
pub fn spawn_child(cfg: &PtyConfig, user: &OwnedFd) -> Result<Child> {
    let program = cfg.program()?;

    // Three dups: std consumes one Stdio per stream.
    let stdin = user.try_clone().map_err(Error::Io)?;
    let stdout = user.try_clone().map_err(Error::Io)?;
    let stderr = user.try_clone().map_err(Error::Io)?;
    // A fourth for the pre_exec closure, so making the tty controlling does not
    // depend on std's internal ordering of stdio dup2 versus pre_exec.
    let ctty = user.try_clone().map_err(Error::Io)?;

    init_termios(user.as_fd())?;

    let mut cmd = Command::new(program);
    cmd.args(&cfg.argv[1..])
        .current_dir(&cfg.cwd)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));

    if cfg.env_clear {
        cmd.env_clear();
    }
    cmd.env("TERM", &cfg.term);
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    // Children must not think they are talking to the outer multiplexer.
    cmd.env_remove("TMUX");
    cmd.env_remove("TMUX_PANE");
    cmd.env_remove("STY");

    // SAFETY: `pre_exec` runs in the forked child between `fork` and `exec`, so
    // only async-signal-safe work is permitted: no allocation, no locks, no
    // arbitrary Rust. The closure below makes exactly three syscalls.
    //
    // `setsid` detaches from the daemon's session and creates a new process group,
    // which is what makes group signalling and job control work inside the pane.
    // `ioctl_tiocsctty` then adopts the PTY as this session's controlling
    // terminal; it can only succeed after `setsid`, and only on a session leader
    // with no existing controlling terminal.
    //
    // Deliberately absent: a signal-mask reset. `rustix` exposes `sigprocmask`
    // only behind its unstable `runtime` feature, and `artmd` never blocks
    // signals — it uses handlers that write to an eventfd — so the inherited mask
    // is empty. If the daemon ever starts blocking signals, this is the place that
    // must change, and `tests/pty.rs` is where it would be caught.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            rustix::process::setsid()?;
            rustix::process::ioctl_tiocsctty(&ctty)?;
            Ok(())
        });
    }

    cmd.spawn().map_err(Error::Io)
}

fn io_err(e: rustix::io::Errno) -> Error {
    Error::Io(std::io::Error::from(e))
}

/// Translate a `rustix` errno, mapping `EAGAIN` to [`Error::WouldBlock`] so the
/// event loop can treat it as flow control rather than failure.
pub(crate) fn io_err_nonblock(e: rustix::io::Errno) -> Error {
    if e == rustix::io::Errno::AGAIN || e == rustix::io::Errno::WOULDBLOCK {
        Error::WouldBlock
    } else {
        Error::Io(std::io::Error::from(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn open_pty_yields_a_usable_pair_at_the_requested_size() {
        let pair = open_pty(Size::new(100, 40)).expect("openpt should work on Linux");
        let size = get_winsize(pair.controller.as_fd()).unwrap();
        assert_eq!(size, Size::new(100, 40));
        // The user side reports the same geometry.
        assert_eq!(get_winsize(pair.user.as_fd()).unwrap(), Size::new(100, 40));
    }

    #[test]
    fn controller_is_nonblocking_so_reads_do_not_stall_the_loop() {
        let pair = open_pty(Size::new(20, 5)).unwrap();
        let mut f = std::fs::File::from(pair.controller);
        let mut buf = [0u8; 16];
        let err = f.read(&mut buf).expect_err("an idle pty must not block");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn resize_is_visible_from_both_sides() {
        let pair = open_pty(Size::new(80, 24)).unwrap();
        set_winsize(pair.controller.as_fd(), Size::new(132, 50)).unwrap();
        assert_eq!(get_winsize(pair.user.as_fd()).unwrap(), Size::new(132, 50));
    }
}
