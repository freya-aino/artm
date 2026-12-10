# artm — specification

**Status: to-be.** What artm is meant to be, and the rules that hold across all
of it. For what exists today, see [README.md](README.md).

Per-component specifications live **beside the code they describe**, one
`SPEC.md` per crate, each paired with a `README.md` stating that component's
current state. There is no separate specification tree.

## What artm is

A terminal multiplexer built for driving coding agents, rather than a general
multiplexer with agents running inside it.

The difference shows up in what it knows about: a pane is not just a terminal
but possibly an **agent run**, with a state, a harness, a worktree, a set of MCP
servers and an outcome. The single most important thing artm does is notice that
an agent is **waiting for you** and tell you so — `AwaitingInput` is the state
the whole product exists to surface.

Everything else follows from wanting that to be true without lying: honest
state detection, safety rails in front of destructive operations, and a daemon
your agents outlive.

## Architecture

```
artm (client)  ──unix socket──  artmd (daemon)  ──pty──  agent CLI
    │                                │
 artm-term                     artm-session, artm-agent, artm-grid, artm-pty
    │                                │
    └────────── artm-proto ──────────┘
                     │
            artm-core, artm-config
```

Two processes. The daemon owns every pty, runs terminal emulation, holds session
and run state, and serves clients. The client owns the user's terminal and
nothing else. **Sessions survive client exit** — that is the reason for the
split.

| Crate | Role | Spec |
|---|---|---|
| `artm-core` | Shared ids, geometry, errors, slot map, task state | [SPEC](crates/artm-core/SPEC.md) |
| `artm-config` | Schema, layering, provenance, trust gate, keymap | [SPEC](crates/artm-config/SPEC.md) |
| `artm-grid` | Terminal emulation, scrollback, damage, deltas | [SPEC](crates/artm-grid/SPEC.md) |
| `artm-pty` | PTY allocation and child supervision | [SPEC](crates/artm-pty/SPEC.md) |
| `artm-proto` | Wire protocol: messages, framing, codecs, events | [SPEC](crates/artm-proto/SPEC.md) |
| `artm-session` | Session, window, pane model and layout algebra | [SPEC](crates/artm-session/SPEC.md) |
| `artm-agent` | Harnesses, state detection, MCP, worktrees, caches | [SPEC](crates/artm-agent/SPEC.md) |
| `artm-term` | Client terminal: raw mode, input, compositing, ANSI | [SPEC](crates/artm-term/SPEC.md) |
| `artmd` | The daemon binary | [SPEC](crates/artmd/SPEC.md) |
| `artm` | The client binary and CLI | [SPEC](crates/artm/SPEC.md) |

## Cross-cutting rules

These hold everywhere and are not negotiable per crate.

**Zero C.** artm makes Linux syscalls through `rustix`'s `linux_raw` backend,
which issues them directly from Rust, so no artm code needs a C library.

> **Measured, 2026-12-10: the invariant is currently broken.** `libc 0.2.191` is
> in the graph as a *normal* dependency of `artmd`, by way of
> `signal-hook → signal-hook-registry → errno → libc`. `rustix` itself is
> clean. The daemon binary would therefore link C today. See
> [ADR-0015](#adr-0015--proposed-handle-signals-without-signal-hook).

**`unsafe_code = "forbid"`, with two audited exceptions.** The `pre_exec`
closure in [artm-pty](crates/artm-pty/SPEC.md#what-pre_exec-must-do) and the
panic-hook tty restore in
[artm-term](crates/artm-term/SPEC.md#giving-the-terminal-back). Both relax the
lint at crate level and set `undocumented_unsafe_blocks = "deny"`. Nowhere else.

**A dependency ceiling.** The workspace dependency list is kept deliberately
short and every version is pinned and verified against crates.io. "It would be
one more crate" is an argument against a feature here, and it is why
[ADR-0006](crates/artm-agent/SPEC.md#adr-0006--go-through-the-git-binary) shells
out to `git` rather than adopting a Rust git implementation.

The measured baseline, as of 2026-12-10: **16 direct third-party crates**
expanding to **59 third-party packages** in `Cargo.lock`, alongside the 10 artm
packages. Those two numbers are the ceiling; raising either requires an ADR
saying why, not a judgement call in review.

**No async runtime.** The daemon is a single-threaded `epoll` loop; one thread
owns all mutable state, so there is no locking. This is also why the MCP shim is
a plain JSON-RPC relay rather than an SDK client.

**`todo!`, `unimplemented!` and `dbg!` are `deny`.** An unfinished path returns
`Error::Unsupported` with a message naming what is missing. A half-built artm
must fail cleanly, never panic — and must say what it cannot do rather than
pretending.

**Heuristics declare themselves.** Anything inferred carries a `Confidence` and
a reason, and `Unknown` is always available. artm does not assert something
false about an agent you are relying on.

**Destructive operations answer to numbered rules.** Removal and collection
decisions are pure functions of observed state, they report **all** applicable
refusals at once, and each refusal names the rule that produced it. See the
[worktree](crates/artm-agent/SPEC.md#worktree-removal-rails) and
[cache](crates/artm-agent/SPEC.md#collection-rails) rails.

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

There is no CI yet, and `Cargo.toml` already claims there is. These are the
gates it owes:

| Gate | Check | Today |
|---|---|---|
| Dependency ceiling | ≤ 16 direct third-party crates, ≤ 59 third-party lock packages | At the limit |
| libc ban | `cargo tree -i libc` finds nothing in a normal dependency of any artm crate | **Fails** — see ADR-0015 |
| Duplicate versions | No crate appears twice in `Cargo.lock` | **Fails** — `syn` 2.0.119 + 3.0.10, `embedded-io` 0.4.0 + 0.6.1 |
| Unsafe audit | Exactly two crates relax `unsafe_code`, and only `artm-pty/src/spawn.rs` and `artm-term/src/tty.rs` contain `unsafe` | Passes |
| Lints | `cargo clippy --workspace --all-targets` clean under the workspace lint set | 2 warnings in artm-term |
| Docs | `cargo doc --workspace --no-deps` with no unresolved links | Passes |
| Markdown | Every relative link and anchor across the spec set resolves | Passes (39 anchored links) |
| Tests | Per-crate, each redirected and timeout-bounded | artm-term excluded; see below |

The duplicate-version and libc gates would both fail on the current tree. They
are specified as gates anyway: a gate that is introduced green and stays green
is worth less than one that names a real defect on the day it lands.

**artm-term is excluded from the test gate** until its test binary stops killing
its controlling session (see [AGENT.md](AGENT.md)). An excluded crate is a
standing defect, not a settled arrangement, and the exclusion carries the
measured facts with it: 53 of 62 tests observed passing, the run killed under
`setsid` with every descriptor redirected away from the terminal.

## Testing strategy

Four kinds of test, each with a different job:

- **Unit tests in-module**, named as sentences that state the requirement
  (`stale_key_does_not_alias_a_recycled_slot`). A requirement in a spec should be
  findable as a test name, and the specs cite them for that reason.
- **Golden byte tests** for anything whose encoding is a promise to another
  process — currently the wire protocol. These exist to fail when a variant is
  inserted in the middle of an enum.
- **Property tests** where the invariant is universal rather than exemplary: the
  layout tiling in [artm-session](crates/artm-session/SPEC.md#the-tiling-invariant),
  and frame reassembly under arbitrary chunk boundaries.
- **Transcript replay** for anything heuristic. A recorded agent session replayed
  through [`MockSupervisor`](crates/artm-pty/SPEC.md#the-test-seam) is how state
  detection stays reviewable instead of becoming a matter of opinion.

**Cross-crate integration tests belong in their own member crate**
(`crates/artm-tests`, when there is a daemon to test against), not in a
`tests/` directory at the workspace root: the root manifest is virtual, so cargo
never builds such a directory and a test placed there is silently never run.

Anything that forks, spawns, or touches a terminal runs redirected, detached and
timeout-bounded. That is a hard rule for agents and a strong default for people;
[AGENT.md](AGENT.md) is normative for the former.

## Licensing

`MIT OR Apache-2.0`, as the manifest declares. `LICENSE-MIT` and
`LICENSE-APACHE` are owed at the repository root, and the dual licence should be
stated in `README.md` — the manifest promising a licence whose text is absent is
a packaging defect, and `cargo publish` will reject it.

## Decision record

Architecture decisions live in the spec of the component they govern, rather than
in a separate decisions directory. Numbers are kept as they were first cited in
the code.

| ADR | Decision | Where |
|---|---|---|
| 0004 | postcard on the wire, not a self-describing format | [artm-proto](crates/artm-proto/SPEC.md#adr-0004--postcard-not-a-self-describing-format) |
| 0005 | Transport grid deltas, not raw terminal bytes | [artm-grid](crates/artm-grid/SPEC.md#adr-0005--transport-grid-deltas-not-raw-terminal-bytes) |
| 0006 | Go through the `git` binary for worktrees | [artm-agent](crates/artm-agent/SPEC.md#adr-0006--go-through-the-git-binary) |
| 0007 | Modal keybindings, not a prefix key | [artm-config](crates/artm-config/SPEC.md#adr-0007--modal-not-prefix-bound) |
| 0009 | Track what we made; redirect, don't link | [artm-agent](crates/artm-agent/SPEC.md#adr-0009--track-what-we-made-report-the-rest-redirect-dont-link) |

The decisions below were argued in the code and in these specs but carried no
number; they are recorded here in this pass. Numbering resumes at 0010 because
0001–0003 and 0008 are unassigned (see below) and must not be reused.

| ADR | Decision | Where |
|---|---|---|
| 0010 | Two processes: a daemon that outlives its clients | [artmd § Scope](crates/artmd/SPEC.md#scope) |
| 0011 | Single-threaded `epoll`; no async runtime, no locking | [artmd § The event loop](crates/artmd/SPEC.md#the-event-loop) |
| 0012 | Child exit arrives as a `pidfd`, not as `SIGCHLD` | [artm-pty § Exit is an fd](crates/artm-pty/SPEC.md#exit-is-an-fd-not-a-signal) |
| 0013 | Two diff stages: grid delta, then compositor diff | [artm-term § Two diff stages](crates/artm-term/SPEC.md#two-diff-stages-on-purpose) |
| 0014 | Declarative harnesses; the escape hatch is a wrapper script | [artm-agent § Harnesses](crates/artm-agent/SPEC.md#1-harnesses) |

### ADR-0015 — *proposed*: handle signals without `signal-hook`

**Status: open.** This is the one decision in this document that is not yet
made, and it is recorded rather than quietly resolved because it trades one
stated invariant against one dependency.

**Problem.** `signal-hook` pulls `libc` into `artmd`'s normal dependency graph
(`signal-hook → signal-hook-registry → errno → libc`), breaking the
[zero-C invariant](#cross-cutting-rules) that the manifest, this document and
artm-pty's spec all assert. Measured 2026-12-10.

**What the daemon actually needs.** Very little: notice `SIGHUP`, `SIGTERM` and
`SIGINT`, and write to the `eventfd`. There is no `SIGCHLD` handler, by
[ADR-0012](#decision-record), so none of `signal-hook`'s async-signal-safety
machinery is load-bearing here.

**Options.**

1. **Drop `signal-hook`; use `rustix` directly** — a `signalfd` registered with
   `epoll` fits the loop's existing shape exactly and needs no handler at all.
   Keeps the invariant, removes 3 packages, costs a little code.
2. **Keep `signal-hook`; retract the invariant** — then "artm links no C" comes
   out of the manifest, this document and artm-pty's spec, and the libc CI gate
   is never written.

**Recommendation: option 1.** The invariant is advertised in three places and is
part of why `rustix` was chosen over `nix` throughout; spending it on a
convenience the daemon barely uses is the worse trade. `artmd` does not yet use
`signal-hook` at all, so the cost of deciding now is zero.

## Open decisions at workspace level

Per-component gaps live in each crate's `SPEC.md`, under *Open decisions*. These
span the workspace:

- **[ADR-0015](#adr-0015--proposed-handle-signals-without-signal-hook)** —
  `signal-hook` versus the zero-C invariant. Blocking the libc CI gate.
- **Duplicate lock versions.** `syn` 2.0.119 + 3.0.10 and `embedded-io` 0.4.0 +
  0.6.1. Both come from transitive macro and serialisation crates, so resolving
  them means bumping or dropping a direct dependency, not editing the lock.
- **No CI exists**, while `Cargo.toml` claims it enforces two of the gates
  above. Either the workflow lands or the comment stops asserting it.
- **No licence files**, while the manifest declares `MIT OR Apache-2.0`.
- **ADR-0001–0003 and ADR-0008 are cited by no code in the tree.** The numbering
  implies they were planned; their subjects are not recoverable from what
  exists, so they are **unassigned** rather than lost. Do not reuse the numbers.
  If a future decision wants one of those slots, it takes the next free number
  instead.

## Where the original spec files went

The code used to cite a `docs/spec/` tree that was never written. Those subjects
now live with their components:

| Was | Now |
|---|---|
| `10-harness.md` | [artm-agent § Harnesses](crates/artm-agent/SPEC.md#1-harnesses) |
| `12-state-detection.md` | [artm-agent § State detection](crates/artm-agent/SPEC.md#2-state-detection) |
| `13-worktrees.md` | [artm-agent § Worktrees](crates/artm-agent/SPEC.md#4-worktrees) |
| `14-cache.md` | [artm-agent § Caches](crates/artm-agent/SPEC.md#5-caches) |
| `20-wire-protocol.md` | [artm-proto/SPEC.md](crates/artm-proto/SPEC.md) |
| `21-terminal-model.md` | [artm-grid/SPEC.md](crates/artm-grid/SPEC.md) |
| `22-keymap.md` | [artm-config § ADR-0007](crates/artm-config/SPEC.md#adr-0007--modal-not-prefix-bound) |
| `25-config.md` | [artm-config/SPEC.md](crates/artm-config/SPEC.md) |
