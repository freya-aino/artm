//! Server-sent events, and folding them back into one response.
//!
//! artm streams every request. Not for a typewriter effect — nothing renders a
//! partial turn — but because a non-streaming request with a large `max_tokens`
//! hits HTTP timeouts, and because a stream that stops is detectable while a
//! socket that hangs is not.
//!
//! The two halves here are deliberately both synchronous and both pure.
//! [`SseDecoder`] turns bytes into events and [`Assembler`] turns events into a
//! [`MessagesResponse`]; neither knows what a socket is. That is the same seam
//! `artm-shell` uses for its framing, and for the same reason: the state
//! machine is where the bugs live, and a state machine over `&[u8]` can be
//! tested exhaustively with no runtime, no network and no fixture server.
//!
//! **Chunk boundaries are arbitrary.** The daemon reads whatever the kernel
//! has, so an event can be split anywhere — between `data` and its colon,
//! inside a UTF-8 sequence, between the two newlines that terminate a frame.
//! Every test in this module is replayed at several chunk sizes for exactly
//! that reason; a decoder that only works on whole frames works right up until
//! production.

use serde_json::{Value, json};

use crate::decision::StopReason;
use crate::retry::{CallFailure, WireFailure};
use crate::usage::Usage;

/// One decoded SSE frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field. Anthropic also repeats it inside `data.type`; this
    /// decoder trusts `data.type`, because that is the one the wire format
    /// guarantees and the one a proxy cannot helpfully rewrite.
    pub name: String,
    /// The concatenated `data:` lines.
    pub data: String,
}

/// The most bytes one SSE frame may buffer before it is complete: the partial
/// line plus every `data` line accumulated for the frame.
///
/// The decoder buffers whatever the server sends until a blank line closes the
/// frame, so without a bound a server that never sends one — broken or
/// hostile — grows the process until the kernel kills it, and on this machine
/// an OOM can take the terminal's scope down with it. 16 MiB is far past any
/// real event: the largest is a single delta, a few KiB.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// The highest content-block or tool-call index a stream may name.
///
/// Blocks are addressed by a server-chosen index and stored densely, so an
/// index of `u32::MAX` would be an allocation of that many blocks. A real turn
/// has a handful; 256 is generous and an index past it is a malformed stream.
pub const MAX_BLOCK_INDEX: usize = 256;

/// Bytes to events.
///
/// Holds at most one partial frame. A frame ends on a blank line; a `data`
/// field spread over several lines is joined with newlines, as the SSE spec
/// requires. A frame that grows past [`MAX_FRAME_BYTES`] before it ends is an
/// error rather than an allocation.
#[derive(Debug, Default)]
pub struct SseDecoder {
    /// Bytes not yet terminated by a newline.
    partial: Vec<u8>,
    /// Fields of the frame being accumulated.
    name: Option<String>,
    data: Vec<String>,
    /// Bytes held in `data`, so the bound is checked without summing.
    data_bytes: usize,
}

impl SseDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes, get whatever frames completed.
    ///
    /// `Err` when a frame has grown past [`MAX_FRAME_BYTES`] without ending.
    /// The stream is abandoned at that point, and what to do about it is the
    /// retry rails' decision.
    pub fn feed(&mut self, bytes: &[u8]) -> std::result::Result<Vec<SseEvent>, WireFailure> {
        let mut out = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                // Tolerate CRLF: a stray carriage return is a framing
                // character here, not content.
                if self.partial.last() == Some(&b'\r') {
                    self.partial.pop();
                }
                let line = String::from_utf8_lossy(&self.partial).into_owned();
                self.partial.clear();
                if let Some(event) = self.line(&line) {
                    out.push(event);
                }
            } else {
                if self.partial.len().saturating_add(self.data_bytes) >= MAX_FRAME_BYTES {
                    return Err(oversized_frame());
                }
                self.partial.push(b);
            }
        }
        Ok(out)
    }

    /// Whether anything is still buffered. A stream that ends here ended
    /// mid-frame.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.partial.is_empty() && self.name.is_none() && self.data.is_empty()
    }

    fn line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            // Frame boundary. A boundary with no data is a keep-alive, not an
            // event.
            if self.data.is_empty() {
                self.name = None;
                return None;
            }
            self.data_bytes = 0;
            return Some(SseEvent {
                name: self.name.take().unwrap_or_default(),
                data: std::mem::take(&mut self.data).join("\n"),
            });
        }
        if line.starts_with(':') {
            // A comment. Used as a heartbeat by some proxies.
            return None;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.name = Some(value.to_string()),
            "data" => {
                // +1 for the newline the lines are joined with.
                self.data_bytes = self.data_bytes.saturating_add(value.len() + 1);
                self.data.push(value.to_string());
            }
            // `id` and `retry` are part of SSE and unused here. Ignored rather
            // than rejected: an unknown field must not break the stream.
            _ => {}
        }
        None
    }
}

fn oversized_frame() -> WireFailure {
    WireFailure::MalformedToolUse {
        tool: "stream".into(),
        detail: format!(
            "an SSE frame grew past {} MiB without ending, which no real event does",
            MAX_FRAME_BYTES / (1024 * 1024)
        ),
    }
}

/// A stream index past [`MAX_BLOCK_INDEX`], as the failure it is.
pub(crate) fn index_too_large(what: &str, index: usize) -> WireFailure {
    WireFailure::MalformedToolUse {
        tool: "stream".into(),
        detail: format!(
            "a {what} arrived at index {index}, past the {MAX_BLOCK_INDEX} this build accepts"
        ),
    }
}

/// One complete turn, as if it had never been streamed.
#[derive(Debug, Clone, PartialEq)]
pub struct MessagesResponse {
    pub id: String,
    /// The model that actually served the turn. May differ from the one asked
    /// for when a server-side fallback stepped in, and the ledger prices the
    /// turn from this field rather than from the request.
    pub model: String,
    pub stop_reason: StopReason,
    /// Content blocks, verbatim, in order.
    pub content: Vec<Value>,
    pub usage: Usage,
}

impl MessagesResponse {
    /// Parse a complete, non-streamed response body.
    ///
    /// Kept because a fixture is far easier to record as one JSON object than
    /// as an SSE transcript, and because the two paths must agree — a test
    /// asserts they do.
    pub fn from_json(v: &Value) -> std::result::Result<Self, WireFailure> {
        let bad = |what: &str| WireFailure::MalformedToolUse {
            tool: "message".into(),
            detail: format!("response is missing {what}"),
        };
        let mut stop = v
            .get("stop_reason")
            .and_then(Value::as_str)
            .map_or(StopReason::EndTurn, StopReason::parse);
        if let StopReason::Refusal { .. } = stop {
            stop = StopReason::Refusal {
                category: field_str(v, "stop_details", "category"),
                explanation: field_str(v, "stop_details", "explanation"),
            };
        }
        Ok(Self {
            id: v.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
            model: v.get("model").and_then(Value::as_str).ok_or_else(|| bad("model"))?.to_string(),
            stop_reason: stop,
            content: v
                .get("content")
                .and_then(Value::as_array)
                .ok_or_else(|| bad("content"))?
                .clone(),
            usage: v
                .get("usage")
                .map(|u| serde_json::from_value(u.clone()).unwrap_or_default())
                .unwrap_or_default(),
        })
    }
}

fn field_str(v: &Value, outer: &str, inner: &str) -> Option<String> {
    v.get(outer)?.get(inner)?.as_str().map(ToString::to_string)
}

/// Events to a response.
///
/// Each content block is rebuilt from the `content_block_start` object it
/// arrived with, so fields this build has never heard of survive into the
/// replayed assistant turn. Only the one field a delta targets is written back:
/// `text` for a text block, `thinking` and `signature` for a thinking block,
/// `input` for a tool call. Everything else is left exactly as the server sent
/// it.
#[derive(Debug, Default)]
pub struct Assembler {
    id: String,
    model: String,
    stop_reason: Option<StopReason>,
    usage: Usage,
    blocks: Vec<Value>,
    /// Per-block accumulators, parallel to `blocks`.
    buffers: Vec<Buffer>,
    saw_stop: bool,
    events: usize,
}

#[derive(Debug, Default, Clone)]
struct Buffer {
    text: String,
    thinking: String,
    signature: String,
    partial_json: String,
}

impl Assembler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many events have been folded in. Reported in a
    /// [`WireFailure::TruncatedStream`] so a log says whether the stream died
    /// immediately or near the end.
    #[must_use]
    pub const fn events(&self) -> usize {
        self.events
    }

    /// The usage reported so far: `message_start`'s figures, and the output
    /// count from the last `message_delta` if one has arrived.
    ///
    /// Read when a stream fails part-way. The prompt was billed the moment the
    /// service sent `message_start`, so a failure after it is not free, and a
    /// ledger that recorded it as a call with no usage would under-count
    /// exactly the runs that are failing over and over.
    #[must_use]
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    /// Whether `message_stop` has arrived.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.saw_stop
    }

    /// Fold one event in.
    ///
    /// Returns `Err` only for an `error` event, which is the service telling us
    /// mid-stream that the turn is not going to happen. A malformed event is
    /// ignored rather than fatal: a field artm does not understand must not
    /// lose a turn that is otherwise fine.
    pub fn push(&mut self, event: &SseEvent) -> std::result::Result<(), WireFailure> {
        self.events += 1;
        let Ok(v) = serde_json::from_str::<Value>(&event.data) else {
            tracing::warn!(name = %event.name, "ignoring an SSE frame whose data is not JSON");
            return Ok(());
        };
        // `data.type` rather than the `event:` field: it is the one the message
        // format guarantees.
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(&event.name);
        match kind {
            "message_start" => {
                if let Some(m) = v.get("message") {
                    self.id = m.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                    self.model =
                        m.get("model").and_then(Value::as_str).unwrap_or_default().to_string();
                    if let Some(u) = m.get("usage")
                        && let Ok(u) = serde_json::from_value::<Usage>(u.clone())
                    {
                        self.usage = u;
                    }
                }
            }
            "content_block_start" => {
                let index = index_of(&v);
                if index > MAX_BLOCK_INDEX {
                    return Err(index_too_large("content block", index));
                }
                let block = v.get("content_block").cloned().unwrap_or_else(|| json!({}));
                while self.blocks.len() <= index {
                    self.blocks.push(json!({}));
                    self.buffers.push(Buffer::default());
                }
                self.blocks[index] = block;
            }
            "content_block_delta" => {
                let index = index_of(&v);
                if index >= self.buffers.len() {
                    tracing::warn!(index, "a delta for a block that never started");
                    return Ok(());
                }
                let buf = &mut self.buffers[index];
                if let Some(d) = v.get("delta") {
                    match d.get("type").and_then(Value::as_str).unwrap_or_default() {
                        "text_delta" => push_str_field(&mut buf.text, d, "text"),
                        "thinking_delta" => push_str_field(&mut buf.thinking, d, "thinking"),
                        "signature_delta" => push_str_field(&mut buf.signature, d, "signature"),
                        "input_json_delta" => {
                            push_str_field(&mut buf.partial_json, d, "partial_json");
                        }
                        other => {
                            tracing::debug!(delta = other, "ignoring an unknown delta type");
                        }
                    }
                }
            }
            "content_block_stop" => {
                let index = index_of(&v);
                if index < self.blocks.len() {
                    self.finish_block(index)?;
                }
            }
            "message_delta" => {
                if let Some(d) = v.get("delta")
                    && let Some(s) = d.get("stop_reason").and_then(Value::as_str)
                {
                    self.stop_reason = Some(match StopReason::parse(s) {
                        StopReason::Refusal { .. } => StopReason::Refusal {
                            category: field_str(d, "stop_details", "category"),
                            explanation: field_str(d, "stop_details", "explanation"),
                        },
                        other => other,
                    });
                }
                // Output tokens are cumulative and final here. The other
                // figures were settled at message_start.
                if let Some(u) = v.get("usage")
                    && let Some(out) = u.get("output_tokens").and_then(Value::as_u64)
                {
                    self.usage.output_tokens = out;
                }
            }
            "message_stop" => self.saw_stop = true,
            "error" => {
                let e = v.get("error").cloned().unwrap_or_else(|| json!({}));
                let kind = e.get("type").and_then(Value::as_str).unwrap_or("api_error");
                let message =
                    e.get("message").and_then(Value::as_str).unwrap_or("no message").to_string();
                // An error delivered inside a 200 stream still has to be
                // classified like a status, or the retry rails cannot see it.
                let code = if kind == "overloaded_error" { 529 } else { 500 };
                return Err(WireFailure::Status {
                    code,
                    kind: Some(kind.to_string()),
                    error_code: None,
                    retry_after: None,
                    message,
                });
            }
            // `ping` and anything new.
            _ => {}
        }
        Ok(())
    }

    /// Write a finished block's accumulated value into the block object.
    fn finish_block(&mut self, index: usize) -> std::result::Result<(), WireFailure> {
        let buf = self.buffers[index].clone();
        let block = &mut self.blocks[index];
        let Some(obj) = block.as_object_mut() else { return Ok(()) };
        match obj.get("type").and_then(Value::as_str).unwrap_or_default() {
            "text" => {
                obj.insert("text".into(), json!(buf.text));
            }
            "thinking" => {
                obj.insert("thinking".into(), json!(buf.thinking));
                if !buf.signature.is_empty() {
                    obj.insert("signature".into(), json!(buf.signature));
                }
            }
            "tool_use" => {
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("unknown").to_string();
                // A tool with no arguments sends no deltas at all, and
                // `content_block_start` already carries `"input": {}`.
                if !buf.partial_json.is_empty() {
                    let parsed: Value = serde_json::from_str(&buf.partial_json).map_err(|e| {
                        WireFailure::MalformedToolUse { tool: name, detail: e.to_string() }
                    })?;
                    obj.insert("input".into(), parsed);
                }
            }
            // A block type this build does not assemble. Left exactly as it
            // arrived, which is the only safe thing to do with it.
            _ => {}
        }
        Ok(())
    }

    /// The finished response, or why there is not one.
    pub fn finish(self) -> std::result::Result<MessagesResponse, WireFailure> {
        if !self.saw_stop {
            return Err(WireFailure::TruncatedStream { events: self.events });
        }
        Ok(MessagesResponse {
            id: self.id,
            model: self.model,
            // A stream that stopped without a `message_delta` is odd but not
            // broken; `end_turn` is the conservative reading, and the content
            // is all present.
            stop_reason: self.stop_reason.unwrap_or(StopReason::EndTurn),
            content: self.blocks,
            usage: self.usage,
        })
    }
}

/// One streamed response being read: a decoder and an assembler, and the
/// usage a failure part-way through still owes.
///
/// The loop that reads a socket is the one piece of a provider call no test
/// can reach without a server, so everything it decides lives here instead and
/// the loop is left with nothing to get wrong but `await`. Every way a stream
/// can fail comes out as a [`CallFailure`] carrying what had been billed by
/// then.
#[derive(Debug, Default)]
pub(crate) struct StreamReader {
    decoder: SseDecoder,
    assembler: Assembler,
}

impl StreamReader {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Fold in one chunk. `Ok(true)` once `message_stop` has arrived, which is
    /// where a caller stops reading.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> std::result::Result<bool, CallFailure> {
        let events = self.decoder.feed(bytes).map_err(|f| self.fail(f))?;
        for event in events {
            self.assembler.push(&event).map_err(|f| self.fail(f))?;
        }
        Ok(self.assembler.is_complete())
    }

    /// `failure`, with whatever the stream had been billed for so far.
    pub(crate) fn fail(&self, failure: WireFailure) -> CallFailure {
        CallFailure::new(failure, self.assembler.usage())
    }

    /// The response, or why there is not one — including a stream that simply
    /// ended before `message_stop`.
    pub(crate) fn finish(self) -> std::result::Result<MessagesResponse, CallFailure> {
        let billed = self.assembler.usage();
        self.assembler.finish().map_err(|failure| CallFailure::new(failure, billed))
    }
}

fn index_of(v: &Value) -> usize {
    // An index that does not fit a `usize` saturates, so the bound in
    // `content_block_start` refuses it rather than this reading it as block 0.
    v.get("index").and_then(Value::as_u64).map_or(0, |i| usize::try_from(i).unwrap_or(usize::MAX))
}

fn push_str_field(into: &mut String, delta: &Value, field: &str) {
    if let Some(s) = delta.get(field).and_then(Value::as_str) {
        into.push_str(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A transcript of the stream a bash tool call produces, including a
    /// thinking block with a signature and a keep-alive ping.
    const TRANSCRIPT: &str = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"id":"msg_01","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":12,"output_tokens":1,"cache_read_input_tokens":4000,"cache_creation_input_tokens":0}}}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"check the build"}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIGN"}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":0}"#,
        "\n\n",
        ": keep-alive\n\n",
        "event: ping\n",
        r#"data: {"type":"ping"}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Running the tests."}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":1}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_9","name":"bash","input":{}}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"command\": \"car"}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"go test\"}"}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":2}"#,
        "\n\n",
        "event: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":97}}"#,
        "\n\n",
        "event: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n",
    );

    /// Replay `text` through a decoder and assembler in `chunk`-byte pieces.
    fn replay(text: &str, chunk: usize) -> std::result::Result<MessagesResponse, WireFailure> {
        let mut dec = SseDecoder::new();
        let mut asm = Assembler::new();
        for piece in text.as_bytes().chunks(chunk) {
            for event in dec.feed(piece)? {
                asm.push(&event)?;
            }
        }
        asm.finish()
    }

    /// Chunk boundaries are arbitrary in production, so every assertion here
    /// has to hold at every boundary.
    #[test]
    fn the_conclusions_are_the_same_whatever_the_read_boundaries() {
        let reference = replay(TRANSCRIPT, TRANSCRIPT.len()).expect("whole-buffer replay");
        for chunk in [1, 2, 3, 7, 13, 64, 500, 4096] {
            let r = replay(TRANSCRIPT, chunk).unwrap_or_else(|e| panic!("chunk {chunk}: {e:?}"));
            assert_eq!(r, reference, "chunk size {chunk} changed the outcome");
        }
    }

    #[test]
    fn a_streamed_tool_call_reassembles_into_the_input_the_model_sent() {
        let r = replay(TRANSCRIPT, 5).expect("replay");
        assert_eq!(r.stop_reason, StopReason::ToolUse);
        assert_eq!(r.model, "claude-opus-5-5");
        assert_eq!(r.id, "msg_01");
        let tool = &r.content[2];
        assert_eq!(tool["name"], "bash");
        assert_eq!(tool["id"], "toolu_9");
        assert_eq!(tool["input"]["command"], "cargo test");
    }

    /// The signature is what binds a thinking block to this conversation, so
    /// losing it across the stream would make the *next* request a 400.
    #[test]
    fn a_thinking_blocks_signature_survives_reassembly() {
        let r = replay(TRANSCRIPT, 3).expect("replay");
        assert_eq!(r.content[0]["type"], "thinking");
        assert_eq!(r.content[0]["thinking"], "check the build");
        assert_eq!(r.content[0]["signature"], "SIGN");
    }

    #[test]
    fn usage_comes_from_message_start_and_message_delta_together() {
        let r = replay(TRANSCRIPT, 17).expect("replay");
        assert_eq!(r.usage.input_tokens, 12);
        assert_eq!(r.usage.cache_read_input_tokens, 4_000);
        assert_eq!(r.usage.output_tokens, 97, "the final count, not the one at message_start");
        assert_eq!(r.usage.prompt_tokens(), 4_012);
    }

    #[test]
    fn pings_and_comments_produce_no_events() {
        let mut dec = SseDecoder::new();
        assert!(dec.feed(b": heartbeat\n\n").expect("small").is_empty());
        assert!(dec.feed(b"\n\n\n").expect("small").is_empty());
        let events = dec.feed(b"event: ping\ndata: {\"type\":\"ping\"}\n\n").expect("small");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].name, "ping");
        assert!(dec.is_idle());
    }

    #[test]
    fn crlf_line_endings_decode_the_same_as_bare_newlines() {
        let mut dec = SseDecoder::new();
        let events = dec
            .feed(b"event: message_stop\r\ndata: {\"type\":\"message_stop\"}\r\n\r\n")
            .expect("small");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, r#"{"type":"message_stop"}"#);
    }

    #[test]
    fn a_data_field_split_over_several_lines_is_rejoined() {
        let mut dec = SseDecoder::new();
        let events = dec.feed(b"event: x\ndata: {\"a\":\ndata: 1}\n\n").expect("small");
        assert_eq!(events[0].data, "{\"a\":\n1}");
    }

    /// The failure mode a plain socket read cannot see.
    #[test]
    fn a_stream_that_ends_before_message_stop_is_a_truncated_stream() {
        let cut = TRANSCRIPT.split("event: message_stop").next().unwrap();
        let e = replay(cut, 64).expect_err("a turn with no message_stop is not a turn");
        let WireFailure::TruncatedStream { events } = e else {
            panic!("expected TruncatedStream, got {e:?}");
        };
        assert!(events > 5, "the count says how far it got: {events}");
    }

    #[test]
    fn an_error_event_inside_a_200_stream_is_classified_like_a_status() {
        let s = concat!(
            "event: error\n",
            r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            "\n\n",
        );
        let e = replay(s, 11).expect_err("an error event must not be ignored");
        let WireFailure::Status { code, kind, .. } = e else { panic!("{e:?}") };
        assert_eq!(code, 529, "overloaded must land on the retryable rail");
        assert_eq!(kind.as_deref(), Some("overloaded_error"));
    }

    #[test]
    fn a_refusal_carries_its_category_out_of_the_stop_details() {
        let s = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"id":"m","model":"claude-opus-5-5","usage":{"input_tokens":1}}}"#,
            "\n\n",
            "event: message_delta\n",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber","explanation":"declined"}},"usage":{"output_tokens":3}}"#,
            "\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
        );
        let r = replay(s, 23).expect("a refusal is a complete response");
        assert_eq!(
            r.stop_reason,
            StopReason::Refusal {
                category: Some("cyber".into()),
                explanation: Some("declined".into())
            }
        );
    }

    #[test]
    fn unparseable_tool_input_is_a_malformed_tool_use_naming_the_tool() {
        let s = concat!(
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"bash","input":{}}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\": \"oops"}}"#,
            "\n\n",
            "event: content_block_stop\n",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "\n\n",
        );
        let e = replay(s, 31).expect_err("truncated JSON must not be accepted");
        let WireFailure::MalformedToolUse { tool, .. } = e else { panic!("{e:?}") };
        assert_eq!(tool, "bash");
    }

    /// A block type from a future API version must reach the replayed
    /// transcript untouched, because dropping it invalidates everything after.
    #[test]
    fn a_block_type_this_build_does_not_know_is_passed_through_unchanged() {
        let s = concat!(
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"something_new","payload":{"k":1},"signature":"S"}}"#,
            "\n\n",
            "event: content_block_stop\n",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
        );
        let r = replay(s, 9).expect("an unknown block is not an error");
        assert_eq!(r.content[0]["type"], "something_new");
        assert_eq!(r.content[0]["payload"]["k"], 1);
        assert_eq!(r.content[0]["signature"], "S");
    }

    #[test]
    fn a_delta_for_a_block_that_never_started_is_ignored_rather_than_fatal() {
        let s = concat!(
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":4,"delta":{"type":"text_delta","text":"x"}}"#,
            "\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
        );
        let r = replay(s, 100).expect("a stray delta must not lose the turn");
        assert!(r.content.is_empty());
    }

    /// The two code paths must agree, or a fixture recorded one way would test
    /// the other way's bugs.
    #[test]
    fn a_recorded_json_body_and_its_stream_assemble_to_the_same_response() {
        let streamed = replay(TRANSCRIPT, 64).expect("replay");
        let body = json!({
            "id": "msg_01",
            "model": "claude-opus-5-5",
            "stop_reason": "tool_use",
            "content": streamed.content.clone(),
            "usage": {
                "input_tokens": 12,
                "output_tokens": 97,
                "cache_read_input_tokens": 4000,
                "cache_creation_input_tokens": 0
            }
        });
        let parsed = MessagesResponse::from_json(&body).expect("parse");
        assert_eq!(parsed, streamed);
    }

    #[test]
    fn a_response_body_with_no_content_array_is_rejected_rather_than_read_as_empty() {
        let e = MessagesResponse::from_json(&json!({ "model": "claude-opus-5-5" }))
            .expect_err("no content is not an empty turn");
        assert!(format!("{e:?}").contains("content"), "{e:?}");
    }

    /// A server that never closes a frame must not grow the process without
    /// bound: past the cap the decoder fails rather than allocating.
    #[test]
    fn a_frame_that_never_ends_is_an_error_at_the_cap_not_an_allocation() {
        let mut dec = SseDecoder::new();
        let line = vec![b'x'; 1024 * 1024];
        let mut failed = None;
        for _ in 0..=(MAX_FRAME_BYTES / line.len()) {
            if let Err(e) = dec.feed(&line) {
                failed = Some(e);
                break;
            }
        }
        let e = failed.expect("the cap was reached");
        assert!(e.describe().contains("16 MiB"), "{}", e.describe());

        // The same for a frame of many short `data` lines and no blank line.
        let mut dec = SseDecoder::new();
        let mut line = b"data: ".to_vec();
        line.extend(std::iter::repeat_n(b'y', 64 * 1024));
        line.push(b'\n');
        let mut failed = false;
        for _ in 0..=(MAX_FRAME_BYTES / (64 * 1024)) + 1 {
            if dec.feed(&line).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "accumulated data lines count toward the cap");
    }

    /// Blocks are stored densely by a server-chosen index, so a huge index is
    /// refused rather than allocated.
    #[test]
    fn a_block_index_past_the_cap_is_refused() {
        let mut asm = Assembler::new();
        let event = SseEvent {
            name: "content_block_start".into(),
            data: r#"{"type":"content_block_start","index":4000000000,"content_block":{"type":"text","text":""}}"#.into(),
        };
        let e = asm.push(&event).expect_err("refused");
        assert!(e.describe().contains("index"), "{}", e.describe());
        assert!(asm.blocks.is_empty(), "nothing was allocated");
    }

    /// A stream that dies after `message_start` reports what it was billed.
    #[test]
    fn a_stream_cut_after_message_start_fails_with_its_billed_usage() {
        let cut = TRANSCRIPT.split("event: content_block_delta").next().expect("a prefix");
        let mut reader = StreamReader::new();
        assert!(!reader.feed(cut.as_bytes()).expect("well-formed so far"));
        let f = reader.finish().expect_err("no message_stop");
        assert!(matches!(*f.failure, WireFailure::TruncatedStream { .. }), "{:?}", f.failure);
        assert_eq!(f.billed.input_tokens, 12);
        assert_eq!(f.billed.cache_read_input_tokens, 4_000);
    }
}
