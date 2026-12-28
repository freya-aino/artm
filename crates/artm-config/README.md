# artm-config

Config schema, keymap, XDG discovery, layering with provenance, and the trust
gate.

**Current state: implemented, and now describing the right world.** Loading,
layering, provenance, the trust gate and keymap resolution all work and are well
covered. The schema was reworked after the pivot: the classifier, MCP and cache
sections are gone and `[provider]`, `[sandbox]`, `[shell]` and `[run]` took
their place, so `schema_version` is **2**. `[[harness]]` came back at that
version — additively, and as a handful of fields rather than a classifier — so
the multiplexer can start an agent program and list what it reports; see
[SPEC.md](SPEC.md#harnesses). `asserts` joined it additively too: it says what a
reporter speaking for the harness is *allowed to assert*, `state` or `identity`,
defaulting to `state` so a configuration written before the key keeps meaning
what it meant. It is a different question from `report`, which says how a state
is known rather than whether it may be named at all. What is still missing is
*consumers* — most of what this crate parses has nothing downstream reading it
yet, because `artm-run`, `artmd` and `artm` are empty. The rules are in
[SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `schema` | The whole typed config: `Config` and every section | 33 |
| `layer` | `Document`, `Layer`, `Merged`, `Origin` — TOML-level merging | 13 |
| `discover` | `Paths` — XDG roots with per-root env overrides | 3 |
| `trust` | `TrustStore`, `Verdict`, `strip_exec_keys`, `EXEC_KEYS` | 14 |
| `keymap` | `Keymap`, `Chord`, `Key`, `Mode`, `Mods`, `KeyProblem`, `When`, `Focus` | 24 |
| `lib` | `Loader`, `Loaded`, `LAYER_FILES` — assembling the layers | 31 |

**137 tests, all passing** (was 63 before the rework). Every row above is from
`scripts/test.sh artm-config` on 2026-12-13 and four of them were wrong before
it: this table read 28/9/13/19/22 for a crate that measured 107, which is the
failure mode the root SPEC's gate table exists to shame — a column nobody
re-measured. The total was 106 against a measured 107, so it had been wrong for
longer than any one pass.

## The configuration surface

What a run is built from, which is what `artm-run` will read:

```
[provider]            kind, model, max_tokens, effort, base_url
[provider.credential] env | file | command — a reference, never a value
[provider.system_prompt]  builtin | file | inline | append
[provider.retry]      max_attempts, backoff, request_timeout

[sandbox]             profile, bind_ro, bind_rw, mask, network, env_allow, env_set
[shell]               user_rc, turn_deadline, stdin_grace, interrupt_step/max
[shell.budget]        head_bytes, tail_bytes, max_lines, spill_bytes
[shell.jobs]          max_detached, max_lifetime
[shell.lease]         human_may_take, idle_release, report_interlude
[run]                 cwd, max_concurrent, max_turns, max_wall, max_tokens,
                      on_failure, retry_turns, env, retain*, transcript_max,
                      memory_max, memory_swap_max, pids_max, cpu_percent
                      — the last four are the run's cgroup leaf, and unset
                      means "nobody asked" rather than a default

[daemon] [ui] [defaults] [worktree] [notify] [keymap]  — unchanged by the pivot
[[hook]]              validated and gated; see "Known gaps"
[[harness]]           name, command, env, worktree, report, asserts — an
                      agent program the multiplexer can start; gated, because
                      an entry is an argv
```

`BudgetConfig`, `JobsConfig` and `InterruptMax` deliberately *mirror*
`artm_shell::Budget`, `artm_shell::JobPolicy` and `artm_shell::InterruptLevel`
rather than importing them; this crate has no dependency on `artm-shell`,
`artm-provider` or `artm-sandbox`, and `artm-run` owns the conversion.

## What the tests pin down

The trust gate gets the most attention, because it is the part a malicious
repository would attack — and since the pivot the prize is bigger than a regex
rule:

- `an_untrusted_project_config_is_ignored_with_an_explanation`
- `a_trusted_project_config_applies_but_cannot_name_commands`
- `a_trusted_project_config_still_cannot_choose_the_model_or_the_credential`
- `a_trusted_project_config_still_cannot_turn_the_sandbox_off`
- `a_project_layer_cannot_choose_the_model_or_where_the_credential_comes_from`
- `a_project_layer_cannot_open_the_sandbox_or_add_a_bind`
- `a_project_layer_cannot_point_the_run_shell_at_an_rc_file_it_ships`
- `a_project_layer_cannot_inject_a_path_into_the_run_environment`
- `the_dangerous_tables_are_gated_whole_rather_than_key_by_key`
- `editing_a_trusted_project_config_revokes_it_until_reapproved`,
  `approval_is_bound_to_the_contents`,
  `stripping_removes_every_executable_key`

Credentials and the sandbox floor:

- `a_provider_credential_cannot_be_written_as_a_literal_in_any_config_file` —
  the structural rule, asserted against three spellings of the mistake
- `every_credential_source_names_where_it_reads_from_and_never_the_secret`
- `a_sandbox_bind_that_would_expose_the_home_directory_is_refused`,
  `a_sandbox_bind_that_would_expose_a_credential_path_is_refused`,
  `an_ordinary_sandbox_bind_is_allowed`,
  `every_offending_bind_is_reported_at_once_rather_than_one_per_load`,
  `a_sandbox_bind_onto_a_credential_path_fails_the_whole_load`

The rework itself:

- `a_pre_pivot_section_is_no_longer_a_key_this_build_accepts` — `[harness]`,
  `[cache.rule]`, `[mcp]` and `[monitor]` are refused rather than ignored
- `an_unsupported_schema_version_is_refused_naming_what_this_build_understands`
  (checks both the refused value and `SCHEMA_VERSION` appear in the message)
- `the_schema_version_was_bumped_because_keys_were_removed_and_reinterpreted`

The shipped examples, which is why [`docs/examples/`](../../docs/examples/) is
worth more than a comment:

- `the_shipped_example_layers_load_as_a_real_configuration`
- `the_example_project_layer_sets_nothing_that_needs_exec`

Layering and provenance: `tables_merge_deep_and_scalars_override`,
`plus_appends_and_minus_removes`, `arrays_of_tables_merge_by_identity`,
`a_tagged_table_whose_kind_changes_replaces_the_variant_below_it`,
`a_tagged_table_whose_kind_is_unchanged_still_merges_field_by_field`,
`a_table_with_an_ordinary_field_called_kind_still_merges`,
`every_tagged_table_in_the_schema_is_listed_here`,
`provenance_points_at_the_winning_file`,
`the_dump_explains_where_each_value_came_from`,
`layers_apply_in_precedence_order_with_provenance`,
`provider_and_sandbox_live_in_their_own_files_and_still_merge`.

Errors versus warnings: `a_syntax_error_fails_the_whole_load_rather_than_applying_half`,
`an_unknown_key_is_an_error_rather_than_being_ignored`,
`an_impossible_turn_budget_fails_the_load_naming_the_key`,
`a_hook_on_a_point_artm_never_reaches_fails_the_load`,
`a_run_with_no_ceiling_at_all_is_refused_rather_than_looping_forever`, against
`an_unknown_model_warns_without_failing_the_load` and
`turning_the_sandbox_off_loads_but_says_what_it_means`.

Keymap: `insert_mode_has_no_default_bindings_at_all` — the modal decision in one
assertion — plus `the_default_keymap_resolves_and_is_free_of_unintended_ambiguity`,
`a_prefix_binding_is_reported_as_ambiguous_and_both_remain_reachable`,
`partial_chords_are_recognised_so_input_waits_for_more`,
`pane_reserved_keys_conflict_only_in_insert_mode`,
`an_invalid_action_in_a_user_binding_fails_the_load`, and
`every_mode_a_binding_can_enter_can_also_be_left` — which is a bug the default
keymap shipped with: `:` entered command mode, command mode bound nothing, and
nothing bound is nothing to press to get out. `Keymap::is_escapable` is the
invariant and `KeyProblem::StrandedMode` is what `artm keys check` says when a
user's own keymap breaks it. `motions_are_bound_in_every_mode_that_selects` is
the sibling of that bug, found the same way: the three visual modes bound their
way out and nothing else, so a selection could be started and never extended,
and they now carry copy mode's motions, `y` and the search keys.

`when` has tests of its own now that something reads it:
`an_unknown_when_key_fails_the_load_the_way_an_unknown_action_does` and
`a_focus_no_pane_role_names_fails_the_load` are the refusals — an unevaluated
condition is worse than no condition, because a binding that is silently never
live is indistinguishable from one nobody presses — and
`when_keys_are_the_ones_the_documentation_names` fails when the closed list
grows a key this document does not. `a_focus_scoped_binding_is_live_in_that_pane_and_inert_in_the_other`
is the clause doing its job, and
`a_binding_with_no_when_clause_is_live_in_every_pane` is the other half: `when`
*narrows*, it does not require.

The two endings have tests too.
`plain_d_in_normal_mode_no_longer_detaches` is the trap being gone —
`d` was `client.detach`, one keystroke and no confirmation, a letter from
`<C-Space> D`'s dashboard — and
`the_closing_sequence_is_c_d_twice_and_the_other_endings_are_unchanged` is what
replaced it, together with the two endings that did not move (`Q` and
`artm kill-server`).
`the_detach_chord_is_not_a_passthrough_conflict_because_that_list_is_insert_modes`
is why binding `<C-d>` in normal mode is allowed at all: the passthrough list
is consulted only in insert mode, so a shell still gets its EOF.

## Known gaps

- **Hooks still go nowhere.** `HookSpec` is parsed, its attachment point is now
  validated against a closed list, it is trust-gated and stripped without
  `allow_exec` — and nothing executes a hook. The difference from before is that
  the load *says so*: a configuration with hooks emits a warning naming
  `artm-run` as the owner of the missing executor. See
  [SPEC.md § Hooks](SPEC.md#hooks).
- **`BindSpec::when` has a consumer** as of 2026-12-15, which is a gap closing
  rather than one standing: it is parsed into `When` at load, an unknown key
  fails that load, and the client evaluates it against the focused pane role.
  What it still cannot do is let **two** bindings share one chord in one mode —
  the map is keyed by `(Mode, Chord)` — so the sidebar's `r`/`i`/`K`/`l`/`p` and
  a focus-dependent `<CR>` are served inside the client's action handlers
  instead of by the keymap. See
  [SPEC.md § ADR-0007](SPEC.md#adr-0007--modal-not-prefix-bound) for the cost of
  the alternative.
- **`keymap.rs`'s 959 lines have a consumer that nothing drives**: the client's
  `keys::InputRouter` dispatches chords and honours `PassthroughConfig`, but the
  attach loop that would hand it keystrokes is not written. `UiConfig` is partly
  read — `frame_interval` and the two scrollback limits, by `artmd` — and
  `MouseMode` is read by nothing. The two scrollback limits are now validated as
  well as read: zero is refused for either, because `artm-grid` retains one row
  whatever the budget says, and a byte budget that makes `scrollback_lines`
  unreachable is warned about. `scrollback_bytes_max`, not `scrollback_lines`,
  is the one that bounds memory — see
  [SPEC.md § `[ui]`](SPEC.md#ui--the-two-scrollback-limits). Only the vocabulary changed here:
  `KeyProblem::HarnessConflict` became `PaneReserveConflict` and
  `passthrough.respect_harness_reserve` became `respect_pane_reserve`, because
  the thing reserving keys is now the program in the pane rather than a harness
  definition. Two default bindings pointing at deleted subsystems
  (`view.mcp_status`, `view.cache_report`, `cache.propose_gc`) are gone, and the
  `cache` and `mcp` action namespaces with them.
- **`NotifyConfig` has no consumer** anywhere: nothing notifies. The rest have
  readers now — `artm-run`'s `settings` converts `ProviderConfig`,
  `SandboxConfig`, `ShellConfig` and `RunConfig` into the components one run
  needs, `artmd` reads `DaemonConfig` and the new `[[harness]]` table,
  `artm-agent` reads the provider and sandbox halves for itself, and `artm-term`
  imports `Key`, `KeyCode` and `Mods`. `WorktreeConfig` is read where a
  worktree is created, which is `artmd`'s `SpawnHarness` and `artm-agent`'s
  startup.
- **`provider.system_prompt`'s `file` variant** does not resolve relative paths
  yet; `SPEC.md` says it resolves against the config directory that set the key,
  and the provenance table has the information, but nothing joins them.
- **No credential is ever resolved here.** `CredentialSource::describe` names
  the source; reading it is the provider crate's job at run time.
- **`tracing` is now used** (one `debug!` at the end of a load, naming the model,
  the credential *source* and the sandbox profile) but there is no instrumentation
  beyond that. `regex` and `thiserror` were declared and unused and have been
  removed from this crate's manifest.
- The CLI verbs the docs and tests refer to (`artm trust`,
  `artm config dump --origin`, `artm keys check`) do not exist yet. See
  [artm](../artm/SPEC.md).
