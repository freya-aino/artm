//! The seam between artm-core, artm-grid and artm-proto.
//!
//! Each of those three crates tests itself thoroughly, and none of them can test
//! the thing this file tests: that they agree. artm-grid produces a `GridDelta`,
//! artm-proto carries it, and artm-grid on the other side applies it. Every one
//! of those steps is covered by a unit test in its own crate against types it
//! defines itself, which is exactly the blind spot -- a crate cannot notice that
//! it has started using a *different* `Size` from its neighbour, because from the
//! inside both compile.
//!
//! ADR-0005 (transport grid deltas, not raw terminal bytes) rests on the claim
//! that "producing and applying a delta go through the same primitives in this
//! crate, [so] the two cannot disagree about what a delta means". ADR-0004
//! (postcard, not a self-describing format) rests on the claim that an additive
//! change must be gated behind a feature bit, because unknown variants cannot be
//! skipped. Both claims span crates. This is where they get checked.

use artm_core::{Confidence, Region, RunId, Size, TaskState, Urgency};
use artm_grid::{Grid, GridDelta, Limits, Snapshot};
use artm_proto::{MessageCodec, PostcardCodec, Reason, RunEvent};

/// A small screen, chosen so a failure prints a diff a person can read rather
/// than two pages of blank cells.
const SCREEN: Size = Size::new(20, 4);

fn fresh(size: Size) -> Grid {
    Grid::new(size, Limits::default())
}

fn roundtrip<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let codec = PostcardCodec;
    let mut bytes = Vec::new();
    codec.encode(value, &mut bytes).expect("encode");
    codec.decode(&bytes).expect("decode")
}

#[test]
fn a_grid_delta_survives_the_wire_and_reproduces_the_producers_screen() {
    // The daemon's grid: fed real terminal bytes, including a control sequence,
    // so the delta is not merely a row of printable characters.
    let mut daemon = fresh(SCREEN);
    daemon.feed(b"hello\r\nworld\x1b[1mbold\x1b[0m");
    let delta = daemon.take_delta();
    assert!(
        !delta.is_empty(),
        "feeding bytes produced no ops at all; either the grid stopped recording \
         damage or this test's input stopped reaching it"
    );

    // The wire. Encoding and decoding go through the same codec the daemon uses
    // for its control channel, not through a convenient serde_json detour,
    // because postcard's non-self-describing format is the half with teeth.
    let delta: GridDelta = roundtrip(&delta);

    // The client's grid: same size, fed only the delta.
    let mut client = fresh(SCREEN);
    client.apply(&delta).expect("a delta from an equal-sized grid must apply");

    let region = Region::viewport(SCREEN);
    assert_eq!(
        client.snapshot(region),
        daemon.snapshot(region),
        "the client's screen diverged from the daemon's after one delta; this is \
         the exact failure ADR-0005 claims cannot happen"
    );
}

#[test]
fn a_snapshot_survives_the_wire_byte_for_byte() {
    // Snapshots are the authoritative half of the protocol: deltas may be
    // dropped under backpressure, and a snapshot is what re-establishes truth.
    // If a snapshot does not survive the codec exactly, resynchronisation is
    // itself a source of divergence and the whole backpressure design is unsound.
    let mut daemon = fresh(SCREEN);
    daemon.feed(b"the authoritative half\r\nof the protocol");

    let region = Region::viewport(SCREEN);
    let snapshot = daemon.snapshot(region);
    let decoded: Snapshot = roundtrip(&snapshot);

    assert_eq!(decoded, snapshot, "a snapshot did not survive postcard unchanged");
}

#[test]
fn the_task_state_on_the_wire_is_cores_task_state_and_not_a_copy_of_it() {
    // artm-core owns the task-state vocabulary; artm-proto's RunEvent carries it.
    // Writing the event with a value constructed from artm_core and reading the
    // same value back out is what makes "one type" an enforced fact rather than
    // a convention: the day someone defines a local TaskState in artm-proto to
    // avoid a dependency, this stops compiling.
    let event = RunEvent::StateChanged {
        run: RunId::from_raw(1).expect("1 is a valid packed id"),
        from: TaskState::Working,
        to: TaskState::AwaitingInput,
        confidence: Confidence::Certain,
        reason: Reason::Quiescence { idle_ms: 4_000 },
        duration_in_prev_ms: 12_345,
        urgency: Urgency::High,
    };

    let decoded: RunEvent = roundtrip(&event);
    assert_eq!(decoded, event);

    // And the state that came back off the wire is comparable to a core value,
    // which is the point.
    let RunEvent::StateChanged { to, .. } = decoded else {
        panic!("a StateChanged encoded as some other variant");
    };
    assert_eq!(
        to,
        TaskState::AwaitingInput,
        "AwaitingInput is the state the whole product exists to surface; if it \
         does not survive the wire, nothing downstream can act on it"
    );
}

#[test]
fn every_task_state_variant_survives_the_wire_at_its_own_discriminant() {
    // postcard encodes an enum as a varint discriminant and nothing else: no
    // names, no length prefix, no way for a decoder to skip a variant it does not
    // know. The practical consequence is that inserting a variant in the MIDDLE
    // of TaskState silently renumbers every variant after it, and an old peer
    // will cheerfully decode `Failed` as `Killed`. That is not a compile error
    // anywhere, which is why it needs a test.
    //
    // This list is written out by hand on purpose. If a variant is added, this
    // test fails to compile at the match below, and whoever adds it has to come
    // here, append to the end, and in doing so notice that insertion in the
    // middle is a wire-breaking change requiring a Features bit (ADR-0004).
    let all = [
        TaskState::Starting,
        TaskState::Working,
        TaskState::Idle,
        TaskState::AwaitingInput,
        TaskState::Stalled,
        TaskState::Finished,
        TaskState::Failed,
        TaskState::Killed,
        TaskState::Unknown,
    ];

    // Exhaustiveness: this match has no wildcard arm, so a new variant breaks
    // the build here rather than quietly going untested.
    for state in all {
        match state {
            TaskState::Starting
            | TaskState::Working
            | TaskState::Idle
            | TaskState::AwaitingInput
            | TaskState::Stalled
            | TaskState::Finished
            | TaskState::Failed
            | TaskState::Killed
            | TaskState::Unknown => {}
        }
        assert_eq!(roundtrip(&state), state, "{state:?} did not survive the wire");
    }

    // Distinct variants must not collide on the wire. A collision would mean two
    // states are indistinguishable to a peer.
    let codec = PostcardCodec;
    let mut encodings = Vec::new();
    for state in all {
        let mut bytes = Vec::new();
        codec.encode(&state, &mut bytes).expect("encode");
        assert!(
            !encodings.contains(&bytes),
            "{state:?} encodes to the same bytes as an earlier variant"
        );
        encodings.push(bytes);
    }
}

#[test]
fn a_delta_for_a_larger_screen_degrades_on_a_smaller_client_instead_of_failing() {
    // "Degrading beats disconnecting": a client may be a different size than the
    // delta's producer, and artm-grid's `apply` is documented as clipping rather
    // than rejecting. The claim is only worth anything end to end -- a delta that
    // went through the codec, from a genuinely larger grid -- because the failure
    // mode it guards against is a resize race between daemon and client, not a
    // hand-built op list.
    let big = Size::new(60, 10);
    let small = Size::new(10, 3);

    let mut daemon = fresh(big);
    daemon.feed(b"a line long enough to overflow a narrow client by a wide margin");
    let delta: GridDelta = roundtrip(&daemon.take_delta());

    let mut client = fresh(small);
    client
        .apply(&delta)
        .expect("an oversized delta must clip, not error; see artm-grid Grid::apply");

    // The client keeps its own geometry; it does not get resized by a peer's
    // delta ops for rows it does not have.
    let snapshot = client.snapshot(Region::viewport(small));
    assert_eq!(snapshot.size, small, "the client's size was changed by a peer's delta");
    assert_eq!(snapshot.rows.len(), small.rows as usize);
}
