# artm-proto

Client/daemon wire protocol: messages, framing, codecs and the event envelope.

**Current state: implemented, pinned, post-pivot — and spoken over a real
socket.** Every type, codec and state machine the protocol needs exists and is
tested, including golden byte-level tests. It is also **in use**: `artmd` binds
the socket and serves it, `artm` speaks it, and
[`crates/artmd/tests/socket.rs`](../artmd/tests/socket.rs) drives the real
client against the real daemon over a real unix socket in 14 tests — one of
which types into a real bash through the real keymap and asserts the echo
arrives as a delta.

This line said "still spoken by nobody" and "no daemon or client uses them yet",
and kept saying it after both ends were built. The claim was load-bearing once:
it is the reason
[ADR-0022](SPEC.md#adr-0022--prune-the-pre-pivot-vocabulary-now-while-nothing-speaks-it)
could delete the pre-pivot vocabulary cheaply. **That window has closed**, which
is the more useful thing for this paragraph to say now — `PROTO_MAJOR` is still
0, so nothing is frozen, but a variant removed today breaks two programs rather
than none.
The protocol's rules and reasoning are in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `msg` | `ClientMsg`, `DaemonMsg`, `Features`, `LayoutOp` and its `required_feature`, `RunAction`, summaries, `ErrorCode`, `TURN_PROTOCOL_RESERVED` | 4 |
| `frame` | `FrameHeader`, `FrameReader`, `FrameWriter`, `FrameFlags`, `FlushState` | 12 |
| `codec` | `PostcardCodec`, `JsonCodec`, `AnyCodec` | 6 |
| `handshake` | Negotiation, `socket_path`, `lock_path`, `SESSION_ENV` | 12 |
| `event` | `Event`, `Payload`, `Reason`, `Subscription`, `EventFilter`, `TopicSet` | 11 |
| `tests/golden.rs` | Byte-level encoding pins | 34 |

**89 tests, all passing** (was 52 before the pruning pass: 43 unit + 9 golden).
`PROTO_MAJOR = 0`, `PROTO_MINOR = 14`.

The minor is at 14 because of `ClientMsg::ReportAgentTokens`,
`ClientMsg::ListAgentTokens` and `DaemonMsg::AgentTokens`, on
`Features::AGENT_TOKENS` (**bit 27**): what each agent has spent, as its
harness counts it — input (cached included), cached, output — so the
dashboard can show it. Tokens and not money, deliberately. A message of its
own rather than a field on `AgentReport`, for the reason minor 11 gives, and
asked for rather than pushed as a `RunEvent`, because a new variant in the event
stream is a decode failure at every subscriber that predates it; a client
re-asks after a state change, which every turn ends in. Minor 13 was
`ListAgentNotes` and `AgentNotes` on bit 26. Both 14 and bit 27 were taken as
the next free numbers on the branch that added them and are to be re-checked
against the central allocation when it merges.

The minor was at 12 because of `DaemonMsg::DetachedBecause`, on
`Features::DETACH_REASON` (**bit 25**): a detach that names what ended the
attachment, now that a session can end *underneath* one — `artmd` ends a session
when its last pane exits. `DetachReason` says either `LastPaneExited { pane,
code, signal }` or `SessionKilled`, and the client prints the pane, its exit
code and that the project ended with it rather than simply vanishing.

An **appended variant** and not a field on `Detached`, for the fifth time in
this file: fields are positional, so a `reason` on `Detached` would be read by
every peer built before minor 12 as the start of the next message. A **bit**,
although the thing it gates says something `Detached` already says, because the
daemon has to be able to end an attachment against a peer that negotiated
nothing — so it sends exactly one of the two per client, chosen by the bit, and
the fallback is the plain message rather than silence. The choice is made per
client in the daemon rather than left to the outbound feature filter, because
that filter *drops* an unnegotiated message, and a peer told nothing would sit
on a session that has gone. **Both bit 25 and minor 12 were handed out before
this branch existed**, which is the second time that has happened and is now the
procedure.
[`artmd`'s SPEC](../artmd/SPEC.md#a-sessions-lifetime-and-the-one-teardown)
has the lifecycle rule itself, including the held state.

The minor was at 11 because of `CheckedAgentReport`, on `Features::REPORT_RULES`
(**bit 24**): the three rules a state report must obey before a reporter artm
did not write can be believed, and a way for one to stop speaking.

A `source` naming the reporter and a `seq` placing this report in that source's
order, so a shim invoked twice cannot replay a state and two shims cannot
silence each other. A `ClaimedIdentity` the daemon is entitled to **contradict**,
because artm forked the process and the pid in the pane is a fact where a
reporter's claim about itself is a belief. And an `AgentClaim` that is either a
state or a `Release` — a reporter saying it is no longer speaking for this run,
which is a different fact from any state and from falling silent.

The third rule is configuration rather than wire: `asserts = "state" | "identity"`
on `[[harness]]` says what a reporter is **allowed to assert**, and the daemon
refuses a state from the identity tier while keeping the label and note it
carried. `--derived` could not express that — a `Confidence::Medium` state is
still a state.

A **message** and not four fields on `AgentReport`, for the reason three
features before it became messages: minor 5 ships that struct under
`AGENT_STATE`, and a peer holding that bit would read a fifth field as the next
one along. Its **own bit** rather than `AGENT_STATE`'s, because a daemon
advertising that bit promised to decode a report and never to check one — what
this bit buys a reporter is not permission to send, it is the knowledge that the
message is being checked. **Bit 24 was handed out before this branch was
started**, which is the procedure bits 21 to 23 paid for.
[ADR-0045](SPEC.md#adr-0045--three-rules-a-state-report-must-obey-and-a-way-to-stop)
argues all of it, including where the sequence number comes from and what
happens when a reporter's counter restarts.

The minor was at 10 because of `ListWorktreeChanges` and `WorktreeChanges`, on
`Features::WORKTREE_CHANGES` (**bit 23**): whether an agent has actually done
anything in the worktree it is working in. Four things about it are decisions
rather than details.

It is a **message** and not two fields on `WorktreeSummary`, which is what was
tried first. Minor 7 already ships `WorktreeList` under `WORKTREE_ADMIN`, so a
peer advertising that bit has promised to decode a shape with no room in it, and
under postcard a field cannot be gated at all — an old client would read a
changes count as somebody's `in_use_by` and be told nothing was wrong.
`SESSION_PATHS` met the same temptation and declined it the same way.

It is its **own bit** rather than a ride on `WORKTREE_ADMIN`, because answering
it makes the daemon run `git status` on a timer. A deployment that would rather
not pay for that withholds exactly this, and the listing keeps working and says
nothing about changes — which is what an unknown looks like everywhere else here.

**The bit is 23, the minor is 10, and neither number was derived from the
tree.** This was written as bit 21 and minor 9, both of which were free when it
was written and both of which were taken before it merged — 21 by the restart,
9 by the windows below. Each number is permanent on the wire and each collision
compiles silently, so the rule that comes out of both is the same: **a bit and a
minor are assigned centrally, in merge order, and never read off a base that is
about to move.** `feature_bits_keep_their_values` walks every named bit and
asserts that none intersects one before it and that their union is `all()`,
which is the only check that would have caught either.

A worktree nobody has sampled is **absent from the list**, which is the only way
this protocol says "unknown". A sampled worktree with nothing in it is present
with zeros, because that is a different fact, and the client says something
different about each.

The minor was at 9 because of the **window vocabulary**: `LayoutOp::NewWindow`,
`SelectWindow`, `CycleWindow { delta }` and `CloseWindow`, on `Features::TABS`
(**bit 22**). They are appended variants of an existing field's type rather than
a message family, argued in
[SPEC.md](SPEC.md#windows-extend-layoutop-rather-than-a-new-message-family);
`ClientMsg::SetLayout` stays ungated and declares the bit from the *value* of
its `op`, which is the mechanism the restart below introduced and the third
field to use it — a flag, an action and now an op. So the eight pane ops still
work against a peer that offers nothing. The bit is **22 and not 21** because
the restart took 21 first: `bitflags` will happily define two names for one
value and every other assertion in `feature_bits_keep_their_values` passes when
it does, so that test now also asserts that no two named bits intersect.

The minor was at 8 because of **`RunAction::Restart`**, on `Features::RUN_RESTART`
(bit 21). It is the first thing in this protocol gated by the *value of a field*
rather than by the identity of a message: a `RunAction` rides `RunControl`, which
is ungated and must stay so — interrupting a run has to work against a peer that
offers nothing — so `ClientMsg::required_feature` returns the bit for
`RunControl { action: Restart }` and `None` for the other three rungs. That is
not a new mechanism; it is `Attach { passthrough: true }`'s, which has required
bit 5 by field value since the handshake was written.
`only_the_restart_rung_of_a_run_control_rides_a_feature_bit` pins both halves,
because over-gating breaks a baseline client's `^C` and under-gating hands an
old daemon a tag it reads as something else.

There is deliberately **no `Cancel` beside it**, and the argument is in
[SPEC.md](SPEC.md#runrestart-and-runcancel). The short version: cancelling a
turn means telling a turn loop to drop the decision it is executing, that loop
lives in the agent's own process, and the only thing a daemon can say to a
process is a signal — which is `Interrupt` already.

**Scrollback did not move the minor at all**, which is the point worth noting
about it: a window of a pane's history is an ordinary `DaemonMsg::Snapshot`
whose `region.top` is negative, gated by the `SCROLLBACK` bit that already
existed, with no variant appended and no field added. The daemon serves it and
the client draws it as of 2026-12-13. See
[SPEC.md](SPEC.md#scrollback-rides-snapshot-and-spends-nothing) for why a new
message behind a new bit — the obvious shape, and what this crate's own notes
predicted — was the wrong one.

The minor was at 7 for the worktree vocabulary and at 6 for a removal — both
recorded on `PROTO_MINOR`'s own documentation.

The minor was at 5 because of the **agent vocabulary**: `ReportAgentState`,
`ListAgents`, `AgentList` and `SpawnHarness`, on `Features::AGENT_STATE` (bit
18) and `Features::HARNESS_SPAWN` (bit 19), plus `Reason::HarnessReported`
appended beside `ModelAsked`. It is what lets a harness artm did not write say
what it is doing — and what makes sure a reported state can never be mistaken
for an observed one. [ADR-0036](SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one)
argues the whole of it, including why these bits are 18 and 19 rather than any
of the eight the turn protocol still holds, and why `AGENT_ENV`'s token names a
pane where a `PaneId` cannot.

The minor was at 4 because `ListSessionPaths` and `SessionPaths` were appended
behind `Features::SESSION_PATHS` — bit 17, the next one up from
`PROVIDER_CHECK` and still clear of the reserved range. They carry one fact the
client could not otherwise have: the directory each session's shell is in,
which is what its spaces pane labels a session by. It is a message rather than
a field on `SessionSummary` because under postcard a new field is exactly as
breaking as an inserted variant, and a field cannot be feature-gated.
`feature_bits_keep_their_values` now pins ten bits and `Features::all()` as
`0x3_00ff`.

The minor was at 3 because `CheckProvider` and `ProviderStatus` were appended
behind `Features::PROVIDER_CHECK`, which is the **first bit taken from above the
turn protocol's reserved range** — bit 16, not bit 8, because 8..=15 are
promised to messages that do not exist yet and a promise kept only while
nothing wants the bits is not a promise. The five-step rule in
`msg::TURN_PROTOCOL_RESERVED` was followed as written: appended, next free bit
outside the range, `required_feature` arm, a golden for the bit and the tags,
minor bumped — the same five steps the `SESSION_PATHS` pass above followed,
which is the point of writing them down.

The minor was at 2 because `Reason::ModelAsked` was appended when the daemon was
built: `Reason` could not state the commonest cause of `AwaitingInput`, which
after the pivot is the model calling `ask_user` rather than anything the shell
did. An append is the one safe edit to an enum here, and the golden tests are
what made it deliberate — `every_reason_variant_keeps_its_tag` pins the count,
and the exhaustive `match` beside it is a compile error until somebody has read
the procedure. `hello_is_pinned` also stopped interpolating `PROTO_MINOR` into
its expected bytes: what it pins is the layout, and the minor version is a value
carried inside it, so an additive change was failing a test whose message told
the reader to make the change additive.

The pruning pass itself did **not** bump the minor, because it was a break and
not an addition. See ADR-0022.

## What was pruned

The pivot (`e4b8176`) stopped artm driving other agents' CLIs and made artm the
harness. `artm-proto` was not touched by it, so until this pass it still carried
`RunControl::ReloadRules` for deleted classifier rules, `Restart` for a process
artm no longer launches (**that one is back**, with a referent: a harness is a
process again, the daemon starts it from `[[harness]]`, and a restart re-runs
that entry rather than an argv a client handed over), `harness: String` on four
messages, a
`Reason::Rule { name, priority, matched }` describing a regex match,
`StateFlapping` reporting contradictory rules, and whole `Harness*`, `McpServer*`
and `Cache*` event families whose owners the pivot deleted and whose config
sections `artm-config`'s version-2 schema now *refuses*.

All of it is gone, with a variant-by-variant table of what and why in
[SPEC.md](SPEC.md#adr-0022--prune-the-pre-pivot-vocabulary-now-while-nothing-speaks-it).
One variant was added: `Reason::FramingLost`, which is the single case
`artm_core` keeps `TaskState::Unknown` alive for, and which nothing else could
have explained once `Rule` and `Flapping` went.

Removing a variant from the middle of an enum renumbers every variant after it.
That is what the golden tests exist to catch, and they caught it; the new bytes
are recorded rather than the assertions loosened.

## What the tests pin down

The goldens no longer *sample* the wire format, which was the gap this pass
closed. Before it, nine goldens covered five whole messages and eight feature
bits — `RunAction`, `LayoutOp`, `ScrollTarget`, `HelloError`, `ErrorCode`,
`Codec`, `Reason`, `RunEvent`, `Payload` and `TopicSet` were entirely unpinned,
and so were the frame header layout and the socket path shape that the root
`SPEC.md` promises to freeze at 1.0.

Now **every variant tag of every wire enum** is pinned, each list followed by a
wildcard-free `match` so that adding a variant is a compile error in the golden
file before it can be a silent wire change anywhere:
`every_client_msg_variant_keeps_its_tag` (18 variants),
`every_daemon_msg_variant_keeps_its_tag` (15),
`every_payload_variant_keeps_its_tag` (19), and the same for `RunAction`,
`LayoutOp`, `ScrollTarget`, `HelloError`, `ErrorCode`, `Codec`, `Reason` and
`RunEvent`.

`artm-core`'s four task types are pinned here too —
`every_task_state_variant_keeps_its_tag`, `every_confidence_variant_keeps_its_tag`,
`every_outcome_class_variant_keeps_its_tag`, `every_urgency_variant_keeps_its_tag`
— because this crate is what puts them on a socket, and `artm-core` could
otherwise renumber them without anything noticing they were wire.

Whole-message encodings, which catch a reordered or retyped *field* as well as a
renumbered variant: `hello_is_pinned`, `input_is_pinned`, `attach_is_pinned`,
`spawn_run_is_pinned`, `pong_is_pinned`, `pane_exit_is_pinned`,
`a_state_change_event_is_pinned`.

Bit values, which are read as a *different capability* rather than as an error
when renumbered: `feature_bits_keep_their_values`, `topic_bits_keep_their_values`,
`frame_flag_bits_keep_their_values`, and
`the_turn_protocols_reserved_bits_are_still_unallocated`.

The other two things the root `SPEC.md` freezes at 1.0, previously unpinned:
`the_frame_header_layout_is_pinned` and `the_socket_path_shape_is_pinned`.

Negotiation, both halves:
`a_peer_that_did_not_negotiate_a_bit_is_never_sent_a_message_that_rides_it`
checks every message against every bit — a peer that withheld a bit is refused
exactly the messages riding it and no others — while `gated_messages_declare_their_feature`
and `negotiated_features_are_the_intersection` check the declaration side, and
`asking_for_a_topic_still_requires_the_events_bit` checks that no arrangement of
topic bits smuggles an event stream past the feature gating it.
`an_unknown_variant_tag_is_an_error_rather_than_being_skipped` is the postcard
consequence the whole rule follows from.

Framing is tested for the conditions a non-blocking socket actually produces:
`byte_at_a_time_feeding_produces_the_same_frames`,
`random_chunk_sizes_produce_the_same_frames`,
`writer_handles_short_writes_without_losing_position`,
`writer_resumes_after_would_block`.

Backpressure: `budget_overflow_is_reported_rather_than_grown_into`,
`dropping_the_queue_requests_a_resync`,
`dropping_the_queue_preserves_a_partially_written_frame`,
`urgent_frames_jump_the_queue`.

Those four are still the framing layer's whole story, and `SPEC.md` now says so
in those words: *drop the queue and resync* is what a byte queue with no state
behind it can do, not the daemon's answer to a slow client. The daemon's answer
is a per-client delta baseline committed on send
([artmd](../artmd/README.md#a-slow-client-is-coalesced-not-resynced)), and the
one thing this crate grew for it is **`DaemonMsg::approx_len`**: a size estimate
for a budget that is spent before a message is encoded. It is explicitly not a
wire fact — a reader still bounds a frame by its header's `len` and by
`MAX_PAYLOAD`, both exact — which is why it is a plain method with no golden
bytes behind it.

Handshake, in check order: `unauthorized_peers_are_refused_before_anything_else_is_checked`,
`a_bad_magic_is_refused`, `a_non_hello_first_message_is_refused`,
`a_major_mismatch_is_refused_even_though_the_path_should_prevent_it`,
`a_minor_version_ahead_of_ours_is_clamped_not_refused`,
`a_shutting_down_daemon_refuses_new_clients`,
`finish_turns_a_refusal_into_an_actionable_message`.

Events: `state_changes_are_never_droppable`,
`monitoring_subscription_excludes_frames_and_metrics`,
`every_payload_maps_to_exactly_one_topic`,
`every_topic_except_frames_is_claimed_by_some_payload`,
`only_framing_loss_can_explain_an_unknown_state`.

## Known gaps

- **Two things speak it, which is how the awkward parts got found.** `artmd`
  and `artm` exchange every message here over a real unix socket, and
  `artm-agent` is a third client for the reporting half. `FrameReader`,
  `FrameWriter`, `LayoutOp`, `RunAction` and `Subscription` all have consumers.
  What that found: a `PaneId` is ambiguous outside its session (hence
  `AGENT_ENV`'s token), and a reply a client never negotiated the bit for is
  dropped by the delivery filter rather than refused — which is why
  `FeatureNotNegotiated` exists.
- **The turn-level messages are deliberately missing.** There is no message for
  dispatching a turn, reporting a `TurnOutcome`, listing detached jobs or
  negotiating the shell lease — the vocabulary
  [artm-shell](../artm-shell/README.md) already has. That is a deferral, not an
  oversight. `artm_provider::Decision` has since landed, so the *payload* types
  now largely exist; what does not is a run state machine in `artm-run` saying
  which message answers which, what supersedes what, and how a refusal becomes a
  retry — which is the part a protocol actually is. Specifying it now would mean
  guessing and then rewriting. What is reserved instead is the space —
  `Features` and `TopicSet` bits 8..=15 — plus a five-step rule for spending it,
  in
  [ADR-0023](SPEC.md#adr-0023--reserve-the-turn-protocols-bits-without-designing-its-messages).
- `SpawnHarness` carries a harness name, a label and a branch, and no per-agent
  provider or ceiling overrides; those come from the resolved config and from
  the agent's own process. Adding one means a new gated variant rather than a
  new field, because under postcard a new field is as breaking as an inserted
  variant. (`SpawnRun` is still in the vocabulary and is refused by every
  daemon: see
  [ADR-0038](../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat).)
- `Reason` cannot yet express a state change that came from the *model's*
  decision rather than from an observation of the shell —
  `artm_provider::RefusalKind`'s safety refusal, `max_tokens` truncation and the
  rest. Same deferral, same reason: `Reason` is a field rather than a message,
  so appending to it is a wire break and has to ride a gated turn message.
- Carrying the turn vocabulary will mean either `artm-proto` depending on
  `artm-shell` and `artm-provider`, or the shared types moving down into
  `artm-core` as `TaskState` already has. The SPEC argues the second is right
  but does not make the change, because `artm-core` is not this crate's.
