# AGENT.md

Instructions for AI coding agents working in this repository.

## The terminal is the thing under test — treat it as hostile

artm is a terminal multiplexer, and it is now also the harness that runs an
agent's commands. Its code puts terminals into raw mode, writes escape
sequences, forks children with `pre_exec`, forks interactive shells onto PTYs,
and launches sandboxed processes. Several of those paths reach the **real**
terminal rather than a test fixture, so running the test suite or a binary
naively will corrupt or kill the agent session that started it.

## `artm-term`'s tests: fixed and confirmed, but still run them capped

**The hard rule that used to be here is lifted.** `cargo test -p artm-term`
killed the controlling agent session twice on 2026-12-10. The cause was found,
fixed and confirmed by experiment on 2026-12-11, and the suite passes
**90/90** as measured by `scripts/test.sh` on 2026-12-12. It declared 68 when
the fix landed, and this document said 68 in three places for longer than that
was true — which matters here more than in a README, because an agent that
trusts the 68 and measures 90 has no way to know which number is wrong. Treat
any count in this file as a measurement with a date, and re-measure rather than
reconcile.

**It was never a terminal bug.** `Compositor::diff` had an infinite loop: it
extended a changed span by walking a cursor forward and then subtracting the
trailing run of matching cells, which lands exactly on the span's start whenever
a changed cell is followed by four or more equal ones — a single edit on an
otherwise blank row. `col` stopped advancing and the loop pushed two
`RenderOp`s per turn, forever, at roughly 370 MB/s.

**Why that killed the terminal, and why `setsid` did not help.** `systemd-oomd`
is active on this machine and there is no swap. A `cargo test` launched from a
terminal joins the terminal emulator's own cgroup scope. `setsid` creates a new
*session*; it does not leave the *cgroup*. So the OOM killer took the scope, and
the scope contained the terminal. That accounts for every symptom on the record:
no panic reported, a log ending cleanly mid-run with no summary, `timeout 300`
never firing, and redirecting all three descriptors making no difference.

Confirmed both ways, each run inside its own `systemd-run --user --scope` with
`MemorySwapMax=0`: the pre-fix binary running the one affected test was
`oom-kill`ed at exit 137 with a 512M peak in 1.4s and printed no summary, while
the fixed binary ran the whole suite single-threaded to 68 passed in 0.01s —
68 being what the crate declared on 2026-12-11, the day of the experiment.

**The `TtyGuard` raw-descriptor bug** described below was real and is fixed, but
it was not the cause. The contradiction that should have redirected the search
was recorded at the time and left unresolved: the hook only ran on a panic, and
neither killed run reported one. The lesson worth keeping is that **a process
can be killed for what it allocates, not only for what it writes** — an audit
that only asks "can this reach a file descriptor?" cannot find this class of bug,
and that audit was done, was correct, and was useless.

### How to run it

Compile outside the cap, then run the binary in a scope that can absorb an OOM:

```sh
cargo test -p artm-term --no-run
systemd-run --user --scope -p MemoryMax=2G -p MemorySwapMax=0 \
  setsid timeout 300 <test-binary> --test-threads=1 >log 2>&1 </dev/null
```

An agent may do this. An agent should **not** run `cargo test -p artm-term` or
`cargo test --workspace` uncapped from a session it cares about, because the
containment, not the fix, is what makes a *future* bug of this class survivable.

**`scripts/test.sh` now does all of this for you** — it builds the crate's test
binaries outside the cap, then runs each one inside a `systemd-run --user
--scope` with `MemoryMax` and `MemorySwapMax=0`, falling back to `ulimit -v`
where there is no user systemd manager. If neither is available it reports the
crate as NOT RUN and fails the run, because a missing cap must not quietly
become no cap. `MEM_CAP_MB` sets the cap; the default is 2048. So the right way
to run this crate is the same as every other crate: `./scripts/test.sh`.

### The `TtyGuard` fix, which stands on its own merits

Not the cause of the kills — but a hook that calls `tcsetattr` on a recycled
descriptor number is a real bug whether or not it ever fired, and a standing rule
comes out of it.

**Fixed** (commits `bee85cf` and `6502acb`). `TtyGuard`'s panic hook used to
store a **raw** `i32` fd in a process-global `SAVED` static and borrow it back
when a panic arrived. A descriptor number is not an identity: once the
registering guard closed it, the kernel handed that number to the next `open`,
and the hook would then write nine escape sequences and call `tcsetattr` on
whatever had inherited it — plausibly, under a plain `cargo test`, the real
terminal. `SAVED` now holds a `Weak<OwnedFd>` whose only strong reference lives
in the guard, so the upgrade inside the hook succeeds **if and only if** the
guard is still alive, and the hook is inert once the guard is dropped. No
descriptor number is named anywhere in the module. Each registration carries a
generation number, so an older guard's `Drop` clears its own entry rather than
disarming a newer guard's restore. `enter_stdin` now takes a `RealTerminal`
witness whose only constructor is `#[cfg(not(test))]`, so this crate's tests
cannot name a value of that type and the call is unreachable from them **at
compile time**; it also verifies the claim, refusing unless stdin is a terminal
*and* the same device as `/dev/tty`. That removed the crate's last `unsafe`
block, and the crate-level `unsafe_code = "allow"` was taken back in the next
commit.

**The rule that survives:** do not reintroduce a path that configures a terminal
nobody handed the code, and do not key anything that outlives a scope on a raw
descriptor number.

## Known hazards in this tree

Ordered by how badly they end.

- **`artm-term`'s test binary.** Its session-killing bug is fixed and the suite
  passes 90/90. `scripts/test.sh` runs it under a hard memory cap; that cap, not
  the fix, is what bounds the next bug of this class. Do not run it uncapped
  from a session you care about.
- **`crates/artm-shell/tests/real_bash.rs` forks an interactive bash onto a real
  PTY.** Its 8 tests are `#[ignore]`d, which is the right default and not a
  suggestion. There is exactly one supported way to run them:
  `crates/artm-shell/ci/real-bash.sh [timeout-seconds]`, which wraps the run in
  `setsid timeout … >log 2>&1 </dev/null` and prints the log afterwards. Do not
  invoke the test binary by hand. The module's own doc comment suggests
  `-- --ignored --nocapture`; the `--nocapture` half is **forbidden** here (rule
  3), and `crates/artm-shell/tests/safety.rs` fails the build if any file in that
  crate suggests it again.
- **`crates/artm-sandbox/tests/real_bwrap.rs` launches real sandboxed
  processes** through `bwrap`. Its 9 tests are `#[ignore]`d. All stdio is captured
  by `SandboxBackend::run`, so nothing attaches to the session's terminal, but
  they still fork: run them as
  `setsid timeout 120 cargo test -p artm-sandbox --test real_bwrap -- --ignored
  >/tmp/artm-bwrap.log 2>&1 </dev/null`.
- **The cgroup tests, and the session they cost.** `artmd`'s
  `a_leaf_is_created_bounded_read_and_removed_on_a_real_kernel` and `artm-pty`'s
  `a_child_joins_the_cgroup_it_was_given_before_it_execs` write into a real
  cgroup v2 tree. They are `#[ignore]`d and run **only** through
  `crates/artmd/ci/cgroup-tests.sh`, which runs them in a container with a
  cgroup namespace of its own.

  This rule was bought on 2026-12-13. An `artmd` built from this tree was
  started from a working session against the real cgroup tree, a harness was
  spawned into a leaf under `…/app.slice` — the slice the terminal emulator's
  own scope is in — and the session died. The daemon's log shows it receiving
  `SIGTERM` as its scope was torn down, which is a symptom and not a diagnosis;
  **the cause was never pinned down**, and that is the point. Three things came
  out of it and all three are in the tree:

  1. `artmd` now creates exactly one directory in a subtree it does not own —
     `artm.<session>` — and every leaf, every `cgroup.kill` and every `rmdir`
     is confined below it by `HostLeaves::owns`.
  2. The tests that touch a real cgroup are `#[ignore]`d with a runner of their
     own.
  3. `scripts/test-in-container.sh` runs the **whole** suite in containers, for
     when the thing you are changing is this class of code.

  Do not run `artmd` itself from a session you care about, whatever
  `--no-cgroups` says.
- **`crates/artm-worktree/tests/git_cli.rs` spawns `git`** and creates and
  removes scratch directories under the temp dir. Harmless to the terminal, but
  it is real I/O against real repositories, so `scripts/test.sh` runs the crate
  under `setsid` alongside `artm-pty`.
- **`artm-pty` forks**, and `linux.rs` spawns `sh` for its WINCH tests.
- **`artm` / `artmd`** own a tty and run until signalled, and both are real
  now. `artmd` does **not** claim a terminal — it is a daemon, it logs to a file
  unless `--log-stderr` says otherwise, and running it is safe. `artm attach`
  **does** claim the terminal; never run it from an agent session. The other
  `artm` verbs are ordinary request-and-reply commands and are safe. `artmd`'s
  own tests start the daemon in-process on a temp runtime directory and never
  touch a tty.
- **`TtyGuard::enter_stdin()` used to call `tcsetattr` on fd 0** and leave the
  session in raw mode. It is now unreachable from that crate's tests at compile
  time (see above), so this is a historical hazard rather than a live one — but
  do not reintroduce a path that configures a terminal nobody handed the code.
- **`TtyGuard` used to write its leave-sequences to `std::io::stdout()`** instead
  of the fd it owns; libtest's capture intercepts the `print!` macros but not a
  direct `stdout().write_all`, so they reached the real terminal. Fixed, and
  covered by `the_leave_sequences_are_written_to_the_owned_fd_not_stdout`. **Do
  not reintroduce a `stdout()` write in any crate that owns a terminal fd.**

## Before every commit: `scripts/check.sh`

**[`scripts/check.sh`](scripts/check.sh) is the pre-commit bar.** It runs the
four fast gates — `cargo fmt --check`, `clippy -D warnings`,
`check-md-links.py`, and `cargo doc` with `-D warnings` — in seconds, runs no
tests, and names every gate that fails rather than the first. All four went red
between 2026-12-18 and 2026-12-20 in commits that were pushed straight to
`main`: CI runs every one of them, but a red run on `main` blocks nothing, so it
reported the damage after it had landed. Run it before `git commit`, and run
`scripts/test.sh` for any change to behaviour.

## Rules for running anything

**These rules are implemented in [`scripts/test.sh`](scripts/test.sh) — call it
instead of re-deriving them.** `scripts/test.sh [crate...]` runs each crate's
tests per-crate, redirected, with stdin detached, timeout-bounded, without
`--nocapture`, under `setsid` where a crate forks real children, and refuses
`artm-term` outright. CI calls the same script, so a green local run and a green
CI run mean the same thing. Reach for a bare `cargo test` only when you are
changing the script itself. The rules below are the reasoning behind it, and
remain normative where the script is silent.

The script runs under `setsid` for both **`artm-pty`** (it forks real children
and spawns `sh` for the WINCH tests) and **`artm-worktree`** (its `git_cli.rs`
shells out to real `git`). It writes a log per crate into `$LOG_DIR` — a fresh
`mktemp -d` unless you set it — and prints the path, so a run that dies leaves
its evidence behind.

**[`scripts/test-in-container.sh`](scripts/test-in-container.sh) runs the same
suite in containers**, one per test binary, memory-capped, with a cgroup
namespace of its own. It builds on the host and runs nothing there. Use it when
what you are changing touches the host — cgroups, ptys, processes — rather than
only deciding something, and read its header before trusting a failure: the
container is root, and it does not run doc tests. Measured 2026-12-13 it
reports the same figure `scripts/test.sh` does, because the workspace's only
doc test is itself `#[ignore]`d.

1. **Always redirect both streams to a file and detach stdin.** Never let the
   project's bytes reach the session's terminal:

   ```sh
   timeout 600 cargo test -p some-crate >/tmp/artm-test.log 2>&1 </dev/null
   ```

   Then read the log with `tail` / `grep`. The log is the output; the terminal
   is not a display surface for this project's processes.

2. **Always use `timeout`.** Anything that owns a pty can block forever waiting
   for input that will never come.

3. **Never pass `-- --nocapture` or `--show-output`** in this repo. Capture is
   the only thing keeping the noisy tests quiet, and it is already leaky.

4. **Run per-crate before running the workspace.** This isolates a breakage to
   one crate instead of losing the whole run. `scripts/test.sh` does this by
   construction; the equivalent by hand is:

   ```sh
   for p in artm-core artm-config artm-grid artm-proto artm-session \
            artm-worktree artm-shell artm-sandbox artm-tests; do
     timeout 300 cargo test -p "$p" >>/tmp/artm-test.log 2>&1 </dev/null \
       || echo "FAIL $p"
   done
   ```

   `artm-pty` and `artm-worktree` are safe this way under `setsid` + redirect.
   `artm-term` goes through the capped invocation above, not this loop.

   The loop above omits five crates that do have tests, and the sentence here
   used to say three of them had none at all. Measured on 2026-12-13 with
   `scripts/test.sh`: `artm` 562, `artmd` 258, `artm-provider` 161, `artm-run`
   105, `artm-agent` 41. Re-measure rather than trust the list.

   `artm-shell` declares 8 further tests behind `--features tokio` which a
   default run does not build; they use a pipe-backed supervisor and fork
   nothing.

5. **Never run `artm attach`, `artmd`, or any binary that takes over a tty in
   the session shell.** If a manual run is genuinely needed, give it its own
   session and its own pty and keep it off the controlling terminal:

   ```sh
   setsid timeout 30 ./target/debug/artmd --foreground >/tmp/artmd.log 2>&1 </dev/null
   ```

   Prefer a unit or integration test over a manual run; prefer `MockSupervisor`
   over a real PTY.

6. **Do not use `ls` in this repository.** The user's shell aliases it to
   `eza --icons --group-directories-first`, which consults git status and walks a
   multi-gigabyte `target/`, and never returns. Use
   `find . -maxdepth 1 -mindepth 1 -printf '%y %p\n'` instead. (`find -type f`
   alone hides empty directories, and several of this project's unfinished parts
   *are* empty directories — use `-type d -empty` when surveying.)

7. **Never `pkill -f <pattern>` where the pattern could appear in your own
   command line.** `pkill -f` matches the agent's own shell process and kills
   the call. Target a PID.

8. **Never run interactive or pager-spawning commands.** Use `git --no-pager`,
   `cargo ... --color never` when parsing, and `| cat` where a pager may appear.

9. **Before running a test you have not read, grep it.** Anything matching
   `stdout()`, `stdin()`, `enter_stdin`, `isatty`, `tcsetattr`, `set_panic_hook`
   or `Command::new` outside a pty fixture gets the full redirect treatment and
   its own isolated run.

10. **Background runs are not an exception.** A backgrounded command still shares
   the terminal; redirect it exactly the same way.

11. **`setsid` is a precaution, not a guarantee.** It did not save the session
   from `artm-term`'s tests. Treat a command that has once killed a session as
   unrunnable until the mechanism is understood, rather than reaching for a
   heavier wrapper.

12. **Use a private `CARGO_TARGET_DIR` when several agents share this
   repository.** A shared target directory has been observed serving another
   branch's test binary as fresh, which inflates a test count and sends you
   chasing errors that are not in your tree. If a figure looks wrong, re-measure
   into a target directory nobody else is writing.

13. **Never allocate from a shared number space by reading the tree.** See the
   section below. Ask for the value, or state in your report which one you took
   so whoever merges can see the collision.

## Working in parallel: files merge, number spaces do not

Nine passes landed on 2026-12-13, each in its own worktree off one base. Every
textual conflict was cheap — git names them and the author resolves them. The
expensive ones were the three where two agents allocated the same value out of a
space neither could see the other reading:

- `Features::RUN_RESTART` and `Features::TABS` both took bit 21, and
  `WORKTREE_CHANGES` took it a third time.
- `PROTO_MINOR` was bumped to 9 by two different branches.

Each of them read the tree, took the next free value, and was correct **locally
and in isolation**. That is the whole difficulty: there is no version of "check
first" that works, because the value is free in the tree you have and taken in
the tree you will be merged into. The rule that comes out of it:

> **A value from a shared number space is assigned centrally, in merge order,
> and never derived from what looks free in the tree you happen to have.**

The spaces this applies to, as of 2026-12-13:

| Space | Where | Why reading the tree does not help |
|---|---|---|
| `Features` bits | `artm-proto/src/msg.rs` | two names for one bit is a silent mis-negotiation, not a build error |
| `PROTO_MAJOR` / `PROTO_MINOR` | `artm-proto/src/msg.rs` | a minor records *which* capability arrived; two branches claiming one number lose that |
| postcard variant order | every `ClientMsg`, `DaemonMsg`, `LayoutOp`, `RunAction` | **appending** is compatible, inserting or reordering silently re-tags every variant after it |
| struct field order in a wire type | `WorktreeSummary`, `SessionSummary`, … | fields are positional and untagged: a new one is decoded by an old peer as the next field |

**What catches a bit collision**, and nothing else did:
`feature_bits_keep_their_values` in
[`crates/artm-proto/tests/golden.rs`](crates/artm-proto/tests/golden.rs) walks
every named bit, asserts that none intersects another, and asserts their union
is `Features::all()`. Pinning each bit's *value* cannot catch this — `bitflags`
happily defines two names for one value and every such assertion still passes,
because each name reads back the value it was given. Only disjointness catches
it. If you add a bit, add it to that walk.

The variant orders and the field orders are pinned by the golden bytes beside
it, so those collisions are build failures too — including `artm-grid`'s
delta types (`GridOp`, `Cell`, `Color`, `Attrs`, `Cursor`, `ModeFlags`), which
ride inside `FrameDelta`. **`PROTO_MINOR` is gated too**, by
`every_minor_names_the_features_it_introduced` in the same file: `minor_history`
is a table of each minor to the `Features` bits it introduced, asserted to have
exactly `PROTO_MINOR` rows in order, disjoint, and covering `Features::all()`.
A bump without a row, a bit without a minor, or two branches claiming one
minor all fail there. The minor itself is still assigned centrally; the table
only makes a collision visible.

**Directories are a shared space too, and this is the one that bites hardest.**
Four agents on 2026-12-14 were each corrupted by a sibling's artifacts, in three
different ways: a `CARGO_TARGET_DIR` under the session scratchpad served another
worktree's `artm-session` rlib, so a test binary failed on a `ClientMsg` variant
that existed in **no** branch of this tree; a target dir on `/tmp` served a stale
`.rmeta` and reported a type as "not found in the root" while per-crate builds
passed; and one agent's `test-in-container.sh` log landed in a file another had
just written, so a figure was read out of a file its writer never wrote. The
rule is therefore wider than rule 12's target directory:

> **Every path a parallel agent writes to is private to it** — the target
> directory, the log directory, and anything in a session scratchpad. A figure
> read out of a shared directory is a figure somebody else may have written.

The practical form: a worktree's own `./target`, a per-agent `LOG_DIR`, and
`mktemp -d` for anything else. **If a result is impossible — a symbol that does
not exist, a test that cannot have run — suspect the directory before the
code.** Three of the four agents reached for the code first, and it cost each of
them a round of debugging that the environment, not the tree, had caused.

**The numbers in documents are the other shared space**, and the answer there is
the opposite one: do not touch them at all. The test-count and module-count
lines live in `README.md`, `SPEC.md`, this file and every crate's README, and
nine branches editing those four lines would have conflicted on every merge. A
parallel pass leaves them stale on purpose and whoever merges measures once, at
the end, with `scripts/test-in-container.sh`.

## If the terminal does break

Recovery, in order:

```sh
stty sane
printf '\033[?1049l\033[?25h\033[?1000l\033[?1002l\033[?1003l\033[?1006l\033[?2004l\033[0m'
```

Then report what command caused it before retrying anything. If the run was
started through `scripts/test.sh`, the per-crate logs in `$LOG_DIR` survive the
session — the script prints the path before it runs anything, precisely so that
a killed run still leaves a record of how far it got.

## Fixing the cause, not just guarding it

A test or guard that writes to the real terminal is a bug in this project, not
an environment quirk. When you hit one, prefer fixing it — write to the owned
fd, inject the output sink, make the dangerous constructor unnameable from tests
— over adding another layer of redirect. The `Weak<OwnedFd>` fix in `artm-term`
and the `RealTerminal` witness are both examples of what that looks like: the
hazard is removed structurally rather than defended against, and
`crates/artm-shell/tests/safety.rs` is an example of the next best thing, a test
that fails the build when the hazard is reintroduced.
