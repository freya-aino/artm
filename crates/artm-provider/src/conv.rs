//! The conversation, the tools, and the system prompt.
//!
//! Three concerns that look separable and are not, because all three are the
//! *cached prefix* and the prefix is matched byte for byte. The rendered order
//! is `tools` → `system` → `messages`, so anything volatile anywhere in that
//! sequence invalidates everything after it. A timestamp in the system prompt
//! is not a small mistake: it is a silent decision to pay full price for every
//! prompt, forever, with no error and nothing in the logs.
//!
//! So the types here are shaped by that constraint rather than by convenience:
//!
//! - The tool list is a fixed array in a fixed order. It is not built from a
//!   map, not sorted at call time, and not conditional.
//! - [`SystemPrompt`] splits in two at the cache breakpoint. The static half
//!   holds the harness contract; the volatile half — working directory, run id,
//!   the wall clock if anyone ever wants one — goes *after* it, where it costs
//!   a few tokens a turn instead of the whole prompt.
//! - [`Conversation`] is append-only and has no editing API at all. Thinking
//!   blocks on this model generation are signed and bound to the conversation
//!   that produced them, so rewriting an earlier turn makes the next request a
//!   400 rather than a cache miss. The way not to edit history is to offer no
//!   way to edit it.

use artm_shell::Budget;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::model::Model;

/// The Anthropic-defined bash tool's wire type, pinned.
///
/// Schema-less and client-executed: the input schema is built into the model
/// and must not be sent. A user-defined tool that happens to be named `bash`
/// is a *different* tool with none of the built-in behaviour, which is the
/// mistake this constant exists to prevent.
pub const BASH_TOOL_TYPE: &str = "bash_20250124";

/// The three names a turn can end on.
pub const BASH_TOOL: &str = "bash";
/// Asking the user something. A tool rather than a convention, so that
/// `AwaitingInput` is a field.
pub const ASK_TOOL: &str = "ask_user";
/// Declaring the task complete.
pub const FINISH_TOOL: &str = "finish";

/// The tool set a turn is offered.
///
/// Fixed, in this order, for every turn of every run. The order is part of the
/// cache key; a set assembled from a `HashMap` would reorder between processes
/// and nothing would ever cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolSet {
    /// Offer the real bash tool. Off only for a run that is meant to talk
    /// rather than act — a question-only consultation.
    pub bash: bool,
}

impl ToolSet {
    /// The normal set: bash, ask, finish.
    #[must_use]
    pub const fn full() -> Self {
        Self { bash: true }
    }

    /// Ask and finish only. A run that cannot act can still ask.
    #[must_use]
    pub const fn no_shell() -> Self {
        Self { bash: false }
    }

    /// The `tools` array, rendered.
    ///
    /// `strict: true` on the two custom tools is what replaces a forced
    /// `tool_choice`: this generation 400s on `tool_choice: any`, so artm
    /// cannot *make* the model call a tool, but it can guarantee that when the
    /// model does, the arguments validate against the schema exactly. That
    /// guarantee is why [`artm_core::Confidence::Certain`] is honest
    /// here.
    ///
    /// `eager_input_streaming` is deliberately absent. It trades the API's
    /// input validation for earlier fragments, which is a good trade for a tool
    /// that takes a file body and a bad one for three tools whose largest field
    /// is a shell command — and the validation it would give up is the thing
    /// making the decision structured.
    #[must_use]
    pub fn render(self) -> Vec<Value> {
        let mut tools = Vec::with_capacity(3);
        if self.bash {
            tools.push(json!({ "type": BASH_TOOL_TYPE, "name": BASH_TOOL }));
        }
        tools.push(json!({
            "name": ASK_TOOL,
            "description": "Ask the human a question and wait for their answer. \
                            Use this whenever you need a decision, a credential, \
                            a preference, or any information you cannot obtain by \
                            running a command. The run stops and the human is \
                            notified.",
            "strict": true,
            "input_schema": {
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "The question, in full. The human may not \
                                        have been watching."
                    },
                    // Required and nullable rather than optional: OpenAI's
                    // strict mode requires every property, and one schema for
                    // both vendors is one schema to reason about. No
                    // `maxItems`: strict mode does not take array constraints,
                    // so the cap is `interpret`'s. See `ASK_OPTIONS_MAX`.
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
            }
        }));
        tools.push(json!({
            "name": FINISH_TOOL,
            "description": "Declare the task complete. The run stops, but is not \
                            closed: the human can answer and you will be asked to \
                            continue.",
            "strict": true,
            "input_schema": {
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "What you did and what the human should \
                                        check, in a few sentences."
                    }
                },
                "required": ["summary"],
                "additionalProperties": false
            }
        }));
        tools
    }

    /// Whether `name` is one of the tools that ends a turn with a decision.
    #[must_use]
    pub fn is_decision_tool(self, name: &str) -> bool {
        matches!(name, ASK_TOOL | FINISH_TOOL) || (self.bash && name == BASH_TOOL)
    }
}

/// What the model is told about how much of its command's output it will see.
///
/// The other half of the token budget. [`artm_shell::Budget`] decides how many
/// bytes of a command's output reach the model; this tells the model, up front,
/// what that number is — because a model that does not know its output will be
/// elided writes `cargo test 2>&1` and loses the failure, while one that does
/// writes `cargo test 2>&1 | tail -40`. The elision marker already names the
/// log path and teaches `grep`; this is the same honesty, one turn earlier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputBrief {
    pub head_bytes: usize,
    pub tail_bytes: usize,
    pub max_lines: usize,
}

impl From<Budget> for OutputBrief {
    fn from(b: Budget) -> Self {
        Self { head_bytes: b.head_bytes, tail_bytes: b.tail_bytes, max_lines: b.max_lines }
    }
}

impl OutputBrief {
    fn sentence(&self) -> String {
        format!(
            "Each command's output is truncated to roughly the first {} and last {} bytes \
             (at most {} lines). What is dropped is replaced by a marker naming a log file \
             you can read with your own shell, so prefer `| tail -n 40`, `| grep -n`, or \
             redirecting to a file and inspecting it over dumping a whole build log.",
            self.head_bytes, self.tail_bytes, self.max_lines
        )
    }
}

/// The system prompt, split at the cache breakpoint.
///
/// `static_part` is identical for every turn of every run that shares a
/// harness. `volatile_part` is whatever is true only of this turn. Both are
/// sent; only the first is marked cacheable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPrompt {
    /// The contract: what the agent is, what the tools mean, how a turn ends.
    pub static_part: String,
    /// Per-run and per-turn facts. Rendered after the breakpoint, so changing
    /// it costs a few tokens rather than the whole prefix.
    pub volatile_part: String,
}

impl SystemPrompt {
    /// The standard harness contract.
    ///
    /// Written as instructions rather than as a schema because the schema is
    /// already on the tools. What this adds is the two things no schema can
    /// say: that a turn must end in exactly one tool call, and what artm will
    /// do if it does not — see [`crate::decision::Derivation`]. Telling the
    /// model the failure mode is the cheapest way to not hit it.
    #[must_use]
    pub fn harness(tools: ToolSet, output: OutputBrief) -> Self {
        let mut s = String::with_capacity(2048);
        s.push_str(
            "You are an autonomous software engineering agent running inside artm, \
             a terminal multiplexer that is also your harness.\n\n",
        );
        if tools.bash {
            s.push_str(
                "Your tools are `bash`, `ask_user` and `finish`.\n\n\
                 `bash` runs one command in a persistent shell that keeps its working \
                 directory, its environment and its shell variables between turns. It is \
                 a real interactive-capable shell on a pty, shared with the human, who can \
                 watch and type into it. Everything you can do, you do through it: there \
                 is no file-editing tool, no search tool and no web tool.\n\n",
            );
        } else {
            s.push_str(
                "Your tools are `ask_user` and `finish`. You cannot run commands on this \
                 run.\n\n",
            );
        }
        s.push_str(
            "End every turn with exactly one tool call:\n\n\
             - `bash` when you have something to run. The run shows as working.\n\
             - `ask_user` when you need the human. The run stops and they are notified. \
               This is the one state the whole product exists to surface, so use it \
               deliberately and not as a hedge.\n\
             - `finish` when the task is done. The run stops but is not closed; the human \
               may answer and you will be asked to continue.\n\n\
             Do not make two of those calls in one turn: a command and a question are \
             different turns, and a turn that contains both is discarded. If you end a turn \
             with text and no tool call at all, artm will treat the text as a question and \
             stop the run to show it to the human, because waiting for someone who was not \
             asked is recoverable and claiming success wrongly is not.\n\n",
        );
        if tools.bash {
            s.push_str(&output.sentence());
            s.push_str(
                "\n\nYou may say a sentence before a tool call to explain your reasoning. \
                 Keep it to a sentence: it is read in a status line, not a document.\n",
            );
        }
        Self { static_part: s, volatile_part: String::new() }
    }

    /// Add a per-turn fact. Goes after the cache breakpoint.
    #[must_use]
    pub fn with_volatile(mut self, line: impl std::fmt::Display) -> Self {
        if !self.volatile_part.is_empty() {
            self.volatile_part.push('\n');
        }
        self.volatile_part.push_str(&line.to_string());
        self
    }

    /// Whether the prefix ending at this block is long enough that a
    /// `cache_control` marker will actually produce an entry.
    ///
    /// The minimum is 512 tokens on all four current models, and a prefix below
    /// it is silently not cached — no error, `cache_creation_input_tokens: 0`.
    ///
    /// **The minimum applies to the prefix, not to the block**, which is why
    /// `tools` is a parameter. The render order is `tools` → `system` →
    /// `messages`, so a marker on the last system block is a marker on the tool
    /// definitions *plus* this prompt, and measuring only the prompt would
    /// decline to cache a prefix that is comfortably over the line. That
    /// mistake is invisible: everything keeps working and every turn pays full
    /// price.
    ///
    /// Four bytes to the token is a coarse estimate, used only to decide
    /// whether to place a marker and never to bill anything. The conservative
    /// direction is to not mark: an unmarked long prefix costs money, a marked
    /// short one costs a misleading expectation that caching is working, and
    /// the second is harder to notice.
    #[must_use]
    pub fn is_worth_caching(&self, model: Model, tools: ToolSet) -> bool {
        let tools_bytes: usize = serde_json::to_string(&tools.render()).map_or(0, |s| s.len());
        let bytes = tools_bytes.saturating_add(self.static_part.len());
        let estimated_tokens = u64::try_from(bytes / 4).unwrap_or(u64::MAX);
        estimated_tokens >= u64::from(model.cache_minimum_tokens())
    }

    /// The `system` array.
    ///
    /// Two text blocks at most, with the breakpoint on the first. One block
    /// when there is nothing volatile to say.
    #[must_use]
    pub fn render(&self, model: Model, tools: ToolSet) -> Vec<Value> {
        let mut blocks = Vec::with_capacity(2);
        let mut first = json!({ "type": "text", "text": self.static_part });
        if self.is_worth_caching(model, tools) {
            first["cache_control"] = json!({ "type": "ephemeral" });
        }
        blocks.push(first);
        if !self.volatile_part.is_empty() {
            blocks.push(json!({ "type": "text", "text": self.volatile_part }));
        }
        blocks
    }
}

/// Who said it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// One message.
///
/// `content` is a list of raw JSON blocks rather than a typed enum, which is a
/// deliberate choice and the only one in this crate that trades type safety for
/// correctness. An assistant turn may contain block types this build has never
/// heard of, and it must be replayed *unchanged*: a thinking block carries a
/// signature bound to this conversation, and a round trip through a typed enum
/// that dropped an unknown field would invalidate it. Opaque blocks cannot be
/// corrupted by a type that is out of date.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Value>,
}

impl Message {
    /// A plain text message from the user.
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: vec![json!({ "type": "text", "text": text.into() })] }
    }

    /// An assistant turn, verbatim as it arrived.
    #[must_use]
    pub fn assistant(content: Vec<Value>) -> Self {
        Self { role: Role::Assistant, content }
    }

    /// A tool result. `is_error` is the documented way to tell the model its
    /// tool call failed, and it lets the model recover instead of repeating
    /// itself.
    #[must_use]
    pub fn tool_result(
        tool_use_id: impl Into<String>,
        text: impl Into<String>,
        is_error: bool,
    ) -> Self {
        let mut block = json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id.into(),
            "content": text.into(),
        });
        if is_error {
            block["is_error"] = json!(true);
        }
        Self { role: Role::User, content: vec![block] }
    }
}

/// The conversation so far.
///
/// Append-only by construction. There is no `remove`, no `truncate`, no
/// `messages_mut`, and that is the entire design: an edit to an earlier turn
/// invalidates every signed thinking block after it, and the API reports that
/// as a 400 with a message about a block bound to a different conversation,
/// which is a hard failure in the middle of a long run. Context management, if
/// artm ever needs it, is the server's `context_management` or `compaction`
/// parameter, both of which are append-only edits the server itself makes.
#[derive(Debug, Clone, PartialEq)]
pub struct Conversation {
    system: SystemPrompt,
    messages: Vec<Message>,
}

impl Conversation {
    /// Start a conversation with the human's task as the first message.
    ///
    /// The first message must be a user message, and an assistant message must
    /// never be last — this generation rejects a prefill outright.
    #[must_use]
    pub fn new(system: SystemPrompt, task: impl Into<String>) -> Self {
        Self { system, messages: vec![Message::user_text(task)] }
    }

    /// Rebuild a conversation from a persisted transcript.
    ///
    /// This is the **only** way to construct a `Conversation` from data rather
    /// than by appending, and it is a named constructor rather than a derived
    /// `Deserialize` on purpose. A blanket `Deserialize` can build any shape,
    /// including a truncated one, which is exactly the back door this type's
    /// append-only design exists to not have: there is no `remove`, no
    /// `truncate` and no `messages_mut`, and a deserialiser would be all three
    /// at once.
    ///
    /// So the door is one function, it says what it does in its name, and it
    /// [`validate`](Self::validate)s on the way in — because a transcript that
    /// cannot be sent should fail here, where the caller can report a run as
    /// unrecoverable, rather than as a 400 in the middle of the first turn
    /// after a restart.
    ///
    /// See [`crate::transcript`] and
    /// [ADR-0040](../../../SPEC.md).
    pub fn restore(
        system: SystemPrompt,
        messages: Vec<Message>,
    ) -> std::result::Result<Self, String> {
        let conv = Self { system, messages };
        conv.validate()?;
        Ok(conv)
    }

    #[must_use]
    pub const fn system(&self) -> &SystemPrompt {
        &self.system
    }

    #[must_use]
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Append an assistant turn exactly as it arrived.
    pub fn push_assistant(&mut self, content: Vec<Value>) {
        self.messages.push(Message::assistant(content));
    }

    /// Append a message.
    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }

    /// Rebuild a conversation that was **suspended**, which may end on an
    /// assistant turn nobody has answered yet.
    ///
    /// [`Self::restore`] validates, and validation is a *sendability* check:
    /// this generation rejects a conversation ending on an assistant message
    /// as a prefill. That is the right door for a conversation about to be
    /// sent and the wrong one for a conversation being recovered, because a
    /// suspended run legitimately holds exactly that shape — `record_decision`
    /// appends the assistant turn, and the conversation stays un-sendable
    /// until [`crate::conv::Message::tool_result`]s arrive through `answer`.
    ///
    /// So `restore` was stricter than the type's own invariant, and the
    /// consequence was that a run killed **mid-turn** — the case recovery
    /// exists for — could not be read back at all. The alternative considered
    /// was to drop the trailing assistant turn, which is safe (a prefix is not
    /// an edit) and loses the question: a model that had just called
    /// `ask_user` would have its question discarded, the person would answer a
    /// question no longer in the conversation, and the model would see a bare
    /// reply to nothing.
    ///
    /// Returns the conversation and the `tool_use` ids of that trailing turn,
    /// which are what the resumed run owes an answer to. An empty list means
    /// the conversation ends on a user message and is sendable as it stands.
    pub fn restore_suspended(
        system: SystemPrompt,
        messages: Vec<Message>,
    ) -> std::result::Result<(Self, Vec<String>), String> {
        let conv = Self { system, messages };
        conv.validate_shape()?;
        let pending = conv.unanswered_tool_use_ids();
        Ok((conv, pending))
    }

    /// The structural half of [`Self::validate`]: a first user message and
    /// alternating roles, with no opinion about what the last one is.
    fn validate_shape(&self) -> std::result::Result<(), String> {
        let Some(first) = self.messages.first() else {
            return Err("a conversation with no messages cannot be recovered".into());
        };
        if first.role != Role::User {
            return Err("a conversation must begin with a user message".into());
        }
        self.check_alternation_and_content()
    }

    /// Roles alternate, and no message is empty.
    ///
    /// An empty `content` array is a 400 on the next request whichever role
    /// carries it, and it used to arrive two ways: a refused turn recorded as
    /// an assistant message with nothing in it, and the user message that then
    /// answered no tool calls. Both are now never pushed; this is what says so
    /// when something else tries.
    fn check_alternation_and_content(&self) -> std::result::Result<(), String> {
        if let Some(i) = self.messages.iter().position(|m| m.content.is_empty()) {
            return Err(format!(
                "message {i} ({:?}) has no content, which the API rejects",
                self.messages[i].role
            ));
        }
        for (i, pair) in self.messages.windows(2).enumerate() {
            if pair[0].role == pair[1].role {
                return Err(format!(
                    "messages {i} and {} are both {:?}: roles must alternate",
                    i + 1,
                    pair[0].role
                ));
            }
        }
        Ok(())
    }

    /// The `tool_use` ids of a trailing assistant turn, which nothing has
    /// answered.
    ///
    /// Empty unless the conversation ends on an assistant message, because a
    /// `tool_use` in any earlier turn was answered by the user message after
    /// it — that pairing is what the API requires and what `answer` maintains.
    fn unanswered_tool_use_ids(&self) -> Vec<String> {
        let Some(last) = self.messages.last() else { return Vec::new() };
        if last.role != Role::Assistant {
            return Vec::new();
        }
        last.content
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
            .filter_map(|b| b.get("id").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect()
    }

    /// Whether the conversation is in a shape the API will accept: it ends on a
    /// user message, and no two adjacent messages share a role.
    ///
    /// Checked rather than assumed because the failure is a 400 mid-run, and
    /// because the run loop assembling tool results is the kind of code where
    /// an early `continue` leaves two user messages adjacent.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let Some(last) = self.messages.last() else {
            return Err("a conversation with no messages cannot be sent".into());
        };
        if last.role != Role::User {
            return Err(
                "the conversation ends on an assistant message, which this model generation \
                 rejects as a prefill"
                    .into(),
            );
        }
        self.check_alternation_and_content()
    }

    /// The `messages` array, with the sliding cache breakpoint in place.
    ///
    /// Two explicit breakpoints in all: one on the static system prefix, which
    /// never moves, and one here on the last block of the *second to last* user
    /// message. The second one is what makes a long agent loop affordable — the
    /// whole conversation up to the previous turn is read from cache — and it
    /// goes on the second-to-last rather than the last message because the last
    /// one is this turn's new content, which has never been seen and so can
    /// only be written, never read.
    ///
    /// Four breakpoints are allowed. artm uses two and leaves the rest unspent:
    /// each one is a write premium on the bytes behind it, and a breakpoint
    /// that is never read back is a pure surcharge.
    #[must_use]
    pub fn render_messages(&self) -> Vec<Value> {
        let mark_at = self.breakpoint_index();
        self.messages
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let mut content = m.content.clone();
                if Some(i) == mark_at
                    && let Some(last) = content.last_mut()
                    && let Some(obj) = last.as_object_mut()
                {
                    obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
                }
                json!({ "role": m.role, "content": content })
            })
            .collect()
    }

    /// Which message carries the sliding breakpoint, if any.
    ///
    /// The last user message before the current one. `None` for a conversation
    /// too short for the distinction to mean anything, where the system prefix
    /// is already doing the work.
    fn breakpoint_index(&self) -> Option<usize> {
        self.messages
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, m)| m.role == Role::User)
            .nth(1)
            .map(|(i, _)| i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brief() -> OutputBrief {
        Budget::default().into()
    }

    #[test]
    fn the_bash_tool_is_declared_by_type_and_name_with_no_schema() {
        let tools = ToolSet::full().render();
        let bash = &tools[0];
        assert_eq!(bash["type"], BASH_TOOL_TYPE);
        assert_eq!(bash["name"], BASH_TOOL);
        assert!(
            bash.get("input_schema").is_none(),
            "the bash tool's schema is built into the model and must not be sent"
        );
    }

    #[test]
    fn the_custom_tools_are_strict_and_closed_so_their_arguments_validate() {
        let tools = ToolSet::full().render();
        for t in tools.iter().filter(|t| t.get("type").is_none()) {
            let name = t["name"].as_str().unwrap();
            assert_eq!(t["strict"], true, "{name}");
            assert_eq!(t["input_schema"]["additionalProperties"], false, "{name}");
            assert!(
                t["input_schema"]["required"].as_array().is_some_and(|r| !r.is_empty()),
                "{name}"
            );
        }
    }

    /// The tool list is part of the cache key, so its order must be a property
    /// of the code and not of a hash map's iteration.
    #[test]
    fn the_tool_list_renders_in_the_same_order_every_time() {
        let a = ToolSet::full().render();
        let b = ToolSet::full().render();
        assert_eq!(a, b);
        let names: Vec<_> = a.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, [BASH_TOOL, ASK_TOOL, FINISH_TOOL]);
    }

    #[test]
    fn a_run_without_a_shell_still_offers_ask_and_finish() {
        let tools = ToolSet::no_shell().render();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, [ASK_TOOL, FINISH_TOOL]);
        assert!(!ToolSet::no_shell().is_decision_tool(BASH_TOOL));
        assert!(ToolSet::no_shell().is_decision_tool(ASK_TOOL));
    }

    /// The silent-invalidator test. Everything that changes between turns must
    /// live after the breakpoint.
    #[test]
    fn the_cached_prefix_contains_nothing_that_changes_between_turns() {
        let a = SystemPrompt::harness(ToolSet::full(), brief())
            .with_volatile("cwd: /home/u/a")
            .with_volatile("run: 7");
        let b = SystemPrompt::harness(ToolSet::full(), brief())
            .with_volatile("cwd: /home/u/b")
            .with_volatile("run: 8");
        assert_eq!(a.static_part, b.static_part, "the static half must be byte-identical");
        assert_ne!(a.volatile_part, b.volatile_part);

        let blocks = a.render(Model::Opus55, ToolSet::full());
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].get("cache_control").is_some(), "the breakpoint is on the static half");
        assert!(blocks[1].get("cache_control").is_none());
        assert!(blocks[1]["text"].as_str().unwrap().contains("/home/u/a"));
        assert!(!blocks[0]["text"].as_str().unwrap().contains("/home/u/a"));
    }

    #[test]
    fn a_system_prompt_too_short_to_cache_is_not_marked() {
        let short = SystemPrompt { static_part: "be helpful".into(), volatile_part: String::new() };
        assert!(!short.is_worth_caching(Model::Opus55, ToolSet::no_shell()));
        let blocks = short.render(Model::Opus55, ToolSet::no_shell());
        assert_eq!(blocks.len(), 1);
        assert!(
            blocks[0].get("cache_control").is_none(),
            "a marker below the minimum caches nothing and promises that it did"
        );
        assert!(
            SystemPrompt::harness(ToolSet::full(), brief())
                .is_worth_caching(Model::Opus55, ToolSet::full()),
            "the real harness prompt and tool list clear the 512-token minimum"
        );
    }

    /// The prefix is `tools` then `system`, so the minimum applies to both
    /// together. Measuring only the prompt declines to cache a prefix that is
    /// over the line, and does it silently.
    #[test]
    fn the_cache_estimate_counts_the_tool_definitions_because_they_render_first() {
        // A prompt that is itself below the minimum but is carried over it by
        // the tool list that renders in front of it.
        let bytes = serde_json::to_string(&ToolSet::full().render()).unwrap().len();
        let shortfall = 512 * 4 - bytes.min(512 * 4);
        let prompt =
            SystemPrompt { static_part: "x".repeat(shortfall + 8), volatile_part: String::new() };
        assert!(
            bytes > 400,
            "the three tool definitions are a substantial part of the prefix: {bytes} bytes"
        );
        assert!(prompt.is_worth_caching(Model::Opus55, ToolSet::full()));
        assert!(
            !SystemPrompt { static_part: "x".repeat(8), volatile_part: String::new() }
                .is_worth_caching(Model::Opus55, ToolSet::full()),
            "the tool list alone is not enough"
        );
    }

    #[test]
    fn the_harness_prompt_tells_the_model_what_a_text_only_turn_will_be_read_as() {
        let p = SystemPrompt::harness(ToolSet::full(), brief()).static_part;
        assert!(p.contains("exactly one tool call"), "{p}");
        assert!(p.contains("question"), "{p}");
        assert!(p.contains("discarded"), "two decisions in one turn: {p}");
        assert!(p.contains("tail"), "the output budget teaches the retrieval: {p}");
    }

    #[test]
    fn the_output_brief_comes_from_the_shells_own_budget() {
        let b = Budget::default();
        let brief: OutputBrief = b.into();
        assert_eq!(brief.head_bytes, b.head_bytes);
        assert_eq!(brief.tail_bytes, b.tail_bytes);
        assert!(brief.sentence().contains(&b.max_lines.to_string()));
    }

    fn convo() -> Conversation {
        Conversation::new(SystemPrompt::harness(ToolSet::full(), brief()), "fix the build")
    }

    /// The reason `content` is opaque JSON: a signed thinking block must come
    /// back byte-identical or the next request is a 400.
    #[test]
    fn the_assistant_turn_is_replayed_unchanged_so_thinking_signatures_survive() {
        let mut c = convo();
        let reply = vec![
            json!({
                "type": "thinking",
                "thinking": "",
                "signature": "SIG",
                "a_field_this_build_has_never_heard_of": [1, 2, 3]
            }),
            json!({ "type": "tool_use", "id": "toolu_1", "name": "bash", "input": {"command": "ls"} }),
        ];
        c.push_assistant(reply.clone());
        c.push(Message::tool_result("toolu_1", "a\nb\n", false));

        let rendered = c.render_messages();
        let assistant = rendered.iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(assistant["content"], serde_json::to_value(&reply).unwrap());
    }

    #[test]
    fn the_sliding_breakpoint_lands_on_the_previous_user_turn_not_the_newest() {
        let mut c = convo();
        c.push_assistant(vec![json!({"type": "text", "text": "ok"})]);
        c.push(Message::tool_result("toolu_1", "out", false));
        c.push_assistant(vec![json!({"type": "text", "text": "ok"})]);
        c.push(Message::tool_result("toolu_2", "out", false));

        let rendered = c.render_messages();
        let marked: Vec<usize> = rendered
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b.get("cache_control").is_some()))
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(marked, vec![2], "the second-to-last user message, not the last");
        assert_eq!(rendered[4]["role"], "user", "the last message is this turn's new content");
    }

    #[test]
    fn a_two_message_conversation_leans_on_the_system_prefix_alone() {
        let c = convo();
        let rendered = c.render_messages();
        assert_eq!(rendered.len(), 1);
        assert!(rendered[0]["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn a_conversation_ending_on_an_assistant_turn_is_refused_as_a_prefill() {
        let mut c = convo();
        c.push_assistant(vec![json!({"type": "text", "text": "ok"})]);
        let e = c.validate().expect_err("an assistant-last conversation is a 400");
        assert!(e.contains("prefill"), "{e}");
    }

    #[test]
    fn two_adjacent_user_messages_are_refused_naming_their_positions() {
        let mut c = convo();
        c.push(Message::user_text("and also this"));
        let e = c.validate().expect_err("roles must alternate");
        assert!(e.contains("alternate"), "{e}");
        assert!(e.contains('0') && e.contains('1'), "{e}");
    }

    #[test]
    fn a_well_formed_conversation_validates() {
        let mut c = convo();
        c.push_assistant(vec![json!({"type": "text", "text": "ok"})]);
        c.push(Message::tool_result("toolu_1", "out", false));
        c.validate().expect("alternating and user-last");
        assert_eq!(c.len(), 3);
        assert!(!c.is_empty());
    }

    #[test]
    fn a_failed_tool_result_is_flagged_so_the_model_can_recover() {
        let m = Message::tool_result("toolu_1", "no such file", true);
        assert_eq!(m.content[0]["is_error"], true);
        let ok = Message::tool_result("toolu_1", "fine", false);
        assert!(ok.content[0].get("is_error").is_none());
    }

    /// An empty message is a 400 on the next request, so neither door lets one
    /// in: not the sendability check, and not recovery.
    #[test]
    fn a_message_with_no_content_is_rejected() {
        let mut c = Conversation::new(
            SystemPrompt::harness(ToolSet::full(), Budget::default().into()),
            "fix the build",
        );
        c.push_assistant(Vec::new());
        c.push(Message::user_text("carry on"));
        let e = c.validate().expect_err("an empty assistant message");
        assert!(e.contains("no content"), "{e}");
        let e = Conversation::restore_suspended(c.system().clone(), c.messages().to_vec())
            .expect_err("and recovery refuses it too");
        assert!(e.contains("no content"), "{e}");
    }
}
