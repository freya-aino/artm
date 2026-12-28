# artm — specification

**Status: to-be.** What artm is meant to be, and the rules that hold across all
of it. For what exists today, see [README.md](README.md).

Per-component specifications live **beside the code they describe**, one
`SPEC.md` per crate, each paired with a `README.md` stating that component's
current state. There is no separate specification tree.

## What artm is

A terminal multiplexer that **is** the agent harness, rather than one that
drives somebody else's coding-agent CLI through a pty.

That is a change of kind, not of degree, and it is recorded as
[ADR-0030](#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses). artm calls
a model provider itself, receives a **structured turn decision**, and runs the
resulting command in a bash shell it framed. Everything it reports about a run is
therefore something it did or observed out of band, not something it inferred
from the bytes on a screen.

The difference shows up in what a pane knows about itself: not just a terminal
but possibly an **agent run**, with a task state, a worktree, a sandbox and an
outcome. The single most important thing artm does is still to notice that a run
is **waiting for you** and tell you so — `AwaitingInput` is the state the whole
product exists to surface. What changed is that it is now a fact. artm holds the
turn decision, so `AwaitingInput` means *the model returned a question*, not that
a regex matched a prompt-shaped line.

Everything else follows from wanting that to be true without lying: framing a
shell well enough that a turn is observable, safety rails in front of
destructive operations, isolation around what the model asked for, and a daemon
your runs outlive.

## Architecture

```
artm (client) ──socket── artmd (daemon) ──pty── artm-agent (one harness)
    │                        │                        │  ──pty── bash, sandboxed
 artm-term            artm-session, artm-grid         artm-run ─┬─ artm-provider ─→ model
    │                                                           ├─ artm-sandbox
    │                                                           ├─ artm-worktree
    └──────── artm-proto ────────┬──────────────────────────────┴─ artm-shell ── artm-pty
                                 │
                        artm-core, artm-config
```

Three processes, and the third is new. The daemon owns every pty, runs terminal
emulation, holds session and run state and serves clients; the client owns the
user's terminal and nothing else; and **a harness is a process per agent** —
`artm-agent` holds one model, one conversation, one worktree and one sandbox,
and shows a chat rather than a shell
([ADR-0038](crates/artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)).
**Sessions survive client exit** — that is the reason for the first split; an
agent that can be reasoned about, killed and reported on its own is the reason
for the second.

> The daemon used to contain a turn loop of its own, from before the harness was
> a process: `SpawnRun`, `launch.rs` and the `Control`/`Update` channels. All of
> it is gone. `SpawnRun` is refused with a sentence naming `artm agent spawn`,
> and the daemon holds no credential, no model client and no sandbox — one
> request excepted, the free provider probe behind `artm provider check`, which
> [artmd/SPEC.md](crates/artmd/SPEC.md#the-one-thing-that-still-reaches-a-provider)
> argues for and names as a wart.

| Crate | Role | Spec |
|---|---|---|
| `artm-core` | Shared ids, geometry, errors, slot map, task state | [SPEC](crates/artm-core/SPEC.md) |
| `artm-config` | Schema, layering, provenance, trust gate, keymap | [SPEC](crates/artm-config/SPEC.md) |
| `artm-grid` | Terminal emulation, scrollback, damage, deltas | [SPEC](crates/artm-grid/SPEC.md) |
| `artm-pty` | PTY allocation and child supervision | [SPEC](crates/artm-pty/SPEC.md) |
| `artm-proto` | Wire protocol: messages, framing, codecs, events | [SPEC](crates/artm-proto/SPEC.md) |
| `artm-session` | Session, window, pane model and layout algebra | [SPEC](crates/artm-session/SPEC.md) |
| `artm-worktree` | Git worktree lifecycle, origin tracking, removal rails | [SPEC](crates/artm-worktree/SPEC.md) |
| `artm-shell` | The bash turn harness: framing, capture, leases, budget | [SPEC](crates/artm-shell/SPEC.md) |
| `artm-provider` | Model providers: the call that returns a turn decision | [SPEC](crates/artm-provider/SPEC.md) |
| `artm-run` | The turn loop that joins provider, shell, sandbox, worktree | [SPEC](crates/artm-run/SPEC.md) |
| `artm-agent` | The harness binary: one agent, one context, one chat | [SPEC](crates/artm-agent/SPEC.md) |
| `artm-sandbox` | Bubblewrap isolation around a run and its commands | [SPEC](crates/artm-sandbox/SPEC.md) |
| `artm-term` | Client terminal: raw mode, input, compositing, ANSI | [SPEC](crates/artm-term/SPEC.md) |
| `artmd` | The daemon binary | [SPEC](crates/artmd/SPEC.md) |
| `artm` | The client binary and CLI | [SPEC](crates/artm/SPEC.md) |
| `artm-tests` | Cross-crate integration tests; no public API | [SPEC](crates/artm-tests/SPEC.md) |

**Every crate now carries both documents**, which this section has recorded as a
failing gate since it was written. The last two were `artm-run` — neither
document, and three ADRs cited from its source (0027, 0028, 0029) that existed
nowhere, now written from what the code does rather than from what it was once
meant to do — and `artm-tests`, whose SPEC is about what may be *put* in it,
since it has no behaviour of its own.

**Nothing in the table is a placeholder any more.** This document described
`artm-provider` and `artm-run` as a single `//! placeholder` line each in three
separate places, and went on saying it after they were built; the claim is
retracted everywhere it appeared. Measured on 2026-12-12, `artm-provider`
carries 151 tests and `artm-run` 90, and `artm-run`'s turn loop grew its first
tests when `artm-agent` needed a turn to report what it had done.

## Cross-cutting rules

These hold everywhere and are not negotiable per crate.

**~~Zero C.~~ Retired, 2026-12-11.** This document asserted in three places that
no artm code needs a C library, because every Linux syscall went through
`rustix`'s pure-Rust `linux_raw` backend. **The invariant is gone, deliberately
spent**, and it is retracted here rather than deleted: a specification that loses
an invariant should say it lost one, and say what it bought.

The root `Cargo.toml` records the reasoning, and it is quoted rather than
restated because the manifest is where the decision is enforced:

> The dependency ceiling and the libc ban that used to govern this list were
> retired when artm became the harness rather than a driver of other harnesses:
> talking to a model provider means TLS, and TLS means a dependency tree no
> hand-rolled syscall layer can replace. What survives is the taste behind them
> — nothing enters this list to save an afternoon.

Measured on 2026-12-11, with `cargo tree -i libc --color never`: `libc 0.2.191`
is a **normal** dependency, reached by two independent routes. The first is
`tokio → signal-hook-registry → errno → libc`, so every crate that uses tokio
links C whether or not it wants signals. The second is the whole TLS stack:
`reqwest → hyper-rustls → rustls → ring → getrandom → libc`, plus `mio`,
`socket2`, `h2`, `hyper-util` and `tokio-util`. `rustix` itself is still clean,
and that still matters — see [ADR-0034](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)
for what was kept and why.

What survives of the rule: **artm's own syscalls still go through `rustix`**, not
through `libc` bindings artm writes. The invariant was about artm's code, and
that part of it is unchanged. What is retracted is the claim about the linked
binary, which was always the stronger and more quotable half.

**`unsafe_code = "forbid"`, with one audited exception.** The `pre_exec` closure
in [artm-pty](crates/artm-pty/SPEC.md#what-pre_exec-must-do), which cannot be
written any other way. That crate relaxes the lint at crate level and sets
`undocumented_unsafe_blocks`. Nowhere else.

This was two exceptions until commit `6502acb`. artm-term relaxed the lint for
its panic-hook tty restore; Group A's fix replaced the raw `i32` in the
registration with a `Weak<OwnedFd>`, which removed the crate's last `unsafe`
block, and the relaxation was taken back in the following commit. The workspace
now contains **exactly one `unsafe` block**, in `crates/artm-pty/src/spawn.rs`.
The line number this sentence used to carry went stale the first time the
block's SAFETY comment was rewritten; `scripts/check-unsafe.sh` is what keeps
the claim true, and it checks the file.
An audited exception with nothing left to audit is a door left open, and that one
opened onto the most dangerous code in the project.

**Dependencies are spent, not accumulated.** The tight ceiling this section used
to state — 16 direct third-party crates, 59 third-party lock packages, "measured
2026-12-10" — was retired with the zero-C rule, by the same decision and for the
same reason: the pivot bought a TLS and async stack that no ceiling set before it
could accommodate. Retiring a limit is not the same as having none, so the
replacement is an argued one: **nothing enters `[workspace.dependencies]` to save
an afternoon**, every version is pinned and verified against crates.io, and a new
direct dependency wants a sentence in a spec saying what it does that artm should
not do itself. It is still why
[ADR-0006](crates/artm-worktree/SPEC.md#adr-0006--go-through-the-git-binary)
shells out to `git` rather than adopting a Rust git implementation — that
argument was never about the count.

The measured baseline, on **2026-12-12**: **16 direct third-party crates** in
`[workspace.dependencies]` (every crate in the workspace takes its dependencies
from there — no member declares a version of its own), expanding to **174
third-party packages** in `Cargo.lock` alongside artm's own 16, 190
`[[package]]` entries in total. The jump from 59 to 174 is almost entirely
`reqwest`/`hyper`/`rustls`/`tokio` and their transitive graphs. The direct count
went *down* by one in commit `1d523b5`, which dropped `regex`: the config rework
left it with no consumer, and a dependency with no consumer is the cheapest kind
to spend.

> The **enforced** ceiling lives in `scripts/check-deps.sh`, not here — 20 direct
> and 190 third-party lock packages, which is headroom rather than a target.
> Keeping the number in one place is deliberate: a limit written here *and* in
> the gate is how the stale 16/59 pair survived three commits past its own
> retirement. This section owns the measured baseline and the argument; the
> script owns the threshold.

**No locking below artmd, and therefore a current-thread runtime.** This
document used to say "no async runtime; the daemon is a single-threaded `epoll`
loop". The first half is retired and the second half is reshaped, by
[ADR-0033](#adr-0033--tokios-current-thread-scheduler-with-a-localset). `artmd`
runs **tokio's current-thread scheduler with a `LocalSet`**. The manifest states
the reasoning, and it is the invariant that drove the choice rather than a
preference about executors:

> every crate below artmd owns its state behind `&mut self` with no locking, and
> the multi-threaded scheduler would force `Send + 'static` on every task and
> therefore a mutex around session state, to buy parallelism the per-pane work
> does not need. `spawn_local` keeps tasks `!Send` and that invariant intact.

So **one thread still owns all mutable state and there is still no locking** —
which was always the substance of the old rule. What changed is that the thread
is driven by an executor instead of a hand-written `epoll` loop, because a run
now makes an HTTPS call to a model provider, and `reqwest` is not something a
single `epoll` loop drives.

The old corollary — "this is why the MCP shim is a plain JSON-RPC relay rather
than an SDK client" — is doubly dead: MCP brokering was deleted with `artm-agent`
([ADR-0031](#adr-0031--drop-mcp-brokering)), so there is no shim to justify.

**`todo!`, `unimplemented!` and `dbg!` are `deny`.** An unfinished path returns
`Error::Unsupported` with a message naming what is missing. A half-built artm
must fail cleanly, never panic — and must say what it cannot do rather than
pretending.

**What artm reports about a run, it either did or observed.** This replaces the
old rule, "heuristics declare themselves". That rule existed because artm used to
guess: it read the rendered screen tail, matched regexes against it, and carried a
`Confidence` so a consumer could discount the guess. artm dispatches the command
now, so [`TaskState`](crates/artm-core/SPEC.md#task-state) opens with the
sentence that replaced the whole stance:

> These are facts, not guesses.

`TaskState::Unknown` survives, and is still a real answer, but its scope has
narrowed to one case: a shell whose framing broke. It should now be rare enough
that seeing it is worth investigating, where it used to be the honest answer to
an ordinary ambiguity.

`Confidence` survives too, redefined along the same axis. It no longer grades how
much to trust a classifier; it grades **how directly the fact was obtained**.
`Certain` is observed — an exit status read out of band, a child that exited, a
field the model stated. `Medium` is derived — a turn's text whose cursor motion
was resolved rather than honoured, or substituted from the rendered screen.
`Low` means something was inconsistent and artm is reporting its best reading:
the shell's framing channels disagreed, or a rendered fallback had to be taken
from a pane resized mid-turn. Where `artm-shell`'s three framing channels
disagree, **the turn says so** rather than averaging them.

**Destructive operations answer to numbered rules.** Removal decisions are pure
functions of observed state, they report **all** applicable refusals at once, and
each refusal names the rule that produced it. See the
[worktree removal rails](crates/artm-worktree/SPEC.md#worktree-removal-rails),
which survive the pivot unchanged and are the pattern for anything added later.

The cache collection rails were **deleted** with `artm-agent`
([ADR-0032](#adr-0032--drop-the-cache-layer)), and the rule's second set of rails
is now `artm-sandbox`'s: the decisions about what a model-dispatched command may
reach, built to the same shape and argued in
[its spec](crates/artm-sandbox/SPEC.md#2-the-rails). So the rule governs two sets
again, and the one that replaced the cache rails guards something that matters
considerably more.

**The product stays minimal, and that is a constraint on this document too.**
Every section below describes something artm must do, and the count of those is
the thing most likely to kill it. So a decision recorded here is not a thing to
build next: it is a thing artm is *allowed* to build, and the order matters more
than the list. For the isolation stack the order is explicit and it is three
items long —

1. **A cgroup leaf per run, in the daemon**, with `memory.oom.group` and
   `cgroup.kill`. **Landed** (`artmd::cgroup`, 2026-12-13): a leaf per run, the
   bounds written before anything is forked into it, the child joining it
   between `fork` and `exec`, `memory.peak` and `pids.peak` read after, and
   `cgroup.kill` to reclaim. It needed no dependency, as predicted, and it cost
   one thing that was not predicted — a `cgroup` field on
   `artm_pty::PtyConfig`, because the daemon cannot join a cgroup on another
   process's behalf without a race. Of the two holes it was meant to close, it
   closed one: a run now has a resource bound, and **run directories are still
   never reclaimed** — the cgroup half of reclamation is done and the filesystem
   half is not.
2. **A seccomp denylist in the agent**, through `--add-seccomp-fd`, including
   `io_uring_setup`. One lock package, measured, and no new `unsafe`.
3. **Landlock self-restriction in the agent** at ABI 6, which closes the
   signal-reach gap [ADR-0016](crates/artm-sandbox/SPEC.md#adr-0016--share-the-pid-namespace-do-not-unshare-it-by-default)
   names as the price of refusing a uid mapping.

The first was close to free and is done. The second should be too. The third is
the only one that costs a dependency-gate argument. **Anything not on that list is deferred by default**,
including [the deferred ephemeral root](SPEC.md#considered-and-deferred-the-ephemeral-root)'s
ephemeral root — a decision that is accepted, argued, and deliberately not
next. A spec that says what *not* to build yet is doing more work than one that
says what to build.

**Isolation is layered, and each layer is applied by the only process that
can.** A command a model wrote is bounded by four mechanisms, not one:
`bwrap`'s namespaces and mounts, a seccomp filter over syscalls, a Landlock
domain over paths, ports and signalling, and a cgroup over memory and pids. Two
of those are **self-applied** — `seccomp(2)` and `landlock_restrict_self(2)` act
on the calling thread and its children, so no process can impose them on
another — and that mechanical fact, not a preference, is what puts enforcement
in the harness and reclamation in the daemon. The rule is
[ADR-0039](#adr-0039--how-a-run-is-isolated-and-who-applies-what); the stack is
[layered enforcement](crates/artm-sandbox/SPEC.md#layered-enforcement).

Two corollaries that are easy to lose. **The daemon holds host levers, never
policy about a model's command** — it may kill a run it knows nothing about, and
may not decide what that run was allowed to attempt. And **a bound is a
precondition, not a hardening pass**: an ephemeral root is a tmpfs, a tmpfs is
RAM, so the memory bound is what makes
[the deferred ephemeral root](SPEC.md#considered-and-deferred-the-ephemeral-root) safe rather
than merely tidier.

**Configuration a repository supplies is untrusted.** Cloning a repository must
not grant it the ability to run commands. Trust is bound to file content, and
execution is a separate grant. See the
[trust gate](crates/artm-config/SPEC.md#the-trust-gate).

## Compatibility and versioning

Two version numbers are user-visible, and they promise different things.

**The wire protocol.** `PROTO_MAJOR` is in the socket path, so a major bump is a
hard break a client discovers at `connect`. `PROTO_MINOR` is additive only: a
peer one minor ahead is clamped, never refused. Because postcard cannot skip
unknown variants, *every* additive change rides a negotiated
[`Features`](crates/artm-proto/SPEC.md#feature-negotiation) bit — that is a
protocol rule, not a style preference.

`PROTO_MAJOR` is still **0**, so nothing is frozen yet. At 1.0 the following
become permanent, and the golden tests in `crates/artm-proto/tests/golden.rs`
are what make that promise keepable: every enum variant tag, every feature bit
value, the frame header layout, and the socket path shape.

**The configuration schema.** `schema_version` is checked on load and a value
this build does not understand is refused outright, with a message naming what
it does understand. A schema change that would silently reinterpret an existing
key must bump it; adding a defaulted key must not.

## What CI must enforce

**CI exists.** `.github/workflows/ci.yml` runs six jobs covering eleven gates, and
every one of them is either a `cargo` invocation or a script in `scripts/`, so a
contributor can run the identical check locally. The workflow deliberately uses
no third-party actions beyond checkout, the toolchain and the cache: this
project's dependency discipline extends to its supply chain, and a gate nobody
can read is a gate nobody trusts.

The **Today** column was re-measured on 2026-12-12 on the tree this document
describes, each by the command in the Check column, in this repository's own
`target/` with no sibling worktree present. The earlier measurement used a
private `CARGO_TARGET_DIR`, which is the stricter way to do it and the one to
use when a worktree exists: a shared directory can serve a sibling branch's test
binary and quietly inflate a count.

**All eleven pass.** That is new, and this section is the place it is least
welcome: four of the rows below carried a failure of their own, and the paragraph
after the table argued that a gate naming a real defect is worth more than one
introduced green. The argument stands and the four defects were simply fixed, by
the passes that added `rustfmt.toml`, cleared the clippy backlog, resolved two
intra-doc links and brought `artm-term` into the test runner under a memory cap.
What each row records in place of a failure is **what it was failing with**,
because a gate's history is the only evidence that it ever caught anything.

| Gate | Check | Today |
|---|---|---|
| Build | `cargo check --workspace --all-targets --locked` | **Passes**, zero warnings. It was failing when the gate was written — four `E0433`s over a `CellText` missing from an import in artm-term's test code — which is the case for `--all-targets`: a test that stopped compiling is a test that stopped running, and nothing else here would notice |
| Lints | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **Passes, zero warnings.** It was 50 across 8 crates when CI landed, then 40 across 6, and each crate's own pass cleared its own. The three `cast_possible_truncation` sites — the ones the workspace lint set exists for, in a project that is a pile of conversions between terminal coordinates, byte counts and syscall returns — were the last to go |
| Formatting | `cargo fmt --all --check` | **Passes, zero diff sites.** It failed at 766 sites across 67 files, and the diagnosis held: `rustfmt.toml` now exists and sets `use_small_heuristics = "Max"`, which is what this tree's compact style was always asking for and which accounted for about four fifths of the count on its own. The rest was genuine drift and was formatted away in one commit |
| Tests | `scripts/test.sh` — per-crate, redirected, stdin detached, timeout-bounded | **Passes: 2,633 tests** over all seventeen crates, plus 30 `#[ignore]`d, measured on 2026-12-26 with `scripts/test.sh` after the code-review fixes. artm 687, artmd 303, artm-agent 253, artm-provider 219, artm-config 172, artm-shell 167, artm-run 167, artm-term 157, artm-proto 99, artm-grid 94, artm-worktree 77, artm-session 72, artm-sandbox 66, artm-pty 40, artm-paint 28, artm-core 27, artm-tests 5. Every figure here is a measurement with a date — re-measure rather than reconcile, which is [AGENT.md](AGENT.md)'s rule and the reason this row was 1,452 for longer than it was true. No crate has none, which this row recorded as four until the client, the daemon, the provider and the run loop each got their own pass. The count went *down* by 5 when `artm-core::token` was deleted: tests of a type nothing used were the only thing keeping it alive. artm-term is included rather than refused: the runner caps its memory, which is what made it safe to run at all |
| Dependency ceiling | `scripts/check-deps.sh` — 20 direct, 190 third-party lock packages | **Passes**: 16 direct, 174 third-party of 190 `[[package]]` entries |
| Duplicate versions | `scripts/check-dup-lock.sh` — no crate is *compiled* at two versions for a supported target | **Passes**, with one self-expiring exception: `base64` 0.22.1 + 0.23.1, inside reqwest's own tree. `syn` was resolved by a dependency update; `embedded-io`, `getrandom` and `windows-sys` are in the lock but compiled by no target artm ships to |
| Unsafe audit | `scripts/check-unsafe.sh` — exactly **one** crate relaxes `unsafe_code`, and only `artm-pty/src/spawn.rs` contains `unsafe` | **Passes.** One relaxation (`crates/artm-pty/Cargo.toml`), one block (`spawn.rs`). This document said "exactly two" of each, and is wrong in the *tighter* direction |
| Docs | `RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps --locked` | **Passes.** Both unresolved intra-doc links are fixed: `artm-worktree/src/lib.rs` wanted `worktree::Origin` rather than `Origin`, and `artm-shell/src/capture.rs` cited a `Self::feed` that does not exist |
| Markdown links | `python3 scripts/check-md-links.py` — every relative link and anchor resolves | **Passes**: 405 relative links across 38 files, 250 of them anchored. It has been green since `artm-provider` and `artm-run` grew the SPECs the last broken links pointed at, and it earned its keep again the day `artm-core`'s epoll-token section was retitled and two other specs were still pointing at the old anchor |
| Licences | `scripts/check-licences.sh` | **Passes**: both texts present, all 16 manifests agree |
| Component docs | `scripts/check-docs.sh` — every crate carries both a `SPEC.md` and a `README.md` | **Passes, all sixteen** — for the first time since this table was written, and enforced in CI as of the same commit. The gate deliberately checks only that the files exist and are not empty: judging a SPEC's contents is a review question, and a template would have made `artm-tests`' SPEC worse rather than better |

**There is deliberately no `libc` gate**, and the row that used to assert one has
been deleted rather than marked failing. `libc 0.2.191` is a normal dependency by
two routes, by design — see
[ADR-0034](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling). A
gate for a retired invariant is worse than no gate, because somebody eventually
makes it pass.

**No gate fails on the current tree, and none is marked `continue-on-error` or
otherwise softened.** This paragraph used to open "four gates fail", and the
reason it is worth rewriting rather than deleting is that the argument it made
is the one that got them fixed: a gate introduced green and kept green is worth
less than one that names a real defect on the day it lands. Four did, four were
fixed, and the rows above keep what each was failing with. The stale 16/59
ceiling two sections above remains the argument's own best illustration, because
a number nobody re-measured outlived its subject by three commits — and the
staleness this very paragraph had acquired by 2026-12-12, asserting four
failures over a table in which every row said *Passes*, is the second-best.

**artm-term is in the test gate**, and the exclusion this section used to
require is withdrawn. It was excluded while its test binary was killing its
controlling session; the cause was found and it was never a terminal bug.
`Compositor::diff` had an infinite loop that allocated at roughly 370 MB/s, and
`systemd-oomd` took the cgroup scope the terminal was in — which is why `setsid`
and redirecting all three descriptors made no difference, and why neither killed
run ever reported a panic. **A memory cap is the containment that matches that
hazard**, and `scripts/test.sh` applies one, in a cgroup scope of its own where
the machine provides one. The crate declares and passes **90** tests under it,
up from the 68 it declared when the fix landed. [AGENT.md](AGENT.md) carries the
full account, and it is the best piece of writing in this repository for a
reason worth reading it for: the audit that asked "can this reach a file
descriptor?" was done, was correct, and could not have found this.

## Testing strategy

Four kinds of test, each with a different job:

- **Unit tests in-module**, named as sentences that state the requirement
  (`stale_key_does_not_alias_a_recycled_slot`). A requirement in a spec should be
  findable as a test name, and the specs cite them for that reason.
- **Golden byte tests** for anything whose encoding is a promise to another
  process — the wire protocol, and now also the bash rc file `artm-shell`
  renders. These exist to fail when a variant is inserted in the middle of an
  enum, or when the rc file stops emitting what the parser expects.
- **Property tests** where the invariant is universal rather than exemplary: the
  layout tiling in [artm-session](crates/artm-session/SPEC.md#the-tiling-invariant),
  and frame reassembly under arbitrary chunk boundaries.
- **Transcript replay for anything whose counterparty is another program.** This
  bullet used to read "for anything heuristic", and replayed a recorded agent
  session through the state classifier. There is no classifier to tune now. What
  replay is for instead is the **protocol between artm and the shell it framed**:
  `crates/artm-shell/tests/transcript.rs` drives the turn harness end to end
  against a `FakeShell` that reads what artm actually wrote into
  [`MockSupervisor`](crates/artm-pty/SPEC.md#the-test-seam) and answers with the
  bytes and control records a real bash produces. Every scenario is replayed at
  several chunk sizes, because a mark split across two reads is the classic way
  framing breaks. That is a stronger reason for `MockSupervisor` than the old
  one: the rc file is a promise to another program, and nothing else checks that
  both halves still agree.

**Cross-crate integration tests belong in their own member crate.**
`crates/artm-tests` exists and carries 5 of them; they go there rather than in a
`tests/` directory at the workspace root, because the root manifest is virtual,
so cargo never builds such a directory and a test placed there is silently never
run. That is a mistake this project has already been positioned to make, and the
crate is what prevents it.

Anything that forks, spawns, or touches a terminal runs redirected, detached and
timeout-bounded. That is a hard rule for agents and a strong default for people;
[AGENT.md](AGENT.md) is normative for the former. Two suites fork real programs:
`crates/artm-shell/tests/real_bash.rs`, whose 7 tests are `#[ignore]`d precisely
so that forking a bash onto a pty is a deliberate act, and
`crates/artm-worktree/tests/git_cli.rs`, whose 7 tests spawn `git` against
scratch repositories.

## Licensing

`MIT OR Apache-2.0`, as the manifest declares, and **both texts are now in the
tree**: `LICENSE-MIT` and `LICENSE-APACHE` at the root, verbatim, with the
copyright line filled in. This section previously recorded their absence as a
packaging defect — a manifest promising a licence whose text is missing is
something `cargo publish` rejects outright — and that defect is closed.
`scripts/check-licences.sh` keeps it closed by checking that the texts are
present, that their placeholders are filled, and that all 16 manifests agree
with them.

## Decision record

Architecture decisions live in the spec of the component they govern, rather than
in a separate decisions directory. Numbers are kept as they were first cited in
the code, and **0001–0003 and 0008 are permanently unassigned** (see
[below](#open-decisions-at-workspace-level)).

| ADR | Decision | Where |
|---|---|---|
| 0004 | postcard on the wire, not a self-describing format | [artm-proto](crates/artm-proto/SPEC.md#adr-0004--postcard-not-a-self-describing-format) |
| 0005 | Transport grid deltas, not raw terminal bytes | [artm-grid](crates/artm-grid/SPEC.md#adr-0005--transport-grid-deltas-not-raw-terminal-bytes) |
| 0006 | Go through the `git` binary for worktrees | [artm-worktree](crates/artm-worktree/SPEC.md#adr-0006--go-through-the-git-binary) |
| 0007 | Modal keybindings, not a prefix key | [artm-config](crates/artm-config/SPEC.md#adr-0007--modal-not-prefix-bound) |
| 0009 | Track what we made; redirect, don't link | [artm-worktree](crates/artm-worktree/SPEC.md#adr-0009--track-what-we-made-report-the-rest-redirect-dont-link) |
| 0010 | Two processes: a daemon that outlives its clients | [artmd § Scope](crates/artmd/SPEC.md#scope) |
| 0011 | ~~Single-threaded `epoll`; no async runtime, no locking~~ | **Superseded by [ADR-0033](#adr-0033--tokios-current-thread-scheduler-with-a-localset)** |
| 0012 | Child exit arrives as a `pidfd`, not as `SIGCHLD` | [artm-pty § Exit is an fd](crates/artm-pty/SPEC.md#exit-is-an-fd-not-a-signal) |
| 0013 | Two diff stages: grid delta, then compositor diff | [artm-term § Two diff stages](crates/artm-term/SPEC.md#two-diff-stages-on-purpose) |
| 0014 | ~~Declarative harnesses; the escape hatch is a wrapper script~~ | **Superseded by [ADR-0030](#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)** |
| 0015 | ~~*Proposed*: handle signals without `signal-hook`~~ | **Superseded by [ADR-0034](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)** |
| 0016 | Share the PID namespace; do not unshare it by default | [artm-sandbox](crates/artm-sandbox/SPEC.md#adr-0016--share-the-pid-namespace-do-not-unshare-it-by-default) |
| 0017 | The decision composes with `TurnIntent` rather than restating it | [artm-provider](crates/artm-provider/SPEC.md#adr-0017--the-decision-composes-with-turnintent-rather-than-restating-it) |
| 0017b | `Pin<Box<dyn Future>>`, not `async fn` in the trait | [artm-provider](crates/artm-provider/SPEC.md#adr-0017b--pinboxdyn-future-not-async-fn-in-the-trait) |
| 0018 | The command text never crosses the PTY | [artm-shell](crates/artm-shell/SPEC.md#decision-1--adr-0018-the-command-text-never-crosses-the-pty) |
| 0019 | Framing rides three channels, and reports disagreement rather than averaging it | [artm-shell](crates/artm-shell/SPEC.md) |
| 0020 | The schema describes the harness artm is | [artm-config](crates/artm-config/SPEC.md#adr-0020--the-schema-describes-the-harness-artm-is) |
| 0021 | A credential is a reference, never a value | [artm-config](crates/artm-config/SPEC.md#adr-0021--a-credential-is-a-reference-never-a-value) |
| 0022 | Prune the pre-pivot vocabulary now, while nothing speaks it | [artm-proto](crates/artm-proto/SPEC.md#adr-0022--prune-the-pre-pivot-vocabulary-now-while-nothing-speaks-it) |
| 0023 | Reserve the turn protocol's bits without designing its messages | [artm-proto](crates/artm-proto/SPEC.md#adr-0023--reserve-the-turn-protocols-bits-without-designing-its-messages) |
| 0030 | artm is the harness, not a driver of harnesses | [below](#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses) |
| 0031 | Drop MCP brokering | [below](#adr-0031--drop-mcp-brokering) |
| 0032 | Drop the cache layer | [below](#adr-0032--drop-the-cache-layer) |
| 0033 | tokio's current-thread scheduler with a `LocalSet` | [below](#adr-0033--tokios-current-thread-scheduler-with-a-localset) |
| 0034 | Retire the zero-C invariant and the dependency ceiling | [below](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling) |
| 0035 | Split `artm-agent` into five crates | [below](#adr-0035--split-artm-agent-into-five-crates) |
| 0036 | A harness reports its own state; artm never infers one | [artm-proto](crates/artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one) |
| 0037 | One sidebar tree, and the centre is not a shell | [artm](crates/artm/SPEC.md#adr-0037--one-sidebar-tree-and-the-centre-is-not-a-shell) |
| 0024 | ~~The ephemeral root~~ | **Deferred, and un-numbered: [ADR-0039 § Considered and deferred](#considered-and-deferred-the-ephemeral-root)** |
| 0025 | ~~The daemon owns the cgroup and the host probe~~ | **Consolidated into [ADR-0039](#adr-0039--how-a-run-is-isolated-and-who-applies-what)** |
| 0026 | Two keys and a verb | [artm](crates/artm/SPEC.md#adr-0026--two-keys-and-a-verb) |
| 0027 | The floor is an admission queue, and fairness is round-robin | [artm-run](crates/artm-run/SPEC.md#adr-0027--the-floor-is-an-admission-queue-and-fairness-is-round-robin) |
| 0028 | A ceiling stops a run as `Failed`, and names the key to raise | [artm-run](crates/artm-run/SPEC.md#adr-0028--a-ceiling-stops-a-run-as-failed-and-names-the-key-to-raise) |
| 0029 | A total request deadline becomes an inactivity deadline | [artm-run](crates/artm-run/SPEC.md#adr-0029--a-total-request-deadline-becomes-an-inactivity-deadline) |
| 0038 | The harness is a process, and its interface is a chat | [artm-agent](crates/artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat) |
| 0039 | How a run is isolated, and who applies what | [below](#adr-0039--how-a-run-is-isolated-and-who-applies-what) |
| 0040 | A run is recoverable, and the transcript is what makes it so | [below](#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so) |
| 0041 | A view is the client's; a window of history rides `Snapshot` | [below](#adr-0041--a-view-is-the-clients-a-window-of-history-rides-snapshot) |

The six decisions below were made in commits `3a0867a` and `e4b8176` and lived
only in those commit messages and a `Cargo.toml` comment until this pass.
Numbering starts at **0030**, leaving 0016–0029 for crate-local ADRs, so that a
number is never guessed twice; 0016 and 0018–0021 were taken in that band by the
sandbox, shell and config passes, 0027–0029 were cited from `artm-run`'s source
long before they were written and are now
[in its SPEC](crates/artm-run/SPEC.md#adr-0027--the-floor-is-an-admission-queue-and-fairness-is-round-robin),
and the isolation pass took **0024** and **0025** — both **consolidated into
[ADR-0039](#adr-0039--how-a-run-is-isolated-and-who-applies-what)** on the day
they were written, because they were one subject drafted crate by crate. The
interface pass took **0026**, so **the crate-local band 0016–0029 is full**, and
consolidation did not give any of it back: a retired number is not a free one,
by the rule that keeps 0001–0003 and 0008 permanently unassigned.

**This table was wrong in four ways until 2026-12-12, and one of them caused a
collision.** It said *0017 is free*. It was not: `artm-provider` has carried an
ADR-0017 and an ADR-0017b since it was written, both **cited from its own
source** — which is the rule this section opens with, *numbers are kept as they
were first cited in the code*. The isolation pass read "free" and took 0017 for
a second decision, so for part of one day two different ADR-0017s existed in one
workspace. Consolidating that decision into 0039 resolved it by accident, and
the number is restored to its real owner above.

The other three were omissions of the same kind: 0022 and 0023 were listed as
*reserved for artm-proto* after both had been written, and 0027–0029 were
described in the prose below while appearing in no row at all. **The failure is
one failure**: a crate could add an ADR without the index learning of it, so the
index drifted from being the record to being a summary of the record, and a
summary that is wrong about a free number is worse than no summary. A gate that
compares headings to rows is the obvious fix and is not written; until it is,
this table is checked by hand and should be distrusted on exactly the question
it was wrong about.

Every decision from here takes the next workspace-level number wherever it
lives. That costs the band's one property — that a number told you roughly how
local a decision was — and the property was always a convenience rather than an
invariant. The consolidation is the better illustration of why: three of those
numbers were spent on the *shape of a drafting session*, which is exactly what a
numbering scheme should not be recording.

Note that ADR-0016 is the only decision in the band that **narrows** artm's
isolation rather than widening it, and it is worth reading from here: a private
PID namespace was measured, not assumed, to break artm's own supervision. A
shared namespace gives the run's shell a host pid; `--unshare-pid` gives it
`$$ == 2`, after which `foreground_pgrp` can never match a host pid and "the
shell is at a prompt" is never detected. Worse, a detached job's pgid arrives
over the control FIFO as a namespace-local integer, and passing one to a host
`kill` would signal an unrelated process of the user's by numeric coincidence.
That is the shape of trade this document exists to record: the stronger
isolation would have cost the harness its ability to tell the truth about a run.

### ADR-0030 — artm is the harness, not a driver of harnesses

**Status: accepted** (commit `e4b8176`). Supersedes
[ADR-0014](#decision-record).

**Decision.** artm calls a model provider itself, receives a structured turn
decision, and runs the resulting command in a bash shell it framed. It no longer
launches a third-party coding-agent CLI and watches it.

**Context.** The original design was a multiplexer *around* agents. A harness
file described how to launch some vendor's CLI; artm spawned it on a pty, scraped
the rendered screen tail, and matched regexes to guess what it was doing. Every
hard problem in the project descended from that one stance. State was a guess, so
it needed a confidence, a debounce window and a flap guard to keep two
contradicting rules from averaging into a plausible lie. MCP servers had to be
brokered *into* a program artm did not control, which meant a render/deliver
matrix per vendor. The product's central promise — telling you a run is waiting
for you — rested on a regex.

**Why this is better, and not merely different.** The guessing was never a
missing feature; it was the cost of not being the thing that dispatched the
command. A harness that issued the command does not need to infer what the
command did: it holds the turn decision, and it reads the exit status out of band.
`AwaitingInput` stops being the output of a classifier and becomes a field.
`crates/artm-core/src/task.rs` now opens "These are facts, not guesses", and
3,200 lines of inference machinery were deleted rather than improved.

**What it costs.** artm can no longer front an agent CLI somebody else ships, and
that was a real selling point: it worked with whatever you already used.
[ADR-0036](crates/artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one)
later bought part of that back, and this sentence stands as written for the part
it did not: a foreign CLI is shown when it *reports* what it is doing, and what
ADR-0030 killed — reading its screen to guess — stays dead. artm now
has opinions about the model call, the shell and the sandbox, and must be good at
all three. It also buys a TLS and async dependency stack and spends two stated
invariants to do it — see [ADR-0033](#adr-0033--tokios-current-thread-scheduler-with-a-localset)
and [ADR-0034](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling).

**What survives.** Everything that was never about guessing: the pty layer, the
grid, the protocol, the session and layout model, the worktree lifecycle and its
removal rails, and the taste behind the retired invariants.

**Where the harness ended up, which this ADR does not say.** "artm is the
harness" was read for a while as "the daemon is the harness", and the daemon
grew a turn loop because that was where the sessions were. It is a process of
its own now — `artm-agent`, one per agent, with its own worktree, sandbox and
chat — and the daemon holds no credential, no model client and no sandbox. The
decision here is unchanged: artm issues the command and reads the exit status
rather than inferring either. What changed is which process does it. See
[ADR-0038](crates/artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat).

**Consequences for the shell.** Being the harness means framing bash well enough
that a turn is observable. `artm-shell` does that with three channels: nonce-signed
OSC 133 marks in band, exit status and cwd out of band over a control FIFO, and
the model's text from a parallel capture. Command text never crosses the pty — it
is written to a file and sourced by one short fixed line, because a canonical-mode
terminal line caps at 4,096 bytes and an unclosed quote typed at a prompt wedges
the shell forever. Where the channels disagree, the turn reports the disagreement.

### ADR-0031 — drop MCP brokering

**Status: accepted** (commit `e4b8176`).

**Decision.** artm does not broker MCP servers. `mcp.rs`, the render/deliver
injection primitives, the shared-server pooling and the `artm mcp-shim` relay are
deleted.

**Why.** MCP brokering existed to solve a problem that only exists when you are
*not* the harness. artm held one registry of servers and had to get it into
somebody else's agent process, which no two vendors accept the same way — hence
splitting injection into render and deliver so a new CLI was a TOML file rather
than a code change. That was a good design for the problem. Under
[ADR-0030](#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses) the problem
is gone: artm makes the model call, so tools are artm's own concern, passed
in-process to the provider rather than injected into a child.

**What this gives up.** Tool use via MCP servers is not merely deferred; the
mechanism is gone, and the agent's only tool today is bash. Re-adding MCP would be
a new decision, made as a client of the protocol rather than as a broker of other
people's clients — a much smaller surface, and worth a fresh ADR when a second
tool is wanted.

**Corollary.** The claim that the no-async-runtime rule was *why* the shim was a
plain JSON-RPC relay dies with it. `crates/artm/SPEC.md` still documents the
shim; removing that is the client pass's job.

### ADR-0032 — drop the cache layer

**Status: accepted** (commit `e4b8176`).

**Decision.** artm does not manage shared tool caches. `cache.rs`, the
managed/observed/reported tier model, the eleven collection rails, the trash and
TTL sweep, and the share strategies are deleted.

**Why.** The cache layer was the weakest-motivated part of the old design. It
existed because running many agents in many worktrees duplicates package caches,
and that is a real annoyance — but it is not the annoyance artm is for, and it
made artm responsible for deleting other programs' data. The stance it adopted
(track only what artm made, report everything else, share by redirection) was the
right stance for a feature that should not have been in scope.

**What is lost, and what is kept.** The collection rails were genuinely good code
— eleven numbered rules, pure functions of observed state, 18 tests, "the reported
tier is never collectable" as the rule the whole thing rested on. They are lost.
What is kept is the *shape*: the `check_collectable` pattern is what
[`check_removable`](crates/artm-worktree/SPEC.md#worktree-removal-rails) still
uses, and it is the pattern the sandbox should use for deciding what a
model-dispatched command may reach.

**The residue is cleared.** For three commits `artm-config` went on parsing and
validating the cache schema — `CacheConfig`, `ShareStrategy`,
`allow_unsafe_share`, and a warning when an unsafe share strategy was requested —
for a consumer that no longer existed, with tests pinning it all down. That was a
defect of this decision rather than of the config crate, and the config rework
closed it: `SCHEMA_VERSION` is **2**, the `[harness]`, `[mcp]`, `[cache]` and
`[monitor]` tables are **refused** rather than ignored
([ADR-0020](crates/artm-config/SPEC.md#adr-0020--the-schema-describes-the-harness-artm-is)),
and a test named `a_pre_pivot_section_is_no_longer_a_key_this_build_accepts`
keeps them refused. Refusing is the right behaviour: a configuration written for
the old world must not quietly half-apply.

### ADR-0033 — tokio's current-thread scheduler with a `LocalSet`

**Status: accepted** (commit `e4b8176`). Supersedes
[ADR-0011](#decision-record).

**Decision.** `artmd` runs tokio's **current-thread** scheduler and spawns its
tasks onto a `LocalSet` with `spawn_local`.

**What ADR-0011 said, and what was right about it.** ADR-0011 was "single-threaded
`epoll`; no async runtime, no locking". Its substance was the third clause. One
thread owning all mutable state is what lets every crate below artmd hold its
state behind `&mut self` with no `Mutex`, no `Arc`, and no lock-ordering rules —
and a terminal multiplexer is exactly the workload where that pays, because
per-pane work is small and the shared state is a graph of sessions, windows and
panes that is miserable to shard.

**Why it had to change.** A run now makes an HTTPS call to a model provider.
`reqwest` is an async client over `hyper` and `rustls`; it is not something a
hand-written `epoll` loop drives. Writing a blocking provider call would stall
every other pane and every connected client, which is the exact failure the
non-blocking rule exists to prevent.

**Why the current-thread scheduler specifically.** The multi-threaded scheduler
would force `Send + 'static` on every spawned task, and therefore a mutex around
session state — buying parallelism the per-pane work does not need, at the price
of the one invariant that makes the crates below simple. `spawn_local` keeps tasks
`!Send`, so the no-locking invariant is preserved *by the type system* rather than
by discipline. `tokio` is also declared with `default-features = false` and an
explicit feature list, so the multi-threaded scheduler is not even compiled in.

**What is given up.** CPU-bound work — terminal emulation on a very busy pane —
cannot be moved off the loop without `spawn_blocking` and an explicit handoff, and
one slow synchronous section blocks everything. That was already true under
ADR-0011; the runtime does not make it worse. The containment that is *supposed*
to bound the damage from a single bug — `catch_unwind` around per-client and
per-pane work — is required by
[artmd's spec](crates/artmd/SPEC.md#one-bug-must-not-cost-hours-of-agent-state)
and **not yet written**, so a panic still takes the daemon down to its
`state.json`. This sentence asserted it as present until 2026-12-12.

**Cost.** `tokio` pulls `mio`, `socket2` and `signal-hook-registry`, and the last
of those is what finally pulled `libc` into the graph by a route
[ADR-0015](#decision-record) never considered — see
[ADR-0034](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling).

**Residue, cleared 2026-12-12.** ADR-0011 left vocabulary behind, the way
ADR-0032 did. `artm-core::token` — `EpollToken`, `TokenKind` and the bit packing
for an `epoll_data` word — survived this decision with no consumer anywhere in
the workspace, 134 lines and five tests whose only callers were each other, and
is now **deleted** along with `SlotMap::get_raw`, the decode path from a word
nobody packs. The same sweep took the `epoll` framing out of `artm-core`'s
module docs, which were explaining a mechanism the daemon does not have to a
reader trying to reconstruct the daemon's design.
[artm-core § epoll token packing](crates/artm-core/SPEC.md#epoll-token-packing--deleted-2026-12-12)
records what the requirement was, and
[artmd](crates/artmd/SPEC.md#the-event-loop) keeps the six-kind table as the
description of what the daemon waits on. The lesson is ADR-0032's, twice over: a
decision is not finished when the code that implements it lands, but when the
vocabulary that only the old decision needed is gone.

### ADR-0034 — retire the zero-C invariant and the dependency ceiling

**Status: accepted** (commit `e4b8176`). Supersedes
[ADR-0015](#decision-record).

**Decision.** The zero-C invariant, the libc CI gate it implied, and the numeric
dependency ceiling (16 direct, 59 lock packages) are all retired. `reqwest` with
`rustls-tls` is adopted as the HTTP client.

**How this supersedes ADR-0015, rather than deciding it.** ADR-0015 was the one
open decision in this document. It framed the problem as `signal-hook` versus the
zero-C invariant and recommended **option 1**: drop `signal-hook`, use a `rustix`
`signalfd` registered with the existing `epoll` loop, keep the invariant, remove
three packages. That recommendation was correct on the facts it had, and is now
moot on both sides — which is why the right word is *superseded*. ADR-0015 was
not weighed and decided against; its question stopped being answerable in the
terms it posed, because the dependency it wanted to avoid arrived anyway and the
invariant it wanted to protect was spent on something else entirely.

What happened is **option 2 — retract the invariant — by a route the ADR did not
anticipate**. It is worth recording why the recommendation did not survive,
because the failure mode is instructive:

1. ADR-0015 assumed `signal-hook` was a *convenience* artmd barely used, so
   dropping it was nearly free. It is now reached through `tokio`, as
   `tokio → signal-hook-registry → errno → libc`. There is no direct dependency
   to drop, and no `rustix` substitution available: the only way out would be to
   drop tokio, which [ADR-0033](#adr-0033--tokios-current-thread-scheduler-with-a-localset)
   needs.
2. It assumed the signal path was the *only* breach. Talking to a model provider
   means TLS, and `reqwest → hyper-rustls → rustls → ring → getrandom → libc` is
   a second, entirely independent route — plus `mio`, `socket2`, `h2`,
   `hyper-util` and `tokio-util`. Even a perfect signalfd would have left the
   invariant broken.
3. It assumed deciding early was free, "because `artmd` does not yet use
   `signal-hook` at all". That was true and still missed the point: the cost of
   the decision was never the code, it was that one unmeasured dependency edge
   had made a three-places-advertised invariant false already.

**Why TLS was not negotiable.** A hand-rolled syscall layer does not replace a
TLS stack. The alternatives were to shell out to `curl` (an external binary on
the hot path of every turn, with no streaming and no typed errors), to implement
TLS (not a thing a multiplexer does), or to talk to providers over plaintext (not
a thing anything does). `rustls` was chosen over OpenSSL because it is pure Rust
apart from `ring`'s assembly, which is the nearest thing to the old invariant that
survives, and `reqwest` is declared `default-features = false` with
`rustls-tls` so no system TLS is linked.

**Why the numeric ceiling went with it.** 16 and 59 were measured against a
workspace with no HTTP client and no runtime. Today's figures are 17 direct and
179 third-party lock packages. A ceiling that must be multiplied by three is not
a ceiling; keeping it as a number would have meant either a permanently red gate
or a number re-raised on each merge, and both teach reviewers to ignore it.

**What survives, and must survive.** The taste. Nothing enters
`[workspace.dependencies]` to save an afternoon; every version is pinned and
verified; `rustix` is still how artm makes its own syscalls, so the pure-Rust
`linux_raw` backend still covers every line artm wrote;
[ADR-0006](crates/artm-worktree/SPEC.md#adr-0006--go-through-the-git-binary) still
shells out to `git` rather than adding a git library, and that argument never
depended on the count. What is lost is the ability to state the discipline as a
number a CI job can check without judgement, which is a real loss and the reason
this ADR exists rather than a quiet deletion.

**Consequence.** `cargo tree -i libc` is no longer a gate. The duplicate-version
gate becomes more valuable in its place, and it now names four crates instead of
two — five, until a dependency update resolved `syn`.

### ADR-0035 — split `artm-agent` into five crates

**Status: accepted** (commit `e4b8176`).

**Decision.** `artm-agent` is dissolved. What survives becomes `artm-worktree`;
four new crates take the responsibilities the pivot created: `artm-shell`,
`artm-provider`, `artm-run` and `artm-sandbox`.

**Why not one crate.** `artm-agent` was "the agentic domain", and that was a name
for a bag rather than a boundary: harnesses, state detection, MCP, worktrees and
caches shared a crate because they shared an adjective. Each of the new crates has
a dependency signature that argues for its own boundary, which is the test that
matters:

- **`artm-worktree`** — `artm-core`, `serde`, `tracing`. Pure decisions plus
  `git` subprocesses. It must not gain tokio, and keeping it separate is what
  guarantees that.
- **`artm-shell`** — `artm-core`, `artm-grid`, `artm-pty`, `rustix`. The bash
  turn harness. Its decision logic is deliberately **synchronous**: a state
  machine over byte slices plus the `PtySupervisor` seam, no timers and no I/O of
  its own, with the async driver a thin wrapper. That is what lets the transcript
  tests run with no runtime at all and keeps the runtime choice reversible.
- **`artm-provider`** — `reqwest`, `tokio`. The only crate that talks to the
  network, and the only one that needs TLS. Confining the dependency stack from
  [ADR-0034](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)
  to one leaf is most of the point of the split.
- **`artm-run`** — the turn loop, depending on provider, shell, sandbox and
  worktree and on none of the terminal stack. It is where "artm is the harness"
  actually lives.
- **`artm-sandbox`** — bubblewrap isolation around a run and its commands. A
  separate crate because the isolation boundary must be reviewable on its own
  terms, not read out of the loop that happens to call it.

**Status, measured on 2026-12-12. All five crates are real**, and the two that
were not are the ones worth naming, because this paragraph spent several commits
saying they were "a single `//! placeholder` line each with their dependency
sets declared" — the crate that was supposed to contain the pivot being the one
that did not exist. It exists. Measured with `scripts/test.sh`:

| Crate | Tests | Also |
|---|---|---|
| `artm-provider` | 161 | plus 2 `#[ignore]`d |
| `artm-shell` | 141 | includes the 8 behind its `tokio` feature; plus 9 `#[ignore]`d real-bash tests |
| `artm-run` | 101 | plus 3 `#[ignore]`d |
| `artm-sandbox` | 59 | plus 9 `#[ignore]`d real-bwrap tests |
| `artm-worktree` | 51 | 7 of them shelling out to real `git` |

Each has a `SPEC.md` and a `README.md` beside it. The split is therefore no
longer a claim about structure that some of the crates have earned and others
have not: each of the five dependency signatures argued for above is now a
signature of code that runs. What remains unearned is a layer further out — none
of it has been exercised against a real provider, which is the one gap
[README.md](README.md) still leads with.

**Also from commit `3a0867a`, in support.** `artm-core` gained
`Error::Subprocess { program, status, stderr }`, because artm shells out to `git`
and `bwrap` by design and folding those into `Error::Io` throws away the stderr
that says what broke. `artm-pty`'s `PtySupervisor` gained three methods the shell
harness needs — see the note on
[ADR-0012](#does-adr-0012-still-hold) below.

### ADR-0039 — how a run is isolated, and who applies what

**Status: accepted. Consolidates three ADRs that should never have been three.**

This was four numbered decisions — layered enforcement, the ephemeral root, the
daemon's cgroup and probe, and the allocation rules — written in one pass on
2026-12-12 and folded into one on the same day. Three of them were numbered
0017, 0024 and 0025, and **0017 was a collision**: `artm-provider` already had
one, cited from source, which the index wrongly listed as free. Consolidation
resolved that by accident; the index now says so.
They were four because they were drafted crate by crate, which is a fact about
how they were written rather than about what they decide: **one subject, four
numbers, and a reader who had to assemble the actual decision from four
documents.** For a product whose
[minimality rule](#cross-cutting-rules) is that the count of things artm must do
is the thing most likely to kill it, four ADRs for one subject is the same
failure in the documentation.

Consolidated now rather than later for ADR-0022's reason: **this is the cheap
moment, because nothing speaks it.** Not one of the four is implemented, and the
only source citing them is the handful of modules written in the same pass.

Three numbers are retired, not freed. 0017, 0024 and 0025 are struck through in
the index and will not be reused, the same rule that keeps 0001–0003 and 0008
permanently unassigned: a number that once meant something must not come to mean
something else. So consolidation buys one live decision instead of four and
costs three integers, which is the right way round.

**Decision — four rules.** They decide which of artm's three processes owns a
responsibility:

1. **Enforcement goes where the privilege is dropped.**
2. **Reclamation goes where survival is guaranteed.**
3. **Detection goes where it happens once.**
4. **Reporting goes where the human is looking.**

**Why these are not preferences.** Each follows from a mechanism, which is what
makes this an ADR rather than a style guide.

*Enforcement.* `seccomp(2)` and `landlock_restrict_self(2)` act on the **calling
thread and its future children**. No process can impose either on another. So a
sandbox must be built by an ancestor of the thing it sandboxes, and `artmd`
could not sandbox an agent on its behalf however convenient that would be. This
is the same fact that keeps the daemon credential-free, arriving from the
opposite direction: there, the daemon must not hold something; here, it
*cannot*.

*Reclamation.* A process cannot clean up after being `SIGKILL`ed. The daemon
outlives every agent by design — that is
[ADR-0010](crates/artmd/SPEC.md#scope) and the reason sessions survive client
exit — so it is the only process whose teardown can be relied on. An agent that
tears down its own run directory works right up until the case the teardown
exists for.

*Detection.* A host fact is stable for the life of the machine. Asking it per
run is waste, and two runs disagreeing about the same host is a bug whose
failure modes are all bad: a profile refused in one run and accepted in the
next, with nothing in either record explaining the difference.

*Reporting.* The daemon holds run state and serves clients; the client owns the
screen. A refusal, a peak, or an `AwaitingInput` that reaches neither is a fact
artm observed and threw away, which the
[facts-not-guesses rule](#cross-cutting-rules) forbids as surely as inventing
one.

**Decision — four layers.** A command a model wrote is bounded by four
mechanisms, each applied at the only layer that *can* apply it:

| Mechanism | Bounds | Applied by | Cost |
|---|---|---|---|
| `bwrap` flags | namespaces, mounts, what paths exist | `artm-agent`, as argv | none; already done |
| **seccomp BPF** | which syscalls exist | `artm-agent`, built with `seccompiler`, handed to `bwrap` on an fd | +1 lock package, measured |
| **Landlock** | paths, TCP ports, who may be signalled | `artm-agent`, **to itself**, before its first spawn | +4 lock packages and a `syn` duplicate the gate flags |
| **cgroup v2** | memory, pids, and the kill lever | **`artmd`**, one leaf per run | none |

The placements are forced, not chosen. `seccomp(2)` and
`landlock_restrict_self(2)` are *self*-applied, so they must be built by an
ancestor of the thing they bound — rule 1. A cgroup is the opposite: an agent
cannot be relied on to clean up after itself, so the leaf belongs to the process
that outlives it — rule 2. **Nothing here is a preference about where code should
live.**

The per-mechanism detail lives with the crate that owns it: the seccomp filter's
shape and the Landlock placement mechanics in
[artm-sandbox](crates/artm-sandbox/SPEC.md#layered-enforcement), the cgroup
files and the probe in [artmd](crates/artmd/SPEC.md#the-runs-cgroup-and-the-host-probe).
Those are requirements of a decision, not decisions.

**The stack, in application order.** Five layers, and the order is forced by
the rules above rather than chosen — each layer is applied by the only process
that can, at the only moment it can be:

```
artmd        probe host once -> publish capabilities
             create cgroup leaf: memory.max, pids.max, oom.group=1
             move agent in
  artm-agent load config -> open socket -> read credential
             restrict_self (Landlock: ro store, rw worktree+run_dir,
                            net provider, scope signal)
             build seccomp filters -> fds
    bwrap    --unshare-user/ipc/uts --die-with-parent
             --add-seccomp-fd (catastrophic: KILL)
             --add-seccomp-fd (soft: EPERM)
             --tmpfs / --size   --ro-bind <store>   --bind <worktree>
      bash   one long-lived framed shell, state accumulating across turns
artmd        on exit: read memory.peak -> report
             cgroup.kill -> reclaim; retention sweep
```

Two lines in that diagram are the whole of this ADR. `move agent in` is before
the agent spawns anything, because cgroup membership is inherited and a bound
written after the descendants exist is the failure that looks like it worked.
And `restrict_self` is after the credential, because Landlock is evaluated at
`open` time — which is why holding a credential for the run's life stops being a
preference and becomes a requirement.

**What that allocates.**

| Responsibility | Owner | By rule |
|---|---|---|
| Profile construction, rails evaluation | `artm-agent` | 1 |
| seccomp filters; `--add-seccomp-fd` | `artm-agent` | 1 (forced) |
| Landlock domain | `artm-agent`, to itself | 1 (forced) |
| `bwrap` argv and spawn | `artm-agent` | 1 |
| Credential, model client, conversation, turn loop | `artm-agent` | pre-existing; ADR-0030, ADR-0038 |
| cgroup leaf: bounds, peaks, `cgroup.kill` | `artmd` | 2 |
| Run-directory retention sweep | `artmd` | 2 |
| Host capability probe | `artmd`, once, published | 3 |
| Run state, roster, refusals, resource peaks | `artmd` → `artm` | 4 |
| Terminal, input, compositing, selection | `artm` | — |

**The line this draws, and it is sharper than "daemon-side things".** The daemon
holds **host levers**; it never holds **policy about a model's command**. A
cgroup is a lever: it bounds a process without knowing what the process is for.
A seccomp filter is policy: it encodes what this particular command may do. The
daemon may kill a run it knows nothing about, and may not decide what that run
was allowed to attempt.

**The agent never writes a cgroup file and never decides retention.** Stated
flatly because it is the rule's sharpest edge and the one a convenient
refactor would cross: an agent knows more about its own run than the daemon
does, so letting it write its own limits or clean up its own directory will look
like the obvious simplification right up to the first `SIGKILL`.

**One existing placement does not survive this.** `worktree.pre_remove` runs
inside `artm worktree rm` — a destructive decision, with rails, in the client.
By rule 2 that is the wrong process: if the client dies between the hook and the
removal, nothing resumes and nothing reports. It is left as an open decision in
[artmd's spec](crates/artmd/SPEC.md#open-decisions) rather than changed here,
because a hook that exists to *refuse* has a real argument for being near the
person who typed the command — but the current placement was never argued, it is
where the verb happened to be built, and that is worth saying out loud.

#### Considered and deferred: the ephemeral root

A run could get an **ephemeral root** — writes outside the worktree and the run
directory landing in a discarded overlay (`bwrap --tmp-overlay`, whose upper
layer is an invisible tmpfs) instead of being refused. This was ADR-0024. It is
kept here as prose, with no number, because the argument is worth not
reconstructing and the decision is worth not scheduling.

**Why it lost its place.** The three layers above each close a hole that is open
*now*: no run has a resource bound, no run can be told which syscalls it may
make, and a sandboxed command can signal the user's other processes. This closes
a narrower one — writes outside the worktree are already **refused** by the
sandbox's rule 2 rather than absorbed, so an ephemeral root buys a better story
about what a run leaves behind, not a new boundary. It is also the only candidate
that widens artm's surface into a kernel subsystem with a local-root CVE history
(overlayfs in a user namespace, CVE-2021-3493 and CVE-2023-0386, roughly
5.11–6.2), and the only one whose precondition is another item on the list: a
tmpfs is RAM, so an ephemeral root is *easier* to OOM than a host root until the
cgroup bound exists. Last on all three counts.

**What it would require, if it is ever taken up.** Two rails in
`artm-sandbox`, in the shape the twelve existing ones use: an ephemeral root
names exactly one persistent writable mount and it is the worktree, and every
tmpfs in it carries a size. The unit is the **run**, never the command — a
command-scoped root would destroy the shell state that accumulates across turns,
which is the thing artm exists to preserve. Teardown is the kernel's when the
namespace dies, which `cgroup.kill` makes reliable without the PID namespace
[ADR-0016](crates/artm-sandbox/SPEC.md#adr-0016--share-the-pid-namespace-do-not-unshare-it-by-default)
refuses.

**And one claim it retired on the way through**, which survives the deferral
because it is about another document: ADR-0009 said overlay mounts "need
privileges". Unprivileged overlay in a user namespace landed in Linux 5.11 and
`bwrap` exposed it in 0.11.0, so that sentence was wrong rather than cautious.
[artm-worktree](crates/artm-worktree/SPEC.md#adr-0009--track-what-we-made-report-the-rest-redirect-dont-link)
records the correction.

**What this ADR does not decide.** Whether an agent may run with no daemon. That
question now has teeth: under rule 3 the probe lives in the daemon, and under
rule 2 so does the bound, so a daemonless agent is one that probes for itself and
bounds nothing. Named in
[artmd's open decisions](crates/artmd/SPEC.md#open-decisions).

### ADR-0040 — a run is recoverable, and the transcript is what makes it so

**Status: accepted, amended 2026-12-20: re-spawning is offered, not automatic.
Both halves are implemented, for a standalone agent and for one the daemon
started.** A run creates `conversation.jsonl` in its run
directory before the first turn and appends every message as it happens —
`artm_run::state::Run` holds the transcript, so there is no code path that
grows the conversation and leaves the file behind. `artm-agent --resume` reads
one back into a live run, and `--list-resumable` says what there is.

**Walking the path turned up two things that were wrong rather than missing**,
which is the argument for walking it:

1. **A run killed mid-turn could not be read at all** — the one case recovery
   exists for. `artm_provider::transcript::read` validated through
   `Conversation::restore`, and validation is a *sendability* check: this model
   generation rejects a conversation ending on an assistant message as a
   prefill. But a suspended run legitimately holds that shape, and a process
   killed between the model answering and its tool results being appended
   leaves exactly it. `restore` was therefore stricter than the type's own
   invariant. It now reads through `restore_suspended`, which permits the shape
   and reports the unanswered `tool_use` ids — so a question asked a moment
   before the crash survives, and the person's next message answers it rather
   than arriving as a reply to nothing.
2. **The transcript does not say which tree the commands ran in.** It records
   the conversation, the model and the system prompt — everything the *model*
   needs — and nothing about the machine. A conversation about one worktree
   replayed against another is worse than refusing to resume, so a run now
   writes `run.json` beside its transcript, and resuming without it is refused
   rather than guessed at.

**The daemon's half, as built.** `artmd` names a harness's run directory
(`artmd-<run id>` under the runs directory), exports it as `ARTM_RUN_DIR`, and
keeps it in `state.json`; `artm-agent` writes there, and resumes when it finds
a transcript already in it. `artm agent restart <run>` — `R` on a run whose
pane is gone — starts the same harness in a new pane pointed at that directory,
and refuses a second agent on the same transcript.

**Amendment: the daemon offers, it does not re-spawn.** The decision below said
a daemon that starts with prior state re-spawns what it finds. It does not, and
that is chosen: a re-spawn is a model call, and a daemon that spent money on
every agent it found at boot — on a machine that may have restarted because
something was wrong, with nobody watching — is doing the expensive thing
unasked. So every lost run comes back `Orphaned`, as before, and the orphan line
names the command that carries that run on. The person decides. What is left is
the `run.retain` sweep, whose predicate exists and has no caller.

**Decision.** An agent survives the daemon that spawned it and the machine it
ran on. Its conversation is **appended to a file in the run directory as it
grows**, and a daemon that starts with prior state re-spawns the agents it finds
and hands each one its transcript back.

**This reverses a stated stance, and the stance was right when it was made.**
`artmd`'s `persist.rs` says, in words worth keeping:

> A pty is a file descriptor and a child is a process. Neither survives the
> process that owned them… **loading is deliberately not re-attachment.** A run
> that was live when the daemon stopped comes back as `RunEvent::Orphaned`…
> The alternative — presenting a run as `Working` when nothing is working on it
> — would be artm asserting something it did not observe.

Every clause of that is still true. What changed is not the reasoning but the
**premise it was reasoning about**: when it was written, a run's entire state was
the daemon's own turn loop plus a pty, and there was nothing on disk to resume
*from*. [ADR-0038](crates/artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)
made an agent a process holding a conversation, and a conversation is data. So
the choice stopped being "resume a pty or admit it is gone" and became "write
the conversation down or lose it".

**The honesty rule is not weakened, it is where the work is.** A re-spawned
agent must not come back as `Working`, because nothing is working on it yet. It
comes back as what artm actually observed: a transcript on disk, a process it
started, and no turn in flight. `RunEvent::Orphaned` keeps its meaning for the
case it was built for — a run with no transcript, or one whose transcript cannot
be replayed — and recovery is a *second* answer rather than a replacement for
the first.

**Why the transcript is append-only on disk, which is not a format preference.**
`artm-provider`'s `Conversation` is append-only *by construction*: no `remove`,
no `truncate`, no `messages_mut`, because an edit to an earlier turn invalidates
every signed thinking block after it and the API reports that as a 400 mid-run.
A file that is appended to one record at a time is the same invariant expressed
in a second medium, which means the persistence layer cannot violate the
in-memory one even by accident. The crate also already did the hard part: a
`Message`'s content is `Vec<serde_json::Value>` — opaque blocks, kept that way
on purpose, because *"a thinking block carries a signature bound to this
conversation, and a round trip through a typed enum that dropped an unknown
field would invalidate it."* **Byte-faithful persistence was a free consequence
of a decision taken for a different reason**, which is the second time in this
document that has happened and is worth noticing both times.

The format and its rails are
[artm-provider's](crates/artm-provider/SPEC.md#the-transcript); the file's
location, naming and lifetime are `artm-run`'s and `artm-agent`'s.

**Why the run directory and not `state.json`.** Three reasons, in order:

1. `STATE_VERSION` is 1 and a mismatch is **treated as corruption** — no
   migrations, by a decision whose argument is that daemon state's whole value
   is that it is recent. A transcript's value is the opposite: it is the thing
   that must survive. Putting the two in one file means an upgrade that discards
   conversations.
2. [the deferred ephemeral root](SPEC.md#considered-and-deferred-the-ephemeral-root) already
   designates the run directory as the surface that is *reclaimed on a policy
   rather than discarded on a namespace exit*, and gives the reason: a run whose
   evidence vanished cannot report honestly. A transcript is that evidence.
3. One file per run means a corrupt transcript costs one agent, not every
   session the daemon was holding.

**Which makes `run.retain` the conversation's retention policy, and creates the
one interaction to get right.**
[the run's cgroup](crates/artmd/SPEC.md#the-runs-cgroup-and-the-host-probe)
has the daemon sweep run directories on `run.retain`/`run.retain_count`.
Reclamation and recovery are now **the same mechanism pointed in opposite
directions**: the sweep must not reclaim a directory whose agent is live or
intended to resume. The rule is that a run is swept only when it is terminal
*and* past the horizon, and `Finished` is **not terminal** — answering a
finished run puts it back to work
([artm-core](crates/artm-core/SPEC.md#task-state)). A sweep that treated
`Finished` as done would delete the transcript of the agent the human was about
to answer, which is the worst available bug in this design and is named here so
that it is a test rather than an incident.

**Eager spawn makes restore a thundering herd, so it is bounded.** The interface
in [ADR-0026](crates/artm/SPEC.md#adr-0026--two-keys-and-a-verb) fills each
project's agent pane on open, so a daemon restoring *N* projects re-spawns *N*
agents, each resolving a credential, each wanting a worktree, each wanting a
cgroup leaf. Three requirements follow:

- **Restore is rate-limited**, not a loop over the state file.
- **A spawn that fails does not retry immediately**; a daemon that dies during
  restore must not crash-loop through every project on the machine.
- **One agent per project is re-spawned**, never the second and subsequent ones.
  They were explicit acts and they come back as records, not processes. Eager is
  a statement about the pane a project opens with, not about everything that was
  ever in it.

**What is deliberately still lost.** The pty, the shell's accumulated state, the
cwd a command had reached, and anything the run wrote outside the worktree and
the run directory — the ephemeral root took that by design. A recovered agent
has its conversation and a *new* shell. That is a real discontinuity and the
transcript should say where it happened, because an agent that believes it is
still in `/tmp/build` is worse than one that knows it was restarted.

**Where that sentence ended up, which is not where it was expected to.** It
cannot be a message: a restored conversation ends on a user message and roles
must alternate, so there is nowhere to append one, and it cannot be merged into
the last message either because `Conversation` is append-only by construction
and that property is load-bearing elsewhere. So it goes in the **system
prompt's volatile half**, which is where per-run facts already live and which
the model reads on the very next turn. The honest limit, recorded at
`artm_run::resume` rather than left to be discovered: `RunTranscript::resume`
appends and writes no second header, so the *file's* header keeps the original
volatile text and a later reader of the file alone would not see the restart.
The live run has it and the chat shows it.

### ADR-0041 — a view is the client's; a window of history rides `Snapshot`

**Status: accepted** (2026-12-13). Closes
[gap 3](README.md#what-is-missing) and spans four crates, which is why it is
here rather than in one of them.

**The problem.** `ScrollTarget` asked for rows above the viewport,
`DaemonMsg::Snapshot` was the only message carrying rows, and `Grid::snapshot`
was clamped to the viewport *by design* — "scrollback is fetched with explicit
requests, not smuggled into a snapshot", which is what bounds the cost of an
attach. The explicit request was never written, so the daemon refused a page-up
and named what was missing. Two decisions had to be made to write it.

**Decision 1: the rows ride the existing `Snapshot`.** `Snapshot::region` is an
`artm_core::Region`, whose `top` is an `i64` documented since the first commit as
indexing scrollback when negative. The sign is the discriminator; the receiving
mirror routes on it. `Features::SCROLLBACK` already gated `Scroll`,
`RequestSnapshot` and `Snapshot`, so a peer withholding the bit could already
neither ask for history nor be sent any. `PROTO_MINOR` therefore did not move.

The alternative, which `artmd`'s own notes had predicted — a new message behind a
new bit — was rejected on three counts: it would have been a second encoding of
the same rows; the bit would have been one no deployment could plausibly
withhold on its own, which is the test a bit has to pass here
([ADR-0023](crates/artm-proto/SPEC.md#adr-0023--reserve-the-turn-protocols-bits-without-designing-its-messages)
and the `HARNESS_SPAWN`/`WORKTREE_ADMIN` precedent); and growing `Snapshot` with
a field was never the option it was described as, since under postcard a new
field is as breaking as an inserted variant. **Nothing was added to the struct.**
The two facts a window has to report — how far back it is and how much there
turned out to be — are `region` and `dropped`, which were already there, and the
region on the wire is always what was *served*.

**Decision 2: the scroll position is the client's, anchored into the history.**
A session has one size and one grid per pane because a grid must have one size.
A *view* is a read, reads cost nothing, and two reads can differ — so the
position is kept per `(client, pane)` on the daemon and the pane never moves.
Putting it on the pane would mean one user's page-up dragging another user's
screen backwards through the transcript with nothing on that screen to explain
it. `tmux` makes the other choice and is right to: its panes are shared by
people pairing. artm's panes are routinely one agent each.

It is stored as an anchor — the absolute count of lines that have ever left the
viewport, minus the offset — rather than as an offset from the live bottom.
With an offset, a pane printing under a scrolled client would slide the window
down the transcript while the daemon went on reporting the same position: the
user would watch what they were reading walk off the top of the pane. Anchored,
the window holds still and the offset is what grows, which is what every
terminal does and what a user means.

**What it costs.** Three bounds, because the clamp this replaces existed to
bound a cost: the window is the pane's own height, it is clamped to what the
pane retains, and `artm_grid::MAX_WINDOW_ROWS` caps it again on the producer's
side where no request can raise it. A client holds **no** history — one window
per scrolled pane, in a grid of its own so the live grid keeps taking deltas —
and re-asks for it with `ScrollTarget::Lines(0)` when a delta says the pane
moved, which is one request per scrolled pane per frame and nothing at all when
nobody is scrolled. The two-stage diff of
[ADR-0013](#decision-record) is untouched: a window is a snapshot, so it takes
the same path a resync does.

**The one refusal left** is a scroll into scrollback while the **alternate
screen** is up. `Grid::scroll_up` archives nothing while a full-screen program
draws, so the rows above such a pane belong to whatever ran before it, and
serving them would hand the user another program's screen and call it this
one's history. Keeping artm's one grid per pane and refusing is cheaper than a
second grid per pane, and the refusal names which program's history it would
have been.

### ADR-0042 — the screen is framed, and the frame is the boundary

**Status: accepted** (2026-12-14). Spans two crates — the geometry is
[artm](crates/artm/SPEC.md#the-panes)'s and the glyphs are
[artm-term](crates/artm-term/SPEC.md#the-frame-is-chrome-and-it-is-composed-rather-than-patched)'s
— which is why it is here.

**The problem.** Each pane gave up its last column to a vertical rule and its
first row to a title. Between them those two did one job — a line that fills a
pane no longer runs into the first character of the pane beside it — and did it
twice, in two places, in two modules, with neither able to say which pane had
focus. The rule was a column of `│` patched over the composed frame by
`paint.rs`; the title was a bold line fed to the pane's own emulator by
`render_text`. Meanwhile `Chrome::borders` had existed since the compositor was
written, drew a box with corners, and **no caller had ever passed it a rect**.

**Decision 1: one frame per pane, and the frame is where the boundary lives.**
The rule and the per-pane title row are deleted. Each pane is outlined, the
outline carries the pane's name on its top edge, and its *weight* says whether
the pane has focus. One mechanism in place of two, and the pane gets its first
row of content back.

The first draft of this ADR said focus was "two colours and nothing else … not a
doubled line", and that was wrong for the reason the rest of this tree states
everywhere: a distinction a reader must not miss is a glyph, because a user in a
light terminal cannot see the colour. Weight carries it and colour reinforces it.
The record of that correction, and the rule that a junction between a heavy frame
and a light one is drawn **heavy**, are in
[artm-term's SPEC](crates/artm-term/SPEC.md#the-frame-is-chrome-and-it-is-composed-rather-than-patched);
[herdr-review.md §2](herdr-review.md#2-the-correction-this-review-forces-on-artms-own-specs)
is where it was caught.

**Decision 2: a connectivity map, not a glyph per case.** Each border cell
records which of up, down, left and right the line continues in; records from
every frame are OR-ed together; the glyph is chosen from the four booleans at
the end. Adjacent frames therefore share a column rather than standing `┐┌`
beside each other, and three panes meeting a divider come out as a tee because
`up | down | right` *is* a tee — not because anything counted the panes. The
alternative, a table of named junction cases, is what the review of `herdr`
found there: twelve arms, twenty-odd entries, and a bug in every entry nobody
had drawn yet.

**Decision 3: `view_size` is the content, and the content is inside the frame.**
The client sends the daemon **one** size per attachment and the daemon applies
it to the whole session, so this number decides where a child's output wraps. It
is the inside of the frame. A pane that reported its framed size would have
every program in it wrapping one column before the user can see, which is the
failure mode the rule column already had and which a frame makes two columns
wide.

**What it costs: `MIN_COLS` × `MIN_ROWS` goes from 60 × 8 to 62 × 10.** The
arithmetic is per pane and deliberately ignores the shared column: a frame costs
each of the two panes two columns, which is four, and the two rules give two of
them back — 60 + 4 − 2 = 62. The rows are simpler, because the panes are side by
side and pay for the top and bottom edges once: 8 + 2 = 10. Counting the shared
divider would give 61, and the extra column is slack in the safe direction. The
layout refuses below that in the sentence it already used, which names both the
minimum and the terminal's actual size.

Two further costs, both accepted:

- **A rect too small to be framed is drawn without a frame**, not with half of
  one, and keeps its whole rect as content. A lone `│` in a one-column pane
  reads as a divider between panes that are not there.
- **A title is clipped to `width - 4` and dropped below five columns.** Padded
  as `" {} "` so the line never touches the text, and clipped to its budget
  *before* it is drawn, so the corner is never what stops it. A frame with one
  end missing reads as a broken pane; a shortened name reads as a shortened
  name.

### Does ADR-0012 still hold?

**Yes, and its reasoning now covers more ground than when it was written.**

ADR-0012 said child exit arrives as a `pidfd`, not as `SIGCHLD`: every child gets
a `pidfd` registered with the loop, so artm installs no `SIGCHLD` handler and
inherits none of the async-signal-safety problems that come with one. A reaper
that must be careful about what it may call is replaced by an ordinary readable
fd.

Commit `3a0867a` added three methods to `PtySupervisor`, and all three extend that
argument rather than straining it:

- **`watch_pid`** generalises the ADR from "the child artm spawned" to "any
  process artm must wait on", which is what a backgrounded job in the agent's
  shell is. A detached job becomes an ordinary readable descriptor on the same
  loop, by the same mechanism, with no second waiting strategy. The
  implementation also records the one case where the mechanism is unavailable —
  `pidfd_open` failing inside a PID namespace — as `Error::Unsupported` naming
  the pid, because "the job is real but invisible from here" must make the caller
  fall back rather than conclude the job died.
- **`foreground_pgrp`** reads `tcgetpgrp` on the controller side, which answers
  "is a command running, or is the shell at a prompt?" **without trusting the
  byte stream**. That is the same instinct as the ADR: prefer a kernel fact over
  an inference. It is the strongest single argument that the pivot and ADR-0012
  agree with each other.
- **`signal_pgrp`** interrupts a command without killing the shell that holds
  every turn's accumulated state — a distinction that only exists because a run
  now has one long-lived shell. It proves the handle is live before signalling, so
  a recycled slot cannot let a stale pgid be signalled through a new pane.

One thing to read carefully before concluding artm-pty owes an implementation
here: all three are **default trait methods** on `PtySupervisor` that return
`Error::Unsupported`, and `LinuxPtySupervisor` overrides all three
(`linux.rs:264`, `:273`, `:282`) while `MockSupervisor` overrides the first two.
Reading only the trait definition makes them look unimplemented. They are not.

Signals are therefore still *sent*, and still not *handled* for child exit. What
has grown is the set of things artm learns from a descriptor rather than from a
handler or from the screen. The ADR's text in
[artm-pty's spec](crates/artm-pty/SPEC.md#exit-is-an-fd-not-a-signal) is accurate
as written; extending it to say so explicitly is the pty pass's job.

### ADR-0043 — a sidebar row is a dot, a name, and where the work is

**Status: accepted** (2026-12-14), with one bullet corrected by implementing it
— see *Confidence* below and
[artm's SPEC](crates/artm/SPEC.md#what-a-sidebar-row-says), which is the
normative text.

**The problem.** A row in the sidebar is assembled out of text that has grown by
accretion: a cursor marker, a label, an attached marker, per-state counts, a
shell count, a change count. The state of a run — the thing the whole product
exists to surface — is a **glyph inside a run of other glyphs**, two columns
into a line, in the same colour as everything beside it. And a row says nothing
about *where the work is*: an agent in a worktree on branch `artm/fix-1` reads
exactly like an agent in the session's own folder.

**Decision.** A row leads with a **coloured dot in the first column**, then the
name, then what the row needs to say about itself:

```
● artm                    ~/src/artm · 3 shells
  ● fix-tests             artm/fix-1 ±4
  ◐ review-docs           artm/docs
  ▫ shell
```

- **The dot is the state and the colour is the state's**, and it is the only
  thing in column one. A state is a bounded set
  ([`TaskState`](crates/artm-core/src/task.rs)), so the colours are a closed
  table in the SPEC rather than a palette: waiting is the one that must be seen
  from across a room. **Every state's glyph is different**, and the colour
  reinforces it — the table in
  [artm's SPEC](crates/artm/SPEC.md#what-a-sidebar-row-says) is normative, and
  the first draft of it collided three states on one `●`.
- **Confidence is the dot's qualifier, not a second glyph.** Reporting a maybe
  as a certainty is the one thing
  [`crate::status`](crates/artm/src/status.rs) exists to prevent, so the
  qualifier survives the redesign.

  **This bullet first said the qualifier stops being a character — `Medium`
  hollow, `Low` dim, the `~` and `?` suffixes gone — and that is withdrawn.**
  Two findings from implementing it, and neither is a matter of taste.
  *Hollowness is already spent*: the state vocabulary is built out of the
  filled/hollow axis, and `●` against `○` is exactly `Working` against `Idle`,
  so "the same dot, hollow" is another state's dot for the two states anybody
  looks at most — a hollow twin per status means twenty glyphs and breaks the
  all-different requirement two bullets up. *Dim is nothing*: a sidebar row
  reaches the screen as a `String` and `crate::paint`'s `sanitize` strips every
  control character, so there is no attribute to set and a qualifier that
  renders as nothing is a maybe rendered as a certainty. The qualifier keeps
  its column; only its vocabulary moves towards this ADR, `◦` for `Medium` and
  `?` unchanged for `Low`. What the ADR actually bought is the column itself,
  which exists because the glyph moved out of the middle of the line.
- **Seen-ness folds into the row's status rather than decorating it.** An unseen
  `Finished` is its own glyph in its own place in one total order, not a
  differently-coloured `✓` — which is what lets a list be sorted by what wants
  attention and lets a project row aggregate its children without a second
  dimension to reconcile. This ADR first proposed the colour, and
  [herdr-review.md](herdr-review.md#2-the-correction-this-review-forces-on-artms-own-specs)
  is why it does not.
- **An agent row names its branch** when the agent is working in a worktree, and
  its path's last component when it is not. The client has the facts the moment
  it asks for them: `WorktreeSummary` carries `branch` and `path`, `RosterEntry`
  carries the `WorktreeId`, and the attach loop does not currently ask for the
  inventory at all. It asks now, as a baseline, gated on `WORKTREE_ADMIN`.
- **A project row names its folder**, which it already does — and it is also now
  the session's *name*, see below.
- The counts keep the rule they have: drawn when known and non-zero, nothing
  when unknown, because unknown is not zero.

**What the reference does, where its documentation says so.** The user named
[herdr](https://github.com/herdrdev/herdr) as the design to take from, and its
configuration reference documents four things worth taking, with its own
defaults quoted:

- **A row is two lines, and the second one is the work.**
  `ui.sidebar.spaces.rows` defaults to
  `[["state_icon", "workspace"], ["branch", "git_status"]]` — state and name on
  the first line, branch and git status on the second. That is a better answer
  than the single line this ADR first proposed: a branch competes with a name
  for width on one line and loses, and the thing it loses to is the thing the
  row is identified by. artm takes the two-line shape for a row whose agent has
  a worktree and keeps one line for everything else, because a blank second line
  is a row of pane spent saying nothing.
- **A coloured dot is the default and a distinct symbol is the alternative.**
  `ui.status_indicators` defaults to `"dots"` with `"symbols"` as the other
  option, described as "compact color dots or distinct static symbols". artm
  needs no setting here, because its dots are *already* distinct per state —
  `●`, `○`, `◌`, `✓`, `✗`, `⊘`, `?` — which is this workspace's own rule
  (`artm-agent`'s SPEC: a distinction a reader must not miss is a different
  glyph and not a dimmer colour, because a user in a light terminal cannot see
  the colour). **Colour is reinforcement and never the only carrier**, and that
  is the one place artm deliberately differs from a Catppuccin-themed interface.
- **A pane border is conditional.** `ui.pane_borders` defaults to `"auto"`:
  borders for split panes, with `"always"` framing a lone pane too. artm frames
  always, because its screen is never one pane — there is a sidebar beside the
  view at every size.
- **Rows are templated.** herdr interpolates tokens (`state_icon`, `branch`,
  `git_status`, `agent`, `$summary`, `terminal_title`) with per-token styling
  rules. artm does **not** adopt that now: a template language is a second
  configuration surface and the rows here have one shape. It is recorded as the
  precedent for the day somebody wants a row to say something artm did not
  think of.

**A state rolls up, and the order it rolls up by already exists.** herdr's
sidebar "rolls state upward" — "a blocked agent makes its pane, tab, and
workspace look blocked" — and its documentation does not state what a workspace
shows when it holds both a blocked agent and a working one. artm must, and does
not need a new order to do it: `AwaitingInput` wins, then `Unknown`, then
`Stalled`, then `Finished`, then `Failed`/`Killed`; `Working`, `Starting` and
`Idle` never ask. That order used to also decide which agent *claimed the
view*; since 2026-12-28 nothing claims it — artm never moves the view by itself
and `n` walks a first-in-first-out inbox instead (see
[the panes](crates/artm/SPEC.md#the-panes)) — so the order is the sidebar's
alone.

**A finished run you have not looked at is not the same as an idle one.**
herdr's state set distinguishes `done` — "finished and you have not looked at it
yet" — from `idle`, "finished or waiting and has been seen", and tracks the
badge **per client**: "viewing a completion in one client does not clear another
client's Done badge." artm has `Finished` and no notion of seen, so an agent
that finished while you were elsewhere looks exactly like one you read ten
minutes ago. Seen-ness is **the client's**, by the rule
[ADR-0041](#adr-0041--a-view-is-the-clients-a-window-of-history-rides-snapshot)
and [ADR-0042](#adr-0042--the-screen-is-framed-and-the-frame-is-the-boundary)
arrived at together — a view of a grid is the viewer's; anything that changes a
grid is the session's — so it is held in the client, cleared when the cursor
rests on the run, and never sent to the daemon. The dot for an unseen
`Finished` is the one that keeps the attention: drawn in the accent rather than
in `Finished`'s own green until it has been looked at.

**A session is named after the folder it is in.** `artm-session`'s
`default_name` numbers sessions — `0`, `1`, `2` — with the argument that
`artm attach 3` is typeable. The argument is real and the result is a product
whose status row says `0`, so it is overturned: a session with no name given is
named after the last component of its `cwd`, de-duplicated with a numeric
suffix (`artm`, `artm-2`). Typeability is kept by `artm attach` continuing to
accept a bare index as well as a name, which is the half of the old argument
worth keeping.

### ADR-0044 — a selection belongs to artm or to the terminal, and the frame says which

**Status: accepted** (2026-12-15), **with its rejected alternative adopted**
— see the amendment at the end. Amends
[artm's SPEC](crates/artm/SPEC.md#selecting-with-the-mouse-and-the-clipboard),
which specified the selection but not the trade the default makes.

**The problem.** `ui.mouse` defaults to `passthrough`, which leaves the mouse to
the program in the pane or, when nothing has asked for it, to the terminal. That
was argued as the better trade — the terminal's own copy-on-select is good and
taking it away to offer a worse one would be a bad swap. What the argument
missed is that the terminal's selection is a rectangle of the **terminal's**
screen, and artm's screen has two panes side by side in it. Every drag in the
view splices the sidebar into the text.

**Decision.** Both selections stay, the difference is specified rather than
implied, and the frame is what makes it legible:

- **artm's own selection never crosses a pane.** It is clipped to the pane it
  began in; a drag that leaves the pane extends to that pane's edge and stops.
  This is already how `select.rs` behaves and it is now a requirement rather
  than an implementation detail.
- **The host terminal's selection is a screen rectangle and artm cannot change
  that.** Not with a different renderer, not with a different compositor: the
  terminal is selecting its own grid. What artm can do is draw the boundary, so
  a selection that crosses it is visibly crossing something.
- **The status row says which mouse is which** the first time a drag crosses a
  pane boundary under `passthrough`, naming `ui.mouse = "artm"` — once per
  attachment, because a hint that repeats is noise.
- Most terminals offer a **block selection** on a modifier (commonly `Alt`),
  which selects a rectangle inside one pane. The documentation says so, because
  it is the answer that costs nothing to implement.

**Rejected: changing the default to `artm`.** It would fix the drag and take
away the terminal's own copy-on-select, including in the sidebar, for every
user who never splits. The hint plus the frame costs them nothing and tells
them what to type.

#### Amendment (2026-12-15): a fourth mode, and it is the default

**The rejection above was right about the trade and wrong that the trade had
to be made.** It weighed two fixed settings against each other — `passthrough`
loses the drag, `artm` loses `vim`'s mouse — and the maintainer, asked to use
artm, reported the one the default produces: a selection that splices the
sidebar into every line, and no copy-on-select of artm's own. A hint naming a
setting is not an answer to that; it is a note telling the user the default is
wrong for them.

What the original decision missed is that **the conflict is not simultaneous**.
A shell at a prompt has asked for no mouse, and that is exactly when somebody
selects text. A full-screen program has asked, and that is exactly when they do
not. The pane's own mode flags already say which it is — `follow_modes` has
mirrored them since it was written — so the question can be answered **per
frame** instead of per configuration.

So `ui.mouse` has a fourth value, `auto`, and it is the default: artm takes
click and drag while the focused pane's child has asked for neither, and hands
them back the instant one asks. `passthrough` and `artm` both remain, because
`auto`'s real cost is that the gesture changes meaning with the pane, and
somebody who wants one meaning should be able to say so.

Two things fell out of implementing it, both of which were latent bugs rather
than consequences:

- **Decoding has to follow the same per-frame decision tracking does.** A
  decoder left on while the child holds the mouse swallows every report,
  because an event artm declines to act on is an event nobody forwards. The
  pane's mouse would have silently stopped working.
- **A press outside the view started a selection inside it.** `view_pos`
  clamped *every* report into the view's rect, so pressing in the sidebar and
  dragging selected shell output the pointer had never been over. Clamping is
  right during a drag — leaving the pane means "keep going to the edge" — and
  wrong at the press, where it invents a gesture nobody made. There are two
  functions now, and the requirement that a selection never crosses a pane is
  true at the *start* of a gesture rather than only at its end.

The status-row hint and the block-selection documentation are unaffected and
still apply to `passthrough`.

### ADR-0045 — artm-agent opens before it can fail

**Status: accepted and implemented** (2026-12-15). The error variant it asks
for is `artm_core::Error::Missing`; the interface is
[artm-agent's](crates/artm-agent/SPEC.md#the-interface).

**The problem.** `artm-agent` is an agent CLI whose interface is a chat, and it
currently resolves its configuration, its credential, its provider settings, its
worktree and its sandbox plan **before** the chat exists. Everything fallible is
ordered before the terminal is claimed, and the reason is good — an agent that
cannot start should say why in the shell that launched it rather than inside a
raw-mode screen nobody can read. The consequence is that a user with no API key
configured types `artm-agent` and gets a diagnostic, where every comparable tool
— Claude Code, Codex, Junie — opens, says what is missing *in its own
interface*, and lets them fix it there.

**Decision.** Exactly one condition keeps the interface closed: **there is no
terminal**. A chat cannot be drawn into a pipe, and that refusal stays where it
is, in the shell, with the sentence it has.

Everything else opens the interface first and is reported inside it:

| Pre-flight fact | Where it is reported | What the agent can still do |
|---|---|---|
| no terminal | the shell, exit non-zero | nothing: there is no interface |
| no credential | first line of the chat, naming the variable and `artm provider check` | everything but a turn |
| provider unreachable | the chat, once, with the probe's own sentence | everything but a turn |
| `bwrap` missing | the chat, as the degraded sandbox it already reports | everything, unsandboxed and saying so |
| no worktree (branch in use, dirty tree) | the chat, naming the branch | everything in the session's own folder |
| configuration refused (untrusted, bad key) | the shell, exit non-zero | nothing: the configuration decides what the agent *is* |

The line between the two tables is: **does the fact prevent the interface, or
only a turn?** A credential prevents a turn. A terminal prevents the interface.
A configuration that cannot be parsed prevents knowing what the interface is.

**The error type cannot currently tell those apart, and that is the first thing
to fix.** What a user sees today is

```
artm-agent: invalid configuration: the provider credential is environment
variable $ANTHROPIC_API_KEY, which is not set in this process's environment
```

and the configuration in that sentence is *valid*: it correctly names an
environment variable, and `artm config dump` would print it without complaint.
What is missing is the **environment**, which is not a configuration fact at
all — it is the same class as `bwrap` not being installed. The sentence is
accurate about the cause and wrong about the category, and the category is what
decides which side of the line above it falls on.

`artm_core::Error` has `Config`, `NotFound`, `Unsupported` and `Refused`, and
`resolve_credential` reaches for `Config` because none of them says *the
environment did not have what the configuration pointed at*. So: a variant that
does — the name is the implementer's to pick, `Error::Missing` is the obvious
one — raised by `resolve_credential` and by every other pre-flight check whose
failure is about the machine rather than about the file. The rule that follows
it: **a caller routes on the variant, never on the text of the message**, which
is why this cannot be fixed by rewording the sentence.

**Implemented.** `Error::Missing` exists, with `Error::is_missing` as the
predicate callers route on — a function rather than a `matches!` repeated at
each site, so the next variant of this kind is added in one place instead of
some. `resolve_credential` raises it for every failure where the configuration
was right and the machine was not, and keeps `Config` for the one genuinely
malformed file (a `command` source with no argv). `artm-agent` routes on it and
carries the result into the chat as `facts::Credential::Missing`. Three more
pre-flight facts moved to the same side of the line: a worktree that cannot be
made is a note and the agent works in the session's folder, a missing `bwrap` is
the degraded sandbox the status row already shows, and a task given on the
command line with no credential is **kept** rather than refused, so that the one
thing the user had already said is not thrown away.

**And the interface is an agent CLI, not a transcript.** The requirements are in
[artm-agent's SPEC](crates/artm-agent/SPEC.md#the-interface): its own commands
in the composer, a rendering per kind of thing the agent does, and a status line
that always says which model, which worktree and which sandbox. A tool whose
whole surface is a text stream makes the user guess what it can do; the commands
are the discoverable part, and `/help` is the one that must exist.

### ADR-0046 — a binding can be live in one place and not another

**Status: accepted** (2026-12-15). Spans two crates — the clause is
[artm-config](crates/artm-config/SPEC.md#adr-0007--modal-not-prefix-bound)'s and
the condition it is evaluated against is
[artm](crates/artm/SPEC.md#with-the-cursor-in-the-sidebar-the-run-scoped-keys-act-on-it)'s
— which is why it is here. **It is also here because it was missing**: the
mechanism was specified in both crate SPECs and implemented without a record at
this level, and two briefs cited
[ADR-0044](#adr-0044--a-selection-belongs-to-artm-or-to-the-terminal-and-the-frame-says-which)
for it, which is the ADR about mouse selections and has nothing to do with
keys. The agent that built the clause refused to mark that ADR accepted on the
strength of a keymap change, correctly, and declined to mint a number of its own
because ADR numbers are a shared space and parallel agents collide in those. So
the number is allocated here.

**The problem.** `keymap.bind`'s `when` table was parsed, merged, validated and
**read by nothing** from the day the schema was written. A condition nobody
evaluates is worse than no condition: a binding guarded by one is silently live
everywhere, and `docs/examples/keymap.toml` shipped `when = { pane_kind = "run" }`
— a key no version of artm has ever had — for exactly as long as nothing looked.

**Decision.** `when` is evaluated, and its first key is `focus`, taking the pane
roles the client draws. The clause earns its keep immediately: `d` closes the
element the sidebar's cursor is on and does nothing in the view, which is how one
letter can be destructive in a list and inert over a terminal.

- **An unknown `when` key fails the load**, as an unknown action does. The
  example file's invented key is the argument: the failure mode of a silently
  ignored condition is a binding that works everywhere and a user who cannot
  tell. The known keys are a closed list in artm-config with a test that fails
  when it grows one the documentation does not name.
- **The focus is pushed in once per read of the terminal**, before decoding, so
  a binding is never resolved against a focus one frame stale.
- **`artm keys list` prints the clause and the which-key panel filters on it.**
  A key that is live only somewhere must say where, or the panel is a list of
  things that may or may not happen.

**What it cannot do, which is the cost.** The keymap is keyed by
`(Mode, Chord)`, so one chord in one mode has one binding whatever its clause.
`d` fits because `d` was free. The other five letters
[artm's SPEC asks for](crates/artm/SPEC.md#with-the-cursor-in-the-sidebar-the-run-scoped-keys-act-on-it)
— `r`, `i`, `K`, `l`, `p` without their leader — do not, because binding them in
the sidebar would take `mode.insert` and `pane.focus_right` away from the view,
which the same section forbids in the same breath it asks for them. (`r` and `K`
were `mode.pane_resize` and `pane.swap_up` until the layout keys were removed on
2026-12-28, and are free now.) A focus-dependent `<CR>` is blocked the same way.

Keying by `(Mode, Chord, When)` would allow both, and the price is that a user's
unconditional `keys = "d"` would sit *beside* the default rather than replacing
it — an override that silently does not override, which is a worse bug than the
one it fixes. **Booked, not paid.** The day someone wants the other five letters,
that is the decision to make, and it is a decision about *overriding*, not about
focus.

### ADR-0047 — a session ends when it is spent, and is held while it holds unread output

**Status: accepted** (2026-12-15), with one half **booked and not paid** — see
the cost below, which is a decision this tree has not yet made rather than a
detail of this one. The mechanism is
[artmd](crates/artmd/SPEC.md#a-sessions-lifetime-and-the-one-teardown)'s; the
number is here because the alternatives are user-visible product behaviour and
each fails differently, which is what an ADR is for. The agent that implemented
it said it deserved one and declined to mint a number, correctly: ADR numbers
are a shared space and this session collided in those three times.

**The problem, which a user hit in person.** Typing `exit` in your only shell
froze artm. The pane exited, the daemon kept the session, a bare `artm`
reattached to it, and **no key artm served could make a pane** — a dead session
with nothing to type into. [ADR-0010](crates/artmd/SPEC.md#scope)
says sessions survive a client exiting, which is right and was read one step too
far: surviving a *client* is not surviving the last *pane*.

**The three alternatives, and how each fails.**

| | failure |
|---|---|
| never end | the freeze above: a paneless session nothing can revive |
| always end on the last exit | an agent's pane exits **when it finishes**, so a worktree session would delete the output the user was waiting for, at the moment they were waiting for it |
| end when the last client detaches | `artm` is built to be detached from; this turns "I looked away" into "my work is gone" |

**Decision.** A session ends itself when **every pane in it has exited**, asked
after the pending-restart decision and reading its result, because a restart puts
a live child back in a pane that just lost one. The teardown is
`Daemon::close_session` — **one** function doing all seven things a session's end
requires, used by this path and by `artm kill` both, because two teardowns that
can disagree about which of the seven to do is the bug this shape prevents. The
last session ending marks the daemon idle, and an idle daemon shuts down: `exit`
in the last shell ends the whole thing, which is what the word means.

**Unless it holds unread output**, in which case it is held: attachable,
unchanged, with its exited panes' scrollback intact, because reading that output
is the entire reason to hold it.

**What the hold actually costs today, exactly.** The daemon cannot tell a read
finish from an unread one. Seen-ness is `Roster::seen` in the *client* — a
`BTreeSet<RunId>` whose own doc says there is no wire field for it — so
`unread_finish` resolves the unknown in the only direction that cannot destroy
output: **a session that has ever hosted a run is held, and is never released.**
In practice a session of plain shells ends with its last shell, and an agent's
session becomes a held one.

So the freeze is cured where the user met it and **survives, narrowed, for agent
sessions** — with one difference that matters: a held session is a sidebar row,
and `d` on it ends the project after a question
([ADR-0046](#adr-0046--a-binding-can-be-live-in-one-place-and-not-another)). The
trap was never "a session with no panes"; it was "a session with no panes and no
served key". There is a served key now.

**Releasing a held session is the open decision**, and the question to answer
first is not "which wire field" but **whether the daemon should hold seen-ness
at all** — it is per-viewer, and a daemon that averages two users' attention
reports a third thing that is true for neither. The alternatives worth weighing
are a client telling the daemon what it has read (a wire addition), treating an
attach-then-detach as a read (cheap, wrong when the user attached to a different
tab), and a grace period (which ends the session on a clock, the one input that
has nothing to do with whether anybody looked). Named in
[artmd's open decisions](crates/artmd/SPEC.md#open-decisions).

### ADR-0048 — a model id is open, and a vendor is a base URL

**Status: accepted** (2026-12-15). Numbers 0048 and 0049 were allocated in one
pass by one session; `AGENT.md`'s rule about shared number spaces applies and
nobody else was holding them.

**The problem.** `provider.kind = "openai-compatible"` had been in the schema
since the pivot, refused at load with a message telling the user to put a
gateway in front of their endpoint. That is a workable answer and it is not the
one a product that calls itself a harness should give: every vendor worth
reaching speaks the OpenAI chat-completions shape, and artm spoke one wire.

The obstacle was not the HTTP. It was that **`Model` was a closed enum of four
Anthropic ids**, and the `Provider` trait returns one. There is no variant that
holds `deepseek-reasoner`. A closed set of model ids is a closed set of vendors,
and no amount of backend code gets around a type that cannot name the thing it
is calling.

**Decision, in three parts.**

1. **`Model` is an open identifier**: any non-empty id up to 64 bytes, still
   `Copy` (a fixed inline buffer), with the four Anthropic ids kept as
   associated constants so every `Model::Opus55` in the workspace kept
   compiling and kept meaning what it meant. What an open set threatened to
   lose is the check the type existed for — a near-miss like `claude-opus-5.5`
   is a 404 whose message says nothing — so that check moved to
   `Model::anthropic_checked`, which fires on an unrecognised `claude-*` id and
   is silent about everything else. artm is not the authority on anybody else's
   catalogue, and a new model release must not need an artm release.
2. **Usage is tokens, never money.** A vendor reports usage, not a price, and
   a price list for every vendor's catalogue would be wrong within a month and
   wrong *silently*. So every turn reports its **tokens**, which the response
   carried, and nothing turns them into money. A turn is recorded against the
   model that served it, including an id `interpret` could not parse.
3. **A vendor is a base URL, a wire and an environment variable** —
   `artm_provider::vendor`, and `provider.vendor = "groq"` is the whole
   configuration. Explicit settings beat the vendor's; the vendor beats the
   default. Deliberately a catalogue of **endpoints**, not of models: a vendor's
   base URL and the variable its SDK reads are effectively permanent, and its
   model list turns over every few weeks, so there is one `example_model` per
   entry shown as an example and never used silently.

**The backend translates the wire and reuses the interpreter.** `artm-provider`'s
turn decision — which tool was called, whether exactly one was, what the stop
reason means — is the most carefully tested thing in the crate. A second backend
could have grown its own copy; it would have drifted, and in the direction
nobody notices. So `openai.rs` turns a conversation into the OpenAI shape,
assembles the stream, and turns the result back into the Anthropic-shaped
`MessagesResponse` the existing interpreter already consumes. Every decision is
made once, by the same code, for both vendors. **A vendor not in the catalogue
is not unsupported** — it is one `base_url` away, which is what "vendor
agnostic" has to mean to be worth claiming.

**What it costs.** Two wires is two things to keep working against real
services, and artm has never called either. The translation has four places
that are easy to get wrong and each has a test naming it: `prompt_tokens`
includes cached tokens where Anthropic's `input_tokens` does not; tool
arguments are a JSON *string*; a tool result is its own message with role
`tool`; and the bash tool, which is a server-side tool type with no schema on
the Anthropic wire, has to have one written out here.

### ADR-0049 — the drawing is a cell grid, and that is a choice with a boundary

**Status: accepted** (2026-12-15), and mostly a **record of what is already
true**, written because the question was asked directly: is artm restricting
itself by drawing into a terminal?

**The answer is that the seam is already in the right place, and the limit is
one layer below where it looks.**

`artm-term`'s [`RenderOp`] is a draw list over a **grid of styled cells** —
move, write a run of cells, clear, scroll a region, place a cursor — and
`RenderBackend` is the trait that consumes it. `AnsiBackend` is *one*
implementation; `NullBackend` is another, and the whole test suite draws into
it. Nothing above that seam emits an escape sequence. A GPU or GUI renderer
would implement `RenderBackend`, consume the same ops, and need no change
anywhere in the compositor, the client or the agent.

So the honest statement of the boundary is:

| Bound to a terminal | Not bound |
|---|---|
| `AnsiBackend`, `TtyGuard`, `InputDecoder`, `appearance` — one crate, named modules | `Compositor`, `Screen`, `RenderOp`, `StyledLine`, every layout in `artm` and `artm-agent` |
| Colour as **SGR indices**, so the user's theme picks hues | the *decision* to let the theme pick, which any renderer can honour |
| The cell's 16-byte packing, tuned for a pane's scrollback | the idea of a cell |

**The real constraint is the cell grid itself, and it is forced rather than
chosen.** artm's panes contain other people's terminal programs on real PTYs. A
pane's content *is* a grid of character cells, because that is what the program
in it writes. No renderer changes that: a prettier artm would still be showing
`vim` a `TERM`, and `vim` would still be addressing cells. Sub-cell graphics,
proportional text and per-glyph positioning are available to artm's **own
chrome** and not to a pane, and a design that used them for chrome would make
the chrome and the content look like two different programs — which is the
actual reason not to, and it is a design reason rather than a technical one.

**What this decision commits to**, so that the boundary does not erode:

- **Nothing above `RenderBackend` learns what a terminal is.** No module outside
  `artm-term` emits an escape sequence or reasons about one. `StyledLine` is the
  type that holds this line: a span says *bold*, *dim*, *colour 4* — never SGR,
  never bytes.
- **`TermCaps` is the capability channel**, and a non-terminal backend answers
  it like any other. `unicode` is the interesting one: it already exists, and
  `artm-agent`'s `Glyphs` is the pattern — every glyph artm spells has a
  stand-in, walked by a test.
- **The grid is not negotiable for pane content and is not a ceiling for
  chrome.** A future backend may draw chrome however it likes, as long as it
  occupies the cells the compositor allocated, because the layout arithmetic
  everything else does is in cells.

**Not decided**, and named rather than left implied: whether artm ever ships a
second backend. Nothing here argues it should. What this ADR fixes is that the
cost of finding out is one crate, and that the answer to "are we restricting
ourselves" is *no, except where the panes restrict us, and that part is not
ours to choose*.

[`RenderOp`]: crates/artm-term/SPEC.md

## Open decisions at workspace level

Per-component gaps live in each crate's `SPEC.md`, under *Open decisions*. These
span the workspace:

- **One module exists that nothing calls, and it was three.** This entry said
  three — `artm_provider::transcript`, `artm_run::transcript` and
  `artmd::eager` — and argued they were ahead of a named consumer rather than
  behind a retired one, unlike `artm-core::token`, which was deleted on
  2026-12-12 for being 134 lines and five tests nothing referenced. The
  argument was load-bearing and is now half discharged: the two transcript
  modules have a consumer, because `artm_run::state::Run` holds a transcript
  and appends on every push, and `artm-agent` creates one before the first
  turn. `artmd::eager` (10 tests) still has none.

  **What would make it the same as `token`: the wiring not landing.** The
  blocker is unchanged and narrow — `spawn_harness` reports every failure to a
  `ClientId`, and an eager spawn has no client whose request should fail, so
  the spawning half needs separating from the reporting half. That separation
  is the only thing between `eager` and a caller. If it is not made, `eager` is
  dead vocabulary with good tests and the honest action is to delete it rather
  than to keep it on the strength of an ADR. A test suite is not a consumer.

  One smaller thing in the same shape: `is_sweepable` still has no caller,
  because nothing sweeps. `artm_run::transcript::read` **has one** now —
  `artm_run::resume`, behind `artm-agent --resume` — which is what closed the
  recovering half of [ADR-0040](#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)
  for a standalone agent, and which found two bugs in the written-but-unwalked
  path on the way. That is the argument for this entry restated as evidence: a
  module with good tests and no consumer is not merely unused, it is
  *unchecked against the thing it was written for*.

- **The isolation stack is one layer built and two specified.** Layered
  enforcement, the ephemeral root and the run's cgroup were written in one pass
  on 2026-12-12, consolidated into ADR-0039 the same day, and had no code. The
  cgroup leaf has code now, which changes what is open here rather than closing
  it: three decisions recorded together, by one reading of the kernel's
  facilities and one measurement of one host, have still had no contact with a
  second machine, and the two self-applied layers — seccomp and Landlock — have
  no code at all. The part most likely to be wrong is the one that was cheapest
  to write: the Landlock floor, which decides which users artm turns away.

  **One claim in that list stopped being unproven and is worth naming
  precisely.** The argument that `cgroup.kill` refunds ADR-0016's cost — kill by
  membership, so no PID namespace is needed and no pid can be reused out from
  under the kill — is now implemented and tested against this kernel, including
  a child of a child inheriting membership through `exec`. What is still
  untested is the case it exists for: no detached job has ever outlived a real
  agent's shell and been killed by it, because no model has ever run a command
  here. The mechanism is proven; the scenario is not.

  The dependency arithmetic is unchanged and was the reliable part:
  `seccompiler` was measured at +1 lock package and `landlock` at +4 with a
  `syn` duplicate, by adding both and reverting.
- **Nothing here has ever dispatched a turn against a real provider.** This
  bullet used to say `artm-provider` and `artm-run` do not exist. They do —
  151 and 90 tests, a `SPEC.md` and a `README.md` each — so the entry is not
  marked green but rewritten down to the part of it that is still open, which is
  the part that always mattered: every turn artm has run has been run against a
  fake. The 23 `#[ignore]`d tests are where the real counterparties wait — a
  real `bwrap`, a real interactive `bash`, a real `git`, and
  `artm-provider/tests/live_api.rs`, whose two tests talk to the real API and
  are gated behind a credential because they spend money. The test exists; the
  key does not. See [README.md](README.md) gap 1.
- **Duplicate lock versions: one, not five**, and the correction is the
  interesting part. This document said two, the gate found five by grepping
  `Cargo.lock`, and the gate was measuring the wrong thing. `Cargo.lock` is the
  union over every target and every feature — it says what *could* be resolved
  somewhere, not what any build compiles. Asking `cargo tree --target` instead,
  across all three targets artm ships to and including build and dev edges,
  leaves exactly one: `base64` 0.22.1 + 0.23.1, where `reqwest 0.12.28` wants
  0.22 and its own `hyper-util 0.1.22` wants 0.23.

  The three that fell away are worth naming, because the old list presented them
  as defects: `windows-sys` 0.52 + 0.61 is Windows, and artm is Linux-only;
  `getrandom` 0.2 + 0.4 is reachable only through non-Linux paths; and
  `embedded-io` 0.4 + 0.6 is `postcard 1.2.0` depending on both versions itself
  through feature paths no Linux build takes. A CVE in `windows-sys` 0.52 cannot
  reach a binary that never compiles it, so the audit-surface argument that
  justified counting them in fact points the other way. `syn` 2.0.119 + 3.0.10
  was real and was resolved by a dependency update.

  The survivor is not actionable from here either — the only lever is
  `reqwest 0.13`, which unifies `base64` and which was measured and rejected for
  adding 25 packages, a C toolchain in the release path, and three platforms'
  certificate verifiers to a Linux-only project. It is therefore a **documented,
  self-expiring exception**: `check-dup-lock.sh` fails if an allowed duplicate
  *stops* being duplicated, so the list cannot outlive the problems it
  describes. That property is what distinguishes it from switching the gate off,
  which is the failure mode a gate whose failures are all unfixable invites.
- **Four gate failures this section used to list are closed**, and they are
  recorded here in one line rather than four green bullets, because an open
  decision whose subject is gone should stop taking up room: the last broken
  markdown link turned green when `artm-provider` grew the SPEC it pointed at;
  clippy's 40 warnings and `cargo fmt`'s 766 diff sites were cleared by the
  passes that finished the crates and added `rustfmt.toml`; and the two
  unresolved intra-doc links were fixed in `artm-worktree/src/lib.rs` and
  `artm-shell/src/capture.rs`. The *What CI must enforce* table above is the
  live record, and it keeps what each row was failing with.
- **artm-term's suite is verified, and the explanation is confirmed.** This was
  the oldest unresolved defect in the project and the only one whose cost of
  being wrong was somebody's session, so it is retracted in place rather than
  deleted. `Compositor::diff`'s infinite allocation was the cause, confirmed by
  experiment both ways under `systemd-run` with `MemorySwapMax=0`; the
  `TtyGuard` raw-descriptor bug was real, was fixed, and was **not** the cause.
  The suite runs in the gate under a memory cap and passes 90. What is left is a
  general lesson rather than a defect: a cap, not a descriptor audit, is the
  containment that matches an unbounded allocation.
- **Source comments asserting retired rules were cleaned out on 2026-12-12.**
  This bullet used to name three *documents* — the root `Cargo.toml` lint
  comment, `artm-pty/SPEC.md`'s zero-C section, `artm-term/SPEC.md`'s
  unsafe relaxation — and every one of those is now current. The pass that
  closed them did not cover source comments, where the same claims had outlived
  the same two ADRs: the zero-C claim in `artm-pty/src/lib.rs` and
  `spawn.rs` and in `artm-worktree/src/worktree.rs` (ADR-0034), and the
  "epoll thread" and "hand-rolled epoll loop" framing in `artm-core`'s
  `error.rs` and `slotmap.rs` (ADR-0033). The one that mattered most was the
  `pre_exec` SAFETY comment in `spawn.rs`, which argued the absent
  `sigprocmask` reset from "`artmd` uses handlers that write to an eventfd" —
  machinery ADR-0033 removed. **The conclusion held and the reason did not**,
  which is the worse of the two failures for a SAFETY comment to have: a reader
  checking whether the argument still applies would have checked it against the
  wrong mechanism. It now names tokio's signal driver, and says what would have
  to change for the absence to become a bug. The lesson for this bullet's
  successor: a retired-rules sweep that covers only documents leaves the
  assertions in the places a reader reaches for first.
- **ADR-0001–0003 and ADR-0008 are cited by no code in the tree.** The numbering
  implies they were planned; their subjects are not recoverable from what
  exists, so they are **unassigned** rather than lost. Do not reuse the numbers.
  If a future decision wants one of those slots, it takes the next free number
  instead. In the crate-local band, 0017 and 0024–0026 are free: 0027–0029 are
  `artm-run`'s, which is the one case where the citation came first and the text
  came later.

## Where the original spec files went

The code used to cite a `docs/spec/` tree that was never written. Those subjects
now live with their components, or no longer exist:

| Was | Now |
|---|---|
| `10-harness.md` | **Gone.** Declarative harnesses were killed by [ADR-0030](#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses); artm *is* the harness. The shell half of the subject is [artm-shell/SPEC.md](crates/artm-shell/SPEC.md) |
| `12-state-detection.md` | **Gone.** There is no classifier. `TaskState` is a fact: [artm-core § Task state](crates/artm-core/SPEC.md#task-state) |
| `13-worktrees.md` | [artm-worktree § Worktrees](crates/artm-worktree/SPEC.md#2-worktrees) |
| `14-cache.md` | **Gone**, with the crate: [ADR-0032](#adr-0032--drop-the-cache-layer) |
| `20-wire-protocol.md` | [artm-proto/SPEC.md](crates/artm-proto/SPEC.md) |
| `21-terminal-model.md` | [artm-grid/SPEC.md](crates/artm-grid/SPEC.md) |
| `22-keymap.md` | [artm-config § ADR-0007](crates/artm-config/SPEC.md#adr-0007--modal-not-prefix-bound) |
| `25-config.md` | [artm-config/SPEC.md](crates/artm-config/SPEC.md) |
