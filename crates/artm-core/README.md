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
| `ids` | 7 typed ids packing slot + generation into a `u64` | 6 |
| `slotmap` | `SlotMap<K, V>`, `Key` | 7 |
| `task` | `TaskState`, `Confidence`, `OutcomeClass`, `Urgency` | 7 |

25 tests, all passing.

## What the tests pin down

The one that matters most is `slotmap::stale_key_does_not_alias_a_recycled_slot`
— the reason this crate hand-rolls a slot map at all, and the reason an id artm
published yesterday cannot address a pane created today. Alongside it:

- Geometry: `splits_tile_exactly_and_stay_inside`,
  `oversized_split_clamps_rather_than_overflowing`,
  `edges_do_not_overflow_at_u16_max`.
- Ids: `ids_of_the_same_slot_differ_by_generation`,
  `display_is_short_and_typeable_debug_shows_generation`,
  `serde_is_transparent`.
- Task state: `default_state_is_unknown_not_a_guess`,
  `only_failed_and_killed_are_terminal` (`Finished` is not — answering a
  finished run puts it back to work), `confidence_orders_from_low_to_certain`.

## Known gaps

- `bitflags` and `smallvec` are declared in `Cargo.toml` and used by nothing
  here. See the open decision at the end of [SPEC.md](SPEC.md).
- ~~`EpollToken` and `TokenKind` have no consumer anywhere in the workspace.~~
  **Closed by deletion, 2026-12-12.** The decision this gap was waiting on was
  taken when the daemon moved to tokio's current-thread scheduler
  ([ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset));
  the module just outlived it. The `token` module, its re-export from `lib.rs`
  and `SlotMap::get_raw` — the decode path from a word nobody packs — are gone,
  along with the five tests that were the only callers. That is the 5 this
  crate's test count dropped by. [SPEC.md](SPEC.md#epoll-token-packing--deleted-2026-12-12)
  records what the requirement was.
