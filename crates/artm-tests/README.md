# artm-tests

Cross-crate integration tests. No library, no binary — this crate exists only so
that cargo compiles and runs the files in `tests/`. What may go in them is
[SPEC.md](SPEC.md); what is in them today is below.

## Why a crate and not a `tests/` directory at the root

The root manifest is a **virtual** manifest: `[workspace]` with `members`, and no
`[package]`. Cargo looks for integration tests inside a *package*, so a file
placed at `<repo>/tests/` is never compiled and never run — and cargo says
nothing about it. `cargo test --workspace` reports success having silently
ignored the file.

That is the worst available outcome, because the file reads like coverage. It has
a test name that states a requirement, it is in version control, and a reviewer
scanning the tree will count it. So the rule is absolute: **a cross-crate test
goes in this crate, never at the workspace root.** If you find a `tests/`
directory beside the root `Cargo.toml`, it is dead code and should be moved here
or deleted.

## What belongs here

A test belongs in `artm-tests` when it checks something **no single crate can
check about itself**. The recurring case is agreement: each crate tests itself
thoroughly against types it defines, which is precisely the blind spot, because a
crate cannot notice that it has started using a *different* `Size` from its
neighbour — from the inside, both compile.

Concretely, this crate is the right home for:

- **Seams between crates.** A `GridDelta` produced by artm-grid, carried by
  artm-proto's codec, and applied by artm-grid on the other side. ADR-0005 rests
  on the claim that the producing and applying halves cannot disagree about what
  a delta means; that claim spans two crates, so it is checked here.
- **Shared-vocabulary identity.** That `artm_core::TaskState` on an
  `artm_proto::RunEvent` really is core's type and not a local copy of it. The
  day someone redefines it to shed a dependency, a test here stops compiling,
  which is the only warning anybody gets.
- **Wire-compatibility traps that span an ADR.** postcard encodes an enum as a
  bare varint discriminant, so inserting a variant in the middle of an enum
  silently renumbers everything after it and an old peer decodes `Failed` as
  `Killed`. Nothing in either crate makes that a compile error. See
  `tests/vocabulary.rs`.
- ~~**End-to-end loading of shipped example configuration.**~~ Landed in
  `artm-config` instead, which can check it about itself: see
  [SPEC.md](SPEC.md#what-this-crate-will-be-asked-for-next).

## What does not belong here

- **Anything a single crate can test.** A unit test in the module it covers is
  cheaper to run, faster to fail, and findable from the code. "It touches two
  modules" is not two crates.
- **Tests against `artm` or `artmd`.** Both were `fn main() {}` when this was
  written, so a test that spawned the daemon would have been testing an empty
  main. Both are real now, and the client/daemon tests still do not live here:
  they are in `crates/artmd/tests/socket.rs`, which binds a real socket and
  starts the real serve loop, and therefore needs the daemon's own scaffolding
  and the terminal-safety treatment below. See
  [SPEC.md](SPEC.md#where-the-clientdaemon-tests-went-and-why-not-here).
- **Anything that forks, spawns a shell, or opens a pty.** Not because such tests
  are unwelcome, but because they must be *opt-in*. CI runs this crate's tests
  plainly, without `setsid`, on the assumption that nothing here touches a
  terminal. A pty test added here would break that assumption silently. Mark it
  `#[ignore]` with a reason, as `artm-shell`'s `real_bash.rs` does, and arrange
  for it to be run deliberately.
- **Anything slow.** This crate runs on every push. A test that needs a network,
  a real model provider, or more than a second or two of CPU belongs behind
  `#[ignore]` or in a separate job.

## Running them

Use the repository's test runner rather than invoking cargo directly:

```sh
scripts/test.sh artm-tests     # or scripts/test.sh for every runnable crate
```

`scripts/test.sh` encodes the rules in [AGENT.md](../../AGENT.md): per-crate so a
breakage is isolated, both streams redirected to a log and stdin detached from
the terminal, every invocation timeout-bounded, no `--nocapture`, `setsid` for
`artm-pty` because it forks real children, and `artm-term` refused outright
because its test binary has killed its controlling session twice and the cause is
not understood. CI calls the same script, so a green local run and a green CI run
mean the same thing.
