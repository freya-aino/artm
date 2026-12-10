# artm-config

Config, keymap, harness and MCP schemas with XDG discovery, layering and
provenance.

**Current state: implemented.** Loading, layering, provenance, the trust gate
and keymap resolution all work and are well covered. What is missing is
*consumers*: most of what this crate parses has nothing downstream reading it
yet. The rules are in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `schema` | The whole typed config: `Config` and every section | 10 |
| `layer` | `Document`, `Layer`, `Merged`, `Origin` — TOML-level merging | 9 |
| `discover` | `Paths` — XDG roots with per-root env overrides | 3 |
| `trust` | `TrustStore`, `Verdict`, `strip_exec_keys` | 8 |
| `keymap` | `Keymap`, `Chord`, `Key`, `Mode`, `Mods`, `KeyProblem` | 19 |
| `lib` | `Loader`, `Loaded` — assembling the layers | 14 |

63 tests, all passing.

## What the tests pin down

The trust gate gets the most attention, because it is the part a malicious
repository would attack:

- `an_untrusted_project_config_is_ignored_with_an_explanation`
- `a_trusted_project_config_applies_but_cannot_name_commands`
- `a_project_config_trusted_with_exec_may_define_hooks`
- `editing_a_trusted_project_config_revokes_it_until_reapproved`
- `approval_is_bound_to_the_contents`, `stripping_removes_every_executable_key`

Layering and provenance: `tables_merge_deep_and_scalars_override`,
`plus_appends_and_minus_removes`, `arrays_of_tables_merge_by_identity`,
`provenance_points_at_the_winning_file`,
`the_dump_explains_where_each_value_came_from`,
`layers_apply_in_precedence_order_with_provenance`.

Atomicity and strictness: `a_syntax_error_fails_the_whole_load_rather_than_applying_half`,
`an_unknown_key_is_an_error_rather_than_being_ignored`,
`an_unsupported_schema_version_is_refused`, and the two warn-don't-fail cases
(`an_invalid_mcp_server_warns_without_failing_the_load`,
`an_unsafe_share_strategy_warns_unless_explicitly_allowed`).

Keymap: `insert_mode_has_no_default_bindings_at_all` — the modal decision in one
assertion — plus `the_default_keymap_resolves_and_is_free_of_unintended_ambiguity`,
`a_prefix_binding_is_reported_as_ambiguous_and_both_remain_reachable`,
`partial_chords_are_recognised_so_input_waits_for_more`,
`harness_reserved_keys_conflict_only_in_insert_mode`,
`an_invalid_action_in_a_user_binding_fails_the_load`.

## Known gaps

- **Hooks go nowhere.** `HookSpec` is parsed, validated, trust-gated and
  stripped without `allow_exec` — with five tests covering that — and no code
  anywhere executes a hook. The gate exists; the feature does not.
- No consumer outside this crate for `DaemonConfig`, `UiConfig`,
  `WorktreeConfig`, `CacheConfig`, `NotifyConfig`, or the resolved `Keymap`.
  Chords resolve; nothing dispatches them to actions.
- `thiserror` and `tracing` are declared and unused — this crate emits no
  instrumentation, though `artm config dump --origin` is specified and a config
  load is exactly what a user wants traced.
- The CLI verbs the docs and tests refer to (`artm trust`,
  `artm config dump --origin`) do not exist yet. See [artm](../artm/SPEC.md).
