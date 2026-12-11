//! Single-instance startup: the lock, the stale socket, and the directory.
//!
//! `artm-proto` specifies both paths and why they are two files: `flock` on a
//! unix socket does not survive the bind/unlink dance needed to clean up a
//! stale one, so the lock is a file of its own beside the socket.
//!
//! The ordering here is the part that matters, and it is the ordering a stale
//! socket forces. A daemon that crashed leaves its socket behind, and a socket
//! file that nothing is listening on is indistinguishable from a live one until
//! you try to connect. So: take the lock first, and only then decide what the
//! socket file means. Holding the lock *is* the proof that nobody is serving
//! it, which makes the unlink safe — without the lock, unlinking a socket is
//! how two daemons end up each believing they own one.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use artm_core::{Error, Result};

/// A held single-instance lock, and the socket path it guards.
///
/// The lock is released when this is dropped, which is also when the socket is
/// removed: a socket file outliving the process that served it is the stale
/// state this type exists to avoid creating.
#[derive(Debug)]
pub struct SingleInstance {
    _lock: OwnedFd,
    socket: PathBuf,
    lock_path: PathBuf,
}

impl SingleInstance {
    /// Take the lock for one session name under one runtime directory.
    ///
    /// The socket directory is created 0700 if it is missing. Mode is set
    /// explicitly rather than left to the umask, because a permissive umask
    /// would make the socket reachable by other users — and the daemon's
    /// `SO_PEERCRED` check is a second line of defence, not the first.
    pub fn acquire(runtime_dir: &Path, name: &str) -> Result<Self> {
        let dir = artm_proto::socket_dir(runtime_dir);
        std::fs::create_dir_all(&dir)?;
        set_private(&dir)?;

        let lock_path = artm_proto::lock_path(runtime_dir, name);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        let lock: OwnedFd = file.into();
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
            |e| {
                if e == rustix::io::Errno::WOULDBLOCK {
                    Error::Refused(format!(
                        "another artmd already holds {}; `artm kill-server` stops it",
                        lock_path.display()
                    ))
                } else {
                    Error::Io(std::io::Error::from(e))
                }
            },
        )?;

        // The lock is held, so any socket still on disk is from a daemon that
        // is gone. Now, and only now, it can be removed.
        let socket = artm_proto::socket_path(runtime_dir, name);
        match std::fs::remove_file(&socket) {
            Ok(()) => tracing::info!(path = %socket.display(), "removed a stale socket"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::Io(e)),
        }
        Ok(Self { _lock: lock, socket, lock_path })
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    #[must_use]
    pub fn lock_file_path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.socket)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.socket.display(), error = %e, "the socket was left behind");
        }
    }
}

/// 0700, for a directory that holds a socket with no other protection.
fn set_private(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let perms = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(dir, perms)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p =
            std::env::temp_dir().join(format!("artmd-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).expect("scratch");
        p
    }

    #[test]
    fn the_socket_directory_is_created_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("lock-perms");
        let held = SingleInstance::acquire(&dir, "s").expect("the first daemon takes the lock");
        let mode = std::fs::metadata(artm_proto::socket_dir(&dir))
            .expect("the directory exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "a socket with no filesystem protection is not protected");
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_daemon_is_refused_rather_than_racing_for_the_socket() {
        let dir = scratch("lock-twice");
        let first = SingleInstance::acquire(&dir, "s").expect("the first takes it");
        let err = SingleInstance::acquire(&dir, "s").expect_err("the second is refused");
        assert!(matches!(err, Error::Refused(_)), "{err:?}");
        assert!(err.to_string().contains("kill-server"), "{err}");
        drop(first);
        // And once the first is gone, the lock is free again.
        let third = SingleInstance::acquire(&dir, "s").expect("the lock was released");
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The ordering this module exists for: a socket file left by a dead daemon
    /// must not stop the next one, and must not be removed by anybody who does
    /// not hold the lock.
    #[test]
    fn a_stale_socket_is_removed_only_once_the_lock_is_held() {
        let dir = scratch("lock-stale");
        let socket = artm_proto::socket_path(&dir, "s");
        std::fs::create_dir_all(socket.parent().expect("a parent")).expect("dirs");
        std::fs::write(&socket, b"stale").expect("a leftover socket file");

        let held = SingleInstance::acquire(&dir, "s").expect("a stale socket is not an obstacle");
        assert!(!socket.exists(), "the stale socket was removed");
        assert_eq!(held.socket_path(), socket.as_path());

        // A second attempt is refused *before* it can touch the socket, which
        // is what keeps two daemons from each unlinking the other's.
        std::fs::write(&socket, b"live").expect("write");
        assert!(SingleInstance::acquire(&dir, "s").is_err());
        assert!(socket.exists(), "a refused daemon removes nothing");

        drop(held);
        assert!(!socket.exists(), "the socket goes with the daemon that served it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_session_names_are_two_locks() {
        let dir = scratch("lock-names");
        let a = SingleInstance::acquire(&dir, "one").expect("one");
        let b = SingleInstance::acquire(&dir, "two").expect("two is a different socket");
        assert_ne!(a.socket_path(), b.socket_path());
        drop((a, b));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
