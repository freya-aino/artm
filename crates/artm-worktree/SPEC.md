# artm-agent — specification

**Status: to-be.** The layer that makes artm a tool for driving agents rather
than a general multiplexer: harnesses, state detection, MCP brokering,
worktrees and caches. For what exists today, see [README.md](README.md).

## Scope and stance

Four ideas run through everything here:

1. **Harnesses are declarative.** A harness file describes how to launch an
   agent CLI and how to read its screen. No scripting, no plugins.
2. **MCP injection splits into render and deliver.** Every real vendor is some
   combination of those two primitives, so supporting a new agent is a TOML file
   rather than a code change.
3. **State detection is heuristic, and says so.** Verdicts carry a confidence
   and a reason, `Unknown` is a real answer, and contradicting rules are
   detected rather than averaged.
4. **Destructive operations answer to numbered rules.** The rails are pure
   functions of observed state, which is what makes them testable — and they are
   fully implemented and tested even where the git and filesystem calls behind
   them are not.

---

# 1. Harnesses

A harness spec plus a run request produces something artm can spawn: an argv, a
working directory, an environment, and files written to disk.

**Declarative with one escape hatch.** There is no scripting and no plugin
interface; the escape hatch is pointing `command` at your own wrapper script.
That keeps a harness file something a user can read and trust at a glance,
which matters because a harness file can launch arbitrary commands — hence the
[trust gate](../artm-config/SPEC.md#the-trust-gate) on project-supplied ones.

## Template expansion

`${var}` expansion with left-to-right filters: `json`, shell quoting, `slug`,
`base64`.

> **Normative.** An unknown variable is an **error**, never an empty string.

Silently expanding `${worktre_path}` to nothing would launch an agent in the
wrong directory — exactly the class of mistake a type system would normally
catch, so the expander catches it instead, and the error names the available
alternatives. An unterminated expression is rejected. An **empty** value is not
the same as a **missing** one; defaults cover only the latter. Multibyte text is
preserved, and each filter must be correct against a real parser (the `json`
filter's output must survive `serde_json`, the base64 filter must match the
standard encoding).

## Launch requirements

- A harness with no `command` is refused.
- `cwd` policies resolve to a definite directory. A `worktree` policy with no
  worktree **falls back to the workspace**; a `fixed` policy with no path is a
  config error.
- Run identity is exported into the environment, so an agent and any hook can
  know which run it is.
- Kill signals are named (`TERM`, `SIGTERM` — both spellings parse); an unknown
  name is a config error, not a panic at kill time.
- Files a harness needs are written **with their mode**, because an MCP config
  containing a token must not be world-readable.
- A zero `scan_tail` **warns**, because no state rule could ever match: a
  harness that can never report its state is a configuration mistake, not a
  silent degradation.
- An unresolvable template variable fails **before spawning**, not after.

---

# 2. State detection

Deciding what an agent is doing. This is irreducibly heuristic, and the design
takes that seriously rather than hiding it.

- Rules match the **rendered screen tail**, not raw bytes, so spinner redraws
  and ANSI noise cannot defeat them. The tail comes from
  [`Grid::tail_lines`](../artm-grid/SPEC.md#serving-the-layers-above).
- Every verdict carries a **`Confidence`** and a **`Reason`**: a status bar can
  show a guess while a desktop notification holds out for something better.
- **`TaskState::Unknown` is a real answer.** artm would rather say "I cannot
  tell" than assert something false about an agent you are relying on.
- Contradicting rules are **detected, not averaged**.

## Precedence

Fixed and documented, not emergent:

1. An explicit screen rule, by descending `priority`.
2. Observed process facts (exit codes, a dead required dependency).
3. Timing heuristics.

A screen rule may override a zero exit code — a harness that prints a failure
and exits 0 is common enough to matter. A missing **required** MCP server fails
the run outright. Exit codes map to `OutcomeClass`, with 130 read as an
interrupt. A `finished_regex` produces a **soft finish**, which is not terminal:
a REPL harness can resume afterwards.

Progress (`3/7`, a percentage) is extracted **alongside** the state, including
when a higher-priority rule decided the state, and reports the newest matching
line on screen.

Timing, when no rule matches: recent output means `Working`; silence means
`Idle`; silence while burning CPU still counts as `Working`; long silence after
working means `Stalled`. A **startup grace window** suppresses `Idle`, because
every agent is quiet for a moment while it boots.

A bad regex fails at **load time**, naming the rule. A disabled rule is not
compiled.

## Debounce and the flap guard

- A transition must **hold for the debounce window** before it commits. A
  flicker within the window never commits at all.
- High-urgency `AwaitingInput` **skips the debounce**: the state the product
  exists to surface must not be delayed by a smoothing window. Terminal states
  skip it too.
- Each committed transition reports how long the previous state was held.
- **Rapid oscillation latches `Unknown` and names the offending rules.** This is
  the flap guard: two rules that contradict each other produce an honest "I
  cannot tell, and here is why", not an average of two wrong answers. Slow
  legitimate transitions must not trip it.
- Repeating the current state is not a transition.

## The tuning loop

`artm harness lint` replays a recorded transcript through these rules and prints
the resulting timeline. That is the intended way to tune a harness, and it is
why transcripts are persisted. It is also why
[`MockSupervisor`](../artm-pty/SPEC.md#the-test-seam) exists: state detection is
reviewable against recorded reality instead of being a matter of opinion.

---

# 3. The MCP broker

artm holds **one** registry of MCP servers and injects it into each agent. What
makes that work across vendors without hardcoding any of them is splitting
injection into two primitives:

- **render** turns the selected servers into bytes — a JSON document, an
  environment value, a per-server fragment;
- **deliver** gets those bytes to the agent — a file plus a flag, an env var, a
  repeated flag — and **announces** where they went.

Every real agent CLI is some combination of those two, so a new one is a TOML
file rather than a code change. A `deliver` block naming an undefined `render`
is an error. Several `deliver` blocks may all apply.

**Selection** handles ids, tags, wildcards and subtraction, and never duplicates
a server named twice. A missing required server refuses the launch.

**Pooling.** Per-agent servers get their real command. Shared servers are routed
through `artm mcp-shim`, inserted as the agent's command.

> artm is deliberately **not** an MCP server itself in this pass. The shim is a
> plain JSON-RPC stdio relay, which needs no MCP SDK and therefore keeps the
> daemon free of an async runtime.

An unsupported transport is skipped **with a warning**, not silently. HTTP
server URLs and headers are template-expanded, so a token can come from the
environment rather than being written into a config file.

---

# 4. Worktrees

## ADR-0006 — go through the `git` binary

**Decision.** Both reads and mutations go through the `git` CLI, not a Rust git
library.

**Why.** `libgit2` is out by the zero-C rule. `gix` would roughly **triple
artm's dependency count** to avoid a fork per status sample — a sample that is
debounced to once every 15 seconds for a status bar. The CLI also honours user
hooks, config, credential helpers, LFS and sparse-checkout for free, and
`git worktree`'s own registration and prune bookkeeping **is** the
specification; reimplementing it would mean maintaining a second opinion about
it.

Git versions are parsed and **gated**, because worktree behaviour differs across
them.

## Worktree removal rails

The part that matters most. Each variant of `Refusal` is one numbered rule, and
`check_removable` is a **pure function of observed state** — which is what makes
it testable without a repository.

A worktree may be removed only when none of these apply:

1. Any uncommitted change, **including untracked files**.
2. Unpushed or unmerged commits.
3. A stash referencing the worktree.
4. A live process or an artm session inside it.
5. A git lock on it.
6. A dangerous path — a denylist, plus a minimum depth. **`$HOME` itself is
   refused even at sufficient depth.**
7. A path git does not know about.
8. Unknown status — if artm cannot tell, it does not remove.
9. Not created by artm: **adopted and primary worktrees are never
   auto-removable**, though an adopted one can be removed explicitly.
10. Auto-prune is confined to the configured root, and a recent worktree is not
    auto-pruned (though it may be removed explicitly).

**All applicable refusals are reported together**, not just the first. A user
fixing one blocker should not discover the next one by trying again.

Branch names become safe path components via the `slug` filter, and the default
path template puts worktrees **outside** the repository, so a worktree is never
mistaken for untracked content of its own parent.

---

# 5. Caches

## ADR-0009 — track what we made, report the rest; redirect, don't link

**Decision and stance.** artm tracks only what it **created** or was explicitly
**told to manage**, and **reports** everything else.

An agent's `.claude` directory is memory, not garbage. `~/.cache/uv` belongs to
uv. Deleting either because it looked big would be worse than leaving the disk
full.

**Sharing is by redirection.** Point a tool at a shared store with its own
environment variable: it keeps its own locking, nothing on the filesystem is
tricked, and unsetting the variable undoes it. Symlink and hardlink strategies
exist but are **opt-in behind `allow_unsafe_share`**, because a tool that writes
in place will corrupt the donor. Overlayfs and bind mounts are **out of scope**:
they need privileges, and a multiplexer should not be mounting filesystems.

Hardlink savings are reported as a **difference**, so a user sees what sharing
actually bought.

## Collection rails

Tiers: **managed** (artm created it), **observed** (the user pointed artm at
it), **reported** (noticed, never touched).

> The **reported** tier is never collectable. That is the rule the whole stance
> rests on.

`check_collectable` is a pure function of observed state, and refuses unless:

1. The tier permits it — reported never, observed only with explicit consent.
2. A marker file written by artm is present. A missing marker blocks collection.
3. The path is inside a managed root; one outside every managed root is refused.
4. The path is not git-tracked. Git-tracked paths are **never** collected.
5. The path is not on the dangerous-path denylist.
6. No symlink or device boundary is crossed.
7. No live run is using it.
8. **Both** the age and size thresholds are satisfied — not either.
9. The cache has been measured. An unmeasured cache is not collectable.
10. The trash directory is on the **same filesystem**, so moving to trash is an
    atomic rename rather than a copy that can half-fail.
11. The most recent instances of a class are kept, whatever the thresholds say.

Deletion is a **move to trash** with a TTL sweep, not an `unlink`. Every refusal
explains itself, and proposals carry what the user needs in order to decide.

---

## Open decisions

- The backends behind the rails return
  `Unsupported("… not yet implemented")`: `GitBackend` (`list_worktrees`,
  `status`, `add_worktree`, `remove_worktree`, `prune`) and `FsCacheBackend`
  (`measure`, `trash`, `restore`, `sweep`). The decision logic in front of them
  is complete; the I/O is the work left.
- Example harness files are specified as a deliverable and do not exist yet.
  They belong in this crate (`examples/harnesses/`), not in a top-level docs
  tree.
