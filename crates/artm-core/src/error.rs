//! The one error type crossing crate boundaries inside artm.

use std::fmt;

/// Errors that artm's own layers produce.
///
/// Deliberately small. Richer context belongs in `tracing` spans rather than in
/// nested error enums nobody matches on.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    /// The wire protocol was violated: bad framing, an unknown message tag, or a
    /// decode failure. See `artm-proto` and its `SPEC.md`.
    #[error("protocol: {0}")]
    Protocol(String),

    #[error("not found: {0}")]
    NotFound(String),

    /// The operation would block. Callers on the daemon's loop thread treat this
    /// as "re-arm and move on", never as an error worth logging.
    #[error("would block")]
    WouldBlock,

    /// A bounded buffer is full. Output paths respond by dropping and resyncing;
    /// input paths respond by failing loudly, because dropped keystrokes are worse
    /// than a visible error.
    #[error("capacity exceeded: {0}")]
    Capacity(String),

    #[error("unsupported: {0}")]
    Unsupported(String),

    #[error("invalid configuration: {0}")]
    Config(String),

    /// A destructive operation was refused by a safety rule. The string names the
    /// rule, so the user learns which invariant stopped them.
    #[error("refused: {0}")]
    Refused(String),

    /// A program artm shelled out to failed. artm drives `git` (ADR-0006) and
    /// `bwrap` as subprocesses by design, so their failures are first-class:
    /// folding them into `Io` would throw away the stderr that says what broke.
    #[error("{program} failed ({status}): {stderr}")]
    Subprocess { program: String, status: String, stderr: String },
}

impl Error {
    /// True when this came from `EAGAIN`/`EWOULDBLOCK` in any guise.
    #[must_use]
    pub fn is_would_block(&self) -> bool {
        match self {
            Self::WouldBlock => true,
            Self::Io(e) => e.kind() == std::io::ErrorKind::WouldBlock,
            _ => false,
        }
    }

    pub fn protocol(msg: impl fmt::Display) -> Self {
        Self::Protocol(msg.to_string())
    }

    pub fn refused(msg: impl fmt::Display) -> Self {
        Self::Refused(msg.to_string())
    }

    pub fn config(msg: impl fmt::Display) -> Self {
        Self::Config(msg.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn would_block_is_recognised_through_io() {
        let e = Error::Io(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        assert!(e.is_would_block());
        assert!(Error::WouldBlock.is_would_block());
        assert!(!Error::NotFound("x".into()).is_would_block());
    }
}
