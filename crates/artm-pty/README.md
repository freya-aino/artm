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
| `linux` | `LinuxPtySupervisor` — the real one | 9 |
| `mock` | `MockSupervisor`, `Script` — scripted, no forking | 7 |

23 tests, all passing.

## What the tests pin down

Against real children:

- `child_is_a_session_leader_with_the_pty_as_its_controlling_terminal` — the
  property interactive agent CLIs depend on.
- `exit_fd_is_a_pidfd_suitable_for_epoll` — exit arrives as a readable fd, so
  artm needs no `SIGCHLD` handler.
- `controller_is_nonblocking_so_reads_do_not_stall_the_loop`.
- `kill_tree_escalates_and_stops_an_ignoring_child`.
- `a_stale_handle_is_rejected_rather_than_hitting_a_recycled_pane`.
- `resize_reaches_the_child` (via its `SIGWINCH` handler),
  `writing_to_the_child_is_echoed_back_through_the_line_discipline`,
  `reads_report_eof_once_the_child_is_gone`.

And `empty_argv_is_a_config_error_not_a_panic`, because that input comes from a
user's harness TOML.

## Running the tests

These tests fork real children and one of them spawns `sh`. They pass, but they
belong in a redirected, detached run, never in a terminal an agent is using:

```sh
setsid timeout 300 cargo test -p artm-pty >/tmp/artm-pty.log 2>&1 </dev/null
```

See [AGENT.md](../../AGENT.md) for why.

## Known gaps

- `thiserror` is declared and unused.
- The `Cargo.toml` lint comment names `src/tty.rs`, which lives in artm-term,
  not here. See the open decisions in [SPEC.md](SPEC.md).
