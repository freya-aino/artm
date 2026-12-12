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
since it has no behaviour of its own. The sentence above about placeholder modules is stale in the
same direction: `artm-provider` and `artm-run` are both implemented, and
`artm-run`'s turn loop grew its first tests when `artm-agent` needed a turn to
report what it had done.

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
now contains **exactly one `unsafe` block**, at `crates/artm-pty/src/spawn.rs:145`.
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

The measured baseline, on **2026-12-11**: **16 direct third-party crates** in
`[workspace.dependencies]` (every crate in the workspace takes its dependencies
from there — no member declares a version of its own), expanding to **175
third-party packages** in `Cargo.lock` alongside the 15 artm packages, 190
`[[package]]` entries in total. The jump from 59 to 175 is almost entirely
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

**CI exists.** `.github/workflows/ci.yml` runs six jobs covering ten gates, and
every one of them is either a `cargo` invocation or a script in `scripts/`, so a
contributor can run the identical check locally. The workflow deliberately uses
no third-party actions beyond checkout, the toolchain and the cache: this
project's dependency discipline extends to its supply chain, and a gate nobody
can read is a gate nobody trusts.

The **Today** column was re-measured on 2026-12-11 on the tree this document
describes, each by the command in the Check column, with a private
`CARGO_TARGET_DIR` — a shared one can serve a sibling branch's test binary and
quietly inflate a count.

| Gate | Check | Today |
|---|---|---|
| Build | `cargo check --workspace --all-targets --locked` | **Passes**, zero warnings. It was failing when the gate was written — four `E0433`s over a `CellText` missing from an import in artm-term's test code — which is the case for `--all-targets`: a test that stopped compiling is a test that stopped running, and nothing else here would notice |
| Lints | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **Fails, 40 warnings** across 6 crates: artm-core 20 (all `cast_lossless`), artm-worktree 8, artm-grid 4, artm-pty 3, artm-session 3, artm-proto 2. **artm-term, artm-config, artm-shell and artm-sandbox are clean** — this was 50 across 8 crates when CI landed, and each crate's own pass has been clearing its own. Most of what is left is mechanical, but `cast_possible_truncation` fires three times and those are what the workspace lint set exists for |
| Formatting | `cargo fmt --all --check` | **Fails, 766 diff sites across 67 files**, and the number grows with every crate that lands. There is no `rustfmt.toml`, and the tree is written throughout in a compact style default rustfmt rejects. Adding `use_small_heuristics = "Max"` — which is what that style actually asks for — was measured to cut it to roughly 152, so most of this is a missing config file and the rest is genuine drift. Resolving it is two commits, one adding the config and one running `cargo fmt --all`, and both touch every crate at once, which is why it waits for the code passes to finish |
| Tests | `scripts/test.sh` — per-crate, redirected, stdin detached, timeout-bounded | **Passes: 1,398 tests** over all sixteen crates, plus 23 `#[ignore]`d. artm 305, artm-provider 151, artm-shell 141, artmd 111, artm-config 106, artm-run 90, artm-term 90, artm-proto 82, artm-grid 67, artm-sandbox 59, artm-worktree 51, artm-session 46, artm-agent 41, artm-core 30, artm-pty 23, artm-tests 5. No crate has none, which this row recorded as four until the client, the daemon, the provider and the run loop each got their own pass. artm-term is included rather than refused: the runner caps its memory, which is what made it safe to run at all |
| Dependency ceiling | `scripts/check-deps.sh` — 20 direct, 190 third-party lock packages | **Passes**: 16 direct, 175 third-party of 190 `[[package]]` entries |
| Duplicate versions | `scripts/check-dup-lock.sh` — no crate is *compiled* at two versions for a supported target | **Passes**, with one self-expiring exception: `base64` 0.22.1 + 0.23.1, inside reqwest's own tree. `syn` was resolved by a dependency update; `embedded-io`, `getrandom` and `windows-sys` are in the lock but compiled by no target artm ships to |
| Unsafe audit | `scripts/check-unsafe.sh` — exactly **one** crate relaxes `unsafe_code`, and only `artm-pty/src/spawn.rs` contains `unsafe` | **Passes.** One relaxation (`crates/artm-pty/Cargo.toml`), one block (`spawn.rs:145`). This document said "exactly two" of each, and is wrong in the *tighter* direction |
| Docs | `RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps --locked` | **Fails, 2** unresolved intra-doc links: `crates/artm-worktree/src/lib.rs:6` (`[`Origin`]`, wants `worktree::Origin`) and `crates/artm-shell/src/capture.rs:125` (`[`Self::feed`]`, no such method) |
| Markdown links | `python3 scripts/check-md-links.py` — every relative link and anchor resolves | **Passes**: 311 relative links across 37 files, 168 of them anchored. It has been green since `artm-provider` and `artm-run` grew the SPECs the last broken links pointed at |
| Licences | `scripts/check-licences.sh` | **Passes**: both texts present, all 15 manifests agree |
| Component docs | `scripts/check-docs.sh` — every crate carries both a `SPEC.md` and a `README.md` | **Passes, all sixteen** — for the first time since this table was written, and enforced in CI as of the same commit. The gate deliberately checks only that the files exist and are not empty: judging a SPEC's contents is a review question, and a template would have made `artm-tests`' SPEC worse rather than better |

**There is deliberately no `libc` gate**, and the row that used to assert one has
been deleted rather than marked failing. `libc 0.2.191` is a normal dependency by
two routes, by design — see
[ADR-0034](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling). A
gate for a retired invariant is worse than no gate, because somebody eventually
makes it pass.

Four gates fail on the current tree, and none of them is marked
`continue-on-error` or otherwise softened. That is the point: a gate introduced
green and kept green is worth less than one that names a real defect on the day
it lands — and the stale 16/59 ceiling two sections above is the argument's own
best illustration, because a number nobody re-measured outlived its subject by
three commits.

**artm-term is excluded from the test gate** until its test binary stops killing
its controlling session (see [AGENT.md](AGENT.md)). An excluded crate is a
standing defect, not a settled arrangement, and the exclusion carries the
measured facts with it: the crate declares **68** tests at this commit (62 before
Group A's fix added 6); 53 of the original 62 were observed passing, and both
killed runs died under `setsid` with every descriptor redirected away from the
terminal. The recycled-descriptor mechanism behind the kills is now fixed, but
the fix is a **partial and unconfirmed** explanation — neither killed run reported
a panic, and the hook only fired on one. The evidence that would settle it is in
[artm-term's README](crates/artm-term/README.md#does-the-fix-explain-the-kills).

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
present, that their placeholders are filled, and that all 15 manifests agree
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
| 0017 | *free* | — |
| 0018 | The command text never crosses the PTY | [artm-shell](crates/artm-shell/SPEC.md#decision-1--adr-0018-the-command-text-never-crosses-the-pty) |
| 0019 | Framing rides three channels, and reports disagreement rather than averaging it | [artm-shell](crates/artm-shell/SPEC.md) |
| 0020 | The schema describes the harness artm is | [artm-config](crates/artm-config/SPEC.md#adr-0020--the-schema-describes-the-harness-artm-is) |
| 0021 | A credential is a reference, never a value | [artm-config](crates/artm-config/SPEC.md#adr-0021--a-credential-is-a-reference-never-a-value) |
| 0022–0023 | *reserved* for artm-proto | [artm-proto](crates/artm-proto/SPEC.md) |
| 0030 | artm is the harness, not a driver of harnesses | [below](#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses) |
| 0031 | Drop MCP brokering | [below](#adr-0031--drop-mcp-brokering) |
| 0032 | Drop the cache layer | [below](#adr-0032--drop-the-cache-layer) |
| 0033 | tokio's current-thread scheduler with a `LocalSet` | [below](#adr-0033--tokios-current-thread-scheduler-with-a-localset) |
| 0034 | Retire the zero-C invariant and the dependency ceiling | [below](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling) |
| 0035 | Split `artm-agent` into five crates | [below](#adr-0035--split-artm-agent-into-five-crates) |
| 0036 | A harness reports its own state; artm never infers one | [artm-proto](crates/artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one) |
| 0037 | One sidebar tree, and the centre is not a shell | [artm](crates/artm/SPEC.md#adr-0037--one-sidebar-tree-and-the-centre-is-not-a-shell) |
| 0038 | The harness is a process, and its interface is a chat | [artm-agent](crates/artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat) |

The six decisions below were made in commits `3a0867a` and `e4b8176` and lived
only in those commit messages and a `Cargo.toml` comment until this pass.
Numbering starts at **0030**, leaving 0016–0029 for crate-local ADRs, so that a
number is never guessed twice; 0016 and 0018–0021 were taken in that band by the
sandbox, shell and config passes, 0027–0029 were cited from `artm-run`'s source
long before they were written and are now
[in its SPEC](crates/artm-run/SPEC.md#adr-0027--the-floor-is-an-admission-queue-and-fairness-is-round-robin),
and 0017 and 0024–0026 are free.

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
ADR-0011; the runtime does not make it worse, and `catch_unwind` around per-client
and per-pane work still bounds the damage from a single bug.

**Cost.** `tokio` pulls `mio`, `socket2` and `signal-hook-registry`, and the last
of those is what finally pulled `libc` into the graph by a route
[ADR-0015](#decision-record) never considered — see
[ADR-0034](#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling).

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

**Status, measured on 2026-12-11.** Three of the five crates are real.
`artm-shell` carries 133 tests (plus 8 behind its `tokio` feature and 8
`#[ignore]`d real-bash tests), `artm-sandbox` 59 (plus 9 `#[ignore]`d real-bwrap
tests), and `artm-worktree` 51 (7 of them shelling out to real `git`), and each
has a `SPEC.md` and a `README.md` beside it. `artm-provider` and `artm-run` are
still a single `//! placeholder` line each with their dependency sets declared,
so the crate that was supposed to contain the pivot — the turn loop — is the one
that does not exist yet. The split is therefore a claim about structure that
three of the five crates have now earned and two have not, and saying which is
which is the honest version.

**Also from commit `3a0867a`, in support.** `artm-core` gained
`Error::Subprocess { program, status, stderr }`, because artm shells out to `git`
and `bwrap` by design and folding those into `Error::Io` throws away the stderr
that says what broke. `artm-pty`'s `PtySupervisor` gained three methods the shell
harness needs — see the note on
[ADR-0012](#does-adr-0012-still-hold) below.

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

## Open decisions at workspace level

Per-component gaps live in each crate's `SPEC.md`, under *Open decisions*. These
span the workspace:

- **`artm-provider` and `artm-run` do not exist.** Each is a single
  `//! placeholder` line with its dependency set declared, and neither has a
  `SPEC.md` or a `README.md`. That is not a documentation gap so much as the
  centre of the pivot not being built yet: `artm-provider` is the call that
  returns a turn decision, `artm-run` is the loop that joins it to the shell,
  the sandbox and the worktree, and until they exist **nothing has ever
  dispatched a turn outside a test**. `artm-tests` carries a `README.md` and no
  `SPEC.md`, which is a smaller instance of the same convention breach.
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
- **One markdown link is broken**, down from 19. All 18 of the others pointed
  into the deleted `crates/artm-agent/` and are fixed. The survivor is
  `crates/artm-shell/SPEC.md:14`, which links to `../artm-provider/SPEC.md` — a
  file that does not exist because the crate does not exist. It is not a stale
  link so much as the gap in the architecture showing up in the link graph, and
  it turns green the day `artm-provider` is specified.
  `python3 scripts/check-md-links.py` checks 221 relative links across 29 files,
  109 of them anchored.
- **`cargo clippy --workspace --all-targets` is not clean** — 40 warnings under
  the workspace lint set, 20 of them `cast_lossless` in artm-core alone, and none
  in artm-term, artm-config, artm-shell or artm-sandbox. Most of the rest are
  mechanical, but `cast_possible_truncation` fires three times and those are the
  ones the workspace lint set exists for.
- **`cargo fmt --all --check` is not clean** — 766 diff sites across 67 files,
  and no `rustfmt.toml`. See the Formatting row above: most of it is a missing
  config file rather than drift, and fixing it touches every crate at once.
- **`cargo doc` has two unresolved intra-doc links**:
  `crates/artm-worktree/src/lib.rs:6` wants `worktree::Origin` rather than
  `Origin`, and `crates/artm-shell/src/capture.rs:125` cites a `Self::feed` that
  does not exist.
- **artm-term's suite is unverified**, and the fix for the mechanism that killed
  two sessions is unconfirmed. A human must run it once in a throwaway terminal.
  This is the oldest unresolved defect in the project and the only one whose cost
  of being wrong is somebody's session.
- **Three documents outside this pass's scope still assert retired rules.** The
  root `Cargo.toml` lint comment says "artm-term is allowed unsafe for the
  panic-hook tty restore path", which commit `6502acb` undid;
  `crates/artm-pty/SPEC.md` has a *The zero-C rule* section asserting the
  invariant as live and refers to "the two crates that relax `unsafe_code`"; and
  `crates/artm-term/SPEC.md` says the crate relaxes the lint. Each is owned
  elsewhere.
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
