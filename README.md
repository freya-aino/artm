# artm

A terminal multiplexer that **is** the agent harness. It calls a model provider,
receives a structured turn decision, and runs the resulting command in a bash
shell it framed — inside a bubblewrap sandbox, in a git worktree it made. Linux,
Rust.

**Current state: the layers are real, the loop that joins them is not. You
cannot run artm yet.**

What artm is meant to be, and why, is in [SPEC.md](SPEC.md). This file is the
honest status.

> **This is a post-pivot tree.** artm used to drive *other people's* coding-agent
> CLIs through a pty and infer their state from the bytes on screen. Commit
> `e4b8176` deleted that — harnesses, the state classifier, MCP brokering and the
> cache layer, about 3,200 lines — and replaced it with artm being the harness
> itself. If you read something here that sounds like the old design, it is a bug
> in this file; the decision records are
> [ADR-0030 through ADR-0035](SPEC.md#decision-record).

## Documentation convention

Every component carries two documents, beside its code:

- **`SPEC.md`** — the to-be state: what the component is for, what must hold of
  it, and the decisions behind it.
- **`README.md`** — the current state: what exists, what the tests pin down, and
  what is missing.

There is no separate specification directory. Architecture decisions live in the
spec of the component they govern; [SPEC.md](SPEC.md) indexes them.

## Status by crate

Measured on 2026-12-11. Test counts are from `scripts/test.sh`, which is the
only safe way to run this project's tests — see [AGENT.md](AGENT.md).

| Crate | State | Tests |
|---|---|---|
| [artm-core](crates/artm-core/README.md) | Complete | 30 |
| [artm-config](crates/artm-config/README.md) | Complete; schema reworked for the harness artm now is | 94 |
| [artm-grid](crates/artm-grid/README.md) | Complete | 67 |
| [artm-pty](crates/artm-pty/README.md) | Complete; gained the pgrp and pidfd seam the shell needs | 23 |
| [artm-proto](crates/artm-proto/README.md) | Complete; spoken by nobody | 52 |
| [artm-session](crates/artm-session/README.md) | Complete | 45 |
| [artm-worktree](crates/artm-worktree/README.md) | Complete, including the real `git` backend | 51 |
| [artm-shell](crates/artm-shell/README.md) | Complete, core and async driver both | 133 (+8 with `tokio`, +8 ignored) |
| [artm-sandbox](crates/artm-sandbox/README.md) | Decisions and argv complete; no caller | 59 (+9 ignored) |
| [artm-term](crates/artm-term/README.md) | Complete, not wired to the protocol | 68 declared ⚠ **unverified** |
| [artm-tests](crates/artm-tests/README.md) | Cross-crate vocabulary tests | 5 |
| `artm-provider` | **`//! placeholder`** | 0 |
| `artm-run` | **`//! placeholder`** | 0 |
| [artmd](crates/artmd/README.md) | **`fn main() {}`** | 0 |
| [artm](crates/artm/README.md) | **`fn main() {}`** | 0 |

**559 tests pass** across the ten crates that have any, with 17 more
`#[ignore]`d because they fork a real `bash` or a real `bwrap`. artm-term's 68
are **excluded and unverified** — see the warning under [Testing](#testing).

Two numbers in that table deserve a note. artm-shell's is **133 by default and
141 with `--features tokio`**: the eight tests covering its async driver are not
built by the default runner, so the honest default figure undercounts it.
artm-term's 68 is a **declared** count — `grep -c '#\[test\]'`, not a test
run. It was 62 before the panic-hook fix added 6, and 53 of those 62 were seen
passing before a run was killed. Nothing has run the suite since, so no number in
that row has ever been observed in full.

`artm-provider` and `artm-run` have no `README.md` or `SPEC.md` either, which is
this project's documentation convention being broken and is recorded as such in
[SPEC.md](SPEC.md#open-decisions-at-workspace-level).

## The real gaps

1. **The turn loop does not exist.** `artm-provider` (the call that returns a
   turn decision) and `artm-run` (the loop that joins it to the shell, the
   sandbox and the worktree) are each a single `//! placeholder` line with their
   dependency sets declared. **No turn has ever been dispatched outside a test.**
   This is the centre of the pivot, and it is the piece that is missing: every
   other crate below is a complete, tested component waiting for a caller.
2. **There is no daemon and no client.** Both binaries are `fn main() {}` with
   their full dependency sets declared and unused. This is why so much working
   code has no consumer: `EpollToken`, `Registry`, `FrameReader`, `FrameWriter`,
   `LayoutOp`, `Subscription`, most of `Config`, and now the whole shell and
   sandbox are implemented, tested, and waiting. See
   [artmd/SPEC.md](crates/artmd/SPEC.md) for what to build and
   [artmd/README.md](crates/artmd/README.md) for where to start.
3. **The client has no wire wiring.** artm-term declares `artm-proto` and uses
   nothing from it: no code applies an arriving `GridDelta` or `Snapshot` to a
   compositor.
4. **artm-term's test suite has never been verified**, and it has twice killed
   the session that ran it. A real bug behind that was found and fixed — the
   panic hook no longer remembers a raw descriptor number — but the fix is a
   **partial and unconfirmed** explanation, because neither killed run reported a
   panic and the hook only fired on one. See
   [artm-term/README.md](crates/artm-term/README.md#does-the-fix-explain-the-kills).

Smaller holes are in each crate's README, and two of those sections are worth
reading in their own right rather than summarised here:
[artm-shell's *Limitations that are documented rather than asserted away*](crates/artm-shell/README.md#limitations-that-are-documented-rather-than-asserted-away),
which records where artm cannot see what happened — a transient screen state is
lost, `TextSource::Rendered` is specified and never produced, a detached job's
exit status is unknown — and
[artm-sandbox's *Known gaps*](crates/artm-sandbox/README.md#known-gaps), which
records that there is no seccomp filter and no uid mapping. Elsewhere: hooks are
parsed, validated and trust-gated by artm-config and **executed by nothing**;
`JobOutcome::DiedWithRun` is unreachable because nothing tears a run down;
finished jobs are never evicted from `AgentShell::jobs`, a slow leak; and a job
with no `pidfd` is polled through `/proc`, which carries a pid-reuse hazard.

## What is measurably not green

CI exists — `.github/workflows/ci.yml`, six jobs over ten gates — and four of
those gates are red on purpose rather than softened. The full table with the
reasoning is in [SPEC.md](SPEC.md#what-ci-must-enforce); the figures, measured
2026-12-11:

- **`cargo clippy --workspace --all-targets -- -D warnings`: 40 warnings**, 20 of
  them `cast_lossless` in artm-core alone. artm-term, artm-config, artm-shell and
  artm-sandbox are clean.
- **`cargo fmt --all --check`: 766 diff sites across 67 files.** There is no
  `rustfmt.toml`, and most of this is that absence rather than drift.
- **`Cargo.lock` has five crates at two versions each**: `base64`,
  `embedded-io`, `getrandom`, `syn`, `windows-sys`. One of them is not fixable
  here — `postcard` depends on both `embedded-io` versions itself.
- **`cargo doc` has two unresolved intra-doc links**, in artm-worktree and
  artm-shell.
- **One markdown link of 221 is broken**, down from 19 before this pass:
  `crates/artm-shell/SPEC.md` links to a specification for `artm-provider`, which
  does not exist because the crate does not. The other eighteen pointed into the
  deleted `crates/artm-agent/` and are fixed.

Two claims this file used to make are gone rather than updated, because their
subjects were retired, not fixed:

- **"Linux, Rust, no C"** was true and is not. `libc 0.2.191` is a normal
  dependency by two independent routes — `tokio → signal-hook-registry → errno`
  and `reqwest → hyper-rustls → rustls → ring → getrandom`. The zero-C invariant
  was **deliberately spent** on being able to talk to a model provider over TLS;
  [ADR-0034](SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)
  argues it and `scripts/check-deps.sh` enforces what replaced it. artm's own
  syscalls still go through `rustix`'s pure-Rust backend, which is the part of
  the rule that survives.
- **"There is no CI, although `Cargo.toml` claims CI enforces a dependency
  ceiling and a libc ban"** — there is CI now, and it deliberately contains no
  libc gate, because the invariant that gate would protect no longer exists.
- **"There are no `LICENSE` files although the manifest says
  `MIT OR Apache-2.0`"** — both texts are in the tree, and
  `scripts/check-licences.sh` checks that every manifest agrees with them.

## Building

```sh
cargo check --workspace --all-targets --locked
cargo build --release
```

Both succeed, with zero warnings. The binaries build and do nothing.

## Testing

```sh
# The only safe way. Per-crate, redirected, stdin detached, timeout-bounded,
# setsid where a crate forks real children, and artm-term refused outright.
./scripts/test.sh

# Or one crate at a time.
./scripts/test.sh artm-core artm-shell
```

`scripts/test.sh` writes a log per crate into `$LOG_DIR` (a fresh temp directory
by default) and prints the path, so a run that dies leaves evidence behind. CI
calls the same script, so a green local run and a green CI run mean the same
thing.

Two suites are `#[ignore]`d because they fork real programs, and are run
deliberately: `crates/artm-shell/tests/real_bash.rs` (8 tests, via
`crates/artm-shell/ci/real-bash.sh`) and
`crates/artm-sandbox/tests/real_bwrap.rs` (9 tests). `artm-shell`'s eight
`tokio`-feature tests also need `--features tokio` to be built at all.

> ⚠ **Do not run `cargo test -p artm-term` or `cargo test --workspace` from a
> terminal session you care about.** The artm-term test binary has twice killed
> its controlling session, including under `setsid` with every file descriptor
> redirected away from the terminal. A real bug behind it has been fixed, but the
> fix is unconfirmed as the cause and the prohibition stands.
> `scripts/test.sh` refuses the crate outright, loudly, rather than skipping it
> quietly. [AGENT.md](AGENT.md) has the details and the recovery steps.

## Layout

```
Cargo.toml          workspace, pinned dependencies, shared lints
SPEC.md             product-level to-be state and the decision index
README.md           this file: current state
AGENT.md            rules for AI agents working here, terminal-safety first
LICENSE-MIT         \ the dual licence the manifest declares
LICENSE-APACHE      /
scripts/            the CI gates, each runnable on its own
docs/examples/      committed configuration layers
.github/workflows/  CI: six jobs, ten gates, no third-party actions
crates/*/SPEC.md    per-component to-be state
crates/*/README.md  per-component current state
```

## Licence

Dual-licensed under either of

- the MIT licence ([LICENSE-MIT](LICENSE-MIT)), or
- the Apache Licence, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)),

at your option.
