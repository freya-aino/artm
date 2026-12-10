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
which issues them directly from Rust. artm links no C library. CI is specified
to enforce a libc ban.

**`unsafe_code = "forbid"`, with two audited exceptions.** The `pre_exec`
closure in [artm-pty](crates/artm-pty/SPEC.md#what-pre_exec-must-do) and the
panic-hook tty restore in
[artm-term](crates/artm-term/SPEC.md#giving-the-terminal-back). Both relax the
lint at crate level and set `undocumented_unsafe_blocks = "deny"`. Nowhere else.

**A dependency ceiling.** The workspace dependency list is kept deliberately
short and every version is pinned and verified. CI is specified to enforce the
ceiling. "It would be one more crate" is an argument against a feature here, and
it is why [ADR-0006](crates/artm-agent/SPEC.md#adr-0006--go-through-the-git-binary)
shells out to `git` rather than adopting a Rust git implementation.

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

ADR-0001 through 0003 and ADR-0008 are cited by no code in the tree. The
numbering implies they were planned; their subjects are not recoverable from
what exists, so they are **unassigned** rather than lost. Do not reuse the
numbers.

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
