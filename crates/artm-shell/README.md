# artm-shell

The bash turn harness: one persistent shell per run, framed so that a turn is a
fact rather than an inference.

**Current state: the most complete crate in the workspace, and the only one with
both halves of its runtime story.** The synchronous core — framing, decoding,
capture, budget, control-channel parsing, the lease, the interrupt ladder, job
tracking — is implemented and tested, including against a real bash on a real
PTY. The async driver behind `features = ["tokio"]` is implemented and tested
over a pipe-backed supervisor. It has a consumer now — `artm-agent` puts a bash
from this crate on a pty inside a sandbox and drives it from `artm-run`'s turn
loop, one process per agent — but no turn has been dispatched in anger, because
that path needs a model call and nothing has made one outside a test. The
consumer used to be the daemon; `artmd` no longer depends on this crate, and
forks a login shell and nothing else. The design and the
decisions behind it are in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `framing` | `Framing`, `Mark`, `ShellNonce`, `TurnSeq`, `render_rc` | 16 |
| `ctl` | `parse`, `Record`, `Actor`, `CtlError`, `open_fifo` | 17 |
| `decode` | `Decoder`, `Event` — the one escape-sequence parser here | 14 |
| `capture` | `Capture`, `TextSource` — bytes to text worth spending context on | 23 |
| `budget` | `Budget`, `Elision` | 7 |
| `spill` | `SpillLog` — the on-disk copy the elision marker names | 4 |
| `lease` | `Holder`, `HumanEntry`, `HumanInterlude` | 11 |
| `jobs` | `DetachedJob`, `JobId`, `JobPolicy`, `JobOutcome` | 5 |
| `turn` | `TurnIntent`, `TurnRequest`, `TurnOutcome`, `TurnText`, `InterruptLevel` | 7 |
| `shell` | `AgentShell`, `ShellPlan`, `ShellConfig`, `ShellEvent` — the state machine | — |
| `driver` *(feature `tokio`)* | `ShellDriver`, `DriverConfig` — read, write, wait | 8 |
| `tests/transcript.rs` | A whole session against a fake shell, at five chunk sizes | 22 |
| `tests/safety.rs` | Terminal-safety invariants over this crate's own source | 7 |
| `tests/real_bash.rs` | A real bash on a real PTY, `#[ignore]`d | 8 |

**167 tests pass with `tokio`** (measured 2026-12-26, through
`scripts/test.sh`), plus 9 ignored, 8 of them the real-bash tests, which pass when run through `ci/real-bash.sh`. `shell` carries
no unit tests of its own on purpose: it is a state machine over the other
modules, and testing it in terms of invented events rather than terminal bytes
would not catch the thing that breaks — a sequence classified wrongly.

## The async driver

`artm-shell` builds and passes its whole suite with `--no-default-features`,
with default features, and with `--features tokio`. That is not tidiness: the
synchronous core is what lets the transcript suite replay a multi-turn session
with no executor at all, and the feature split is what keeps the runtime choice
reversible.

`ShellDriver` is the tokio half. It reads the PTY and the control FIFO, writes
input with backpressure, owns the timers the core refuses to own, and emits
nothing but the core's own `ShellEvent`s. Its public surface, which artmd is
built against:

```rust
pub struct DriverConfig {
    pub read_buf: usize,        // default 64 KiB
    pub read_coalesce: Duration,// default 2 ms; zero disables
    pub job_poll: Duration,     // default 1 s
}

impl ShellDriver {
    pub fn attach(sup: &dyn PtySupervisor, shell: AgentShell, ctl: OwnedFd,
                  cfg: DriverConfig) -> Result<Self>;
    pub fn with_fds(shell: AgentShell, pty: OwnedFd, ctl: OwnedFd,
                    cfg: DriverConfig) -> Result<Self>;

    pub const fn shell(&self) -> &AgentShell;
    pub fn shell_mut(&mut self) -> &mut AgentShell;
    pub fn stop(&mut self);
    pub const fn is_stopped(&self) -> bool;

    pub async fn step(&mut self, sup: &mut dyn PtySupervisor)
        -> Result<Vec<ShellEvent>>;
    pub async fn run(&mut self, sup: &mut dyn PtySupervisor,
                     on_event: &mut dyn FnMut(ShellEvent)) -> Result<()>;
    pub async fn write_input(&mut self, sup: &mut dyn PtySupervisor,
                             bytes: &[u8]) -> Result<usize>;
}

// Creates the FIFO if absent and opens it O_RDWR|O_NONBLOCK, mode 0600.
pub fn ctl::open_fifo(path: &Path) -> Result<OwnedFd>;
```

Four things about that shape are deliberate:

- **The supervisor is a per-call `&mut dyn`, not a field.** artmd owns one
  supervisor for every pane; a driver that owned one would force a second.
  Because the borrow lives for one call, the supervisor can sit behind an
  `Rc<RefCell<…>>` and be borrowed per `step`.
- **Nothing requires `Send`.** The driver's state is `!Send` and its futures are
  too. One `spawn_local` per shell on a `LocalSet` is all it needs, which is
  exactly the invariant the current-thread scheduler exists to protect.
- **Dispatching, interrupting and the human lease are *not* re-exported.** They
  live on `AgentShell`, reached through `shell_mut()`. A driver that wrapped
  `dispatch` would be a second place for the dispatch rules to live.
- **`attach` duplicates the controller fd** rather than borrowing it, because
  `master_fd` borrows the supervisor immutably and `read` borrows it mutably. A
  dup shares the file description, so readiness on the copy is readiness on the
  original. A supervisor with no controller fd — `MockSupervisor` — is refused
  with `Error::Unsupported` naming what is missing.

## Running the real-bash tests

`tests/real_bash.rs` forks an interactive bash onto a real PTY. It is the
riskiest code this crate has and the only thing that checks the one promise no
unit test can: that the rendered rc file is still valid bash and still emits what
the parser expects. The rc file is a promise to another program, and that
program changes between distributions and major versions.

The tests are `#[ignore]`d by default, which is correct, and there is exactly one
supported way to run them:

```sh
crates/artm-shell/ci/real-bash.sh [timeout-seconds]   # default 120
```

which expands to `setsid timeout 120 cargo test -p artm-shell --test real_bash
-- --ignored --color never >"$log" 2>&1 </dev/null`, prints the log afterwards,
and exits with the test run's own status. **CI should call that script and
nothing else.** `--nocapture` is forbidden here (`AGENT.md` rule 3): capture is
the only thing keeping a forked shell's bytes off the terminal, and
`tests/safety.rs` fails the build if any file in this crate suggests it again.

## What the tests pin down

**Framing is pinned from both ends.** The marks are tested as bytes, not as
parsed structures, and the rc file is golden-tested because nothing else
notices when the two halves of the contract drift apart:
`our_own_marks_parse`, `somebody_elses_shell_integration_is_ignored` — kitty,
starship and WezTerm all emit bare OSC 133, and trusting it would corrupt turns
on an ordinary developer's machine — `a_forged_mark_with_the_wrong_nonce_is_ignored`,
`the_nonce_never_appears_in_debug_output`,
`the_dispatch_line_is_one_short_line_starting_with_a_space`,
`the_rc_sources_the_user_rc_first_and_installs_last`,
`the_rc_appends_to_prompt_command_rather_than_replacing_it`,
`the_rc_uses_only_bash_builtins`,
`the_debug_trap_installs_last_so_it_does_not_trace_the_rc_itself`, and
`the_env_fingerprint_does_not_nest_parameter_expansions` — which a real bash
caught and a unit test would not have, because `${#${!v}}` fails *silently*.

**The control channel refuses to guess.**
`malformed_records_are_errors_not_guesses`,
`a_missing_env_hash_degrades_rather_than_failing`,
`a_suspended_turn_says_so_rather_than_relying_on_its_exit_code` — 148 is
`128 + SIGTSTP`, but a command may also exit 148 of its own accord, and only the
flag distinguishes "background it" from "move on" —
`a_command_with_embedded_quotes_survives_bash_quoting`,
`a_cwd_containing_a_newline_round_trips`,
`a_multibyte_path_is_not_split_mid_character`, `invalid_utf8_does_not_panic`.

**Decoding is tested at every chunk boundary**, because that is where framing
actually breaks: `a_mark_and_the_text_after_it_arrive_in_order`,
`marks_are_recognised_at_any_chunk_boundary`,
`a_mark_split_across_two_feeds_is_still_swallowed`,
`osc_sequences_are_swallowed_including_our_own_marks`,
`a_runaway_csi_does_not_swallow_the_stream`,
`a_runaway_osc_does_not_grow_without_bound`.

**Capture is tested for what it costs as much as for what it keeps**:
`colour_and_a_progress_bar_cost_almost_no_context`,
`a_progress_bar_collapses_to_its_final_state`,
`trailing_whitespace_is_trimmed_because_it_survives_no_decision`,
`output_over_budget_keeps_the_head_and_the_tail_and_says_what_it_dropped`,
`the_tail_starts_at_a_line_boundary_not_mid_token`,
`one_endless_line_cannot_outgrow_the_rings`,
`the_log_is_not_world_readable`,
`an_unwritable_path_is_not_fatal_to_the_turn`.

**The transcript suite** replays a whole session against a fake shell that reads
what artm actually wrote and answers as bash would, at chunk sizes 1, 3, 7, 64
and 4096: `a_turns_output_reaches_the_model_and_nothing_else_does`,
`artm_types_exactly_one_short_line_per_turn`,
`the_exit_status_comes_from_the_control_channel`,
`a_command_that_outlives_its_timeout_detaches_and_the_shell_stays_usable`,
`a_turn_with_no_end_record_reports_lost_framing_rather_than_a_status`,
`a_turn_with_no_marks_completes_at_low_confidence_and_says_why`,
`repeated_prompts_without_marks_degrade_the_framing`,
`taking_over_a_running_turn_is_refused_until_it_is_interrupted`,
`releasing_the_shell_tells_the_agent_what_moved_under_it`,
`a_turn_running_alongside_a_live_job_says_its_text_may_be_contaminated`,
`a_detached_job_that_outlives_the_policy_is_killed_and_the_rule_is_named`.

**The driver is tested over a real fd**, with a pipe standing in for the PTY so
that readiness and data are the same object and `EAGAIN` is real:
`the_driver_feeds_the_pty_and_the_control_fifo_to_the_same_core`,
`the_driver_owns_the_turn_deadline_the_core_refuses_to_own`,
`a_control_record_split_across_two_reads_is_still_one_record`,
`an_oversized_control_record_is_truncated_rather_than_growing_a_buffer`,
`the_shell_closing_its_terminal_is_reported_as_broken_and_stops_the_driver`,
`the_driver_runs_on_a_local_set_and_needs_no_send`,
`input_too_large_for_one_write_is_written_in_full`,
`a_supervisor_with_no_controller_fd_is_refused_with_a_reason`.

**A real bash checks the things no mock can**:
`the_rc_file_is_valid_bash`, `a_real_bash_reaches_a_prompt_and_runs_a_turn`,
`shell_state_persists_across_turns`,
`an_unclosed_quote_is_a_syntax_error_rather_than_a_wedged_shell` — the single
most common way a model destroys a persistent shell, and here it costs one
non-zero exit — `a_long_command_detaches_and_the_shell_survives`,
`colour_and_progress_bars_are_stripped_from_real_output`,
`the_marks_a_real_bash_emits_are_the_ones_the_parser_expects`, and
`the_fixture_kills_and_reaps_its_shell_even_when_a_test_panics`.

**Terminal safety is tested as an invariant of the source**, because the failure
cannot be observed from inside the process that commits it — a
`stdout().write_all` that reaches the session's terminal looks, from the test
binary, exactly like a test that passed:
`no_source_file_in_this_crate_writes_to_the_real_terminal`,
`no_source_file_in_this_crate_touches_terminal_modes_or_a_tty_it_does_not_own`,
`no_documented_command_in_this_crate_suggests_nocapture`,
`every_command_this_crate_spawns_accounts_for_all_three_streams`,
`no_test_in_this_crate_uses_a_fixed_path_under_tmp`,
`the_real_bash_suite_has_exactly_one_supported_invocation_and_it_is_safe`,
`the_pty_fixture_kills_and_reaps_rather_than_only_signalling`.

## Limitations that are documented rather than asserted away

Each of these is a case where artm cannot see what happened. They are written
down here, and where possible pinned by a test that *demonstrates* the gap, in
preference to a test that defines the gap out of existence.

- **A transient screen state is lost, and the text says "final" when it means
  "last".** `a_progress_bar_collapses_to_its_final_state` is a feature — a
  download's two thousand redraws must not cost two thousand lines of context —
  but it is also a loss: within a line, `\r` and `\b` overwrite, so every
  intermediate state is gone and unrecoverable. For a progress bar that is
  right. For a command whose meaning was in the animation — a TUI installer
  redrawing a menu, a test runner overwriting a per-test line — the model is
  shown the last frame and told it is the output. The only signal it gets is
  `TextSource::Mixed` and `Confidence::Medium`
  (`cursor_positioning_marks_the_text_as_mixed`).
- **A full-screen program's output is labelled, not fixed.**
  `entering_the_alt_screen_means_the_bytes_are_a_redraw` records that artm
  *noticed*; it does not produce usable text. `TextSource::Rendered` is
  specified for this case and is never produced, because substituting the
  rendered screen needs a grid and this crate has no seam into `artm-grid`. A
  turn that ran `vim` returns a stream of redraw bytes marked
  `Rendered`/`Medium`, which is honest and not useful.
- **"Blocked on terminal input" is sampled, so a short block is invisible.**
  `AwaitingStdin` fires only after `stdin_grace` (10s by default) of silence
  *and* only while a foreign process group holds the foreground. A command that
  prompts and is answered inside that window is never reported; so is one that
  keeps printing while it waits, because output resets the quiet timer. This is
  the same shape as the deleted predecessor crate's
  `a_transient_screen_state_can_be_missed_by_coarse_sampling`: the signal exists
  only at the resolution the sampling gives it.
  `a_silent_shell_at_a_prompt_is_not_reported_as_blocked_on_input` pins the
  other direction — artm does not guess when it cannot tell.
- **Lost framing is only noticed at the next prompt.** A turn whose end record
  never arrives is detected when the shell draws a prompt
  (`a_turn_with_no_end_record_reports_lost_framing_rather_than_a_status`). Until
  then the turn is simply still running, and artm cannot distinguish "slow" from
  "its framing is gone". A shell that never draws another prompt is caught by the
  interrupt ladder's exhaustion, not by the framing watchdog.
- **A detached job's output cannot be separated from the next turn's.** One PTY
  is one byte stream. `contaminated_by` reports which jobs were live while a turn
  ran (`a_turn_running_alongside_a_live_job_says_its_text_may_be_contaminated`):
  the model can be told its context is polluted, but it cannot be un-polluted.
- **A detached job's exit status is unknown and is reported as unknown.** The job
  is bash's child, not artm's, so a `pidfd` reports *that* it exited and nothing
  more.
- **Framing is not a security boundary, and no test pretends otherwise.** The
  command is the shell: it can read the nonce, redefine `__artm_turn` and forge
  any mark it likes. The nonce defends against accidental collision, which is the
  threat that actually occurs. See [SPEC.md, decision 5](SPEC.md).

## Known gaps

- **Nothing has consumed this crate in anger.** `artmd` and `artm-run` both do
  now, but only as far as a model call; see the root README's gap 1. `artm-run` is a
  stub, so no turn has ever been dispatched outside a test. The driver's API was
  designed against artmd's spec, not against artmd.
- **`ShellPlan::prepare` does not create the control FIFO.** `ctl::open_fifo`
  does, and the driver calls it, so a caller that uses `prepare` alone gets a
  shell whose `exec {fd}>` fails and which then reports no control records at
  all. The two should become one call.
- **`HumanEntry::output` is always empty.** The field and its caps exist
  (`a_humans_enormous_output_is_capped` covers the caps); nothing fills them,
  because attributing output to a human's command needs the fence that only an
  agent turn gets.
- **`JobOutcome::DiedWithRun` is never constructed.** Nothing yet tears a run
  down, so the variant that says a job died with it is unreachable.
- **A job with no `pidfd` is polled via `/proc`**, which carries a pid-reuse
  hazard: a recycled pid makes a finished job look live until the lifetime
  policy ends it. That is the safe direction to fail in, and it is still a
  defect. The poll only ever reads a status: a job is **signalled** solely
  through the `pidfd` confirmed when it detached (`PtySupervisor::watch_job`
  checks the leader's group and parent, then that the pidfd is still alive), and
  only while that pidfd says its leader lives. A job that cannot be signalled
  that way ends as `JobOutcome::Abandoned`, never as a kill artm did not make.
- **Under an isolated PID namespace jobs are not tracked by pid at all.**
  `ShellConfig::host_pids` is false by default and `artm-run` sets it from
  `SandboxProfile::host_pids_visible`; while it is false no job is watched,
  polled or signalled, and the lifetime policy abandons a job rather than
  killing it.
- **Unbounded in one place: `AgentShell::jobs` grows.** Finished jobs are kept
  for the roster and never evicted. Over a long run that is a slow leak of a few
  hundred bytes per detached job.
