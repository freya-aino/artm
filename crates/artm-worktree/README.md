# artm-worktree

Git worktree lifecycle: origin tracking, status sampling, and the removal rails.

**Current state: complete, and called from both ends.** The rails, the origin
model, the porcelain parsers, the templating and the real `git` backend are all
implemented and tested. Two callers now exist: `artmd` creates a worktree when
it spawns a harness into a pane, through a `Box<dyn GitBackend>` injected at
construction so the path is testable with no repository in sight, and
`artm-agent` creates its own at startup with `GitCli` when nothing handed it
one. Exactly one of the two makes it for any given agent. The removal half has a caller
too, as of `artm worktree rm`: `artmd` samples a worktree's status, runs these
rails, runs the `worktree.pre_remove` hook and then calls `remove_worktree`,
all on a blocking thread. What has never happened is any of that against a
real repository — the rails are driven by a scripted backend in `artmd`'s own
tests, so no rail has yet refused a removal somebody actually asked for. The design, the
rails and ADR-0006 and ADR-0009 are in [SPEC.md](SPEC.md).

> **This crate was `artm-agent`, and these documents said so until this pass.**
> Commit `e4b8176` dissolved `artm-agent` when artm became the harness rather
> than a driver of harnesses. The `harness`, `mcp`, `classify` and `cache`
> modules — about 3,200 lines, including 24 classifier tests and the eleven cache
> collection rails — were **deleted**, not moved here, because a harness that
> dispatched the command does not need to infer what the command did. `template`
> and `worktree` moved over unchanged, and the `git` backend behind the rails
> became real at the same time. See
> [ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)
> and [ADR-0035](../../SPEC.md#adr-0035--split-artm-agent-into-five-crates).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `template` | `${var}` expansion with filters, `Vars`, `expand` | 14 |
| `worktree` | `check_removable`, `Refusal`, `RemovalContext`, `Origin`, `Status`, `Changes`, `Worktree`, `Reconciliation` | 13 |
| `worktree` (git) | `GitBackend`, `GitCli`, `parse_worktree_list`, `parse_status_v2`, `parse_status_files`, `parse_numstat`, `parse_git_version` | 19 |
| `tests/git_cli.rs` | `GitCli` against real scratch repositories | 7 |

**64 tests, all passing.** The split of `worktree`'s 32 between the rails and the
git layer is by subject rather than by file; they live in one module.

Dependencies: `artm-core`, `serde`, `tracing`, and the `git` binary at run time.
No async, no network, no terminal — deliberately, and
[SPEC.md](SPEC.md#scope-and-stance) says why it must stay that way.

## What the tests pin down

**The rails get the heaviest coverage**, because they are what stands between a
tool that removes directories and someone's uncommitted work:

- `any_uncommitted_change_blocks_removal_including_untracked`,
  `unpushed_and_unmerged_commits_block_removal`,
  `stashes_referencing_the_worktree_block_removal`,
  `a_live_process_or_session_blocks_removal`,
  `a_locked_worktree_is_refused`,
  `dangerous_paths_are_refused`,
  `home_itself_is_refused_even_at_sufficient_depth`,
  `a_path_git_does_not_know_is_refused`,
  `unknown_status_blocks_removal`,
  `adopted_and_primary_worktrees_are_not_auto_removable`,
  `auto_prune_is_confined_to_the_configured_root`,
  `all_applicable_refusals_are_reported_together`.
- The two that pin the *escape hatches* rather than the refusals:
  `an_adopted_worktree_can_be_removed_explicitly` and
  `a_recent_worktree_is_not_auto_pruned_but_may_be_removed_explicitly`. A rail
  that cannot be overridden deliberately is a rail users route around.
- `a_clean_orphaned_artm_worktree_may_be_removed` is the one that keeps the set
  honest: without it, a `check_removable` that refused everything would pass.

**The porcelain parsers are tested on the shapes that actually break them**, not
on a single happy sample: `worktree_list_reads_path_branch_and_head`,
`worktree_list_skips_the_bare_repository` — the one that stops the primary
checkout looking removable — `worktree_list_handles_detached_and_unknown_keys`,
`worktree_list_tolerates_a_missing_blank_line`,
`worktree_list_of_nothing_is_empty_not_an_error`,
`status_v2_counts_staged_modified_untracked_and_conflicts`,
`status_v2_reads_ahead_behind_and_upstream`,
`status_v2_without_an_upstream_line_has_no_upstream`, and
`status_v2_of_a_clean_tree_is_clean`.

**Failing to find or run `git` is tested as a first-class outcome**:
`a_missing_git_binary_is_reported_as_not_found`,
`a_git_failure_carries_its_stderr` — which is what `artm-core`'s
`Error::Subprocess` exists for — `git_versions_are_parsed_and_gated`, and
`the_real_git_version_can_be_read`, which reads the version of the `git` on the
machine running the test rather than a fixture.

**`tests/git_cli.rs` drives the real binary** against scratch repositories it
creates and removes: `version_parses_and_is_new_enough`,
`a_fresh_repo_lists_exactly_itself`,
`adding_a_worktree_creates_the_branch_and_lists_it`,
`adding_a_worktree_for_an_existing_branch_checks_it_out`,
`status_sees_modified_untracked_and_unmerged_work`,
`removing_a_clean_worktree_works_and_a_dirty_one_is_refused_by_git`, and
`prune_succeeds_on_a_healthy_repo`. The fifth of those is the valuable one: it
builds a tree with modified, untracked *and* unmerged work and checks the parser
reads all three, which is the join between `GitCli` and the rails that a unit
test cannot reach.

Because it spawns `git` and writes scratch directories, `scripts/test.sh` runs
this crate under `setsid`.

**Templates refuse to guess**:
`an_unknown_variable_is_an_error_naming_the_alternatives`,
`an_empty_value_is_not_the_same_as_a_missing_one`,
`defaults_cover_missing_variables_only`,
`unterminated_expressions_are_rejected`, `an_unknown_filter_is_an_error`,
`json_escaping_survives_a_real_parse`,
`base64_matches_the_standard_encoding`,
`the_shell_quote_filter_survives_embedded_quotes`,
`the_slug_filter_makes_a_branch_into_a_path_component`,
`filters_chain_left_to_right`, `multibyte_text_is_preserved`, and
`expanding_a_list_expands_every_element`.

## Two questions, two types

`Status` answers *may this be deleted*. `Changes` answers *has an agent done
anything here* — the question behind `] w`, `[ w` and the sidebar's `±` marker.
They are not a summary of one another:

- A worktree whose branch is **pushed** has no unpushed work and plenty of
  changes. `Status::has_unpushed_work` says no; `Changes` says yes.
- A worktree with a **stash** and nothing else has work worth keeping and no
  changes. `Status` refuses a removal; `Changes` reports nothing.

`Changes` is a union of uncommitted paths — untracked included — and commits the
worktree has that the ref it was branched from does not. `GitBackend::changes`
takes that base ref from the caller, because only the caller recorded it, and
falls back to "commits reachable from no remote" when it cannot be resolved.
[SPEC.md](SPEC.md#what-changed-means-and-why-it-is-not-status) argues every
clause of that from what somebody pressing the key is asking for, including the
two things it leaves out.

**An error from `changes` is an unknown and never a zero.** The type cannot
express "not sampled" on purpose: that is the absence of a `Changes`, so nothing
downstream can render no information as a clean tree.

## Known gaps

> **The old version of this section said `GitBackend` returns
> `Error::Unsupported` and called that "the main implementation work remaining in
> this crate". That has been false since commit `e4b8176`.** `GitCli` implements
> every method. It builds its argv through one `run` helper, parses
> `worktree list --porcelain` and `status --porcelain=v2 --branch
> --untracked-files=all`, checks the binary's version before trusting either, and
> is covered by 7 integration tests against real repositories. The trait's
> methods still *default* to `Unsupported`, which is what a reader skimming the
> trait definition sees — but `GitCli` overrides all of them.

- **No rail has refused a real removal.** Both halves are wired —
  creation by `artmd`'s `SpawnHarness` and `artm-agent`'s startup, removal by
  `artm worktree rm` — and every test of the removal path drives a scripted
  `GitBackend`, because a test that made a repository and deleted a worktree
  would be a test that forks `git` four times. The join below is the same gap
  seen from the other side.
- **The rails and the backend are not tested together.** `tests/git_cli.rs`
  exercises the backend; the unit tests exercise the rails against hand-built
  `Status` values. No test builds a `RemovalContext` from a `Status` that `GitCli`
  actually parsed and then performs the removal. That join is where a mismatch
  between what the rails expect and what the parser produces would hide, and it
  is the most valuable test this crate does not have.
- **Lock state is not parsed.** `parse_status_v2` does not read it — rail 5
  depends on it, and it must be sampled separately and assembled by a caller
  that does not exist yet.
- ~~**`src/lib.rs:6` has an unresolved intra-doc link** to `Origin`.~~
  **Closed.** `lib.rs` re-exports `Origin` from `worktree`, so the link resolves
  and the Docs gate passes — no module path was needed in the end. Worth noting
  that this bullet also claimed the gate was "red partly because of it", and the
  gate has been green since the two links it named were fixed.
- ~~**Half of ADR-0009 has lost its subject.**~~ **It has one again.** The
  redirect-don't-link stance was written for the deleted cache layer, and
  [the deferred ephemeral root](../../SPEC.md#considered-and-deferred-the-ephemeral-root) gave it back
  its subject: an ephemeral root means an ephemeral `$HOME`, so something has to
  point `CARGO_HOME` and its peers at a store that survives, and this is the
  paragraph that says how. The ADR also carried a claim that expired — that
  overlay mounts "need privileges" — which has not been true since Linux 5.11.
  See [SPEC.md](SPEC.md#adr-0009--track-what-we-made-report-the-rest-redirect-dont-link).
- **`examples/harnesses/` is gone, not empty.** The old README listed it as a
  specified-but-missing deliverable. Harness files no longer exist as a concept,
  so there is nothing owed. The committed configuration examples live in
  [`docs/examples/`](../../docs/examples/README.md).
