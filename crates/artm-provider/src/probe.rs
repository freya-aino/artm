//! One request that proves a configuration works, before a run depends on it.
//!
//! The root README's first gap is that **no model has ever been called outside
//! a test**, and the reason it stayed open is not that the turn loop is hard to
//! start: it is that starting one is the only way to find out whether the
//! credential, the endpoint and the model id are right, and a turn that fails
//! for one of those reasons fails as a *run*, in a roster, after forking a
//! shell inside a sandbox. This module is the small question asked on its own.
//!
//! Three decisions, each of which is a thing it could have done differently:
//!
//! - **`/v1/messages/count_tokens`, not a one-token turn.** The token counter
//!   validates exactly what a probe needs to validate — the endpoint resolves,
//!   the credential authenticates, the model id exists for this organisation —
//!   and it is free and not streamed. A minimal `/v1/messages` call would cost
//!   money, and on a reasoning model with a configured effort it cannot even be
//!   made minimal: the output ceiling has to clear the thinking budget.
//! - **One attempt, no retries.** [`crate::retry`]'s rails exist because a turn
//!   in the middle of a run should survive a 529. A probe is a question about
//!   *now*, and a probe that quietly retried four times over thirty seconds
//!   would report a flaky endpoint as a healthy one.
//! - **The not-implemented case is its own verdict.** The recommended way to
//!   reach a non-Anthropic model today is a gateway speaking the Anthropic
//!   Messages API, and a gateway is entitled to implement `/v1/messages` and
//!   not the token counter. Reporting that as "your credential is wrong" would
//!   send someone to rotate a key that was fine. So a 404 or 405 that does not
//!   name the model is [`ProbeOutcome::NotImplemented`], and it says in so many
//!   words that the credential was **not** checked.

use std::time::Duration;

use serde_json::{Value, json};

use crate::anthropic::{API_VERSION, AnthropicProvider, Credential};
use crate::model::Model;

/// How long a probe may take before it is reported as unreachable.
///
/// Short, and deliberately unrelated to a turn's deadlines: somebody is
/// watching this one. A turn may legitimately take minutes; a token count that
/// has not answered in fifteen seconds has told you what you needed to know.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// What a probe found.
///
/// Five verdicts rather than a boolean, because the four failures send the user
/// to four different places: a key to rotate, a model id to fix, a URL or a
/// network to look at, and a gateway whose feature set is simply narrower than
/// the probe's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The endpoint read the request, authenticated it, and knows the model.
    /// The token count is carried because it proves the body was parsed rather
    /// than a proxy answering 200 to everything.
    Accepted { input_tokens: u64 },
    /// The endpoint answered, but has no token counter. **The credential was
    /// not checked**, and the message says so.
    NotImplemented { status: u16 },
    /// The credential was rejected, or it is not allowed to do this.
    Unauthorized { status: u16, detail: String },
    /// The endpoint does not know this model id, or will not serve it here.
    ModelRejected { detail: String },
    /// No answer, or an answer nothing could be read from.
    Unreachable { detail: String },
}

impl ProbeOutcome {
    /// Whether the credential and the model are now known to be good.
    ///
    /// False for [`Self::NotImplemented`], which is the whole reason this is a
    /// method rather than a `matches!` at each call site: "the endpoint
    /// answered" and "the configuration is proven" are different claims, and
    /// conflating them is how a probe becomes a reassurance.
    #[must_use]
    pub const fn is_proven(&self) -> bool {
        matches!(self, Self::Accepted { .. })
    }

    /// One sentence for a line somebody reads.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Accepted { input_tokens } => format!(
                "the endpoint accepted the credential and the model ({input_tokens} input \
                 tokens counted)"
            ),
            Self::NotImplemented { status } => format!(
                "the endpoint answered {status} for /v1/messages/count_tokens, so it does not \
                 implement it — common for a gateway. The credential was NOT checked; only \
                 a run will check it."
            ),
            Self::Unauthorized { status, detail } => {
                format!("the credential was refused ({status}): {detail}")
            }
            Self::ModelRejected { detail } => format!("the model id was refused: {detail}"),
            Self::Unreachable { detail } => format!("the endpoint could not be reached: {detail}"),
        }
    }
}

/// The body a probe sends.
///
/// Three fields and nothing else. `max_tokens`, `thinking` and `tools` are all
/// rejected or ignored by the token counter, and sending a field an endpoint
/// rejects would make the probe fail for a reason that has nothing to do with
/// the thing being probed.
#[must_use]
pub fn probe_body(model: Model) -> Value {
    json!({
        "model": model.id(),
        "messages": [{ "role": "user", "content": "ping" }],
    })
}

/// Read an answer into a verdict.
///
/// A pure function of the status and the body, which is what lets every branch
/// be tested without a network: the four failures are the interesting part and
/// none of them is reachable from a happy-path integration test.
#[must_use]
pub fn classify(status: u16, body: &str) -> ProbeOutcome {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    if status == 200 {
        return match parsed.as_ref().and_then(|v| v.get("input_tokens")).and_then(Value::as_u64) {
            Some(input_tokens) => ProbeOutcome::Accepted { input_tokens },
            // A 200 with no count is not a success. A captive portal, a proxy
            // with an opinion, or a gateway answering every path returns one,
            // and calling that "accepted" is the one answer this must never
            // give.
            None => ProbeOutcome::Unreachable {
                detail: format!(
                    "the endpoint answered 200 with no input_tokens, so nothing read the \
                     request: {}",
                    short(body)
                ),
            },
        };
    }

    let error = parsed.as_ref().and_then(|v| v.get("error"));
    let kind = error.and_then(|e| e.get("type")).and_then(Value::as_str).unwrap_or_default();
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| short(body), ToString::to_string);

    match status {
        401 | 403 => ProbeOutcome::Unauthorized { status, detail: message },
        // A 404 is ambiguous on purpose at the API: an unknown model and an
        // unknown path both produce one. The model is named in the message when
        // it is the model, so that is what decides it.
        404 | 405 if names_a_model(kind, &message) => {
            ProbeOutcome::ModelRejected { detail: message }
        }
        404 | 405 => ProbeOutcome::NotImplemented { status },
        400 if names_a_model(kind, &message) => ProbeOutcome::ModelRejected { detail: message },
        _ => ProbeOutcome::Unreachable { detail: format!("{status}: {message}") },
    }
}

/// Whether an error body is about the model rather than about the path.
fn names_a_model(kind: &str, message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("model") || kind == "not_found_error" && m.contains("claude")
}

/// Keep an unreadable body short enough for one line.
fn short(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "no response body".to_owned();
    }
    if trimmed.chars().count() <= 200 {
        return trimmed.to_owned();
    }
    trimmed.chars().take(200).collect::<String>() + "…"
}

impl AnthropicProvider {
    /// Ask the endpoint whether this configuration would work.
    ///
    /// Makes exactly one request and spends nothing. Returns the verdict and
    /// how long it took, because latency to the provider is the other thing
    /// somebody runs this to find out.
    ///
    /// Never an `Err`: every way this can go wrong is a verdict a user needs to
    /// read, and the one thing a check must not do is fail in a way that makes
    /// the check itself look broken.
    pub async fn probe(&self) -> (ProbeOutcome, Duration) {
        let started = std::time::Instant::now();
        let outcome = match tokio::time::timeout(PROBE_TIMEOUT, self.probe_once()).await {
            Ok(outcome) => outcome,
            Err(_) => ProbeOutcome::Unreachable {
                detail: format!("no answer in {}s", PROBE_TIMEOUT.as_secs()),
            },
        };
        (outcome, started.elapsed())
    }

    async fn probe_once(&self) -> ProbeOutcome {
        let url =
            format!("{}/v1/messages/count_tokens", self.config().base_url.trim_end_matches('/'));
        let mut req = self
            .http()
            .post(&url)
            .header("content-type", "application/json")
            .header("anthropic-version", API_VERSION);
        req = match self.credential() {
            Credential::ApiKey(k) => req.header("x-api-key", k),
            Credential::OAuthToken(t) => req.header("authorization", format!("Bearer {t}")),
        };
        if let Some(betas) = self.config().betas(self.credential()) {
            req = req.header("anthropic-beta", betas);
        }
        let response = match req.json(&probe_body(self.config().model)).send().await {
            Ok(r) => r,
            Err(e) => return ProbeOutcome::Unreachable { detail: e.to_string() },
        };
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        classify(status, &body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_counted_body_is_the_only_accepted_answer() {
        let ok = classify(200, r#"{"input_tokens": 14}"#);
        assert_eq!(ok, ProbeOutcome::Accepted { input_tokens: 14 });
        assert!(ok.is_proven());
        assert!(ok.describe().contains("14 input tokens"));
    }

    /// The answer a captive portal or an over-eager proxy gives.
    #[test]
    fn a_two_hundred_that_counted_nothing_is_not_a_success() {
        let out = classify(200, "<html>welcome to the hotel wifi</html>");
        assert!(!out.is_proven(), "{out:?}");
        assert!(matches!(out, ProbeOutcome::Unreachable { .. }), "{out:?}");
    }

    #[test]
    fn a_refused_credential_is_named_as_such_and_never_as_a_model_problem() {
        let out = classify(
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        );
        assert_eq!(
            out,
            ProbeOutcome::Unauthorized { status: 401, detail: "invalid x-api-key".to_owned() }
        );
        assert!(out.describe().contains("credential was refused"));
    }

    #[test]
    fn a_permission_error_is_a_credential_problem_too() {
        let out = classify(403, r#"{"error":{"type":"permission_error","message":"not allowed"}}"#);
        assert!(matches!(out, ProbeOutcome::Unauthorized { status: 403, .. }), "{out:?}");
    }

    /// The ambiguity a 404 carries at this API, resolved by what the message
    /// talks about.
    #[test]
    fn a_four_oh_four_about_a_model_is_a_model_problem_and_one_about_a_path_is_not() {
        let model = classify(
            404,
            r#"{"error":{"type":"not_found_error","message":"model: claude-opus-5-5"}}"#,
        );
        assert!(matches!(model, ProbeOutcome::ModelRejected { .. }), "{model:?}");

        let path = classify(404, r#"{"error":{"type":"not_found_error","message":"Not Found"}}"#);
        assert_eq!(path, ProbeOutcome::NotImplemented { status: 404 });
        assert!(
            path.describe().contains("NOT checked"),
            "a gateway without a token counter must not read as a verified configuration: {}",
            path.describe()
        );
        assert!(!path.is_proven());
    }

    /// A gateway that routes `/v1/messages` and nothing else.
    #[test]
    fn a_method_not_allowed_is_the_gateway_case_rather_than_a_failure_to_report() {
        let out = classify(405, "");
        assert_eq!(out, ProbeOutcome::NotImplemented { status: 405 });
    }

    #[test]
    fn a_bad_request_naming_the_model_is_a_model_problem() {
        let out = classify(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"unsupported model"}}"#,
        );
        assert!(matches!(out, ProbeOutcome::ModelRejected { .. }), "{out:?}");
    }

    #[test]
    fn a_server_error_is_reported_with_its_status_rather_than_classified() {
        let out = classify(529, r#"{"error":{"type":"overloaded_error","message":"overloaded"}}"#);
        match out {
            ProbeOutcome::Unreachable { detail } => {
                assert!(detail.contains("529"), "{detail}");
                assert!(detail.contains("overloaded"), "{detail}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_unreadable_body_is_truncated_rather_than_logged_whole() {
        let out = classify(500, &"x".repeat(5000));
        match out {
            ProbeOutcome::Unreachable { detail } => {
                assert!(detail.chars().count() < 300, "{detail}")
            }
            other => panic!("{other:?}"),
        }
    }

    /// The body carries what the token counter accepts and nothing it rejects.
    #[test]
    fn the_probe_body_sends_only_what_the_token_counter_takes() {
        let body = probe_body(Model::default());
        let obj = body.as_object().expect("an object");
        assert_eq!(obj.len(), 2, "exactly model and messages: {body}");
        assert_eq!(obj["model"].as_str(), Some(Model::default().id()));
        for forbidden in ["max_tokens", "thinking", "tools", "stream", "temperature"] {
            assert!(!obj.contains_key(forbidden), "{forbidden} must not be sent: {body}");
        }
    }
}
