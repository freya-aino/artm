# Telling artm what somebody else's harness is doing

artm shows you every agent it knows of, and the one thing it needs from an agent
it did not write is a sentence: **I am working**, **I need a person**, **I am
done**. That sentence is one command:

```sh
artm agent waiting --note "may I apply the patch?"
artm agent working
artm agent done
```

Run it from inside the agent's own pane. It needs no terminal, no attachment and
no session name — only `$ARTM_AGENT`, which the daemon exports into every pane
it spawns, and which names the pane the report is about.

**artm does not guess.** There is no classifier here and there never will be
again: an agent whose harness reports nothing is listed with its state
`unknown`, which is honest, where a sampled screen and a pile of regular
expressions were not. That decision is
[ADR-0036](../../crates/artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one).

**If your shim inferred the state, say so**: `--derived` sends it as a maybe
(`Confidence::Medium`), and artm draws a maybe differently from a certainty —
a different glyph, not a dimmer colour. A wrong confident state is worse than an
honest uncertain one, because you stop reading the signal and then miss the real
one.

## Wiring one up

Most agent CLIs can run a command at a lifecycle point. Point that at
`artm agent`, declare the harness in your configuration with `report = "shim"`,
and you are done:

```toml
# ~/.config/artm/harness.toml
[[harness]]
name = "claude"
command = ["claude"]
report = "shim"
worktree = true
```

`artm agent spawn claude` then starts it in a pane of its own, in a worktree of
its own, in the background — and the tree shows it with whatever state your shim
last reported.

A harness that speaks artm's vocabulary itself sets `report = "native"` and
needs no shim. artm's own `artm-agent` is that case.

You do not need the shim for the agent to *show up*. Running `claude`, `codex`
or `lumo` from a plain shell is noticed by the daemon, which moves it into a row
of its own and gives you a fresh shell (`defaults.detect_agents` lists the
names). What the shim adds is the state: without it the row cannot say whether
the agent is working or waiting on you, and the view steps back to your shell
on any Enter rather than on the agent starting work.

| Harness | Shim |
|---|---|
| Claude Code | [claude/](claude/) |
