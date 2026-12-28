# artm-sandbox

Ephemeral per-run isolation: the bubblewrap argv builder and its backends.

**Current state: decisions and argv complete, integration not.** The argv
builder, the profile model, the twelve numbered rails and both backends are
implemented and tested, and the real `bwrap` path has been exercised against
bubblewrap 0.13.1 on Linux 6.18. A caller exists now — `artm-agent` detects a
backend from `sandbox.profile` and builds a `LaunchSpec` for its own bash, and
`artm-run`'s `lifecycle` assembles the profile — but no profile has wrapped a
shell in anger, because that needs a model call and nothing has made one
outside a test. The design, the rules and ADR-0016 are in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `profile` | `SandboxProfile`, `Bind`, `Mask`, `EnvPolicy`, `Environment`, the policy enums | 7 |
| `rails` | `check_profile`, `Refusal` (12 rules), `ProfileContext`, `PathFacts` | 22 |
| `argv` | `build_argv`, `render_argv` | 13 |
| `backend` | `SandboxBackend`, `BwrapSandbox`, `NullSandbox`, `Probe`, `LaunchSpec`, `detect` | 9 |
| `tests/golden_argv.rs` | The exact argv for five profiles | 8 |
| `tests/real_bwrap.rs` | A real sandbox, `#[ignore]`d | 9 |
| `examples/dump-argv.rs` | Writes an argv to a file, for eyeballing | — |

66 tests passing by default, plus 10 ignored that spawn a real `bwrap` (measured 2026-12-26).

## What the tests pin down

**The rails get the heaviest coverage**, because they are what stands between a
model-written command and the user's credentials:

- `the_default_profile_passes_its_own_rails` — the design smell this catches is
  real: an earlier draft bound `/etc` wholesale and then had to refuse itself.
- `every_credential_path_is_refused_even_read_only`,
  `a_bind_above_a_credential_directory_is_refused_too`,
  `home_itself_is_refused_but_a_worktree_under_home_is_not`,
  `a_bind_above_home_is_refused_as_well`.
- `a_writable_bind_outside_the_worktree_and_run_dir_is_refused`,
  `the_worktree_must_be_writable`,
  `the_shell_directory_must_be_writable_because_the_shell_writes_its_fifo`,
  `binding_the_whole_run_directory_writable_is_refused`,
  `host_tmp_and_host_dev_are_refused_unless_explicitly_opted_out`.
- `an_api_key_cannot_be_allow_listed`,
  `inheriting_the_parent_environment_is_refused`.
- `a_writable_bind_that_is_a_symlink_or_crosses_a_device_is_refused`,
  `an_unobserved_writable_bind_is_refused_rather_than_assumed_safe`.
- `a_private_pid_namespace_is_refused_while_artm_supervises_through_host_pids`
  (ADR-0016), `new_session_is_refused_for_a_shell_on_a_pty`.
- `all_applicable_refusals_are_reported_together`,
  `every_refusal_explains_itself_and_names_its_rule`,
  `the_rails_are_a_pure_function_of_the_profile`.

**The argv is pinned**, because a `bwrap` argument list is a promise to another
process and two of its properties are invisible to the type system:
`the_default_run_profile_argv_is_pinned`,
`a_run_directory_under_tmp_is_bound_after_the_tmpfs_that_would_erase_it`,
`clearenv_precedes_every_setenv`,
`no_credential_from_the_parent_environment_appears_anywhere_in_the_argv`,
`the_pid_namespace_flag_appears_only_when_asked_for_with_in_band_supervision`,
`a_command_that_looks_like_a_flag_is_still_the_command`.

**The backends are tested for honesty**:
`a_missing_binary_reports_what_is_missing_rather_than_panicking`,
`a_required_sandbox_fails_the_run_while_a_preferred_one_falls_back_with_the_reason`,
`the_null_backend_cannot_exist_without_saying_why`,
`a_refused_profile_never_becomes_a_launch`,
`a_sandbox_setup_failure_is_distinguished_from_a_command_failure`.

**The real-`bwrap` suite** (`#[ignore]`d, run deliberately — it spawns
sandboxes) is what proves the argv means what this crate claims. Measured
passing against bubblewrap 0.13.1, Linux 6.18:
`the_worktree_is_writable_and_the_rest_of_the_filesystem_is_not`,
`the_users_home_directory_is_invisible_from_inside`,
`an_isolated_network_cannot_be_reached_and_a_shared_one_can_be_tried`,
`tmp_is_private_so_one_run_cannot_see_anothers_leftovers`,
`a_private_pid_namespace_renumbers_the_shell_and_a_shared_one_does_not`,
`a_failed_bind_comes_back_as_a_subprocess_error_carrying_bwraps_stderr`,
`the_selftest_proves_a_sandbox_can_actually_be_built`, and
`a_read_only_bind_of_a_symlink_is_followed_by_bwrap_not_refused` — which
documents a real limitation rather than asserting one away.

Run them the way the repository requires anything that forks to be run:

```sh
setsid timeout 180 cargo test -p artm-sandbox --test real_bwrap -- --ignored \
  >/tmp/artm-bwrap.log 2>&1 </dev/null
```

## Known gaps

- **Two of the four isolation layers are specified and unbuilt, and both are
  the self-applied ones.** What this crate contributes is `bwrap` flags:
  namespaces, mounts, the allow-listed environment. The cgroup bound beside it
  is built and lives in `artmd`, which is where it has to live — a process
  cannot be relied on to clean up after itself. What is missing is everything
  that acts on the calling thread, which is everything only `artm-agent` can
  apply.

  | Layer | Where | State |
  |---|---|---|
  | [the run's cgroup](../artmd/SPEC.md#the-runs-cgroup-and-the-host-probe) resource bound | `artmd` | **built** (2026-12-13) — no dependency, as measured |
  | [seccomp denylist](SPEC.md#layered-enforcement) | `artm-agent` | **next** — `seccompiler`, +1 lock package, measured |
  | [Landlock domain](SPEC.md#layered-enforcement) | `artm-agent` | after it — `landlock`, +4 and a `syn` duplicate the gate flags |
  | [the deferred ephemeral root](SPEC.md#the-ephemeral-root-deferred) ephemeral root | here | **deferred** — see the ADR for why it lost its place |

  Dependency cost was measured by adding both crates and reverting, not
  estimated. The ordering is the workspace's
  [minimality rule](../../SPEC.md#cross-cutting-rules).
- **No sandbox has wrapped a real agent shell.** `artm-agent` detects the
  backend and `artm-run`'s `lifecycle` builds the profile, so the path is
  assembled rather than hypothetical; what has never happened is the turn that
  would run inside it. `artmd` no longer depends on this crate at all — it forks
  a login shell and nothing else.
- **`artm-shell`'s `ShellPlan::prepare` does not create `$run_dir/home`.** The
  default profile binds it and `$run_dir/shell` read-write (the run directory
  itself is not mounted) and sets `HOME` to the former (see
  `SandboxProfile::scratch_home` and `SandboxProfile::shell_dir`); a missing
  bind source is a failed launch rather than a failed command. `artm-run`'s
  `prepare_run_dir` creates both; this crate does no I/O and cannot.
- **`watch_pid` is the supervision call that can still fail under this crate's
  own profile**, and the reason is a PID namespace rather than a missing
  implementation. The distinction matters because two earlier versions of this
  bullet got it wrong, and it is easy to get wrong: `foreground_pgrp`,
  `signal_pgrp` and `watch_pid` are *default* methods on
  `artm_pty::PtySupervisor`, and a default method's body returning
  `Error::Unsupported` says what an implementor that has not overridden it does
  — not what the real one does. `LinuxPtySupervisor` overrides all three
  (`tcgetpgrp`, `kill_process_group`, `pidfd_open`); `MockSupervisor` overrides
  the first two and leaves `watch_pid` on the default, because no test needs a
  pidfd for a process it did not spawn. So the live gap is narrow: `pidfd_open`
  on a pid an isolated PID namespace has made invisible returns `Unsupported` at
  run time, and a caller must fall back rather than conclude the job is dead.
  Rule 9 keeps that off the default path by refusing `PidPolicy::Isolated`
  outright unless `Supervision::InBand` was chosen instead — which is ADR-0016's
  resolution — so the untested case is exactly the in-band profile. Nothing in
  this crate calls these three yet, so nothing exercises that fallback.
- **No seccomp filter.** A sandboxed command may call any syscall its uid
  allows. `--seccomp` needs a compiled BPF program, which needs a dependency the
  ceiling does not allow yet. Named in SPEC.md under *Open decisions*.
- **No uid/gid mapping**, deliberately: the command runs as the user, so it can
  signal the user's other processes. Changing that needs privileges a
  multiplexer should not have.
- **A read-only bind of a symlink is followed.** Rule 7 covers writable binds
  only. Rule 4 checks a read-only bind's *resolved* path for credentials, but
  only where the caller supplied `PathFacts` for it (`PathFacts::observe_binds`
  does), and only as of planning time.
- **A masked file is a `/dev/null` bind**, so it reads as an empty character
  device rather than being absent. `bwrap` has no file-mask primitive.
- **The sandbox is not in the configuration schema.** The profile types derive
  `serde` in anticipation; `artm-config` owns the schema and the wiring is a
  follow-up there.
- **The `bwrap` version floor is 0.4.0**, chosen for `--die-with-parent`. It has
  only ever been tested against 0.13.1, so the floor is reasoned rather than
  measured.
