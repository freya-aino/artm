# artm-session

Session, window and pane model with the layout tree algebra.

**Current state: complete.** Pure logic with nothing to stub, including the two
property tests this crate rests on: the layout model's tiling invariant, and
that a pane id is never issued twice. `swap`, `equalize` and both
resizes — in weight and in cells — are reachable from a `Window`, which is what
[artmd](../artmd/README.md) serves `LayoutOp::Swap`, `Resize` and `Equalize`
with. The design is in
[SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `layout` | `LayoutTree`, `Axis`, `Child` | 18 |
| `pane` | `Pane`, `PaneSet`, `PaneKind`, `ViewKind` | 6 |
| `session` | `Session`, `Window` | 9 |
| `registry` | `Registry` | 13 |

69 tests, all passing.

## What the tests pin down

`random_operation_sequences_always_tile_exactly` is the one that matters: a
property test over random splits, closes, resizes, cell resizes, swaps,
equalisations and normalisations, asserting the tiling invariant each time —
plus, at every step, that the panes in the tree are exactly the live ones (so
nothing is lost and nothing is duplicated by a swap) and that the focused pane
is still in the layout. `random_window_operations_leave_focus_on_a_pane_that_exists`
is the same idea one level up, where focus and the pane registry live. Around
them:

- `a_two_way_split_divides_the_area_exactly`, `odd_sizes_still_tile_exactly`,
  `same_axis_splits_become_siblings_not_nested`, `a_cross_axis_split_nests`,
  `closing_collapses_single_child_splits`,
  `closing_reassigns_the_space_rather_than_shrinking_the_total`,
  `normalize_flattens_nesting_without_breaking_the_tiling`.
- `resize_cannot_starve_a_pane_to_nothing`,
  `resize_along_the_wrong_axis_does_nothing`.
- The cell-based resize, which is the one a keymap can use:
  `resizing_in_cells_moves_the_divider_by_that_many_cells`,
  `resizing_in_cells_keeps_the_sign_convention_resize_already_had`,
  `resizing_in_cells_moves_the_innermost_divider`, and the two bounds —
  `resizing_in_cells_clamps_at_the_floor_rather_than_emptying_a_pane` and
  `resizing_in_cells_in_an_area_too_small_for_two_panes_is_refused`.
- The window-level three, where focus is:
  `swapping_two_panes_exchanges_them_and_leaves_focus_on_the_pane_that_moved`,
  `swapping_a_pane_with_itself_or_with_an_absent_one_is_refused`,
  `resizing_a_pane_moves_the_divider_and_refuses_the_only_pane`,
  `equalizing_is_applied_even_to_a_window_that_is_already_even`.
- `neighbors_follow_geometry_in_each_direction` — neighbours are spatial, not
  tree-structural.
- Refusals: `closing_the_last_pane_is_refused`,
  `closing_the_last_pane_of_the_last_window_is_refused`,
  `closing_the_last_window_is_refused_like_the_last_pane` — which asserts both
  halves in one test, because they are one rule.
- `splitting_cancels_zoom_so_the_new_pane_is_visible`.

Tabs, which `artmd` drives now that `SetLayout` has window ops:
`random_window_and_pane_sequences_keep_one_window_per_pane` is the arithmetic
one — random tab and pane sequences, asserting that every window's panes tile
its area, that no pane belongs to two windows and that a session never reaches a
state with nothing in it. Around it,
`a_new_window_arrives_active_with_one_pane_in_it`,
`cycling_wraps_in_both_directions_and_counts`,
`changing_window_cancels_a_zoom_from_the_window_you_left`,
`selecting_a_window_of_another_session_changes_nothing` and
`closing_a_window_takes_its_panes_and_leaves_the_tab_to_its_left`.

Pane ids, which are now unique across the daemon rather than within a session:
`random_pane_sequences_never_issue_an_id_twice` is the arithmetic one — random
create, split, new-window, close and kill sequences across several sessions,
asserting at every step that **no id has ever been issued twice**, that no two
live panes share one, and that a live pane is in exactly one session. Around it,
`the_first_pane_of_two_sessions_is_two_different_ids` (both used to be
`pane:0@1`), `the_last_pane_of_a_session_does_not_hand_its_id_back`,
`a_closed_panes_id_never_names_the_next_pane` — the property an agent holding
`pane:7` depends on — and `restoring_the_pane_counter_never_reissues_an_id`.
The access check that goes with them is `artmd`'s, and so is its test:
unique ids are not permission to name another session's pane.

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

- A window's `name` is set when the window is created and read by nothing: no
  wire type carries it, so `artm` draws tabs by position. See
  [SPEC.md](SPEC.md#tabs).
- `tracing` is declared in `Cargo.toml` and unused: this crate makes no I/O
  calls, so it has nothing to log that its caller does not already know.
  (`smallvec` *is* used — `LayoutTree`'s children are a `SmallVec`.)
