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
| `linux` | `LinuxPtySupervisor` — the real one | 10 |
| `mock` | `MockSupervisor`, `Script` — scripted, no forking | 7 |

24 tests, all passing, plus one `#[ignore]`d that writes into a real cgroup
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
