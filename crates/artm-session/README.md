# artm-session

Session, window and pane model with the layout tree algebra.

**Current state: complete.** Pure logic with nothing to stub, including the
property test that the whole layout model rests on. The design is in
[SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `layout` | `LayoutTree`, `Axis`, `Child` | 18 |
| `pane` | `Pane`, `PaneKind`, `ViewKind` | 6 |
| `session` | `Session`, `Window` | 9 |
| `registry` | `Registry` | 13 |

46 tests, all passing.

## What the tests pin down

`random_operation_sequences_always_tile_exactly` is the one that matters: a
property test over random splits, closes, resizes and normalisations, asserting
the tiling invariant each time. Around it:

- `a_two_way_split_divides_the_area_exactly`, `odd_sizes_still_tile_exactly`,
  `same_axis_splits_become_siblings_not_nested`, `a_cross_axis_split_nests`,
  `closing_collapses_single_child_splits`,
  `closing_reassigns_the_space_rather_than_shrinking_the_total`,
  `normalize_flattens_nesting_without_breaking_the_tiling`.
- `resize_cannot_starve_a_pane_to_nothing`,
  `resize_along_the_wrong_axis_does_nothing`.
- `neighbors_follow_geometry_in_each_direction` — neighbours are spatial, not
  tree-structural.
- Refusals: `closing_the_last_pane_is_refused`,
  `closing_the_last_pane_of_the_last_window_is_refused`.
- `splitting_cancels_zoom_so_the_new_pane_is_visible`.

Naming and lookup, which is user-facing surface:
`duplicate_names_are_refused`, `unnamed_sessions_get_typeable_numbers`,
`lookup_accepts_a_name_an_id_form_or_a_bare_number`,
`an_explicit_numeric_name_wins_over_slot_lookup`,
`most_recent_tracks_activity_not_creation`.

Panes: `no_pane_kind_names_a_concept_the_pivot_deleted` keeps the serialized
variant set honest — no harness name, no cache report, no MCP status — and its
exhaustive wildcard-free `match` makes a new variant a compile error rather than
an unchecked case. `agent_panes_are_identifiable_without_naming_a_harness` pins
the other half: the kind says *what* a pane is, the `run` field says *which* run
it is showing, and attaching a run does not change the kind.

And the queries the agentic layer depends on:
`sessions_using_a_worktree_are_reported`, `panes_inside_a_path_are_detected`,
`run_state_counts_group_by_state`, `detaching_a_client_removes_it_everywhere`.

## Known gaps

- Nothing outside this crate uses `Registry`, `Session` or `Window`: there is no
  daemon to own them. See [artmd](../artmd/SPEC.md).
- `tracing` is declared in `Cargo.toml` and unused: this crate makes no I/O
  calls, so it has nothing to log that its caller does not already know.
  (`smallvec` *is* used — `LayoutTree`'s children are a `SmallVec`.)
