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

Measured on 2026-12-11, all counts from a run of `scripts/test.sh`, which is the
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
| [artm-term](crates/artm-term/README.md) | Complete, not wired to the protocol; **suite verified at last** | 68 |
| [artm-tests](crates/artm-tests/README.md) | Cross-crate vocabulary tests | 5 |
| [artm-provider](crates/artm-provider/README.md) | Complete: Anthropic backend, SSE, interpretation, retry rails, cost ledger, replay | 141 (+2 ignored) |
| `artm-run` | **`//! placeholder`** | 0 |
| [artmd](crates/artmd/README.md) | **`fn main() {}`** | 0 |
| [artm](crates/artm/README.md) | **`fn main() {}`** | 0 |

**802 tests pass** across the twelve crates that have any, with 20 more
`#[ignore]`d because they fork a real `bash`, a real `bwrap` or reach the real
Anthropic API. Every number in that table was observed in a run of
`scripts/test.sh` on 2026-12-11; none is a `grep -c '#\[test\]'`.

artm-term's 68 had **never been observed in full** until that day. The bug that
stopped it — an infinite, allocating loop in `Compositor::diff` that got the
whole cgroup OOM-killed, terminal included — is fixed and confirmed, and
`scripts/test.sh` now runs the crate under a hard memory cap instead of refusing
it. The account is in
[artm-term/README.md](crates/artm-term/README.md#does-the-fix-explain-the-kills).

`artm-run` has no `README.md` or `SPEC.md`, which is this project's
documentation convention being broken and is recorded as such in
[SPEC.md](SPEC.md#open-decisions-at-workspace-level). `artm-provider` now carries
both.

## The real gaps

1. **The turn loop does not exist.** `artm-provider` has landed — the request
   body, the SSE state machine, the response interpretation, the retry rails and
   the cost ledger are implemented and tested with no network anywhere — but
   `artm-run`, the loop that joins a decision to the shell, the sandbox and the
   worktree, is still a single `//! placeholder` line with its dependency set
   declared. **No turn has ever been dispatched outside a test.** This is the
   centre of the pivot and the piece that is missing: every other crate is a
   complete, tested component waiting for a caller.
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
4. ~~**artm-term's test suite has never been verified.**~~ **Closed on
   2026-12-11.** It had twice killed the session that ran it. The cause was not a
   terminal bug: `Compositor::diff` looped forever allocating render ops whenever
   a changed cell was followed by four equal ones, and with `systemd-oomd` active
   and no swap the kernel reclaimed the cgroup — which, for a test launched from a
   terminal, is the terminal's own scope. `setsid` never helped because it
   changes the session and not the cgroup. Fixed, confirmed by running both
   versions under a cap, and the suite now passes 68/68. See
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

- **`cargo clippy --workspace --all-targets -- -D warnings`: clean.** It was 40
  warnings, 20 of them `cast_lossless` in artm-core alone.
- **`cargo fmt --all --check`: 230 diff sites**, down from 766 now that
  `rustfmt.toml` exists.
- **`Cargo.lock` has five crates at two versions each**: `base64`,
  `embedded-io`, `getrandom`, `syn`, `windows-sys`. One of them is not fixable
  here — `postcard` depends on both `embedded-io` versions itself.
- **`cargo doc`: clean.** The two unresolved intra-doc links are fixed.
- **Markdown links: all 228 resolve**, anchors included.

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

`scripts/test.sh` runs **artm-term under a hard memory cap** rather than
refusing it: the test binaries are built outside the cap, then each is run inside
a `systemd-run --user --scope` with `MemoryMax` and `MemorySwapMax=0`, falling
back to `ulimit -v` where there is no user systemd manager, and failing the run
outright if neither is available. `MEM_CAP_MB` sets the cap; the default is 2048.
The cap is not there for the bug that is fixed — it is there because this suite
is the one that proved a `timeout` and a redirect do not bound the damage a test
can do. [AGENT.md](AGENT.md) has the history.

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
