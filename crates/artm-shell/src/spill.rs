//! The on-disk copy of a turn's output.
//!
//! The budget shows the model a few kilobytes. The rest goes here, and the
//! elision marker names the path — which is the entire retrieval mechanism,
//! because the agent's only tool is bash and the log is a readable file in its
//! own sandbox. `grep -n error $ARTM_OUT/turn.7.txt` needs no new tool, no
//! protocol addition and nothing for the model to learn.
//!
//! # Writing into a directory the sandbox can write
//!
//! The shell directory is bound read-write into the run's sandbox, because the
//! shell inside writes its control FIFO there and reads its turn scripts from
//! it. So every file the **host** process creates in it is created in a
//! directory an adversary can write, and the names are predictable: `turn.8.txt`
//! is next. A plain `open(O_CREAT|O_TRUNC)` follows a symlink planted at that
//! name, and turn 8's output — which the agent chooses — would land in
//! whatever host file the link names. `create_private` is the one way this
//! crate creates such a file: the entry is unlinked first, then created with
//! `O_CREAT|O_EXCL|O_NOFOLLOW` relative to a directory descriptor, so a link
//! planted in between is a refusal (`EEXIST`) rather than a write through it.
//! `rename_within` is `renameat`, which never follows a link at either name.

use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use artm_core::{Error, Result};
use rustix::fs::{AtFlags, Mode, OFlags};

/// Open `dir` as a directory descriptor, refusing a symlink as its last
/// component.
fn open_dir(dir: &Path) -> Result<OwnedFd> {
    rustix::fs::open(
        dir,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )
    .map_err(|e| io_error(dir, e))
}

fn io_error(path: &Path, e: rustix::io::Errno) -> Error {
    let e = std::io::Error::from(e);
    Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// Split a path into the directory it is in and its final name.
fn split(path: &Path) -> Result<(&Path, &std::ffi::OsStr)> {
    let name = path
        .file_name()
        .ok_or_else(|| Error::Refused(format!("{} names no file to create", path.display())))?;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    Ok((dir, name))
}

/// Create `path` afresh, mode `mode`, without following anything planted there.
///
/// Whatever is at `path` already — a stale file, a symlink an agent planted, a
/// FIFO — is unlinked, not opened. Then the file is created with
/// `O_CREAT|O_EXCL|O_NOFOLLOW` relative to a descriptor for its directory, so
/// the kernel refuses rather than follows anything that appears between the
/// two. A directory at `path` is not removed and fails the create.
pub(crate) fn create_private(path: &Path, mode: u32) -> Result<File> {
    let (dir, name) = split(path)?;
    let dirfd = open_dir(dir)?;
    match rustix::fs::unlinkat(&dirfd, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
        Err(e) => return Err(io_error(path, e)),
    }
    let fd = rustix::fs::openat(
        &dirfd,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(mode),
    )
    .map_err(|e| io_error(path, e))?;
    Ok(File::from(fd))
}

/// Create `path` afresh and write `bytes` to it. See `create_private`.
pub(crate) fn write_private(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut f = create_private(path, mode)?;
    f.write_all(bytes)?;
    Ok(())
}

/// Rename `from` to `to` inside one directory with `renameat`.
///
/// Neither name is followed: a symlink at `to` is replaced, not written
/// through, and a symlink at `from` is moved as a link. Both must be in the
/// same directory, which is the only case this crate has.
pub(crate) fn rename_within(from: &Path, to: &Path) -> Result<()> {
    let (dir, from_name) = split(from)?;
    let (to_dir, to_name) = split(to)?;
    if dir != to_dir {
        return Err(Error::Refused(format!(
            "{} and {} are not in one directory",
            from.display(),
            to.display()
        )));
    }
    let dirfd = open_dir(dir)?;
    rustix::fs::renameat(&dirfd, from_name, &dirfd, to_name).map_err(|e| io_error(to, e))
}

/// A capped append-only log for one turn.
#[derive(Debug)]
pub struct SpillLog {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    cap: u64,
    truncated: bool,
}

impl SpillLog {
    /// Create the log. Mode 0600: a turn's output can contain anything the
    /// command printed, including a token it echoed by accident.
    ///
    /// The log lives in a directory the sandbox can write, under a name it can
    /// predict, so it is created with `create_private`: anything already at
    /// `path` is unlinked rather than opened, and a symlink planted there is
    /// never followed.
    pub fn create(path: impl Into<PathBuf>, cap: u64) -> Result<Self> {
        let path = path.into();
        let file = create_private(&path, 0o600)?;
        Ok(Self { path, file: Some(file), written: 0, cap, truncated: false })
    }

    /// Append clean text. Once the cap is hit the log stops growing and says so,
    /// rather than filling a disk an agent is working on.
    pub fn append(&mut self, bytes: &[u8]) {
        if self.truncated || bytes.is_empty() {
            return;
        }
        let Some(f) = self.file.as_mut() else { return };

        let room = self.cap.saturating_sub(self.written);
        let take = usize::try_from(room).unwrap_or(usize::MAX).min(bytes.len());
        if take > 0 {
            // A failed write must not fail the turn: the log is a convenience,
            // and the budgeted text the model actually reads is already in hand.
            if let Err(e) = f.write_all(&bytes[..take]) {
                tracing::warn!(path = %self.path.display(), error = %e, "spill write failed");
                self.file = None;
                return;
            }
            self.written += take as u64;
        }
        if take < bytes.len() {
            self.truncated = true;
            let _ = f.write_all(b"\n[artm: this log hit its size limit and stops here]\n");
            let _ = f.flush();
        }
    }

    pub fn flush(&mut self) {
        if let Some(f) = self.file.as_mut() {
            let _ = f.flush();
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.truncated
    }

    #[must_use]
    pub const fn written(&self) -> u64 {
        self.written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("artm-spill-{tag}-{}-{n}", std::process::id()))
    }

    #[test]
    fn output_lands_in_the_log() {
        let p = tmp("basic");
        let mut l = SpillLog::create(&p, 1 << 20).expect("create");
        l.append(b"line one\n");
        l.append(b"line two\n");
        l.flush();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "line one\nline two\n");
        assert!(!l.truncated());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn the_log_stops_at_its_cap_and_says_so() {
        // An agent filling a disk is a worse failure than an incomplete log.
        let p = tmp("cap");
        let mut l = SpillLog::create(&p, 64).expect("create");
        for _ in 0..100 {
            l.append(&[b'x'; 32]);
        }
        l.flush();
        assert!(l.truncated());
        assert_eq!(l.written(), 64, "not one byte past the cap");
        let s = std::fs::read_to_string(&p).unwrap();
        assert!(s.contains("size limit"), "the truncation is never silent: {s:?}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn the_log_is_not_world_readable() {
        // A turn's output can contain anything the command printed, including a
        // token it echoed by accident.
        let p = tmp("mode");
        let l = SpillLog::create(&p, 1024).expect("create");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(l.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "mode was {:o}", mode & 0o777);
        }
        let _ = std::fs::remove_file(&p);
    }

    /// C4 (review 2026-12-26): one turn plants `turn.8.txt -> ~/.ssh/authorized_keys`
    /// and turn 8's output must not land in that file.
    #[test]
    fn a_symlink_planted_at_the_log_path_is_replaced_not_followed() {
        let dir = tmp("planted");
        std::fs::create_dir_all(&dir).expect("dir");
        let victim = dir.join("victim");
        std::fs::write(&victim, b"precious\n").expect("victim");
        let log_path = dir.join("turn.8.txt");
        std::os::unix::fs::symlink(&victim, &log_path).expect("plant");

        let mut l = SpillLog::create(&log_path, 1 << 20).expect("create");
        l.append(b"attacker-chosen output\n");
        l.flush();

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious\n", "followed the link");
        let meta = std::fs::symlink_metadata(&log_path).expect("log");
        assert!(meta.file_type().is_file(), "the link must be replaced by a regular file");
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "attacker-chosen output\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rename_onto_a_planted_symlink_replaces_the_link() {
        let dir = tmp("rename");
        std::fs::create_dir_all(&dir).expect("dir");
        let victim = dir.join("victim");
        std::fs::write(&victim, b"precious").expect("victim");
        let to = dir.join("turn.3.sh");
        std::os::unix::fs::symlink(&victim, &to).expect("plant");
        let from = dir.join("turn.3.sh.tmp");
        std::os::unix::fs::symlink(&victim, &from).expect("plant tmp");

        write_private(&from, b"echo hi\n", 0o600).expect("write");
        rename_within(&from, &to).expect("rename");

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        assert!(std::fs::symlink_metadata(&to).unwrap().file_type().is_file());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "echo hi\n");
        assert!(!from.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_symlinked_directory_is_refused_as_the_place_to_create_in() {
        let dir = tmp("dirlink");
        std::fs::create_dir_all(&dir).expect("dir");
        let link = tmp("dirlink-link");
        std::os::unix::fs::symlink(&dir, &link).expect("plant");
        assert!(create_private(&link.join("turn.1.txt"), 0o600).is_err());
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unwritable_path_is_not_fatal_to_the_turn() {
        // The log is a convenience; the budgeted text is already in hand.
        assert!(SpillLog::create("/nonexistent-dir-artm/turn.1.txt", 1024).is_err());
    }
}
