//! One client connection: framing, the codec, and who is on the other end.
//!
//! The framing primitives are `artm-proto`'s and are used as they are — a
//! [`FrameReader`] that holds incomplete frames and a [`FrameWriter`] that
//! remembers how far into one it got. Nothing here re-implements them; what is
//! here is the three decisions a socket forces that a byte queue cannot make.
//!
//! **Who is allowed to connect.** The socket lives in a 0700 directory, and
//! that is not enough: the handshake's `authorized` flag comes from
//! `SO_PEERCRED`, checked on every accept. Filesystem permissions can be
//! changed by anything running as the user; the kernel's answer to "which uid
//! opened this connection" cannot. See [`peer_is_us`].
//!
//! **What a full queue means here.** The budget is `artm-proto`'s and so is the
//! rule — on overflow, drop what is queued and mark the connection as needing a
//! snapshot, never grow, never block a pane's reader — and the scope is the
//! part worth being precise about. This is a queue of *encoded bytes*: it has no
//! idea what a frame meant, so drop or grow are the only two things it could
//! do. It is the last line, not the policy. The policy is a lane deep in
//! [`crate::lanes`] and a per-client baseline in [`crate::frames`], where there
//! is still state to compute a smaller message from.
//! [`Connection::queue`] reports which happened so the caller can act on it
//! instead of discovering it later.
//!
//! **Which codec.** Negotiated once, then enforced per frame: a frame whose
//! header names a codec this connection did not agree to is a protocol error
//! rather than something to decode hopefully.

use std::io::Write;

use artm_core::{Error, Result};
use artm_proto::{
    AnyCodec, ClientMsg, Codec, DaemonMsg, FlushState, FrameHeader, FrameReader, FrameWriter,
    MessageCodec, PushResult,
};

/// What happened to a message that was handed to the outbound queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queued {
    /// It is in the queue.
    Ok,
    /// The queue was full and this frame was dropped. The connection now needs
    /// a snapshot to become coherent again.
    Dropped,
}

/// Framing and codec over one client socket.
///
/// Deliberately not generic over a transport and deliberately not holding one:
/// the socket is awaited by the task that owns it, and this type is the part
/// that has no idea whether its bytes came from a socket, a test, or a pipe.
#[derive(Debug)]
pub struct Connection {
    reader: FrameReader,
    writer: FrameWriter,
    codec: AnyCodec,
    scratch: Vec<u8>,
    hung_up: bool,
}

impl Connection {
    #[must_use]
    pub fn new(codec: AnyCodec) -> Self {
        Self {
            reader: FrameReader::new(),
            writer: FrameWriter::default(),
            codec,
            scratch: Vec::new(),
            hung_up: false,
        }
    }

    /// Switch to the codec the handshake agreed to.
    ///
    /// A connection starts on the default codec because the `Hello` has to be
    /// decoded before anything is known, and `Hello` is the message that says
    /// which codec the rest of the conversation uses.
    pub fn adopt(&mut self, codec: Codec) -> Result<()> {
        self.codec = AnyCodec::for_id(codec).ok_or_else(|| {
            Error::protocol(format!("{codec:?} is not a codec this daemon was built with"))
        })?;
        Ok(())
    }

    #[must_use]
    pub fn codec_id(&self) -> Codec {
        self.codec.id()
    }

    #[must_use]
    pub const fn queued_bytes(&self) -> usize {
        self.writer.queued_bytes()
    }

    #[must_use]
    pub fn wants_write(&self) -> bool {
        self.writer.wants_write()
    }

    /// Whether the queue was dropped and a snapshot is owed.
    #[must_use]
    pub const fn needs_resync(&self) -> bool {
        self.writer.needs_resync()
    }

    pub fn clear_resync(&mut self) {
        self.writer.clear_resync();
    }

    #[must_use]
    pub const fn hung_up(&self) -> bool {
        self.hung_up
    }

    pub fn hang_up(&mut self) {
        self.hung_up = true;
    }

    /// Feed bytes that arrived from the socket.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.reader.feed(bytes);
    }

    /// The next complete request, if one is buffered.
    ///
    /// Does no reading of its own, so a caller can drain everything that
    /// arrived in one wake-up before touching the socket again.
    pub fn next_request(&mut self) -> Result<Option<ClientMsg>> {
        let Some((header, payload)) = self.reader.next_frame()? else { return Ok(None) };
        if header.codec != self.codec_id() {
            return Err(Error::protocol(format!(
                "a frame arrived in {:?} but this connection negotiated {:?}",
                header.codec,
                self.codec_id()
            )));
        }
        self.codec.decode(&payload).map(Some)
    }

    /// Encode a message into the outbound queue.
    ///
    /// Returns [`Queued::Dropped`] when the budget refused it, which is the
    /// backpressure path and not an error: the caller's job is then to send a
    /// snapshot rather than to report a failure to the user.
    pub fn queue(&mut self, msg: &DaemonMsg) -> Result<Queued> {
        let mut buf = std::mem::take(&mut self.scratch);
        buf.clear();
        let encoded = self.codec.encode(msg, &mut buf);
        self.scratch = buf;
        encoded?;
        let len = u32::try_from(self.scratch.len())
            .map_err(|_| Error::Capacity("a single message exceeded 4 GiB".into()))?;
        let header = FrameHeader::new(len, self.codec_id());
        let payload = std::mem::take(&mut self.scratch);
        let pushed = self.writer.push(header, &payload);
        self.scratch = payload;
        if pushed == PushResult::Overflow {
            // The release valve, exactly as artm-proto specifies it: everything
            // queued goes, the connection is marked as needing a snapshot, and
            // the pane that produced the output is never slowed down for it.
            self.writer.drop_queued();
            return Ok(Queued::Dropped);
        }
        Ok(Queued::Ok)
    }

    /// Push queued bytes at a writer that may not take them all.
    pub fn flush_to<W: Write>(&mut self, w: &mut W) -> Result<FlushState> {
        self.writer.flush_to(w)
    }
}

/// Whether a connection belongs to the user running this daemon.
///
/// This is the handshake's `authorized`. It is `SO_PEERCRED` and not a path
/// check because the question is *who opened this connection*, and only the
/// kernel can answer that: a 0700 directory says who can reach the socket,
/// which is a different claim and one that anything running as the user can
/// change.
///
/// An unanswerable question is answered "no". A daemon that cannot establish
/// who is connecting has no business serving them a session that can run
/// commands.
#[must_use]
pub fn peer_is_us(stream: &tokio::net::UnixStream) -> bool {
    match stream.peer_cred() {
        Ok(cred) => cred.uid() == rustix::process::getuid().as_raw(),
        Err(e) => {
            tracing::warn!(error = %e, "SO_PEERCRED failed; refusing the connection");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_proto::{Features, PROTO_MAJOR, PROTO_MINOR};

    fn hello() -> ClientMsg {
        artm_proto::handshake::hello(Codec::Postcard, Features::client_default(), "test")
    }

    /// The pair of halves this module is: what one connection queues is what
    /// another reads, through the real framing.
    #[test]
    fn a_queued_reply_is_read_back_as_the_same_message() {
        let mut daemon_side = Connection::new(AnyCodec::default());
        let mut wire = Vec::new();
        assert_eq!(daemon_side.queue(&DaemonMsg::Pong { token: 9 }).unwrap(), Queued::Ok);
        assert_eq!(daemon_side.flush_to(&mut wire).unwrap(), FlushState::Drained);
        assert_eq!(daemon_side.queued_bytes(), 0);

        // Read it back the way a client would, with this crate's own reader.
        let mut client_side = Connection::new(AnyCodec::default());
        client_side.feed(&wire);
        let back: DaemonMsg = {
            let (header, payload) = client_side.reader.next_frame().unwrap().expect("one frame");
            assert_eq!(header.codec, Codec::Postcard);
            client_side.codec.decode(&payload).unwrap()
        };
        assert_eq!(back, DaemonMsg::Pong { token: 9 });
    }

    /// The property the whole framing layer exists for. A unix socket under
    /// load hands over whatever it has, and a daemon that only worked on whole
    /// frames would be a daemon that worked only when idle.
    #[test]
    fn a_request_split_across_three_reads_decodes_once_it_is_whole() {
        let mut encoded = Connection::new(AnyCodec::default());
        let mut wire = Vec::new();
        // Encode a Hello the way a client would, through a connection.
        let mut buf = Vec::new();
        artm_proto::PostcardCodec.encode(&hello(), &mut buf).unwrap();
        let header = FrameHeader::new(u32::try_from(buf.len()).unwrap(), Codec::Postcard);
        encoded.writer.push(header, &buf);
        encoded.flush_to(&mut wire).unwrap();

        let mut conn = Connection::new(AnyCodec::default());
        let mut got = None;
        for chunk in wire.chunks(3) {
            conn.feed(chunk);
            if let Some(msg) = conn.next_request().unwrap() {
                got = Some(msg);
            }
        }
        match got.expect("the whole Hello arrived eventually") {
            ClientMsg::Hello { proto_major, proto_minor, .. } => {
                assert_eq!(proto_major, PROTO_MAJOR);
                assert_eq!(proto_minor, PROTO_MINOR);
            }
            other => panic!("expected a Hello, got {other:?}"),
        }
    }

    #[test]
    fn a_frame_in_a_codec_this_connection_did_not_negotiate_is_a_protocol_error() {
        let mut conn = Connection::new(AnyCodec::default());
        assert_eq!(conn.codec_id(), Codec::Postcard);
        // A header claiming JSON over a postcard connection.
        let payload = b"{}";
        let header = FrameHeader::new(u32::try_from(payload.len()).unwrap(), Codec::Json);
        let mut bytes = header.encode().to_vec();
        bytes.extend_from_slice(payload);
        conn.feed(&bytes);
        let err = conn.next_request().expect_err("a mixed-codec stream is refused");
        assert!(err.to_string().contains("negotiated"), "{err}");
    }

    /// Backpressure is a drop and a resync, not an error and not growth.
    #[test]
    fn a_client_that_stops_reading_loses_its_queue_rather_than_growing_it() {
        let mut conn = Connection::new(AnyCodec::default());
        let big = DaemonMsg::Passthrough {
            pane: <artm_core::PaneId as artm_core::Key>::from_parts(0, 1),
            bytes: vec![0u8; 512 * 1024],
        };
        let mut dropped = false;
        for _ in 0..32 {
            if conn.queue(&big).unwrap() == Queued::Dropped {
                dropped = true;
                break;
            }
        }
        assert!(dropped, "the budget must bite before 16 MiB is queued");
        assert!(conn.needs_resync(), "a dropped queue owes a snapshot");
        assert!(
            conn.queued_bytes() <= 4 * 1024 * 1024,
            "the queue was {} bytes after the drop",
            conn.queued_bytes()
        );
        conn.clear_resync();
        assert!(!conn.needs_resync());
    }

    #[test]
    fn adopting_a_codec_the_build_does_not_have_is_refused_by_name() {
        let mut conn = Connection::new(AnyCodec::default());
        // Postcard is always available; JSON is behind a feature, so one of
        // these two assertions holds whichever way the build was configured.
        match conn.adopt(Codec::Json) {
            Ok(()) => assert_eq!(conn.codec_id(), Codec::Json),
            Err(e) => assert!(e.to_string().contains("built with"), "{e}"),
        }
        conn.adopt(Codec::Postcard).expect("postcard is not optional");
        assert_eq!(conn.codec_id(), Codec::Postcard);
    }
}
