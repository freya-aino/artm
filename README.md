# artm

A terminal multiplexer for driving coding agents. Linux, Rust, no C.

**Current state: libraries complete, binaries empty. You cannot run artm yet.**

What artm is meant to be, and why, is in [SPEC.md](SPEC.md). This file is the
honest status.

## Documentation convention

Every component carries two documents, beside its code:

- **`SPEC.md`** — the to-be state: what the component is for, what must hold of
  it, and the decisions behind it.
- **`README.md`** — the current state: what exists, what the tests pin down, and
  what is missing.

There is no separate specification directory. Architecture decisions live in the
spec of the component they govern; [SPEC.md](SPEC.md) indexes them.

## Status by crate

| Crate | State | Tests |
|---|---|---|
| [artm-core](crates/artm-core/README.md) | Complete | 30 |
| [artm-config](crates/artm-config/README.md) | Complete; most of it has no consumer | 63 |
| [artm-grid](crates/artm-grid/README.md) | Complete | 67 |
| [artm-pty](crates/artm-pty/README.md) | Complete | 23 |
| [artm-proto](crates/artm-proto/README.md) | Complete; spoken by nobody | 52 |
| [artm-session](crates/artm-session/README.md) | Complete | 45 |
| [artm-agent](crates/artm-agent/README.md) | Decisions complete, git/fs I/O stubbed | 110 |
| [artm-term](crates/artm-term/README.md) | Complete, not wired to the protocol | 62 ⚠ |
| [artmd](crates/artmd/README.md) | **`fn main() {}`** | 0 |
| [artm](crates/artm/README.md) | **`fn main() {}`** | 0 |

**390 tests pass** across the eight library crates excluding artm-term.
artm-term declares 62 more; 53 were observed passing before the run was killed,
so its suite is **unverified** — see the warning below.

## The three real gaps

1. **There is no daemon and no client.** Both binaries are `fn main() {}` with
   their full dependency sets declared and unused. This is why so much working
   code has no consumer: `EpollToken`, `Registry`, `FrameReader`, `FrameWriter`,
   `LayoutOp`, `Subscription` and most of `Config` are implemented, tested, and
   waiting. See [artmd/SPEC.md](crates/artmd/SPEC.md) for what to build and
   [artmd/README.md](crates/artmd/README.md) for where to start.
2. **The client has no wire wiring.** artm-term declares `artm-proto` and uses
   nothing from it: no code applies an arriving `GridDelta` or `Snapshot` to a
   compositor.
3. **artm-agent's rails have no I/O behind them.** `GitBackend` and
   `FsCacheBackend` return `Unsupported`. Every decision about *whether* to
   remove a worktree or collect a cache is implemented and tested; nothing
   performs the removal.

Smaller holes are listed in each crate's README. Notably: hooks are parsed,
validated and trust-gated by artm-config and **executed by nothing**; there is
no CI, although `Cargo.toml` claims CI enforces a dependency ceiling and a libc
ban; and there are no `LICENSE` files although the manifest says
`MIT OR Apache-2.0`.

Two of those claims are measurably false today, both recorded in
[SPEC.md](SPEC.md#open-decisions-at-workspace-level):

- **The zero-C invariant is broken.** `libc` is a normal dependency of `artmd`
  via `signal-hook → signal-hook-registry → errno → libc`. `rustix` is clean,
  and `artmd` does not use `signal-hook` yet, so this is cheap to fix now —
  [ADR-0015](SPEC.md#adr-0015--proposed-handle-signals-without-signal-hook)
  proposes dropping it for a `rustix` `signalfd`.
- **The lock has duplicate versions**: `syn` 2.0.119 and 3.0.10,
  `embedded-io` 0.4.0 and 0.6.1.

## Building

```sh
cargo check --workspace --all-targets
cargo build --release
```

Both succeed. The binaries build and do nothing.

## Testing

```sh
# The eight safe crates.
for p in artm-core artm-config artm-grid artm-proto artm-session artm-agent artm artmd; do
  cargo test -p "$p" || echo "FAIL $p"
done

# artm-pty forks real children; keep it off an interactive terminal.
setsid timeout 300 cargo test -p artm-pty >/tmp/artm-pty.log 2>&1 </dev/null
```

> ⚠ **Do not run `cargo test -p artm-term` or `cargo test --workspace` from a
> terminal session you care about.** The artm-term test binary has twice killed
> its controlling session, including under `setsid` with every file descriptor
> redirected away from the terminal. The cause is not output and is not yet
> understood. [AGENT.md](AGENT.md) has the details and the recovery steps.

## Layout

```
Cargo.toml          workspace, pinned dependencies, shared lints
SPEC.md             product-level to-be state and the decision index
README.md           this file: current state
AGENT.md            rules for AI agents working here, terminal-safety first
crates/*/SPEC.md    per-component to-be state
crates/*/README.md  per-component current state
```

## Licence

`MIT OR Apache-2.0` per the manifest. The licence files themselves are not yet
in the tree.
