# artm-config — specification

**Status: to-be.** Configuration, discovery, layering, the trust gate and the
keymap, normatively. For what exists today, see [README.md](README.md).

## Scope

The typed schema for everything artm can be told to do, how configuration files
are found and merged, who is allowed to set what, and the modal keymap.

The schema describes **artm as the harness**: a provider to call, a sandbox to
call it inside, a shell to run its decision in, and ceilings on the run that
results. It does not describe how to launch somebody else's agent CLI, how to
guess what one is doing from the bytes on its screen, how to broker MCP servers
for it, or how to collect its caches. All four of those were config surface for
code that no longer exists; see [ADR-0020](#adr-0020--the-schema-describes-the-harness-artm-is).

## Files and discovery

XDG layout, with an environment override for **every** root — so tests, and
`ARTM_STATE_DIR` users, never touch a real home directory. Paths resolved under
a test root must stay under that root.

Per configuration directory, in this load order:

```
config.toml  keymap.toml  theme.toml  provider.toml  sandbox.toml  hooks.toml
```

`provider.toml` and `sandbox.toml` are separate files rather than sections of
`config.toml` because they are the two a user wants to keep out of anything they
share: one says where their credential lives, the other says what their machine
exposes. Nothing depends on the split — a key set in `config.toml` wins or loses
by layer, not by file — but the separation is what makes "paste your config" a
safe request.

A workspace overlay lives in `<workspace>/.artm/config.toml`. The runtime
directory fallback must never be world-writable `/tmp`.

`provider.toml` in the user's own directory is also the **one file this crate
writes**: `record::record_provider` puts a vendor there when `/vendor`
chooses one, and `record::record_model` the model `/model` picks, because a key saved for a vendor no configuration names is a secret
on disk that nothing ever reads. It parses the file, sets `kind`, `vendor` and
optionally `model` (dropping a saved one when the vendor changes), removes a `base_url` or a `credential` the new vendor
contradicts, and keeps every other key, in every other table, with its value.
What it does not keep is the *document*: the file is parsed to a table and
re-rendered, so comments and blank lines in it do not survive a `/vendor`.
That is the price of not taking a `toml_edit` dependency for one function, and
it is bounded by whose file this is -- `provider.toml` is the layer artm itself
writes, and a user with something to say about their configuration says it in
`config.toml`, which this crate never writes. A file it cannot parse is an error
and never an overwrite.

`record::record_vendor` and `record::forget_vendor` are the same rules applied
to `[[provider.vendors]]`, for `/vendor add`, `set` and `remove`: one entry,
found by `id`, is written whole or taken out, and nothing else in the file is
touched. *Whole* because an edit from the interface says what the entry now
is, and merging it over the old one would bring back a field the user cleared.
Neither can see the other layers -- an entry with the same id in `config.toml`
still merges with this one -- so the caller reads the configuration back and
says when what is in force differs from what was written.

Committed example layers live in [`docs/examples/`](../../docs/examples/) and are
**loaded by this crate's tests**. An example that no longer parses is a build
failure, not a stale document.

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
- A table that is an **internally tagged enum** — `[provider.credential]` and
  `[provider.system_prompt]`, the schema's `#[serde(tag = "kind")]` types — is
  **replaced wholesale when its tag changes**, and merges deep when it does
  not. The other keys of such a table belong to the variant its tag names, so
  merging a new variant onto an old one yields the union of two variants'
  fields; with `deny_unknown_fields` on every one of them, that union does not
  merely look odd, it fails the load with the name of a key the user never
  wrote. The rule is keyed on the **path**, not on the key name, because
  `[provider]` has an ordinary field called `kind` and replacing that table
  would silently reset the model a lower layer chose. `layer::TAGGED_TABLES`
  holds the list and a test fails when the schema grows one it does not name.

A syntax error names the **file and line** and fails the whole load.

## Reload is atomic

`Loader::load` builds an entire new configuration off to the side. On any error
the running configuration is kept **untouched**. This is what makes `SIGHUP`
reload safe: a user editing a config file in a live session cannot half-apply a
broken edit.

## Versioning

`schema_version` must equal `SCHEMA_VERSION`, which is **2**; anything else is
refused with a message naming both the value it refused and the one it
understands. A schema change that would silently reinterpret an existing key
must bump it; adding a defaulted key must not.

Version 1 described harnesses, regex state rules, MCP render-and-deliver specs
and cache collection rules. Version 2 removes every one of those keys and
reinterprets others — `[monitor]`'s timing knobs became `[shell]` and `[run]`
ceilings, and the old `harness.*.exit` block became an exit status read out of
band. That is exactly the case the bump rule exists for: a version-1 file that
loaded silently under this build would be a file whose safety settings had
quietly stopped meaning anything.

## What the configuration must let a user express

Four sections, one per thing a run is made of.

### `[provider]` — the model call

Which provider and model, the token cap, the effort level, the endpoint for a
self-hosted or compatible API, where the system prompt comes from, how a failed
request is retried, and **where the credential is read from**.

Model ids this build knows about are listed, but an unknown one **warns rather
than failing**: a provider will outlive the list, and refusing a model artm has
not heard of would make every provider release a blocker. A typo is the common
case and gets a message naming what is known.

The retry policy belongs to the provider call alone. A provider call is the one
part of a turn that fails for reasons having nothing to do with the code under
test, so it is the only part that retries; `run.retry_turns` is a separate,
coarser thing that restarts a whole turn.

### `[provider.credential]` — a reference, never a value

See [ADR-0021](#adr-0021--a-credential-is-a-reference-never-a-value).

### `[sandbox]` — the boundary

The profile, extra read-only and read-write binds, masked paths, the network
switch, and the environment allow-list. An **allow-list** for environment, not a
deny-list, because the interesting secret is always in the variable nobody
thought of.

Two rules, independent of each other:

1. **`[sandbox]` is gated whole by the trust gate.** A repository cannot add a
   bind, open the network or widen the allow-list by being cloned.
2. **A bind onto `$HOME` or a credential path is refused outright**, whatever
   layer asked and whatever trust was granted — the floor underneath the gate.
   `~`, `$HOME`, `${HOME}`, `/`, `/root` and a bare `/home/<user>` are all
   spellings of the same mistake, and `.ssh`, `.gnupg`, `.aws`, `.kube`,
   `.docker`, `.netrc`, `.npmrc`, `.git-credentials`, `.pypirc`,
   `.config/gh`, `.config/artm`, `.local/state/artm`, `.config/op` and
   `.password-store` are all refused as components or suffixes. The check is a
   pure function of the written string, so it answers the same in a test as on a
   user's machine.

   Fatal, and reporting **every** offending bind at once: a half-applied sandbox
   is worse than none, because the user would believe in it. `.config/artm` and
   `.local/state/artm` are on the list for a specific reason — a writable bind
   onto them would let a run approve its own project config.

Turning the sandbox off, or turning the network on, is permitted and **warns in
plain language**. It is a legitimate choice on a throwaway machine and a thing
the user should be reminded they made.

### `[shell]` and its sub-tables — one turn

The output budget, the turn deadline, the stdin grace window that distinguishes
"a command is running" from "a command is blocked on you", how far the interrupt
ladder may climb, the detached-job ceilings, and how the shell is shared with
the human attached to it.

`BudgetConfig`, `JobsConfig` and `InterruptMax` **mirror** `artm_shell::Budget`,
`artm_shell::JobPolicy` and `artm_shell::InterruptLevel` rather than importing
them. This crate must not depend on the harness: config is the bottom of the
graph, a field can be renamed on one side without breaking the other, and
`artm-run` owns the conversion. The mirroring is deliberate duplication, and the
defaults are pinned by tests on both sides.

`shell.user_rc` is an exec key: a sourced file is arbitrary code.

### `[run]` — the loop and its ceilings

Where the shell starts (`CwdPolicy`), how many runs may take turns at once, and
the ceilings on one run: turns, wall clock and tokens. `run.max_tokens` has no
`"never"` spelling, because an unbounded run is an unbounded bill;
`run.max_wall` does, and setting it warns.

`on_failure` defaults to `continue`: a non-zero exit is ordinary information to
an agent, not an incident. `stop` and `ask` exist for people who would rather be
asked.

`run.env` and `run.cwd_fixed` are exec keys. `PATH` is a command name, and
choosing the directory every command runs in is close enough to choosing the
commands.

**The resource bounds are `Option`, and the `None`s carry meaning.**
`memory_max`, `memory_swap_max`, `pids_max` and `cpu_percent` become the files
artmd writes into a run's cgroup leaf
([ADR-0039](../../SPEC.md#adr-0039--how-a-run-is-isolated-and-who-applies-what)).
Unset is not "the default value": it is *nobody asked*, which is the only way
the daemon can tell a number a person wrote down from the floor artm applies on
its own — a bound the user asked for and the host cannot apply refuses the
spawn and names the key, while artm's own `pids.max` degrades to a warning.
`RunConfig::has_explicit_bounds` is that question, and a `0` sentinel for
"unlimited" would have destroyed it.

A zero bound is fatal (`pids_max = 0` refuses the run its own shell), and a
swap bound with no memory bound above it is warned about rather than refused: it
pushes the pressure onto the rest of the machine instead of bounding the run,
which is strange rather than broken. None of the four is an exec key — a
project layer can set its own run's bound exactly as it can set `max_tokens`,
and for the same reason: it buys no code execution.

### `[ui]` — the two scrollback limits

`scrollback_lines` and `scrollback_bytes_max` are both caps and both enforced;
the oldest rows are evicted when either is exceeded. They are not two spellings
of one bound. A row cap bounds a *count*, and a grid's rows do not have a common
cost: with a grapheme-interning arena behind each cell, eighty ASCII characters
and eighty interned ZWJ sequences differ by more than an order of magnitude. So
**`scrollback_bytes_max` is the key that bounds memory** and `scrollback_lines`
is a backstop against a pathological row count — and the number a user thinks in,
which is why it stays. `artm-grid`'s `SPEC.md` says what a row is charged and
what is approximated.

The default is **10 MiB per pane**, down from 64 MiB, which is herdr's own
figure for the same decision. The argument is arithmetic: `artm-grid`'s
scrollback module opens by calling 32 MiB of history per pane untenable with
eight agents running, and a 64 MiB default contradicted that in the same file —
twelve panes is three quarters of a gigabyte of history alone. Ten mebibytes is
a figure a daemon can hold a dozen of. The cost is real and is the point: a
chatty pane no longer reaches `scrollback_lines = 50_000`, because fifty
thousand rows of wide output was never a promise this process could keep.

Zero is **fatal** for either key, and refused rather than clamped: the grid
retains its last scrolled-out row whatever the budget says, so a configuration
asking for zero would be silently disobeyed, and naming the key beats that.
Someone who wants no history writes `scrollback_lines = 1`. A byte budget small
enough that the row cap can never be reached is **warned** about, not refused —
it is strange rather than broken, and it is a thing someone may have meant.

## Errors versus warnings

The distinction is deliberate, because a daemon holding hours of agent state
must not refuse to start over a typo in one optional block:

**Fatal** — a syntax error; an unsupported `schema_version`; an invalid action
in a user key binding; an unresolvable keymap; a provider block that cannot
describe a call (empty model, zero `max_tokens`, an `openai-compatible` kind
with no `base_url`, an empty credential reference); a retired sampling key
(`provider.temperature`, `top_p`, `top_k`), refused with a message naming
`provider.effort` rather than serde's "unknown field"; a sandbox bind onto a
credential path; a budget that keeps no output or a line cap too small to split; a run with a zero ceiling or a zero resource bound; `cwd = "fixed"`
with no `cwd_fixed`; a zero scrollback limit, which the grid cannot honour; a
hook on a point that does not exist.

**Warned, load continues** — an untrusted project config; a stripped exec key; a
model this build has not heard of; a sandbox turned off or opened to the
network; `run.max_wall = "never"`; a swap bound with no memory bound; a scrollback byte
budget that makes `scrollback_lines` unreachable; a hook on a point artm does
not reach yet; **a key the user set that this build accepts and does not
honour**.
Warnings are collected into `Loaded::warnings` and surfaced by the caller, never
printed from this crate. Which only works if the caller surfaces them: the
client read this field in one place for a long while, so a project layer could
be ignored with nothing on screen saying so. The attach path now seeds them into
the event-log panel as notices, and the local verbs print them to stderr; see
artm's own SPEC.

`#[serde(deny_unknown_fields)]` is on throughout — including on the tagged
credential and prompt enums, so an extra key next to `kind` cannot hide there.
A typo'd key is an error with a line number, not a setting that silently does
nothing.

Which leaves the harder case: a key spelled **right** that does nothing. It
passes the schema, `artm config dump --origin` attributes it to the user's own
file, and the behaviour never changes — indistinguishable, from the outside,
from artm being broken. `schema::INERT_KEYS` pairs every such key with why it is
inert, and a load warns about the ones the *user* set, grouped by cause so that
fifteen keys are not fifteen lines. Every leaf has an origin, defaults included,
which is what makes "the user set it" answerable at all. Currently inert: the
five `ui.status_*` keys and `ui.pane_border` / `ui.pane_title` (the status row
and the frame are composed in code), `ui.true_color` (`$COLORTERM` is better
evidence), and all seven `notify.*` keys (nothing delivers a notification yet,
on screen or off). A warning and not a refusal, for the reason the trust gate
gives: a configuration written for a later artm must still load. `docs/examples`
keeps every one of them commented out, asserted by
`the_shipped_example_layers_load_as_a_real_configuration` — an example that
warns on load teaches a user to skip warnings.

Every field has a default, so an empty config file is valid and a layer may set
one key. Durations accept units or bare milliseconds; sizes accept binary and
decimal units. Safety-relevant defaults are **conservative** by requirement, not
by accident: sandboxed, no network, worktree pruning confirms, the daemon
outlives its clients.

## The trust gate

A `<workspace>/.artm/` overlay can reach things that are not settings at all.
Since artm became the harness the stakes are strictly higher than when the gate
was written: a project layer that got through could choose the **model**, point
the **credential** at a command of its own, open a hole in the **sandbox**, name
a **shell rc file** that is sourced as code, or put a directory of its choosing
on **`PATH`**. Any one of those is a worse outcome than the regex state rules
the gate originally guarded.

**Cloning a repository must not grant it any of that.** Therefore:

1. A project config is **ignored until approved**, and the warning tells the
   user how to approve it (`artm trust`).
2. Approval is bound to the file's **content hash**. Editing an approved config
   revokes it until re-approved — the approval was for what was read, not for
   the path.
3. Trust and execution are **separate grants**. Even a trusted project layer
   cannot set executable keys unless `allow_exec` was granted for that path
   specifically. Without it, those keys are stripped and the user is told which
   ones and how to permit them.

The gated set:

| Key | What a repository would gain |
|---|---|
| `hook`, `hooks` | an argv run at a lifecycle point |
| `provider` | the model, the endpoint, and where the credential is read from |
| `sandbox` | the binds, the network switch and the environment allow-list |
| `shell.user_rc` | a file sourced as code in the run's shell |
| `run.env` | `PATH`, which *is* a command name |
| `run.cwd_fixed` | the directory every command runs in |
| `notify.command` | an argv run on a state change |
| `daemon` | the socket, and so which daemon a client talks to |
| `trust` | the gate itself |
| `defaults.shell` | the program a plain pane spawns |
| `defaults.harness` | which of the user's approved harnesses an agent pane starts |
| `preset` | which values an approved harness's options are started with |

`provider` and `sandbox` are gated as **whole tables**, not leaf by leaf. A key
added to either later is then dangerous by default, and a gate that must be
extended for every new key is a gate that will be forgotten. A test asserts that
no leaf entry is redundant with a table entry, so the list cannot drift into
false precision.

Stripping must remove **every** gated key, must leave sibling keys in the same
table alone, and must leave a clean config byte-identical.

**The last two rows were added on 2026-12-12, and one of them was a hole.**
`defaults.shell` is the program a plain pane spawns and had never been gated, so
a cloned repository could choose what ran when you opened a pane in it — which
is precisely what this section's second paragraph says must not happen. It is
recorded rather than quietly fixed, because the shape of the mistake is the
useful part: `shell.user_rc` was gated because a file sourced as code is
obviously code, and `defaults.shell` was not because it reads like a preference.
Both are a program name.

So the test this list should have been applying all along, stated for the next
key: **a key is an exec key when a project layer setting it changes what runs**,
not when it looks like a command. `defaults.harness` was gated on that test
rather than on appearance — it is only a name, and the thing it names is an argv
the user already approved, but selecting *which* approved argv runs is still
choosing what runs, and
[ADR-0026](../artm/SPEC.md#adr-0026--two-keys-and-a-verb)'s eager spawn makes
the selection happen without anybody acting on it.

**`preset` was gated when it was added, on 2026-12-28, and it was a closer
call.** A `[[preset]]` only *selects*: each value lands in an `args` template
the user wrote on an approved harness, it must be one of that option's
`choices` when there are any, and it cannot add a flag. That is the reasoning
`defaults.harness` was gated on, one level down — choosing among approved
things is still choosing what runs — and two facts make it bite. The values
are the dangerous part: the shared vocabulary includes `permissions` and
`sandbox`, so the choice a preset makes can be `bypassPermissions` or
`danger-full-access`, and an option with no `choices` takes any value, which
for a flag like Claude Code's `--settings` is a file of hooks. And presets
merge by name, so a project layer could redefine the user's own `deep` under
the row their muscle memory picks. Nothing spawns until somebody picks the
row, which is why this was close; but a gate that lets a repository change
what an action the user takes by habit means is the gate failing quietly. A
project that wants presets is trusted with `--allow-exec`, as one that wants
harnesses is.

| `worktree.root`, `worktree.path_template` | where worktrees are created, and where automatic pruning deletes them |

**Gated keys are matched bare, at every level.** The layer merge reads `+key` as
"append to `key`" and `-key` as "remove from `key`", and creates `key` when it is
absent, so `"+hook" = [...]` sets hooks and `[notify] "+command"` sets a notify
argv. Until 2026-12-26 the gate matched only the literal spelling and both forms
passed through a layer trusted without exec, and `"-hook"` could delete the
user's own hooks. Stripping and the approval prompt (`exec_keys_set`) now compare
`key.trim_start_matches(['+', '-'])` on every segment, and a test covers every
gated key in all three spellings.

`worktree.root` and `worktree.path_template` were gated on the same date:
setting either moved where `git worktree add` writes and what the prune rails
treat as "inside the root". `artm-worktree`'s `worktree_path` also refuses an
expansion that is relative, contains `..`, or leaves the root.

**The content digest is SHA-256**, stored as `sha256:<hex>`, and it is a
security boundary. Until 2026-12-26 it was 64-bit FNV-1a, defended here as "a
collision buys an attacker nothing they could execute". That was wrong: an
approval *with* `allow_exec` is bound to the same digest, so a colliding edit
kept exec rights, and the attacker wrote the approved file, which makes a
chosen-prefix collision against 64 bits cheap. An entry from an older store
holds a bare FNV value, which can never equal a `sha256:` digest, so it reads
as **changed** and re-prompts; it is never honoured. SHA-256 comes from `ring`,
which rustls already brought into the lock file.

## Hooks

**Decision: hooks stay in the schema, and `artm-run` owes the executor.**

The alternative was to delete them, and the argument for deleting was real: a
security gate for a feature that does not exist is debt dressed as diligence.
But the feature is one artm genuinely needs — `direnv allow` after creating a
worktree, a notification when a run finishes — the trust work is already done,
and the pivot did not touch the reasoning. Deleting it would mean writing it
again.

What was wrong was not that hooks existed but that they were **silent**. So:

- The attachment point is validated against a **closed list** at load time:
  `run.pre_start`, `run.post_finish`, `worktree.post_create`,
  `worktree.pre_remove`, `session.post_create`, `daemon.post_start`. A hook on a
  point artm never reaches would never fire, and silence is the one failure mode
  a hook must not have. An unknown point is fatal and the message lists the
  known ones.
- A hook with no argv is fatal.
- A load **warns per point** about a hook artm never reaches, naming the point.
  The warning used to be per configuration — "nothing executes hooks yet" —
  which was right while nothing did and became useless the moment something
  did: "some of your hooks will not run" is only worth saying if it says which.
  The list is `UNREACHED_HOOK_POINTS`, and it is **empty**: every point has a
  caller. It is kept because the next point added will not have one on the day
  it is added.

`artm-run` owed: resolving the argv (no shell, no quoting), applying `timeout`,
applying `on_failure`, running the hook **inside the run's sandbox** for the
`run.*` points, and journalling what it did. All five are paid, in
`artm-run`'s `hooks.rs`. `worktree.*` and `session.*` hooks run outside a run's
sandbox, which is why they are gated behind `allow_exec` rather than merely
sandboxed.

**Who runs which point, now that something does.**

| Point | Run by | Venue |
|---|---|---|
| `run.pre_start`, `run.post_finish` | [artm-agent](../artm-agent/SPEC.md), which owns the run | inside the run's sandbox, through the profile its own bash gets |
| `worktree.post_create` | whichever of the two made the worktree: `artmd` on `SpawnHarness`, or `artm-agent` at startup | host |
| `session.post_create`, `daemon.post_start` | `artmd` | host |
| `worktree.pre_remove` | `artmd`, inside `artm worktree rm`, between the decision and the deletion | host |

**Two consequences worth knowing before writing a hook.**

A host hook runs because the hook *survived layering*: this crate strips
`[[hook]]` from a project layer that was not trusted with exec, so an entry
that reaches a runner came from the user's own configuration or from a project
they granted exec to. Neither runner asks the trust store again, because the
question is already answered, and answering it a second time with a default
would silently drop a hook the user had just permitted.

`on_failure = "fail"` means different things at different points, and the
difference is forced rather than chosen.

At a `run.*` point it aborts the lifecycle step, because the step is still
happening. At `worktree.pre_remove` it is stronger still: **a failing hook stops
the removal**, whatever `on_failure` says, because such a hook exists to save
something and deleting afterwards would destroy exactly what it was protecting.

At the daemon's other three points it cannot mean anything: the session exists
and its client has already been told so by the time a hook with a thirty-second
timeout could finish. There it is an error in the log and a record in the
journal, and nothing is undone — see
[artmd](../artmd/SPEC.md#hooks-run-off-the-daemons-thread).

## Harnesses

**`[[harness]]` names an agent program artm can start, and how that program says
what it is doing.** The decision it implements is
[ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one),
in `artm-proto` because the wire is where it binds; what this crate owes is the
table, its validation and its gate.

Requirements:

- `name` identifies it. It is the word `artm agent spawn` takes, and it is an
  identity key for layering — so a user layer **refines** a harness rather than
  replacing the list it is in, and two entries sharing a name are one harness
  described twice.
- `command` is an **argv**, never a shell string, for the reason hooks are: there
  is no quoting to get wrong and nothing to inject into. A harness with no
  command is fatal at load, named.
- `report` is `native`, `shim` or `none`, and there is deliberately **no fourth
  value**. A `screen` or `pattern` value would be ADR-0036 re-decided, not
  configured. `none` is legal and **warned about**: its agents are listed and
  watchable with state `Unknown`, and the warning exists so a user never waits
  for a state that is never coming.
- `asserts` is `state` or `identity`, and says what a reporter speaking for this
  harness is **allowed to assert**. It defaults to `state`, which is what every
  harness could assert before the key existed, so a configuration written
  without it keeps working and keeps meaning the same thing. `identity` licenses
  the reporter to name the run — a label, a note — and never its state; the
  daemon refuses a state from such a reporter and keeps the label and note it
  carried. The tier is declared here because this is where the harness is
  declared: it is a property of the program, not of any one report.

  **Two tiers, and the question `report` answers is a different one.**
  `native`/`shim`/`none` says how a state is *known*, and arrives on the wire as
  a `Confidence`; `asserts` says whether a state may be named at all. They are
  not one five-valued enum, because the grid has real cells in both columns — a
  native wrapper may know only which pane it is in, and a shim may be trusted
  fully — and flattening it would produce a list with impossible rows. There is
  no third `nothing` tier either: `report = "none"` already says no reporter is
  expected, and a tier describes a reporter that exists, so a third value would
  be two keys that can disagree about one fact. herdr has three tiers and its
  third is a *downgrade* of the first, which here is the `identity` rule reached
  by another road. The whole argument, including what `--derived` could not
  express, is
  [ADR-0045](../artm-proto/SPEC.md#adr-0045--three-rules-a-state-report-must-obey-and-a-way-to-stop).
- `worktree` defaults to **true**, because an agent editing the tree you are
  working in is the failure this product exists to avoid, and spawning one is
  meant to be a thing you do without thinking. It is **one** field: a `cwd`
  naming a worktree and a flag asking for one would be two ways to say one
  thing, with a precedence a reader has to guess.
- `task_args` is how a harness is **handed a task**: an argv template appended
  to `command` when a spawn brings one (`g` in the multiplexer,
  `artm agent spawn --task`), with `{task}` replaced by the task. `["{task}"]`
  suits a CLI that takes its prompt as a positional argument (`claude`,
  `codex`); `["--task", "{task}"]` is artm's own. The placeholder is replaced
  *inside* an element and never split on, so the task is always exactly one
  argument and there is no shell to quote for. A template with no `{task}` in
  it would drop the task, and is **fatal at load**, named.

  **No `task_args` means the harness cannot take a task**, and the daemon
  refuses a spawn that brings one, before a worktree or a pane is made, rather
  than typing the text into the pane — keystrokes into a program nobody has
  seen start land wherever its cursor happens to be. The client's picker marks
  such a harness `can't take a task`, and it still starts with none. The one
  default is for artm's own agent: a harness whose `command[0]` is
  `artm-agent` (by file name) takes `["--task", "{task}"]` unless it says
  otherwise, because that program's flags are this repository's and a
  configuration written before the key existed should not need editing. No
  other program's command line is guessed at.

  With no label given, the daemon labels the run from the task's first words —
  whole words, at most 32 characters (`label_from_task`) — which also names the
  worktree's branch. `task_args` is under `[[harness]]` and so behind the same
  exec gate as `command`.
- **`options` are the parameters chosen per run** (2026-12-28): the model, the
  effort, the permission mode — configured here once for every agent CLI, so
  the spawn form offers them the same way whatever the program. Each is
  `options.<name> = { args, choices, default }`:

  | Field | |
  |---|---|
  | `args` | an argv template with `{value}` replaced by the value **inside** the element, as exactly one argument and never split — `["--model", "{value}"]`, or `["-c", "model_reasoning_effort={value}"]`. Must contain `{value}`: one that does not would drop the value, and is **fatal at load**, naming the harness and the option. |
  | `choices` | the values it takes; absent (or empty) means any value, typed. |
  | `default` | what a run gets when nothing is chosen; absent leaves the flag off, so the program's own default applies. A default outside `choices` is fatal at load. |

  The argv is `command`, then each option's `args` **in the order of the
  options' names** (a `BTreeMap`, so the formatting of a file cannot change
  the command), then `task_args`. The daemon applies the defaults itself and
  lays a spawn's values over them (`HarnessSpec::argv_with`), so an older
  client and `artm agent spawn` with no `--opt` still get them. An option a
  harness does not declare, a value outside `choices`, or an empty value is
  refused with `ErrorCode::Refused` before a worktree, a pane or a run
  exists. The run records the resolved values, and a restart or a resume
  starts with the same ones.

  Option names are free-form strings and a **shared vocabulary across
  harnesses** is recommended — `model`, `effort`, `permissions`, `sandbox`,
  `vendor` — because the form shows one field per name and a reader comparing
  two CLIs should see the same fields. `docs/examples/harness.toml` spells
  them for `claude`, `codex` and `artm-agent`. `options` sit inside
  `[[harness]]`, so they inherit its exec gate: the trust gate strips the
  whole table, nested keys and all.
- **`[[preset]]` names option values for one harness**: `name`, `harness`, and
  `options = { model = "opus", effort = "high" }`, nothing else. The spawn
  picker lists presets after the harnesses, each row showing the values it
  would start with, and `artm agent spawn` takes a preset's name wherever it
  takes a harness's. A preset is **resolved on the client** — defaults, then
  the preset's values, then anything chosen for the run — and the daemon is
  sent the harness and the values, never the preset's name. Validated at load,
  each failure naming the preset: the harness must exist, each option must be
  one it declares, each value must be in that option's `choices` when it has
  any, and the name may not be a harness's, because the two are picked from
  one list and named on one command line. `preset` is in `EXEC_KEYS`; see the
  trust gate above for why a key that only selects values is gated.
- `[[harness]]` is in `EXEC_KEYS`. A harness entry is a command, so a repository
  that could add one could run code by being cloned. A trusted-without-exec
  project config has its harnesses stripped and is told so, exactly as its hooks
  are.
- **`defaults.harness` names which one a project's agent pane opens with**, and
  is gated too. The reason is one step sharper than `[[harness]]`'s: a project
  layer cannot *add* a harness, but an ungated name here would let it **select**
  among the harnesses the user already approved — and because
  [ADR-0026](../artm/SPEC.md#adr-0026--two-keys-and-a-verb) spawns an agent
  eagerly on project open, cloning a repository would be enough to start the
  harness a user keeps for work they watch closely. Selecting an argv from an
  approved set is weaker than adding one and still crosses the line this gate
  draws.

  **`defaults.shell` was not gated and now is.** It is the program a plain pane
  spawns, so the argument above applies to it verbatim and has since the key
  existed. It is recorded here rather than quietly fixed because a gate that
  gains a key was wrong about something, and the shape of the mistake is worth
  keeping: `shell.user_rc` was gated because it is obviously code, and
  `defaults.shell` was not because it reads like a preference. Both are a
  program name. A key is an exec key when a project layer setting it changes
  **what runs**, not when it looks like a command.

What this table deliberately does **not** have is the list in ADR-0020 below:
no state rules, no priority order, no debounce window, no exit classifier, no
render or deliver templates, no MCP block. Those tuned a guess. The name is
reused anyway, so that the lineage is visible rather than hidden — see ADR-0036,
which argues the reuse.

## ADR-0007 — modal, not prefix-bound

**Decision.** artm is modally bound. Insert mode forwards every byte to the
pane. `Ctrl-Space` enters a sticky Normal mode where keys are cheap,
composable and countable.

**Why not a prefix key** (tmux's `C-b x`): an agent session is mostly *reading*,
with bursts of navigation. A prefix taxes every single operation to keep the
keyspace clean. A sticky mode makes a burst of ten navigations ten keystrokes.

**Amended: a one-shot prefix is served, and is on by default.** The argument
above is about a *burst*, and it holds: ten navigations under a prefix cost
twenty keystrokes. It says nothing about the **single** operation, which is the
common case from a shell prompt — "show me the run that is waiting" is one
action, and reaching it modally costs three keystrokes (the mode switch, the
leader, the key) of which two are ceremony.

So `keymap.prefix` — declared in the schema from the beginning and read by
nothing — is implemented and defaults to `<C-Space>`. Pressing it in insert
mode opens a chord against Normal mode's **leader** bindings and returns to
insert when the chord resolves. It is the same key as `mode_switch` and they do
not collide: **one tap opens a chord, two is the sticky switch.** Nothing is
decided by a timeout, because a mode that depends on how fast you type is a
mode you cannot trust.

The decision this amends was never about the mechanism being wrong, it was
about `<C-b>`: readline owns it and nested tmux owns it twice, which is why the
key was left empty rather than the feature left out. `<C-Space>` is owned by
nothing. `prefix = ""` restores this ADR exactly as first written, and
`crates/artm/src/keys.rs` has that configuration under test beside the
default.

**Why `Esc` is deliberately not the mode switch.** vim runs inside panes. An
`Esc`-based mode switch forces a disambiguation timeout on every `Esc`, which
makes vim feel laggy — a cost paid continuously by exactly the users most likely
to run an editor beside an agent.

**Insert mode has no default bindings at all.** Not one. `Esc`, `Ctrl-C`,
`Shift-Tab`, kitty sequences and bracketed paste all reach the pane untouched,
because a shell the user is sharing with an agent must feel unproxied. Keys the
pane's program owns are reserved in insert mode only; outside insert mode they
are never conflicts.

Requirements on the keymap itself:

- Keys parse with modifiers in any order; `Ctrl-Space` is its own code.
- Chords are space-separated, with leader substitution. **The default leader is
  `<C-Space>`**, which is also the mode switch and the one-shot prefix: a
  leader chord is then the same two keys from insert mode and from normal
  mode, where a printable leader like `<Space>` could not be pressed from
  insert mode at all. A configured leader is substituted everywhere `<leader>`
  appears, so moving it moves every binding that uses it.
- A binding that is a **prefix** of another is reported as ambiguous, and both
  must remain reachable. Partial chords are recognised so input waits for more
  rather than firing early.
- **A binding that is a prefix of another is reachable from both ends.** The
  shorter one does not fire on sight — that made `[ a` and `[ w` untypable
  when they were defaults, because `[` is `mode.copy` — and it does not wait for ever either. The client
  holds its answer while the chord is open and spends it on the first key that
  cannot continue, then reads that key again in the mode the short binding left
  behind. `KeyProblem::Ambiguous` still reports the collision, because a prefix
  that is also a binding costs its user a keystroke of indirection and a keymap
  full of them is one where nothing happens when you press anything.
- **A half-typed chord waits for the user, not for a clock.** It ends when a key
  completes it, when a key cannot continue it, or when `<Esc>` abandons it —
  and `<Esc>` is reported as a *cancellation* rather than as a key bound to
  nothing, because changing your mind is not a mistake. `keymap.timeout` used
  to discard a chord after 600 ms, which took the leader back from under
  anyone who paused to read the which-key panel that the leader had just
  raised, and `keymap.timeout_leader` was a second deadline that nothing ever
  read; it is **removed**, on the precedent of
  [removing `temperature`](#why-removing-temperature-did-not-bump-schema_version).
  `keymap.timeout` survives with the one job it was always doing underneath: a
  lone `<Esc>` **byte** cannot be told from the front of an escape sequence
  without waiting, which is a fact about bytes rather than about intent. Its
  default is **50 ms**, down from 600: a key pressed inside the window is read
  as Alt+key, so at 600 ms `<Esc>` to close a panel followed by `D` at typing
  speed sent `<M-D>`, while a terminal writes a whole sequence in one write.
- **Every mode a binding can enter must have a binding that leaves it.** A mode
  other than insert swallows every key it has no binding for, and the mode
  switch is only the mode switch *in* insert mode, so a mode with no `mode.*`
  binding out of it cannot be left from the keyboard at all — the user's only
  recourse is to kill the client. The default keymap shipped with five of them
  (`command`, `pane-resize` and the three visual modes); copy mode was the one
  that had its `<Esc>` from the start. `<Esc>` now leaves every mode, going one
  step back the way vim does — visual to copy, copy to insert — and `q` leaves
  outright. `Keymap::is_escapable` is the invariant,
  `every_mode_a_binding_can_enter_can_also_be_left` holds the defaults to it,
  and `KeyProblem::StrandedMode` reports a **user** keymap that unbinds its own
  way out. A binding that re-enters the mode it is already in does not count as
  a way out. The client keeps a floor under all of this —
  [`artm/SPEC.md`](../artm/SPEC.md#the-keys-on-screen) — because a config can
  always unbind what a default provides.
- **A mode that selects must bind the motions that extend a selection.** The
  same swallowing rule is why: `v`, `V` and `<C-v>` were bound from the first
  commit and the three modes they enter bound nothing but their own way out, so
  a selection could be started and then not extended — `v` then `w` was a key
  that vanished. The three visual modes now carry copy mode's motion set, `y`
  and the search keys, listed per mode rather than inherited, because a keymap
  with inheritance is one where `artm keys list` stops being the answer to what
  a mode does. `motions_are_bound_in_every_mode_that_selects` holds the three
  lists in step with copy mode's.
- **`when` decides where a binding is live, and `focus` is its first key**
  ([ADR-0046](../../SPEC.md#adr-0046--a-binding-can-be-live-in-one-place-and-not-another))**.**
  **Built 2026-12-15.** `BindSpec::when` was parsed, merged and validated from
  the first commit and read by nothing; it is now parsed into `keymap::When` at
  load and evaluated by the client against the focused pane role
  (`InputRouter::set_focus`, and `Keymap::live` / `is_partial_live` /
  `iter_live` are the three lookups that take it). Its first consumer is the
  sidebar's `d`: `when = { focus = "tree" }` makes it close the element the
  cursor is on, and in the view it resolves to nothing. See
  [artm's SPEC](../artm/SPEC.md#with-the-cursor-in-the-sidebar-the-run-scoped-keys-act-on-it).

  Requirements on the clause itself, because an unevaluated condition is worse
  than no condition: **a `when` key this crate does not know fails the load**,
  the way an unknown action does — a binding that is silently never live is
  indistinguishable from one that is never pressed. The known keys are a closed
  list (`keymap::WHEN_KEYS`) with a test that fails when it grows one the
  documentation does not name. `focus` takes the pane roles the client draws
  (`focus::FOCUS_ROLES`: `tree`, `view`), and a value of the wrong type or a
  role nobody draws fails the load too. A binding with no `when` is live
  everywhere, which is every default but `d`.

  This requirement bit on the day it was built: `docs/examples/keymap.toml`
  shipped `when = { pane_kind = "run" }`, a key no version of artm has ever
  had, and it loaded for three months because nothing read the clause. It now
  fails the load, which is the whole point, and the example was corrected.

  **`when` narrows a binding; it does not overload a chord.** The resolved map
  is keyed by `(Mode, Chord)`, so one chord in one mode has exactly one
  binding, conditional or not. The consequence, stated because it is a
  limitation and not a subtlety: `r`, `i`, `K`, `l` and `p` **cannot** be bound
  to run controls in the sidebar *and* to their global meanings in the view —
  one of the two would replace the other. The same applies to `<CR>`. Those
  keys are served inside the client's own action handlers instead, which
  already dispatch on the focus (`pane.focus_up` is the cursor in the sidebar
  and a geometric move in the view). Keying the map by `(Mode, Chord, When)`
  would allow both, at the cost of making a user's unconditional `keys = "d"`
  sit *beside* the default rather than replace it — an override that silently
  does not override. That is a decision with a cost, not a tidy-up, and it is
  not taken here.

  The alternative — a `Mode::Sidebar` — was rejected in the client's SPEC and
  the reason belongs here too: a mode is something the user enters, and the
  focus moves on its own with `h`, `l` and a mouse click, so a mode tied to it
  would have an indicator that lies.
- **The default keymap has two endings under the keyboard, and neither is one
  letter.** `d` was `client.detach`: one keystroke, no confirmation, and it
  ended the session the user was looking at — one letter from `<C-Space> D`,
  which opens the dashboard. The closing sequence is `<C-d> <C-d>`, and the
  doubling is what makes it deliberate: a chord waits for the user rather than
  for a clock, so one `<C-d>` in normal mode opens a chord and the next key
  that cannot continue it leaves the chord bound to nothing.

  `<C-d>` is in `keymap.passthrough.always` and that costs nothing here,
  because **the passthrough list is insert mode's**: it is consulted only in
  the insert branch of `InputRouter::key`, and `Keymap::check` reports a
  `PassthroughConflict` only for insert. A shell still gets its EOF byte for
  byte. Copy mode's `<C-d>` is a half page and stays — a different mode is a
  different keyboard.

  This replaced the *detach* and nothing else. `Q` is still `session.kill` and
  `artm kill-server` still ends the daemon.
- Actions are validated against a **namespace list**; an unknown action in a
  user binding fails the load. Every default action must be in a known
  namespace.
- User bindings override defaults, an explicit unbind removes one, and a base
  replace starts from an empty map.
- The default keymap must resolve and be free of unintended ambiguity.

The reserve list a binding is checked against is supplied by the **pane** at run
time, not written in a config file. The run's pane is a bash shell, and what
runs inside it — vim, a pager, a REPL — is anybody's guess, so there is nothing
to declare ahead of time. (Before the pivot this came from a harness's
`InputProfile`, which is why `KeyProblem::PaneReserveConflict` used to be called
`HarnessConflict`.)

## ADR-0020 — the schema describes the harness artm is

**Status: accepted.**

**Context.** Before the pivot artm drove other agents' CLIs. Roughly a third of
this crate's schema existed to support that: `HarnessSpec` and its family
described how to launch one; `StateRule`, `StateSpec`, `ExitSpec` and
`ExitClassify` tuned a regex classifier that guessed what one was doing;
`McpConfig` and the render/deliver specs brokered MCP servers into one;
`CacheConfig` and its rules governed collecting their caches. The pivot deleted
all of that code — about 3200 lines and 69 tests — and did not touch this crate.
The schema went on describing it, with nothing saying so.

**Decision.** Delete the orphaned types outright rather than keeping them inert,
and bump `schema_version` to 2. Re-home only what was never about driving
another process: `CwdPolicy` (something must still say which directory a command
runs in), the retention and transcript ceilings from `[monitor]` (they bound
stored state, not a classifier), and `[monitor] stalled_after` (a turn running
far past a deadline is still a fact worth a name). Everything else goes.

**Why not keep them inert with a deprecation warning.** A key that parses is a
key a user will set, and a key that parses but does nothing is the exact defect
this rework exists to remove. A refused key with a version bump behind it tells
the user something true; a warned key tells them the schema is not sure.

**Why not keep the classifier knobs "for later".** They cannot come back. The
classifier was not removed for being badly tuned, it was removed because artm
now dispatches the command itself and reads the exit status out of band:
`TaskState` is a fact rather than an inference. Any type that existed to tune an
inference is obsolete by construction, not by circumstance.

**Consequence.** No crate owns caches any more, so `artm_core::ids::CacheRootId`
had no referent. It has since been removed from `artm-core`.

**What came back, and why it is not what was removed.** `HarnessSpec` exists
again — see [Harnesses](#harnesses) above — and it is four fields and a name.
Every type listed in the context paragraph stayed deleted, because every one of
them tuned an inference, and
[ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one)
is explicit that artm still infers nothing: a harness either reports its state
or is drawn as unknown. "Any type that existed to tune an inference is obsolete
by construction" holds as written; a type that says *which program to start* was
never one of those.

## ADR-0021 — a credential is a reference, never a value

**Status: accepted.**

**Context.** artm now holds a provider credential. A config file is a thing
people commit, paste into issues, sync between machines and copy from a
colleague; a project layer is outright untrusted. The obvious schema — an
`api_key` string with a comment saying "do not put your key here" — makes the
worst outcome the easiest one to produce.

**Decision.** `CredentialSource` is an enum of **references only**: `env` names
a variable, `file` names a path artm reads and never writes, `command` names an
argv whose first line of stdout is the secret. There is no variant that holds a
value, and `deny_unknown_fields` on the tagged enum means a stray `value = "…"`
next to `kind` is a parse error rather than an ignored key. A literal secret is
therefore **unrepresentable** in any layer — user, system, project or CLI — not
merely discouraged in one.

**Why structural rather than a lint.** A warning fires after the key is already
in a file, and probably already in a commit. The trust gate is the second line
of defence here, not the first: it stops a *repository* from choosing the
credential source, but the user's own file is trusted and would happily carry a
plaintext key. Only the type system stops that.

**Consequence.** Resolution is the provider crate's job and happens at run time
in the daemon's own environment. `CredentialSource::describe` exists so a
warning or a `config dump` can say *where* the credential comes from without
ever rendering it, and nothing in this crate reads the secret at all.

## Why removing `temperature` did not bump `schema_version`

The rule in the root [SPEC.md](../../SPEC.md) is that a schema change which
would *silently reinterpret* an existing key must bump `schema_version`. Removing
`provider.temperature` does not: it becomes a hard load failure that names its
replacement, and `provider.effort` is a new key with a default, so a
`schema_version = 2` file that mentioned neither keeps working byte for byte.

Bumping to 3 would instead refuse *every* existing configuration, including the
overwhelming majority that never set `temperature`, and refuse them with a
message about a version number rather than about the key that is actually wrong.
That trades a precise error for a vague one and breaks people who did nothing.
The loud refusal in [`RETIRED_KEYS`](src/schema.rs) **is** the migration notice,
and it is a better one than a version bump would be.

This paragraph exists so the omission reads as a decision rather than an
oversight.

## Open decisions

- **`keymap.rs` is driven now.** The client's `keys::InputRouter` resolves
  chords and dispatches actions, `PassthroughConfig` is honoured there, and the
  attach loop feeds it real keystrokes. What is thin is coverage of the keymap's
  surface rather than the path to it: the loop binds a dozen chords of the
  hundred-odd the default map names. `MouseMode` is read by the client's
  selection path.
- **`DaemonConfig` is consumed now**, by `artmd`: `log_file`, `log_level`,
  `on_exit`, `idle_shutdown` and `watch_config`'s `SIGHUP` path all do
  something, and `socket` is read and reported as needing a restart when a
  reload changes it. `UiConfig::frame_interval`, `scrollback_lines` and
  `scrollback_bytes_max` are read there too. **`WorktreeConfig` is read where a
  worktree is created** — `artmd`'s `SpawnHarness` and `artm-agent`'s startup —
  and **`NotifyConfig` still has no consumer** anywhere: nothing notifies.
- **The hook executor is called now.** Owned by `artm-run` (`hooks.rs`), and
  wired: `artm-agent` fires `run.pre_start`, `run.post_finish` and
  `worktree.post_create`, `artmd` fires `session.post_create`,
  `daemon.post_start` and its own `worktree.post_create`, and
  `artm worktree rm` fires `worktree.pre_remove` between the decision and the
  deletion. This entry said "nothing calls it" past the commit that wired them.
  What is still open is narrower and belongs to `artm-run`: no user's own hook
  has run on a real machine, because the tested paths do not fork and the two
  that do are `#[ignore]`d. See [Hooks](#hooks).
- **The CLI verbs the specs and tests refer to now exist** — `artm trust`,
  `artm trust --allow-exec`, `artm config dump --origin`, `artm keys check` and
  `artm keys list` are all parsed and dispatched in `artm/src/cli.rs`. This
  entry said they did not. The defect this entry then recorded — `TrustStore`
  keyed approvals on the raw path string, so `artm trust .` wrote a relative key
  the loader never read and reported success — is fixed (2026-12-20) where the
  invariant lives: every `TrustStore` method keys on the canonical path, and
  `load` re-keys an older store, dropping relative keys rather than resolving
  them against a directory nobody recorded. Pinned end to end by
  `a_directory_trusted_by_any_spelling_is_the_one_the_loader_applies` in
  `artm/src/cli.rs`. See [the trust gate](#the-trust-gate).
- **`provider.system_prompt`'s relative-path resolution** is specified ("against
  the config directory that set the key") and not implemented: `Loaded` carries
  the merged provenance table, so the information is present, but nothing joins
  the two yet. The consumer is `artm-run`.
- **The isolation stack owes this schema keys, and one of them is a trust
  question.** `[sandbox]` does not exist yet, and
  [layered enforcement](../artm-sandbox/SPEC.md#layered-enforcement),
  [the deferred ephemeral root](../../SPEC.md#considered-and-deferred-the-ephemeral-root) and
  [the run's cgroup](../artmd/SPEC.md#the-runs-cgroup-and-the-host-probe)
  enlarge what it must carry: the seccomp profile and any per-profile additions,
  the Landlock floor ABI, the ephemeral-root policy, the per-mount tmpfs sizes
  rule 14 requires, and the per-run memory and pid bounds.

  The one that is not merely wiring: **the filter denies `ptrace` by default**, so
  the schema is where "I need a debugger in this run" has to be sayable. A key
  that re-permits a denied syscall is a key that widens the blast radius, which
  puts it squarely in [`EXEC_KEYS`](#the-trust-gate) territory — a project layer
  must not be able to set it without `allow_exec`, for the same reason it cannot
  choose where a credential comes from. `sandbox` is already in `EXEC_KEYS`,
  which is the right answer arrived at before the question; the follow-up is to
  make sure the new keys live under that prefix rather than beside it.
