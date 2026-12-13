# artm-provider

Model providers behind one trait, and the structured turn decision they return.

**Current state: the decision is complete, the loop that uses it exists, and no
turn has ever left the machine.** This line said "the loop that uses it is not"
complete; `artm-run` carries a turn loop with 90 tests and `artm-agent` drives
it, so what is actually missing is narrower and sharper — **a credential**.
One request can be made on purpose, though: `probe` asks
`/v1/messages/count_tokens` whether a credential, an endpoint and a model id
work, which is the question `artm provider check --probe` puts to a daemon. It
is free, unmetered and unstreamed, so it is the one call this crate can make
without spending anything, and it is five verdicts rather than a boolean
because the four failures send a user to four different places.
Everything that decides something — the request body, the SSE state machine, the
response interpretation, the retry rails, the cost ledger — is implemented and
tested with no network anywhere. One backend exists (Anthropic, over `reqwest`),
plus a replay harness that drives the same code from a recorded fixture, and a
transcript format so a conversation outlives the process holding it
([ADR-0040](../../SPEC.md#adr-0040--a-run-is-recoverable-and-the-transcript-is-what-makes-it-so)),
which `artm-run` now writes through on every turn of a real run.
This paragraph used to end "nothing calls any of it, because `artm-run` is still
empty"; `artm-run` carries 90 tests and a turn loop, so what is true now is
narrower — **no call has left this machine**, because there is no credential on
it. The design and the decision records are in [SPEC.md](SPEC.md).

## What is here

| Module | Contents | Tests |
|---|---|---|
| `model` | `Model`, `Effort`, `Pricing`, `Price` — ids, rates and the 400s | 11 |
| `cost` | `Cost`, `Usage`, `TurnSpend`, `Ledger` — integer nanodollars | 9 |
| `decision` | `Decision`, `TurnDecision`, `Refusal`, `Derivation`, `StopReason` | 12 |
| `conv` | `Conversation`, `Message`, `SystemPrompt`, `ToolSet`, `OutputBrief` | 16 |
| `interpret` | `interpret` — the pure function that replaced the classifier | 20 |
| `retry` | `classify`, `WireFailure`, `RetryPolicy`, `backoff` — eight rails | 17 |
| `sse` | `SseDecoder`, `Assembler`, `MessagesResponse` | 14 |
| `anthropic` | `AnthropicProvider`, `AnthropicConfig`, `build_request`, `Credential` | 17 |
| `provider` | `Provider`, `TurnPrompt`, `TurnFuture` | 1 |
| `probe` | `probe_body`, `classify`, `ProbeOutcome` — one free request that proves a configuration | 10 |
| `replay` | `ReplayProvider`, `Recording` | 9 |
| `transcript` | `Header`, `Writer`, `read`, `Restored`, `TranscriptError` — the on-disk conversation | 10 |
| `tests/replay.rs` | A five-turn recorded run, end to end | 11 |
| `tests/live_api.rs` | The real API — **ignored** | 2 ignored |

161 tests, all passing. 2 ignored, both deliberately.

## The shape the run loop builds against

```rust
pub enum Decision {
    Act(artm_shell::TurnIntent),   // Command | Question | Done
    Refused(Refusal),
}
```

Two variants, not four: the three actionable decisions are already an enum in
artm-shell, and the fourth case is not an intent but the absence of one. See
ADR-0017 for why this composes rather than restating.

`Decision::task_state()` is a `const fn` match — `Command → Working`,
`Question → AwaitingInput`, `Done → Finished`, `Refused → Failed`.
`TurnDecision` wraps it with the `Confidence`, the `Derivation`s behind any
confidence below `Certain`, the assistant turn's raw blocks for append-only
replay, every `tool_use.id` that needs answering, the `TurnSpend`, the latency
and the request id. `TurnDecision::into_request(budget)` hands back the
`artm_shell::TurnRequest` for a command and `None` for everything else.

## What the tests pin down

**The pivot's central claim**, that `AwaitingInput` is now a fact:
`an_ask_user_call_is_awaiting_input_as_a_fact_not_a_guess`,
`awaiting_input_arrives_at_certain_confidence_with_nothing_derived`,
`each_decision_projects_to_exactly_one_task_state`,
`a_question_from_a_structured_field_is_certain`,
`a_finished_decision_is_not_terminal_because_it_can_be_resumed`.

**The places artm has to choose, and chooses to stop**:
`a_text_only_turn_is_a_question_at_reduced_confidence_rather_than_a_guessed_finish`,
`a_finish_with_no_summary_degrades_rather_than_failing`,
`a_turn_with_no_narration_reports_a_derived_description_at_lower_confidence`,
`a_derived_decision_is_never_certain_and_names_what_was_derived`,
`confidence_is_certain_only_when_nothing_was_derived`.

**That a turn is one decision**:
`two_decisions_in_one_turn_are_refused_rather_than_resolved_by_picking_one`,
`parallel_tool_use_is_disabled_so_a_turn_cannot_contain_two_decisions`,
`a_refused_turn_still_names_every_tool_call_that_needs_an_answer`.

**The 400s that an older integration would walk into**, asserted as absences:
`the_request_body_sends_nothing_this_model_generation_rejects`,
`no_current_model_accepts_a_forced_tool_choice_or_disabled_thinking`,
`the_refusal_fallback_is_omitted_on_the_model_that_rejects_it`,
`a_near_miss_model_id_is_a_config_error_naming_the_alternatives`,
`no_model_id_carries_a_date_suffix`,
`the_bash_tool_is_declared_by_type_and_name_with_no_schema`,
`a_conversation_ending_on_an_assistant_turn_is_refused_as_a_prefill`,
`the_api_version_is_pinned_rather_than_tracking_whatever_the_server_defaults_to`.

**The retry rails**, one test per numbered rule:
`a_spend_cap_rate_limit_is_refused_rather_than_retried`,
`a_misconfiguration_is_fatal_and_never_retried`,
`malformed_tool_use_is_retried_exactly_once`,
`a_turn_truncated_at_max_tokens_is_refused_rather_than_retried`,
`an_absurd_retry_after_is_capped_rather_than_slept_through`,
`the_attempt_cap_turns_a_retryable_failure_into_a_refusal_naming_the_count`,
`two_runs_with_different_seeds_do_not_back_off_in_lockstep`,
`a_failure_that_outlasts_the_retries_becomes_a_failed_turn_with_a_reason`,
`a_misconfiguration_is_an_error_rather_than_a_failed_turn`.

**Caching, which fails silently or not at all**:
`the_cached_prefix_contains_nothing_that_changes_between_turns`,
`the_cached_prefix_is_byte_identical_on_every_turn_of_the_run`,
`a_system_prompt_too_short_to_cache_is_not_marked`,
`the_cache_estimate_counts_the_tool_definitions_because_they_render_first`,
`the_sliding_breakpoint_lands_on_the_previous_user_turn_not_the_newest`,
`the_tool_list_renders_in_the_same_order_every_time`.

**Append-only replay**, because an edited transcript is a 400 and not a cache
miss: `the_assistant_turn_is_replayed_unchanged_so_thinking_signatures_survive`,
`a_thinking_blocks_signature_survives_reassembly`,
`a_thinking_block_survives_the_whole_round_trip_unchanged`,
`a_block_type_this_build_does_not_know_is_passed_through_unchanged`.

**The streaming state machine**, at every chunk boundary:
`the_conclusions_are_the_same_whatever_the_read_boundaries`,
`a_stream_that_ends_before_message_stop_is_a_truncated_stream`,
`an_error_event_inside_a_200_stream_is_classified_like_a_status`,
`a_delta_for_a_block_that_never_started_is_ignored_rather_than_fatal`,
`a_recorded_json_body_and_its_stream_assemble_to_the_same_response`.

**Cost arithmetic, worked by hand** so a wrong total shows up as wrong rather
than plausible: `a_turn_is_priced_from_the_reported_usage_alone`,
`the_prompt_size_is_the_sum_and_not_the_input_token_field`,
`crossing_haikus_long_context_threshold_reprices_the_whole_request`,
`a_run_that_changes_model_is_billed_at_each_turns_own_rates`,
`the_ledger_reports_what_the_fixture_said_it_spent_and_not_an_estimate`.

**And that a credential never reaches a log**:
`a_credential_never_prints_its_secret`, which checks the manual `Debug` and then
checks it again through a struct that derives one.

## The recorded run

`tests/fixtures/agent-run.sse` is a five-turn run — build, test, ask, revert,
finish — as the SSE frames a real call delivers. It is replayed through the real
decoder, the real interpreter and the real retry rails; nothing is stubbed and
nothing waits on anything. `the_recorded_run_produces_the_expected_state_timeline`
asserts the timeline the deleted classifier existed to approximate:

```text
Working → Working → AwaitingInput → Working → Finished
```

The fixture is hand-written against the published event shapes rather than
captured, for the reason given in SPEC.md §8: a capture carries a signed
thinking block bound to one account's conversation.

## Known gaps

- **No model call has been made outside a test.** The loop that calls this
  crate exists — `artm-run`'s `turn::drive`, driven by `artm-agent`, one process
  per agent — and it assembles tool results from a `TurnOutcome`, applies a
  budget and decides when a run is over. What has never happened is that loop
  reaching the real API: the one request this workspace makes on purpose is the
  free `count_tokens` probe behind `artm provider check`.
- **A run-level budget exists elsewhere.** `Ledger` reports and refuses
  nothing, which is this crate's decision; the refusing is
  [`artm-run`'s](../artm-run/SPEC.md#adr-0028--a-ceiling-stops-a-run-as-failed-and-names-the-key-to-raise),
  against `run.max_turns`, `run.max_wall` and `run.max_tokens`, checked before
  the call rather than after it. What is still missing is a *spend* ceiling in
  nanodollars: the ledger counts them and no ceiling consults them.
- **`bash` restart is refused, not implemented.** `{"restart": true}` comes back
  as `RefusalKind::UnsupportedToolInput` with a reason the model can act on. It
  needs a `TurnIntent::RestartShell` in artm-shell, which is a change in someone
  else's crate and is recorded rather than made.
- **The live suite has never been run** in this repository. Both tests in
  `tests/live_api.rs` are `#[ignore]`d and need a credential; they are the only
  thing that would notice the API changing under us, and they are currently
  aspirational. Run them with:

  ```sh
  ANTHROPIC_API_KEY=... cargo test -p artm-provider --test live_api -- --ignored
  ```

- **Haiku 5.5's cache-read rate is derived**, not quoted. The generic ~0.1x rule
  is applied; it is the one figure in `model.rs` that is not a published number,
  and it says so at the site.
- **The 512-token cache minimum is judged by a byte heuristic** (four bytes to
  the token over the tools plus the static prompt). It is used only to decide
  whether to place a marker and never to bill anything, but it means a prompt
  near the boundary could be marked wrongly in either direction. A
  `count_tokens` call would make it exact at the cost of a round trip.
- **Credential resolution is not here.** `Credential::from_env` reads
  `ANTHROPIC_API_KEY` and `ANTHROPIC_AUTH_TOKEN` and nothing else — no stored
  OAuth profile, no refresh, no workload identity federation. `artm-config`'s
  `CredentialSource` can also name a file or a command, and resolving those is
  owed by `artm-run`; this crate takes an already-resolved `Credential` on
  purpose.
- **One backend.** The trait exists so the run loop is not written against
  `reqwest`, not because a second provider is planned.
