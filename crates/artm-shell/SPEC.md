# artm-shell — specification

**Status: to-be, and mostly built.** The turn harness: one persistent bash per
run, framed so that a turn is a fact rather than an inference. For the honest
current state — what exists, what the tests pin down, and what is missing — see
[README.md](README.md).

## Scope and stance

artm is the harness. It calls a model provider, receives a structured turn
decision, and when that decision is a command it runs the command itself, in the
run's own long-lived shell, and hands back clean text. This crate is that shell
and the state machine over it. It does not choose what to run
([artm-provider](../artm-provider/SPEC.md)), it does not confine what runs
([artm-sandbox](../artm-sandbox/SPEC.md)), and it does not own the event loop
([artmd](../artmd/SPEC.md)).

Five decisions run through everything below. They are stated as decisions
because each of them cost something, and because the cheaper alternative is the
one a later reader will reach for.

---

## Decision 1 — ADR-0018: the command text never crosses the PTY

**Decision.** artm writes the model's command to a file in the run directory and
types one short fixed line — `__artm_turn <seq>` — which `source`s that file.
The command text itself never goes through the terminal.

**Why.** Three independent reasons, any one of which would be sufficient:

1. **A canonical-mode terminal line is capped at 4096 bytes** (`MAX_CANON`).
   Past that the line discipline silently discards the rest. A model's command
   can easily be a long heredoc, and a *silently truncated* command is the worst
   available failure: it runs, it does something, and it is not what was asked
   for.
2. **Quoting a model's command correctly is impossible in general.** Not hard —
   impossible, because the command is arbitrary text whose intended shell
   semantics artm does not know. Any escaping scheme is a guess about where the
   model meant a quote to be literal.
3. **An unclosed quote typed at a prompt wedges the shell forever.** bash drops
   into `PS2` and stays there; every subsequent turn is typed into a continuation
   line and the run is over. This is the single most common way a model destroys
   a persistent shell. As a *sourced file* the same text is merely a syntax error
   with a non-zero exit, and the next turn runs normally.

**Consequences.** The dispatch line is short, fixed, and predictable, so its echo
can be excluded from the turn's text by position rather than by pattern. It
begins with a space, which `HISTCONTROL=ignorespace` keeps out of the history a
human shares with the agent in this shell. The command is written to a temporary
file and renamed, so bash can never source a half-written script. The directory
is writable from inside the sandbox and the names are predictable, so every file
artm creates there — the rc file, the turn script, the spill log — is created
by unlinking whatever is at the name and then `openat(O_CREAT|O_EXCL|O_NOFOLLOW)`
on a directory descriptor, and the rename is a `renameat`: a symlink an agent
planted at `turn.8.txt` is replaced, never written through (review finding C4,
2026-12-26; `tests/planted_symlinks.rs`). And `source`
rather than a subshell is not a detail: `cd`, `export` and venv activation have
to persist across turns, which is the entire premise of a long-lived shell.

**Rejected.** Typing the command, with escaping — fails on all three counts
above. A `bash -c` per turn — loses the persistent shell, which is the product.

---

## Decision 2 — ADR-0019: framing rides three channels, and says so when they
disagree

**Decision.** A turn's boundaries, its status and its text come from three
different places, each doing what it is best at:

| Channel | Carries | Why this one |
|---|---|---|
| Nonce-signed OSC 133 marks, in band | where a turn's output starts and ends | invisible in the rendered pane, and ordered correctly against the output itself |
| A control FIFO, out of band | exit status, cwd, environment fingerprint, job identity | immune to a corrupted terminal, and `$?` read directly rather than scraped |
| A parallel capture of the byte stream | the text the model reads | the grid clips to the pane width and evicts scrollback; a model is not reading a screen |

**Why three.** Each one is wrong on its own. The terminal stream can be made to
say anything: a command may clear the screen, enter the alternate screen, stop
mid-line, or leave the cursor anywhere, and a human attached to the same shell
can interleave output at any moment — so scraping an exit status out of it is
guesswork. The FIFO cannot say *where* in the output stream a boundary fell,
because it is a different file descriptor with its own buffering. And the
rendered grid is a screen: it clips a 300-byte JSON line into three rows with no
soft-wrap flag, and rejoining them is guesswork of a second kind.

A FIFO rather than a unix socket because the integration is restricted to bash
builtins — the sandbox may have no coreutils at all — and bash can
`exec {fd}>path` on a FIFO but cannot connect to an `AF_UNIX` socket.

**What happens when they disagree.** The turn says so. Disagreement is reported,
never averaged:

- Both channels reported an exit status and they differ → the outcome is
  `FramingLost`, carrying whatever text was captured, with the reason naming both
  numbers. An exit status artm is unsure of is worse than one it admits it could
  not read.
- A turn completed with no in-band marks at all → the framing is marked degraded
  and the turn's confidence drops to `Low`.
- The shell returned to a prompt with no end record → `FramingLost`, because the
  turn is over and artm cannot say how.
- A malformed control record → degrade and say why; never invent a status.
- Three consecutive prompts with no artm mark → degrade, naming the likely
  cause, because something in the shell has taken over `PS1` (direnv, starship,
  conda, powerline and oh-my-posh all do). Three rather than one: a single prompt
  can legitimately miss a mark while such a tool is mid-rewrite.

> **Normative.** Degradation is a published event with a reason, not a silent
> change of behaviour. Turns continue to complete at reduced confidence, because
> a run that stops at the first sign of a strange `PS1` is less useful than one
> that keeps going and says it is less sure.

**Consequences.** The rc file is a promise to another program and is therefore
golden-tested, in the same spirit as `artm-proto` pinning its wire bytes: the
parser on the other side is this crate, and drift between them is silent. The
integration installs **last** — after the user's own rc, with `PROMPT_COMMAND`
appended to as an array element and the `DEBUG` trap set at the very end — and
that ordering is load-bearing in both directions.

---

## Decision 3 — the shell is shared with a human, so ownership is a lease

**Decision.** The agent's shell is not private: a pane attaches a human to the
very shell the run has been working in, scrollback and all. Ownership is a
[`Holder`](src/lease.rs) — `Nobody`, `Agent`, `Human` or `Blocked` — and a write
by a non-holder is **refused**, never merged.

**Why.** Being able to look around in the agent's actual shell before answering
its question is the feature. Two writers on one PTY is the hazard it creates:
your keystrokes spliced into the middle of a turn, the turn's output spliced into
the middle of your command, and a session neither of you can reason about
afterwards. A visible error is recoverable; a silently interleaved keystroke is
not.

**What follows from it.**

- Taking the shell while a turn is running is **refused**, with the turn named.
  The caller interrupts first, explicitly, so nobody takes over a running
  command by accident.
- `Blocked` is a distinct state from `Nobody` because the run is not idle — it is
  waiting on you — while the shell genuinely is free, since a question never
  touches the PTY. That is what makes a question cheap and free of any interlock.
- Releasing the shell **tells the agent what moved under it**: the commands run,
  a changed cwd, and whether the exported environment changed. A cwd that moved
  under a run silently breaks its next five turns and no cleverness recovers
  after the fact. The environment is reported as *changed or not*, from a
  fingerprint, rather than as a diff: a count is answerable from one number and a
  diff would cost a blob of environment per prompt.
- A human's commands are framed too, with their text taken from `$BASH_COMMAND`
  rather than parsed off the screen.
- Release clears the prompt with a `^C` before the agent types into it. The cost
  is a visible `^C`; the alternative is dispatching a turn into unknown readline
  state.

---

## Decision 4 — the decision logic is synchronous

**Decision.** Everything that decides anything in this crate is a synchronous
state machine over byte slices, plus the
[`PtySupervisor`](../artm-pty/SPEC.md) seam. No timers, no executor, no I/O of
its own beyond the turn script and the spill log. The async driver is a separate
module behind a feature flag, and it decides nothing.

**Why.** Three things fall out of it that are hard to get any other way:

1. **The transcript suite runs with no runtime at all.** A whole multi-turn
   session — dispatch, output, detach, interrupt, human interlude — replays at
   five different chunk sizes in milliseconds, against a fake shell that answers
   as bash would. Chunk boundaries are where framing actually breaks, and
   exploring them exhaustively is only affordable because there is nothing
   asynchronous to schedule.
2. **The runtime choice stays reversible.** artmd's spec describes a
   single-threaded `epoll` loop; the pivot to a provider-driven harness brought
   tokio in. Both are thin wrappers of the same shape over this core, and the
   core cannot tell which one is driving it.
3. **The core owns no clock.** Every time-dependent entry point takes `now:
   Instant` and every deadline is *computed* (`next_deadline`) rather than slept
   on (`on_deadline`). A test advances time by arithmetic.

> **Normative.** The core must not acquire a timer, a channel or a socket. If
> something needs one, it belongs in the driver.

**The driver.** `features = ["tokio"]` adds `driver`, which reads the PTY and the
control FIFO, writes input with backpressure, and owns the three timers the core
refuses to own: the turn deadlines behind `next_deadline`, a short read-coalescing
window, and the poll interval for a detached job no `pidfd` could be opened for.
It emits only the core's own `ShellEvent`s.

> **Normative.** One wakeup reads at most `DriverConfig::drain_cap` bytes from
> the PTY and then yields to the `LocalSet`; a due deadline is acted on before
> any further read (every other step, so a deadline that stays due cannot shut
> the PTY out in turn); and the PTY is drained before the control FIFO is read,
> because the shell writes a turn's end mark before its end record. Without the
> cap, a command like `yes` kept the PTY readable forever: its deadline never
> fired and every other shell in the daemon stalled with it.

> **Normative.** The shell's own process group is never taken from
> `PtySupervisor::pid`, which under a sandbox is the launcher's. The rc reports
> bash's `$$` and process group as two trailing fields of every `A` record
> (absent fields read as unknown, so an older rc still parses). With host pids
> the reported group is used; otherwise the terminal's foreground group is
> sampled at a prompt record with no turn running. While it is unknown, no
> process group is signalled, and an interrupt rung that would signal the
> shell's own group is skipped rather than taken.

It must not require `Send`. artmd runs tokio's **current-thread** scheduler with
a `LocalSet` because every crate below it owns its state behind `&mut self` with
no locking; the multi-threaded scheduler would force `Send + 'static` on every
task and therefore a mutex around session state, to buy parallelism that
per-pane work does not need. `spawn_local` keeps tasks `!Send` and that
invariant intact, so the driver holds `!Send` state and takes the supervisor as
a per-call `&mut dyn`.

---

## Decision 5 — the threat model: there is no boundary here, and saying so is
the honest design

**Decision.** artm-shell is **not** a security boundary between a command and its
framing, does not pretend to be one, and is not to be hardened as though it
could be.

**Why.** The command *is* the shell. It runs with the shell's own privileges in
the shell's own process; it can read `$__ARTM_NONCE`, redefine `__artm_turn`,
write to the control FIFO directly, forge any mark it likes and lie about any
exit status. No arrangement of marks, nonces or channels changes that, because
every one of them is a value the command can read and a file descriptor the
command inherits. A design that implied otherwise would be worse than this one:
it would invite somebody to rely on it.

**Where the boundary is.** Around *both* — the sandbox
([artm-sandbox](../artm-sandbox/SPEC.md)) confines the shell, the commands it
runs, and the framing, as one unit. That is the only line in this system that is
load-bearing against a hostile command.

**What the nonce is for.** Accidental collision, which is the threat that
actually occurs:

- A command `cat`s a terminal log, or a test fixture, that contains OSC 133
  sequences.
- The user's own shell integration already emits OSC 133 — kitty, starship and
  WezTerm all do — and a bare `133;A` from one of them would otherwise look like
  artm's prompt mark on an ordinary developer's machine.
- A stale mark arrives from a turn artm abandoned, which is what the sequence
  number inside the mark is for.

128 bits of nonce makes all three a non-event. It is also never printed: the
`Debug` impl redacts it, because a nonce in a log ends up in a transcript, and
from there a forged mark stops being an accident and becomes a copy-paste.

**What an unterminated escape costs.** The decoder ends a string the way a
terminal does: an ESC that is not the start of `ESC \` aborts it and begins a
new sequence, and CAN or SUB cancel any sequence in progress. A command that
prints half an OSC therefore loses that OSC and nothing after it, and in
particular not the end mark. If the end mark is lost anyway — the control
channel ends a turn whose output opened and never closed — the turn's text is
reported at `Confidence::Low`, never `Certain`.

---

## Budget and retrieval

A single command can emit megabytes; a turn must cost kilobytes.

- Head and tail are kept, **tail-weighted 3:1**. The head carries the invocation
  and the first compiler error; the tail carries the failure and the summary. The
  middle of a five-megabyte build log is never the interesting part.
- Both a byte cap and a line cap, for the same reason `artm_grid::Limits` carries
  both: rows alone cannot bound memory and bytes alone cannot bound readability.
  Two thousand lines of base64 is not two thousand useful lines.
- Memory is two fixed buffers — a head that stops filling and a tail ring that
  overwrites — so a command producing a hundred megabytes a second costs a
  bounded amount of memory rather than a growing `Vec`.
- **An elision is never silent.** The marker says how many bytes and lines were
  dropped and names the on-disk log, which *is* the retrieval mechanism: the
  agent's only tool is bash, and `grep -n error $ARTM_OUT/turn.7.txt` needs no
  new tool, no protocol addition and nothing for the model to learn. The log is
  mode 0600, because a turn's output can contain anything the command printed,
  including a token it echoed by accident. If the log itself hit its cap, it says
  so, in the file and in the marker.
- Deciding *which lines matter* is explicitly not attempted. It is a judgement
  artm is in no position to make and would be wrong about silently.

## Long-running commands

- `async_after` on a command intent is an **escape hatch** for a command that
  unexpectedly ran long, not the way to run background work. One PTY is one byte
  stream, and once a detached job keeps writing to it its output cannot be told
  apart from the next turn's. Intentional background work is `cmd >log 2>&1 &`,
  which bash already does properly and which the model can poll with plain bash.
- Detaching is `^Z` then `bg`, which reaches only the **foreground process
  group**: the command stops while the shell carries on to emit its end records
  and draw a prompt, so the next turn can be dispatched immediately. `bg` rather
  than `disown`, so `wait %1` keeps working — the model's way to collect a
  detached result is plain bash.
- A stopped job is **never left stopped**: invisible, idle and holding its
  resources is the worst of the three available states.
- A detached job is a real bash job, so `jobs`, `wait -n` and `kill %1` all work
  from inside the agent's own shell. artm tracks them in parallel only to enforce
  ceilings and to notice a completion the model never asks about.
- Every turn carries a **live-jobs preamble**, so a job that never finishes stays
  visible instead of being forgotten after the turn that spawned it. A turn that
  ran alongside a live job reports that its text **may be contaminated**: the
  model can be told its context is polluted, but it cannot be un-polluted.
- Ceilings name the rule that bit them (`agent.shell.detached_max_ms`,
  `agent.shell.max_detached_jobs`), because a kill you cannot argue with is a
  kill you cannot debug.

## Interruption

A ladder — `^C`, `^\`, `SIGTERM`, `SIGKILL` — one rung per `interrupt_step`.

The gentle rungs are **keystrokes**, not signals, and that is the point: the
terminal driver delivers a control byte to the foreground process group only, so
the shell itself is never touched. The harsh rungs signal the foreground group
explicitly, and signalling the **shell's own** group is refused outright: it
would kill the shell and every turn's accumulated state with it. When the ladder
is exhausted and the shell never came back, the turn is lost and the shell is
reported `Broken` — a shell artm cannot account for is not a shell it may keep
dispatching into.

## Blocked on terminal input

The state the product exists to surface, and here it is **observed rather than
guessed**: a command sitting silent past `stdin_grace` with a foreground process
group that is not the shell's own is waiting for input on the terminal. If the
foreground group *is* the shell's, nothing is running, so the silence is a
framing problem rather than a blocked read — and if the supervisor cannot report
the foreground group at all, artm does not claim to know.

## Open decisions

- **`TextSource::Rendered` is specified and never produced.** When a command
  draws with cursor addressing, its byte stream means nothing in order and the
  text should be substituted from the rendered grid. The capture detects the case
  and labels it; the substitution needs a grid, which means a seam into
  `artm-grid` that this crate does not yet have. Until then the label is a
  warning on byte-stream text rather than a promise of screen text.
- **A detached job's exit status is not recoverable.** The job is bash's child,
  not artm's, so a `pidfd` can report *that* it exited and nothing more. The
  status reported is therefore unknown, and `artm_pty::ExitStatus` has no way to
  say "unknown" distinct from "died on a signal". Either that type grows a
  variant or the job preamble stops rendering unknown as a signal death.
- **Where the FIFO is created.** `ShellPlan::prepare` writes the rc file but does
  not create the control FIFO; `ctl::open_fifo` does, and is called by the
  driver. Splitting the two means a caller can forget one. They should probably
  be one call once artmd exists to say what it needs.
- **The human interlude's output field is always empty.** `HumanEntry` has an
  `output` field and caps for it; nothing fills it, because attributing output to
  a human's command needs the same fence the agent's turns get, and a human does
  not type `__artm_turn`.
