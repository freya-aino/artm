//! Framing.
//!
//! Neither of the two types here performs I/O: [`FrameReader`] is fed bytes and
//! [`FrameWriter`] is drained into a writer. That makes them trivially
//! unit-testable and, more importantly, correct under non-blocking sockets — the
//! state machine cannot be caught halfway through a syscall.

use std::collections::VecDeque;
use std::io::Write;

use artm_core::{Error, Result};

/// `u32 len | u8 codec | u8 flags | u16 channel`, little-endian.
pub const HEADER_LEN: usize = 8;

/// Hard cap on one frame's payload.
///
/// A snapshot of a very large pane is the biggest legitimate frame; 16 MiB is
/// far above that, so exceeding it means corruption or a hostile peer.
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

/// Which serialization a frame's payload uses.
///
/// Per-frame rather than per-connection, so `artm debug tap` can read a session
/// in JSON while the attached client keeps using postcard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Codec {
    #[default]
    Postcard = 0,
    Json = 1,
}

impl Codec {
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Postcard),
            1 => Some(Self::Json),
            _ => None,
        }
    }
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct FrameFlags: u8 {
        const COMPRESSED = 1 << 0;
        /// This frame is a fragment; more follow on the same channel.
        const MORE       = 1 << 1;
        /// Deliver ahead of queued frames. Used for interrupts.
        const URGENT     = 1 << 2;
    }
}

/// Channel 0 carries control messages; other channels are per-pane streams.
pub const CHANNEL_CONTROL: u16 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub len: u32,
    pub codec: Codec,
    pub flags: FrameFlags,
    pub channel: u16,
}

impl FrameHeader {
    #[must_use]
    pub fn new(len: u32, codec: Codec) -> Self {
        Self { len, codec, flags: FrameFlags::empty(), channel: CHANNEL_CONTROL }
    }

    #[must_use]
    pub fn encode(self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..4].copy_from_slice(&self.len.to_le_bytes());
        out[4] = self.codec as u8;
        out[5] = self.flags.bits();
        out[6..8].copy_from_slice(&self.channel.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN {
            return Err(Error::protocol("short header"));
        }
        let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if len as usize > MAX_PAYLOAD {
            return Err(Error::protocol(format!(
                "frame of {len} bytes exceeds the {MAX_PAYLOAD} cap"
            )));
        }
        let codec = Codec::from_u8(bytes[4])
            .ok_or_else(|| Error::protocol(format!("unknown codec {}", bytes[4])))?;
        Ok(Self {
            len,
            codec,
            flags: FrameFlags::from_bits_truncate(bytes[5]),
            channel: u16::from_le_bytes([bytes[6], bytes[7]]),
        })
    }
}

/// Accumulates bytes and yields whole frames.
#[derive(Debug, Default)]
pub struct FrameReader {
    buf: Vec<u8>,
    /// How far into `buf` has been consumed. Compacted lazily so a busy
    /// connection does not memmove on every frame.
    head: usize,
}

impl FrameReader {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add bytes just read from the socket.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes held but not yet forming a whole frame.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.head
    }

    /// Pop the next complete frame, if one is buffered.
    ///
    /// `Ok(None)` means "need more bytes", which is the normal case on a partial
    /// read and must never be treated as an error.
    pub fn next_frame(&mut self) -> Result<Option<(FrameHeader, Vec<u8>)>> {
        if self.buffered() < HEADER_LEN {
            self.compact();
            return Ok(None);
        }
        let header = FrameHeader::decode(&self.buf[self.head..self.head + HEADER_LEN])?;
        let total = HEADER_LEN + header.len as usize;
        if self.buffered() < total {
            self.compact();
            return Ok(None);
        }
        let start = self.head + HEADER_LEN;
        let payload = self.buf[start..start + header.len as usize].to_vec();
        self.head += total;
        self.compact();
        Ok(Some((header, payload)))
    }

    fn compact(&mut self) {
        // Only pay for the memmove once the dead prefix is substantial.
        if self.head > 0 && (self.head == self.buf.len() || self.head >= 64 * 1024) {
            self.buf.drain(..self.head);
            self.head = 0;
        }
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.head = 0;
    }
}

/// What a flush accomplished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushState {
    /// Nothing left queued.
    Drained,
    /// The socket is full; re-arm `EPOLLOUT` and try again on writability.
    WouldBlock,
}

/// What queueing a frame did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushResult {
    Queued,
    /// The budget is exceeded. Output paths respond by dropping deltas and
    /// resyncing; input paths treat it as a hard error.
    Overflow,
}

/// A bounded outbound queue.
///
/// The bound is the whole point: a client that stops reading — suspended, or on a
/// stalled ssh link — must not be able to grow the daemon's memory without limit
/// or apply backpressure to the agent producing the output.
#[derive(Debug)]
pub struct FrameWriter {
    queue: VecDeque<Vec<u8>>,
    /// Bytes of `queue.front()` already written.
    cursor: usize,
    queued: usize,
    budget: usize,
    /// True once a frame has been dropped, so the next opportunity sends a
    /// snapshot instead of continuing an incoherent delta stream.
    needs_resync: bool,
}

impl Default for FrameWriter {
    fn default() -> Self {
        Self::new(4 * 1024 * 1024)
    }
}

impl FrameWriter {
    #[must_use]
    pub fn new(budget: usize) -> Self {
        Self { queue: VecDeque::new(), cursor: 0, queued: 0, budget, needs_resync: false }
    }

    #[must_use]
    pub const fn queued_bytes(&self) -> usize {
        self.queued
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Whether the socket should be watched for writability.
    #[must_use]
    pub fn wants_write(&self) -> bool {
        !self.queue.is_empty()
    }

    #[must_use]
    pub const fn needs_resync(&self) -> bool {
        self.needs_resync
    }

    pub fn clear_resync(&mut self) {
        self.needs_resync = false;
    }

    /// Queue a frame, refusing it if that would exceed the budget.
    pub fn push(&mut self, header: FrameHeader, payload: &[u8]) -> PushResult {
        let total = HEADER_LEN + payload.len();
        if self.queued + total > self.budget {
            return PushResult::Overflow;
        }
        let mut frame = Vec::with_capacity(total);
        frame.extend_from_slice(&header.encode());
        frame.extend_from_slice(payload);
        self.queued += total;
        if header.flags.contains(FrameFlags::URGENT) {
            // Urgent frames jump the queue but never preempt a partially written
            // frame, which would corrupt the stream.
            let at = usize::from(self.cursor > 0);
            self.queue.insert(at, frame);
        } else {
            self.queue.push_back(frame);
        }
        PushResult::Queued
    }

    /// Drop everything queued except a frame already partly written, and mark the
    /// connection as needing a resync.
    ///
    /// This is the backpressure release valve: a slow client degrades to a lower
    /// frame rate rather than consuming unbounded memory, and a snapshot restores
    /// coherence afterwards.
    pub fn drop_queued(&mut self) {
        let keep = if self.cursor > 0 { self.queue.pop_front() } else { None };
        self.queue.clear();
        self.queued = 0;
        if let Some(partial) = keep {
            self.queued = partial.len();
            self.queue.push_back(partial);
        } else {
            self.cursor = 0;
        }
        self.needs_resync = true;
    }

    /// Write as much as the writer accepts.
    ///
    /// Handles short writes and `WouldBlock` without losing position, which is
    /// what makes it safe on a non-blocking socket.
    pub fn flush_to<W: Write>(&mut self, w: &mut W) -> Result<FlushState> {
        while let Some(front) = self.queue.front() {
            let remaining = &front[self.cursor..];
            match w.write(remaining) {
                Ok(0) => return Ok(FlushState::WouldBlock),
                Ok(n) => {
                    self.cursor += n;
                    if self.cursor >= front.len() {
                        let done = self.queue.pop_front().expect("front exists");
                        self.queued -= done.len();
                        self.cursor = 0;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return Ok(FlushState::WouldBlock);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(FlushState::Drained)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(payload: &[u8]) -> Vec<u8> {
        let h = FrameHeader::new(u32::try_from(payload.len()).unwrap(), Codec::Postcard);
        let mut v = h.encode().to_vec();
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn header_roundtrips_every_field() {
        let h = FrameHeader {
            len: 123_456,
            codec: Codec::Json,
            flags: FrameFlags::URGENT | FrameFlags::MORE,
            channel: 4242,
        };
        assert_eq!(FrameHeader::decode(&h.encode()).unwrap(), h);
    }

    #[test]
    fn oversized_and_unknown_headers_are_rejected() {
        let mut bad = FrameHeader::new(0, Codec::Postcard).encode();
        bad[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(FrameHeader::decode(&bad).is_err(), "a frame above the cap must be refused");

        let mut bad_codec = FrameHeader::new(4, Codec::Postcard).encode();
        bad_codec[4] = 99;
        assert!(FrameHeader::decode(&bad_codec).is_err(), "an unknown codec must be refused");

        assert!(FrameHeader::decode(&[0, 1]).is_err(), "a short header must be refused");
    }

    #[test]
    fn reader_yields_frames_and_asks_for_more() {
        let mut r = FrameReader::new();
        assert!(r.next_frame().unwrap().is_none());
        r.feed(&frame(b"hello"));
        r.feed(&frame(b"world"));
        let (h, p) = r.next_frame().unwrap().unwrap();
        assert_eq!(h.len, 5);
        assert_eq!(p, b"hello");
        assert_eq!(r.next_frame().unwrap().unwrap().1, b"world");
        assert!(r.next_frame().unwrap().is_none());
        assert_eq!(r.buffered(), 0);
    }

    /// Partial reads are the normal case on a socket, so this is the behaviour
    /// that matters most.
    #[test]
    fn byte_at_a_time_feeding_produces_the_same_frames() {
        let payloads: Vec<Vec<u8>> =
            vec![b"a".to_vec(), vec![0u8; 500], b"third frame".to_vec(), Vec::new()];
        let mut wire = Vec::new();
        for p in &payloads {
            wire.extend_from_slice(&frame(p));
        }

        let mut r = FrameReader::new();
        let mut got: Vec<Vec<u8>> = Vec::new();
        for byte in &wire {
            r.feed(&[*byte]);
            while let Some((_, p)) = r.next_frame().unwrap() {
                got.push(p);
            }
        }
        assert_eq!(got, payloads, "one byte at a time must decode identically");
    }

    #[test]
    fn random_chunk_sizes_produce_the_same_frames() {
        // `try_from` rather than `as`: the cast lints are on because this
        // project is full of conversions between terminal coordinates and byte
        // counts, and a test that silences one is a test that would not notice
        // the day somebody widens the range past 255.
        let payloads: Vec<Vec<u8>> = (0..20usize)
            .map(|i| vec![u8::try_from(i).expect("0..20 fits in a u8"); i * 37])
            .collect();
        let mut wire = Vec::new();
        for p in &payloads {
            wire.extend_from_slice(&frame(p));
        }

        // A deterministic pseudo-random split, so a failure is reproducible.
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            ((seed >> 16) % 97 + 1) as usize
        };

        let mut r = FrameReader::new();
        let mut got: Vec<Vec<u8>> = Vec::new();
        let mut at = 0;
        while at < wire.len() {
            let n = next().min(wire.len() - at);
            r.feed(&wire[at..at + n]);
            at += n;
            while let Some((_, p)) = r.next_frame().unwrap() {
                got.push(p);
            }
        }
        assert_eq!(got, payloads);
    }

    #[test]
    fn writer_handles_short_writes_without_losing_position() {
        /// A writer that accepts at most three bytes at a time.
        struct Trickle(Vec<u8>);
        impl Write for Trickle {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let n = buf.len().min(3);
                self.0.extend_from_slice(&buf[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut w = FrameWriter::new(1024);
        assert_eq!(
            w.push(FrameHeader::new(11, Codec::Postcard), b"hello world"),
            PushResult::Queued
        );
        let mut sink = Trickle(Vec::new());
        assert_eq!(w.flush_to(&mut sink).unwrap(), FlushState::Drained);
        assert_eq!(&sink.0[HEADER_LEN..], b"hello world");
        assert!(w.is_empty());
        assert_eq!(w.queued_bytes(), 0);
    }

    #[test]
    fn writer_resumes_after_would_block() {
        struct Blocking {
            out: Vec<u8>,
            allow: usize,
        }
        impl Write for Blocking {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.allow == 0 {
                    return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
                }
                let n = buf.len().min(self.allow);
                self.allow -= n;
                self.out.extend_from_slice(&buf[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut w = FrameWriter::new(1024);
        w.push(FrameHeader::new(5, Codec::Postcard), b"abcde");
        let mut sink = Blocking { out: Vec::new(), allow: 4 };
        assert_eq!(w.flush_to(&mut sink).unwrap(), FlushState::WouldBlock);
        assert!(w.wants_write(), "a partially written frame still wants the socket");
        sink.allow = 100;
        assert_eq!(w.flush_to(&mut sink).unwrap(), FlushState::Drained);
        assert_eq!(&sink.out[HEADER_LEN..], b"abcde", "no bytes lost or duplicated");
    }

    #[test]
    fn budget_overflow_is_reported_rather_than_grown_into() {
        let mut w = FrameWriter::new(64);
        assert_eq!(w.push(FrameHeader::new(16, Codec::Postcard), &[0u8; 16]), PushResult::Queued);
        assert_eq!(w.push(FrameHeader::new(16, Codec::Postcard), &[0u8; 16]), PushResult::Queued);
        assert_eq!(
            w.push(FrameHeader::new(64, Codec::Postcard), &[0u8; 64]),
            PushResult::Overflow,
            "the budget must be refused, not exceeded"
        );
        assert!(w.queued_bytes() <= 64);
    }

    #[test]
    fn dropping_the_queue_requests_a_resync() {
        let mut w = FrameWriter::new(1024);
        for _ in 0..5 {
            w.push(FrameHeader::new(8, Codec::Postcard), &[0u8; 8]);
        }
        assert!(!w.needs_resync());
        w.drop_queued();
        assert!(w.is_empty());
        assert_eq!(w.queued_bytes(), 0);
        assert!(w.needs_resync(), "after dropping deltas the client must be resynced");
        w.clear_resync();
        assert!(!w.needs_resync());
    }

    /// Dropping mid-frame would leave the peer reading garbage, so the partially
    /// written frame has to survive.
    #[test]
    fn dropping_the_queue_preserves_a_partially_written_frame() {
        struct Once(Vec<u8>, bool);
        impl Write for Once {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.1 {
                    return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
                }
                self.1 = true;
                self.0.extend_from_slice(&buf[..2]);
                Ok(2)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut w = FrameWriter::new(1024);
        w.push(FrameHeader::new(8, Codec::Postcard), &[1u8; 8]);
        w.push(FrameHeader::new(8, Codec::Postcard), &[2u8; 8]);
        let mut sink = Once(Vec::new(), false);
        assert_eq!(w.flush_to(&mut sink).unwrap(), FlushState::WouldBlock);
        w.drop_queued();
        assert!(!w.is_empty(), "the in-flight frame must be kept to avoid a torn stream");
        assert_eq!(w.queued_bytes(), HEADER_LEN + 8);
    }

    #[test]
    fn urgent_frames_jump_the_queue() {
        let mut w = FrameWriter::new(4096);
        w.push(FrameHeader::new(1, Codec::Postcard), b"a");
        let urgent =
            FrameHeader { len: 1, codec: Codec::Postcard, flags: FrameFlags::URGENT, channel: 0 };
        w.push(urgent, b"u");
        let mut sink = Vec::new();
        w.flush_to(&mut sink).unwrap();
        assert_eq!(sink[HEADER_LEN], b'u', "the urgent frame should be written first");
    }

    #[test]
    fn empty_payloads_are_valid_frames() {
        let mut r = FrameReader::new();
        r.feed(&frame(b""));
        let (h, p) = r.next_frame().unwrap().unwrap();
        assert_eq!(h.len, 0);
        assert!(p.is_empty());
    }
}
