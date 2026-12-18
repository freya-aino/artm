# artm-provider — specification

**Status: to-be.** The crate that makes artm a harness rather than a watcher: it
calls a model, receives a structured decision, and reports what the turn cost.
For what exists today, see [README.md](README.md).

## Why this crate exists

The deleted `artm-agent::classify` was 874 lines, 24 tests, a priority order, a
debounce window and a flap guard. All of it existed to answer one question from
a rendered pane of bytes: **is this agent waiting for me?**

It is not answerable from a rendered pane. A line ending in `? ` is a prompt, or
a doctest, or a progress spinner that happens to be mid-redraw. The old design
knew this — hence `Confidence`, hence `TaskState::Unknown` as a real answer,
hence the flap guard latching `Unknown` and naming the offending rules. The
honesty was real and the answer was still a guess.

artm is the harness now, so it can ask instead. The model's only way to end a
turn is to call one of three tools, and which one it called is a field in a JSON
object:

| Tool called | `Decision` | `TaskState` | `Confidence` |
|---|---|---|---|
| `bash` | `Act(TurnIntent::Command)` | `Working` | `Certain` |
| `ask_user` | `Act(TurnIntent::Question)` | `AwaitingInput` | `Certain` |
| `finish` | `Act(TurnIntent::Done)` | `Finished` | `Certain` |
| none usable | `Refused(Refusal)` | `Failed` | `Certain` |

> **Normative.** There is no regular expression anywhere in this crate, and
> there must never be one. A state derived by matching text is the thing this
> crate replaced.

`Confidence` survives the pivot — but it now means something it could not mean
before. `Certain` is reserved for a decision the model stated in a structured
field, which is the common case rather than the aspiration, and anything lower
must name what was derived (see §4). `Low` is not produced at all: `Low` is for
contradicting evidence, and a provider either got a structured field or it did
not.

---

# 1. The tool set

Three tools, in a fixed order, on every turn of every run.

- **`bash`** is Anthropic-defined and schema-less: `{"type":
  "bash_20250124", "name": "bash"}`, with **no `input_schema`**. A user-defined
  tool named `bash` is a different tool with none of the built-in behaviour, and
  is a mistake that produces worse commands rather than an error.
- **`ask_user`** and **`finish`** are artm's, both `strict: true` with
  `additionalProperties: false` and a non-empty `required`.

**`ask_user` is a tool rather than a convention, and that is the whole design.**
The alternative — telling the model to write `QUESTION:` at the start of a line
— puts artm straight back into matching text, with the added indignity that the
pattern is now artm's own invention. A tool call is a field.

`strict: true` is what replaces a forced `tool_choice`. Forced tool use
(`tool_choice: {"type": "any"}` or `{"type": "tool", ...}`) is a **400** on all
four current models, so artm cannot compel a call; what it can do is guarantee
that when the model does call, the arguments validate against the schema
exactly. That guarantee is what makes `Certain` honest.

`disable_parallel_tool_use: true` makes "one decision per turn" structural
rather than a rule enforced after the fact. The rail behind it stays anyway: a
turn carrying two actionable calls is refused, not resolved by picking one.

`eager_input_streaming` is deliberately **not** set. It trades the API's input
validation for earlier fragments — a good trade for a tool whose parameter is a
file body, a bad one for three tools whose largest field is a shell command, and
the validation it gives up is the thing making the decision structured.

## `bash` restart

The bash tool's input is `{"command": ...}` **or** `{"restart": true}`. artm
refuses the second, with a reason the model can act on, because the shell is a
leased, framed, human-shared resource holding every `cd` and every variable the
run has accumulated. Restarting it would throw that away silently.

> If artm-shell ever grows a `TurnIntent::RestartShell`, this becomes a
> decision rather than a refusal. It is recorded as a required follow-up, not
> designed around.

---

# 2. The conversation is append-only

Thinking blocks on this model generation are **signed and bound to the
conversation that produced them**. Editing an earlier turn does not cost a cache
miss; it makes the next request a **400** naming a block bound to a different
conversation, in the middle of a long run, unrecoverably until the offending
block and every block after it is stripped.

So:

> **Normative.** `Conversation` exposes `push` and nothing else. There is no
> `remove`, no `truncate`, no `messages_mut`. The way not to edit history is to
> offer no way to edit it.

Two consequences follow, and both are load-bearing:

- **Content blocks are opaque JSON, not a typed enum.** This is the only place
  in the crate that trades type safety for correctness. An assistant turn may
  carry block types this build has never heard of, and it must replay
  *unchanged*; a round trip through a typed enum that dropped an unknown field
  would invalidate the signature. Opaque blocks cannot be corrupted by a type
  that is out of date.
- **Every `tool_use` block needs a `tool_result` in the next user message**,
  including on a refused turn — the assistant turn was appended, so the call is
  in the transcript whether or not artm liked it. `TurnDecision::tool_use_ids`
  therefore lists *all* of them, not just the one that decided.

Context management, if artm ever needs it, is the server's own
`context_management` or `compaction` parameter. Both are edits the server makes
to its own view; neither is artm rewriting the transcript.

---

# 3. Prompt caching, and the silent failure

A long agent run resends its whole transcript every turn. Without caching, turn
forty pays full price for turn one, and the bill is several times what it should
be. With caching it reads the prefix at a twentieth of the input rate.

The render order is `tools` → `system` → `messages`, and the match is **byte
exact over the prefix**: one changed byte anywhere invalidates everything after
it. Three rules follow.

1. **The tool list is a fixed array in a fixed order.** Not built from a map,
   not sorted at call time, not conditional on anything that varies.
2. **The system prompt splits in two at the breakpoint.** The static half is the
   harness contract and is byte-identical across every run that shares it; the
   volatile half — working directory, run id, anything a clock touches — goes
   *after* the breakpoint, where changing it costs a few tokens instead of the
   whole prompt.
3. **Two breakpoints, not four.** One on the static system prefix, which never
   moves, and one sliding one on the last block of the **second-to-last** user
   message. The second-to-last, because the last message is this turn's new
   content: it has never been seen and so can only be written, never read. The
   remaining two slots stay unspent — a breakpoint is a write premium on the
   bytes behind it, and one that is never read back is a pure surcharge.

**The minimum cacheable prefix is 512 tokens on all four models, and it applies
to the prefix, not to the block.** A marker on a shorter prefix is silently
ignored: no error, `cache_creation_input_tokens: 0`, everything keeps working
and every turn pays full price. So the estimate counts the tool definitions as
well as the prompt, and declines to place a marker it does not believe in — an
unmarked long prefix costs money, a marked short one costs a false belief that
caching works, and the second is much harder to notice.

Four bytes to the token is a coarse estimate. It is used only to decide whether
to place a marker and **never** to bill anything; see §5.

artm uses the **5-minute TTL** only. The 1-hour TTL doubles the write premium
and buys nothing when requests that share a prefix start less than five minutes
apart, which describes an agent loop. A run that idles longer than that wants a
`max_tokens: 0` keep-alive, not a more expensive write.

---

# 4. Degradation: where artm has to choose

Three paths derive something rather than reading it. Each is a `Derivation`
variant, each costs `Confidence::Medium`, and each explains itself in
`confidence_note()`.

**A text-only turn is read as a question.** The model ended its turn with prose
and no tool call. It might be asking something; it might be reporting
completion. artm cannot tell, and chooses **the reading that stops**: waiting
for a user who was not asked anything is recoverable, and claiming a run
succeeded when it did not is not. The model is told in the system prompt that
this is what will happen, which is the cheapest way to not hit it.

**A `finish` with no summary takes the turn's text.** `strict: true` should make
this impossible. It degrades rather than refusing because the *decision* is
unambiguous — only the wording had to be sourced.

**A description with no narration comes from the command.** The roster line is
required even for a question: it is what you read when you glance left at six
agents. A derived one is still a line.

> **Normative.** A decision is `Certain` if and only if `derivations` is empty.

---

# 5. Cost is reported, never estimated

> **Normative.** Every figure in a `Ledger` came out of a response's `usage`
> object. artm does not tokenize, does not keep a local tokenizer to disagree
> with the server's, and does not estimate a bill.

Three decisions behind that:

**Integer nanodollars.** Every published rate is a whole number of them —
`$4.00 / MTok` is 4000, `$0.10 / MTok` is 100, a cache read at `$0.20 / MTok` is
200 — so a thousand turns add up exactly. A sum of `f64` dollars produces a
total that does not quite match the invoice, which is worse than no ledger.

**Summed per turn, not multiplied at the end.** A run may change model
mid-flight, and a server-side refusal fallback changes it without being asked.
The response's own `model` field prices the turn, not the request's.

**`input_tokens` is the uncached remainder only.** The prompt's real size is
`input_tokens + cache_creation_input_tokens + cache_read_input_tokens`. A run
that has been going for hours and reports 4K input tokens is not cheap; it is
cached. That sum is also what selects a long-context pricing tier — Haiku 5.5
costs five times as much above a 100K prompt, and it reprices the **whole**
request rather than the overflow, which for a harness whose context grows every
turn is not a footnote.

---

# 6. Failure handling

Failures split along one line: **did artm get it wrong, or did the model or the
service?**

- **artm got it wrong** → `Err(artm_core::Error)`. A missing credential, a model
  the organisation cannot use, a request the API rejected as malformed, a path
  this build does not implement. The run should stop; a retry loop around these
  turns a clear error into a slow one.
- **The model or the service** → `Ok` with `Decision::Refused`. A decline, a
  turn with no decision, a service unreachable after every retry worth making.
  These are facts about a turn, and the user needs to see them in the roster
  with a reason attached.

> **Normative.** A provider failure is always reportable as a `TaskState` with a
> reason. Never a panic. `todo!`, `unimplemented!` and `dbg!` are `deny` in this
> workspace, and an unfinished path returns `Error::Unsupported` naming what is
> missing.

## The transcript

**Status: implemented and in use; the format and its rails live here, the file
does not.** `artm-run` puts it in a run directory and `artm-run`'s `Run`
appends to it on every push, so a real agent's conversation goes through this
reader and writer. Nothing restores from one yet — that is `artmd`'s eager
spawn — which is why the rails this module has for a torn tail, a torn middle
and an unknown version are tested here rather than proven in anger.

[ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)
requires a conversation to survive the process holding it. This crate owns the
**format**, because it owns the reason the format has to be what it is. It does
**not** own the file: no paths, no `fs`, no clock. A reader and a writer over
`io::Write` and `io::BufRead`, the way `artm-shell` keeps its decision logic
synchronous over byte slices and leaves the driver thin — tested with no
filesystem at all, for the same reason.

**One JSON object per line, appended.** The in-memory `Conversation` is
append-only by construction: no `remove`, no `truncate`, no `messages_mut`. A
file that is appended to one record at a time is **the same invariant in a
second medium**, so the persistence layer cannot violate the in-memory one even
by accident. A format that rewrote the file each turn could; that is the whole
argument, and it is an argument about invariants rather than about I/O cost.

**Blocks stay opaque, and this is where that pays off twice.** A `Message`'s
content is `Vec<serde_json::Value>` because *"a thinking block carries a
signature bound to this conversation, and a round trip through a typed enum that
dropped an unknown field would invalidate it."* That decision was taken so a
turn could be **replayed to the API** unchanged. It makes a turn **writable to
disk** unchanged for free. A transcript is therefore byte-faithful without this
section asking for anything the crate was not already doing — and the rule it
inherits is strict: a record is written as it arrived and read as it was
written, and nothing in this crate may normalise, reorder or re-serialise a
block on the way through.

**The first line is a header, and it is not a message.** It carries the format
version, the model, and the `SystemPrompt`'s two parts. The system prompt is not
a message and must not be stored as one: `Conversation::new` puts the human's
task first and *"the first message must be a user message"*, so a system prompt
written into the message stream would deserialise into a conversation the API
rejects.

**Rails on the read path**, in the order they matter — a transcript is read
after a crash, so every one of these is a case that will happen:

1. **A trailing partial line is dropped, not an error.** The last append may
   have been interrupted mid-write. One lost turn is recoverable; refusing to
   load the run is not.
2. **A partial line anywhere else is an error.** A truncated record in the
   middle means the file was damaged rather than interrupted, and continuing
   would silently skip a turn — which for a signed block is worse than stopping.
3. **The restored conversation is validated before use.** `validate()` already
   exists and already checks the two properties the API cares about: it ends on
   a user message, and no two adjacent messages share a role. A transcript that
   fails it is a transcript that cannot be sent, and the caller is told that
   rather than discovering it as a 400 mid-turn.
4. **A header version this build does not know is a refusal**, naming what it
   found and what it understands — the same stance `schema_version` takes in
   [artm-config](../artm-config/SPEC.md), and for the same reason: a
   conversation half-understood is worse than one honestly unreadable.
5. **A restored conversation is reconstructed through an explicit constructor**,
   not a derived `Deserialize` on `Conversation`. A blanket `Deserialize` would
   be a back door around append-only — it can build any shape, including a
   truncated one — and the type's whole design is that no such path exists. The
   constructor says what it is doing in its name and validates on the way in.

**What the transcript records that the messages do not.** A recovered agent has
its conversation and a **new shell**: the pty, the shell's accumulated state and
the cwd a command had reached are gone by the ephemeral root's design, if it is ever taken up. The restart is
therefore a fact about the run, and it belongs in the transcript rather than
only in a log — an agent that believes it is still in the directory it `cd`ed to
three turns ago is worse than one that knows it was restarted. How that is said
to the model is `artm-run`'s to decide; that it must be said is this section's.

## Two wires, one interpreter

artm speaks the Anthropic Messages API and the OpenAI chat-completions shape.
The second is not a second provider so much as a second *vendor list*: xAI,
Groq, DeepSeek, Kimi Coding, Mistral, Together, Fireworks, OpenRouter, Cerebras,
Google's compatibility endpoint, Ollama, vLLM and llama.cpp are all that one
shape with a different base URL. See
[ADR-0048](../../SPEC.md#adr-0048--a-model-id-is-open-and-a-vendor-is-a-base-url).

**The rule that keeps them honest: `openai.rs` has no judgement in it.** It
turns a conversation into the OpenAI request shape, assembles the stream, and
turns the result back into the Anthropic-shaped `MessagesResponse` that
`interpret` already consumes. Every decision — which tool was called, whether
exactly one was, whether the stop reason means the answer can be trusted, what
it cost — is then made once, by the same code, for both vendors.

A second copy of that logic would have drifted, and in the direction nobody
notices: the Anthropic path would keep the rule that two actionable calls in one
turn is a refusal rather than a vote, and the OpenAI path would quietly pick the
first.

Four translations are easy to get wrong and each has a test named for it:

- **`prompt_tokens` includes cached tokens; Anthropic's `input_tokens` does
  not.** Copying the field across double-counts the cache, and a long run is
  mostly cache, so the error grows with the thing it measures.
- **Tool arguments are a JSON *string*, not an object.** A model emitting
  malformed JSON there is common, and it must arrive as `MalformedToolUse`
  rather than as a panic or an empty command.
- **A tool result is its own message with role `tool`**, directly after the
  assistant message that called it. One Anthropic user message carrying three
  `tool_result` blocks becomes three OpenAI messages.
- **The bash tool has no schema on the Anthropic wire** — it is a server-side
  tool type there — so one has to be written out here, and it has to produce
  exactly the `{"command": "..."}` the interpreter reads.

## The catalogue is configuration, and the model list is asked for

`vendor.rs` holds **endpoints and the names of environment variables** -- things
that do not change -- and refuses to hold model ids, which turn over every few
weeks. Two consequences, and both of them are the point:

- **A `Catalogue` is a value built from a configuration, not a `static`.** The
  built-in table is fourteen entries of convenience; `[[provider.vendors]]` adds
  the user's own, and an entry whose id matches a built-in replaces it in place,
  so a gateway standing in front of a known vendor is expressible without a
  second name for it. `Vendor` is owned rather than `&'static` for exactly this
  reason -- a `&'static` into a `const` table is what a table nobody can add to
  looks like in the type system. `Vendor::validate` holds every entry, artm's
  own included, to the rule that makes Azure absent: a vendor the setup page
  offers and the backend cannot reach is worse than a vendor that is missing.
- **`models.rs` asks the endpoint what it serves.** One `GET /models` per
  vendor, one parser for both wires -- they differ in the auth header and in
  nothing this reads -- and five verdicts rather than a boolean, because *no key
  on this machine*, *this gateway has no catalogue* and *this key was refused*
  send a user to three different places. A 200 carrying no `data` array is
  `Unreachable` and never an empty catalogue: a proxy answering every path
  returns one, and "this vendor serves nothing" is the one answer it must not
  give. Nothing retries: a listing is a question about now, asked while somebody
  waits.

## A model id is open, and an unknown one is not priced

`Model` is any id up to 64 bytes, still `Copy`, with the four Anthropic ids as
associated constants. The near-miss check the closed enum existed for lives in
`Model::anthropic_checked`, which fires on an unrecognised `claude-*` id and is
silent about everything else: a 404 from a typo'd Claude id says nothing useful,
and artm is not the authority on anybody else's catalogue.

**`Usage::cost` returns `Option<Cost>`, and `None` is the answer rather than a
gap.** artm has price lists for four models and cannot maintain one for every
vendor — it would be wrong within a month and wrong silently. An unpriced turn
reports its tokens, which the response carried, and declines to turn them into
money. `Ledger` counts `unpriced_turns` separately, and `total_cost()` is `None`
as soon as one turn is unpriced, because a partial total presented as a total is
the lie rather than the absence.

This also removed a quieter bug. `interpret` used to bill a model id it could
not parse at the rates of the model that had been *asked for* — a number that
looked authoritative and was invented, in the one module whose whole premise is
that nothing in a ledger is estimated.

## The retry rails

`classify` is a **pure function** of the failure, the attempt number and a seed
— no clock, no sleeping, no I/O — which is what makes each rule a test name.

1. **429 retries**, honouring `retry-after` (capped), **except** a spend-cap 429
   (`error.details.error_code == "enforced_spend_limit_reached"`), which retrying
   cannot clear until a human raises a limit.
2. **500, 502, 503, 529 retry** with exponential backoff. 529 is
   `overloaded_error` and is what a busy afternoon actually produces.
3. **A timeout or transport error retries.** Stated plainly because it is a
   judgement call: a Messages request is not idempotent in billing terms, so a
   request received whose response was lost gets paid for twice. artm retries
   anyway — a lost turn mid-run costs far more than one duplicated call.
4. **A truncated stream retries.** No `message_stop` means no turn, and nothing
   partial worth keeping.
5. **400, 401, 402, 403, 404, 413, 422 never retry**, and never soften into a
   refusal either.
6. **Malformed tool-use JSON retries once.** A model-side flake; a second
   sample usually parses, and a third attempt would be superstition.
7. **A turn truncated at `max_tokens` does not retry at all.** The same request
   would spend the same budget to be cut off in the same place. Raising the
   ceiling is a decision, not a reflex — so the refusal names the ceiling,
   because that is the one number a human needs.
8. **Attempts are capped**, and the refusal says how many were made.

Backoff is exponential with **full jitter from a deterministic hash**, not from
a random number generator. That is not squeamishness about a dependency: it
makes the schedule a pure function of `(attempt, seed)` and therefore testable —
that the spread is real, that the ceiling holds, that six concurrent runs do not
march in lockstep. Six agents sharing a rate limit and then retrying at the same
instant is the thundering herd this exists to break up.

## Timeouts

An **inactivity** deadline, not a total one. A hard total would kill a
legitimately long turn: a `max`-effort turn on a hard problem runs for minutes,
and the only thing distinguishing it from a dead socket is that bytes keep
arriving.

---

# 7. The pinned facts

Model ids, prices, context windows, cache minimums, default efforts and — most
of all — **the parameters that are rejected** live in `model.rs` with the date
they were verified, and are asserted in tests.

The rejections matter more than the capabilities, because each is a 400 that an
older integration would walk straight into: `temperature`, `top_p` and `top_k`
on API version `2026-10-21`; `thinking.budget_tokens`; `thinking: {"type":
"disabled"}`; a forced `tool_choice`; an assistant prefill; a `fallbacks` list
on Haiku 5.5. Encoding them as per-model predicates means the request builder
*cannot* assemble a body the model will reject.

Two further choices:

- **The API version is pinned, not "latest".** A client that follows whatever
  the server defaults to cannot be tested.
- **Effort is always sent explicitly.** The defaults are not uniform — `medium`
  on Opus 5.5 and Haiku 5.5, `high` on Sonnet 5.5 and Fable 5.2 — so the same
  request would think harder on one model than another purely by omission.
  Pinning a model's own default renders identically and so caches identically;
  it costs nothing.

`thinking` is **omitted entirely**, which means adaptive. Every explicit form is
either a 400 on at least one of the four or a conditional artm has no use for.

---

# ADR-0017 — The decision composes with `TurnIntent` rather than restating it

**Decision.** `Decision::Act` carries an `artm_shell::TurnIntent`.
`artm-provider` depends on `artm-shell`, and there is no second
Command/Question/Done enum anywhere in the workspace.

**The alternative, and why it loses.** The obvious layering is for the provider
to know nothing about the shell: define `ProviderDecision::{Command, Question,
Done, Refused}`, and let `artm-run` map it onto `TurnIntent`. That keeps
`artm-provider` from depending on a crate that pulls in `artm-pty` and `rustix`,
neither of which it uses.

What it buys is a `match` in the run loop with four arms and no compiler
opinion about whether they are the right four. A fifth kind of turn — a restart,
a suspend, a decision to hand the shell to the human — appears on one side of
that mapping and has to be remembered on the other. **A conversion is exactly
where a variant quietly stops being handled**, and this particular conversion
would sit in the hottest, least-tested part of the system.

Composing instead means `TurnIntent`'s own invariant does the work.
artm-shell's comment on it is the argument: *"Exactly one of these, which is why
it is an enum rather than a struct of optional fields: 'a command and also a
question' is not a thing a turn can be, and a type that can represent it is a
type somebody will eventually construct."* The same reasoning applies one layer
up. If a turn is one of three things, there should be one type that says so.

**What is given up.** A dependency edge from the provider to the shell, and with
it a build-time coupling: a change to `TurnIntent` breaks this crate. That is
the intended behaviour — a change to what a turn *is* should break the code that
decides them.

**What is not given up.** `TurnIntent` is pure data with no I/O, so nothing in
`artm-provider` touches a PTY, and the transitive dependencies are inert.
`TurnDecision::into_request` completes the composition in the other direction:
the provider hands the run loop the `TurnRequest` artm-shell already dispatches,
and returns `None` for the three decisions that never touch the shell. The run
loop's job shrinks to a budget and a call.

---

# ADR-0017b — `Pin<Box<dyn Future>>`, not `async fn` in the trait

**Decision.** `Provider::turn` returns `Pin<Box<dyn Future<Output = Result<TurnDecision>> + 'a>>`,
with no `Send` bound.

**Why not `async fn`.** It is more pleasant to write and would be `!Send` for
free, but it is not dyn-compatible, and artm genuinely needs
`Box<dyn Provider>`: the run loop picks a backend from configuration and the
test suite substitutes `ReplayProvider` for the real one. The alternatives are
an enum edited for every backend, or the `async-trait` crate — a dependency to
generate the three lines an implementor writes by hand.

**Why no `Send`.** artmd runs tokio's current-thread scheduler with a
`LocalSet`. The multi-threaded scheduler would force `Send + 'static` on every
task and therefore a mutex around session state, to buy parallelism the per-pane
work does not need. A `Send` bound added here for symmetry propagates outward
and eventually requires the lock the architecture exists to avoid.

---

# 8. The test seam

> **Normative.** No unit or integration test in this crate makes a network
> call. A test that must is `#[ignore]`d with a reason, as
> `artm-shell/tests/real_bash.rs` is.

`ReplayProvider` answers from a recording through **the real decoder, the real
interpreter and the real retry rails**. It stubs nothing: a recording is bytes,
and the bytes go through `SseDecoder`, `Assembler` and `interpret` exactly as a
live call's would. What is under test is the decision logic, not a parallel
implementation of it.

It does not fake a clock either. Retry waits are recorded as a list rather than
slept, so a test about the rails runs in microseconds and a test that forgot to
assert on them fails rather than hangs.

The recorded run lives in `tests/fixtures/agent-run.sse` as a reviewable
transcript, so re-recording it is a file edit rather than a code change. It is
hand-written against the published event shapes rather than captured from a live
call, because a capture carries request ids and a signed thinking block bound to
one account's conversation — the second of which would be replayed at the API by
anyone using the file as a starting point.

**Chunk boundaries are replayed at several sizes.** The daemon reads whatever the
kernel has, so an SSE event can be split anywhere: between `data` and its colon,
inside a UTF-8 sequence, between the two newlines that close a frame. A decoder
that only works on whole frames works right up until production.

The **live** suite (`tests/live_api.rs`, ignored) exists for the one thing replay
cannot cover: that the request artm builds is still a request this API accepts.
Every other test asserts against artm's own idea of the wire, and the wire is a
promise to another program that changes. Only that suite notices when a parameter
is retired, a beta header stops being accepted, or a model id is withdrawn. It is
written to cost as little as possible: Haiku, low effort, one trivial turn.

---

# Open decisions

- **Nothing calls this crate.** `artm-run` is empty, so no loop assembles tool
  results, applies a run budget, or decides when to stop. That is the next
  crate's job.
- **No run-level spend budget.** `Ledger` reports; nothing refuses a turn for
  being the thousandth, and nothing stops a run at a dollar ceiling. The
  decision function belongs here (it is a pure function of the ledger), the
  enforcement belongs in the run loop, and neither exists.
- **One provider.** The trait is the point of the crate and there is one
  implementation of it plus a replay harness. A second backend is not planned;
  the trait exists so that the run loop is not written against `reqwest`.
- **No `bash` restart.** Needs a `TurnIntent` in artm-shell; refused with a
  reason until it has one.
- **Haiku 5.5's cache-read rate is derived, not published.** The generic ~0.1x
  rule is applied and the derivation is recorded at the site. It is the one
  number in `model.rs` that is not a quoted figure.
- **No `count_tokens` call.** artm cannot tell a user how large a prompt is
  before sending it, so the 512-token cache minimum is judged by a byte
  heuristic. A `POST /v1/messages/count_tokens` call would make it exact, at the
  cost of a round trip per prompt change.
