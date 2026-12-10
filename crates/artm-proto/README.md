# artm-proto

Client/daemon wire protocol: messages, framing, codecs and the event envelope.

**Current state: implemented and pinned, but spoken by nobody.** Every type,
codec and state machine the protocol needs exists and is tested, including
golden byte-level tests. No daemon or client uses them yet — see
[artmd](../artmd/SPEC.md) and [artm](../artm/SPEC.md). The protocol's rules and
reasoning are in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `msg` | `ClientMsg`, `DaemonMsg`, `Features`, `LayoutOp`, `RunAction`, summaries, `ErrorCode` | 4 |
| `frame` | `FrameHeader`, `FrameReader`, `FrameWriter`, `FrameFlags`, `FlushState` | 12 |
| `codec` | `PostcardCodec`, `JsonCodec`, `AnyCodec` | 6 |
| `handshake` | Negotiation, `socket_path`, `lock_path` | 12 |
| `event` | `Event`, `Payload`, `Subscription`, `EventFilter`, `TopicSet` | 9 |
| `tests/golden.rs` | Byte-level encoding pins | 9 |

52 tests, all passing. `PROTO_MAJOR = 0`, `PROTO_MINOR = 1`.

## What the tests pin down

The golden tests are the ones that will keep the protocol honest over time:
`hello_is_pinned`, `input_is_pinned`, `attach_is_pinned`, `pong_is_pinned`,
`pane_exit_is_pinned`, `handshake_variants_keep_their_tags`,
`list_sessions_is_a_single_tag_byte`, `feature_bits_keep_their_values`, and
`an_unknown_variant_tag_is_an_error_rather_than_being_skipped` — which is the
postcard consequence the whole feature-gating rule follows from.

Framing is tested for the conditions a non-blocking socket actually produces:
`byte_at_a_time_feeding_produces_the_same_frames`,
`random_chunk_sizes_produce_the_same_frames`,
`writer_handles_short_writes_without_losing_position`,
`writer_resumes_after_would_block`.

Backpressure: `budget_overflow_is_reported_rather_than_grown_into`,
`dropping_the_queue_requests_a_resync`,
`dropping_the_queue_preserves_a_partially_written_frame`,
`urgent_frames_jump_the_queue`.

Handshake, in check order: `unauthorized_peers_are_refused_before_anything_else_is_checked`,
`a_bad_magic_is_refused`, `a_non_hello_first_message_is_refused`,
`a_major_mismatch_is_refused_even_though_the_path_should_prevent_it`,
`a_minor_version_ahead_of_ours_is_clamped_not_refused`,
`a_shutting_down_daemon_refuses_new_clients`,
`finish_turns_a_refusal_into_an_actionable_message`.

Events: `state_changes_are_never_droppable`,
`monitoring_subscription_excludes_frames_and_metrics`,
`every_payload_maps_to_exactly_one_topic`.

## Known gaps

- `FrameReader`, `FrameWriter`, `LayoutOp`, `RunAction` and `Subscription` have
  no consumer outside this crate. The protocol is complete; nothing speaks it.
- `thiserror` is declared and unused.
