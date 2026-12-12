# artm-core

Shared ids, geometry, errors and the generational slot map used across artm.

**Current state: complete.** This crate is pure data and pure logic — no I/O, no
syscalls, `unsafe_code = "forbid"` — so there was nothing in it to stub. The
intended design is in [SPEC.md](SPEC.md); everything that document requires is
implemented and under test.

## What is here

| Module | Contents | Tests |
|---|---|---|
| `error` | The 8-variant `Error` crossing crate boundaries, plus `Result` | 1 |
| `geom` | `Size`, `Pos`, `Rect`, `Region`, `Dir` | 4 |
| `ids` | 8 typed ids packing slot + generation into a `u64` | 6 |
| `slotmap` | `SlotMap<K, V>`, `Key` | 7 |
| `task` | `TaskState`, `Confidence`, `OutcomeClass`, `Urgency` | 7 |
| `token` | `EpollToken`, `TokenKind` | 5 |

30 tests, all passing.

## What the tests pin down

The two that matter most are `slotmap::stale_key_does_not_alias_a_recycled_slot`
— the reason this crate hand-rolls a slot map at all — and
`token::fields_do_not_bleed_into_each_other`, which guards the bit packing the
daemon's event loop decodes on every wakeup. Alongside them:

- Geometry: `splits_tile_exactly_and_stay_inside`,
  `oversized_split_clamps_rather_than_overflowing`,
  `edges_do_not_overflow_at_u16_max`.
- Ids: `ids_of_the_same_slot_differ_by_generation`,
  `display_is_short_and_typeable_debug_shows_generation`,
  `serde_is_transparent`.
- Task state: `default_state_is_unknown_not_a_guess`,
  `only_failed_and_killed_are_terminal` (`Finished` is not — answering a
  finished run puts it back to work), `confidence_orders_from_low_to_certain`.
- Tokens: `unknown_kind_decodes_to_none_rather_than_panicking`.

## Known gaps

- `bitflags` and `smallvec` are declared in `Cargo.toml` and used by nothing
  here. See the open decision at the end of [SPEC.md](SPEC.md).
- `EpollToken` and `TokenKind` have no consumer anywhere in the workspace. The
  daemon exists now and does not use them: it drains ptys on a frame tick rather
  than waking on an `epoll` event, which `artmd`'s SPEC argues for and bounds.
  So this is dead vocabulary waiting on a decision — either the daemon moves to
  `epoll` and decodes these, or they go. See [artmd](../artmd/SPEC.md).
