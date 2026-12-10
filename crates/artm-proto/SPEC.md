# artm-proto — specification

**Status: to-be.** The client/daemon wire protocol, normatively. For what exists
today, see [README.md](README.md).

## Scope

Messages, framing, codecs, the handshake, and the event stream. This crate
performs **no I/O**: `FrameReader` is fed bytes and `FrameWriter` is drained
into a writer, so the framing state machine cannot be caught halfway through a
syscall. That is what makes it correct under non-blocking sockets and trivially
unit-testable.

Current version: `PROTO_MAJOR = 0`, `PROTO_MINOR = 1`.

## ADR-0004 — postcard, not a self-describing format

**Decision.** The default codec is postcard. A JSON codec exists alongside it
and is negotiated per connection.

**Why.** The hot payload is small-integer-heavy cell deltas at up to 60 Hz.
Varint encoding and absent field names win decisively on exactly that shape, and
a protocol that is 3× larger on its hottest path costs real latency on an ssh
link.

**Cost, accepted.** postcard is not self-describing, which has two consequences
the rest of the protocol is built around:

1. **Unknown enum variants cannot be skipped.** A peer receiving an unknown
   variant tag *must* return an error — it cannot step over it. Therefore:

   > **Normative rule.** Every message added to `ClientMsg` or `DaemonMsg` must
   > be gated behind a negotiated [`Features`](#feature-negotiation) bit. A
   > variant appended without a feature bit will be **mis-decoded** by an older
   > peer rather than ignored by it.

   This is the single rule that most constrains changes to this crate. The
   golden tests exist to enforce it: tags are pinned, so adding a variant in the
   middle of an enum breaks a test instead of breaking a deployment.

2. **A hex dump is unreadable.** Hence the JSON codec, selected with
   `ARTM_WIRE=json`, which yields a readable session at no cost to the postcard
   path because the codec is negotiated rather than compiled in.

## The major version lives in the socket path

`socket_path()` embeds `PROTO_MAJOR`. A client built against an incompatible
major version fails at `connect` with "no such file" rather than mis-decoding a
frame ten messages in.

This is defence in depth, not redundancy: the handshake *also* refuses a major
mismatch, and that refusal is tested, but by then bytes have already been sent.
Failing at `connect` is the diagnosis a user can act on.

## Handshake

Order of checks matters and is normative:

1. **Authorisation first.** An unauthorised peer is refused **before anything
   else is examined** — before magic, before version, before codec. A peer that
   should not be talking to this daemon learns nothing about it.
2. Bad magic is refused.
3. A first message that is not `Hello` is refused.
4. A major mismatch is refused.
5. A minor version ahead of ours is **clamped, not refused** — that is what
   makes minor versions additive.
6. A codec the daemon lacks is refused.
7. A daemon that is shutting down refuses new clients rather than accepting them
   into a dying process.

A refusal must convert into an **actionable message**, naming what to do about
it, not a code the user has to look up.

### Feature negotiation

`Features` is a bitflag set: `TRUECOLOR`, `MOUSE_SGR`, `KITTY_KBD`,
`SYNC_OUTPUT`, `EVENTS`, `PASSTHROUGH`, `SCROLLBACK`, `JSON_CODEC`.

The negotiated set is the **intersection** of what both peers offer. Bit values
are permanent — pinned by `feature_bits_keep_their_values` — because they are
exchanged as integers. Each gated message declares which bit it requires, and
that mapping is itself tested against the handshake's gating.

Baseline messages need no feature bit: attaching without passthrough works on a
peer that offers nothing.

## Framing

An 8-byte header, payloads up to 16 MiB, and a channel number per frame
(`CHANNEL_CONTROL = 0`; panes get their own). Requirements:

- Oversized and unknown headers are **rejected**, not clamped.
- A reader fed one byte at a time, or in random chunk sizes, must produce
  **exactly the same frames** as one fed whole frames.
- A writer must survive short writes and `WouldBlock` without losing its
  position mid-frame.
- Empty payloads are valid frames.
- **Urgent frames jump the queue.** A state change the user is waiting on must
  not sit behind a megabyte of queued cell updates.

## Backpressure

The governing requirement: **a stalled client must never grow the daemon's
memory or throttle an agent.**

- Each client has a byte budget. Overflow is **reported, not grown into**.
- On overflow the daemon **drops the queued deltas and requests a resync**: the
  client is then sent an authoritative snapshot
  ([artm-grid](../artm-grid/SPEC.md#deltas-and-snapshots)).
- Dropping the queue **preserves a partially written frame**, because the peer
  has already seen its header and would otherwise desynchronise.

Deltas are therefore lossy and snapshots authoritative — a client can always be
made correct again cheaply, which is what makes dropping safe.

## The event stream

Subscribers receive a **monotonically numbered** stream they can resume from,
and they choose topics **independently of frames**. That split is what makes
monitoring cheap: a status-bar process or `artm dash` watches run state without
ever requesting a cell of terminal content.

- Every payload maps to **exactly one** topic.
- **State changes are never droppable.** Cell deltas and metrics may be
  coalesced or dropped under pressure; a run entering `AwaitingInput` may not.
- Metrics are their own topic so they can be declined outright.
- Filters narrow by run and by session; a run filter must not hide
  daemon-level events, and an empty filter matches everything.
- The default subscription is a coalesced monitoring feed — the cheap thing by
  default.

## Open decisions

- `thiserror` is a declared dependency and unused; this crate funnels through
  `artm_core::Error`.
- `PROTO_MAJOR` is still 0, so nothing here is frozen yet. Every pinned tag and
  feature bit becomes permanent at 1.0, and the golden tests are what will make
  that promise keepable.
