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

---

# 1. The profile

A `SandboxProfile` is built once per run and then read only. It is built around
the two paths a run must be able to write:

- **the worktree** — the git worktree from `artm-worktree`, where the run's
  actual work happens;
- **the run directory** — where `artm-shell`'s `ShellPlan::prepare` writes the rc
  file and creates the control FIFO, and where turn scripts and spill logs
  accumulate. The shell *inside* the sandbox writes to that FIFO on every turn,
  so it is writable of necessity rather than convenience.

Rule 2 says those two are the only writable places; rule 3 says they must
actually be writable. Between them, "what can this run damage?" has a two-line
answer, and that is the property the whole profile model exists to produce.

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
`$run_dir/home`, which dies with the run. The caller creates that directory;
`SandboxProfile::scratch_home` names it, because a missing one is a failed
*launch* rather than a failed command.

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
name that reads as a credential cannot be allow-listed at all (rule 6) — a
prefix and fragment match covering `*_TOKEN`, `*SECRET*`, `AWS_*`, `GITHUB_*`,
`ANTHROPIC_*`, `SSH_*` and the rest. `SSH_AUTH_SOCK` is in scope deliberately: it
is not a secret itself, it is a handle to every key the agent holds.

---

# 2. The rails

Twelve numbered rules. Each variant of `Refusal` is one of them, `check_profile`
is a pure function of the profile plus whatever the caller observed, and **all**
applicable refusals come back together. The vocabulary deliberately mirrors
`artm-worktree`'s `Refusal` — `UnsafePath`, `UnsafeTraversal`, a `reason` string
that says what to do — so the two crates read as one system.

A profile may be built only when none of these apply:

1. **A bind path that cannot be reasoned about** — empty, relative, or
   containing `..`. A bind is resolved in two namespaces and a relative path
   means something different in each. A *writable* bind additionally needs three
   path components, the same floor `artm-worktree` and the cache rails use.
2. **A writable bind that escapes the run** — read-write or device, landing
   outside the worktree and the run directory.
3. **The worktree or the run directory not bound writable.** A run that cannot
   write its worktree can do nothing; a run that cannot write its run directory
   cannot report a turn's exit status.
4. **A bind that would expose credentials**, at *any* mode. A read-only bind of
   `~/.ssh` leaks the key just as completely as a writable one. The check is
   bidirectional for the named credential paths — binding `~/.config` exposes
   `~/.config/gh` — and one-directional for `$HOME` itself, so that a worktree
   *under* `$HOME` stays perfectly ordinary while `$HOME`, `/home` and `/` do
   not.
5. **The parent's whole environment.**
6. **An allow-listed variable whose name says it is a credential.**
7. **A symlink or an unexpected device boundary**, for writable binds. An
   *unobserved* writable bind is refused too: it is precisely the one whose
   symlink nobody checked. Read-only binds are exempt, which is a real
   limitation and is named as one in the README.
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

- **Seccomp is not used.** `--seccomp` takes a compiled BPF program on an fd;
  producing one needs either a C library or a syscall-table-shaped pile of Rust.
  The dependency ceiling says no for now. The gap is worth naming: without it a
  sandboxed command can call any syscall its uid allows.
- **No uid or gid mapping.** The command runs as the user inside as well as out.
  `--unshare-user` without `--uid`/`--gid` is deliberate: mapping to a different
  uid would make every file the run creates in the worktree unreadable to the
  user afterwards, which is the opposite of useful. It does mean the command can
  signal the user's other processes — see ADR-0016.
- **Masking a single file is a `/dev/null` bind.** `bwrap` has no file-mask
  primitive. The idiom works (the source resolves in the host namespace), but a
  masked file reads as an empty character device rather than being absent, and
  something may notice.
- **Read-only binds are not checked for symlinks** (rule 7 covers writable binds
  only), so a read-only bind of a symlink is followed by `bwrap` rather than
  refused. Pinned as a known limitation by
  `a_read_only_bind_of_a_symlink_is_followed_by_bwrap_not_refused` rather than
  asserted away.
- **The sandbox does not yet appear in the configuration schema.** `artm-config`
  owns that file and this crate's profile types are `serde`-derived in
  anticipation; wiring is a follow-up in that crate.
