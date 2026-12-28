# artm-run

The agent run: its turn loop, its state machine, and the floor queue.

**Current state: implemented, tested without a network, and now driven by
something.** For most of its life this crate was the keystone nothing stood on —
`artmd` assembled a run and no model was ever called. The turn loop is now
[artm-agent](../artm-agent/README.md)'s, one process per agent, and `turn::drive`
grew its first tests the day that crate needed it. What has still never happened
is a real model call from a real run; see [What has never run](#what-has-never-run).

The design and the three decision records are in [SPEC.md](SPEC.md).

## The loop

```text
TurnPrompt -> provider.turn() -> into_request(budget) -> shell dispatch
           -> push_assistant(reply) -> a tool_result for every tool_use id
           -> repeat
```

`bash` is a command and the run keeps working. `ask_user` suspends it as
`AwaitingInput`, and the shell is simply free — a question never touches the
pty. `finish` ends it as `Finished`, which is **not** terminal: answering a
finished run puts it back to work. A refusal becomes a `TaskState` with a reason
the user can read.

`drive` runs that loop to its next stopping point and returns a `Step` carrying
a `TurnReport`, so a caller can say what the turn did rather than only where the
run got to. That is what a chat window renders.

## The conversation is written down

A `Run` can hold a `RunTranscript`, and then every message it pushes is
appended to `conversation.jsonl` in the run directory as the turn happens —
the model's reply, the batched tool results, a person's answer. `artm-agent`
creates it before the first turn, so a real run leaves its conversation on
disk; a run whose transcript fails a write keeps working, drops the transcript,
and says so once, because the thing lost is recoverability rather than the run
([ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so),
and [SPEC.md](SPEC.md#the-transcript-and-what-a-failed-write-costs) for the
argument). **Reading one back into a live run is not wired up**: see
[What has never run](#what-has-never-run).

## What is here

| Module | What it owns | Tests |
|---|---|---|
| `state` | `Run`: the state machine, the conversation, the transcript it appends to, the tool-result accounting | 22 |
| `hooks` | The executor artm-config says this crate owes | 15 |
| `floor` | `FloorQueue`: turn slots, fairness, the shared provider gate ([ADR-0027](SPEC.md#adr-0027--the-floor-is-an-admission-queue-and-fairness-is-round-robin)) | 14 |
| `settings` | Configuration in, components out; `provider.effort` and the timeout conflict ([ADR-0029](SPEC.md#adr-0029--a-total-request-deadline-becomes-an-inactivity-deadline)) | 14 |
| `limits` | `Limits`: the ceilings artm-provider reports and this crate enforces ([ADR-0028](SPEC.md#adr-0028--a-ceiling-stops-a-run-as-failed-and-names-the-key-to-raise)) | 10 |
| `credential` | `CredentialSource` → `Credential`, without logging a secret | 9 |
| `lifecycle` | Worktree → profile → sandbox → framed shell, and the teardown rails | 7 |
| `turn` | The loop, `TurnReport`, and the `ShellSide` seam that makes it testable | 6 |
| `driver` | `ShellSide` over artm-shell's async driver (feature `tokio`) | — |
| `transcript` | The conversation's **file**: where it lives, append, recovery, and the `run.retain` sweep predicate ([ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)) | 11 |

167 tests pass with no network and no fork (measured 2026-12-26). Seven more are `#[ignore]`d with a
reason — they spawn a process, and nothing in this crate's default run forks.

## What has never run

- **A model call from a real run.** Every decision in the path is implemented
  and tested: the request body, the SSE assembly, the interpretation, the retry
  rails and the ledger are artm-provider's and tested there; the loop around
  them is tested here over `ReplayProvider` and a stub shell. The one request
  this workspace makes on purpose is the free `count_tokens` probe behind
  `artm provider check`, which is the daemon's
  ([artmd/SPEC.md](../artmd/SPEC.md#the-one-thing-that-still-reaches-a-provider)).
- **An end-to-end run over a real pty.** The test this crate owes: the replay
  provider, a scripted bash over `MockSupervisor` and `NullSandbox`, asserting
  the whole state timeline the deleted classifier existed to approximate. The
  seam for it exists (`ShellSide`), and the loop's own tests use a stub shell
  instead. This crate's lib doc claimed that test existed for several passes; it
  did not, and the claim is gone.
- **A recovered run.** The transcript is written and reads back — a run's
  conversation round-trips through the file byte-identically, signed thinking
  blocks included, and `transcript::read` has the rails for a torn tail, a torn
  middle and a version from the future. `artm_run::resume` takes a `Restored`
  back into a live run, behind `artm-agent --resume` and behind a daemon-named
  `ARTM_RUN_DIR` that already holds a transcript (`artm agent restart` on a
  lost run). What is unproven is the whole loop end to end: no test restarts a
  daemon and watches a real agent read its conversation back.
- **The `run.retain` sweep.** `is_sweepable` is the predicate the sweep needs
  and no sweep calls it. The trap it exists for — `Finished` is answerable, so
  reclaiming it would delete the conversation a person was about to continue —
  is a test here rather than an incident there.
- **The floor queue in anger.** `FloorQueue` is complete and tested, and nothing
  calls it: one `artm-agent` process is one run, so the thing that would own a
  floor is a multiplexer-wide scheduler nobody has needed yet. It is kept rather
  than deleted because the cross-run rate-limit argument
  ([ADR-0027](SPEC.md#adr-0027--the-floor-is-an-admission-queue-and-fairness-is-round-robin))
  does not stop being true while nobody is looking, and it is 476 lines that
  decide something.
- **A hook in anger.** The executor is here and it has callers now —
  `artm-agent` for the `run.*` points and `worktree.post_create`, `artmd` for
  `session.post_create` and `daemon.post_start` — but every test of it that
  would fork is `#[ignore]`d, so no user's own hook has run on a real machine.
  `worktree.pre_remove` has one too: `artm worktree rm` fires it between the
  decision and the deletion. This bullet said it had "no caller at all, because
  nothing removes a worktree", and both halves had stopped being true —
  `artm-config`'s `UNREACHED_HOOK_POINTS` is empty, which is the authority on
  the question.

## Rough edges

- **`provider.retry.request_timeout` is named for what it is not.** It is a
  total deadline on paper and an inactivity deadline in behaviour, for the
  reasons in [ADR-0029](SPEC.md#adr-0029--a-total-request-deadline-becomes-an-inactivity-deadline).
  The honest fix is renaming the key in artm-config's schema, which is a schema
  change and therefore not this crate's to make quietly.
- **`shell.turn_deadline` has no home in `artm_shell::ShellConfig`.**
  `AgentShell` bounds a turn only by `async_after`, which *detaches* rather
  than interrupts, so the deadline lands in `TurnPolicy` here and is enforced
  by `DriverShell`. When it fires the ladder starts at `^C` and
  `AgentShell::on_deadline` climbs it no higher than `shell.interrupt_max`,
  which is handed over through `AgentShell::interrupt_up_to`; it used to open
  at the ceiling (by default `SIGKILL`, with no `^C` first) and then ignore it.
  A deadline that fires as the command ends finds the shell back in the
  foreground, and that is read as a finished turn rather than a failed run.
- **`Spent::from_ledger` counts failed turns against `max_turns`.** Right for
  the unreachable-service case and arguably harsh for a run whose single 500 was
  retried successfully. It is one number either way, and the alternative — two
  ceilings, one for attempts and one for turns — is more configuration than the
  problem has earned. The running total is the run's, not the provider's: each
  call adds the difference it made to the provider's ledger, so `/key` or a
  vendor switch building a new provider does not reset it, and it is written to
  `spend.json` in the run directory after every call so a resumed run carries
  its turns, tokens and wall time on rather than starting a fresh budget.

## Testing it

```sh
scripts/test.sh artm-run                 # 105, no network, no fork
scripts/test-in-container.sh artm-run    # the same, in a container
cargo test -p artm-run -- --ignored      # the three that spawn a process
cargo test -p artm-run --features tokio  # plus the async driver
```
