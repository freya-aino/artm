//! The OpenAI chat-completions backend, and therefore most of the world.
//!
//! One endpoint — `POST /v1/chat/completions` — streamed, with the same three
//! tools and the same turn decision as [`crate::anthropic`]. What it buys is
//! not OpenAI: it is that this shape is the de-facto interchange format, so
//! xAI, Groq, DeepSeek, Mistral, Together, Fireworks, OpenRouter, Cerebras,
//! Google's compatibility endpoint, Ollama, vLLM and llama.cpp are all reached
//! by changing a base URL. See [`crate::vendor`].
//!
//! ## The one design decision: translate the wire, reuse the interpreter
//!
//! artm's turn decision — which tool was called, whether exactly one was,
//! whether the stop reason means the answer is trustworthy, what it used — is
//! [`crate::interpret()`], and it is the most carefully tested thing in this
//! crate. A second backend could have grown its own copy of that logic. It
//! would have drifted, and it would have drifted in the direction nobody
//! notices: the Anthropic path would keep its rule about two actionable calls
//! being a refusal rather than a vote, and the OpenAI path would quietly pick
//! the first.
//!
//! So this module is a **translator with no judgement in it**. It turns a
//! conversation into the OpenAI request shape, assembles the stream, and turns
//! the result back into a [`MessagesResponse`] — the Anthropic-shaped value
//! `interpret` already consumes. Every decision is then made exactly once, by
//! the same code, for both vendors.
//!
//! The translation is where all the subtlety lives, and the four that bite:
//!
//! 1. **`prompt_tokens` includes cached tokens and Anthropic's `input_tokens`
//!    does not.** Copying the field across verbatim double-counts the cache,
//!    inflating every cached turn's token count. See [`translate_usage`].
//! 2. **Tool arguments are a JSON *string*, not an object.** A model that
//!    emits malformed JSON there is a real and common failure, and it has to
//!    arrive as `MalformedToolUse` rather than as a panic.
//! 3. **A tool result is its own message with role `tool`**, not a content
//!    block in a user message, and it must directly follow the assistant
//!    message that called it. One Anthropic user message carrying three
//!    `tool_result` blocks becomes three OpenAI messages.
//! 4. **The bash tool has no schema on the Anthropic side.** It is a
//!    server-side tool type there (`bash_20250124`), so its arguments are
//!    implied; here it has to be spelled out, and the spelling has to produce
//!    the same `{"command": "..."}` the interpreter expects.
//!
//! ## What is deliberately not sent
//!
//! No `cache_control`, because prompt caching on this wire is automatic and
//! unmarked. No `temperature`, `top_p` or `top_k` — artm has never sent them
//! and a harness is not a place for sampling knobs. No Anthropic beta headers,
//! which [`Model::accepts_server_side_fallback`] already returns `false` for on
//! any model artm does not know.
//!
//! Verified against the published chat-completions reference on 2026-12-15.

use std::time::{Duration, Instant};

use artm_core::{Error, Result};
use serde_json::{Value, json};

use crate::anthropic::Credential;
use crate::conv::{ASK_TOOL, BASH_TOOL, Conversation, FINISH_TOOL, Role, ToolSet};
use crate::decision::{StopReason, TurnDecision};
use crate::interpret::{CallFacts, CommandPolicy, interpret, refused_turn};
use crate::model::{Effort, Model};
use crate::provider::{Provider, TurnFuture, TurnPrompt};
use crate::retry::{Attempt, CallFailure, RetryPolicy, WireFailure, classify};
use crate::sse::{MAX_BLOCK_INDEX, MessagesResponse, SseDecoder, index_too_large};
use crate::usage::{Ledger, TurnSpend, Usage};

/// How the backend is configured.
#[derive(Debug, Clone)]
pub struct OpenAiConfig {
    pub model: Model,
    /// Sent as `reasoning_effort` when the endpoint is one that takes it.
    ///
    /// `None` means send nothing, which is the right default for an unknown
    /// endpoint: a parameter a server does not recognise is a 400 on strict
    /// implementations and silently ignored on lenient ones, and artm cannot
    /// tell which it is talking to.
    pub effort: Option<Effort>,
    pub max_tokens: u32,
    pub retry: RetryPolicy,
    pub command: CommandPolicy,
    /// The API root, no trailing slash. `/chat/completions` is appended.
    pub base_url: String,
    pub inactivity_timeout: Duration,
    pub connect_timeout: Duration,
    /// Send `reasoning_effort`. Off by default; see [`Self::effort`].
    pub send_effort: bool,
    /// What ends a stream. `[DONE]` only, by default; see
    /// [`crate::StreamEnd`].
    pub stream_end: crate::StreamEnd,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            model: Model::default(),
            effort: None,
            max_tokens: 32_000,
            retry: RetryPolicy::default(),
            command: CommandPolicy::default(),
            base_url: "https://api.openai.com/v1".to_owned(),
            inactivity_timeout: Duration::from_secs(120),
            connect_timeout: Duration::from_secs(10),
            send_effort: false,
            stream_end: crate::StreamEnd::Done,
        }
    }
}

impl OpenAiConfig {
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.max_tokens == 0 {
            return Err("provider.max_tokens = 0 would produce no turn".into());
        }
        if self.base_url.trim().is_empty() {
            return Err(
                "provider.base_url is required for an OpenAI-compatible provider: there is no \
                 default endpoint to fall back to, and guessing one would send this \
                 conversation somewhere nobody chose"
                    .into(),
            );
        }
        if !self.base_url.starts_with("http://") && !self.base_url.starts_with("https://") {
            return Err(format!("provider.base_url = {:?} is not an http(s) URL", self.base_url));
        }
        self.retry.validate()
    }
}

/// The `tools` array in the OpenAI shape.
///
/// The bash tool is spelled out here because it is a *server-side tool type* on
/// the Anthropic wire and therefore has no schema there. The schema below has
/// to produce exactly the `{"command": "..."}` shape
/// [`crate::interpret()`] reads, which is what the round-trip test pins.
#[must_use]
pub fn translate_tools(tools: ToolSet) -> Vec<Value> {
    let mut out = Vec::with_capacity(3);
    if tools.bash {
        out.push(function(
            BASH_TOOL,
            "Run a command in the persistent bash session for this run. The working \
             directory and any exported variables persist between calls.",
            json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The command line to run, as bash would read it."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        ));
    }
    out.push(function(
        ASK_TOOL,
        "Ask the human a question and wait for their answer. Use this whenever you need a \
         decision, a credential, a preference, or any information you cannot obtain by \
         running a command. The run stops and the human is notified.",
        json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question, in full. The human may not have been watching."
                },
                // The Anthropic schema's twin; see `conv.rs` for why it is
                // required and nullable.
                "options": {
                    "anyOf": [
                        { "type": "array", "items": { "type": "string" } },
                        { "type": "null" }
                    ],
                    "description": "Answers the human can pick from, when the question has a few likely ones: short, distinct, in the order to show them. At most 9. null when the answer is open-ended. The human can always answer in their own words instead."
                }
            },
            "required": ["question", "options"],
            "additionalProperties": false
        }),
    ));
    out.push(function(
        FINISH_TOOL,
        "Declare the task complete. The run stops, but is not closed: the human can answer \
         and you will be asked to continue.",
        json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string",
                    "description": "What you did and what the human should check, in a few \
                                    sentences."
                }
            },
            "required": ["summary"],
            "additionalProperties": false
        }),
    ));
    out
}

fn function(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            // `strict` is what makes the arguments schema-valid when they
            // arrive, which is the same guarantee `strict: true` buys on the
            // Anthropic side and the reason a decision read out of them is
            // `Confidence::Certain` rather than hopeful. Endpoints that do not
            // implement it ignore it; none of them reject it.
            "strict": true,
            "parameters": parameters
        }
    })
}

/// A conversation, as OpenAI messages.
///
/// The system prompt's two halves are joined into one `system` message: the
/// split exists to place a cache breakpoint, and there is no breakpoint to
/// place on this wire.
#[must_use]
pub fn translate_messages(conversation: &Conversation) -> Vec<Value> {
    let system = conversation.system();
    let mut out = Vec::with_capacity(conversation.len() + 1);
    let prompt = if system.volatile_part.is_empty() {
        system.static_part.clone()
    } else {
        format!("{}\n\n{}", system.static_part, system.volatile_part)
    };
    out.push(json!({ "role": "system", "content": prompt }));

    for message in conversation.messages() {
        translate_one(message.role, &message.content, &mut out);
    }
    out
}

/// One Anthropic-shaped message into zero or more OpenAI ones.
fn translate_one(role: Role, content: &[Value], out: &mut Vec<Value>) {
    // Tool results are their own messages and must follow the assistant turn
    // that called them, so they are emitted before whatever text shared the
    // message with them. In practice artm never mixes the two, and emitting in
    // this order is correct even if it ever does.
    let mut text = String::new();
    let mut tool_calls = Vec::new();

    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
            }
            Some("tool_result") => {
                let id = block.get("tool_use_id").and_then(Value::as_str).unwrap_or_default();
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": tool_result_text(block),
                }));
            }
            Some("tool_use") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or_default();
                let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        // A JSON *string*, which is the shape this wire uses
                        // and the single most common place a translation goes
                        // wrong.
                        "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                    }
                }));
            }
            // `thinking` and anything else artm does not recognise. Dropped
            // rather than forwarded: this wire has no block for it, and a
            // provider's own reasoning tokens are reconstructed server-side
            // from the ids it already holds.
            _ => {}
        }
    }

    if matches!(role, Role::Assistant) {
        if text.is_empty() && tool_calls.is_empty() {
            return;
        }
        let mut msg = serde_json::Map::new();
        msg.insert("role".into(), json!("assistant"));
        // `content` must be present even when it is null, or several
        // implementations reject the message.
        msg.insert("content".into(), if text.is_empty() { Value::Null } else { json!(text) });
        if !tool_calls.is_empty() {
            msg.insert("tool_calls".into(), json!(tool_calls));
        }
        out.push(Value::Object(msg));
    } else if !text.is_empty() {
        out.push(json!({ "role": "user", "content": text }));
    }
}

/// A `tool_result` block's payload as plain text.
///
/// The Anthropic shape allows either a string or a list of blocks; this wire
/// takes a string. An error result keeps its text and is marked in the text
/// itself, because the `tool` role has no `is_error` field and losing the fact
/// would let a model read a failure as a success.
fn tool_result_text(block: &Value) -> String {
    let body = match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    if block.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
        format!("[error] {body}")
    } else {
        body
    }
}

/// The request body. A pure function, so it can be pinned by a test.
#[must_use]
pub fn build_request(config: &OpenAiConfig, prompt: &TurnPrompt<'_>) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(config.model.id()));
    body.insert("messages".into(), json!(translate_messages(prompt.conversation)));
    body.insert("tools".into(), json!(translate_tools(prompt.tools)));
    // `auto`, never a forced choice: artm cannot make a model call a tool, and
    // forcing one is a 400 on several implementations. The structured decision
    // comes from `strict` arguments, not from compelling the call.
    body.insert("tool_choice".into(), json!("auto"));
    // One decision per turn. artm refuses a turn carrying two actionable calls
    // rather than picking between them, so asking for one is cheaper than
    // refusing later.
    body.insert("parallel_tool_calls".into(), json!(false));
    body.insert("max_completion_tokens".into(), json!(config.max_tokens));
    body.insert("stream".into(), json!(true));
    // Ask for usage on the final chunk. Without it a streamed response reports
    // no usage at all and every turn would be uncounted.
    body.insert("stream_options".into(), json!({ "include_usage": true }));
    if config.send_effort
        && let Some(effort) = config.effort
    {
        body.insert("reasoning_effort".into(), json!(effort.as_str()));
    }
    Value::Object(body)
}

/// OpenAI usage into the Anthropic-shaped one the ledger reads.
///
/// **The subtraction is the point.** `prompt_tokens` is the whole prompt,
/// cached part included; Anthropic's `input_tokens` is the uncached remainder
/// and the ledger's arithmetic assumes it. Copying the field across would count
/// every cached token twice — once as input and once as a cache read — and a
/// long run is mostly cache, so the error grows with the thing it is measuring.
#[must_use]
pub fn translate_usage(usage: &Value) -> Usage {
    let num = |path: &[&str]| -> u64 {
        let mut cur = usage;
        for key in path {
            match cur.get(key) {
                Some(next) => cur = next,
                None => return 0,
            }
        }
        cur.as_u64().unwrap_or(0)
    };
    let prompt = num(&["prompt_tokens"]);
    let cached = num(&["prompt_tokens_details", "cached_tokens"]);
    Usage {
        input_tokens: prompt.saturating_sub(cached),
        output_tokens: num(&["completion_tokens"]),
        // This wire has no notion of *writing* a cache entry: caching is
        // automatic and unbilled as a separate line. Reporting zero is accurate
        // rather than missing.
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: cached,
    }
}

/// A `finish_reason` as artm's stop reason.
#[must_use]
pub fn translate_finish_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("stop") => StopReason::EndTurn,
        Some("tool_calls" | "function_call") => StopReason::ToolUse,
        Some("length") => StopReason::MaxTokens,
        // The nearest thing this wire has to a classifier decline. Mapped onto
        // `Refusal` so it takes the same path as Anthropic's, with no category
        // because none is reported.
        Some("content_filter") => {
            StopReason::Refusal { category: Some("content_filter".into()), explanation: None }
        }
        // A reason this build does not know must be reportable, never read as
        // "the model finished".
        Some(other) => StopReason::Unknown(other.to_owned()),
        None => StopReason::EndTurn,
    }
}

/// What a streamed response assembles into before translation.
#[derive(Debug, Default, Clone)]
pub struct Completion {
    pub id: String,
    pub model: String,
    pub finish_reason: Option<String>,
    pub text: String,
    /// Tool calls by their index in the stream, which is how deltas address
    /// them.
    pub calls: Vec<PartialCall>,
    pub usage: Option<Value>,
}

/// One tool call, accumulated across deltas.
#[derive(Debug, Default, Clone)]
pub struct PartialCall {
    pub id: String,
    pub name: String,
    /// The arguments, still a string, still possibly incomplete.
    pub arguments: String,
}

/// Assembles chat-completion chunks into one [`Completion`].
#[derive(Debug, Default)]
pub struct Assembler {
    completion: Completion,
    done: bool,
    /// Chunks folded in, for a [`WireFailure::TruncatedStream`]'s report.
    events: usize,
}

impl Assembler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one SSE `data:` payload.
    ///
    /// `[DONE]` is the stream's terminator and carries no JSON.
    pub fn push(&mut self, data: &str) -> std::result::Result<(), WireFailure> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(());
        }
        self.events += 1;
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let chunk: Value =
            serde_json::from_str(data).map_err(|e| WireFailure::MalformedToolUse {
                tool: "stream".into(),
                detail: format!("a chunk was not JSON: {e}"),
            })?;

        if let Some(id) = chunk.get("id").and_then(Value::as_str)
            && self.completion.id.is_empty()
        {
            self.completion.id = id.to_owned();
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str)
            && self.completion.model.is_empty()
        {
            self.completion.model = model.to_owned();
        }
        // Usage arrives on its own final chunk when `include_usage` was asked
        // for, and that chunk has an empty `choices` array.
        if let Some(usage) = chunk.get("usage")
            && !usage.is_null()
        {
            self.completion.usage = Some(usage.clone());
        }
        // An error can arrive *inside* a 200 stream, which is the failure mode
        // that otherwise looks like a model that said nothing.
        if let Some(error) = chunk.get("error")
            && !error.is_null()
        {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the stream carried an error with no message");
            return Err(WireFailure::Transport(format!("the provider sent: {message}")));
        }

        let Some(choice) = chunk.get("choices").and_then(Value::as_array).and_then(|c| c.first())
        else {
            return Ok(());
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.completion.finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = choice.get("delta") else { return Ok(()) };
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            self.completion.text.push_str(text);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                // Calls are stored densely by a server-chosen index, so an
                // unbounded one is an unbounded allocation.
                let index = usize::try_from(index).unwrap_or(usize::MAX);
                if index > MAX_BLOCK_INDEX {
                    return Err(index_too_large("tool call", index));
                }
                if self.completion.calls.len() <= index {
                    self.completion.calls.resize(index + 1, PartialCall::default());
                }
                let Some(slot) = self.completion.calls.get_mut(index) else { continue };
                if let Some(id) = call.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    slot.id = id.to_owned();
                }
                if let Some(f) = call.get("function") {
                    if let Some(name) = f.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        slot.name.push_str(name);
                    }
                    if let Some(args) = f.get("arguments").and_then(Value::as_str) {
                        slot.arguments.push_str(args);
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether `[DONE]` has arrived. A stream that ends without it ended
    /// early, whatever it carried before.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.done
    }

    /// Whether any chunk has carried a `finish_reason`.
    #[must_use]
    pub const fn saw_finish_reason(&self) -> bool {
        self.completion.finish_reason.is_some()
    }

    /// How many chunks have been folded in.
    #[must_use]
    pub const fn events(&self) -> usize {
        self.events
    }

    /// The usage the stream has reported so far, translated; zero before the
    /// usage chunk.
    #[must_use]
    pub fn usage(&self) -> Usage {
        self.completion.usage.as_ref().map(translate_usage).unwrap_or_default()
    }

    /// The assembled completion, whether or not the stream finished. Callers
    /// that need a finished one check [`Self::is_complete`] first.
    #[must_use]
    pub fn finish(self) -> Completion {
        self.completion
    }
}

/// One streamed completion being read: the decoder, the assembler, and the
/// usage a failure part-way still owes.
///
/// The same split as `crate::sse`'s reader: everything the socket loop
/// decides is here, where a test reaches it without a server.
#[derive(Debug, Default)]
pub(crate) struct CompletionReader {
    decoder: SseDecoder,
    assembler: Assembler,
    end: crate::StreamEnd,
}

impl CompletionReader {
    pub(crate) fn new(end: crate::StreamEnd) -> Self {
        Self { end, ..Self::default() }
    }

    /// Fold in one chunk. `Ok(true)` once `[DONE]` has arrived.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> std::result::Result<bool, CallFailure> {
        let events = self.decoder.feed(bytes).map_err(|f| self.fail(f))?;
        for event in events {
            self.assembler.push(&event.data).map_err(|f| self.fail(f))?;
        }
        Ok(self.assembler.is_complete())
    }

    /// `failure`, with whatever the stream had been billed for so far.
    pub(crate) fn fail(&self, failure: WireFailure) -> CallFailure {
        CallFailure::new(failure, self.assembler.usage())
    }

    /// The completion, or [`WireFailure::TruncatedStream`] for a stream that
    /// ended without `[DONE]`.
    ///
    /// Accepting such a stream would read a connection that dropped
    /// mid-answer as a model that chose to stop there: a half-streamed
    /// argument string is a malformed call at best, and a turn cut off between
    /// two calls is a decision the model never made.
    ///
    /// With [`crate::StreamEnd::FinishReason`] a clean close after a chunk
    /// that carried a `finish_reason` is a finished stream too: the server
    /// said why it stopped, which is what `[DONE]` would have confirmed.
    pub(crate) fn finish(self) -> std::result::Result<Completion, CallFailure> {
        let ended = self.assembler.is_complete()
            || (self.end == crate::StreamEnd::FinishReason && self.assembler.saw_finish_reason());
        if !ended {
            let events = self.assembler.events();
            return Err(self.fail(WireFailure::TruncatedStream { events }));
        }
        Ok(self.assembler.finish())
    }
}

/// A completion as the Anthropic-shaped value [`interpret`] consumes.
///
/// Where the two wires are reconciled, and the only place in this module that
/// decides anything — and even here the decisions are mechanical: a malformed
/// arguments string becomes a tool call with no parsable input, which
/// `interpret` already has a rule for, rather than something this function
/// rules on itself.
pub fn into_messages_response(
    completion: &Completion,
    asked_for: Model,
) -> std::result::Result<MessagesResponse, WireFailure> {
    let mut content = Vec::new();
    if !completion.text.is_empty() {
        content.push(json!({ "type": "text", "text": completion.text }));
    }
    for (i, call) in completion.calls.iter().enumerate() {
        if call.name.is_empty() {
            continue;
        }
        let input: Value = if call.arguments.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&call.arguments).map_err(|e| WireFailure::MalformedToolUse {
                tool: call.name.clone(),
                detail: format!("its arguments were not JSON: {e}"),
            })?
        };
        content.push(json!({
            "type": "tool_use",
            // An id is required for the replayed turn to pair with its result.
            // A server that omitted one gets a synthetic one rather than an
            // empty string, which would collide across calls.
            "id": if call.id.is_empty() { format!("call_{i}") } else { call.id.clone() },
            "name": call.name,
            "input": input,
        }));
    }

    let stop = translate_finish_reason(completion.finish_reason.as_deref());
    // A turn that called a tool is `ToolUse` whatever the reason said. Some
    // implementations report `stop` alongside tool calls, and reading that
    // literally would turn every tool call on those endpoints into a refusal
    // for having no decision.
    let stop = if content.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        && matches!(stop, StopReason::EndTurn)
    {
        StopReason::ToolUse
    } else {
        stop
    };

    Ok(MessagesResponse {
        id: completion.id.clone(),
        model: if completion.model.is_empty() {
            asked_for.id().to_owned()
        } else {
            completion.model.clone()
        },
        stop_reason: stop,
        content,
        usage: completion.usage.as_ref().map(translate_usage).unwrap_or_default(),
    })
}

/// A finished completion as a response, or the failure with its usage kept.
///
/// [`into_messages_response`] fails on a call whose arguments are not JSON,
/// and that completion was nevertheless billed: its usage chunk arrived. The
/// failure carries that usage so the ledger records it rather than a free
/// failed call.
fn settle(
    completion: Completion,
    asked_for: Model,
) -> std::result::Result<MessagesResponse, CallFailure> {
    into_messages_response(&completion, asked_for).map_err(|failure| {
        CallFailure::new(
            failure,
            completion.usage.as_ref().map(translate_usage).unwrap_or_default(),
        )
    })
}

/// A provider over any endpoint speaking the OpenAI chat-completions shape.
#[derive(Debug)]
pub struct OpenAiProvider {
    config: OpenAiConfig,
    credential: Option<Credential>,
    client: reqwest::Client,
    ledger: Ledger,
    seed: u64,
}

impl OpenAiProvider {
    /// Build a provider, or say why not.
    ///
    /// The credential is an `Option` because a local server legitimately has
    /// none — Ollama and llama.cpp take any key or no key — and requiring a
    /// placeholder would make the common local case look like a misconfigured
    /// hosted one.
    pub fn new(config: OpenAiConfig, credential: Option<Credential>, seed: u64) -> Result<Self> {
        config.validate().map_err(Error::Config)?;
        let client = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .user_agent(concat!("artm/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| Error::Config(format!("could not build an HTTP client: {e}")))?;
        Ok(Self { config, credential, client, ledger: Ledger::default(), seed })
    }

    #[must_use]
    pub const fn config(&self) -> &OpenAiConfig {
        &self.config
    }

    /// One attempt: send, stream, assemble.
    async fn attempt(
        &self,
        body: &Value,
    ) -> std::result::Result<(Completion, Option<String>), CallFailure> {
        let url = format!("{}/chat/completions", self.config.base_url.trim_end_matches('/'));
        let mut req = self.client.post(&url).header("content-type", "application/json");
        if let Some(credential) = &self.credential {
            // Always `Authorization: Bearer`, for both credential forms. This
            // wire has no `x-api-key`, and the distinction artm draws between
            // an API key and an OAuth token is Anthropic's.
            let secret = match credential {
                Credential::ApiKey(k) | Credential::OAuthToken(k) => k,
            };
            req = req.header("authorization", format!("Bearer {secret}"));
        }

        let response =
            req.json(body).send().await.map_err(|e| {
                crate::anthropic::transport_failure(&e, self.config.connect_timeout)
            })?;

        let status = response.status();
        let request_id =
            response.headers().get("x-request-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs);

        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(
                crate::anthropic::status_failure(status.as_u16(), retry_after, &text).into()
            );
        }

        let mut reader = CompletionReader::new(self.config.stream_end);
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
        reader.finish().map(|c| (c, request_id))
    }

    async fn run_turn(&mut self, prompt: &TurnPrompt<'_>) -> Result<TurnDecision> {
        prompt.conversation.validate().map_err(Error::Protocol)?;
        let body = build_request(&self.config, prompt);
        let started = Instant::now();
        let mut attempt = 1;
        let mut last_request_id = None;
        // What the last unusable-but-billed response said, so a refusal can
        // keep it. See `refused_turn`.
        let mut billed_content: Option<Vec<Value>>;

        loop {
            let outcome = self.attempt(&body).await;
            let failure = match outcome {
                Ok((completion, request_id)) => {
                    last_request_id.clone_from(&request_id);
                    match settle(completion, self.config.model) {
                        Ok(response) => {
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
                                        "turn decided"
                                    );
                                    return Ok(decision);
                                }
                                Err(failure) => {
                                    self.ledger
                                        .record(TurnSpend::new(self.config.model, response.usage));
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
                Attempt::Fatal(what) => {
                    return Err(crate::anthropic::failure_error(failure, &what));
                }
            }
        }
    }
}

impl Provider for OpenAiProvider {
    fn name(&self) -> &'static str {
        "openai-compatible"
    }

    fn model(&self) -> Model {
        self.config.model
    }

    fn effort(&self) -> Effort {
        self.config.effort.unwrap_or_else(|| self.config.model.default_effort())
    }

    fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    fn turn<'a>(&'a mut self, prompt: &'a TurnPrompt<'a>) -> TurnFuture<'a> {
        Box::pin(self.run_turn(prompt))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conv::{Message, OutputBrief, SystemPrompt};

    fn brief() -> OutputBrief {
        OutputBrief { head_bytes: 4096, tail_bytes: 8192, max_lines: 400 }
    }

    fn conversation() -> Conversation {
        Conversation::new(SystemPrompt::harness(ToolSet::full(), brief()), "fix the build")
    }

    fn chunk(delta: Value) -> String {
        json!({
            "id": "chatcmpl-1",
            "model": "gpt-5",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": null }]
        })
        .to_string()
    }

    /// The four tools and their shape. A `strict` schema is what makes the
    /// decision read out of the arguments trustworthy.
    #[test]
    fn the_tools_are_rendered_as_strict_functions() {
        let tools = translate_tools(ToolSet::full());
        let names: Vec<&str> =
            tools.iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert_eq!(names, vec![BASH_TOOL, ASK_TOOL, FINISH_TOOL]);
        for t in &tools {
            assert_eq!(t["type"], "function");
            assert_eq!(t["function"]["strict"], true, "{t}");
            assert_eq!(t["function"]["parameters"]["additionalProperties"], false, "{t}");
        }
        // The bash tool has no schema on the Anthropic wire, so this one is
        // written here and has to produce what the interpreter reads.
        let bash = &tools[0];
        assert_eq!(bash["function"]["parameters"]["properties"]["command"]["type"], "string");
        assert_eq!(bash["function"]["parameters"]["required"][0], "command");
    }

    #[test]
    fn a_run_that_cannot_act_still_offers_ask_and_finish() {
        let tools = translate_tools(ToolSet::no_shell());
        let names: Vec<&str> =
            tools.iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert_eq!(names, vec![ASK_TOOL, FINISH_TOOL]);
    }

    /// The system prompt becomes one message, and the task is the user's.
    #[test]
    fn a_fresh_conversation_is_a_system_message_and_the_task() {
        let conv = conversation();
        let messages = translate_messages(&conv);
        assert_eq!(messages.len(), 2, "{messages:#?}");
        assert_eq!(messages[0]["role"], "system");
        assert!(messages[0]["content"].as_str().expect("text").contains("artm"));
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "fix the build");
    }

    /// The translation that is easiest to get wrong: a tool result is its own
    /// message with the `tool` role, and it has to follow the assistant turn
    /// that called it.
    #[test]
    fn a_tool_call_and_its_result_become_an_assistant_turn_and_a_tool_message() {
        let mut conv = conversation();
        conv.push_assistant(vec![
            json!({"type": "text", "text": "Running the tests."}),
            json!({"type": "tool_use", "id": "toolu_1", "name": BASH_TOOL,
                   "input": {"command": "cargo test"}}),
        ]);
        conv.push(Message::tool_result("toolu_1", "ok. 1355 passed", false));

        let messages = translate_messages(&conv);
        let assistant = messages.iter().find(|m| m["role"] == "assistant").expect("assistant");
        assert_eq!(assistant["content"], "Running the tests.");
        let call = &assistant["tool_calls"][0];
        assert_eq!(call["id"], "toolu_1");
        assert_eq!(call["function"]["name"], BASH_TOOL);
        // A JSON string, not an object. This is the single most common
        // translation bug on this wire.
        let args = call["function"]["arguments"].as_str().expect("arguments must be a string");
        assert_eq!(
            serde_json::from_str::<Value>(args).expect("valid JSON")["command"],
            "cargo test"
        );

        let result = messages.iter().find(|m| m["role"] == "tool").expect("a tool message");
        assert_eq!(result["tool_call_id"], "toolu_1");
        assert_eq!(result["content"], "ok. 1355 passed");

        // And the order: the result must come after the call that produced it.
        let call_at = messages.iter().position(|m| m["role"] == "assistant").expect("at");
        let result_at = messages.iter().position(|m| m["role"] == "tool").expect("at");
        assert!(call_at < result_at, "{messages:#?}");
    }

    /// A failed command must not read as a successful one just because this
    /// wire has no `is_error` field.
    #[test]
    fn a_failed_tool_result_keeps_saying_so_in_its_text() {
        let block = json!({
            "type": "tool_result",
            "tool_use_id": "t1",
            "content": "command not found",
            "is_error": true,
        });
        assert_eq!(tool_result_text(&block), "[error] command not found");
    }

    /// The whole reason `translate_usage` exists.
    #[test]
    fn cached_tokens_are_subtracted_rather_than_counted_twice() {
        let usage = json!({
            "prompt_tokens": 200_000,
            "completion_tokens": 500,
            "prompt_tokens_details": { "cached_tokens": 196_000 }
        });
        let u = translate_usage(&usage);
        assert_eq!(u.input_tokens, 4_000, "the uncached remainder");
        assert_eq!(u.cache_read_input_tokens, 196_000);
        assert_eq!(u.output_tokens, 500);
        // And the invariant the ledger depends on: the parts add back up to the
        // prompt the server reported.
        assert_eq!(u.prompt_tokens(), 200_000);
    }

    #[test]
    fn usage_with_no_cache_detail_is_all_uncached_input() {
        let u = translate_usage(&json!({ "prompt_tokens": 10, "completion_tokens": 2 }));
        assert_eq!(u.input_tokens, 10);
        assert_eq!(u.cache_read_input_tokens, 0);
        assert_eq!(u.prompt_tokens(), 10);
    }

    #[test]
    fn the_finish_reasons_map_onto_artms_own_vocabulary() {
        assert_eq!(translate_finish_reason(Some("stop")), StopReason::EndTurn);
        assert_eq!(translate_finish_reason(Some("tool_calls")), StopReason::ToolUse);
        assert_eq!(translate_finish_reason(Some("length")), StopReason::MaxTokens);
        assert!(matches!(
            translate_finish_reason(Some("content_filter")),
            StopReason::Refusal { .. }
        ));
        // Unknown is reported, never read as a finish.
        assert_eq!(
            translate_finish_reason(Some("something_new")),
            StopReason::Unknown("something_new".into())
        );
    }

    /// A tool call streamed one fragment at a time, which is how every
    /// implementation actually sends them.
    #[test]
    fn a_tool_call_split_across_deltas_is_reassembled() {
        let mut a = Assembler::new();
        a.push(&chunk(json!({"role": "assistant", "content": ""}))).expect("ok");
        a.push(&chunk(json!({"tool_calls": [{
            "index": 0, "id": "call_a", "function": {"name": "ba", "arguments": ""}
        }]})))
        .expect("ok");
        a.push(&chunk(json!({"tool_calls": [{
            "index": 0, "function": {"name": "sh", "arguments": "{\"comm"}
        }]})))
        .expect("ok");
        a.push(&chunk(json!({"tool_calls": [{
            "index": 0, "function": {"arguments": "and\": \"ls\"}"}
        }]})))
        .expect("ok");
        a.push("[DONE]").expect("ok");

        assert!(a.is_complete());
        let c = a.finish();
        assert_eq!(c.calls.len(), 1);
        assert_eq!(c.calls[0].id, "call_a");
        assert_eq!(c.calls[0].name, "bash", "the name arrives in fragments too");
        assert_eq!(c.calls[0].arguments, "{\"command\": \"ls\"}");

        let response = into_messages_response(&c, Model::default()).expect("translated");
        assert_eq!(response.stop_reason, StopReason::ToolUse);
        assert_eq!(response.content[0]["type"], "tool_use");
        assert_eq!(response.content[0]["name"], "bash");
        assert_eq!(response.content[0]["input"]["command"], "ls");
    }

    /// Prose and a tool call in one turn, with usage on the final chunk.
    #[test]
    fn prose_and_usage_survive_the_round_trip() {
        let mut a = Assembler::new();
        a.push(&chunk(json!({"content": "Checking "}))).expect("ok");
        a.push(&chunk(json!({"content": "the tests."}))).expect("ok");
        a.push(
            &json!({
                "id": "chatcmpl-1", "model": "gpt-5",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 7}
            })
            .to_string(),
        )
        .expect("ok");

        let c = a.finish();
        assert_eq!(c.text, "Checking the tests.");
        let r = into_messages_response(&c, Model::default()).expect("translated");
        assert_eq!(r.model, "gpt-5", "the model that served it, for the ledger");
        assert_eq!(r.content[0]["text"], "Checking the tests.");
        assert_eq!(r.stop_reason, StopReason::EndTurn);
        assert_eq!(r.usage.output_tokens, 7);
    }

    /// Several implementations report `stop` beside a tool call. Reading that
    /// literally would turn every tool call on those endpoints into "the model
    /// said nothing actionable".
    #[test]
    fn a_tool_call_reported_with_a_plain_stop_is_still_a_tool_use() {
        let mut c = Completion { finish_reason: Some("stop".into()), ..Completion::default() };
        c.calls.push(PartialCall {
            id: "c1".into(),
            name: FINISH_TOOL.into(),
            arguments: "{\"summary\": \"done\"}".into(),
        });
        let r = into_messages_response(&c, Model::default()).expect("translated");
        assert_eq!(r.stop_reason, StopReason::ToolUse);
    }

    /// Malformed arguments are common and must arrive as a reportable failure
    /// rather than as a panic or as a silently empty command.
    #[test]
    fn arguments_that_are_not_json_are_a_malformed_tool_use() {
        let mut c =
            Completion { finish_reason: Some("tool_calls".into()), ..Completion::default() };
        c.calls.push(PartialCall {
            id: "c1".into(),
            name: BASH_TOOL.into(),
            arguments: "{\"command\": ".into(),
        });
        let e = into_messages_response(&c, Model::default()).expect_err("must not be accepted");
        assert!(matches!(e, WireFailure::MalformedToolUse { .. }), "{e:?}");
    }

    /// An error delivered inside a 200 stream otherwise looks exactly like a
    /// model that said nothing.
    #[test]
    fn an_error_inside_the_stream_is_a_transport_failure() {
        let mut a = Assembler::new();
        let e = a
            .push(&json!({"error": {"message": "rate limited"}}).to_string())
            .expect_err("an error chunk must fail the attempt");
        assert!(e.describe().contains("rate limited"), "{e:?}");
    }

    /// The request must not carry a parameter this generation rejects, and must
    /// carry the two that make the turn decision work at all.
    #[test]
    fn the_request_body_asks_for_one_tool_call_and_for_usage() {
        let conv = conversation();
        let prompt = TurnPrompt::new(&conv);
        let body = build_request(&OpenAiConfig::default(), &prompt);
        assert_eq!(body["tool_choice"], "auto", "forcing a tool is a 400 on several endpoints");
        assert_eq!(body["parallel_tool_calls"], false, "one decision per turn");
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["stream_options"]["include_usage"], true,
            "without this a streamed turn reports no usage and the ledger counts nothing"
        );
        for banned in ["temperature", "top_p", "top_k", "cache_control"] {
            assert!(body.get(banned).is_none(), "{banned} must not be sent");
        }
        // And the effort knob is off unless asked for, because an unknown
        // endpoint may reject it.
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn effort_is_sent_only_when_the_endpoint_is_known_to_take_it() {
        let conv = conversation();
        let prompt = TurnPrompt::new(&conv);
        let config = OpenAiConfig {
            send_effort: true,
            effort: Some(Effort::High),
            ..OpenAiConfig::default()
        };
        let body = build_request(&config, &prompt);
        assert_eq!(body["reasoning_effort"], "high");
    }

    /// An endpoint is the one thing this backend cannot default, and the error
    /// has to say why rather than inventing one.
    #[test]
    fn a_provider_with_no_base_url_is_refused_with_the_reason() {
        let config = OpenAiConfig { base_url: String::new(), ..OpenAiConfig::default() };
        let e = config.validate().expect_err("must be refused");
        assert!(e.contains("base_url"), "{e}");
        assert!(e.contains("guessing"), "it must say why there is no default: {e}");

        let config = OpenAiConfig { base_url: "api.openai.com".into(), ..OpenAiConfig::default() };
        assert!(config.validate().is_err(), "a URL with no scheme is not a URL");
    }

    /// A local server needs no credential, and that must not read as a
    /// misconfiguration.
    #[test]
    fn a_local_endpoint_needs_no_credential() {
        let config = OpenAiConfig {
            base_url: "http://localhost:11434/v1".into(),
            ..OpenAiConfig::default()
        };
        let p = OpenAiProvider::new(config, None, 1).expect("a provider with no key");
        assert_eq!(p.name(), "openai-compatible");
    }

    /// An unknown model must not drag an Anthropic-only parameter along with
    /// it. This is the cross-check between the open model id and this wire.
    #[test]
    fn a_turn_against_an_unknown_model_is_counted() {
        let c = Completion {
            model: "deepseek-reasoner".into(),
            finish_reason: Some("tool_calls".into()),
            usage: Some(json!({"prompt_tokens": 50, "completion_tokens": 10})),
            calls: vec![PartialCall {
                id: "c1".into(),
                name: FINISH_TOOL.into(),
                arguments: "{\"summary\": \"done\"}".into(),
            }],
            ..Completion::default()
        };
        let r = into_messages_response(&c, Model::default()).expect("translated");
        let d = interpret(
            &r,
            ToolSet::full(),
            Model::default(),
            CommandPolicy::default(),
            &CallFacts::default(),
        )
        .expect("a decision");
        assert_eq!(d.spend.model.id(), "deepseek-reasoner");
        assert_eq!(d.spend.usage.output_tokens, 10, "the tokens are still counted");
    }

    /// An assistant turn carrying only dropped block types must not become an
    /// empty message the endpoint rejects.
    #[test]
    fn an_assistant_turn_of_only_thinking_is_dropped_rather_than_sent_empty() {
        let mut out = Vec::new();
        translate_one(
            Role::Assistant,
            &[json!({"type": "thinking", "thinking": "...", "signature": "s"})],
            &mut out,
        );
        assert!(out.is_empty(), "{out:#?}");
    }

    fn sse(data: &str) -> String {
        format!("data: {data}\n\n")
    }

    /// A stream that ends without `[DONE]` is a truncated stream, as on the
    /// Anthropic wire, and not a model that chose to stop there.
    #[test]
    fn a_stream_that_ends_without_done_is_a_truncated_stream() {
        let mut reader = CompletionReader::new(crate::StreamEnd::Done);
        let body = sse(&chunk(json!({ "content": "Running the te" })));
        assert!(!reader.feed(body.as_bytes()).expect("well-formed"));
        let f = reader.finish().expect_err("no [DONE]");
        assert!(
            matches!(*f.failure, WireFailure::TruncatedStream { events: 1 }),
            "{:?}",
            f.failure
        );

        let mut reader = CompletionReader::new(crate::StreamEnd::Done);
        let body = format!("{}{}", sse(&chunk(json!({ "content": "hi" }))), sse("[DONE]"));
        assert!(reader.feed(body.as_bytes()).expect("well-formed"));
        assert_eq!(reader.finish().expect("complete").text, "hi");
    }

    /// `stream_end = "finish"`: a clean close after a `finish_reason` ends
    /// the stream, and a close before one is still a truncated stream.
    #[test]
    fn a_finish_reason_ends_the_stream_when_the_vendor_says_so() {
        let finished = format!(
            "{}{}",
            sse(&chunk(json!({ "content": "hi" }))),
            sse(&json!({ "id": "c", "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }).to_string())
        );
        let mut reader = CompletionReader::new(crate::StreamEnd::FinishReason);
        assert!(!reader.feed(finished.as_bytes()).expect("well-formed"), "still open");
        let c = reader.finish().expect("a finish_reason is an end");
        assert_eq!((c.text.as_str(), c.finish_reason.as_deref()), ("hi", Some("stop")));

        let mut reader = CompletionReader::new(crate::StreamEnd::Done);
        reader.feed(finished.as_bytes()).expect("well-formed");
        assert!(reader.finish().is_err(), "the default still waits for [DONE]");

        let mut reader = CompletionReader::new(crate::StreamEnd::FinishReason);
        reader.feed(sse(&chunk(json!({ "content": "Running the te" }))).as_bytes()).expect("ok");
        let f = reader.finish().expect_err("no finish_reason, no end");
        assert!(matches!(*f.failure, WireFailure::TruncatedStream { .. }), "{:?}", f.failure);
    }

    /// The usage chunk arrived and then the connection dropped: the failure
    /// carries that usage so the ledger records it.
    #[test]
    fn a_truncated_stream_after_its_usage_chunk_reports_the_usage() {
        let mut reader = CompletionReader::new(crate::StreamEnd::Done);
        let usage = json!({ "id": "c", "choices": [], "usage": { "prompt_tokens": 500, "completion_tokens": 7 } });
        reader.feed(sse(&usage.to_string()).as_bytes()).expect("well-formed");
        let f = reader.finish().expect_err("no [DONE]");
        assert_eq!(f.billed.input_tokens, 500);
        assert_eq!(f.billed.output_tokens, 7);
    }

    /// A completion whose arguments are not JSON was still billed.
    #[test]
    fn malformed_arguments_keep_the_completions_usage() {
        let completion = Completion {
            calls: vec![PartialCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: "{\"command\": ".into(),
            }],
            usage: Some(json!({ "prompt_tokens": 900, "completion_tokens": 40 })),
            ..Completion::default()
        };
        let f = settle(completion, Model::default()).expect_err("not JSON");
        assert!(matches!(*f.failure, WireFailure::MalformedToolUse { .. }), "{:?}", f.failure);
        assert_eq!(f.billed.input_tokens, 900);
        assert_eq!(f.billed.output_tokens, 40);
    }

    /// Tool calls are stored densely by index, so a huge index is refused
    /// rather than allocated.
    #[test]
    fn a_tool_call_index_past_the_cap_is_refused() {
        let mut a = Assembler::new();
        let e = a
            .push(&chunk(json!({ "tool_calls": [{ "index": 4_000_000_000_u64, "id": "x" }] })))
            .expect_err("refused");
        assert!(e.describe().contains("index"), "{}", e.describe());
        assert!(a.finish().calls.is_empty(), "nothing was allocated");
    }
}
