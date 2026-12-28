//! Connection setup and the socket path.
//!
//! The major protocol version is part of the socket path. That is deliberate:
//! because postcard cannot skip unknown variants, a mismatched client must be
//! stopped before it sends a byte, and failing at `connect` with "no such file"
//! is far easier to diagnose than a decode error ten frames in.

use std::path::{Path, PathBuf};

use artm_core::{ClientId, Result};

use crate::frame::Codec;
use crate::msg::{ClientMsg, DaemonMsg, Features, HelloError, MAGIC, PROTO_MAJOR, PROTO_MINOR};

/// The default session name when the user names none.
pub const DEFAULT_SESSION: &str = "default";

/// The environment variable the daemon exports into every pane, naming the
/// session that pane belongs to.
///
/// It lives here, beside the socket path, rather than in either binary, because
/// it is a contract between them in the same way the path is: `artmd` is the
/// only writer and the client is the only reader, and a client that read a
/// different name than the daemon wrote would silently stop being able to tell
/// that it is running inside artm. That check is what makes `artm` inside a
/// pane a sentence rather than two clients fighting over one session's
/// geometry — see `crates/artm/SPEC.md`, "Nesting".
pub const SESSION_ENV: &str = "ARTM_SESSION";

/// The environment variable the daemon exports into every pane, naming the
/// pane itself — and the one a harness reports its state through.
///
/// Its value is opaque to everything but this module: the daemon mints it with
/// [`agent_token`] and reads it back with [`parse_agent_token`], and a harness
/// passes it along without looking inside. That is not ceremony, it is the
/// bug this exists to make impossible: a [`PaneId`](artm_core::PaneId) comes
/// from a *per-session* slot map, so the first pane of every session shares an
/// id, and a report arrives from a short-lived client that is attached to
/// nothing and so cannot have its pane resolved the way an attached client's
/// is. The token names the session and the pane together.
pub const AGENT_ENV: &str = "ARTM_AGENT";

/// The environment variable the daemon exports into a harness it spawns,
/// naming the run directory that run is to write in.
///
/// **This is what joins a daemon's run id to the transcript on disk.** An agent
/// started by hand names its directory after its pid, which nothing else knows,
/// so a run the daemon lost could be carried on only by somebody who went
/// looking for it. A directory the daemon chose is one it can hand back: a
/// harness that finds a transcript already in it carries that conversation on
/// rather than starting a new one — which is how `R` on a lost run resumes it.
/// A harness that writes no transcript ignores it.
pub const RUN_DIR_ENV: &str = "ARTM_RUN_DIR";

/// Mint the value of [`AGENT_ENV`] for one pane.
///
/// Hex, dotted, and deliberately not a format anybody is invited to build by
/// hand: the two numbers are the packed ids, which carry a generation, so a
/// token for a pane that has since been closed and its slot reused does not
/// resolve to the new one.
#[must_use]
pub fn agent_token(session: artm_core::SessionId, pane: artm_core::PaneId) -> String {
    format!("{:x}.{:x}", session.raw(), pane.raw())
}

/// Read a token back, or `None` if it is not one this daemon minted.
///
/// Every failure is the same answer — the caller says "no such agent" and
/// names the token — because a malformed token and a token from another
/// daemon's session are the same thing from here: not something to resolve.
#[must_use]
pub fn parse_agent_token(token: &str) -> Option<(artm_core::SessionId, artm_core::PaneId)> {
    let (session, pane) = token.split_once('.')?;
    let session = u64::from_str_radix(session, 16).ok()?;
    let pane = u64::from_str_radix(pane, 16).ok()?;
    Some((artm_core::SessionId::from_raw(session)?, artm_core::PaneId::from_raw(pane)?))
}

/// Where the daemon listens.
///
/// The directory is expected to be mode 0700 and owned by the user; the daemon
/// also checks `SO_PEERCRED` on every accept rather than relying on filesystem
/// permissions alone. Abstract sockets are deliberately not used, precisely
/// because they have no filesystem permissions at all.
#[must_use]
pub fn socket_path(runtime_dir: &Path, name: &str) -> PathBuf {
    runtime_dir.join("artm").join(PROTO_MAJOR.to_string()).join(format!("{name}.sock"))
}

/// The directory that holds the socket, which must exist and be 0700.
#[must_use]
pub fn socket_dir(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("artm").join(PROTO_MAJOR.to_string())
}

/// The lock file guarding single-instance startup.
///
/// A separate file rather than the socket itself, because `flock` on a unix
/// socket does not survive the bind/unlink dance needed to clean up a stale one.
#[must_use]
pub fn lock_path(runtime_dir: &Path, name: &str) -> PathBuf {
    socket_dir(runtime_dir).join(format!("{name}.lock"))
}

/// What both peers agreed to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    pub features: Features,
    pub codec: Codec,
    pub proto_minor: u16,
}

impl Negotiated {
    /// Whether a message may be sent on this connection.
    #[must_use]
    pub fn allows<F: Into<Option<Features>>>(&self, required: F) -> bool {
        match required.into() {
            None => true,
            Some(f) => self.features.contains(f),
        }
    }
}

/// The client's opening message.
#[must_use]
pub fn hello(codec: Codec, features: Features, version: &str) -> ClientMsg {
    ClientMsg::Hello {
        magic: MAGIC,
        proto_major: PROTO_MAJOR,
        proto_minor: PROTO_MINOR,
        codec,
        client_version: version.to_owned(),
        features,
    }
}

/// Validate a client's `Hello` and compute what was agreed.
///
/// `authorized` is the result of the daemon's `SO_PEERCRED` check, passed in
/// rather than performed here so this stays a pure function and can be tested
/// without a socket.
pub fn accept(
    msg: &ClientMsg,
    daemon_features: Features,
    authorized: bool,
    shutting_down: bool,
) -> std::result::Result<Negotiated, HelloError> {
    let ClientMsg::Hello { magic, proto_major, proto_minor, codec, features, .. } = msg else {
        return Err(HelloError::BadMagic);
    };
    if *magic != MAGIC {
        return Err(HelloError::BadMagic);
    }
    if !authorized {
        return Err(HelloError::Unauthorized);
    }
    if shutting_down {
        return Err(HelloError::ServerShuttingDown);
    }
    if *proto_major != PROTO_MAJOR {
        return Err(HelloError::MajorMismatch { daemon: PROTO_MAJOR, client: *proto_major });
    }
    if *codec == Codec::Json && !daemon_features.contains(Features::JSON_CODEC) {
        return Err(HelloError::UnsupportedCodec { codec: *codec });
    }
    Ok(Negotiated {
        features: daemon_features & *features,
        codec: *codec,
        proto_minor: (*proto_minor).min(PROTO_MINOR),
    })
}

/// The daemon's reply to a successful handshake.
#[must_use]
pub fn hello_ok(n: &Negotiated, version: &str, client_id: ClientId) -> DaemonMsg {
    DaemonMsg::HelloOk {
        proto_major: PROTO_MAJOR,
        proto_minor: n.proto_minor,
        features: n.features,
        daemon_version: version.to_owned(),
        client_id,
    }
}

/// Read the daemon's reply, turning a refusal into an error.
///
/// `offered` is what this client put in its `Hello`. The agreed features are
/// the daemon's answer *intersected with* that offer, and the minor is capped
/// at this build's: a daemon that claims a capability the client never
/// advertised — a bug, or a peer that is not the daemon it says it is — must
/// not switch on a code path the client did not ask for.
pub fn finish(reply: &DaemonMsg, codec: Codec, offered: Features) -> Result<Negotiated> {
    match reply {
        DaemonMsg::HelloOk { proto_minor, features, .. } => Ok(Negotiated {
            features: *features & offered,
            codec,
            proto_minor: (*proto_minor).min(PROTO_MINOR),
        }),
        DaemonMsg::HelloErr { reason } => Err(artm_core::Error::protocol(match reason {
            HelloError::BadMagic => {
                "the daemon did not recognise this as an artm client".to_owned()
            }
            HelloError::MajorMismatch { daemon, client } => format!(
                "protocol mismatch: daemon speaks v{daemon}, this client speaks v{client}. \
                 Restart the daemon with `artm kill-server`."
            ),
            HelloError::UnsupportedCodec { codec } => {
                format!("the daemon does not accept the {codec:?} codec")
            }
            HelloError::Unauthorized => "this socket belongs to another user".to_owned(),
            HelloError::ServerShuttingDown => "the daemon is shutting down".to_owned(),
        })),
        other => {
            Err(artm_core::Error::protocol(format!("expected a handshake reply, got {other:?}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn client_hello(codec: Codec, features: Features) -> ClientMsg {
        hello(codec, features, "test")
    }

    /// The property the token exists for: a pane is named unambiguously, even
    /// though a `PaneId` on its own is not unique across sessions.
    #[test]
    fn an_agent_token_round_trips_and_carries_its_session() {
        let session = artm_core::SessionId::from_parts(2, 1);
        let pane = artm_core::PaneId::from_parts(0, 1);
        let token = agent_token(session, pane);
        assert_eq!(parse_agent_token(&token), Some((session, pane)));

        // The first pane of two different sessions shares a `PaneId`, which is
        // exactly why the token names both.
        let other = artm_core::SessionId::from_parts(3, 1);
        assert_ne!(agent_token(other, pane), token);
    }

    /// A token this daemon did not mint is not something to resolve, and every
    /// way of being wrong gets the same answer.
    #[test]
    fn a_token_that_is_not_one_resolves_to_nothing() {
        for bad in ["", ".", "1", "1.", ".1", "zz.1", "1.zz", "0.1", "1.0", "1.1.1"] {
            assert_eq!(parse_agent_token(bad), None, "{bad:?} must not resolve");
        }
    }

    /// A pane's slot is reused once it is closed, and a stale token must not
    /// land on whatever took its place.
    #[test]
    fn a_token_for_a_closed_pane_does_not_resolve_to_its_successor() {
        let session = artm_core::SessionId::from_parts(1, 1);
        let old = artm_core::PaneId::from_parts(4, 1);
        let new = artm_core::PaneId::from_parts(4, 2);
        assert_eq!(parse_agent_token(&agent_token(session, old)), Some((session, old)));
        assert_ne!(parse_agent_token(&agent_token(session, old)), Some((session, new)));
    }

    /// The property that makes an incompatible client fail early and legibly.
    #[test]
    fn socket_path_contains_the_major_version() {
        let p = socket_path(Path::new("/run/user/1000"), "default");
        assert_eq!(p, Path::new("/run/user/1000/artm/0/default.sock"));
        assert!(
            p.to_string_lossy().contains(&format!("/{PROTO_MAJOR}/")),
            "an incompatible client must not even find the socket"
        );
        assert_eq!(lock_path(Path::new("/run/user/1000"), "default").extension().unwrap(), "lock");
    }

    #[test]
    fn a_good_handshake_yields_the_intersection() {
        let n = accept(
            &client_hello(Codec::Postcard, Features::client_default()),
            Features::daemon_default(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(n.features, Features::client_default() & Features::daemon_default());
        assert_eq!(n.codec, Codec::Postcard);
    }

    #[test]
    fn unauthorized_peers_are_refused_before_anything_else_is_checked() {
        let err = accept(
            &client_hello(Codec::Postcard, Features::all()),
            Features::daemon_default(),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err, HelloError::Unauthorized);
    }

    #[test]
    fn a_bad_magic_is_refused() {
        let bad = ClientMsg::Hello {
            magic: *b"XXXX",
            proto_major: PROTO_MAJOR,
            proto_minor: PROTO_MINOR,
            codec: Codec::Postcard,
            client_version: "x".into(),
            features: Features::empty(),
        };
        assert_eq!(
            accept(&bad, Features::daemon_default(), true, false).unwrap_err(),
            HelloError::BadMagic
        );
    }

    #[test]
    fn a_non_hello_first_message_is_refused() {
        assert_eq!(
            accept(&ClientMsg::ListSessions, Features::daemon_default(), true, false).unwrap_err(),
            HelloError::BadMagic
        );
    }

    #[test]
    fn a_major_mismatch_is_refused_even_though_the_path_should_prevent_it() {
        let m = ClientMsg::Hello {
            magic: MAGIC,
            proto_major: PROTO_MAJOR + 7,
            proto_minor: 0,
            codec: Codec::Postcard,
            client_version: "x".into(),
            features: Features::empty(),
        };
        assert!(matches!(
            accept(&m, Features::daemon_default(), true, false).unwrap_err(),
            HelloError::MajorMismatch { .. }
        ));
    }

    #[test]
    fn a_minor_version_ahead_of_ours_is_clamped_not_refused() {
        let m = ClientMsg::Hello {
            magic: MAGIC,
            proto_major: PROTO_MAJOR,
            proto_minor: PROTO_MINOR + 5,
            codec: Codec::Postcard,
            client_version: "x".into(),
            features: Features::client_default(),
        };
        let n = accept(&m, Features::daemon_default(), true, false).unwrap();
        assert_eq!(n.proto_minor, PROTO_MINOR, "minor versions are additive, so clamp");
    }

    #[test]
    fn a_codec_the_daemon_lacks_is_refused() {
        let err = accept(
            &client_hello(Codec::Json, Features::all()),
            Features::daemon_default() & !Features::JSON_CODEC,
            true,
            false,
        )
        .unwrap_err();
        assert_eq!(err, HelloError::UnsupportedCodec { codec: Codec::Json });
    }

    #[test]
    fn a_shutting_down_daemon_refuses_new_clients() {
        assert_eq!(
            accept(&client_hello(Codec::Postcard, Features::all()), Features::all(), true, true)
                .unwrap_err(),
            HelloError::ServerShuttingDown
        );
    }

    #[test]
    fn negotiated_gating_matches_the_message_requirements() {
        let n = Negotiated {
            features: Features::EVENTS,
            codec: Codec::Postcard,
            proto_minor: PROTO_MINOR,
        };
        assert!(n.allows(Features::EVENTS));
        assert!(!n.allows(Features::PASSTHROUGH));
        assert!(n.allows(None), "an ungated message is always allowed");
    }

    #[test]
    fn finish_turns_a_refusal_into_an_actionable_message() {
        let reply =
            DaemonMsg::HelloErr { reason: HelloError::MajorMismatch { daemon: 1, client: 0 } };
        let err = finish(&reply, Codec::Postcard, Features::all()).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("protocol mismatch"), "{text}");
        assert!(text.contains("kill-server"), "the error should say what to do: {text}");
    }

    #[test]
    fn finish_accepts_a_successful_reply() {
        let n = Negotiated {
            features: Features::EVENTS,
            codec: Codec::Postcard,
            proto_minor: PROTO_MINOR,
        };
        let ok = hello_ok(&n, "0.0.1", ClientId::from_parts(0, 1));
        assert_eq!(finish(&ok, Codec::Postcard, Features::EVENTS).unwrap(), n);
    }

    /// A daemon that agrees to more than was offered is clamped to the offer,
    /// and a minor newer than this build is clamped to this build's.
    #[test]
    fn finish_keeps_only_the_features_the_client_offered() {
        let n = Negotiated {
            features: Features::EVENTS | Features::PASSTHROUGH,
            codec: Codec::Postcard,
            proto_minor: PROTO_MINOR + 1,
        };
        let ok = hello_ok(&n, "0.0.1", ClientId::from_parts(0, 1));
        let got = finish(&ok, Codec::Postcard, Features::EVENTS).unwrap();
        assert_eq!(got.features, Features::EVENTS);
        assert!(!got.allows(Features::PASSTHROUGH));
        assert_eq!(got.proto_minor, PROTO_MINOR);
    }
}
