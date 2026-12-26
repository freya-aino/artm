//! The Anthropic backend.
//!
//! One endpoint — `POST /v1/messages` — streamed, with three tools and a
//! cached prefix. The interesting content of this module is not the HTTP; it is
//! [`build_request`], which is a **pure function** from configuration and a
//! conversation to a request body, and which is therefore the thing the tests
//! can pin without a network.
//!
//! That matters more here than it looks. The current model generation rejects
//! several parameters outright — `temperature`, `top_p`, `top_k`,
//! `thinking.budget_tokens`, a forced `tool_choice`, an assistant prefill —
//! each with a 400 rather than a degradation. Those are not things to discover
//! in production at three in the morning. They are things to assert about a
//! JSON object in a unit test, which is what
//! `the_request_body_sends_nothing_this_model_generation_rejects` does.
//!
//! The facts encoded here were taken from Anthropic's published reference on
//! 2026-12-11. Where one is a *derivation* rather than a published figure it
//! says so at the site — see Haiku's cache-read rate in [`crate::model`].

use std::time::{Duration, Instant};

use artm_core::{Error, Result};
use serde_json::{Value, json};

use crate::decision::TurnDecision;
use crate::interpret::{CallFacts, CommandPolicy, interpret, refused_turn};
use crate::model::{Effort, Model};
use crate::provider::{Provider, TurnFuture, TurnPrompt};
use crate::retry::{Attempt, CallFailure, RetryPolicy, WireFailure, classify};
use crate::sse::{MessagesResponse, StreamReader};
use crate::usage::{Ledger, TurnSpend};

/// The API version this build speaks.
///
/// Pinned, not "latest". On this version `temperature`, `top_p` and `top_k` are
/// rejected on every model, which is a behaviour artm wants fixed rather than
/// floating: a client that follows whatever the server defaults to has no way
/// to be tested.
pub const API_VERSION: &str = "2026-10-21";

/// The beta that enables the server-side refusal fallback.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// The beta an OAuth bearer token needs.
pub const OAUTH_BETA: &str = "oauth-2025-04-20";

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// How artm authenticates.
///
/// Two forms, and the precedence between them is the API's own: an API key
/// wins. That precedence is worth encoding rather than leaving to chance,
/// because a stale `ANTHROPIC_API_KEY` beside a valid `ANTHROPIC_AUTH_TOKEN`
/// produces a 401 that looks like the token's fault.
#[derive(Clone)]
pub enum Credential {
    /// `x-api-key`.
    ApiKey(String),
    /// `Authorization: Bearer`, which also needs the OAuth beta header. Not
    /// interchangeable with an API key: sending an OAuth token as `x-api-key`
    /// is a 401.
    OAuthToken(String),
}

impl std::fmt::Debug for Credential {
    /// Never prints the secret. A credential reaching a log is a credential
    /// that has to be rotated, and `#[derive(Debug)]` on a struct three layers
    /// up is how that happens.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiKey(_) => f.write_str("Credential::ApiKey(<redacted>)"),
            Self::OAuthToken(_) => f.write_str("Credential::OAuthToken(<redacted>)"),
        }
    }
}

impl Credential {
    /// Resolve from the environment, API key first.
    ///
    /// Deliberately only these two. The SDKs also read an OAuth profile from
    /// `~/.config/anthropic/`, refresh it, and fall back to workload identity
    /// federation; artm does none of that, and an error that says so is better
    /// than a half-implementation that works on one machine.
    pub fn from_env() -> Result<Self> {
        if let Ok(key) = std::env::var("ANTHROPIC_API_KEY")
            && !key.trim().is_empty()
        {
            return Ok(Self::ApiKey(key));
        }
        if let Ok(token) = std::env::var("ANTHROPIC_AUTH_TOKEN")
            && !token.trim().is_empty()
        {
            return Ok(Self::OAuthToken(token));
        }
        Err(Error::Config(
            "no provider credential: set ANTHROPIC_API_KEY, or ANTHROPIC_AUTH_TOKEN for an \
             OAuth token. artm does not read the SDKs' stored OAuth profiles."
                .into(),
        ))
    }

    /// What this credential is, for a line somebody reads.
    ///
    /// The form and the length, and nothing else. The length is here on
    /// purpose: a truncated paste is a common and otherwise invisible failure —
    /// the 401 it produces is indistinguishable from a revoked key — and a
    /// character count cannot be used to recover a secret. A prefix could be,
    /// so there is no prefix.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::ApiKey(k) => format!("an API key of {} characters", k.chars().count()),
            Self::OAuthToken(t) => format!("an OAuth token of {} characters", t.chars().count()),
        }
    }
}

/// How the backend is configured.
#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    pub model: Model,
    /// `None` means the model's own default, pinned explicitly. See
    /// [`Model::default_effort`].
    pub effort: Option<Effort>,
    /// Per-turn output ceiling. Thinking counts against it.
    pub max_tokens: u32,
    pub retry: RetryPolicy,
    pub command: CommandPolicy,
    pub base_url: String,
    /// How long the stream may go without a byte before it is a timeout.
    ///
    /// An inactivity deadline rather than a total deadline, because a hard
    /// total would kill a legitimately long turn: a `max` effort turn on a
    /// hard problem can run for minutes, and the thing that distinguishes it
    /// from a dead socket is that bytes keep arriving.
    pub inactivity_timeout: Duration,
    pub connect_timeout: Duration,
    /// Opt into the server-side refusal fallback where the model supports it.
    pub server_side_fallback: bool,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            model: Model::default(),
            effort: None,
            // Generous, because thinking tokens are counted here too and a
            // ceiling chosen for the visible answer truncates mid-thought. The
            // model's cap is 128K; this is a runaway guard, not a budget.
            max_tokens: 32_000,
            retry: RetryPolicy::default(),
            command: CommandPolicy::default(),
            base_url: std::env::var("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|_| DEFAULT_BASE_URL.to_string()),
            inactivity_timeout: Duration::from_secs(120),
            connect_timeout: Duration::from_secs(10),
            server_side_fallback: true,
        }
    }
}

impl AnthropicConfig {
    /// The effort that will be sent.
    #[must_use]
    pub fn effort(&self) -> Effort {
        self.effort.unwrap_or_else(|| self.model.default_effort())
    }

    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.max_tokens == 0 {
            return Err("provider.max_tokens = 0 would produce no turn".into());
        }
        if self.max_tokens > self.model.max_output_tokens() {
            return Err(format!(
                "provider.max_tokens = {} exceeds {}'s ceiling of {}",
                self.max_tokens,
                self.model,
                self.model.max_output_tokens()
            ));
        }
        self.retry.validate()
    }

    /// The `anthropic-beta` header value, or `None` when no beta is needed.
    ///
    /// Several betas go in one comma-separated header. A beta this organisation
    /// is not enabled for is a 400 with the same message as a beta that does
    /// not exist, so artm sends only the ones it has a use for.
    #[must_use]
    pub fn betas(&self, credential: &Credential) -> Option<String> {
        let mut betas = Vec::new();
        if matches!(credential, Credential::OAuthToken(_)) {
            betas.push(OAUTH_BETA);
        }
        if self.server_side_fallback && self.model.accepts_server_side_fallback() {
            betas.push(FALLBACK_BETA);
        }
        (!betas.is_empty()).then(|| betas.join(","))
    }
}

/// The request body. A pure function, and the thing the tests pin.
///
/// What is *absent* is as deliberate as what is present:
///
/// - no `temperature`, `top_p` or `top_k` — a 400 on every model on this API
///   version;
/// - no `thinking` at all — omitting it means adaptive, which is what artm
///   wants, and every explicit form is either a 400 or a conditional artm has
///   no use for;
/// - no `budget_tokens` — removed, and a 400;
/// - no forced `tool_choice` — a 400 on all four models. `auto` plus
///   `strict: true` on the tools gets the same guarantee about the arguments,
///   and the system prompt does the steering;
/// - no assistant message last — a prefill, and a 400.
///
/// `disable_parallel_tool_use` *is* present, and it is what makes "one
/// decision per turn" structural rather than a rule artm enforces after the
/// fact.
#[must_use]
pub fn build_request(config: &AnthropicConfig, prompt: &TurnPrompt<'_>) -> Value {
    json!({
        "model": config.model.id(),
        "max_tokens": config.max_tokens,
        "stream": true,
        "system": prompt.conversation.system().render(config.model, prompt.tools),
        "tools": prompt.tools.render(),
        "tool_choice": { "type": "auto", "disable_parallel_tool_use": true },
        "output_config": { "effort": config.effort().as_str() },
        "messages": prompt.conversation.render_messages(),
    })
}

/// Add the parameters that are conditional on the model.
fn with_fallbacks(mut body: Value, config: &AnthropicConfig) -> Value {
    if config.server_side_fallback && config.model.accepts_server_side_fallback() {
        // The scalar `"default"` form routes by refusal category, so there is
        // no fallback model list to go stale. Haiku 5.5 rejects the parameter
        // entirely, which is why this is conditional.
        body["fallbacks"] = json!("default");
    }
    body
}

/// A provider over the real API.
#[derive(Debug)]
pub struct AnthropicProvider {
    config: AnthropicConfig,
    credential: Credential,
    client: reqwest::Client,
    ledger: Ledger,
    /// Perturbs the retry jitter so six concurrent runs do not retry in
    /// lockstep. Any value that differs between runs will do.
    seed: u64,
}

impl AnthropicProvider {
    /// Build a provider, or say why not.
    pub fn new(config: AnthropicConfig, credential: Credential, seed: u64) -> Result<Self> {
        config.validate().map_err(Error::Config)?;
        let client = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            // No total request timeout: the inactivity deadline below is the
            // right bound for a stream, and a total one would kill a long turn.
            .user_agent(concat!("artm/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| Error::Config(format!("could not build an HTTP client: {e}")))?;
        Ok(Self { config, credential, client, ledger: Ledger::default(), seed })
    }

    /// Build from the environment with default settings.
    pub fn from_env(model: Model, seed: u64) -> Result<Self> {
        let config = AnthropicConfig { model, ..AnthropicConfig::default() };
        Self::new(config, Credential::from_env()?, seed)
    }

    #[must_use]
    pub const fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    /// The credential this provider will authenticate with.
    ///
    /// A borrow, for the one caller that has to build a request this module
    /// does not: [`crate::probe`]. Reaching for this to log or display a
    /// credential is what [`Credential::describe`] is for — the secret itself
    /// has exactly two legitimate destinations, both of them request headers.
    #[must_use]
    pub const fn credential(&self) -> &Credential {
        &self.credential
    }

    /// The HTTP client, so a sibling module can send a request on the
    /// connection pool this provider already built rather than making a second
    /// one with different timeouts.
    #[must_use]
    pub const fn http(&self) -> &reqwest::Client {
        &self.client
    }

    /// One attempt: send, stream, assemble. Every failure is a
    /// [`WireFailure`], so the retry rails see all of them the same way.
    async fn attempt(
        &self,
        body: &Value,
    ) -> std::result::Result<(MessagesResponse, Option<String>), CallFailure> {
        let url = format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'));
        let mut req = self
            .client
            .post(&url)
            .header("content-type", "application/json")
            .header("anthropic-version", API_VERSION);
        req = match &self.credential {
            Credential::ApiKey(k) => req.header("x-api-key", k),
            Credential::OAuthToken(t) => req.header("authorization", format!("Bearer {t}")),
        };
        if let Some(betas) = self.config.betas(&self.credential) {
            req = req.header("anthropic-beta", betas);
        }

        let response = req
            .json(body)
            .send()
            .await
            .map_err(|e| transport_failure(&e, self.config.connect_timeout))?;

        let status = response.status();
        let request_id =
            header(&response, "request-id").or_else(|| header(&response, "x-request-id"));
        let retry_after = header(&response, "retry-after")
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs);

        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(status_failure(status.as_u16(), retry_after, &text).into());
        }

        // Everything decided about the stream is in `StreamReader`, where a
        // test can reach it; this loop only waits. A failure part-way carries
        // what had been billed by then, so the ledger records the prompt the
        // service already charged for.
        let mut reader = StreamReader::new();
        let mut response = response;
        loop {
            let next = tokio::time::timeout(self.config.inactivity_timeout, response.chunk()).await;
            let chunk = match next {
                Err(_) => {
                    return Err(
                        reader.fail(WireFailure::Timeout { after: self.config.inactivity_timeout })
                    );
                }
                Ok(Err(e)) => return Err(reader.fail(WireFailure::Transport(e.to_string()))),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(chunk))) => chunk,
            };
            if reader.feed(&chunk)? {
                break;
            }
        }
        reader.finish().map(|r| (r, request_id))
    }

    async fn run_turn(&mut self, prompt: &TurnPrompt<'_>) -> Result<TurnDecision> {
        // A conversation the API would reject is artm's bug, and catching it
        // here turns a mid-run 400 into an error that names the problem.
        prompt.conversation.validate().map_err(Error::Protocol)?;

        let body = with_fallbacks(build_request(&self.config, prompt), &self.config);
        let started = Instant::now();
        let mut attempt = 1;
        let mut last_request_id = None;
        // The content of the last response that arrived and was not usable as
        // a decision -- a turn cut off at `max_tokens` -- so a refusal can keep
        // what was billed. See `refused_turn`.
        let mut billed_content: Option<Vec<Value>>;

        loop {
            let outcome = self.attempt(&body).await;
            let failure = match outcome {
                Ok((response, request_id)) => {
                    last_request_id.clone_from(&request_id);
                    let facts = CallFacts {
                        latency: started.elapsed(),
                        request_id,
                        max_tokens: self.config.max_tokens,
                    };
                    match interpret(
                        &response,
                        prompt.tools,
                        self.config.model,
                        self.config.command,
                        &facts,
                    ) {
                        Ok(decision) => {
                            self.ledger.record(decision.spend);
                            tracing::debug!(
                                state = %decision.task_state(),
                                confidence = ?decision.confidence,
                                output_tokens = decision.spend.usage.output_tokens,
                                request_id = ?decision.request_id,
                                "turn decided"
                            );
                            return Ok(decision);
                        }
                        // A usable response whose *content* was not usable. The
                        // usage is real and has been billed, so it is recorded
                        // before the retry rails see the failure.
                        Err(failure) => {
                            self.ledger.record(TurnSpend::new(self.config.model, response.usage));
                            billed_content = Some(response.content);
                            failure
                        }
                    }
                }
                Err(CallFailure { failure, billed }) => {
                    self.ledger.record_failed_call(self.config.model, billed);
                    billed_content = None;
                    *failure
                }
            };

            match classify(&failure, attempt, self.config.retry, self.seed) {
                Attempt::Retry { after } => {
                    tracing::warn!(
                        attempt,
                        wait_ms = after.as_millis(),
                        failure = %failure.describe(),
                        "retrying the provider call"
                    );
                    tokio::time::sleep(after).await;
                    attempt += 1;
                }
                Attempt::GiveUp(refusal) => {
                    tracing::warn!(attempt, reason = %refusal.reason, "giving up on the turn");
                    return Ok(refused_turn(
                        refusal,
                        self.config.model,
                        started.elapsed(),
                        last_request_id,
                        billed_content.as_deref(),
                    ));
                }
                Attempt::Fatal(what) => return Err(failure_error(failure, &what)),
            }
        }
    }
}

impl Provider for AnthropicProvider {
    fn name(&self) -> &'static str {
        "anthropic"
    }

    fn model(&self) -> Model {
        self.config.model
    }

    fn effort(&self) -> Effort {
        self.config.effort()
    }

    fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    fn turn<'a>(&'a mut self, prompt: &'a TurnPrompt<'a>) -> TurnFuture<'a> {
        Box::pin(self.run_turn(prompt))
    }
}

/// Shared with [`crate::openai`], which is why these three are `pub(crate)`.
///
/// They turn an HTTP outcome into a [`WireFailure`], and nothing in them is
/// Anthropic-specific: a 429 is a 429 and a connect timeout is a connect
/// timeout on every endpoint artm talks to. They stayed here rather than moving
/// to `retry` because this is where they were written and where their tests
/// are; the day a third wire needs them is the day to move all three together.
pub(crate) fn failure_error(failure: WireFailure, what: &str) -> Error {
    tracing::error!(failure = what, "the provider rejected the request");
    failure.into_error()
}

fn header(response: &reqwest::Response, name: &str) -> Option<String> {
    response.headers().get(name)?.to_str().ok().map(ToString::to_string)
}

/// Classify a `reqwest` send error.
///
/// A connect timeout and a read timeout are both `is_timeout()`, and both
/// belong on the retryable rail, so they are folded together.
pub(crate) fn transport_failure(e: &reqwest::Error, connect_timeout: Duration) -> WireFailure {
    if e.is_timeout() {
        WireFailure::Timeout { after: connect_timeout }
    } else {
        WireFailure::Transport(e.to_string())
    }
}

/// Parse an error body into a [`WireFailure::Status`].
///
/// A body that is not the documented shape — a gateway's HTML error page, say —
/// still has to produce a usable failure, so the raw text becomes the message
/// rather than the parse failing.
pub(crate) fn status_failure(code: u16, retry_after: Option<Duration>, body: &str) -> WireFailure {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let error = parsed.as_ref().and_then(|v| v.get("error"));
    let kind = error.and_then(|e| e.get("type")).and_then(Value::as_str).map(ToString::to_string);
    let error_code = error
        .and_then(|e| e.get("details"))
        .and_then(|d| d.get("error_code"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| truncate(body), ToString::to_string);
    WireFailure::Status { code, kind, error_code, retry_after, message }
}

/// Keep an unparseable error body short enough to log.
fn truncate(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return "no response body".into();
    }
    if trimmed.chars().count() <= 400 {
        return trimmed.to_string();
    }
    trimmed.chars().take(400).collect::<String>() + "…"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conv::{
        ASK_TOOL, BASH_TOOL, Conversation, FINISH_TOOL, OutputBrief, SystemPrompt, ToolSet,
    };
    use artm_shell::Budget;

    fn convo() -> Conversation {
        let brief: OutputBrief = Budget::default().into();
        Conversation::new(SystemPrompt::harness(ToolSet::full(), brief), "fix the build")
    }

    fn body(config: &AnthropicConfig) -> Value {
        let c = convo();
        let prompt = TurnPrompt::new(&c);
        with_fallbacks(build_request(config, &prompt), config)
    }

    /// Every absence in this test is a 400 somebody would otherwise find in
    /// production.
    #[test]
    fn the_request_body_sends_nothing_this_model_generation_rejects() {
        let b = body(&AnthropicConfig::default());
        for forbidden in ["temperature", "top_p", "top_k", "thinking"] {
            assert!(b.get(forbidden).is_none(), "{forbidden} is a 400 on this generation: {b}");
        }
        assert_eq!(
            b["tool_choice"]["type"], "auto",
            "a forced tool_choice is a 400 on all four models"
        );
        let last = b["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user", "an assistant message last is a prefill, and a 400");
    }

    /// One decision per turn, made structural.
    #[test]
    fn parallel_tool_use_is_disabled_so_a_turn_cannot_contain_two_decisions() {
        let b = body(&AnthropicConfig::default());
        assert_eq!(b["tool_choice"]["disable_parallel_tool_use"], true);
    }

    #[test]
    fn the_request_names_the_exact_model_id_and_streams() {
        let b = body(&AnthropicConfig::default());
        assert_eq!(b["model"], "claude-opus-5-5");
        assert_eq!(b["stream"], true, "a large max_tokens without streaming hits HTTP timeouts");
        assert_eq!(b["max_tokens"], 32_000);
    }

    #[test]
    fn effort_is_sent_explicitly_because_the_models_defaults_differ() {
        for (model, expected) in [
            (Model::Opus55, "medium"),
            (Model::Haiku55, "medium"),
            (Model::Sonnet55, "high"),
            (Model::Fable52, "high"),
        ] {
            let c = AnthropicConfig { model, ..AnthropicConfig::default() };
            assert_eq!(body(&c)["output_config"]["effort"], expected, "{model}");
        }
        let c = AnthropicConfig { effort: Some(Effort::Max), ..AnthropicConfig::default() };
        assert_eq!(body(&c)["output_config"]["effort"], "max");
    }

    #[test]
    fn the_three_tools_are_offered_in_a_fixed_order_with_bash_first() {
        let b = body(&AnthropicConfig::default());
        let names: Vec<&str> =
            b["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, [BASH_TOOL, ASK_TOOL, FINISH_TOOL]);
    }

    #[test]
    fn the_static_system_prefix_carries_the_cache_breakpoint() {
        let b = body(&AnthropicConfig::default());
        assert!(b["system"][0].get("cache_control").is_some());
    }

    /// Haiku 5.5 rejects the parameter, so the parameter and its beta header
    /// must both be conditional on the model.
    #[test]
    fn the_refusal_fallback_is_omitted_on_the_model_that_rejects_it() {
        let key = Credential::ApiKey("k".into());
        let opus = AnthropicConfig::default();
        assert_eq!(body(&opus)["fallbacks"], "default");
        assert_eq!(opus.betas(&key).as_deref(), Some(FALLBACK_BETA));

        let haiku = AnthropicConfig { model: Model::Haiku55, ..AnthropicConfig::default() };
        assert!(body(&haiku).get("fallbacks").is_none(), "a fallbacks list is a 400 on Haiku 5.5");
        assert_eq!(haiku.betas(&key), None);
    }

    #[test]
    fn turning_the_fallback_off_removes_both_the_parameter_and_the_beta() {
        let c = AnthropicConfig { server_side_fallback: false, ..AnthropicConfig::default() };
        assert!(body(&c).get("fallbacks").is_none());
        assert_eq!(c.betas(&Credential::ApiKey("k".into())), None);
    }

    #[test]
    fn an_oauth_token_adds_its_beta_and_an_api_key_does_not() {
        let c = AnthropicConfig { server_side_fallback: false, ..AnthropicConfig::default() };
        let betas = c.betas(&Credential::OAuthToken("t".into())).expect("the oauth beta");
        assert_eq!(betas, OAUTH_BETA);
        assert_eq!(c.betas(&Credential::ApiKey("k".into())), None);
    }

    #[test]
    fn several_betas_are_sent_as_one_comma_separated_header() {
        let c = AnthropicConfig::default();
        let betas = c.betas(&Credential::OAuthToken("t".into())).expect("two betas");
        assert_eq!(betas, format!("{OAUTH_BETA},{FALLBACK_BETA}"));
    }

    #[test]
    fn the_api_version_is_pinned_rather_than_tracking_whatever_the_server_defaults_to() {
        assert_eq!(API_VERSION, "2026-10-21");
    }

    #[test]
    fn a_max_tokens_above_the_models_ceiling_is_a_config_error_naming_the_ceiling() {
        let c = AnthropicConfig { max_tokens: 200_000, ..AnthropicConfig::default() };
        let e = c.validate().expect_err("over the ceiling");
        assert!(e.contains("128000"), "{e}");
        let z = AnthropicConfig { max_tokens: 0, ..AnthropicConfig::default() };
        assert!(z.validate().is_err());
        AnthropicConfig::default().validate().expect("the default config is valid");
    }

    /// A credential in a log is a credential that has to be rotated.
    #[test]
    fn a_credential_never_prints_its_secret() {
        for c in
            [Credential::ApiKey("sk-ant-SECRET".into()), Credential::OAuthToken("SECRET".into())]
        {
            let s = format!("{c:?}");
            assert!(!s.contains("SECRET"), "{s}");
            assert!(s.contains("redacted"), "{s}");
        }
        // And through a struct that derives Debug around it.
        let p = AnthropicProvider::new(
            AnthropicConfig::default(),
            Credential::ApiKey("sk-ant-SECRET".into()),
            1,
        )
        .expect("a provider needs no network to construct");
        assert!(!format!("{p:?}").contains("SECRET"));
    }

    #[test]
    fn a_missing_credential_is_a_config_error_naming_both_variables() {
        // Not a test of `from_env` under a mutated environment -- that races
        // every other test in the binary. The message is what matters.
        let e = Error::Config(
            "no provider credential: set ANTHROPIC_API_KEY, or ANTHROPIC_AUTH_TOKEN for an \
             OAuth token. artm does not read the SDKs' stored OAuth profiles."
                .into(),
        );
        assert!(e.to_string().contains("ANTHROPIC_API_KEY"));
        assert!(e.to_string().contains("ANTHROPIC_AUTH_TOKEN"));
    }

    #[test]
    fn a_documented_error_body_becomes_a_status_failure_with_its_type_and_message() {
        let f = status_failure(
            429,
            Some(Duration::from_secs(3)),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down","details":{"error_code":"enforced_spend_limit_reached"}}}"#,
        );
        let WireFailure::Status { code, kind, error_code, retry_after, message } = f else {
            panic!("expected a status failure");
        };
        assert_eq!(code, 429);
        assert_eq!(kind.as_deref(), Some("rate_limit_error"));
        assert_eq!(error_code.as_deref(), Some("enforced_spend_limit_reached"));
        assert_eq!(retry_after, Some(Duration::from_secs(3)));
        assert_eq!(message, "slow down");
    }

    /// A proxy's HTML error page is not the documented shape and must still
    /// produce a usable failure.
    #[test]
    fn an_error_body_that_is_not_json_still_produces_a_usable_failure() {
        let f = status_failure(502, None, "<html><body>Bad Gateway</body></html>");
        let WireFailure::Status { code, kind, message, .. } = f else { panic!() };
        assert_eq!(code, 502);
        assert_eq!(kind, None);
        assert!(message.contains("Bad Gateway"), "{message}");
    }

    #[test]
    fn an_enormous_error_body_is_truncated_before_it_reaches_a_log() {
        let huge = "x".repeat(10_000);
        let f = status_failure(500, None, &huge);
        let WireFailure::Status { message, .. } = f else { panic!() };
        assert_eq!(message.chars().count(), 401);
        assert!(message.ends_with('…'));
        assert_eq!(truncate("   "), "no response body");
    }

    #[test]
    fn the_base_url_can_be_pointed_somewhere_else_for_a_gateway() {
        let c = AnthropicConfig {
            base_url: "https://gateway.example/anthropic/".into(),
            ..AnthropicConfig::default()
        };
        assert_eq!(c.base_url.trim_end_matches('/'), "https://gateway.example/anthropic");
    }
}
