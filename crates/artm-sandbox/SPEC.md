# artm-sandbox — specification

**Status: to-be.** Ephemeral per-run isolation: the bubblewrap argv builder, the
numbered rails in front of it, and the backends behind it. For what exists
today, see [README.md](README.md).

## Scope and stance

`artm-shell`'s module documentation states the problem this crate exists to
solve, and it is worth repeating verbatim because everything below follows from
it:

> There is no security boundary between a command and its framing — the command
> **is** the shell, and can forge any mark it likes. The boundary is the sandbox,
> around both.

artm is now the harness. It calls a model provider, gets a structured turn
decision, and runs the resulting command itself in a bash shell it framed. The
command text is written by a language model; the shell it runs in is shared with
a human; the framing marks are bytes in that shell's own output stream. None of
those is a security boundary and none of them pretends to be. This crate is the
one that is.

Four ideas run through it:

1. **The argv builder is a pure function.** A profile of declarative data plus a
   snapshot of the parent environment goes in; a complete `bwrap` argument list
   comes out. No I/O, no spawning, no clock, no environment read. That is not
   stylistic: it is what makes the exact argv assertable, and the argv is the
   whole of what the isolation *is*.
2. **A profile that would expose something it must not is refused**, by the same
   discipline the workspace applies to destructive operations — pure function of
   observed state, all refusals at once, each naming its rule.
3. **Isolation degrades honestly or not at all.** Bubblewrap is absent on some
   machines and forbidden by the kernel on others. The crate probes, gates the
   version, and reports what is missing by name. The fallback cannot be
   constructed without a reason string.
4. **The environment is allow-listed, never inherited.** The daemon's
   environment holds the provider API key.

### What this crate is not

It is not a security product and does not claim to defeat a determined attacker
with a kernel exploit. It is a **blast radius**: a command that goes wrong — and
a model-written command goes wrong often — cannot write outside the worktree,
cannot read the user's credentials, and cannot reach the network unless the run
was granted it. Those three properties are worth having and are achievable with
an unprivileged user namespace. Claims beyond them would be dishonest.

[layered enforcement](#layered-enforcement) adds two
clauses to that list and no new claim of kind: the command also cannot call a
syscall from the catastrophic set, and cannot signal processes outside its own
domain. Both are still blast-radius properties. A larger radius is what three
mechanisms buy; a different *kind* of guarantee is not.

---

# 1. The profile

A `SandboxProfile` is built once per run and then read only. It is built around
the worktree and the run directory, and the run may write exactly three trees:

- **the worktree** — the git worktree from `artm-worktree`, where the run's
  actual work happens;
- **`$run_dir/shell`** (`SandboxProfile::shell_dir`) — where `artm-shell`'s
  `ShellPlan::prepare` writes the rc file and creates the control FIFO, and
  where turn scripts and spill logs accumulate. The shell *inside* the sandbox
  writes to that FIFO on every turn, so it is writable of necessity rather than
  convenience;
- **`$run_dir/home`** (`SandboxProfile::scratch_home`) — the run's `$HOME`.

**The run directory itself is not mounted.** It holds artm's own record of the
run — `run.json`, which names the worktree a resume mounts read-write, and
`conversation.jsonl`, which a resume replays as history — and a run that could
rewrite either could name `$HOME` as its next worktree or forge an approval into
its own past (review finding C3, 2026-12-26). `bwrap` creates the intermediate
directories for the two nested binds on its own private root, so a write to
`$run_dir/run.json` from inside lands there and dies with the sandbox; the
host's file is untouched, which
`the_run_directory_itself_is_out_of_reach_and_only_home_and_shell_are_writable`
measures. Because `$run_dir/shell` is still writable from inside, every file the
host creates there is created without following a planted symlink — see
`artm-shell`'s `spill.rs`.

Rule 2 says those three are the only writable places; rule 3 says they must
actually be writable. Between them, "what can this run damage?" has a
three-line answer, and that is the property the whole profile model exists to
produce.

## What the default profile binds

Read-only, and every one of them optional: `/nix`, `/usr`, `/bin`, `/sbin`,
`/lib`, `/lib64`, `/opt`, `/run/current-system`, `/run/opengl-driver`. No two
Linux installations agree on this list — `/nix` is a NixOS machine, `/lib64` a
glibc multilib one — and a profile that refused to start because `/opt` was
absent would be useless. `--ro-bind-try` is the spelling for exactly this.

`/etc` is **not** bound wholesale. It is named entry by entry: `passwd`, `group`,
`nsswitch.conf`, `resolv.conf`, `hosts`, `localtime`, `ssl`, `pki`,
`ca-certificates`, `static`. The alternative — bind `/etc` and mask what must not
be seen — puts `/etc/ssh`'s host private keys and `/etc/shadow`'s hashes one
editing mistake away from being readable. It also means rule 4 and the default
profile would contradict each other, which is a design smell with a test name:
`the_default_profile_passes_its_own_rails`.

`$HOME` is not bound at all. Credentials live there, and the whole of rule 4
exists to keep it out. Tools that insist on writing to `$HOME` get
`$run_dir/home`, which dies with the run. The caller creates that directory and
`$run_dir/shell` (`artm-run`'s `prepare_run_dir` does both);
`SandboxProfile::scratch_home` and `SandboxProfile::shell_dir` name them,
because a missing bind source is a failed *launch* rather than a failed command.

`/dev` is a fresh minimal devtmpfs, `/proc` is mounted, `/tmp` is a private
tmpfs. The private `/tmp` matters more than it looks: a shared one is the
commonest way for one run to see another's leftovers, and "ephemeral per-run
isolation" is this crate's entire job description.

Network **off** by default. A run that fetches dependencies needs it on, and
that is the user's call to make per run, not artm's to make silently.

## Environment

An allow-list, never inheritance. The default list is `PATH`, `TERM`,
`COLORTERM`, `LANG`, `LC_ALL`, `LC_CTYPE`, `TZ`, plus `HOME` and `TMPDIR` set to
fixed values. Every one of those is about rendering text or finding a program;
none is a credential; the list is short enough to audit by eye, which is the
point.

The parent's whole environment is refused rather than ignored (rule 5), and a
name that reads as a credential can be neither allow-listed nor set to an
explicit value (rule 6) — a value written into a profile is a credential in
plain text in a config file, which is worse than one passed through. The match is a
prefix and fragment match covering `*_TOKEN`, `*SECRET*`, `AWS_*`, `GITHUB_*`,
`ANTHROPIC_*`, `SSH_*` and the rest. `SSH_AUTH_SOCK` is in scope deliberately: it
is not a secret itself, it is a handle to every key the agent holds.

---

# 2. The rails

Twelve numbered rules implemented, and **two more specified** — rules 13 and 14
belong to [the deferred ephemeral root](#the-ephemeral-root-deferred) and are listed there rather
than below, because a rail for a root that does not exist yet would read as
enforced. Each variant of `Refusal` is one of them, `check_profile` is a pure
function of the profile plus whatever the caller observed, and **all** applicable
refusals come back together. The vocabulary deliberately mirrors
`artm-worktree`'s `Refusal` — `UnsafePath`, `UnsafeTraversal`, a `reason` string
that says what to do — so the two crates read as one system.

A profile may be built only when none of these apply:

1. **A bind path that cannot be reasoned about** — empty, relative, or
   containing `..`. A bind is resolved in two namespaces and a relative path
   means something different in each. A *writable* bind additionally needs three
   path components, the same floor `artm-worktree` and the cache rails use.
2. **A writable bind that escapes the run** — read-write or device, landing
   outside the worktree, the scratch home and the shell directory. That
   includes the run directory itself. It also covers the two host trees a
   *policy* rather than a bind can share: `TmpPolicy::HostTmp` and
   `DevPolicy::HostDev` are refused (`Refusal::HostShared`) unless the caller
   names them in `ProfileContext::with_host_shares` — the profile asks, the
   caller allows, and only both together are an explicit opt-out.
3. **The worktree, the scratch home or the shell directory not bound
   writable.** A run that cannot write its worktree can do nothing; a run that
   cannot write its shell directory cannot report a turn's exit status.
4. **A bind that would expose credentials**, at *any* mode. A read-only bind of
   `~/.ssh` leaks the key just as completely as a writable one. The check is
   bidirectional for the named credential paths — binding `~/.config` exposes
   `~/.config/gh` — and one-directional for `$HOME` itself, so that a worktree
   *under* `$HOME` stays perfectly ordinary while `$HOME`, `/home` and `/` do
   not. Every bind source is checked as named **and as resolved** when the
   caller observed it (`PathFacts::resolved`, filled in by
   `PathFacts::observe_binds` for every bind, read-only ones included), because
   `bwrap` follows a symlink at a bind source: `/opt/innocent -> ~/.ssh` is
   refused for what it is. The `$HOME` clauses only run when the caller passes
   the real `$HOME`; `artm-run`'s `plan_shell` does, canonicalised.
5. **The parent's whole environment.**
6. **An allow-listed or explicitly set variable whose name says it is a
   credential.** Both arms: `env.pass` and `env.set`. There is no sanctioned way
   to hand a run a credential yet, and the refusal says so rather than pointing
   at an arm it would refuse too.
7. **A symlink or an unexpected device boundary**, for writable binds. An
   *unobserved* writable bind is refused too: it is precisely the one whose
   symlink nobody checked. Read-only binds are exempt from this rule — a
   read-only symlink is followed — but not from rule 4, which judges them by
   their resolved path.
8. **A mask over the run's own directories.**
9. **A PID namespace artm cannot supervise through.** See ADR-0016.
10. **`--new-session` for a shell on a pty.** It calls `setsid`, which drops the
    controlling terminal the pty just gave the shell.
11. **No command.**
12. **Two mounts on one destination**, where the later would silently win.

All of them report together because a profile is edited by hand, and discovering
the next problem by launching again is how people end up reaching for `--force`.
There is no `--force` here.

## Why rule 10 exists, and what it costs

`--new-session` is bubblewrap's own recommendation, and it defends against a
real attack: a process with a writable tty fd can push characters into its
terminal's input queue with `TIOCSTI`, so a sandboxed command could type at the
user's shell. Using it is nevertheless wrong for artm's shell, because `setsid`
also detaches the process from the controlling terminal — and the controlling
terminal is the mechanism artm-shell's whole design rests on: job control, the
INTR character, `tcgetpgrp`, the human lease on the middle pane.

The trade is acceptable today because `TIOCSTI` is disabled by default on Linux
6.2 and later (`dev.tty.legacy_tiocsti`, measured `0` on the development
machine). If artm ever needs to run on a kernel where it is enabled, the answer
is to refuse to attach a sandboxed shell to the user's own terminal, not to
turn on `--new-session` and lose the shell's job control. One-shot sandboxes off
a pty set `on_pty = false` and may use it freely.

---

# 3. The argv

## ADR-0016 — share the PID namespace; do not unshare it by default

**Status: accepted.**

**Decision.** The default profile does **not** pass `--unshare-pid`. A private
PID namespace is available as `PidPolicy::Isolated`, and rule 9 refuses it unless
the profile also selects `Supervision::InBand`.

**Problem.** `artm-pty::PtySupervisor` offers three things the shell harness
depends on, and all three speak host pids:

- `foreground_pgrp` — `tcgetpgrp` on the pty, which is how artm-shell tells "a
  command is running" from "the shell is sitting at a prompt" without trusting
  the byte stream;
- `signal_pgrp` — signals one process group on the pty, which is how a command
  is interrupted *without* killing the shell and every turn's accumulated state
  with it;
- `watch_pid` — a pidfd for a pid artm did not spawn, which is how a detached
  job's completion becomes an ordinary readable fd. Its documentation already
  says it returns `Unsupported` "where the pid is not visible, which is what
  happens if the sandbox was built with its own PID namespace". That sentence is
  the coupling this ADR resolves.

Measured against bubblewrap 0.13.1 (`a_private_pid_namespace_renumbers_the_shell_and_a_shared_one_does_not`):
with a shared namespace the shell reports `$$` in the thousands, a host pid;
with `--unshare-pid` it reports **2**. So under `--unshare-pid`:

- `AgentShell` compares `sup.pid(handle)` — the host pid of `bwrap` — with
  `foreground_pgrp`. They can never be equal, so "the shell is at a prompt" is
  never detected and the guard that refuses to signal the shell's own group
  never fires.
- The pgids a detached job reports over the control FIFO are namespace-local
  small integers. Passing one to a host `kill` would signal *some other process
  on the machine*, chosen by numeric coincidence. This is not a degradation; it
  is a mechanism for artm to kill the user's unrelated work.

**Options.**

1. **Share the PID namespace.** Everything above keeps working as written. The
   cost: the command can see the host process table through `/proc` and can
   signal any process its uid owns — which, since it already runs as the user,
   it could do anyway.
2. **Unshare it and supervise in band.** Replace `tcgetpgrp` with the shell's own
   framing marks, which already arrive over the control FIFO, and replace
   `signal_pgrp` with the terminal's INTR character written to the pty master.
   The line discipline signals the foreground group it recorded, which works
   across the namespace boundary because the kernel holds a `struct pid` rather
   than a number. The cost: the ladder's last rung is gone. There is no way to
   `SIGKILL` just the runaway command; the choice becomes "keep waiting" or
   "tear down the sandbox", and tearing it down costs the run's shell state,
   which is the thing artm exists to preserve.
3. **Unshare it and give artm a pid translation mechanism** — a helper inside the
   sandbox, or `/proc/<host-pid>/status`'s `NSpid` line. Both are real; both are
   substantially more machinery than the isolation buys.

**Decision and why.** Option 1 for the default, option 2 as a supported
configuration the rails enforce, option 3 not now.

A private PID namespace protects against a command enumerating and signalling
processes. The command already runs as the user's own uid: it can signal the
user's processes whether or not artm sandboxes it, and the only way to change
that is a different uid, which needs privileges a multiplexer should not have.
So the isolation gained is small and partly illusory, while the supervision lost
is the difference between "interrupt the command" and "destroy the run". When a
sandbox feature and the product's core mechanism are in tension, and the feature
buys little, the feature loses.

What the crate must do rather than quietly picking a side: `PidPolicy::Isolated`
exists, it is honest about what it requires, and rule 9 makes the requirement
unskippable. `SandboxProfile::host_pids_visible()` is the predicate the run loop
branches on, so no caller has to re-derive this reasoning from the flag.

**Amended by [layered enforcement](#layered-enforcement),
and the decision is unchanged.** This ADR's central concession is the sentence
*"it can signal the user's processes whether or not artm sandboxes it, and the
only way to change that is a different uid, which needs privileges a multiplexer
should not have."* **There is a third way, and it is unprivileged:** Landlock
ABI 6 scoping (`LANDLOCK_SCOPE_SIGNAL`) refuses signals to processes outside the
domain, in the kernel, with no uid mapping and no PID namespace. The same layer
scopes abstract unix sockets.

So the trade this ADR recorded has become cheaper than when it was made: artm
keeps the host PIDs its supervision depends on — `foreground_pgrp`,
`signal_pgrp`, `watch_pid` all still speak host pids and all still work — and
**separately** loses the ability to signal outward. The isolation this ADR
called "small and partly illusory" is now obtainable without paying for it in
supervision, which is the outcome option 3 was reaching for and judged "more
machinery than the isolation buys". It was, through a PID translation
mechanism. It is not, through the kernel.

Two things do **not** change. The command still sees the host process table
through `/proc`, because scoping bounds signalling rather than visibility; and
rule 9 still governs `PidPolicy::Isolated`, because nothing here makes a private
PID namespace compatible with out-of-band supervision.

## Layered enforcement

**Status: required by
[ADR-0039](../../SPEC.md#adr-0039--how-a-run-is-isolated-and-who-applies-what),
not yet implemented** — this section states what the crate must do;
[README.md](README.md) states what it does. This is not a decision of its own:
the decision is which layer applies what, which is ADR-0039's, and what follows
is the part that belongs to whoever writes the filter.

It was briefly numbered ADR-0017, which was a mistake twice over — the subject
was one quarter of a decision rather than a decision, and 0017 was **already
taken** by `artm-provider`, cited from its own source, while the root index
listed it as free. Both are fixed; the number is back with its owner.

**Seccomp is no longer blocked, and the reason it was is gone.** This crate's
open decisions said seccomp needs "either a C library or a syscall-table-shaped
pile of Rust. The dependency ceiling says no for now." Both halves expired:
the ceiling was retired by
[ADR-0034](../../SPEC.md#adr-0034--retire-the-zero-c-invariant-and-the-dependency-ceiling),
and `seccompiler` (rust-vmm) builds filters in pure Rust with **zero transitive
dependencies** — measured by adding it and reverting: exactly one new
`Cargo.lock` entry, and `scripts/check-dup-lock.sh` still passes. It requires no
`unsafe` of the caller, which is why it does not touch the one thing this
workspace guards hardest.

`bwrap` takes the filter on a descriptor — `--seccomp FD` and, repeatable,
`--add-seccomp-fd FD`. So artm builds BPF in safe Rust and *bubblewrap installs
it*. No new `unsafe`, no second `pre_exec`, and the setuid question stays inside
the binary a distribution audits, exactly as
[ADR-0006](../artm-worktree/SPEC.md#adr-0006--go-through-the-git-binary)'s
argument runs for `git`.

### The filter is a denylist, and that is a decision

A default-deny allowlist is the stronger shape and the wrong one here. The
workload is open-ended by construction: a model-written command runs compilers,
package managers and test runners, so an allowlist is a permanent maintenance
treadmill against a set nobody can enumerate — and the failure mode of getting
it wrong is a toolchain that breaks for a reason no user can diagnose.

So this crate denies explicitly: a named set that is catastrophic and
unrecoverable, everything else permitted. Worth noting honestly that the
widely-deployed container default is built the other way — an allowlist with an
`EPERM` default action, usually *described* by the few dozen syscalls it ends up
refusing. The reason artm does not copy it is not that the shape is wrong but
that the list is maintained by people who can enumerate their workload, and this
crate cannot. A denylist states what artm is confident about; an allowlist would
state what artm is confident *nobody needs*, which is a claim this crate is not
in a position to make.

The denied set, with the reason it is denied rather than the name alone:

- `keyctl`, `add_key`, `request_key` — the kernel keyring is a credential store
  this crate exists to keep a command away from.
- `bpf`, `perf_event_open` — load-and-observe primitives; either makes the rest
  of the filter negotiable.
- `mount` family, `pivot_root`, `kexec_*` — a command that can remount has left
  the blast radius this crate claims.
- `ptrace`, `process_vm_readv`, `process_vm_writev` — reach into another process
  of the user's. **Deliberately denied**, which costs a legitimate `gdb` or
  `strace` the agent might reasonably want. A profile that needs them says so
  and the rails record it; the default refuses, because the default runs a
  command nobody read.
- `userfaultfd` — turns a page fault into an attacker-schedulable event.
- **`io_uring_setup` — and this one is the whole filter's credibility.**
  Operations submitted through a ring are not syscalls, so a filter denying
  `openat` can be walked straight past by anything that obtains a ring. A
  seccomp filter that does not deny `io_uring_setup` is decorative against
  anything that knows it is there.

### Two filters, because the right refusal differs

`--add-seccomp-fd` is repeatable, so the crate installs two:

- **`KILL_PROCESS`** for the catastrophic set. The kernel kills the process and
  artm reads an exit status *out of band*. That is a `Certain` fact in
  [`Confidence`](../artm-core/SPEC.md#task-state)'s sense.
- **`ERRNO(EPERM)`** where graceful degradation is plausibly the correct
  behaviour, so a tool that probes for a capability finds it absent and carries
  on.

The default is `KILL_PROCESS`, and the reason is this project's stance rather
than a security argument: under `ERRNO`, the evidence that a syscall was refused
is *the command's own error message*, which is model-adjacent text and the least
trustworthy class of evidence artm handles. Under `KILL_PROCESS` the evidence is
a status artm observed. **Prefer the refusal artm can report as a fact.**

### Architecture is a correctness requirement, not a port

A filter built for one architecture does not constrain another, and on x86-64
the x32 ABI is the classic bypass when `AUDIT_ARCH` is not pinned. This
workspace ships `x86_64-linux` and `aarch64-linux`, so the filter must be built
for both and the ABI pinned explicitly. This is a promise to the kernel in the
same sense the wire format is a promise to another process, so it belongs in a
**golden byte test** — see
[the testing strategy](../../SPEC.md#testing-strategy).

### Landlock: the agent restricts itself

Landlock is in-kernel, unprivileged, path-based, inherited across `fork` **and**
`execve`, and cannot be undone. Three placements were considered:

1. **A second `pre_exec`.** Rejected. It would take the workspace's audited
   `unsafe` surface from one block to two, in a post-`fork` context where
   allocation is forbidden and the crate allocates.
2. **A re-exec stub** (`artm sandbox-exec` restricts itself, then `execve`s the
   command). Buys per-command domains; costs a verb and an argv-handoff
   specification.
3. **The agent restricts itself once, before its first spawn.** Chosen.
   Inheritance does the rest: `bwrap`, the framed `bash`, and every command the
   model dispatches are inside the domain. It is ordinary safe Rust in `main`,
   needs no stub and no `unsafe`.

Option 3 restricts the agent process too, and that is a feature rather than a
cost: `artm-agent` holds one model, one conversation, one worktree and one
sandbox, and has no business touching anything else either. The options
**compose** — nested Landlock domains only ever intersect — so option 2 remains
available later to narrow a single command without re-arguing this.

**The ordering rule option 3 creates.** Landlock is evaluated at `open` time and
already-open descriptors keep working, so the agent's startup sequence is
load-bearing:

> load config → open the daemon socket → read the credential → **restrict self**
> → spawn runs

Restrict earlier and the agent cannot reach its own configuration; restrict later
and a command has already run unconstrained. One consequence is normative rather
than incidental: a credential must be **held for the run's life**, because a
later re-read from disk would be refused. That agrees with
[ADR-0021](../artm-config/SPEC.md#adr-0021--a-credential-is-a-reference-never-a-value)
rather than straining it — the reference is resolved once, and what is kept is
the value, redacted in `Debug`. [artm-agent's spec](../artm-agent/SPEC.md) owns
the sequence.

### Degrade on a floor, not best-effort

ABI versions differ per kernel and distributions backport, so the kernel's own
documentation and `landlock(7)` both say to **query the ABI at runtime** rather
than infer it from a version number. This crate therefore:

- queries the ABI, never a kernel version;
- requires a **floor**, and above the floor applies what the host supports;
- below the floor returns `Error::Unsupported` naming the ABI it found and the
  one it needs, which `Requirement` turns into a refused run or a
  `NullSandbox`-with-a-reason.

Best-effort-and-continue is the wrong default here for the same reason
`NullSandbox` cannot be constructed without a reason string: a sandbox that
quietly enforces less than it claims is worse than one that is honestly absent.

What the layers buy, so the floor can be argued rather than picked:

| ABI | Buys |
|---|---|
| 1–3 | filesystem rules, `refer` across directories, `truncate` |
| 4 | **TCP `bind`/`connect` allow-listing** — finer than `Network`'s all-or-nothing `--unshare-net` |
| 5 | `ioctl` on device files |
| **6** | **scoping: signals and abstract unix sockets** — see ADR-0016 below, whose central cost this closes |

### What this does not claim

Three mechanisms do not make this a security product, and
[*What this crate is not*](#what-this-crate-is-not) still governs. What changes
is the size of the blast radius, and the honest statement of it gains two
clauses: a command cannot write outside the worktree, cannot read the user's
credentials, cannot reach the network unless the run was granted it, **cannot
call a syscall from the catastrophic set, and cannot signal processes outside its
own domain**. The last of those was previously impossible without a uid mapping
this crate refuses.

## The ephemeral root, deferred

Specified, argued and **not scheduled**. It was ADR-0024 for a day; the argument
and the reason it lost its place are in
[ADR-0039 § Considered and deferred](../../SPEC.md#considered-and-deferred-the-ephemeral-root),
and its two rails are described there rather than numbered here — a rail that is
not enforced should not sit in a numbered list of rails that are.

What this crate keeps from it is one sentence, because it is about this crate's
own vocabulary: `TmpPolicy::PrivateTmpfs` says "ephemeral per-run isolation is
this crate's whole description", and of the four surfaces that would need to be
ephemeral for that to be true — `/tmp`, `$HOME`, the run directory, `/` — only
`/tmp` is. The others are reclaimed, or not reclaimed, by
[artmd](../artmd/SPEC.md#reclamation-which-is-currently-a-configured-policy-with-no-implementation).

## Two ordering rules that are not cosmetic

Both were measured against bubblewrap 0.13.1, and both are wrong by default if
the argument list is assumed to be a set.

**Mounts apply in argv order, so a parent must be mounted before its child.**
`--bind /tmp/x /tmp/x --tmpfs /tmp` loses the bind entirely, with no diagnostic
at all: the tmpfs lands on top of it. This is not hypothetical — a run directory
under `/tmp` is the obvious configuration, and it is what the integration tests
use. The builder therefore sorts every mount by destination depth, shallowest
first, stably within a depth, so a profile author never has to think about it and
a reordered profile produces a byte-identical argv.

**`--clearenv` must precede every `--setenv`.** Measured: with
`--setenv FOO inner --clearenv`, `FOO` is unset inside. The flag is an operation
in sequence, not a declaration that the environment starts empty.

Neither of these can be caught by a type system or by a unit test on the
profile. They are caught by pinning the argv, which is why
`tests/golden_argv.rs` exists: *"golden byte tests for anything whose encoding
is a promise to another process"*. An argv is one.

The command is appended after a literal `--` (support verified against 0.13.1
rather than assumed), so a command whose first word looks like a flag cannot be
misparsed.

---

# 4. The backends

## Shelling out to `bwrap`, not reimplementing it

The same decision `artm-worktree` made about `git` in ADR-0006, for the same
reasons, and it needs no new dependency: bubblewrap's argument list *is* the
specification for what artm wants, every invocation is one a user can retype,
and reimplementing `clone3` plus a mount sequence would mean maintaining a second
opinion about user namespaces. It also keeps the setuid question inside a binary
distributions audit, rather than inside artm.

## Probing, and degrading honestly

`BwrapSandbox::probe` reads `bwrap --version`, gates it against
`MIN_BWRAP_VERSION` (0.4.0, where `--die-with-parent` landed — without which an
*ephemeral* sandbox can outlive the daemon that made it), and checks the two
user-namespace sysctls. Each failure is an `Error::Unsupported` naming exactly
what is missing, because "sandboxing unavailable" is not an actionable sentence.

Layered enforcement and the ephemeral root add four facts to probe, and none of them is inferable
from a version number:

| Fact | How | Needed by |
|---|---|---|
| `--add-seccomp-fd` accepted | measured on the host, **not inferred from a version** — the floor for the repeatable form has not been established, and `MIN_BWRAP_VERSION` must not grow a guessed number | the two filters |
| Landlock ABI | the ABI query syscall, **never a kernel version** — distributions backport | the Landlock floor |
| unprivileged overlay permitted | probe; `bwrap` refuses where the kernel does | the ephemeral root, if ever |
| cgroup subtree delegated | a writable leaf exists | the cgroup bounds |

**These are host facts, so a run must not be the thing that asks.** They are
stable for the life of the machine, expensive enough to matter, and two runs
disagreeing about the same host is a bug with no good failure mode. The daemon
probes once and publishes — see
[the run's cgroup](../artmd/SPEC.md#the-runs-cgroup-and-the-host-probe)
— and this crate's `probe` remains the implementation plus the fallback for an
agent with no daemon to ask. Which of those two an agent may rely on is a
question the daemon's spec leaves open.

None of that *proves* a sandbox can be built. The only thing that proves it is
building one, which `BwrapSandbox::selftest` does and which is never called
implicitly, because it spawns a process.

`Requirement` is how a caller states its stance: `Required` (no sandbox, no run —
the right answer when the command comes from a model and the machine holds
anything the user cares about), `Preferred` (fall back and carry the reason),
`Disabled`. `NullSandbox` cannot be constructed without a reason string, so no
code path can quietly end up unsandboxed, and it still runs the rails: a profile
illegal under a real sandbox is illegal there too, or the fallback would silently
accept more than the real thing.

## Failures carry `bwrap`'s stderr

`Error::Subprocess { program, status, stderr }` was added to `artm-core` for
`git` and for `bwrap`. A failed bind produces exactly one useful sentence —
`bwrap: Can't find source path /nope: No such file or directory` — and folding
it into `Io` would throw away the only diagnosis there is. A **command** exiting
non-zero is not an error: that is the command's business, and it comes back in
`Captured`. The two are distinguished by the `bwrap: ` prefix on the stderr line,
which is `setup_failure`.

---

## Open decisions

- ~~**Seccomp is not used.**~~ **Decided by
  [layered enforcement](#layered-enforcement).** The entry
  said the dependency ceiling forbade it; the ceiling was retired and the pure-Rust
  option costs one lock package. What is open is implementation, not the decision.
- **No uid or gid mapping, and that still stands.** The command runs as the user
  inside as well as out. `--unshare-user` without `--uid`/`--gid` is deliberate:
  mapping to a different uid would make every file the run creates in the
  worktree unreadable to the user afterwards, which is the opposite of useful.
  **The consequence this entry used to carry has an answer now** — it said the
  command can therefore signal the user's other processes, and Landlock ABI 6
  scoping refuses that without a mapping. See ADR-0016's amendment.
- **Masking a single file is a `/dev/null` bind**, and `bwrap` has no file-mask
  primitive, so a masked file reads as an empty character device rather than
  being absent. Landlock makes this **unnecessary for the deny-read case**: a
  path simply has no read access and `open` is refused, with nothing for the
  command to notice. The bind idiom stays for the case where a file must *exist*
  and be empty, which is a different requirement.
- **A read-only bind of a symlink is followed by `bwrap`** (rule 7 covers
  writable binds only). Rule 4 now judges it by its resolved path when the
  caller observed it, so a link to a credential is refused, but that depends on
  the caller supplying `PathFacts` for read-only binds — `PathFacts::observe_binds`
  does, and a caller that passes none gets only the lexical check. A link to a
  harmless tree is followed, pinned by
  `a_read_only_bind_of_a_harmless_symlink_is_followed_by_bwrap`, and the path
  is resolved at planning time, so a link swapped between planning and launch
  is not seen. **Landlock closes this by construction rather than by rail**:
  it evaluates the resolved path at access time in the kernel, so there is no
  bind whose source must be observed first. The rail stays while a Landlock
  floor is not guaranteed, because a rule that only holds on new kernels is not
  a rule.
- **The sandbox does not yet appear in the configuration schema**, and the
  layers above enlarge what it owes. `artm-config` owns that file and this
  crate's profile types are `serde`-derived in anticipation. The keys the schema
  now needs a shape for: the seccomp profile selection and any
  per-profile additions, the Landlock floor ABI, the ephemeral-root policy, the
  per-mount tmpfs sizes of rule 14, and the per-run resource bounds of
  [the run's cgroup](../artmd/SPEC.md#the-runs-cgroup-and-the-host-probe).
  Wiring is a follow-up in that crate; the schema is where a user's "I need
  `ptrace` in this run" has to be sayable, since the filter denies it by default.
- **Where the Landlock floor sits is not settled.** ABI 6 is what the argument
  above wants, because scoping is the layer that closes ADR-0016's
  concession. Requiring 6 refuses older kernels a `bwrap`-only sandbox would
  have served. The options are a hard floor at 6, a hard floor at 1 with
  scoping applied when present, or two floors — one for `Requirement::Required`
  and a lower one for `Preferred`. Not decided here, because it is a question
  about which users artm turns away.
