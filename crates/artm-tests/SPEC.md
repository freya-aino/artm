# artm-tests — specification

**Status: accepted.** The last crate in the workspace to carry a `SPEC.md`,
which is itself the first requirement below. For what the five tests cover
today, see [README.md](README.md).

This crate has no library and no binary. It exists so that cargo compiles and
runs the files in `tests/`, and its specification is therefore about **what may
be put there** rather than about behaviour.

## Normative requirements

1. **A cross-crate test lives here, never at the workspace root.** The root
   manifest is virtual — `[workspace]` with `members` and no `[package]` — so
   cargo looks for integration tests inside a package and a file at
   `<repo>/tests/` is never compiled, never run, and never complained about.
   `cargo test --workspace` would report success having silently ignored it.
   That is the worst available outcome, because such a file *reads* like
   coverage: it has a name that states a requirement, it is in version control,
   and a reviewer scanning the tree counts it. A `tests/` directory beside the
   root `Cargo.toml` is dead code and must be moved here or deleted.
2. **A test belongs here only if no single crate can check it about itself.**
   The recurring case is *agreement*: every crate tests itself thoroughly
   against the types it defines, which is precisely the blind spot, because a
   crate cannot notice from the inside that it has started using a *different*
   `Size` from its neighbour — both compile. "It touches two modules" is not two
   crates, and a unit test beside the code it covers is cheaper to run, faster
   to fail and findable from the code.
3. **Nothing here forks, spawns a shell, or opens a pty.** `scripts/test.sh`
   runs this crate plainly — no `setsid`, unlike `artm-pty` — on the assumption
   that nothing in it touches a terminal. A pty test added here breaks that
   assumption silently, which is the failure mode the runner's rules exist to
   prevent. If one is genuinely needed it is `#[ignore]`d with a reason, as
   `artm-shell`'s `real_bash.rs` does, and arranged to be run deliberately.
4. **Nothing here is slow and nothing here reaches a network.** This crate runs
   on every push. A test that needs a model provider, or more than a second or
   two of CPU, goes behind `#[ignore]` or into a job of its own.
5. **No shared helpers in `src/lib.rs`.** A helper there becomes part of a
   package's public surface, and a helper two integration tests share is usually
   a sign that the thing being helped with belongs in the crate that owns it.
   Helpers go in the test file that needs them, or in `tests/common/mod.rs` if
   two files genuinely share one.
6. **A test here names the ADR it guards.** The value of a cross-crate test is
   that it fails when an argument made in one SPEC stops being true in another
   crate's code. A test that cannot say which argument it is defending probably
   belongs to one of the two crates instead.

## What is guarded here, and why it cannot be guarded elsewhere

| Claim | Whose argument it is | Why it spans crates |
|---|---|---|
| A `GridDelta` produced by one side and applied by the other reproduces the producer's screen | [ADR-0005](../artm-grid/SPEC.md) — transport grid deltas, not raw terminal bytes | The producing and applying halves are `artm-grid`'s and the carriage is `artm-proto`'s; neither crate can see both ends |
| A `Snapshot` survives the wire byte for byte | the same | as above |
| `TaskState` on an `artm_proto::RunEvent` *is* `artm_core`'s type, not a local copy | [ADR-0023](../artm-proto/SPEC.md#adr-0023--reserve-the-turn-protocols-bits-without-designing-its-messages) rule 6 — the protocol uses artm-core's own types | The day somebody redefines it locally to shed a dependency, a test here stops compiling, and that is the only warning anybody gets |
| Every `TaskState` variant survives the wire **at its own discriminant** | [ADR-0022](../artm-proto/SPEC.md) — postcard is not self-describing | postcard encodes an enum as a bare varint, so inserting a variant renumbers everything after it and an old peer decodes `Failed` as `Killed`. Nothing in either crate makes that a compile error |
| A delta for a larger screen degrades on a smaller client rather than failing | `artm-grid`'s resize rules against the client's mirror | The producer is a daemon-side grid and the consumer is a client-side one |

## Where the client/daemon tests went, and why not here

The README used to say that when a daemon existed, the client/daemon tests
would live here. They live in **`crates/artmd/tests/socket.rs`** instead, and
the reason is requirement 3: those tests bind a real unix socket, start the real
serve loop on a thread and point the real client at it. That is closer to
forking than to comparing two types, and it needs the daemon's own test
scaffolding — a `Harness` that owns a runtime directory, a lock and a thread.
Putting it here would have meant either relaxing requirement 3 for everybody or
giving this crate a dependency on `artmd`, which is the binary crate at the top
of the graph.

The rule that falls out, stated so the next person does not have to rediscover
it: **a test that needs one crate's scaffolding belongs to that crate, however
many crates it exercises.** This crate is for tests that need *nothing* but two
public APIs and a codec.

## What this crate will be asked for next

Recorded rather than promised, in the order they would earn their place:

- **Nothing, for the shipped example configuration.** This was the obvious
  candidate and it is already covered where it belongs:
  `artm-config`'s own `the_shipped_example_layers_load_as_a_real_configuration`
  copies `docs/examples/` into a temporary root and loads it through the real
  `Loader`, and `the_example_project_layer_sets_nothing_that_needs_exec` checks
  it against the trust gate. One crate can check that about itself, so
  requirement 2 keeps it out of here. It is recorded because the README listed
  it as this crate's for a long time, and an owed test that is not owed is worse
  than a gap.
- **`artm-core`'s ids are the same ids everywhere.** `SessionId`, `PaneId` and
  `RunId` are slot-map keys whose `from_parts` layout is relied on by
  `artm-proto`'s goldens, `artm-session`'s registry and the agent token in
  `artm-proto`'s handshake. One test that mints a token, parses it, and resolves
  it through a registry would guard a seam three crates share.
