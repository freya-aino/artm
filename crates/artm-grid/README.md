# artm-grid

Terminal grid emulation, RLE scrollback, damage tracking and grid deltas.

**Current state: implemented.** The same `Grid` runs on both sides of the wire,
and the delta round-trip property it rests on is tested. The model and its
reasoning are in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `cell` | `Cell` (16 bytes), `CellText`, `Attrs`, `Color`, `Underline`, `GraphemeArena` | 6 |
| `row` | `Row`, `Run`, `RowDamage` | 9 |
| `grid` | `Grid`, `Reflow`, `MAX_WINDOW_ROWS` — emulation state, deltas, snapshots and windows | 31 |
| `perform` | `vte::Perform`: escape sequences to grid mutations, `Unhandled` | 5 |
| `damage` | `Damage`, `ScrollDelta` — grid-level accumulation | 5 |
| `delta` | `GridDelta`, `GridOp`, `Snapshot`, `Cursor`, `ModeFlags` | 4 |
| `scrollback` | `Scrollback`, `ScrollRow`, `Limits`, `truncation_marker` | 7 |

75 tests, all passing.

## What the tests pin down

The load-bearing ones are the round-trips, because they are what make delta
transport safe: `delta_roundtrip_makes_two_grids_identical`,
`delta_roundtrip_survives_many_batches`,
`scroll_delta_roundtrips_to_the_same_content`,
`snapshot_restore_reproduces_the_grid`.

Scrollback is bounded in **bytes** as well as rows, because a row's cost varies
by more than an order of magnitude once the grapheme arena is counted, and that
is arithmetic worth a property test:
`retained_rows_and_bytes_stay_within_both_budgets_and_only_the_oldest_leave`
feeds random content under six budgets and holds the running byte total to the
cost of what is retained, what is retained to the newest rows pushed, and
`dropped` to the difference. Then the boundaries:
`a_row_larger_than_the_whole_budget_is_retained_alone`,
`a_zero_byte_budget_keeps_exactly_one_row`,
`wide_graphemes_hit_the_byte_cap_at_a_far_lower_row_count_than_ascii`,
`an_interned_row_is_charged_for_its_arena_entries`,
`a_chunk_is_not_dropped_when_only_part_of_it_is_surplus`, and
`dropped_stays_truthful_after_a_byte_driven_eviction` — which is the one that
keeps a page-up drawing the history it names.

Then the cheapness claims: `streaming_output_emits_one_scroll_region_op`,
`single_character_edit_patches_a_single_cell`,
`an_idle_grid_produces_an_empty_delta`,
`mostly_blank_rows_compress_hard`,
`eviction_drops_whole_chunks_and_counts_them`,
`repeated_scrolls_of_one_region_coalesce`.

And the emulation corners that are easy to get wrong:
`deferred_wrap_does_not_scroll_until_the_next_glyph`,
`autowrap_off_overwrites_the_last_column`,
`wide_glyph_occupies_two_cells_with_a_spacer`,
`combining_mark_attaches_to_the_preceding_cell`,
`scroll_region_confines_line_feeds`,
`escape_sequence_split_across_feeds_is_still_parsed`,
`cell_is_sixteen_bytes`.

Reading history is bounded, and that is what the window tests are about:
`a_window_above_the_viewport_serves_the_rows_the_grid_retains`,
`every_row_a_window_serves_is_the_line_that_index_names`,
`a_window_larger_than_the_cap_is_cut_back_to_it_from_the_anchor`,
`a_window_never_exceeds_its_bounds_whatever_it_is_asked_for`, and
`the_viewport_clamp_on_the_old_snapshot_path_is_unchanged` — which is the one
that keeps every pre-existing caller paying one screen for an attach.

Deliberate non-features are tested as such:
`rewrap_is_refused_rather_than_approximated`,
`unhandled_sequences_are_counted_not_fatal`.

## Known gaps

- `unicode-segmentation` and `smallvec` are declared in `Cargo.toml` and used by
  nothing. Combining marks work, but per `char` rather than by a segmentation
  pass — see the open decisions in [SPEC.md](SPEC.md).
- Rewrap on resize is refused, not implemented. That is the specified behaviour
  for now, not an oversight, but it is the most likely thing a user will ask for.
- `Unhandled` counts sequences the emulator ignores; nothing yet surfaces those
  counters to a user, because no daemon or client exists to report them.
