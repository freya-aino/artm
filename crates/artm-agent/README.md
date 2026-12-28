# artm-agent

One agent, one context, one chat: the harness artm starts and a multiplexer
herds.

**Current state: built, and no turn has ever reached a model.** The chat, the
composer, the loop and the state reporting are implemented and covered; the
live path is assembled from pieces that are each tested elsewhere and has never
been watched working. The rules are in [SPEC.md](SPEC.md), including ADR-0038
and what it cost.

```
$ artm-agent "the doc build is failing on main, have a look"
```

```
~ worktree ~/.local/share/artm/wt/artm/artm-fix-1 on artm/fix-1
~ sandbox: bwrap

» the doc build is failing on main, have a look

· Reproducing the failure first.

$ cargo doc --workspace --no-deps  ✗ exit 101 · 3s
  │ error: unresolved link to `Workbench::shell_size`
  │ … 4 lines elided
  │ error: could not document `artm`

· Two stale intra-doc links, left over from the pane rework. Fixing both.

$ cargo doc --workspace --no-deps  ✓ 12s

? Green. Shall I commit this as "Point the doc links at items a reader can
  reach"?

────────────────────────────────────────────────────────────────────────────

» yes, and push it

auto · opus-5-5 · bwrap · 48k in 3.9k out
```

## What is here

| Module | What it is | Tests |
|---|---|---|
| `chat` | The transcript: entries, elision, wrapping, sanitising, turn rules | 18 |
| `command` | The `/` table, and the parser `/help` is generated from | 8 |
| `composer` | The line you type into, and the only byte arithmetic in the crate | 13 |
| `driver` | The loop: a task owning the run, the provider and the shell, and the gate a mode puts in front of the shell | 12 |
| `facts` | What the interface says about itself, and what it is missing | 4 |
| `mode` | Auto, ask or plan: what `Shift+Tab` cycles | 3 |
| `pane` | What the agent has changed, and what its shell is running | 8 |
| `screen` | The chat, the composer, the pane and a status row, composed with `artm-term` | 109 |
| `select` | Select-to-copy: characters, words and lines | 12 |
| `theme` | The glyphs, the palette, and the rule that stops colour carrying | 9 |
| `report` | Telling a multiplexer what this agent is doing, when there is one | 4 |
| `vendors` | `/vendor add`, `set` and `remove`: the catalogue, edited from the interface | 6 |
| `main.rs` | The terminal and the assembly, and nothing else | — |

**207 tests, all passing** (counted 2026-12-19, one of them in `main.rs`). Nine of them drive whole conversations — prose, a
command, a question, an answer, an end — with `artm_provider::ReplayProvider` on
one side and a stub shell on the other: no pty, no network, no money.

## Inside artm, and outside it

Outside, it is a program in your terminal. Inside, it is a `[[harness]]` the
multiplexer spawns into a pane of its own:

```toml
[[harness]]
name = "artm-agent"
command = ["artm-agent", "--no-worktree"]
report = "native"
worktree = true
```

`--no-worktree` beside `worktree = true` is not a contradiction: somebody has
to make the worktree and they must not both do it. Inside artm the multiplexer
makes it, because it is the thing that knows which repository the project is
and can refuse before anything is spawned, and the harness is started in it.
Run by hand, the harness makes its own, since nobody else will.

**Which model it calls** comes from `provider.toml`'s `[provider]` table, and
three flags beat it for one run without writing anything down:

| Flag | Overrides | Notes |
|---|---|---|
| `--vendor <name>` | `provider.vendor` | an id from artm's catalogue or a `[[provider.vendors]]` entry; an unknown one exits before the terminal is claimed, listing the known ones |
| `--model <id>` | `provider.model` | open: any id the vendor serves |
| `--effort <level>` | `provider.effort` | `low`, `medium`, `high`, `xhigh` or `max` |

The precedence is flag, then configuration, then the built-in default, per key.
A `--vendor` other than the configured one clears the configuration's
`base_url` and `credential`, as `/vendor` does, and a model the file wrote for
the old vendor stops counting as chosen. A flag counts as a choice: with
`--vendor` the vendor list does not open, and with `--vendor`, `--model` and a
key on the machine a `--task` starts at once. A vendor with no key opens on the
key, as it would without the flag.

This agent also runs the **hooks** for the points it owns: `run.pre_start` and
`run.post_finish` inside the run's own sandbox, through the same profile its
bash gets, and `worktree.post_create` on the host when it made the worktree
itself. `${run_id}`, `${worktree}`, `${run_dir}`, `${branch}`, `${session}` and
`${state}` are the vocabulary; `${branch}` is empty when this agent did not
choose one, because the alternative is a hook quietly receiving whatever `HEAD`
happened to be. A `post_finish` hook runs after the terminal is given back, so
a hook that takes its timeout is not holding a raw-mode terminal while it does.

It also writes the conversation down. Before the first turn, `main.rs` creates
`conversation.jsonl` in the run directory and hands it to the `Run`, which
appends every message as the turn happens — the model's reply, the tool
results, what you typed. That is
[ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)'s
writing half, and the agent is the thing that pairs the file with the run.
Nothing resumes from one yet. If the transcript cannot be created, or a later
append fails, the agent says so in the chat once and carries on: what is lost
is the ability to come back after a restart, which is not a reason to refuse a
task somebody just typed.

`report = "native"` means it speaks artm's agent vocabulary itself: it tells the
daemon when it starts working, when it needs a person and when it is done, and
the multiplexer floats a waiting agent to the top of its tree. A harness
somebody else wrote does the same thing with three lines of shell calling `artm
agent waiting` — see [docs/integrations](../../docs/integrations/README.md) —
which is the point: artm's own agent goes through the same door.

## What is specified and not built

**The interface opens after everything that can fail, and it should open
before.** [ADR-0045](../../SPEC.md#adr-0045--artm-agent-opens-before-it-can-fail)
and [SPEC.md](SPEC.md#the-interface) were written on 2026-12-14 and describe an
agent CLI of the kind a user already knows: it opens, says what it is, has its
own `/` commands with `/help` generated from the parser's own table, renders a
*kind* per thing the agent does, and keeps a status row naming the model, the
worktree and the sandbox. What exists instead is a chat that is drawn only once
the configuration, the credential, the provider settings, the worktree and the
sandbox plan have all resolved — so a user with no API key gets a diagnostic in
their shell where every comparable tool would have opened and told them inside
itself. Nothing in that section is implemented: there are no `/` commands, no
completion, no per-kind rendering table, and no status row of the specified
shape. The one rule of it that already holds is the one that stays: no terminal
means no interface, said in the shell.

## What has never run

The live path, end to end: this workspace's rules forbid running a program that
claims a terminal from the session an agent is working in (`AGENT.md`, rule 5),
and the machine it was built on has no API key. What *is* exercised by hand is
every refusal before the terminal is claimed — a missing credential, a directory
that is not a repository, a pipe where a terminal should be — because each of
those is a sentence somebody has to be able to act on.
