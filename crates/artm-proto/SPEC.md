# artm-proto — specification

**Status: to-be.** The client/daemon wire protocol, normatively. For what exists
today, see [README.md](README.md).

## Scope

Messages, framing, codecs, the handshake, and the event stream. This crate
performs **no I/O**: `FrameReader` is fed bytes and `FrameWriter` is drained
into a writer, so the framing state machine cannot be caught halfway through a
syscall. That is what makes it correct under non-blocking sockets and trivially
unit-testable.

Current version: `PROTO_MAJOR = 0`, `PROTO_MINOR = 12`.

The bump to 10 appends `ClientMsg::ListWorktreeChanges` and
`DaemonMsg::WorktreeChanges` behind `Features::WORKTREE_CHANGES` (**bit 23**) —
see [a new *field* cannot be gated](#a-new-field-cannot-be-gated-so-it-is-never-the-answer)
for why the counts are a message rather than two fields on `WorktreeSummary`,
and [absence as the only way to say "unknown"](#absence-as-the-only-way-to-say-unknown)
for why an unsampled worktree is omitted from the list rather than sent with
zeros.

It was written as the bump to 9, against a base where 9 was free, while the
window operations below were being written as the bump to 9 against the same
base. **The minor and the bit are allocated in merge order, not in the order
branches start**, so "read the current value and add one" is a rule two branches
can both follow into the same number — which is how `WORKTREE_CHANGES` and
`RUN_RESTART` both came to be bit 21, and how this came to be bit 23 while
`TABS` was still in flight for 22. Neither number is derivable from a tree that
is about to move; both are assigned centrally.

The bump to 9 appends four window operations to `LayoutOp` — `NewWindow`,
`SelectWindow`, `CycleWindow { delta }` and `CloseWindow` — behind
`Features::TABS` (**bit 22**), so a session's tabs are something a client can
create, cycle and close. See [below](#windows-extend-layoutop-rather-than-a-new-message-family)
for why they are variants of an existing field's type rather than a message
family of their own, and why that still needs a bit. They wanted bit 21 and the
restart had already taken it; two features on one bit is a mis-negotiation
neither peer can detect, so the allocation is checked by a golden and not by
whoever edits the file next.

The bump to 8 appends `RunAction::Restart` behind `Features::RUN_RESTART`
(bit 21) and declines to append a `Cancel` beside it — see
[`run.restart` and `run.cancel`](#runrestart-and-runcancel), which is also where
the one new thing in the mechanism is argued: a variant on a *field* of an
ungated message, gated by the field's value the way `Attach { passthrough }` is.
The bumps to 5, 6 and 7 are recorded on `PROTO_MINOR` itself: the agent
vocabulary, a removal, and the worktree vocabulary.

The bump to 4 appends `ClientMsg::ListSessionPaths` and
`DaemonMsg::SessionPaths` behind `Features::SESSION_PATHS` (bit 17), so a
client can label a session by the folder its shell is in. A new **field** on
`SessionSummary` would have been the smaller-looking change and the wrong one:
postcard is not self-describing, so a field is as breaking as an inserted
variant and cannot be gated behind a bit. The bump to 3 appended
`CheckProvider` and `ProviderStatus` behind `Features::PROVIDER_CHECK`.

The bump to 2 is the first use of this document's own additive procedure:
`Reason::ModelAsked` was **appended** to `Reason` so that a daemon reporting
`AwaitingInput` can say why. Every other variant of `Reason` names something the
*shell* produced, and after ADR-0030 the state artm exists to surface is set by
a tool call — so without it a daemon would have had to attach a reason it did
not observe. It rides no message of its own, so it needs no feature bit: an old
client decoding a `StateChanged` whose reason is a tag it has never seen fails
on that one event rather than mis-reading it as another reason.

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

   A corollary that is easy to miss: **adding a field to an existing variant is
   exactly as breaking as inserting a variant.** A struct is encoded as its
   fields back to back with nothing between them, so a reader built against the
   old shape reads the new field's bytes as the next field's. The feature-bit
   mechanism gates whole *messages*, so a message that needs to grow grows by
   gaining a sibling variant, not a field. `SpawnRun` is the case this will
   first apply to.

2. **A hex dump is unreadable.** Hence the JSON codec, selected with
   `ARTM_WIRE=json`, which yields a readable session at no cost to the postcard
   path because the codec is negotiated rather than compiled in.

## ADR-0022 — prune the pre-pivot vocabulary now, while nothing speaks it

**Decision.** Remove every message, variant and field whose referent the pivot
deleted, accepting that discriminants after each removal renumber, and record
the resulting bytes in the golden tests rather than loosening them.

**Context.** artm used to *drive* other coding-agent CLIs: it launched them from
declarative harness definitions, brokered MCP servers into them, collected their
caches, and inferred their state from screen bytes using prioritised regex rules
with a flap guard. The pivot (`e4b8176`) deleted all of that. artm **is** the
harness now — it calls a provider, receives a structured turn decision, and runs
the resulting command in a bash shell it framed itself — and `artm_core`'s task
vocabulary was rewritten to match: "These are facts, not guesses."

`artm-proto` was not touched by that pivot. It still carried `RunControl`'s
`ReloadRules` for classifier rules that no longer exist, `Restart` for a foreign
process that is no longer launched, a `harness: String` on four different
messages, a `Reason::Rule { name, priority, matched }` describing a regex match,
`StateFlapping` reporting contradictory rules, and whole `Harness*`, `McpServer*`
and `Cache*` event families with no owner anywhere in the workspace — all three
of those families were also deleted from the config schema by its version-2
rework, which now *refuses* `[mcp]` and `[cache.rule]` rather than ignoring them.

**Why now.** `PROTO_MAJOR` is **0** and the root README's own description of this
crate is "complete; spoken by nobody". No daemon or client speaks a byte of it,
so a renumbering costs nothing today and costs a major version every day after
1.0. **This is the cheap moment, and it does not come again.** Carrying dead
vocabulary forward would mean freezing it: the 1.0 promise is that every variant
tag is permanent, and a tag is permanent whether or not anything ever sends it.

**What was removed, and what replaced it.** Nothing was renamed to look busy; a
concept with no post-pivot mechanism is gone, and a concept whose mechanism
changed kept its name and had its documentation corrected.

| Removed | Why it has no referent |
|---|---|
| `RunAction::ReloadRules` | Classifier rules were deleted with `classify.rs`. |
| `RunAction::Restart` | Assumed a foreign agent process with an argv to re-run. |
| `RunAction::SendText` | A harness "submit convention"; typing into a run's shell is `Input`, governed by the lease. Answering a question is turn protocol. |
| `harness` on `SpawnRun`, `CreateSession`, `PaneSummary`, `RunEvent::Started` | There was no harness to name: artm was the harness. **Partly undone, deliberately** — a harness is a process again, so `AgentSummary.harness` and `SpawnHarness.harness` name one, and `[[harness]]` in the configuration is where the name comes from. The four fields above stay gone: a name on a `CreateSession` or a `RunEvent::Started` would be a field on a message that has no business carrying it, and the removal table's argument — a concept with no mechanism is gone — now cuts the other way for the two that do. See [ADR-0036](#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one). |
| `SpawnRun::extra_args` | Argv passthrough to a CLI artm no longer launches. |
| `Reason::Rule` | A named regex rule and the text it matched on. |
| `Reason::Flapping`, `RunEvent::StateFlapping` | The flap guard existed because rules contradicted each other. Facts do not flap. |
| `Reason::McpUnavailable`, `Payload::McpServer*` (3), `TopicSet::MCP` | MCP brokering was deleted, and the config schema now refuses `[mcp]`. |
| `Reason::CpuBusy` | "Quiet but burning CPU" was how a classifier guessed a command was alive. The foreground process group answers it directly now; CPU survives as a metric, not as a reason. |
| `Payload::Harness*` (2), `TopicSet::HARNESS` | Declarative harness definitions are gone; there is nothing to load or fail to load. |
| `Payload::Cache*` (3), `TopicSet::CACHE` | The collection rails were deleted and no crate owns caches. |
| `RunEvent::Progress` | Extracted from screen text alongside a classifier verdict. Turn-level progress (turn *n* of `[run] max_turns`) is turn protocol. |

One variant was **added**, and it is not turn protocol: `Reason::FramingLost`.
Deleting `Rule` and `Flapping` would otherwise leave no reason that can
accompany `TaskState::Unknown`, and `artm_core` keeps `Unknown` alive for
exactly one case, which it names: a shell whose framing broke, where artm would
rather say "I cannot tell" than assert something false about a run you are
relying on. `artm_shell::ShellEvent::FramingDegraded` is where that detail comes
from.

**`PROTO_MINOR` was deliberately not bumped by that pass.** The change was a
break, not an addition, so calling it a minor bump would have been a lie told in
the one field a peer is supposed to be able to trust. (It is at 2 now, for the
`Reason::ModelAsked` *append* described at the top of this document — which is
the distinction this paragraph is drawing.) Under `PROTO_MAJOR = 0` a break needs no
signal, because the socket path's `0` is the only compatibility guard there is
and there is no deployed peer for it to protect. **After 1.0 a change like this
one requires a major bump, full stop.**

## ADR-0023 — reserve the turn protocol's bits without designing its messages

**Decision.** `Features` bits **8..=15** and `TopicSet` bits **8..=15** are
reserved for the turn protocol. No message rides them yet, and none is
specified.

**Why not just specify the messages.** The turn-level vocabulary depends on two
things. One of them now exists: `artm_provider::Decision` — `Intent(TurnIntent)`
or `Refusal(Refusal)`, with a `const fn task_state()` projecting the run's state
from a structured field. The other does not: there is no run state machine in
`artm-run` to say when a turn is dispatched, what supersedes what, or how a
refusal becomes a retry.

That second gap is the one that matters here, because the missing piece is
exactly the part a *protocol* is about. A message set describes a conversation
between two processes over time — which message answers which, what a client may
assume after receiving one, what the daemon does with a refusal — and none of
that can be read off the decision type. A protocol invented against half the
picture would be rewritten, and a rewritten wire message is the cost this
crate's whole design exists to avoid. What *is* knowable today is the shape of
the hole and the rule for filling it.

**Why a reservation is worth anything.** The negotiation mechanism's guarantee
is that a peer which did not advertise a bit never receives a message riding it.
That guarantee is only as good as the bit allocation: if someone takes bit 8 for
a terminal capability next month, the turn protocol either renumbers — breaking
the guarantee for every peer built in between — or starts at a bit chosen to
dodge an accident. Reserving costs nothing and removes that choice.

`msg::TURN_PROTOCOL_RESERVED` is `0xff00` and
`the_turn_protocols_reserved_bits_are_still_unallocated` fails the day a bit in
that range is taken, so whoever takes one has to read the rule first.

### The rule for adding a turn message

1. **Append** the variant at the end of its enum. Never insert: postcard
   encodes a bare discriminant, so an insertion renumbers every variant after it
   and an old peer decodes the wrong one *without erroring*.
2. Allocate the **next** free bit from the reserved range, lowest first.
3. Return that bit from `required_feature`. Those matches are exhaustive and
   **wildcard-free**, so the compiler insists; a `_ => None` arm would silently
   class the new message as ungated, which is the one mistake the mechanism
   exists to prevent.
4. Add goldens: the new variant's tag, and the new bit's value.
5. Bump `PROTO_MINOR`. Never renumber anything that already exists.
6. If the message needs to carry `TaskState`, `Confidence`, `OutcomeClass` or
   `Urgency`, carry **`artm-core`'s** types. Not a copy, not a conversion.

### What the reserved bits are expected to carry

Not a specification — a sketch, so a future reader knows what the space was held
for. Two crates already own the vocabulary, and between them they are the best
available guide:

- From `artm-shell`: `TurnIntent` (`Command`/`Question`/`Done`), `TurnRequest`,
  `TurnOutcome` (`Finished`/`Detached`/`Interrupted`/`ShellUnavailable`/
  `FramingLost`), `TurnText` with its `TextSource` and `Elision`,
  `InterruptLevel`'s ladder, `DetachedJob`/`JobState`/`JobOutcome`, and the
  `Holder`/`HumanInterlude` lease.
- From `artm-provider`: `Decision`, and `Refusal` with its `RefusalKind`
  (`SafetyRefusal`, `MaxTokens`, `NoToolCall`, `MultipleToolCalls`,
  `MalformedToolUse`, unsupported input). These are the **model-decision
  reasons** that `Reason` deliberately cannot express yet; when a gated turn
  message carries them, that is where they go.

A client that draws the middle pane needs the lease and the turn stream; a status
bar needs neither, which is why the topics are separate bits.

**One architectural question is deferred with them, and should be decided
rather than drifted into.** `artm-proto` today depends only on `artm-core` and
`artm-grid`. Putting these types on the wire means either this crate taking a
dependency on `artm-shell` and `artm-provider`, or the shared ones moving down
into `artm-core` the way `TaskState` already has. The second is almost certainly
right — `artm-core`'s own doc comment says those types live there because
"several crates must agree on them" — but it is a change to a crate this one
does not own, so it is named here and not made.

## ADR-0036 — a harness reports its own state; artm never infers one

**Decision.** A process running an agent tells the daemon what that agent is doing,
through `ClientMsg::ReportAgentState` on `Features::AGENT_STATE`, and the daemon turns
the report into the same `RunEvent::StateChanged` one of its own runs would produce,
with `Reason::HarnessReported`. A harness the daemon did not start is adopted as an
agent on its first report. `ClientMsg::SpawnHarness`, on `Features::HARNESS_SPAWN`,
starts a harness named in the daemon's own `[[harness]]` configuration.

**A spawn with a task** (2026-12-28) is `ClientMsg::SpawnHarnessTask`, tag 30, on
`Features::SPAWN_TASK` (**bit 28**, handed out centrally) at `PROTO_MINOR` 15. It is
`SpawnHarness`'s four fields with a `task: String` after them. A new variant and not
a `task` field on `SpawnHarness` — which is what was first asked for — for the reason
`WorktreeChanges`, `CheckedAgentReport` and `DetachedBecause` already record: postcard
fields are positional and untagged, a peer advertising `HARNESS_SPAWN` since minor 5
promised to decode exactly four, and a fifth would be read as the start of the next
message. A client sends `SpawnHarness` for a spawn with no task, so starting an agent
keeps working against a daemon from before the bit; a task without the bit is refused
on the client rather than dropped or typed into the pane.

The task is **text, not an argv**. The daemon substitutes it into the harness's own
`task_args` from its own configuration, as one argument, with no shell — so the
"named, not described" rule above still holds: the client chooses which configured
program runs and says what it is for, and cannot add a flag. A harness with no
`task_args` is refused the task with `ErrorCode::Refused` before anything is made. A
task of nothing but whitespace is treated as no task. With no `label`, the run is
labelled from the task's first words (whole words, at most 32 characters), and that
label names the worktree's branch. The new pane is not focused, as for `SpawnHarness`.
A restart (`RunAction::Restart`) re-runs the harness's `command` **without** the task:
the run it replaces has already been given its objective, and an agent that keeps a
transcript resumes from that.

**A spawn with option values** (2026-12-28) is `ClientMsg::SpawnWith`, tag 31, on
`Features::SPAWN_OPTIONS` (**bit 29**, handed out centrally) at `PROTO_MINOR` 16:
`session`, `harness`, `label`, `branch`, `task: Option<String>`, and
`options: Vec<(String, String)>` — `(name, value)` pairs naming options the harness
declares in its `[[harness]]` entry (`artm-config`'s SPEC, "Harnesses"). A new
variant for the reason minor 15 was one: `SpawnHarnessTask`'s fields are positional,
and a peer advertising `SPAWN_TASK` promised to decode exactly those.

The values are **text, not an argv**, exactly as the task is: the daemon substitutes
each into that option's own `args` template from its own configuration, as one
argument. It applies the harness's `default`s first and lays the given values over
them, so the argv is `command`, then every option in the order of its name, then
`task_args`. An option the harness does not declare, a value outside its `choices`,
or an empty value is refused with `ErrorCode::Refused` and a sentence naming the
harness and the option, **before** any worktree, pane or run exists. The resolved
values are recorded on the run, and a restart or a resume of it starts with the same
ones (still without the task).

**A preset never crosses the wire.** `[[preset]]` is resolved on the client into a
harness and its values; the daemon re-validates the values against the harness and
needs nothing else. A client that negotiated the bit **always** sends the full
resolved set through `SpawnWith`. Without the bit it sends `SpawnHarness` or
`SpawnHarnessTask` only when the values are exactly the harness's defaults — which
the daemon applies by itself to every spawn, old ones included — and otherwise
refuses on the client, saying the daemon cannot take chosen options, rather than
dropping them.

**What this is not.** [ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)
killed driving somebody else's agent CLI, and the thing it actually killed was
**inference**: 874 lines of regular expressions over the tail of a rendered screen,
twenty-four rules with a priority order, a debounce window and a flap guard, to guess
whether an agent was waiting for you. None of that comes back. There is no classifier,
no pattern, no timer that promotes a state, and no code anywhere in this protocol that
reads a cell in order to decide what an agent is doing.

What comes back is the *question* ADR-0030 answered by narrowing: can artm show you an
agent it did not itself drive? It can, as soon as that agent is willing to say a
sentence about itself. A report is a fact in exactly the way a tool call is a fact —
somebody who knew stated it — and the difference between the two is recorded on the
wire rather than smoothed away: `Reason::ModelAsked` means artm's own model called
`ask_user`, and `Reason::HarnessReported` means a harness said so. A reader can always
tell which happened.

**A harness that says nothing gets nothing.** This is the line that keeps the decision
consistent, and it is normative: an agent whose harness has no report path stays at
`TaskState::Unknown` with `Confidence::Low`, and artm fills the gap with no guess, no
heuristic and no sampled screen. A visibly unknown state is the honest answer, and the
one thing worse than not knowing is a number that looks like knowing. `HarnessReport::None`
in the configuration is how a user says so out loud.

`Confidence` carries the other half of the same honesty. A harness told by its model
reports `Certain`; a shim that *inferred* the state from its CLI's output reports
`Medium`, which is what `--derived` on `artm agent report` sends. The rule the client
depends on — an uncertain state never renders the way a certain one does — therefore
survives the trip across the wire, and the inference that does happen happens in the
shim, where the user wrote it, and arrives labelled.

**Why bits 18 and 19, and not the reserve.** Bits 8..=15 are the turn protocol's
([ADR-0023](#adr-0023--reserve-the-turn-protocols-bits-without-designing-its-messages)),
and none of these messages carries a turn: no decision, no tool call, no `TurnOutcome`,
no lease. A state report is coarse lifecycle; an inventory is bookkeeping; a spawn is a
name and a session. Run management is ungated company — `SpawnRun` and `RunControl`
require no bit at all — so these take the next free bits above the reserve, lowest
first, exactly as `SESSION_PATHS` took 17. Two bits rather than one because the halves
differ in kind: reporting and listing are inert, and spawning runs a command. A daemon
built to observe and not to start things withholds `HARNESS_SPAWN` alone, and a bit a
deployment would plausibly withhold is a bit that earns itself.

**Answering an `ask_user` is explicitly not in this.** It is turn protocol, which
ADR-0022's removed-vocabulary table already said of `RunAction::SendText`, and it stays
unspent from the reserve. Nothing here brings it closer or further away: a harness that
owns its own conversation answers its own questions, which is the direction the product
is going, and a turn protocol between client and daemon may turn out never to be needed.

**Why the report comes from inside the pane.** The alternative is a daemon-side watcher,
and there is nothing for it to watch that would not be a screen. The process in the pane
is the only thing that knows, so it is the only thing asked. `ClientMsg` is the right
envelope because a reporting process *is* a client: it connects to the same socket,
completes the same handshake, and is subject to the same feature negotiation.

**The trust boundary.** The daemon checks `SO_PEERCRED` on every accept, so a reporter
is the same user. A same-user process lying about its own agent's state is not a threat
artm defends against — it could as easily start a pane and type into it — and the token
in `AGENT_ENV` is addressing, not authority. It names a session as well as a pane,
which is what the daemon checks the pane against; a bare `PaneId` is unambiguous now
(artm-session mints them from one allocator) but carries nothing to scope the lookup,
and this message arrives from a client that is attached to nothing.
[ADR-0045](#adr-0045--three-rules-a-state-report-must-obey-and-a-way-to-stop) adds three
checks on top of this and does **not** move the boundary: each of them catches a reporter
that is *wrong* rather than one that is lying.

**What the summary no longer carries, and why that is a simplification.** An
`AgentSummary` had an `AgentHost` on it: `Daemon` for an agent this daemon's own
turn loop drove, `Pane { harness }` for a child process in a pty. The client's
one use for it was deciding whether a keystroke could reach the agent at all —
a daemon-driven run rendered into a pane with *no pty*, so there was nothing
there to type into. That kind of agent stopped existing when the turn loop
became a process of its own
([ADR-0038](../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)),
so the field is now `harness: Option<String>` — a name for a line that has room
for it, and never a permission. **Every agent is a child in a pane's pty, so
every agent reads what you type**, and `PROTO_MINOR` is 6 because a removal is
as breaking under postcard as an addition.

**The configuration table reuses a name ADR-0020 deleted, deliberately.** `HarnessSpec`
is `name`, an argv, an environment, a working directory and a report mode. It has no
state rules, no priority order, no exit classifier, no render or deliver templates and
no MCP block — the declarative harness of ADR-0014 was all of those, and they are what
made it a machine for guessing. Naming the new table something else would hide the
lineage and invite somebody to re-add the knobs beside it; naming it the same, with this
list, makes the difference the first thing a reader meets.

## ADR-0045 — three rules a state report must obey, and a way to stop

**Decision.** `ClientMsg::CheckedAgentReport`, on `Features::REPORT_RULES` (bit 24),
carries everything `ReportAgentState` carries and four things it cannot: a `source`
naming the reporter, a `seq` placing this report in that source's order, a
`ClaimedIdentity` the daemon is entitled to contradict, and an `AgentClaim` that is
either a state or a `Release`. The daemon **drops** a report whose `seq` does not exceed
the highest it has accepted from that source, **refuses** one whose claimed identity
contradicts the pane artm launched, and **refuses** a state from a reporter whose
`[[harness]]` entry says `asserts = "identity"`. `ReportAgentState` is unchanged and
still served.

**What this protects, and what it does not.** ADR-0036's trust boundary stands: the
daemon checks `SO_PEERCRED`, a reporter is the same user, and a same-user process set on
lying could type into the pane instead. None of these rules is an authentication
mechanism and none should be read as one. Every one of them catches a reporter that is
**wrong** — invoked twice by a hook that fires twice, invoked late because a socket
buffered, pointed at the pane next door, or configured to know less than it believes it
knows. herdr has all three because it must trust reporters it did not write, and artm's
`artm agent report` is open to anything on the box for exactly the same reason. The
confidence model §5 of the herdr review defends is what is at stake: a state artm shows
is supposed to have been asserted by something that knew, and a replay, a mis-addressed
report and an identity-only wrapper each break that promise without ever producing a
wrong *confidence*.

### Where the sequence comes from

**A reporter mints it, and the daemon only ever asks whether it increased.** Not a clock
the daemon reads, because the daemon cannot tell a replay from a slow report by the time
of arrival — both arrive now. Not a counter the daemon mints either, because a reporter
is a fresh process that has never spoken to this daemon before.

`artm agent report` sends **milliseconds since the epoch** by default and takes `--seq`
from a reporter that keeps its own counter. The argument for the clock is that a shim
invoked twice is *two processes*, so an in-process counter is worth nothing at exactly
the moment it is needed, and a wall clock is the one counter every process on the box
reads the same way. A clock that goes backwards costs that reporter its next few reports
and nothing else.

`--seq` requires `--source`, and that pair is the whole reason the window is per-source.
Two reporters sharing a window is harmless while both read the clock — they are reading
one counter — and is a race the moment either mints its own: whichever lost one race
would be behind the other's number for the life of the run. So a reporter that mints must
name itself, and the default source is the empty string, which means *the clock window*.

**When a reporter restarts and its counter resets**, its report is dropped and the
refusal names both numbers and both ways out: resume above the mark, or speak under a
source of its own. The daemon never expires a window on its own, because expiry is a
replay window with a timer on it. The one escape a reporter can take unaided is a
**release**, which clears its own window — and a release is itself sequenced, so the
escape cannot be replayed either. A reporter minting from the clock never meets this at
all, which is the other reason the clock is the default.

**A refused report never advances the window.** The identity and tier checks run first
for that reason: a reporter whose stale number was recorded on the way to being refused
for naming the wrong pane would have silenced itself for every later report.

**The window is not persisted**, and that is a hole rather than a decision: a daemon
restart forgets every window, so a report held across one is applied. The run table is in
memory for the same reason and a window on disk would outlive the run it belongs to.

### Identity from what artm launched outranks identity from the report

artm **forked the process**. The pid in the pane and the `[[harness]]` entry it was
started from are facts, not readings, which makes them strictly better evidence than any
claim a reporter can make about itself — herdr reads the process table to get a weaker
version of the same thing. So a contradiction is refused, with **both** named: the useful
half of that sentence is the half the reporter did not write, because a shim that
believes it speaks for `claude` and is in fact in `codex`'s pane has learnt the one thing
it got wrong.

A claim artm cannot check is neither believed nor refused. A pane somebody started by
hand has no harness name in this daemon, so there is nothing to contradict, and adopting
the claim would make `AgentSummary::harness` mean two things in one field — a name artm
knows and a name artm was told — with no way for a reader to tell them apart.

`--pid` is never filled in from `getpid`. Whatever runs `artm agent report` is a *child*
of the agent, so a self-reported pid would make every report contradict its own pane.

### Two tiers, and the three that were declined

The tier is declared where the harness is: `asserts = "state" | "identity"` on
`[[harness]]`, defaulting to `state`, which is what every harness could assert before the
key existed.

- **`state`** — a state, a note and a label. The status quo.
- **`identity`** — the run and nothing about it. A state from such a reporter is refused,
  and the label and note it carried are **kept**, because naming the run is precisely
  what this tier is for and refusing the whole message would throw away the one thing the
  reporter was entitled to say.

Why not three, as herdr has:

- **A "nothing" tier is not a tier.** `report = "none"` already says no reporter is
  expected, and a tier describes a reporter that exists. Adding `asserts = "nothing"`
  beside it would be two keys that can disagree about the same fact.
- **herdr's third tier is a downgrade, not a rank.** Its reserved-native reporters have
  their state reports *rewritten* as session reports — which in artm is the `identity`
  rule applied to a reporter that asked for `state`, the same tier reached by another
  road. A third name for it would be a second place to change when the rule changes.
- **And `report` is the other axis, not a fourth tier.** `native`/`shim`/`none` says how
  a state is *known* and arrives as a `Confidence`; `asserts` says whether it may be
  named at all. Folding them into one five-valued enum would flatten a grid with real
  cells in both columns — a native wrapper may be identity-only, and a shim may be fully
  trusted — into a list with impossible rows.

What `--derived` cannot express is the whole reason this is not a flag: `Confidence::Medium`
is still a state, and a sidebar still draws it. "This reporter may name the session and
never the state" has no spelling in a confidence value.

### A release is not a state

`AgentClaim::Release` says the reporter has stopped speaking for this run, which is a
different fact from any state and from falling silent. Silence is what a crashed shim and
a finished one both look like; a state would make a reporter's departure
indistinguishable from its judgement.

The daemon hands the run back to what it knows itself, which while the pane's child is
alive is **nothing**: `TaskState::Unknown`, `Confidence::Certain` — artm is certain it
has no channel any more, which is the case `Unknown`'s own documentation keeps it alive
for — and `Reason::HarnessReported { detail: None }`. **No new `Reason` variant**, and
the asymmetry with `ModelAsked` and `HarnessReported` is the argument: a `Reason` rides
`RunEvent::StateChanged`, which is gated on `EVENTS` and not on `REPORT_RULES`, so a tag
minted for a release would reach a client that negotiated the event stream and nothing
else, and fail that one event rather than be skipped.

### A message, not fields, for the usual reason

`AgentReport`'s fields are positional. A `seq` added to it changes the bytes of every
`ReportAgentState` a peer advertising `AGENT_STATE` has promised to decode since minor 5,
and that promise cannot be taken back — the fourth time this crate has met
"a new *field* cannot be gated" and the fourth time it has become a message.
`PROTO_MINOR` is **11**.

The bit is 24 and was **handed out before this branch existed**, which is the procedure
bits 21, 22 and 23 paid for. It is not `AGENT_STATE`'s: a daemon advertising that bit
promised to decode a report, never to check one, and a reporter that could not tell the
two apart would believe its replays were being dropped by a daemon applying every one of
them. What the bit buys a reporter is not permission to send — it is the knowledge that
the message is being checked. `artm agent report` therefore falls back to
`ReportAgentState` against a daemon without the bit, and **refuses** to fall back when a
rule was asked for by name: sending the unchecked message after a `--source` would be
artm agreeing to a defence it does not then apply.

## `run.restart` and `run.cancel`

Two keys in the default keymap named two actions that existed nowhere. One of
them now has a wire verb and the other, on examination, must not have one. Both
halves of that are normative.

### `RunAction::Restart` — appended, and gated by a field's value

**Decision.** `Restart` is appended to `RunAction` as tag 3, gated on
`Features::RUN_RESTART` (bit 21). It ends the run and starts the same
`[[harness]]` entry again **in the same pane**, with the same label and the same
worktree, under a new `RunId`.

**Why a bit at all, when `RunControl` has never needed one.** Because the rule
in [ADR-0004](#adr-0004--postcard-not-a-self-describing-format) is about tags,
not about messages: a peer cannot skip an unknown variant tag in a *field* any
more than it can skip one in a message. `RunControl` itself must stay ungated —
interrupting a run has to work against a peer that offers nothing — so the bit
follows the **action's value**, which is exactly the mechanism
`Attach { passthrough: true }` has used for `PASSTHROUGH` since the handshake
was written. `ClientMsg::required_feature` matches on the action with no
wildcard, so a fourth rung cannot be added without deciding this question, and
`only_the_restart_rung_of_a_run_control_rides_a_feature_bit` fails in both
directions: over-gate and a baseline client loses `^C`, under-gate and a daemon
that never heard of tag 3 decodes a restart as whatever it thinks tag 3 is.

**Why its own bit and not `HARNESS_SPAWN`'s.** The two bits answer different
questions. `HARNESS_SPAWN` asks whether this daemon starts configured commands;
`RUN_RESTART` asks whether the peer can decode the tag. A daemon built before
the tag existed advertises `HARNESS_SPAWN` quite correctly and would mis-decode
a restart, so reusing that bit would break the one guarantee negotiation exists
to provide. They are nevertheless **both** required at the daemon: a restart
runs a `[[harness]]` argv, which is `HARNESS_SPAWN`'s licence whatever message
asked for it, and a deployment that withheld that bit to start nothing must not
be talked into starting something by a different message. `artmd` refuses with a
sentence naming whichever bit is missing.

**What a restart deliberately does not do.** It makes no worktree (the work is
in the one that is there, and artm makes a worktree because somebody asked), it
creates no pane (a replacement in a new pane would leave the user looking at the
dead one and would quietly mean "spawn another"), it moves no focus, and it
accepts no argv — the command is read out of the daemon's configuration again at
respawn time, so a `SIGHUP` between the kill and the exit is honoured. An agent
artm did not start has no `[[harness]]` entry and its restart is **refused**,
naming what is missing, rather than guessed at from the pane's contents.

### `RunAction::Cancel` — refused, and this is the record of why

**Decision.** There is no `Cancel` variant, and there should not be one until a
turn protocol exists.

**What `Cancel` would have to mean to be worth a tag.** Abandoning the *turn* in
flight while the run carries on — a rung between `Interrupt`, which stops
whatever the agent's shell is running, and `Kill`, which ends everything. That is
only a distinct rung if somebody on this side of the wire knows what a turn is.

**Nobody does.** `artm-run`'s turn loop — prompt, decision, dispatch,
`tool_result`, repeat — runs inside the agent's own process, because
[ADR-0038](../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)
made the harness a process. The daemon holds a pty and a pid and nothing else:
`artmd`'s own `run_control` says so out loud ("there is no channel to a turn
loop any more"). `artm-shell`'s `InterruptLevel` ladder is `Int → Quit → Term →
Kill`, every rung of which is a signal or a control byte, and the loop's own use
of it (`shell.turn_deadline`) interrupts the **command**, not the decision. So
the strongest thing a daemon can say to an agent mid-turn is `SIGINT`, and
`SIGINT` is `Interrupt`.

**Therefore a synonym, and therefore refused.** Every variant tag becomes
permanent at 1.0 whether or not anything ever sends it, so a second name for the
first rung would be a wire value this crate is obliged to carry forever in
exchange for nothing. The client answers `<C-Space> c` with a sentence naming
`run.interrupt` instead, which costs a line of prose and no bytes.

**What would change the answer.** A gated turn message from the reserved range
8..=15 ([ADR-0023](#adr-0023--reserve-the-turn-protocols-bits-without-designing-its-messages)),
at which point a turn is a thing the protocol can name and "abandon this turn,
keep the run" becomes a request with a referent. `Cancel` belongs in that
design, not ahead of it.

## `DetachedBecause` — a detach that says why

**Decision.** `DaemonMsg::DetachedBecause { reason: DetachReason }` is appended
as tag 20, gated on `Features::DETACH_REASON` (**bit 25**), at `PROTO_MINOR`
**12**. `DetachReason` has two variants: `LastPaneExited { pane, code, signal }`
and `SessionKilled`.

**Why.** `DaemonMsg::Detached` carries nothing, and a session can now end
*underneath* an attachment — the daemon ends a session when its last pane exits.
A client that exited silently at that point would replace one mystery with
another: the terminal simply disappears and the user is told nothing about the
shell they just exited, its status, or the project going with it. The reason
lets the client say all three on its way out.

**Why a variant and not a field on `Detached`.** The fifth time this crate has
met "a new *field* cannot be gated" and the fifth time it has become something
appended. Under postcard a struct variant's fields are positional and untagged,
so a `reason` on `Detached` would be read by every peer built before minor 12 as
the start of the next message. `Detached` keeps its empty shape forever.

**Why a bit, when the thing it gates says something the protocol can already
say.** Because the daemon must be able to end an attachment against a peer that
negotiated nothing at all, which is what `Detached` is for. So the reason can be
neither a field on it nor a replacement for it: the daemon sends **exactly one**
of the two per client, chosen by the bit, and the fallback is the plain message
rather than silence. A peer without bit 25 still learns it is detached and still
exits cleanly; it simply does not learn why. That choice is made per client in
the daemon rather than left to the outbound feature filter, because that filter
*drops* an unnegotiated message — a peer sent the reasoned variant and filtered
would be told nothing and sit on a session that has gone.

**Why the asker of a `KillSession` still gets the plain `Detached`.** It is an
acknowledgement of a request that client sent, not news; `artm kill` prints
`killed <target>` off it. Every *other* attached client gets the reason.

## The major version lives in the socket path

`socket_path()` embeds `PROTO_MAJOR`. A client built against an incompatible
major version fails at `connect` with "no such file" rather than mis-decoding a
frame ten messages in.

This is defence in depth, not redundancy: the handshake *also* refuses a major
mismatch, and that refusal is tested, but by then bytes have already been sent.
Failing at `connect` is the diagnosis a user can act on.

## `SESSION_ENV` lives here for the same reason

`ARTM_SESSION` is not a wire message, but it is a contract between the same two
binaries: the daemon is its only writer, the client its only reader, and what
the client does with it — refuse to attach a terminal to the session that
terminal is a pane of, see [artm's SPEC](../artm/SPEC.md#nesting) — stops
working *silently* if the two ever disagree about the name. A constant in the
crate they both already depend on is the cheapest way for that disagreement to
be impossible. Nothing in this crate reads it.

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

`Features` is a bitflag set occupying bits 0..=7: `TRUECOLOR`, `MOUSE_SGR`,
`KITTY_KBD`, `SYNC_OUTPUT`, `EVENTS`, `PASSTHROUGH`, `SCROLLBACK`, `JSON_CODEC`.
Bits 8..=15 are reserved (ADR-0023). Above that promise: `PROVIDER_CHECK` (16),
`SESSION_PATHS` (17), `AGENT_STATE` (18), `HARNESS_SPAWN` (19),
`WORKTREE_ADMIN` (20), `RUN_RESTART` (21), `TABS` (22), `WORKTREE_CHANGES`
(23), `REPORT_RULES` (24) and `DETACH_REASON` (25). Of those, 21 to 23 did not
arrive in that order —
`WORKTREE_CHANGES` was
renumbered to 23 while `TABS` was in flight for 22, so 23 was allocated before
22 was taken — and nothing in the finished list shows it, which is exactly the
problem. **A bit is assigned centrally and never derived from what looks free
in the tree you happen to have**, because a collision compiles silently: one
peer's `TABS` would be another's `WORKTREE_CHANGES`.
`feature_bits_keep_their_values` walks every named bit, asserts none intersects
one before it, and asserts their union is `all()` — the only check that could
have caught either collision, and the reason the next one will be a build
failure. **24 is the first bit that was handed out before the branch using it
was started**, which is the procedure those three paid for: see ADR-0045; 25 is
the second, and arrived with its `PROTO_MINOR` already allocated too.

The negotiated set is the **intersection** of what both peers offer. Bit values
are permanent — pinned by `feature_bits_keep_their_values` — because they are
exchanged as integers, so a renumbered bit is read as a *different capability*
rather than as an error.

Two halves make the mechanism work, and both are tested:

- Each gated message **declares** which bit it requires, through a
  `required_feature` match that is exhaustive and wildcard-free. Adding a
  message without deciding its bit is a compile error.
- A peer that withheld a bit is refused **exactly** the messages riding it and
  no others, for every message and every bit:
  `a_peer_that_did_not_negotiate_a_bit_is_never_sent_a_message_that_rides_it`.
  Over-refusing breaks a baseline client; under-refusing sends an old peer bytes
  it cannot skip.

Baseline messages need no feature bit: attaching without passthrough works on a
peer that offers nothing. `passthrough` is a *field* rather than a message, so
its bit is required only when the field is set — and `RunAction::Restart` is
gated the same way, for the same reason, on an action rather than a boolean.
Whatever the shape, the question `required_feature` answers is "may these bytes
go to this peer?", and a tag the peer has never seen is as unskippable in a
field as it is in a message. `SetLayout` is the third of that shape: the message
is ungated and `Features::TABS` is required only when the `op` it carries is one
of the four window variants, so the eight pane ops that predate the bit keep
working against a peer that offers nothing. Three cases make it a mechanism
rather than an exception, and the three fields are a flag, an action and an op.

### Windows extend `LayoutOp` rather than a new message family

**Decision.** Creating, selecting, cycling and closing a window are appended
variants of `LayoutOp`, carried by the `SetLayout` that already exists, and
three of the four take their target from that message's own `window` field.

**Why.** A window *is* the unit `SetLayout` has always addressed:
`SetLayout { window, op }` names a window and then says what to do inside it. A
parallel `SetWindow`/`WindowOp` pair would have had the same addressing, the
same access check — the window must belong to the session this client is
attached to — the same rebuild-and-resize tail in the daemon, and one more place
for the two to disagree about what "no such window" means. Four tags cost less
than a message pair, a second feature bit and a second code path.

**Cost, accepted.** `LayoutOp` is now two kinds of thing in one enum: operations
on the panes of a window, and operations on the windows themselves. That is why
`LayoutOp::is_window_op` exists and why `required_feature` is defined on the op
rather than only on the message — a reader has to be able to ask which half a
variant is in, and the daemon has to be able to refuse one half to a connection
that did not negotiate it.

**A bit, even though no message was added.** The normative rule in ADR-0004 is
about *tags*, and it does not care which enum a tag belongs to: a daemon built
before these four existed cannot skip `CycleWindow`'s tag, it errors on it. The
failure would reach the user as "the tab key broke the connection" rather than
"this daemon has no tabs". With the bit, the client knows before it sends.
`Reason::ModelAsked` was appended without a bit for the opposite reason and the
distinction is worth keeping straight: a `Reason` rides an *event* the daemon
pushes, where the worst case is one event failing to decode at a client that
asked for nothing; a `LayoutOp` is a *request*, where the sender can check
first.

#### A new *field* cannot be gated, so it is never the answer

This is the mistake the mechanism is shaped to prevent, and it is worth stating
as a rule rather than as an example, because it is tempting every time: under
postcard a struct's fields are positional and untagged, so **adding a field to a
wire struct changes the bytes of every message that carries it**. There is no
bit that can gate it, because the struct is inside a message an old peer already
promised to decode.

It has come up four times and been declined the same way four times.
`SESSION_PATHS` wanted a `cwd` on `SessionSummary` and became a message.
`AgentSummary`'s `host` field *changed shape* and cost a minor bump even though
the enum it replaced had the same meaning. `WORKTREE_CHANGES` wanted two
counters on `WorktreeSummary` and became `ClientMsg::ListWorktreeChanges` and
`DaemonMsg::WorktreeChanges` — minor 7 already ships `WorktreeList` under
`WORKTREE_ADMIN`, so a peer advertising that bit has promised to decode a shape
with no room in it, and a client reading a changes count as somebody's
`in_use_by` would be told nothing was wrong. And `REPORT_RULES` wanted a `seq`, a
claimed identity and a release on `AgentReport`, and became
`ClientMsg::CheckedAgentReport` — minor 5 ships that struct under `AGENT_STATE`,
so a fifth field would be read by a peer holding that bit as the next field
along (see [ADR-0045](#adr-0045--three-rules-a-state-report-must-obey-and-a-way-to-stop)).

The recipe is the one ADR-0023 lists, and `tests/golden.rs` is what makes
skipping it a build failure rather than a field report.

#### Absence as the only way to say "unknown"

Two messages now carry a list in which **a missing entry is the information**:
`SessionPaths` omits a session whose directory the daemon cannot name, and
`WorktreeChanges` omits a worktree nobody has sampled.

This is a protocol decision and not a convenience. An `Option` inside the entry
would put the unknown next to the answer, where a client that forgot to check it
reads `0` and draws a repository as examined and clean when nobody has examined
it. Omitting the entry means a client holding a map keyed by id cannot make that
mistake: it never learns of the worktree at all. A *sampled* worktree with
nothing in it is present, with zeros, because that is a different fact — and the
difference is what lets `artm`'s `}` say "nothing has changed" in one case and
"no worktree has been looked at yet" in the other.

`TopicSet` is the same kind of object — an integer exchanged inside
`Subscription` — and is governed by the same rules. A client may ask for any
arrangement of topic bits, because `EVENTS` gates the whole stream.

## Framing

An 8-byte header, payloads up to 16 MiB, and a channel number per frame
(`CHANNEL_CONTROL = 0`; panes get their own). The layout is
`u32 len | u8 codec | u8 flags | u16 channel`, little-endian, and every field's
offset, width and endianness is wire — pinned by
`the_frame_header_layout_is_pinned`. Requirements:

- Oversized and unknown headers are **rejected**, not clamped.
- A reader fed one byte at a time, or in random chunk sizes, must produce
  **exactly the same frames** as one fed whole frames.
- A writer must survive short writes and `WouldBlock` without losing its
  position mid-frame.
- Empty payloads are valid frames.
- **Urgent frames jump the queue.** A state change the user is waiting on must
  not sit behind a megabyte of queued cell updates.

## Backpressure

The governing requirement, unchanged: **a stalled client must never grow the
daemon's memory or throttle an agent.**

What this section used to say next was "on overflow the daemon drops the queued
deltas and requests a resync", stated as the rule for the whole system. **That
sentence was scoped wrongly, and the scope is the correction.** It is a true
statement about a `FrameWriter` — a byte queue holding encoded frames, which
knows nothing about what a frame means and therefore has exactly two options
when it is full, drop or grow. It was never a good *policy*, because read as
one it answers a client too slow to take a delta by sending it a full grid,
which is strictly more bytes. A daemon that holds the state the delta was
computed from has a third option the framing layer does not: compute the next
delta from where that client actually is. artm takes it —
[artmd § the frame tick](../artmd/SPEC.md#the-frame-tick) is the policy, and
this section is the floor under it.

**At this layer**, which is the one this crate owns:

- Each client has a byte budget. Overflow is **reported, not grown into**.
- `FrameWriter::drop_queued` remains, and remains the last line: a frame that
  does not fit the budget at all, or a backlog behind a stalled socket, is
  dropped and `needs_resync` is set, because at that point nothing coherent can
  be written and there is no state here to recompute from.
- Dropping the queue **preserves a partially written frame**, because the peer
  has already seen its header and would otherwise desynchronise.
- A delta is still valid **only** against the grid state its `base_seq` names,
  and a receiver must refuse one that does not match rather than apply it. That
  requirement is what makes a per-client baseline expressible at all: the
  daemon rewrites `base_seq` per client, so the same screen reaches two clients
  as two deltas with two sequence numbers.

Deltas are therefore lossy **where they are bytes** and authoritative where they
are state. Snapshots remain the authoritative message and the only way a client
that has decided its mirror is wrong becomes right again. What is no longer true
is that falling behind is one of those cases.

## Scrollback rides `Snapshot`, and spends nothing

A window of a pane's history is a `DaemonMsg::Snapshot` and nothing else. No new
variant, no new bit, and the reasoning is worth keeping because the obvious
alternative was a new message behind a new bit:

- `Snapshot::region` is an `artm_core::Region`, whose `top` is an `i64` and has
  been documented as indexing scrollback when negative since the first commit.
  The sign is the discriminator: below zero is history, zero or above is the
  live viewport. A new message would have been a second encoding of the same
  rows.
- `Features::SCROLLBACK` already gates `ClientMsg::Scroll`,
  `ClientMsg::RequestSnapshot` **and** `DaemonMsg::Snapshot`. A peer that
  withholds the bit therefore could never ask for history and can never be sent
  any, which is exactly what a new bit would have bought. Spending bit 21 on it
  would have been a bit nobody could plausibly withhold on its own.
- Nothing was added to the struct either. Under postcard a new field is as
  breaking as an inserted variant (`tests/golden.rs` says so), and the two
  facts a window needs to report — how far back it is, and how much there turned
  out to be — are `region` and `dropped`, both already there.
- The region on the wire is always **what was served**, never what was asked
  for. `a_snapshot_of_scrollback_is_an_ordinary_snapshot_on_the_wire` pins the
  negative region through the codec, because the day it clamps is the day
  somebody reaches for a new variant.

The bound is `artm_grid::MAX_WINDOW_ROWS` and it is the producer's, not the
requester's: a client asking for fifty thousand rows is not a way to pay for
fifty thousand rows. See
[artm-grid](../artm-grid/SPEC.md#reading-it-a-bounded-window-never-the-whole-thing).

## The event stream

Subscribers receive a **monotonically numbered** stream they can resume from,
and they choose topics **independently of frames**. That split is what makes
monitoring cheap: a status-bar process or `artm dash` watches run state without
ever requesting a cell of terminal content.

- Every payload maps to **exactly one** topic, and every topic except `FRAMES`
  is reachable from some payload. A topic bit that nothing reaches is a wire
  value that buys nothing.
- **State changes are never droppable.** `is_droppable` is wildcard-free for the
  same reason `required_feature` is: "may I lose this?" is a question whoever
  adds a payload should answer on purpose. Exactly two things are droppable —
  a metrics sample, and a worktree status that a later read supersedes.
  `SubscriberLagged`, the event that says events were lost, cannot itself be
  lost.
- Metrics are their own topic so they can be declined outright.
- Filters narrow by run and by session; a run filter must not hide
  daemon-level events, and an empty filter matches everything.
- The default subscription is a coalesced monitoring feed — the cheap thing by
  default.

### `Reason` carries observations, not verdicts

Post-pivot, `Reason` names **what artm observed**, and `artm_core::Confidence`
says how directly. There is no classifier whose decision needs explaining.

- `Exited` — an exit status read out of band over the control FIFO. The
  authoritative reason, and the common one.
- `Quiescence` — no output for longer than `stdin_grace` *and* a foreign process
  group still in the foreground of the PTY. The name survives from the
  classifier era; the mechanism does not. Two observations, no inference.
- `Starting` — the shell has not reached its first prompt, so no turn can have
  been dispatched.
- `FramingLost` — the framing channels stopped agreeing. The only reason that
  accompanies `TaskState::Unknown`.

`Reason` is a *field* of `RunEvent::StateChanged`, not a message, so appending to
it is a breaking change (see the ADR-0004 corollary). The reasons a model's
decision produces — a returned question, a safety refusal, a turn truncated at
`max_tokens` — now have a concrete home in `artm_provider::RefusalKind`, and
they still wait for a gated turn message rather than being added here. Carrying
them is a protocol decision, not a type-availability one.

## The task vocabulary is `artm-core`'s

`TaskState`, `Confidence`, `OutcomeClass` and `Urgency` are defined in
`artm-core` and carried here unchanged: one definition, no conversions. This is
enforced from two sides, and deliberately so —
`artm-tests`' `the_task_state_on_the_wire_is_cores_task_state_and_not_a_copy_of_it`
stops compiling the day somebody defines a local copy to avoid a dependency, and
this crate's `every_task_state_variant_keeps_its_tag` pins the numbering that
`artm-core` could otherwise change without noticing it was wire.

## Open decisions

- `PROTO_MAJOR` is still 0, so nothing here is frozen yet. Every pinned tag and
  feature bit becomes permanent at 1.0, and the golden tests are what will make
  that promise keepable.
