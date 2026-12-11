//! The byte channel under the protocol, and an in-process peer to test it on.
//!
//! Written before there was a daemon to connect to, which is why nothing here
//! names a socket: the protocol is written against [`Duplex`] — a blocking
//! byte channel — and the real `UnixStream` is one implementation of it. The
//! daemon exists now, and the seam earned its keep rather than being retired
//! with it.
//!
//! The other implementation is [`loopback`], and it is deliberately a little
//! hostile. A read with nothing buffered returns [`Error::WouldBlock`] rather
//! than zero or a block, because those are three different situations that a
//! client must not confuse: "nothing yet" is normal, "zero" is the peer hanging
//! up, and blocking forever is the bug. A real `UnixStream` with a read timeout
//! produces exactly the same three outcomes, so code that is correct against
//! the loopback is correct against the socket.
//!
//! [`Peer`] is the other end: it decodes [`ClientMsg`]s the client wrote and
//! encodes [`DaemonMsg`]s for it to read, through the same [`FrameReader`] and
//! [`FrameWriter`] the real daemon will use. Both halves of the handshake,
//! including every refusal, are tested through it — see [`crate::client`].

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::io::{Read, Write};
use std::rc::Rc;

use artm_core::{Error, Result};
use artm_proto::{
    AnyCodec, ClientMsg, Codec, DaemonMsg, FrameHeader, FrameReader, FrameWriter, MessageCodec,
    PushResult,
};

/// A blocking, bidirectional byte channel.
///
/// `Read::read` returning `Ok(0)` means the peer hung up. An
/// `ErrorKind::WouldBlock` means "nothing available yet", and is never an
/// error to report to the user.
pub trait Duplex: Read + Write + fmt::Debug {}

impl<T: Read + Write + fmt::Debug> Duplex for T {}

/// Connect to a daemon's socket.
///
/// The socket path carries [`PROTO_MAJOR`](artm_proto::PROTO_MAJOR), so a
/// client built against an incompatible protocol does not find a socket at all
/// — which is the whole reason the version is in the path. That makes the
/// "missing" case ambiguous between *no daemon* and *a daemon speaking another
/// major version*, and the error says both rather than guessing.
pub fn connect(
    runtime_dir: &std::path::Path,
    name: &str,
) -> Result<std::os::unix::net::UnixStream> {
    let path = artm_proto::socket_path(runtime_dir, name);
    match std::os::unix::net::UnixStream::connect(&path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::NotFound(format!(
            "no socket at {}: either no daemon is running for session {name:?}, or one is \
             running that speaks a protocol other than v{}. `artm ls` starts nothing; \
             `artm kill-server` clears a stale one.",
            path.display(),
            artm_proto::PROTO_MAJOR,
        ))),
        Err(e) => Err(Error::Io(e)),
    }
}

/// The shared buffers behind a [`loopback`] pair.
#[derive(Debug, Default)]
struct Wire {
    client_to_peer: VecDeque<u8>,
    peer_to_client: VecDeque<u8>,
    client_closed: bool,
    peer_closed: bool,
}

/// The client's end of an in-process connection.
#[derive(Debug, Clone)]
pub struct Loopback(Rc<RefCell<Wire>>);

/// The peer's end of an in-process connection.
#[derive(Debug, Clone)]
struct PeerEnd(Rc<RefCell<Wire>>);

/// An in-process connection: a client end and the peer that answers it.
#[must_use]
pub fn loopback() -> (Loopback, Peer) {
    let wire = Rc::new(RefCell::new(Wire::default()));
    (Loopback(Rc::clone(&wire)), Peer::new(PeerEnd(wire)))
}

fn drain(from: &mut VecDeque<u8>, closed: bool, buf: &mut [u8]) -> std::io::Result<usize> {
    if from.is_empty() {
        if closed {
            return Ok(0);
        }
        return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
    }
    let n = from.len().min(buf.len());
    for slot in buf.iter_mut().take(n) {
        *slot = from.pop_front().unwrap_or(0);
    }
    Ok(n)
}

impl Read for Loopback {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut w = self.0.borrow_mut();
        let closed = w.peer_closed;
        drain(&mut w.peer_to_client, closed, buf)
    }
}

impl Write for Loopback {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut w = self.0.borrow_mut();
        if w.peer_closed {
            return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        }
        w.client_to_peer.extend(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Loopback {
    /// Hang up, as a client crash or a detach does.
    ///
    /// From the peer's side these are indistinguishable, which is the
    /// requirement: a client crash must look exactly like a clean detach.
    pub fn close(&mut self) {
        self.0.borrow_mut().client_closed = true;
    }
}

impl Read for PeerEnd {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut w = self.0.borrow_mut();
        let closed = w.client_closed;
        drain(&mut w.client_to_peer, closed, buf)
    }
}

impl Write for PeerEnd {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut w = self.0.borrow_mut();
        w.peer_to_client.extend(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Framing and codec over a [`Duplex`], with no knowledge of the message set.
///
/// Neither half of this performs a partial-frame guess: [`FrameReader`] holds
/// incomplete frames and [`FrameWriter`] remembers how far into a frame it
/// got, so a channel that hands over four bytes at a time behaves identically
/// to one that hands over the lot.
pub struct Connection<D: Duplex> {
    duplex: D,
    reader: FrameReader,
    writer: FrameWriter,
    codec: AnyCodec,
    /// Scratch for one encode, reused so a 60 Hz delta stream does not allocate
    /// per frame.
    scratch: Vec<u8>,
    read_buf: Vec<u8>,
    hung_up: bool,
}

impl<D: Duplex> fmt::Debug for Connection<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("duplex", &self.duplex)
            .field("buffered", &self.reader.buffered())
            .field("queued", &self.writer.queued_bytes())
            .field("hung_up", &self.hung_up)
            .finish()
    }
}

/// How large a read this connection does at a time.
///
/// One snapshot of a large pane is the biggest legitimate frame; 64 KiB is a
/// read size, not a cap, so a bigger frame simply takes more reads.
const READ_CHUNK: usize = 64 * 1024;

impl<D: Duplex> Connection<D> {
    pub fn new(duplex: D, codec: AnyCodec) -> Self {
        Self {
            duplex,
            reader: FrameReader::new(),
            writer: FrameWriter::default(),
            codec,
            scratch: Vec::new(),
            read_buf: vec![0u8; READ_CHUNK],
            hung_up: false,
        }
    }

    #[must_use]
    pub fn codec_id(&self) -> Codec {
        self.codec.id()
    }

    /// Whether the peer has hung up and the buffer is drained.
    #[must_use]
    pub const fn hung_up(&self) -> bool {
        self.hung_up
    }

    pub fn into_inner(self) -> D {
        self.duplex
    }

    /// The channel underneath, for the socket options a caller owns.
    ///
    /// A shared reference, which is enough for `set_read_timeout` and not
    /// enough to read or write: framing and sequence live in this type, and a
    /// caller that got bytes out from under them would corrupt the stream
    /// rather than fail. `artm dash` is the one user — it clears the reply
    /// timeout before a subscription that has no reply.
    pub const fn channel(&self) -> &D {
        &self.duplex
    }

    /// Encode, queue and flush one frame.
    ///
    /// Takes a closure rather than a `T: Serialize`, which keeps `serde` out of
    /// this crate's dependency list for the sake of two trait bounds. The two
    /// public wrappers below are the whole message vocabulary a client or a
    /// peer needs, so the generality was never worth a dependency.
    ///
    /// The budget is checked rather than grown into: a client that cannot get
    /// its keystrokes out must say so loudly, because a dropped keystroke is
    /// worse than a visible error.
    fn send_frame(
        &mut self,
        encode: impl FnOnce(&AnyCodec, &mut Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let mut buf = std::mem::take(&mut self.scratch);
        buf.clear();
        let encoded = encode(&self.codec, &mut buf);
        self.scratch = buf;
        encoded?;
        let len = u32::try_from(self.scratch.len())
            .map_err(|_| Error::Capacity("a single message exceeded 4 GiB".into()))?;
        let header = FrameHeader::new(len, self.codec_id());
        let payload = std::mem::take(&mut self.scratch);
        let pushed = self.writer.push(header, &payload);
        self.scratch = payload;
        if pushed == PushResult::Overflow {
            return Err(Error::Capacity(format!(
                "the outbound queue is full ({} bytes); the peer is not reading",
                self.writer.queued_bytes()
            )));
        }
        self.flush()
    }

    /// Send a client request.
    pub fn send_request(&mut self, msg: &ClientMsg) -> Result<()> {
        self.send_frame(|c, out| c.encode(msg, out))
    }

    /// Send a daemon reply or event.
    pub fn send_reply(&mut self, msg: &DaemonMsg) -> Result<()> {
        self.send_frame(|c, out| c.encode(msg, out))
    }

    /// Push queued bytes out, tolerating a channel that is not ready.
    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush_to(&mut self.duplex)?;
        Ok(())
    }

    /// The next complete frame's payload, if one is buffered.
    ///
    /// Does no reading, so a caller driving an event loop can drain everything
    /// already received before touching the channel again.
    fn next_payload(&mut self) -> Result<Option<Vec<u8>>> {
        match self.reader.next_frame()? {
            None => Ok(None),
            Some((header, payload)) => {
                if header.codec != self.codec_id() {
                    return Err(Error::protocol(format!(
                        "a frame arrived in {:?} but this connection negotiated {:?}",
                        header.codec,
                        self.codec_id()
                    )));
                }
                Ok(Some(payload))
            }
        }
    }

    /// The next buffered client request.
    pub fn next_request(&mut self) -> Result<Option<ClientMsg>> {
        match self.next_payload()? {
            None => Ok(None),
            Some(bytes) => self.codec.decode(&bytes).map(Some),
        }
    }

    /// The next buffered daemon message.
    pub fn next_reply(&mut self) -> Result<Option<DaemonMsg>> {
        match self.next_payload()? {
            None => Ok(None),
            Some(bytes) => self.codec.decode(&bytes).map(Some),
        }
    }

    /// Read once from the channel into the frame buffer.
    ///
    /// Returns how many bytes arrived. `Ok(0)` means the peer hung up and
    /// [`Self::hung_up`] is now set; "nothing yet" comes back as
    /// [`Error::WouldBlock`]. Three outcomes, three distinct answers.
    pub fn fill(&mut self) -> Result<usize> {
        let mut buf = std::mem::take(&mut self.read_buf);
        let got = self.duplex.read(&mut buf);
        self.read_buf = buf;
        match got {
            Ok(0) => {
                self.hung_up = true;
                Ok(0)
            }
            Ok(n) => {
                let chunk = self.read_buf[..n].to_vec();
                self.reader.feed(&chunk);
                Ok(n)
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Err(Error::WouldBlock),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(0),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Read until one whole daemon message is available.
    ///
    /// For the one-shot verbs: `artm ls` sends a request and wants the reply.
    /// A peer that goes quiet is an error named as such rather than a hang.
    pub fn recv_reply(&mut self) -> Result<DaemonMsg> {
        loop {
            if let Some(msg) = self.next_reply()? {
                return Ok(msg);
            }
            if self.hung_up {
                return Err(Error::protocol(
                    "the daemon closed the connection before replying".to_owned(),
                ));
            }
            match self.fill() {
                Ok(_) => {}
                Err(e) if e.is_would_block() => {
                    return Err(Error::protocol(
                        "the daemon accepted the connection and then said nothing".to_owned(),
                    ));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// The far end of a [`loopback`]: what the daemon will do, in-process.
///
/// It is not a mock daemon. It has no sessions, no state machine and no
/// opinions; it reads what the client sent and says what a test tells it to
/// say. The protocol logic it does run is the real
/// [`accept`](artm_proto::handshake::accept), so a handshake test is testing
/// artm-proto's rules and not a restatement of them.
pub struct Peer {
    conn: Connection<PeerEnd>,
}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Peer").field("conn", &self.conn).finish()
    }
}

impl Peer {
    fn new(end: PeerEnd) -> Self {
        Self { conn: Connection::new(end, AnyCodec::default()) }
    }

    /// Everything the client has sent and not yet been collected.
    pub fn received(&mut self) -> Result<Vec<ClientMsg>> {
        let mut out = Vec::new();
        loop {
            while let Some(msg) = self.conn.next_request()? {
                out.push(msg);
            }
            match self.conn.fill() {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.is_would_block() => break,
                Err(e) => return Err(e),
            }
        }
        while let Some(msg) = self.conn.next_request()? {
            out.push(msg);
        }
        Ok(out)
    }

    /// Exactly one message from the client, or an error naming what arrived.
    pub fn expect_one(&mut self) -> Result<ClientMsg> {
        let mut got = self.received()?;
        match got.len() {
            1 => Ok(got.remove(0)),
            n => Err(Error::protocol(format!("expected one message from the client, got {n}"))),
        }
    }

    pub fn say(&mut self, msg: &DaemonMsg) -> Result<()> {
        self.conn.send_reply(msg)
    }

    /// Answer a `Hello` the way `artmd` will, using artm-proto's own rules.
    ///
    /// `authorized` and `shutting_down` are the daemon's two out-of-band facts
    /// — `SO_PEERCRED` and its own lifecycle — so they are passed in rather
    /// than invented here.
    pub fn answer_hello(
        &mut self,
        hello: &ClientMsg,
        daemon_features: artm_proto::Features,
        authorized: bool,
        shutting_down: bool,
    ) -> Result<()> {
        let reply = match artm_proto::handshake::accept(
            hello,
            daemon_features,
            authorized,
            shutting_down,
        ) {
            Ok(n) => artm_proto::handshake::hello_ok(
                &n,
                "fake-daemon",
                <artm_core::ClientId as artm_core::Key>::from_parts(0, 1),
            ),
            Err(reason) => DaemonMsg::HelloErr { reason },
        };
        self.say(&reply)
    }

    /// Hang up.
    pub fn close(&mut self) {
        self.conn.duplex.0.borrow_mut().peer_closed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Size;
    use artm_proto::{ClientCaps, Features, PROTO_MAJOR, PROTO_MINOR};

    fn hello() -> ClientMsg {
        artm_proto::handshake::hello(Codec::Postcard, Features::client_default(), "test")
    }

    #[test]
    fn a_message_written_by_the_client_is_read_by_the_peer() {
        let (end, mut peer) = loopback();
        let mut conn = Connection::new(end, AnyCodec::default());
        conn.send_request(&ClientMsg::ListSessions).unwrap();
        assert_eq!(peer.expect_one().unwrap(), ClientMsg::ListSessions);
    }

    #[test]
    fn a_message_written_by_the_peer_is_read_by_the_client() {
        let (end, mut peer) = loopback();
        let mut conn = Connection::new(end, AnyCodec::default());
        peer.say(&DaemonMsg::Pong { token: 9 }).unwrap();
        assert_eq!(conn.recv_reply().unwrap(), DaemonMsg::Pong { token: 9 });
    }

    /// The property the whole seam exists for: a channel that hands over bytes
    /// a few at a time must produce the same messages as one that hands over
    /// everything, because a unix socket does the former under load.
    #[test]
    fn a_channel_that_trickles_bytes_produces_the_same_messages() {
        /// Reads at most three bytes per call, from a fixed script.
        #[derive(Debug)]
        struct Trickle {
            inbound: VecDeque<u8>,
            outbound: Vec<u8>,
        }
        impl Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inbound.len().min(buf.len()).min(3);
                if n == 0 {
                    return Ok(0);
                }
                for slot in buf.iter_mut().take(n) {
                    *slot = self.inbound.pop_front().unwrap_or(0);
                }
                Ok(n)
            }
        }
        impl Write for Trickle {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.outbound.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let msgs = [
            DaemonMsg::Pong { token: 1 },
            DaemonMsg::Detached,
            DaemonMsg::PaneBell { pane: <artm_core::PaneId as artm_core::Key>::from_parts(4, 2) },
        ];

        // Take the wire image straight off a loopback rather than
        // reconstructing it, so this test cannot drift from the encoder.
        let (mut raw, mut peer) = loopback();
        for m in &msgs {
            peer.say(m).unwrap();
        }
        peer.close();
        let mut wire = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match raw.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => wire.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        assert!(!wire.is_empty(), "the loopback produced no bytes to replay");

        let mut conn = Connection::new(
            Trickle { inbound: wire.into_iter().collect(), outbound: Vec::new() },
            AnyCodec::default(),
        );
        let mut got = Vec::new();
        for _ in 0..msgs.len() {
            got.push(conn.recv_reply().unwrap());
        }
        assert_eq!(got, msgs.to_vec(), "three bytes at a time must decode identically");
    }

    #[test]
    fn a_peer_that_hangs_up_before_replying_is_an_error_naming_that() {
        let (end, mut peer) = loopback();
        let mut conn = Connection::new(end, AnyCodec::default());
        peer.close();
        let err = conn.recv_reply().unwrap_err();
        assert!(err.to_string().contains("closed the connection"), "{err}");
    }

    #[test]
    fn a_peer_that_says_nothing_is_an_error_rather_than_a_hang() {
        let (end, _peer) = loopback();
        let mut conn = Connection::new(end, AnyCodec::default());
        let err = conn.recv_reply().unwrap_err();
        assert!(err.to_string().contains("said nothing"), "{err}");
    }

    #[test]
    fn the_peer_runs_protos_own_accept_rather_than_a_restatement_of_it() {
        let (end, mut peer) = loopback();
        let mut conn = Connection::new(end, AnyCodec::default());
        conn.send_request(&hello()).unwrap();
        let got = peer.expect_one().unwrap();
        peer.answer_hello(&got, Features::daemon_default(), true, false).unwrap();
        let reply = conn.recv_reply().unwrap();
        let DaemonMsg::HelloOk { proto_major, proto_minor, features, .. } = reply else {
            panic!("expected HelloOk, got {reply:?}");
        };
        assert_eq!(proto_major, PROTO_MAJOR);
        assert_eq!(proto_minor, PROTO_MINOR);
        assert_eq!(features, Features::client_default() & Features::daemon_default());
    }

    #[test]
    fn an_attach_request_survives_the_loopback_with_its_caps_intact() {
        let (end, mut peer) = loopback();
        let mut conn = Connection::new(end, AnyCodec::default());
        let caps = ClientCaps {
            size: Size::new(120, 40),
            truecolor: true,
            sync_output: true,
            kitty_kbd: false,
            mouse: true,
        };
        conn.send_request(&ClientMsg::Attach { session: None, caps, passthrough: false }).unwrap();
        let ClientMsg::Attach { caps: got, .. } = peer.expect_one().unwrap() else {
            panic!("expected Attach");
        };
        assert_eq!(got, caps);
    }

    /// A missing socket is the normal case today, and the message has to
    /// distinguish the two reasons it can be missing rather than pick one.
    #[test]
    fn connecting_where_there_is_no_socket_names_both_possible_reasons() {
        let dir = std::path::Path::new("/nonexistent-artm-runtime-dir");
        let err = connect(dir, "default").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("no daemon"), "{text}");
        assert!(text.contains("protocol other than"), "{text}");
        assert!(text.contains(&PROTO_MAJOR.to_string()), "{text}");
    }
}
