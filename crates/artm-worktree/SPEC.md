# artm-worktree — specification

**Status: to-be.** The isolation an agent run gets to work in: a git worktree
artm created, tracked, sampled and — only when a numbered rule permits it —
removed. For what exists today, see [README.md](README.md).

This crate was the surviving half of `artm-agent`, which was dissolved in commit
`e4b8176` when artm became the harness rather than a driver of harnesses
([ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses),
[ADR-0035](../../SPEC.md#adr-0035--split-artm-agent-into-five-crates)). The parts
that were about *guessing* what somebody else's agent CLI was doing — declarative
harnesses, screen-scraping state detection, MCP injection — were deleted, not
relocated. The parts that were about **what artm itself did to a repository**
moved here unchanged, because they never depended on the old stance.

## Scope and stance

Two ideas run through everything here:

1. **artm tracks only the worktrees it made.** A worktree carries an `Origin`,
   and anything artm did not create is reported rather than managed. That is the
   first half of [ADR-0009](#adr-0009--track-what-we-made-report-the-rest-redirect-dont-link).
2. **Destructive operations answer to numbered rules.** The rails are pure
   functions of observed state, which is what makes them testable without a
   repository — and they were fully tested long before the `git` calls behind
   them existed.

What this crate deliberately does **not** do: it has no async, no `tokio`, no
network, and no terminal. Its entire dependency set is `artm-core`, `serde` and
`tracing`, plus the `git` binary at run time. Keeping it a separate crate is
what guarantees that, and it must stay true — a worktree decision should be
reviewable without reading an executor.

---

# 1. Templates

`${var}` expansion with left-to-right filters: `json`, shell quoting, `slug`,
`base64`.

The expander outlived the harness files it was written for. It is still here
because worktree paths and branch names are templated — `branch_slug` and
`worktree_path` are its only remaining callers in this crate — and because
`artm-run` wants it for the prompt and command templating the turn loop does.

> **Normative.** An unknown variable is an **error**, never an empty string.

Silently expanding `${worktre_path}` to nothing would put a run's worktree in the
wrong directory — exactly the class of mistake a type system would normally
catch, so the expander catches it instead, and the error names the available
alternatives. An unterminated expression is rejected. An **empty** value is not
the same as a **missing** one; defaults cover only the latter. Multibyte text is
preserved, and each filter must be correct against a real parser (the `json`
filter's output must survive `serde_json`, the base64 filter must match the
standard encoding).

---

# 2. Worktrees

## ADR-0006 — go through the `git` binary

**Decision.** Both reads and mutations go through the `git` CLI, not a Rust git
library.

**Why.** `gix` would roughly **triple artm's dependency count** to avoid a fork
per status sample — a sample that is debounced to once every 15 seconds for a
status bar. The CLI also honours user hooks, config, credential helpers, LFS and
sparse-checkout for free, and `git worktree`'s own registration and prune
bookkeeping **is** the specification; reimplementing it would mean maintaining a
second opinion about it.

> **One supporting argument has been retracted.** This ADR used to open by ruling
> `libgit2` out "by the zero-C rule". That invariant was retired in commit
> `e4b8176` — see
> [ADR-0034](../../SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling)
> — so artm links C today regardless. The decision stands without it: the
> dependency-count argument, the free inheritance of user git configuration, and
> the "do not hold a second opinion about `git worktree`'s bookkeeping" argument
> are each sufficient on their own, and none of them mentions C. Recording the
> retraction matters more than tidying it away, because an ADR whose premises
> quietly change is how a decision survives past its reasons.

Git versions are parsed and **gated**, because worktree behaviour differs across
them, and the version is checked before either `worktree list --porcelain` or
`status --porcelain=v2` is trusted.

**Every invocation is one a user could retype.** That is a design constraint, not
a side effect: artm shelling out means the user can always reproduce what artm did
by hand, and `git worktree remove` performs bookkeeping that unlinking a directory
would silently skip. Removal therefore goes through `git worktree remove`, never
through `rm -rf`.

**Subprocess failures carry their stderr.** `artm-core` gained
`Error::Subprocess { program, status, stderr }` in commit `3a0867a` precisely for
this crate: folding a failed `git` call into `Error::Io` throws away the one line
that says what went wrong.

## Worktree removal rails

The part that matters most. Each variant of `Refusal` is one numbered rule, and
`check_removable` is a **pure function of observed state** — which is what makes
it testable without a repository.

A worktree may be removed only when none of these apply:

1. Any uncommitted change, **including untracked files**.
2. Unpushed or unmerged commits.
3. A stash made on this worktree: one whose subject names its branch, or whose
   base commit is its `HEAD`. `refs/stash` is shared by every worktree of a
   repository, and counting all of it (as before 2026-12-26) refused every
   removal in a repository where anybody had stashed.
3a. **Gitignored files.** `git worktree remove` deletes them without a word, and
   they are exactly the ones that exist nowhere else: `.env`, a local database.
   Counted with `status --ignored=matching`, so an ignored directory is one
   entry, and named in the refusal (via `GitBackend::ignored_in`). There is no
   `--force`: the user moves or deletes them. A Rust worktree with a `target/`
   is therefore refused until `target/` is cleaned.
4. A live process or an artm session inside it.
5. A git lock on it.
6. A dangerous path — a denylist, plus a minimum depth of three components, so
   `/`, `/home` and `/home/user` are all excluded. **`$HOME` itself is refused
   even at sufficient depth.**
7. A path git does not know about.
8. Unknown status — if artm cannot tell, it does not remove. **Every part of
   the sample must be read**: a failed `stash list` or a failed
   `rev-list --count HEAD --not --remotes` fails the whole status, and so
   refuses. Both used to be read as zero, which let the only copy of some
   commits be deleted.
9. Not created by artm: **adopted and primary worktrees are never
   auto-removable**, though an adopted one can be removed explicitly.
10. Auto-prune is confined to the configured root, and a recent worktree is not
    auto-pruned (though it may be removed explicitly).

**All applicable refusals are reported together**, not just the first. A user
fixing one blocker should not discover the next one by trying again. Refusals are
returned as data rather than strings, so the UI can explain the refusal and offer
the right remedy.

Branch names become safe path components via the `slug` filter, and the default
path template puts worktrees **outside** the repository, so a worktree is never
mistaken for untracked content of its own parent. `worktree_path` checks its
expansion by rule 6's own function, plus "strictly below the configured root",
so neither a template nor a raw `${branch}` can place a worktree elsewhere.

## Host git against a sandbox-writable worktree

A worktree is bound read-write into the agent's sandbox, so its `.git` is not
evidence of anything. Before 2026-12-26 host git ran with `current_dir(worktree)`
and read whatever `.git` it found: an agent could replace it with a gitfile
naming a git directory whose config sets `core.fsmonitor`, and the daemon's
status polls would run that program **on the host, outside bwrap**.

Every git call aimed at a worktree now goes through a **pin**:

- `<wt>/.git` must be a regular file (not a symlink, not a directory) naming
  `<common>/worktrees/<name>`, outside the worktree, whose `commondir` leads
  back to `<common>` and whose `gitdir` — git's own record, kept where the
  sandbox cannot write — names this worktree's `.git`. A primary checkout's
  `.git` directory must be the common dir itself.
- With the repository known (`status_in`, `changes_in`, `ignored_in`; the
  daemon always knows it), `<common>` must be that repository's common dir, so
  a forgery assembled elsewhere is refused. The path-only methods run the same
  structural checks with no anchor, and say so.
- git then runs with explicit `--git-dir` and `--work-tree`, so `<wt>/.git` is
  never consulted, plus `-c core.fsmonitor=false -c core.hooksPath=/dev/null
  -c protocol.allow=never` and a few more (`HARDENING` in `worktree.rs`),
  `--ignore-submodules=all` (a submodule's status is read through *its* `.git`,
  in the worktree), and `--no-ext-diff --no-textconv` on the diff.

Refs passed to git (`add_worktree`'s branch and base, `changes`'s base) may not
start with `-`, and positional arguments follow `--end-of-options` (git 2.24,
below `MIN_GIT_VERSION`).

## Status sampling is ephemeral

`Status` is a sample, refreshed on a debounce and **never persisted as truth**.
`parse_status_v2` takes `sampled_ms` as a parameter rather than reading the clock,
so the parser stays pure and the caller owns the one notion of "now" — the same
discipline as the rails, for the same reason.

`parse_worktree_list` skips the **bare** stanza: that entry is the repository
itself rather than a worktree, and listing it as one would make the primary
checkout look removable. That is a rail enforced in the parser, which is the
right place for it.

## What "changed" means, and why it is not `Status`

`Changes` answers a different question from `Status`, and the two must not be
confused because they are consulted by different things for opposite purposes.
`Status` exists to decide **whether a worktree may be deleted**. `Changes` exists
to decide **whether an agent has done anything worth looking at** — it is what
`}` and `{` traverse, and what the sidebar's `±` marker draws.

The definition is a union of two things, and both halves are argued from the
user's question rather than from what is cheap to ask git:

1. **Uncommitted work**, counting modified, staged, untracked and conflicted
   paths together. Untracked counts for the reason rail 2 counts it: a file an
   agent has only just written is the most interesting thing it could have done,
   and no commit-based measure can see it.
2. **Commits this worktree added**, counted against the ref it was branched from
   — `Origin::CreatedByArtm::from_ref`, which the caller supplies because only
   the caller recorded it. An agent that finished its task and committed has
   done *more* work than one with a dirty tree, and its tree is clean by every
   uncommitted measure. This is deliberately **not** `has_unpushed_work`: that
   asks whether committed work exists nowhere else, which is the right question
   before a deletion and the wrong one here, because an agent whose branch is
   pushed has still done the work.

Two things deliberately do **not** count. A **stash** is work somebody chose to
put aside, and `}` sending you to it would be answering a question nobody
asked. Being **behind** the base ref is something the base did, not something
the agent did.

A base ref git cannot resolve — a branch somebody deleted, a worktree artm
adopted — falls back to "commits reachable from no remote" rather than failing.
The fallback is a worse answer than the range and a far better one than silence.

**Unknown is not clean.** `changes` returns a `Result`, and an error is an
*unknown*: a path that is not a repository, a worktree removed from under the
daemon, a `git` that is not installed. There is no `Changes::is_clean`, and
`Changes` cannot represent "not sampled" — the absence of a `Changes` is what
says that, so a caller cannot accidentally render no information as a clean
tree. Everything downstream of this crate carries the same distinction:
`artmd` omits an unsampled worktree from `WorktreeChanges` entirely, and the
client draws no marker for one.

### What a sample costs

Two subprocesses: `status --porcelain=v2 --untracked-files=normal` and
`rev-list --count`. Three differences from `status`, all about what a *poll* may
cost:

- `--branch` is dropped. The ahead/behind pair it computes is not the number
  this question wants.
- `--untracked-files=normal` replaces `=all`, so an untracked directory is one
  entry instead of being walked to its leaves. A `target/` nobody has ignored is
  the difference between one line and two hundred thousand. The removal rails
  keep `=all` because they must not lose a *file*; this is a magnitude for a
  sidebar, and a directory is a change either way.
- `stash list` is not run at all, because a stash is not a change by the
  definition above.

The consequence is that `uncommitted` is a count of porcelain *entries* rather
than of distinct paths: a path that is both staged and modified again counts
twice, and an untracked directory counts once however many files are in it.
Both are stated rather than fixed — this is a magnitude, and a number that is
occasionally one too high beats a parse that has to decide which half of `MM` to
believe.

### ENOENT from a spawn is ambiguous

`GitCli::exec` distinguishes a missing `git` binary from a missing working
directory, because the kernel does not: both arrive as `ErrorKind::NotFound`.
Naming the wrong one sends somebody to install a git they already have. The
directory case is routine now that a worktree's status is polled — a removal
between a poll being scheduled and the fork is exactly it — so the message
checks which of the two is actually absent.

## ADR-0009 — track what we made, report the rest; redirect, don't link

**Decision and stance.** artm tracks only what it **created** or was explicitly
**told to manage**, and **reports** everything else.

An agent's `.claude` directory is memory, not garbage. `~/.cache/uv` belongs to
uv. Deleting either because it looked big would be worse than leaving the disk
full. In this crate that principle is `Origin`: an adopted or primary worktree is
visible to artm and acted on only when a user says so explicitly.

**Sharing is by redirection.** Point a tool at a shared store with its own
environment variable: it keeps its own locking, nothing on the filesystem is
tricked, and unsetting the variable undoes it. Symlink and hardlink strategies
are **opt-in**, because a tool that writes in place will corrupt the donor.
Overlay and bind mounts as a *sharing* mechanism are **out of scope**: a
multiplexer should not be arranging for two runs to write the same files through
different views of them.

> **The redirect half has its subject back, and one of its reasons was wrong.**
>
> This note used to say the redirect-don't-link half had lost its subject when
> the cache layer was deleted with `artm-agent`
> ([ADR-0032](../../SPEC.md#adr-0032--drop-the-cache-layer)). It has one again.
> [the deferred ephemeral root](../../SPEC.md#considered-and-deferred-the-ephemeral-root) gives a run an
> **ephemeral root**, which means an ephemeral `$HOME`, which means every run
> re-downloads the cargo registry, the npm cache and the wheels unless something
> points those tools at a store that survives. **This paragraph is that
> something**: `CARGO_HOME` and its peers are redirected by environment
> variable, the tool keeps its own locking, nothing is tricked, and unsetting the
> variable undoes it. That is a redirection decision and not a cache subsystem,
> which is exactly the distinction ADR-0032 drew when it deleted one and kept the
> other.
>
> The out-of-scope sentence also carried a claim that expired: it said overlayfs
> and bind mounts *"need privileges"*. Unprivileged overlay mounting inside a
> user namespace landed in **Linux 5.11** and `bwrap` exposed it in **0.11.0**,
> so an ephemeral root would use an overlay and needs no privilege artm does not have. What
> survives of the sentence is the narrower claim above, which was always the real
> argument: an overlay used to **isolate** a run is sound, and an overlay used to
> **share** state between runs is two writers behind one view. Those are
> different mechanisms wearing one word, and conflating them is how the original
> sentence came to forbid something useful.

## Reconciliation

A worktree artm believes in may not be a worktree git believes in.
`Reconciliation` is how the difference is named rather than papered over: artm's
record and `git worktree list` are compared, and a disagreement is reported to
the caller instead of being resolved by assuming one side. Rule 7 above exists
for the same reason — a path git does not know about is not removable, whatever
artm's own bookkeeping says.

---

## Open decisions

- **Both halves have a consumer, and only one has ever run.** Creation is
  called by `artmd`'s `SpawnHarness` and by `artm-agent`'s startup; removal is
  called by `artm worktree rm`, which samples a status, runs `check_removable`,
  runs the `worktree.pre_remove` hook and then calls `remove_worktree`. Every
  test of that sequence drives a scripted backend, so no rail has yet refused a
  removal a person asked for. **Automatic pruning has no caller at all and is
  not planned**: artm removes a worktree because somebody asked, which is
  [artmd's decision](../artmd/SPEC.md#worktrees-and-the-one-destructive-thing-this-daemon-does)
  and the reason `min_age_ms` and the `explicit` flag are the rails nobody
  exercises.
- **The removal path is not integration-tested.** `tests/git_cli.rs` covers
  `version`, `list_worktrees`, `status`, `add_worktree`, `remove_worktree` and
  `prune` against real scratch repositories, but the rails and the backend have
  never been exercised *together*: no test builds a `RemovalContext` from a
  `Status` that `GitCli` actually parsed and then performs the removal. That join
  is where a mismatch between what the rails expect and what the parser produces
  would hide, and it is the most valuable test this crate does not have.
- **`parse_status_v2` does not read lock state.** It is sampled separately, and
  rule 5 depends on it, so the two must be assembled by a caller that does not
  exist yet.
- ~~**`crates/artm-worktree/src/lib.rs` has an unresolved intra-doc link** to
  `Origin`.~~ **Closed.** `lib.rs` re-exports `Origin` from `worktree`, so the
  link resolves and the docs gate passes; no module path was needed in the end.
