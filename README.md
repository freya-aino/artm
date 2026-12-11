# artm

**A terminal multiplexer that is the agent harness.**

Most coding agents are a CLI you talk to. artm inverts that: it calls the model
provider itself, gets back a structured decision, and runs the resulting command
in a bash shell it framed — inside a bubblewrap sandbox, in a git worktree it
made — then feeds the result back as the next turn. You attach to a session the
way you attach to tmux, and what you see is the agent's real shell rather than a
transcript of one.

Being the harness rather than wrapping one means artm never has to guess. When
it says a run is waiting on you, the model called `ask_user`. When it says a
command failed, artm read the exit status out of band. There is no
screen-scraping and no heuristic anywhere in the tree.

Linux, Rust, 15 crates, 1,166 tests.

> **Status: it runs, and it has never called a model.** `artmd` serves clients,
> owns PTYs and streams frames; `artm` talks to it; a shell in a pane reaches
> your screen. But this was built on a machine with no API key, so the turn loop
> has been assembled, wired and tested — and never driven in anger. Treat artm
> as a working skeleton with an untested heart, not as a tool to adopt. See
> [what is missing](#what-is-missing).

## Install

Linux, x86-64 or aarch64. Needs `bash` and `git` on `PATH`. `bwrap`
(bubblewrap) is optional, and without it a run's sandbox degrades to no
isolation and says so rather than pretending.

```sh
# A release tarball: two static binaries, no toolchain, no glibc floor.
tar xzf artm-v0.1.0-x86_64-linux-musl.tar.gz
install -Dm755 artm-*/artm artm-*/artmd -t ~/.local/bin

# Or Nix, which also puts bash, git and bwrap where artm looks for them —
# necessary on NixOS, where there is no /usr/bin/git.
nix run github:freya-aino/artm -- ls
nix profile install github:freya-aino/artm

# Or from source, with Rust 1.99 or newer.
cargo install --git https://github.com/freya-aino/artm artm artmd
```

## Use

```sh
# The daemon. It claims no terminal and logs to a file rather than to stderr: a
# log line written onto a composed screen corrupts the compositor's front
# buffer, with nothing downstream able to detect it.
artmd --log-file /tmp/artmd.log &

artm new work                      # a session with a real shell in it
artm ls --mem                      # what exists, and what it costs
artm run "fix the failing test" --label fix
artm dash                          # watch run state as it changes
artm wait --label fix --timeout-ms 60000
artm kill work
artm kill-server                   # also how you upgrade: see below
```

Every verb but `attach` works without a terminal, so all of them are scriptable.
`artm dash` is the cheap one to leave open: it prints the session table and then
one line per state change, and asks for no terminal content at all.

`artm run` needs `ANTHROPIC_API_KEY` in the **daemon's** environment, and fails
with a sentence naming it when it is missing. `artmd --no-runs` serves
everything else and refuses runs up front instead of per run.

`artm attach` is **not implemented**: it connects, claims the terminal and
returns an error. Everything it needs — the mirror, the compositor, the key
router, the three-pane layout — is built and tested; the loop that drives them
off one poll is not written.

## What is built

| Crate | What it owns |
|---|---|
| [artm-core](crates/artm-core/README.md) | Ids, geometry, the task vocabulary, slot maps |
| [artm-config](crates/artm-config/README.md) | Layered configuration, the trust gate, the keymap |
| [artm-grid](crates/artm-grid/README.md) | Terminal emulation, scrollback, grid deltas |
| [artm-pty](crates/artm-pty/README.md) | Forking onto a PTY; child exit as a `pidfd` |
| [artm-proto](crates/artm-proto/README.md) | The wire protocol, framing, negotiation |
| [artm-session](crates/artm-session/README.md) | Sessions, windows, panes, the layout tree |
| [artm-worktree](crates/artm-worktree/README.md) | Worktree lifecycle and the removal rails |
| [artm-shell](crates/artm-shell/README.md) | The framed bash: dispatch, capture, the lease |
| [artm-sandbox](crates/artm-sandbox/README.md) | The bubblewrap profile, its rails and its argv |
| [artm-term](crates/artm-term/README.md) | The local terminal: TTY, compositor, input |
| [artm-provider](crates/artm-provider/README.md) | The model call, SSE, interpretation, cost |
| `artm-run` | The turn loop, the floor queue, the ceilings |
| [artm](crates/artm/README.md) | The client: CLI, protocol, three panes |
| [artmd](crates/artmd/README.md) | The daemon: the loop that uses all of it |
| [artm-tests](crates/artm-tests/README.md) | Cross-crate vocabulary tests |

1,166 tests pass and none fail, with 23 more `#[ignore]`d because they fork a
real `bash`, a real `bwrap`, or reach the real Anthropic API. Nine of `artmd`'s
run **end to end over a real unix socket**, driving the real client against the
real daemon — a handshake, a session, a shell forked onto a PTY, what that shell
printed arriving in the client's mirror as a delta it applied, and an event
stream a watcher folds into run state. Nothing in that path is substituted.

## Why it looks like this

The decisions are indexed in [SPEC.md](SPEC.md#decision-record) and each lives
in the spec of the component it governs. Four explain most of the shape.

**artm is the harness, not a driver of harnesses**
([ADR-0030](SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)).
artm used to drive *other people's* agent CLIs through a PTY and infer their
state from the bytes on screen: twenty-four rules, a priority order, a debounce
window and a flap guard, to answer one question — *is this agent waiting for
me?* Commit `e4b8176` deleted all 3,200 lines of it. The answer is now a field
copied from a tool call, and `Confidence` grades how *directly* a fact was
observed rather than how far to trust a classifier. `Unknown` survives for one
case — a shell whose framing broke — because artm would rather say "I cannot
tell" than assert something false about a run you are relying on.

**Two diff stages, on purpose** ([ADR-0013](SPEC.md#decision-record)). The
daemon sends *grid* deltas over the socket; the client composes three panes and
diffs *that* against its own screen. A pane producing 100 MB/s therefore costs
sixty deltas a second on the socket rather than 100 MB/s.

**The sandbox shares the PID namespace**
([ADR-0016](crates/artm-sandbox/SPEC.md#adr-0016--share-the-pid-namespace-do-not-unshare-it-by-default)).
The one decision that *narrows* isolation, and it was measured rather than
assumed: `--unshare-pid` gives the run's shell `$$ == 2`, after which "the shell
is at a prompt" can never be detected, and a detached job's pgid arrives as a
namespace-local integer a host `kill` would aim at an unrelated process. The
stronger isolation would have cost the harness its ability to tell the truth.

**The zero-C invariant was spent, deliberately**
([ADR-0034](SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)).
`Cargo.toml` used to claim "Linux, Rust, no C". Talking TLS to a model provider
ended that: `libc` arrives by two independent routes, `tokio` and
`reqwest → rustls → ring`. artm's own syscalls still go through `rustix`'s
pure-Rust backend, which is the part of the rule that survives, and
`scripts/check-deps.sh` enforces what replaced the old dependency ceiling.

**A credential is a reference, never a value**
([ADR-0021](crates/artm-config/SPEC.md#adr-0021--a-credential-is-a-reference-never-a-value)).
Configuration names an environment variable, a file or a command; it never holds
a secret, so `artm config dump` is always safe to paste.

## What is missing

1. **No model has ever been called outside a test.** `artmd`'s `launch.rs`
   assembles the real run and orders every pre-fork failure onto the caller's
   thread, so a run that cannot start fails at `artm run` with a sentence. That
   much is confirmed; everything after it is untried.
2. **`artm attach` is not implemented**, as above.
3. **Scrollback has no path to a client.** `Grid::snapshot` is clamped to the
   viewport by design, and the explicit scrollback request that design assumed
   was never added, so the daemon refuses a page-up and names what is missing.
4. **Sessions get no worktree.** `CreateSession` carries `branch` and
   `from_ref`, `artm-worktree` is complete, and nothing joins them: the daemon
   refuses those fields and says to pass the worktree's path as `cwd`.
5. **No hook has ever fired.** `artm-config` parses, validates and trust-gates
   them, `artm-run` has the executor, and the daemon calls neither.
6. **A panic still takes the whole daemon.** `catch_unwind` around per-client
   work is the one requirement in `artmd/SPEC.md` that was read and deliberately
   not done: resuming means resuming on a possibly half-updated `Registry`.

Three more are structural rather than missing capability: a `PaneId` is only
unique within its session (`artmd` resolves panes through the session a client
is attached to, which is also the access check), `artm-term` declares
`artm-proto` and uses nothing from it, and `artm-run` has no `README.md` or
`SPEC.md`, which breaks this project's own documentation convention.

Smaller holes are in each crate's README, and two are worth reading rather than
summarising: [artm-shell's limitations](crates/artm-shell/README.md#limitations-that-are-documented-rather-than-asserted-away),
where artm cannot see what happened, and
[artm-sandbox's known gaps](crates/artm-sandbox/README.md#known-gaps) — no
seccomp filter, no uid mapping.

## Working on it

```sh
./scripts/test.sh                       # all of it
./scripts/test.sh artm-core artm-shell  # or one crate at a time
```

**Use the script.** This code puts terminals into raw mode, forks children with
`pre_exec` and spawns shells; running its tests naively has twice killed the
session that started the run. The script encodes the rules once, in code: per
crate, both streams redirected to a log, stdin detached, timeout-bounded,
`setsid` where a crate forks real children, and `artm-term` under a hard memory
cap, because that suite proved a `timeout` and a redirect do not bound the
damage a test can do. CI runs the same script, so a green local run and a green
CI run mean the same thing. [AGENT.md](AGENT.md) has the history, and is also
the rule set for AI agents working in this tree.

Two suites are `#[ignore]`d and run deliberately:
`crates/artm-shell/tests/real_bash.rs` (via `crates/artm-shell/ci/real-bash.sh`)
and `crates/artm-sandbox/tests/real_bwrap.rs`.

[CI](.github/workflows/ci.yml) is six jobs over ten gates — build, lints with
`-D warnings`, tests, docs, formatting, markdown links, licences, an unsafe
audit, a dependency ceiling and a duplicate-version check — with no third-party
actions beyond checkout and the toolchain, and every gate a `cargo` invocation
or a script in `scripts/` so a contributor can run the identical check locally.
All ten pass. `unsafe` appears in one crate, one file: `artm-pty`. The
duplicate-version gate asks `cargo tree --target` what is actually compiled
rather than grepping `Cargo.lock`, which is the union over every target and
feature; that leaves one real duplicate, `base64` inside reqwest's tree, as a
**self-expiring** exception — the gate fails if the duplicate disappears while
the entry remains, so it cannot outlive its reason.

Releases run on a train with no bot commits: work lands on `main`, a standing
pull request from `main` into `release/next` accumulates it, and merging that
moves `release/next` and tags it with a static musl tarball and a checksum.
[`release.yml`](.github/workflows/release.yml) reads the version out of
`Cargo.toml` and refuses to move a tag that exists, so the version bump is an
ordinary human change in an ordinary pull request. The standing pull request
needs one repository setting the workflow cannot grant itself — *Settings →
Actions → General → Workflow permissions → "Allow GitHub Actions to create and
approve pull requests"* — which is a repository-level veto over the token's own
`pull-requests: write`. Releases stay marked pre-release until
[gap 1](#what-is-missing) closes.

Upgrading needs `artm kill-server`: the running daemon is still the old binary,
and sessions outliving clients is the reason it exists. A client and daemon that
disagree about `PROTO_MAJOR` cannot half-talk to each other — the major version
is part of the socket path, so the client finds no socket rather than
mis-decoding a frame.

## Layout

```
SPEC.md             product-level to-be state and the decision index
AGENT.md            rules for agents working here, terminal safety first
flake.nix           the Nix package and the dev shell
.github/workflows/  ci.yml, and the release train
crates/*/SPEC.md    per-component to-be state
crates/*/README.md  per-component current state
scripts/            the CI gates, each runnable on its own
docs/examples/      committed configuration layers
```

Every component carries both documents beside its code: `SPEC.md` for what must
hold of it, `README.md` for what exists. There is no separate specification
directory.

## Licence

Dual-licensed under either of

- the MIT licence ([LICENSE-MIT](LICENSE-MIT)), or
- the Apache Licence, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)),

at your option.
