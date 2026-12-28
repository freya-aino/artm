//! The client half of the protocol.
//!
//! The handshake is split into two calls — [`Client::offer`] and
//! [`Client::settle`] — and the split is not an accident of testing. A client
//! writes `Hello` and then has nothing to do until a reply arrives, and the
//! reply may be a refusal that must be turned into a sentence a user can act
//! on. Fusing the two into one blocking `handshake()` would make the refusal
//! paths reachable only through a peer that is already connected, which is
//! exactly the thing this crate does not have.
//!
//! Feature gating is enforced **before** a message goes out. artm-proto's
//! `Features` exists because postcard cannot skip an unknown variant: a peer
//! that receives a message it did not advertise support for does not ignore it,
//! it mis-decodes the rest of the stream. So [`Client::request`] refuses to
//! send a message whose
//! [`required_feature`](artm_proto::ClientMsg::required_feature) was not
//! negotiated, and the error names the bit. Discovering that from a decode
//! failure at the far end would be a protocol error attributed to the wrong
//! peer.

use artm_core::{Error, Result, Size};
use artm_proto::{
    AnyCodec, ClientCaps, ClientMsg, Codec, DaemonMsg, Features, Negotiated, Subscription,
};

use crate::transport::{Connection, Duplex};

/// A handshake in progress: what was offered, awaiting a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handshake {
    pub offered: Features,
    pub codec: Codec,
}

/// A connected client.
#[derive(Debug)]
pub struct Client<D: Duplex> {
    conn: Connection<D>,
    pending: Option<Handshake>,
    negotiated: Option<Negotiated>,
    client_id: Option<artm_core::ClientId>,
    daemon_version: Option<String>,
}

impl<D: Duplex> Client<D> {
    /// Wrap a channel. Nothing has been sent yet.
    pub fn new(duplex: D, codec: AnyCodec) -> Self {
        Self {
            conn: Connection::new(duplex, codec),
            pending: None,
            negotiated: None,
            client_id: None,
            daemon_version: None,
        }
    }

    /// What the daemon said it was in its `HelloOk`, `0.1.3+<id>`, once the
    /// handshake has settled. Held against this client's own build by
    /// [`crate::build::compare`].
    #[must_use]
    pub fn daemon_version(&self) -> Option<&str> {
        self.daemon_version.as_deref()
    }

    #[must_use]
    pub const fn negotiated(&self) -> Option<&Negotiated> {
        self.negotiated.as_ref()
    }

    #[must_use]
    pub const fn client_id(&self) -> Option<artm_core::ClientId> {
        self.client_id
    }

    #[must_use]
    pub const fn connection(&self) -> &Connection<D> {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection<D> {
        &mut self.conn
    }

    /// Send `Hello`, offering `features`.
    ///
    /// What is offered is what *this build* supports, not what the terminal
    /// turned out to be capable of: terminal capabilities travel separately in
    /// [`ClientCaps`], because artm is routinely run inside ssh inside another
    /// multiplexer and the two are genuinely different questions.
    pub fn offer(&mut self, features: Features) -> Result<Handshake> {
        let codec = self.conn.codec_id();
        let msg = artm_proto::handshake::hello(codec, features, crate::CLIENT_VERSION);
        self.conn.send_request(&msg)?;
        let h = Handshake { offered: features, codec };
        self.pending = Some(h);
        Ok(h)
    }

    /// Read the reply and adopt what was agreed.
    ///
    /// A refusal comes back as the sentence artm-proto wrote for it, which
    /// already says what to do — "restart the daemon with `artm kill-server`"
    /// for a major mismatch, for instance. This does not paraphrase it: a
    /// client that rewrites the protocol's own diagnostics is a client whose
    /// error messages drift away from the code that produces them.
    pub fn settle(&mut self) -> Result<Negotiated> {
        let pending = self.pending.ok_or_else(|| {
            Error::protocol("settle() was called before a Hello was offered".to_owned())
        })?;
        let reply = self.conn.recv_reply()?;
        let negotiated = artm_proto::handshake::finish(&reply, pending.codec, pending.offered)?;
        if let DaemonMsg::HelloOk { client_id, features, daemon_version, .. } = reply {
            self.client_id = Some(client_id);
            self.daemon_version = Some(daemon_version);
            // `finish` already clamps to the offer; this client goes further
            // and refuses a daemon whose arithmetic is wrong.
            if !pending.offered.contains(features) {
                return Err(Error::protocol(format!(
                    "the daemon agreed to {features:?}, which is more than this client offered \
                     ({:?})",
                    pending.offered
                )));
            }
        }
        self.negotiated = Some(negotiated);
        self.pending = None;
        Ok(negotiated)
    }

    /// Both halves, for a caller that has nothing to do in between.
    pub fn handshake(&mut self, features: Features) -> Result<Negotiated> {
        self.offer(features)?;
        self.settle()
    }

    /// Send a request, refusing one the handshake did not license.
    pub fn request(&mut self, msg: &ClientMsg) -> Result<()> {
        let n = self.negotiated.ok_or_else(|| {
            Error::protocol("a request was sent before the handshake completed".to_owned())
        })?;
        if let Some(required) = msg.required_feature()
            && !n.allows(required)
        {
            return Err(Error::protocol(format!(
                "this connection did not negotiate {required:?}, so {} cannot be sent; \
                 the daemon would mis-decode it rather than ignore it",
                variant_name(msg)
            )));
        }
        self.conn.send_request(msg)
    }

    /// Send a request and wait for one reply.
    ///
    /// A `DaemonMsg::Error` comes back as an [`Error`] carrying the daemon's
    /// own text and its machine-readable code, because a script reads the code
    /// and a human reads the text and neither should have to parse the other.
    pub fn exchange(&mut self, msg: &ClientMsg) -> Result<DaemonMsg> {
        self.request(msg)?;
        let reply = self.conn.recv_reply()?;
        match reply {
            DaemonMsg::Error { code, text } => Err(daemon_error(code, &text)),
            other => Ok(other),
        }
    }

    /// Drain every message already received, without reading the channel.
    pub fn drain(&mut self) -> Result<Vec<DaemonMsg>> {
        let mut out = Vec::new();
        while let Some(m) = self.conn.next_reply()? {
            out.push(m);
        }
        Ok(out)
    }

    /// Read the channel once, then drain.
    ///
    /// The shape an attach loop wants: one `read`, then everything that became
    /// complete because of it, so a 60 Hz delta stream costs one syscall per
    /// tick rather than one per frame.
    pub fn pump(&mut self) -> Result<Vec<DaemonMsg>> {
        match self.conn.fill() {
            Ok(_) => {}
            Err(e) if e.is_would_block() => {}
            Err(e) => return Err(e),
        }
        self.drain()
    }

    /// Ask to attach, which is what starts the delta stream.
    pub fn attach(
        &mut self,
        session: Option<artm_core::SessionId>,
        caps: ClientCaps,
        passthrough: bool,
    ) -> Result<DaemonMsg> {
        self.exchange(&ClientMsg::Attach { session, caps, passthrough })
    }

    pub fn subscribe(&mut self, sub: Subscription) -> Result<()> {
        self.request(&ClientMsg::Subscribe(sub))
    }

    /// Tell the daemon the terminal changed size.
    ///
    /// The daemon's answer is authoritative: it replies with snapshots at the
    /// geometry *it* chose, and the client applies those rather than assuming
    /// its own arithmetic won. A client that assumes is a client that draws one
    /// frame at the wrong size on every resize.
    pub fn resize(&mut self, size: Size) -> Result<()> {
        self.request(&ClientMsg::Resize { size })
    }
}

/// What the daemon's error code means for a caller.
fn daemon_error(code: artm_proto::ErrorCode, text: &str) -> Error {
    use artm_proto::ErrorCode as C;
    match code {
        C::NotFound => Error::NotFound(text.to_owned()),
        C::Refused => Error::refused(text),
        C::InvalidRequest | C::FeatureNotNegotiated => Error::protocol(text),
        C::AlreadyExists | C::Internal | C::Busy => {
            Error::Unsupported(format!("the daemon refused: {text} ({code:?})"))
        }
    }
}

/// A message's name, for an error that has to say which message was refused.
///
/// Spelled out rather than derived, because `{msg:?}` on an `Input` would put
/// the user's keystrokes in a log line.
fn variant_name(msg: &ClientMsg) -> &'static str {
    match msg {
        ClientMsg::Hello { .. } => "Hello",
        ClientMsg::Ping { .. } => "Ping",
        ClientMsg::ListSessions => "ListSessions",
        ClientMsg::CreateSession { .. } => "CreateSession",
        ClientMsg::Attach { .. } => "Attach",
        ClientMsg::Detach => "Detach",
        ClientMsg::KillSession { .. } => "KillSession",
        ClientMsg::KillServer => "KillServer",
        ClientMsg::Input { .. } => "Input",
        ClientMsg::Resize { .. } => "Resize",
        ClientMsg::SetLayout { .. } => "SetLayout",
        ClientMsg::Scroll { .. } => "Scroll",
        ClientMsg::RequestSnapshot { .. } => "RequestSnapshot",
        ClientMsg::Subscribe(_) => "Subscribe",
        ClientMsg::Unsubscribe => "Unsubscribe",
        ClientMsg::SpawnRun { .. } => "SpawnRun",
        ClientMsg::RunControl { .. } => "RunControl",
        ClientMsg::CheckProvider { .. } => "CheckProvider",
        ClientMsg::Wait { .. } => "Wait",
        ClientMsg::ListSessionPaths => "ListSessionPaths",
        ClientMsg::ReportAgentState { .. } => "ReportAgentState",
        ClientMsg::ListAgents => "ListAgents",
        ClientMsg::SpawnHarness { .. } => "SpawnHarness",
        ClientMsg::SpawnHarnessTask { .. } => "SpawnHarnessTask",
        ClientMsg::SpawnWith { .. } => "SpawnWith",
        ClientMsg::ListWorktrees => "ListWorktrees",
        ClientMsg::ListWorktreeChanges => "ListWorktreeChanges",
        ClientMsg::RemoveWorktree { .. } => "RemoveWorktree",
        ClientMsg::CheckedAgentReport { .. } => "CheckedAgentReport",
        ClientMsg::ListAgentNotes => "ListAgentNotes",
        ClientMsg::ReportAgentTokens { .. } => "ReportAgentTokens",
        ClientMsg::ListAgentTokens => "ListAgentTokens",
    }
}

/// This terminal's real capabilities, as the daemon needs to hear them.
///
/// Built from a [`TermCaps`](artm_term::TermCaps) the caller established, never
/// from `$TERM` here: the one place that is allowed to guess is
/// `TermCaps::from_env`, and it is documented as a starting point that a real
/// client confirms by querying.
#[must_use]
pub fn caps_from(size: Size, caps: artm_term::TermCaps) -> ClientCaps {
    ClientCaps {
        size,
        truecolor: caps.truecolor,
        sync_output: caps.sync_output,
        kitty_kbd: caps.kitty_kbd,
        mouse: caps.mouse,
    }
}

/// What a client offers given what its terminal turned out to be able to do.
///
/// The terminal's capabilities narrow the offer: advertising `TRUECOLOR` to the
/// daemon when the terminal cannot show it would mean deltas carrying colours
/// that get quantised away locally, paid for on the socket for nothing.
#[must_use]
pub fn features_for(caps: artm_term::TermCaps) -> Features {
    // Everything the build supports, less what the terminal decides. Starting
    // from a short hand-written list is how this offer fell behind: it was
    // written before `AGENT_STATE` and nine other bits existed, and nothing
    // made it learn about them. See
    // `the_terminal_narrows_the_offer_and_nothing_else_does`.
    let terminal =
        Features::TRUECOLOR | Features::SYNC_OUTPUT | Features::MOUSE_SGR | Features::KITTY_KBD;
    let mut f = Features::client_default() & !terminal;
    if caps.truecolor {
        f |= Features::TRUECOLOR;
    }
    if caps.sync_output {
        f |= Features::SYNC_OUTPUT;
    }
    if caps.mouse {
        f |= Features::MOUSE_SGR;
    }
    if caps.kitty_kbd {
        f |= Features::KITTY_KBD;
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{Peer, loopback};
    use artm_core::Key;
    use artm_proto::msg::MAGIC;
    use artm_proto::{HelloError, PROTO_MAJOR, PROTO_MINOR, ScrollTarget};

    fn pair() -> (Client<crate::transport::Loopback>, Peer) {
        let (end, peer) = loopback();
        (Client::new(end, AnyCodec::default()), peer)
    }

    /// Drive a whole handshake, letting the peer answer with artm-proto's own
    /// `accept`, so both halves are exercised against the real rules.
    fn shake(
        client: &mut Client<crate::transport::Loopback>,
        peer: &mut Peer,
        offered: Features,
        daemon: Features,
        authorized: bool,
        shutting_down: bool,
    ) -> Result<Negotiated> {
        client.offer(offered)?;
        let hello = peer.expect_one()?;
        peer.answer_hello(&hello, daemon, authorized, shutting_down)?;
        client.settle()
    }

    #[test]
    fn a_good_handshake_leaves_the_client_holding_the_intersection() {
        let (mut c, mut p) = pair();
        let n = shake(
            &mut c,
            &mut p,
            Features::client_default(),
            Features::daemon_default(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(n.features, Features::client_default() & Features::daemon_default());
        assert_eq!(c.negotiated(), Some(&n));
        assert!(c.client_id().is_some(), "the daemon's client id must be kept for later requests");
        assert!(c.daemon_version().is_some(), "and its version, which names its build");
    }

    #[test]
    fn the_hello_the_client_writes_carries_the_magic_and_this_major_version() {
        let (mut c, mut p) = pair();
        c.offer(Features::client_default()).unwrap();
        let ClientMsg::Hello { magic, proto_major, proto_minor, codec, features, client_version } =
            p.expect_one().unwrap()
        else {
            panic!("the first message a client sends must be Hello");
        };
        assert_eq!(magic, MAGIC);
        assert_eq!(proto_major, PROTO_MAJOR);
        assert_eq!(proto_minor, PROTO_MINOR);
        assert_eq!(codec, Codec::Postcard);
        assert_eq!(features, Features::client_default());
        assert_eq!(client_version, crate::CLIENT_VERSION);
    }

    #[test]
    fn an_unauthorized_client_is_told_the_socket_belongs_to_someone_else() {
        let (mut c, mut p) = pair();
        let err = shake(
            &mut c,
            &mut p,
            Features::client_default(),
            Features::daemon_default(),
            false,
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("another user"), "{err}");
        assert!(c.negotiated().is_none(), "a refused handshake must not leave a usable client");
    }

    #[test]
    fn a_shutting_down_daemon_refusal_reaches_the_user_as_such() {
        let (mut c, mut p) = pair();
        let err = shake(&mut c, &mut p, Features::client_default(), Features::all(), true, true)
            .unwrap_err();
        assert!(err.to_string().contains("shutting down"), "{err}");
    }

    #[test]
    fn a_major_mismatch_refusal_says_to_restart_the_daemon() {
        let (mut c, mut p) = pair();
        c.offer(Features::client_default()).unwrap();
        let _ = p.expect_one().unwrap();
        p.say(&DaemonMsg::HelloErr {
            reason: HelloError::MajorMismatch { daemon: PROTO_MAJOR + 1, client: PROTO_MAJOR },
        })
        .unwrap();
        let err = c.settle().unwrap_err();
        let text = err.to_string();
        assert!(text.contains("protocol mismatch"), "{text}");
        assert!(text.contains("kill-server"), "a refusal must say what to do: {text}");
    }

    #[test]
    fn a_bad_magic_refusal_is_reported_rather_than_retried() {
        let (mut c, mut p) = pair();
        c.offer(Features::client_default()).unwrap();
        let _ = p.expect_one().unwrap();
        p.say(&DaemonMsg::HelloErr { reason: HelloError::BadMagic }).unwrap();
        let err = c.settle().unwrap_err();
        assert!(err.to_string().contains("did not recognise"), "{err}");
    }

    #[test]
    fn a_codec_the_daemon_lacks_is_refused_by_name() {
        let (mut c, mut p) = pair();
        c.offer(Features::client_default()).unwrap();
        let _ = p.expect_one().unwrap();
        p.say(&DaemonMsg::HelloErr { reason: HelloError::UnsupportedCodec { codec: Codec::Json } })
            .unwrap();
        let err = c.settle().unwrap_err();
        assert!(err.to_string().contains("Json"), "{err}");
    }

    #[test]
    fn a_reply_that_is_not_a_handshake_reply_is_a_protocol_error() {
        let (mut c, mut p) = pair();
        c.offer(Features::client_default()).unwrap();
        let _ = p.expect_one().unwrap();
        p.say(&DaemonMsg::Detached).unwrap();
        let err = c.settle().unwrap_err();
        assert!(err.to_string().contains("expected a handshake reply"), "{err}");
    }

    /// The daemon computes the intersection, but a client that trusts it
    /// blindly would use a feature it cannot actually honour if the daemon ever
    /// got that arithmetic wrong.
    #[test]
    fn a_daemon_that_agrees_to_more_than_was_offered_is_refused() {
        let (mut c, mut p) = pair();
        c.offer(Features::EVENTS).unwrap();
        let _ = p.expect_one().unwrap();
        let n = Negotiated {
            features: Features::EVENTS | Features::PASSTHROUGH,
            codec: Codec::Postcard,
            proto_minor: PROTO_MINOR,
        };
        p.say(&artm_proto::handshake::hello_ok(&n, "d", artm_core::ClientId::from_parts(0, 1)))
            .unwrap();
        let err = c.settle().unwrap_err();
        assert!(err.to_string().contains("more than this client offered"), "{err}");
    }

    #[test]
    fn settling_before_offering_is_an_error_and_not_a_read() {
        let (mut c, _p) = pair();
        assert!(c.settle().unwrap_err().to_string().contains("before a Hello"));
    }

    #[test]
    fn a_request_before_the_handshake_is_refused() {
        let (mut c, _p) = pair();
        let err = c.request(&ClientMsg::ListSessions).unwrap_err();
        assert!(err.to_string().contains("before the handshake"), "{err}");
    }

    /// The reason feature gating is checked locally: postcard cannot skip an
    /// unknown variant, so sending an ungated message corrupts the stream at
    /// the far end instead of being ignored there.
    #[test]
    fn a_message_whose_feature_was_not_negotiated_is_refused_before_it_is_sent() {
        let (mut c, mut p) = pair();
        shake(
            &mut c,
            &mut p,
            Features::EVENTS,
            Features::daemon_default() & !Features::SCROLLBACK,
            true,
            false,
        )
        .unwrap();
        let err = c
            .request(&ClientMsg::Scroll {
                pane: artm_core::PaneId::from_parts(1, 1),
                to: ScrollTarget::Bottom,
            })
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("SCROLLBACK"), "{text}");
        assert!(text.contains("Scroll"), "the message must be named: {text}");
        assert!(p.received().unwrap().is_empty(), "nothing may reach the wire");
    }

    #[test]
    fn an_ungated_message_goes_out_once_the_handshake_is_done() {
        let (mut c, mut p) = pair();
        shake(&mut c, &mut p, Features::client_default(), Features::daemon_default(), true, false)
            .unwrap();
        c.request(&ClientMsg::ListSessions).unwrap();
        assert_eq!(p.expect_one().unwrap(), ClientMsg::ListSessions);
    }

    #[test]
    fn a_daemon_error_reply_becomes_the_matching_error_kind() {
        let (mut c, mut p) = pair();
        shake(&mut c, &mut p, Features::client_default(), Features::daemon_default(), true, false)
            .unwrap();
        p.say(&DaemonMsg::Error {
            code: artm_proto::ErrorCode::NotFound,
            text: "no session named 'review'".into(),
        })
        .unwrap();
        let err = c.exchange(&ClientMsg::ListSessions).unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("review"), "the daemon's own text must survive: {err}");
    }

    #[test]
    fn a_refusal_code_becomes_a_refusal_and_not_a_generic_failure() {
        let (mut c, mut p) = pair();
        shake(&mut c, &mut p, Features::client_default(), Features::daemon_default(), true, false)
            .unwrap();
        p.say(&DaemonMsg::Error {
            code: artm_proto::ErrorCode::Refused,
            text: "that worktree is dirty".into(),
        })
        .unwrap();
        let err = c.exchange(&ClientMsg::ListSessions).unwrap_err();
        assert!(matches!(err, Error::Refused(_)), "{err:?}");
    }

    #[test]
    fn pumping_a_quiet_connection_yields_nothing_rather_than_an_error() {
        let (mut c, mut p) = pair();
        shake(&mut c, &mut p, Features::client_default(), Features::daemon_default(), true, false)
            .unwrap();
        assert!(c.pump().unwrap().is_empty(), "an idle tick is not a failure");
    }

    #[test]
    fn one_pump_collects_every_message_that_arrived_together() {
        let (mut c, mut p) = pair();
        shake(&mut c, &mut p, Features::client_default(), Features::daemon_default(), true, false)
            .unwrap();
        for i in 0..5u64 {
            p.say(&DaemonMsg::Pong { token: i }).unwrap();
        }
        let got = c.pump().unwrap();
        assert_eq!(got.len(), 5, "a 60 Hz stream must cost one read per tick, not one per frame");
    }

    #[test]
    fn offered_features_are_narrowed_by_what_the_terminal_can_do() {
        let dumb = artm_term::TermCaps::minimal();
        let f = features_for(dumb);
        assert!(!f.contains(Features::TRUECOLOR), "offering colour a terminal lacks wastes socket");
        assert!(f.contains(Features::EVENTS), "events cost nothing and are always wanted");

        let good = artm_term::TermCaps {
            truecolor: true,
            sync_output: true,
            mouse: true,
            kitty_kbd: true,
            scroll_region: true,
            unicode: true,
        };
        let f = features_for(good);
        assert!(f.contains(Features::TRUECOLOR | Features::SYNC_OUTPUT | Features::MOUSE_SGR));
        assert!(
            Features::client_default().contains(f & !Features::KITTY_KBD),
            "a capable terminal must not offer more than the client build supports"
        );
    }

    /// The interactive client offers everything this build supports that does
    /// not depend on the terminal. It used to offer `EVENTS | SCROLLBACK` and
    /// nothing else, having been written before `AGENT_STATE`, `SESSION_PATHS`
    /// and `WORKTREE_ADMIN` existed. So `artm attach` never asked for the agent
    /// listing, and an agent spawned before you attached was drawn as an
    /// unlabelled `◌? run:N` for as long as it stayed quiet. Every test drove
    /// the loop with `client_default()`, which is why none of them noticed.
    #[test]
    fn the_terminal_narrows_the_offer_and_nothing_else_does() {
        let terminal =
            Features::TRUECOLOR | Features::SYNC_OUTPUT | Features::MOUSE_SGR | Features::KITTY_KBD;
        for caps in [
            artm_term::TermCaps::minimal(),
            artm_term::TermCaps {
                truecolor: true,
                sync_output: true,
                mouse: true,
                kitty_kbd: true,
                scroll_region: true,
                unicode: true,
            },
        ] {
            let f = features_for(caps);
            let missing = (Features::client_default() & !terminal) & !f;
            assert!(missing.is_empty(), "the attach client does not offer {missing:?}");
        }
    }

    #[test]
    fn client_caps_report_the_terminal_rather_than_the_environment() {
        let caps = artm_term::TermCaps { truecolor: true, ..artm_term::TermCaps::minimal() };
        let cc = caps_from(Size::new(100, 30), caps);
        assert_eq!(cc.size, Size::new(100, 30));
        assert!(cc.truecolor);
        assert!(!cc.sync_output, "sync output must never be claimed without confirmation");
    }
}
