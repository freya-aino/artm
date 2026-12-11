# artm

A terminal multiplexer that **is** the agent harness. It calls a model provider,
receives a structured turn decision, and runs the resulting command in a bash
shell it framed — inside a bubblewrap sandbox, in a git worktree it made. Linux,
Rust.

**Current state: every layer is real, including the turn loop and the client.
The daemon between them is not, so you still cannot run artm.**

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
| [artm-config](crates/artm-config/README.md) | Complete | 95 |
| [artm-grid](crates/artm-grid/README.md) | Complete | 67 |
| [artm-pty](crates/artm-pty/README.md) | Complete | 23 |
| [artm-proto](crates/artm-proto/README.md) | Complete; now spoken by the client | 77 |
| [artm-session](crates/artm-session/README.md) | Complete | 46 |
| [artm-worktree](crates/artm-worktree/README.md) | Complete, including the real `git` backend | 51 |
| [artm-shell](crates/artm-shell/README.md) | Complete, core and async driver both | 141 (+9 ignored) |
| [artm-sandbox](crates/artm-sandbox/README.md) | Decisions and argv complete; no caller | 59 (+9 ignored) |
| [artm-term](crates/artm-term/README.md) | Complete, not wired to the protocol | 69 |
| [artm-tests](crates/artm-tests/README.md) | Cross-crate vocabulary tests | 5 |
| [artm-provider](crates/artm-provider/README.md) | Complete: Anthropic backend, SSE, interpretation, retry, cost, replay | 141 (+2 ignored) |
| `artm-run` | **The turn loop exists**, nine modules; no caller | 84 (+3 ignored) |
| [artm](crates/artm/README.md) | **The client exists**, ten modules, suite green | 172 |
| [artmd](crates/artmd/README.md) | **`fn main() {}`** | 0 |

**1060 tests pass and none fail** across the fourteen crates that have any,
with 23 more `#[ignore]`d because they fork a real `bash`, a real `bwrap` or
reach the real Anthropic API. Every number in that table was observed in a run
of `scripts/test.sh` on 2026-12-11; none is a `grep -c '#\[test\]'`.

The client arrived with eleven failures and three more in its safety suite that
cargo never reached. All fourteen are fixed, and four of them were the code
rather than the test: `Painter::screen` read the compositor's *back* buffer
after `diff` had swapped it, so every single-frame test asserted against the
frame before the one it had just drawn; `InputRouter::feed`'s verbatim fast path
forwarded a buffer that completed a sequence started in an earlier read, sending
a bare `A` where an arrow key was pressed; a count prefix over the cap was
refused and then silently restarted from the digits still arriving, so `99999j`
moved nine panes; and `human_bytes` stopped scaling at ten of a unit, printing
`3072MiB` for 3 GiB and overrunning its own width guarantee at `u64::MAX`.

artm-term's 68 had **never been observed in full** until that day. The bug that
stopped it — an infinite, allocating loop in `Compositor::diff` that got the
whole cgroup OOM-killed, terminal included — is fixed and confirmed, and
`scripts/test.sh` now runs the crate under a hard memory cap instead of refusing
it. The account is in
[artm-term/README.md](crates/artm-term/README.md#does-the-fix-explain-the-kills).

## The real gaps

Three agent worktrees were found holding about 10,000 lines of uncommitted,
compiling, largely tested code — including both halves of what this file used to
call the project's central gap. All of it is now committed and merged, which
changes the shape of what is missing.

1. **There is no daemon.** `artmd` is `fn main() {}` with its full dependency
   set declared and unused, and it is now the *only* thing between artm and
   running. The client speaks `artm-proto` over a unix socket to nothing; the
   turn loop in `artm-run` has no caller. Both ends of the protocol exist and
   neither has a counterpart. See [artmd/SPEC.md](crates/artmd/SPEC.md) for what
   to build and [artmd/README.md](crates/artmd/README.md) for where to start.
2. **No turn has been dispatched outside a test.** `artm-run` joins the
   provider's decision to the shell, the sandbox and the worktree, and its 84
   tests cover that joining, but nothing has ever called it from a process that
   was not a test binary.
3. **The client has never spoken to another process.** Its suite is green, but
   every test of the protocol half runs against `transport::loopback`, an
   in-process peer. What happens on a real `UnixStream` is unknown and no test
   in that crate can find out.
4. **artm-term is still not wired to the wire.** It declares `artm-proto` and
   uses nothing from it: no code in that crate applies an arriving `GridDelta`
   or `Snapshot` to a compositor. The client does its own mirroring in
   `crates/artm/src/mirror.rs`, so this is now a question of which crate owns
   that job rather than a missing capability.
5. **`artm-run` has no `README.md` or `SPEC.md`**, which is this project's
   documentation convention being broken and is recorded as such in
   [SPEC.md](SPEC.md#open-decisions-at-workspace-level).

Smaller holes are in each crate's README, and two of those sections are worth
reading in their own right rather than summarised here:
[artm-shell's *Limitations that are documented rather than asserted away*](crates/artm-shell/README.md#limitations-that-are-documented-rather-than-asserted-away),
which records where artm cannot see what happened — a transient screen state is
lost, `TextSource::Rendered` is specified and never produced, a detached job's
exit status is unknown — and
[artm-sandbox's *Known gaps*](crates/artm-sandbox/README.md#known-gaps), which
records that there is no seccomp filter and no uid mapping. Elsewhere: the hooks
artm-config parses, validates and trust-gates now have an executor in
`artm-run`'s `hooks` module, which resolves argv without a shell, polls its own
timeouts and runs `run.*` hooks inside the run's sandbox — but nothing calls it
yet, for the same reason nothing calls the turn loop;
`JobOutcome::DiedWithRun` is unreachable because nothing tears a run down;
finished jobs are never evicted from `AgentShell::jobs`, a slow leak; and a job
with no `pidfd` is polled through `/proc`, which carries a pid-reuse hazard.

## What is measurably not green

CI exists — `.github/workflows/ci.yml`, six jobs over ten gates — and three of
those gates are red rather than softened. The full table with the
reasoning is in [SPEC.md](SPEC.md#what-ci-must-enforce); the figures, measured
2026-12-11:

- **`cargo clippy --workspace --all-targets -- -D warnings`: clean**, including
  the 12 warnings the recovered client arrived with.
- **`scripts/test.sh`: red**, on the eleven client failures above. Everything
  else passes.
- **`cargo fmt --all --check`: 296 diff sites.** It was 230 before the recovered
  crates landed; they were never formatted.
- **`Cargo.lock` has five crates at two versions each**: `base64`,
  `embedded-io`, `getrandom`, `syn`, `windows-sys`. One of them is not fixable
  here — `postcard` depends on both `embedded-io` versions itself.
- **`cargo doc`: clean.** The merged crates arrived with six warnings, now
  fixed; one was `artm_config::EffortLevel` not being re-exported from its own
  crate root.
- **Markdown links: all resolve**, anchors included.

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
