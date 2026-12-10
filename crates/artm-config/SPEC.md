# artm-config — specification

**Status: to-be.** Configuration, discovery, layering, the trust gate and the
keymap, normatively. For what exists today, see [README.md](README.md).

## Scope

The typed schema for everything artm can be told to do, how configuration files
are found and merged, who is allowed to set what, and the modal keymap.

## Files and discovery

XDG layout, with an environment override for **every** root — so tests, and
`ARTM_STATE_DIR` users, never touch a real home directory. Paths resolved under
a test root must stay under that root.

Per configuration directory, in this load order:

```
config.toml  keymap.toml  mcp.toml  theme.toml  hooks.toml
harnesses/*.toml
```

Harness files merge under `harness.<id>` keyed by **file stem**, so a file may
omit its table header. They are sorted before merging, so the result is
reproducible.

A workspace overlay lives in `<workspace>/.artm/`. The runtime directory
fallback must never be world-writable `/tmp`.

## Layering

Five layers, in increasing precedence:

```
Defaults  <  System  <  User  <  Project  <  Cli
```

`Defaults` is a real layer, materialised from `Config::default()`, so provenance
can answer "where did this come from?" with `default` instead of a shrug.

**Merging happens on TOML values, not on typed structs.** Two things follow,
both of which the rest of artm depends on:

1. Every leaf remembers **which file and line** set it. `artm config dump
   --origin` is a straight print of that table, and any value a user is
   surprised by can be traced to a line.
2. A lower layer may be **partial** without every schema field becoming an
   `Option`.

### Merge rules (normative)

- Tables merge **deep**.
- Scalars **override**.
- Arrays **replace wholesale**, with `+key` appending and `-key` removing.
- Arrays of tables merge by an **identifying key**: `id`, `name`, `class` or
  `keys`. A new identified entry is appended rather than replacing the array.

A syntax error names the **file and line** and fails the whole load.

## Reload is atomic

`Loader::load` builds an entire new configuration off to the side. On any error
the running configuration is kept **untouched**. This is what makes `SIGHUP`
reload safe: a user editing a config file in a live session cannot half-apply a
broken edit.

`schema_version` must be 1; anything else is refused with a message saying what
this build understands.

## Errors versus warnings

The distinction is deliberate, because a daemon holding hours of agent state
must not refuse to start over a typo in one optional block:

**Fatal** — a syntax error, an unsupported `schema_version`, an invalid action in
a user key binding, an unresolvable keymap.

**Warned, load continues** — an untrusted project config, a stripped exec key, an
invalid MCP server, a cache rule requesting an unsafe share strategy without
`allow_unsafe_share`. Warnings are surfaced to the user, never swallowed.

`#[serde(deny_unknown_fields)]` is on throughout: a typo'd key is an error with
a line number, not a setting that silently does nothing.

Every field has a default, so an empty config file is valid and a layer may set
one key. Durations accept units or bare milliseconds; sizes accept binary and
decimal units. Safety-relevant defaults are **conservative** by requirement, not
by accident.

## The trust gate

A `<workspace>/.artm/` overlay can name commands: harness `command`, hooks, cache
`share` targets. **Cloning a repository must not hand it the ability to run
those.**

Therefore:

1. A project config is **ignored until approved**, and the warning tells the
   user how to approve it (`artm trust`).
2. Approval is bound to the file's **content hash**. Editing an approved config
   revokes it until re-approved — the approval was for what was read, not for
   the path.
3. Trust and execution are **separate grants**. Even a trusted project layer
   cannot set executable keys unless `allow_exec` was granted for that path
   specifically. Without it, those keys are stripped and the user is told which
   ones and how to permit them.

Stripping must remove **every** executable key, and must leave a clean config
byte-identical.

## ADR-0007 — modal, not prefix-bound

**Decision.** artm is modally bound. Insert mode forwards every byte to the
pane. `Ctrl-Space` enters a sticky Normal mode where keys are cheap,
composable and countable.

**Why not a prefix key** (tmux's `C-b x`): an agent session is mostly *reading*,
with bursts of navigation. A prefix taxes every single operation to keep the
keyspace clean. A sticky mode makes a burst of ten navigations ten keystrokes.

**Why `Esc` is deliberately not the mode switch.** vim runs inside panes. An
`Esc`-based mode switch forces a disambiguation timeout on every `Esc`, which
makes vim feel laggy — a cost paid continuously by exactly the users most likely
to run an editor beside an agent.

**Insert mode has no default bindings at all.** Not one. `Esc`, `Ctrl-C`,
`Shift-Tab`, kitty sequences and bracketed paste all reach the agent untouched,
because an agent CLI must feel unproxied. Keys an agent CLI owns are reserved in
insert mode only; outside insert mode they are never conflicts.

Requirements on the keymap itself:

- Keys parse with modifiers in any order; `Ctrl-Space` is its own code.
- Chords are space-separated, with leader substitution.
- A binding that is a **prefix** of another is reported as ambiguous, and both
  must remain reachable. Partial chords are recognised so input waits for more
  rather than firing early.
- Actions are validated against a **namespace list**; an unknown action in a
  user binding fails the load. Every default action must be in a known
  namespace.
- User bindings override defaults, an explicit unbind removes one, and a base
  replace starts from an empty map.
- The default keymap must resolve and be free of unintended ambiguity.

## Harness, MCP and cache schemas

This crate owns the *shape* of those; their semantics are specified by
[artm-agent](../artm-agent/SPEC.md). Validation that belongs here:

- An MCP server spec is validated against its transport (a stdio server needs a
  command; an HTTP server needs a URL) and reports which field is missing.
- Every `deliver` kind must parse.
- Unsafe share strategies are identified as such so the loader can warn.
- Passthrough defaults must protect the keys agent CLIs own.
- Worktree path templates and harness variable sets are documented with the
  consumer, not here.

## Open decisions

- **`hook` is parsed, validated, trust-gated and executed by nothing.** The
  security gate for a feature that does not exist. Either an executor lands (it
  belongs in [artmd](../artmd/SPEC.md)) or the schema should say it is inert.
- `DaemonConfig`, `UiConfig`, `WorktreeConfig`, `CacheConfig`, `NotifyConfig`
  and the resolved `Keymap` have no consumer outside this crate yet.
- `thiserror` and `tracing` are declared dependencies and unused: there is no
  instrumentation in this crate at all, though a config load is exactly the
  thing a user wants a trace of.
