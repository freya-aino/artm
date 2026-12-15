//! The real API, over the real network. Ignored by default.
//!
//! Ignored and run deliberately, for the same reason `artm-shell`'s
//! `real_bash.rs` is: it reaches outside the process. This one spends the
//! user's money and needs a credential, which makes it strictly worse than that
//! one to run by accident.
//!
//! ```text
//! ANTHROPIC_API_KEY=... cargo test -p artm-provider --test live_api -- --ignored
//! ```
//!
//! Its job is the one thing no amount of replay covers: that the request artm
//! builds is still a request this API accepts. Every other test in this crate
//! asserts that the body contains no `temperature`, names `claude-opus-5-5`,
//! sends `tool_choice: auto` and declares `bash_20250124` — but all of those
//! assertions are against artm's own idea of the API. The wire is a promise to
//! another program, and that program changes. Only this test notices when a
//! parameter is retired, a beta header stops being accepted, or a model id is
//! withdrawn.
//!
//! It is written to cost as little as possible: Haiku, one trivial turn, a low
//! effort, and a `max_tokens` just large enough for a tool call.

use artm_provider::{
    AnthropicConfig, AnthropicProvider, Conversation, Credential, Effort, Model, OutputBrief,
    Provider, SystemPrompt, ToolSet, TurnPrompt,
};
use artm_shell::Budget;

fn block_on<T>(fut: impl std::future::Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime");
    tokio::task::LocalSet::new().block_on(&rt, fut)
}

#[test]
#[ignore = "talks to the real API: needs a credential and spends money"]
fn a_live_turn_returns_a_decision_and_a_usage_report() {
    let credential = Credential::from_env().expect("set ANTHROPIC_API_KEY");
    let config = AnthropicConfig {
        model: Model::Haiku55,
        effort: Some(Effort::Low),
        max_tokens: 2_048,
        ..AnthropicConfig::default()
    };
    let mut provider =
        AnthropicProvider::new(config, credential, 1).expect("a provider from the environment");

    let brief: OutputBrief = Budget::default().into();
    let convo = Conversation::new(
        SystemPrompt::harness(ToolSet::full(), brief),
        "Run `echo hello` and then finish. Do nothing else.",
    );
    let prompt = TurnPrompt::new(&convo);
    let decision = block_on(provider.turn(&prompt)).expect("a live turn");

    // Not asserting *which* decision: the model chooses, and a test that
    // demanded a particular choice would be testing the model rather than the
    // client. What must hold is that the turn is accounted for.
    assert!(decision.spend.usage.output_tokens > 0, "a turn with no output tokens is suspicious");
    assert_eq!(decision.spend.model, Model::Haiku55);
    assert!(decision.spend.cost.expect("a known model is priced").nanodollars() > 0);
    assert_eq!(provider.ledger().turns, 1);
    assert!(decision.request_id.is_some(), "the request-id header is what support asks for");
}

/// Prompt caching is the difference between an affordable long run and an
/// unaffordable one, and the usage fields are the only ground truth that it is
/// working. Two identical requests; the second must read.
#[test]
#[ignore = "talks to the real API twice: needs a credential and spends money"]
fn a_second_identical_request_reads_the_prefix_from_cache() {
    let credential = Credential::from_env().expect("set ANTHROPIC_API_KEY");
    let config = AnthropicConfig {
        model: Model::Haiku55,
        effort: Some(Effort::Low),
        max_tokens: 2_048,
        ..AnthropicConfig::default()
    };
    let mut provider = AnthropicProvider::new(config, credential, 2).expect("a provider");

    let brief: OutputBrief = Budget::default().into();
    let convo = Conversation::new(
        SystemPrompt::harness(ToolSet::full(), brief),
        "Ask me which directory to work in.",
    );

    let first = {
        let prompt = TurnPrompt::new(&convo);
        block_on(provider.turn(&prompt)).expect("the first turn")
    };
    let second = {
        let prompt = TurnPrompt::new(&convo);
        block_on(provider.turn(&prompt)).expect("the second turn")
    };

    assert!(
        first.spend.usage.cache_creation_input_tokens > 0,
        "the first request should have written the prefix: {:?}",
        first.spend.usage
    );
    assert!(
        second.spend.usage.cache_read_input_tokens > 0,
        "the second identical request read nothing from cache, so something in the prefix \
         changed between turns: {:?}",
        second.spend.usage
    );
}
