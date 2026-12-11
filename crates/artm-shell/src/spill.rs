//! The on-disk copy of a turn's output.
//!
//! The budget shows the model a few kilobytes. The rest goes here, and the
//! elision marker names the path — which is the entire retrieval mechanism,
//! because the agent's only tool is bash and the log is a readable file in its
//! own sandbox. `grep -n error $ARTM_OUT/turn.7.txt` needs no new tool, no
//! protocol addition and nothing for the model to learn.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use artm_core::Result;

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
    pub fn create(path: impl Into<PathBuf>, cap: u64) -> Result<Self> {
        let path = path.into();
        let mut opts = File::options();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let file = opts.open(&path)?;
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

    #[test]
    fn an_unwritable_path_is_not_fatal_to_the_turn() {
        // The log is a convenience; the budgeted text is already in hand.
        assert!(SpillLog::create("/nonexistent-dir-artm/turn.1.txt", 1024).is_err());
    }
}
