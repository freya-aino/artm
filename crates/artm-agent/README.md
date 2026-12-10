# artm-agent

The agentic domain: harnesses, task state, MCP brokering, worktrees and caches.

**Current state: decisions complete, I/O not.** Everything that decides
something — template expansion, launch preparation, MCP selection and injection,
state classification, and the safety rails in front of every destructive
operation — is implemented and tested. The two backends that would touch git and
the filesystem return `Unsupported` and are honest about it. The design, the
rails and the decision records are in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `template` | `${var}` expansion with filters, `Vars` | 14 |
| `harness` | `prepare`, `RunRequest`, `Prepared` | 14 |
| `mcp` | `Injection`, `ResolvedServer` — render and deliver | 13 |
| `classify` | `RuleClassifier`, `StateMachine`, `Verdict`, `Signals`, `Progress` | 24 |
| `worktree` | `check_removable`, `Refusal`, `GitBackend`, `Worktree` | 20 |
| `cache` | `check_collectable`, `GcRefusal`, `CacheBackend`, `CacheRoot` | 18 |
| `tests/transcript.rs` | Replay of a recorded agent session | 7 |

110 tests, all passing.

## What the tests pin down

**The rails get the heaviest coverage**, because they are what stands between a
heuristic and someone's uncommitted work:

- `any_uncommitted_change_blocks_removal_including_untracked`,
  `unpushed_and_unmerged_commits_block_removal`,
  `stashes_referencing_the_worktree_block_removal`,
  `a_live_process_or_session_blocks_removal`,
  `home_itself_is_refused_even_at_sufficient_depth`,
  `adopted_and_primary_worktrees_are_not_auto_removable`,
  `unknown_status_blocks_removal`,
  `all_applicable_refusals_are_reported_together`.
- `the_reported_tier_is_never_collectable`,
  `git_tracked_paths_are_never_collected`, `a_missing_marker_blocks_collection`,
  `symlinks_and_device_crossings_are_refused`,
  `a_cache_in_use_by_a_live_run_is_refused`,
  `age_and_size_thresholds_must_both_be_satisfied`,
  `a_trash_on_another_filesystem_blocks_collection`,
  `every_refusal_explains_itself`.

**Classification is tested for honesty, not just accuracy**:
`rapid_oscillation_latches_unknown_and_names_the_rules`,
`slow_legitimate_transitions_do_not_trip_the_flap_guard`,
`a_flicker_within_the_window_never_commits`,
`high_urgency_awaiting_input_skips_the_debounce`,
`the_startup_grace_window_suppresses_idle`,
`a_screen_classify_rule_overrides_a_zero_exit_code`,
`a_bad_regex_fails_at_load_time_naming_the_rule`.

**The transcript suite** replays a recorded session through a mock pane:
`the_recorded_session_produces_the_expected_state_timeline`,
`the_conclusions_are_the_same_whatever_the_read_boundaries`,
`spinner_redraws_do_not_reach_the_rules_as_separate_lines`,
`a_harness_with_no_rules_reports_unknown_rather_than_guessing`, and
`a_transient_screen_state_can_be_missed_by_coarse_sampling` — which documents a
real limitation rather than asserting one away.

**Templates refuse to guess**:
`an_unknown_variable_is_an_error_naming_the_alternatives`,
`an_empty_value_is_not_the_same_as_a_missing_one`,
`json_escaping_survives_a_real_parse`.

## Known gaps

- `GitBackend` (`list_worktrees`, `status`, `add_worktree`, `remove_worktree`,
  `prune`) and `FsCacheBackend` (`measure`, `trash`, `restore`, `sweep`) all
  return `Error::Unsupported("… not yet implemented")`. Two tests assert they
  report rather than panic, so a half-built artm fails cleanly. **This is the
  main implementation work remaining in this crate.**
- `examples/harnesses/` is specified but empty — no example harness file for any
  real agent CLI ships yet.
- Nothing invokes `prepare` or the classifier in anger, because no daemon spawns
  panes. See [artmd](../artmd/SPEC.md).
