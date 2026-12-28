# artm-pty

PTY allocation and child supervision over `rustix`; the only `unsafe` in artm.

**Current state: implemented.** Real pty allocation, spawning, non-blocking
I/O, resize, signalling and pidfd-based exit all work against live children.
The intended design is in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `supervisor` | The `PtySupervisor` trait, `PtyHandle`, `PtyConfig`, `ExitStatus`, `Signal` | 4 |
| `spawn` | `open_pty`, `get_winsize`, `set_winsize`, and the `pre_exec` closure | 3 |
| `kill` | `Ladder`, `Rung`, `Reach`, `SysReach` — the escalation ladder, all safe | 9 |
| `linux` | `LinuxPtySupervisor` — the real one | 12 |
| `mock` | `MockSupervisor`, `Script` — scripted, no forking | 7 |

35 tests, all passing, plus one `#[ignore]`d that writes into a real cgroup
tree and runs through
[artmd's container runner](../artmd/ci/cgroup-tests.sh).

## What the tests pin down

Against real children:

- `child_is_a_session_leader_with_the_pty_as_its_controlling_terminal` — the
  property interactive agent CLIs depend on.
- `exit_fd_is_a_pidfd_suitable_for_epoll` — exit arrives as a readable fd, so
  artm needs no `SIGCHLD` handler.
- `controller_is_nonblocking_so_reads_do_not_stall_the_loop`.
- `kill_tree_escalates_and_stops_an_ignoring_child`.
- `a_stale_handle_is_rejected_rather_than_hitting_a_recycled_pane`.
- `the_ladder_sends_the_group_first_and_sweeps_only_after_a_rung_has_failed` and
  `an_already_reaped_child_is_not_signalled_by_kill_tree_or_the_tick` — the
  pane's child is a real fork, because an `Entry` needs a real pid, but the
  *process table* behind it is a `Reach` fixture. The alternative was a
  grandchild that had to survive `SIGHUP` and `SIGTERM` in order to be looked
  for, which is a process this suite would have to leave running.

And in `kill`, with no fork and no signal at all, because the ladder is a state
machine over an injected clock and an injected process table:

- `the_ladder_stops_at_the_first_rung_a_child_honours` and
  `a_child_that_ignores_hup_and_term_is_killed_after_the_graces` — the rungs and
  their graces.
- `a_grandchild_that_left_the_process_group_is_still_found` and
  `the_first_rung_signals_the_group_and_scans_nothing` — the two halves of "pgid
  first, `/proc` as the fallback".
- `eperm_counts_as_alive_because_a_child_you_cannot_signal_is_still_a_child`,
  which is the only way to cover that at all without a setuid helper binary.
- `a_stat_line_is_parsed_even_when_the_command_name_has_brackets_in_it` and
  `the_scan_finds_this_sessions_members_and_ignores_everything_else`, the second
  against a fixture directory rather than the host's `/proc` — which is what
  makes it deterministic and safe to run beside other agents' processes.
- `a_child_joins_the_cgroup_it_was_given_before_it_execs` — the exec'd shell
  *and* a child of that shell are both members of a leaf neither of them joined,
  which is the whole claim `artmd`'s run bounds rest on and the only test that
  can make it, because only a real fork can. It is `#[ignore]`d and runs in a
  container, because it writes into a real cgroup tree;
  `a_cgroup_that_cannot_be_opened_fails_the_spawn` needs no cgroup at all and
  covers the other side: no leaf, no child.
- `resize_reaches_the_child` (via its `SIGWINCH` handler),
  `writing_to_the_child_is_echoed_back_through_the_line_discipline`,
  `reads_report_eof_once_the_child_is_gone`.

And `empty_argv_is_a_config_error_not_a_panic`, because that input comes from a
user's harness TOML.

## Running the tests

These tests fork real children and one of them spawns `sh`. They pass, but they
belong in a redirected, detached run, never in a terminal an agent is using:

```sh
./scripts/test.sh artm-pty                  # redirected, detached, bounded
./scripts/test-in-container.sh artm-pty     # the same, in a container
```

The one `#[ignore]`d test writes into a real cgroup tree and has a runner of
its own, [artmd's](../artmd/ci/cgroup-tests.sh), which runs it in a container
and nowhere else. See [AGENT.md](../../AGENT.md) for why both of those exist.

## Known gaps

- `thiserror` is declared and unused.
- The `Cargo.toml` lint comment names `src/tty.rs`, which lives in artm-term,
  not here. See the open decisions in [SPEC.md](SPEC.md).
