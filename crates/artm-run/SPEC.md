# artm-run — specification

**Status: accepted, and written after the fact.** This crate was built before it
had a specification, which this project's own rules do not allow; the document
exists now and is written **from what the code does**, not from what it was
once meant to do. Where the two differ, the code wins and the difference is
named. For the honest state — what has run, what has never run — see
[README.md](README.md).

Three ADRs are cited from this crate's source and have had no text anywhere
since the day they were cited. They are below, argued from the decisions the
code actually encodes.

## What this crate is for

Five crates below it are each complete and none of them knows about the others:
[artm-provider](../artm-provider/SPEC.md) turns a model call into a structured
decision, [artm-shell](../artm-shell/SPEC.md) runs a command in a framed bash
and says exactly what happened, [artm-sandbox](../artm-sandbox/SPEC.md) decides
what that command may reach, [artm-worktree](../artm-worktree/SPEC.md) gives it
somewhere to work, [artm-config](../artm-config/SPEC.md) says what the user
asked for.

This crate is where they meet, and its job is **composition, not invention**.
Almost every rule it enforces is somebody else's rule, applied at the one place
where all the information is in scope. The test of a change here is therefore:
*whose rule is this, and why can only this crate apply it?* A rule with no owner
below is a rule that probably belongs below.

## Normative requirements

1. **No state is ever derived from output.** `TaskState` comes from
   [`artm_provider::Decision::task_state`] and from nowhere else:
   `Run::record_decision` copies a field. There is no rule in this crate that
   reads a pane, no timer that promotes a state and no heuristic. This is
   [ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)
   at its single point of application, and it is the whole reason the 874-line
   classifier could be deleted.
2. **`Certain` is recomputed, never trusted.** The provider computes confidence
   with `confidence_for`; this crate recomputes it from the `Derivation` list.
   Two independent calculations of one honesty rule are cheap, and a provider
   bug that promoted a guess to a fact would otherwise reach the user's roster
   as a certainty.
3. **Every `tool_use` id gets a `tool_result`, in one user message.** A missing
   result is a 400 on the *next* request — a failure one turn away from its
   cause — and two adjacent user messages are also a 400. `Run::finish_turn`
   refuses rather than sending either, naming the unanswered ids.
4. **`Finished` is not terminal and `Failed` is.** Answering a finished run puts
   it back to work, which is why `finish` is a decision rather than an exit.
5. **A ceiling is checked before the call it would stop.** See
   [ADR-0028](#adr-0028--a-ceiling-stops-a-run-as-failed-and-names-the-key-to-raise).
6. **Everything that decides anything is a pure function with no clock.**
   `Limits::check`, `FloorQueue`, `hooks::resolve_argv`, `settings`'s
   conversions, `lifecycle::teardown_error`: the caller passes `now`. It is what
   makes a fairness rule or a cooldown testable in microseconds, and it is the
   same discipline artm-shell's core, artm-sandbox's rails and artm-worktree's
   removal rules follow.
7. **Nothing here requires `Send`**
   ([ADR-0033](../../SPEC.md)). The provider's future is `!Send` by
   construction, and so is `turn::DispatchFuture`.
8. **A run's settings are converted once, at the start.** `RunSettings` is built
   and then immutable, so a configuration reload cannot change a budget under a
   turn already in flight — the same reason artm-config's reload is atomic.
9. **A run that was given a transcript appends to it on every push.** Not "the
   loop writes the conversation down": the `Run` holds the transcript and every
   site that grows the conversation appends in the same breath, so there is no
   code path that can add a turn and leave the file behind. See
   [the transcript](#the-transcript-and-what-a-failed-write-costs).

## ADR-0027 — the floor is an admission queue, and fairness is round-robin

**Status: accepted.** Implemented in `floor.rs` (14 tests).

**Context.** The crate's own manifest line promised "the agent run: its turn
loop, its state machine, and the floor queue" before any of it existed, so the
first decision was what a *floor* is. A turn is three expensive things at once:
a model call against an organisation's quota, a pty with a framed bash in it,
and a sandbox. Something has to say how many runs may hold that at once, and
what happens to the rest.

**Decision.** `FloorQueue` is the admission queue for turn slots.
`run.max_concurrent` (default 4) caps how many runs hold a slot;
`admit(run, now)` either grants one or returns a `Wait` that says why —
`Queued { ahead, slots }`, `RateLimited { until }`, `Closed { reason }` or
`AlreadyRunning`.

**Fairness is FIFO, and a run that has just taken a turn goes to the back.** Not
a priority queue. The obvious priority — *whoever is closest to finishing* — is
unknowable, and every approximation of it starves the run that needs the most
turns, which is the run most likely to be the one that matters. Round-robin is
the only discipline that can be argued for without pretending to know
something, and "I cannot know, so I will not pretend to" is the same argument
the pivot made about screen scraping.

A run joins the queue only when it actually asks — `admit` enqueues on a
refusal, and `release` frees the slot and queues nothing. Going to the back is
then what happens the next time a run that just had its turn asks. An earlier
`release` re-queued the run eagerly, and a run that then never asked again —
suspended on a question, finished — sat at the front; since only the front is
served, it held every other run out.

**A rate limit is shared, so the back-off is shared.** Six runs against one
organisation's quota do not each have their own 429. When one run's turn comes
back rate-limited, `cool_down` holds the **whole floor** until the server's own
`retry-after` has passed, rather than five more runs each discovering the same
limit and each paying a retry for it. This is the one piece of cross-run state
that genuinely has to live above a single run: it is the thundering-herd
argument artm-provider's jittered backoff makes one layer down, at the scope
where the herd actually is.

**A spend cap is not a rate limit.** A 429 carrying
`enforced_spend_limit_reached` cannot succeed until a human raises a limit, so it
produces no cooldown: it **closes the floor**, with a reason, and nothing is
admitted until somebody reopens it. artm-provider already refuses such a
response rather than retrying it; `apply_refusal` is the same decision at run
scope. It is keyed on its own refusal kind, `RefusalKind::SpendCapReached`, and
that is the only refusal that closes the floor: any other permanent transport
failure — an unexpected 4xx — is one run's problem and leaves the floor alone.

**Consequences.** A queued run is visibly queued, with a number — `Wait`'s
`Display` names `run.max_concurrent` — rather than mysteriously slow. The floor
has no clock, so every rule above is tested by passing an `Instant`. And because
admission is explicit, the thing that spends money has exactly one door.

## ADR-0028 — a ceiling stops a run as `Failed`, and names the key to raise

**Status: accepted.** Implemented in `limits.rs` (10 tests).

**Context.** artm-provider's `Ledger` counts turns and tokens
honestly and refuses nothing — its README says the decision function belongs
there and enforcement belongs here. So this crate enforces three ceilings:
`run.max_turns`, `run.max_wall`, `run.max_tokens`.

**Decision, in three parts.**

**The check runs before the provider call, never after.** Checking afterwards
would mean the thousandth turn is paid for and then discarded, and a token
ceiling noticed only once crossed has not been enforced. The consequence is that
a run stops at `max_turns` turns *taken* rather than `max_turns + 1` attempted,
which is also what the configuration comment promises.

**The run lands in `Failed`, with a reason naming the key.** Both alternatives
were worse. `AwaitingInput` would claim the model asked something when it did
not, and the whole point of the pivot is that `AwaitingInput` is a fact.
`Stalled` means "a turn has been running far past any reasonable deadline",
which is false of a run that hit a turn count while making perfectly good
progress. So: `Failed`, and `LimitStop` carries the numbers, because *"this run
took 200 turns, which is `run.max_turns`"* tells the user what happened and what
to change, while "limit exceeded" sends them reading.

**One ceiling is reported, not all three.** Turns, then wall, then tokens; the
first exceeded wins. This is deliberately unlike the refusal *lists* in
artm-sandbox and artm-worktree, and the difference is the subject: those
describe a configuration the user must fix, where hiding the second problem
wastes a round trip, while this describes a run that is over, where a second
number crossing at the same moment adds nothing to the decision.

**Two counting rules that are judgements, not arithmetic.** `max_tokens` counts
`prompt_tokens() + output_tokens`, not `input_tokens`: a run going for hours
that reports 4K input tokens is not cheap, it is *cached*, and billing a ceiling
against the uncached remainder would make a long run effectively unbounded.
`Spent::from_ledger` counts `turns + failed_turns`: a call that produced no
usage still cost time and an attempt, so a run that cannot reach the service
does not retry for ever.

## ADR-0029 — a total request deadline becomes an inactivity deadline

**Status: accepted.** Implemented in `settings::anthropic_config` (14 tests in
`settings.rs`).

**Context.** `provider.retry.request_timeout` is documented in the schema as a
deadline for one request *including streaming*. `AnthropicConfig` deliberately
offers no such thing: it has an **inactivity** deadline and a connect timeout.
The conversion between the two lives here, so the conflict is this crate's to
resolve.

**Decision.** `request_timeout` becomes `inactivity_timeout`. The connect
timeout keeps its own short bound — a TCP handshake that has not completed in
ten seconds is not a long turn — but is clamped to never exceed the configured
deadline, because a user who asked for two seconds did not ask to wait ten for a
connection.

**Why.** A hard total kills a legitimately long `max`-effort turn, and the only
thing that distinguishes such a turn from a dead socket is that **bytes keep
arriving**. An inactivity deadline is a test of that distinction; a total is a
test of patience.

**The total bound a user wants still exists, and is better.** It is
`run.stalled_after`, which produces `TaskState::Stalled` — a state they can see
in the roster and answer — rather than a killed turn they cannot. Giving the
user a visible stall instead of an invisible kill is the same preference for a
fact over a guess that runs through the rest of this crate.

**Consequence, stated plainly.** A key's name promises something its behaviour
does not deliver. The honest fix is a schema change (`request_timeout` →
`inactivity_timeout`), which is `artm-config`'s to make and is recorded in
[README.md](README.md#rough-edges) rather than done quietly here.

## The transcript, and what a failed write costs

[ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)
gives this crate the conversation's **file** — where it lives, when it is
opened, when the `run.retain` sweep may reclaim it — while the format is
[artm-provider's](../artm-provider/SPEC.md#the-transcript). Two requirements
follow that are this crate's alone.

**The coupling is a field, not a discipline.** `Run` holds an optional
`RunTranscript`, and `record_decision`, `finish_turn` and `answer` each append
the message they just pushed. The alternative — a loop that writes the
conversation down after driving it — is correct exactly as long as every future
call site remembers, which is the kind of invariant this project moves into a
type instead. It is the same instinct as requirement 3: the failure is one turn
away from its cause, so make the cause unreachable.

**A transcript must be paired with the conversation it is given.** Whatever is
attached already holds every message the run holds: that is what
`RunTranscript::begin` leaves behind for a fresh run, and what
`RunTranscript::resume` opens for a recovered one. The wrong pairing writes the
start of a conversation twice or not at all, which is why there are two
constructors with two names rather than one with a flag.

**A failed append does not fail the run, and is never silent.** The
conversation in memory is intact, the turn has been paid for, and its thinking
blocks are signed and unrepeatable; discarding a working run because a disk
filled would turn a lost *capability* into a lost *run*. So the first error
drops the transcript — one fault, not one per turn — and keeps its sentence for
`Run::transcript_fault`, which artm-agent says once in the chat. The honesty
rule is where the work is: a run that has stopped being recoverable may not
present as one that will come back.

## Where the seams are

One trait is added, `ShellSide`, for the reason artm-pty has `MockSupervisor`
and artm-shell replays a recorded transcript: the bugs live in the loop, and a
loop that can only be driven by forking bash on a pty inside a bubblewrap
sandbox is a loop nobody tests. What is substituted is the fork and the network,
never the logic.

`driver.rs` is that trait over artm-shell's async driver, behind the `tokio`
feature, so a caller that wants the real thing gets it and a test that does not
need a runtime does not build one.

## What this crate does not own

- **Who starts a run.** It used to be `artmd`; it is now
  [artm-agent](../artm-agent/SPEC.md), one process per agent
  ([ADR-0038](../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)).
  This crate is a library either way and has no opinion about the caller.
- **A conversation's presentation.** `TurnDecision.narration` is display-only
  prose; what a chat looks like is artm-agent's.
- **Reporting a state to anybody.** A run's state is a value this crate
  produces; carrying it to a multiplexer is `artm agent report`'s job, under
  [ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one).
