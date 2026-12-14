// ===========================================================================
// Stream handler — processes LLM stream events into messages and tool calls.
//
// LEARNING OVERVIEW
//
// What this file does:
//   Consumes a `Stream<StreamEvent>` from the LLM client and produces two
//   things: (1) an assembled `Message` containing all the assistant's
//   content blocks, and (2) a list of `ToolCall` structs ready for execution.
//   Along the way, it dispatches display events to the `Output` trait so
//   the user sees the streaming response in real time.
//
// Why a separate handler instead of inline in the agent loop?
//   The agent loop is about orchestration: decide when to call the LLM,
//   when to execute tools, when to stop.  The stream handler is about
//   protocol: consume events, build content blocks, track state.  Separating
//   them keeps both small and testable.
//
// Data flow:
//
//   LLM client → Stream<Result<StreamEvent>>
//     │
//     ▼
//   process_stream()
//     │
//     ├── TextDelta("Hi")     → output.text_delta("Hi")
//     │                         → accumulate into current_text
//     ├── ToolUseStart{...}   → flush text as ContentBlock::Text
//     │                         → keep UI quiet until the call is executable
//     ├── ToolUseInputDelta   → (display only, accumulation in LLM client)
//     ├── ToolUseComplete{..} → ContentBlock::ToolUse + ToolCall
//     │                         → output.tool_use_start(...)
//     │                         → output.tool_use_complete()
//     ├── MessageComplete{..} → flush remaining text
//     └── Error(e)            → execute completed tool calls, otherwise return Err(e)
//     │
//     ▼
//   Returns: (Message::assistant(blocks), Vec<ToolCall>)
// ===========================================================================

use std::pin::Pin;

use tokio_stream::Stream;
use tokio_stream::StreamExt;

use crate::controller::Output;
use crate::llm::stream::{StopReason, StreamEvent};
use dyson_core::error::Result;
use dyson_core::message::{ContentBlock, Message};

pub use dyson_harness::ToolCall;

// ---------------------------------------------------------------------------
// ToolCall — a fully-formed tool call ready for execution.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// process_stream — the main entry point.
// ---------------------------------------------------------------------------

/// Consume a stream of LLM events, render them to output, and return the
/// assembled message and tool calls.
///
/// ## Parameters
///
/// - `stream`: The event stream from [`LlmClient::stream()`].
/// - `output`: Where to render events as they arrive.
///
/// ## Returns
///
/// A tuple of:
/// - `Message`: The assistant's message with all content blocks (text + tool_use).
/// - `Vec<ToolCall>`: Tool calls that need to be executed (empty if the LLM
///   just sent text and no tool calls).
/// - `usize`: Output token count (API-reported if available, otherwise estimated).
/// - `StopReason`: Why the LLM stopped generating (end_turn, tool_use, or
///   max_tokens).  The agent loop uses this to detect truncated responses
///   and inject continuation prompts.
///
/// ## Error handling
///
/// If the stream emits an `Error` event or an `Err` item before any complete
/// tool call is available, this function returns that error so the agent can
/// retry.  If at least one tool call is already complete, it returns those
/// executable calls with `StopReason::ToolUse` instead of losing them.
pub async fn process_stream(
    stream: Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>,
    output: &mut dyn Output,
) -> Result<(Message, Vec<ToolCall>, usize, StopReason)> {
    let mut assembly = StreamAssembly::new();

    tokio::pin!(stream);

    while let Some(event_result) = stream.next().await {
        let event = match event_result {
            Ok(event) => event,
            Err(e) => {
                return assembly.finish_on_stream_error(
                    e,
                    "stream failed after complete tool call; executing completed tool calls",
                    output,
                );
            }
        };

        match event {
            StreamEvent::ThinkingDelta(text) => {
                tracing::debug!(thinking = text, "model thinking");
                assembly.append_thinking(&text, output)?;
            }
            StreamEvent::TextDelta(text) => assembly.handle_text_delta(&text, output)?,
            StreamEvent::ToolUseStart { ref id, ref name } => {
                assembly.handle_tool_use_start(id, name, output)?;
            }
            StreamEvent::ToolUseInputDelta(_) => {}
            StreamEvent::ToolUseComplete { id, name, input } => {
                assembly.handle_tool_use_complete(id, name, input, output)?;
            }
            StreamEvent::MessageComplete {
                stop_reason,
                output_tokens,
            } => {
                assembly.handle_message_complete(stop_reason, output_tokens, output)?;
            }
            StreamEvent::Error(e) => {
                return assembly.finish_on_stream_error(
                    e,
                    "stream error after complete tool call; executing completed tool calls",
                    output,
                );
            }
        }
    }

    assembly.finish_after_eof(output)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct StreamAssembly {
    content_blocks: Vec<ContentBlock>,
    current_text: String,
    current_thinking: String,
    think_tag_parser: ThinkTagParser,
    tool_calls: Vec<ToolCall>,
    stream_start: std::time::Instant,
    first_token_time: Option<std::time::Instant>,
    token_count: usize,
    api_output_tokens: Option<usize>,
    typing_cleared: bool,
    final_stop_reason: StopReason,
    saw_message_complete: bool,
}

impl StreamAssembly {
    fn new() -> Self {
        Self {
            content_blocks: Vec::with_capacity(4),
            current_text: String::new(),
            current_thinking: String::new(),
            think_tag_parser: ThinkTagParser::new(),
            tool_calls: Vec::with_capacity(4),
            stream_start: std::time::Instant::now(),
            first_token_time: None,
            token_count: 0,
            api_output_tokens: None,
            typing_cleared: false,
            final_stop_reason: StopReason::EndTurn,
            saw_message_complete: false,
        }
    }

    fn clear_typing(&mut self, output: &mut dyn Output) -> Result<()> {
        if !self.typing_cleared {
            output.typing_indicator(false)?;
            self.typing_cleared = true;
        }
        Ok(())
    }

    fn append_thinking(&mut self, text: &str, output: &mut dyn Output) -> Result<()> {
        self.clear_typing(output)?;
        // Stream reasoning to the controller as it arrives —
        // the HTTP right-rail shows it live in a dedicated
        // panel; terminal/telegram controllers drop it via the
        // default no-op impl.  The one-time `I'm thinking …`
        // text spam is gone now that controllers have a real
        // channel for reasoning.
        output.thinking_delta(text)?;
        self.current_thinking.push_str(text);
        Ok(())
    }

    fn handle_text_delta(&mut self, text: &str, output: &mut dyn Output) -> Result<()> {
        // Run through the <think> tag parser — some OpenAI-compat
        // servers embed reasoning in <think>…</think> tags in the
        // content field rather than using a separate field.
        let segments = self.think_tag_parser.feed(text);
        for (is_thinking, segment) in segments {
            if is_thinking {
                tracing::debug!(thinking = segment, "model thinking (think tag)");
                // Same live-stream path as native ThinkingDelta
                // above; supports OpenAI-compat models that
                // embed reasoning in <think>…</think> tags.
                self.append_thinking(&segment, output)?;
            } else {
                self.append_text_segment(&segment, output)?;
            }
        }
        Ok(())
    }

    fn append_text_segment(&mut self, segment: &str, output: &mut dyn Output) -> Result<()> {
        // Flush any accumulated thinking before text starts.
        self.flush_thinking();
        if self.first_token_time.is_none() {
            let now = std::time::Instant::now();
            self.first_token_time = Some(now);
            let ttft_ms = now.duration_since(self.stream_start).as_millis();
            tracing::info!(ttft_ms = ttft_ms, "first token received");
        }
        self.clear_typing(output)?;
        self.token_count += dyson_core::message::estimate_text_tokens(segment);
        output.text_delta(segment)?;
        self.current_text.push_str(segment);
        Ok(())
    }

    fn handle_tool_use_start(
        &mut self,
        id: &str,
        name: &str,
        output: &mut dyn Output,
    ) -> Result<()> {
        self.clear_typing(output)?;
        self.flush_thinking();
        self.flush_text();
        tracing::info!(tool = name, id = id, "tool call started");
        // A provider can drop the stream while it is still
        // generating tool input JSON.  Don't surface a running tool
        // card until the tool call is complete enough to execute;
        // otherwise the UI can show a tool as "started" even though
        // Dyson has no valid input to run.
        Ok(())
    }

    fn handle_tool_use_complete(
        &mut self,
        id: String,
        name: String,
        input: serde_json::Value,
        output: &mut dyn Output,
    ) -> Result<()> {
        if tracing::enabled!(tracing::Level::INFO) {
            let input_str = input.to_string();
            let input_preview = super::result_formatter::preview(&input_str, 500);
            tracing::info!(
                tool = name,
                id = id,
                input = input_preview,
                "tool call complete (from stream)"
            );
        }
        // Store in content_blocks (for the Message) and tool_calls
        // (for execution).  Clone into content_blocks, move into
        // tool_calls to avoid a second deep-copy of the input Value.
        self.content_blocks.push(ContentBlock::ToolUse {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
        });
        self.tool_calls.push(ToolCall { id, name, input });
        if let Some(ToolCall { id, name, .. }) = self.tool_calls.last() {
            output.tool_use_start(id, name)?;
        }
        output.tool_use_complete()
    }

    fn handle_message_complete(
        &mut self,
        stop_reason: StopReason,
        output_tokens: Option<usize>,
        output: &mut dyn Output,
    ) -> Result<()> {
        self.saw_message_complete = true;
        self.final_stop_reason = stop_reason;
        self.api_output_tokens = output_tokens;
        let elapsed = self.stream_start.elapsed();
        let elapsed_ms = elapsed.as_millis();
        // Prefer the API-reported token count; fall back to the
        // rough whitespace estimate.
        let final_tokens = output_tokens.unwrap_or(self.token_count);
        let tok_per_sec = if elapsed.as_secs_f64() > 0.0 {
            final_tokens as f64 / elapsed.as_secs_f64()
        } else {
            0.0
        };
        let ttft_ms = self
            .first_token_time
            .map(|t| t.duration_since(self.stream_start).as_millis())
            .unwrap_or(0);
        tracing::info!(
            duration_ms = elapsed_ms,
            ttft_ms = ttft_ms,
            tokens = final_tokens,
            tok_per_sec = format!("{tok_per_sec:.1}"),
            tool_calls = self.tool_calls.len(),
            "stream complete"
        );
        self.flush_pending_think_tags(output)?;
        self.flush_thinking();
        self.flush_text();
        Ok(())
    }

    fn finish_on_stream_error(
        self,
        error: dyson_core::error::DysonError,
        message: &str,
        output: &mut dyn Output,
    ) -> Result<(Message, Vec<ToolCall>, usize, StopReason)> {
        if !self.tool_calls.is_empty() {
            tracing::warn!(
                error = %error,
                tool_calls = self.tool_calls.len(),
                "{message}"
            );
            return self.finish(output, StopReason::ToolUse);
        }
        Err(error)
    }

    fn finish_after_eof(
        mut self,
        output: &mut dyn Output,
    ) -> Result<(Message, Vec<ToolCall>, usize, StopReason)> {
        if !self.saw_message_complete && self.tool_calls.is_empty() {
            return Err(dyson_core::error::DysonError::Llm(
                "LLM stream ended without a terminal MessageComplete event".to_string(),
            ));
        }
        if !self.saw_message_complete {
            tracing::warn!(
                tool_calls = self.tool_calls.len(),
                "LLM stream ended without terminal event after complete tool calls"
            );
            self.final_stop_reason = StopReason::ToolUse;
        }
        let stop_reason = self.final_stop_reason;
        self.finish(output, stop_reason)
    }

    /// If there's accumulated text, push it as a ContentBlock and clear the buffer.
    fn flush_text(&mut self) {
        if !self.current_text.is_empty() {
            self.content_blocks.push(ContentBlock::Text {
                text: std::mem::take(&mut self.current_text),
            });
        }
    }

    /// If there's accumulated thinking, push it as a Thinking ContentBlock and clear the buffer.
    fn flush_thinking(&mut self) {
        if !self.current_thinking.is_empty() {
            self.content_blocks.push(ContentBlock::Thinking {
                thinking: std::mem::take(&mut self.current_thinking),
            });
        }
    }

    fn flush_pending_think_tags(&mut self, output: &mut dyn Output) -> Result<()> {
        for (is_thinking, segment) in self.think_tag_parser.flush() {
            if is_thinking {
                self.current_thinking.push_str(&segment);
            } else {
                output.text_delta(&segment)?;
                self.current_text.push_str(&segment);
            }
        }
        Ok(())
    }

    fn finish(
        mut self,
        output: &mut dyn Output,
        stop_reason: StopReason,
    ) -> Result<(Message, Vec<ToolCall>, usize, StopReason)> {
        self.flush_pending_think_tags(output)?;
        self.flush_thinking();
        self.flush_text();
        let message = Message::assistant(self.content_blocks);
        let final_token_count = self.api_output_tokens.unwrap_or(self.token_count);
        Ok((message, self.tool_calls, final_token_count, stop_reason))
    }
}

// ---------------------------------------------------------------------------
// ThinkTagParser — extracts <think>…</think> from streamed text deltas.
// ---------------------------------------------------------------------------

/// Some OpenAI-compatible inference servers (vLLM, llama.cpp, Ollama, etc.)
/// wrap model reasoning in `<think>…</think>` tags at the start of the
/// response.  This parser detects those tags in a streaming context where
/// the tag boundaries can be split across arbitrary delta chunks.
///
/// Usage: feed every `TextDelta` through [`feed()`].  It returns a list of
/// `(is_thinking, text)` segments.
/// Maximum pending buffer size before forcing a flush.  Protects against
/// unbounded memory growth when a model sends a giant chunk inside an
/// unclosed `<think>` tag.  In steady state the buffer holds at most
/// `CLOSE.len() - 1` bytes between calls (we emit everything except the
/// possible partial `</think>` suffix), so this cap only matters for
/// single oversized deltas.  8 KB is more than enough headroom while
/// keeping per-stream worst case small when many streams run concurrently.
const MAX_PENDING: usize = 8 * 1024; // 8 KB

struct ThinkTagParser {
    state: ThinkTagState,
    /// Bytes buffered while we're waiting to see if a partial match
    /// completes (e.g. we've seen `<thi` and need more bytes).
    pending: String,
}

#[derive(Debug, PartialEq)]
enum ThinkTagState {
    /// Haven't decided yet — looking for `<think>` at the very start.
    Start,
    /// Inside `<think>…</think>`, accumulating thinking text.
    /// Watching for `</think>`.
    InsideThink,
    /// Past the think block (or there was none).  Pass text through.
    PassThrough,
}

impl ThinkTagParser {
    const fn new() -> Self {
        Self {
            state: ThinkTagState::Start,
            pending: String::new(),
        }
    }

    /// Feed a text delta chunk.  Returns segments of `(is_thinking, text)`.
    fn feed(&mut self, text: &str) -> Vec<(bool, String)> {
        let mut out = Vec::new();
        match self.state {
            ThinkTagState::Start => {
                self.pending.push_str(text);
                const OPEN: &str = "<think>";
                if self.pending.len() >= OPEN.len() {
                    if self.pending.starts_with(OPEN) {
                        // Confirmed opening tag — switch to inside.
                        self.state = ThinkTagState::InsideThink;
                        let rest = self.pending[OPEN.len()..].to_string();
                        self.pending.clear();
                        if !rest.is_empty() {
                            out.extend(self.feed(&rest));
                        }
                    } else {
                        // Not a think tag — flush everything as text.
                        self.state = ThinkTagState::PassThrough;
                        let flushed = std::mem::take(&mut self.pending);
                        out.push((false, flushed));
                    }
                }
                // else: still accumulating, might be a prefix of "<think>"
                // (e.g. "<thi"), keep waiting.
            }

            ThinkTagState::InsideThink => {
                self.pending.push_str(text);

                // Guard against unbounded growth from an unclosed <think> tag.
                if self.pending.len() > MAX_PENDING {
                    tracing::warn!(
                        buffered = self.pending.len(),
                        "think tag buffer exceeded {MAX_PENDING} bytes, flushing as thinking text"
                    );
                    let flushed = std::mem::take(&mut self.pending);
                    self.state = ThinkTagState::PassThrough;
                    out.push((true, flushed));
                    return out;
                }

                const CLOSE: &str = "</think>";
                if let Some(pos) = self.pending.find(CLOSE) {
                    // Found closing tag.
                    let thinking = self.pending[..pos].to_string();
                    let after = self.pending[pos + CLOSE.len()..].to_string();
                    self.pending.clear();
                    self.state = ThinkTagState::PassThrough;
                    if !thinking.is_empty() {
                        out.push((true, thinking));
                    }
                    if !after.is_empty() {
                        out.push((false, after));
                    }
                } else {
                    // No closing tag yet.  Emit everything except the last
                    // few bytes which could be a partial "</think>" match.
                    // Round down to a char boundary: slicing mid-codepoint
                    // panics on multi-byte text.
                    let safe = self
                        .pending
                        .floor_char_boundary(self.pending.len().saturating_sub(CLOSE.len() - 1));
                    if safe > 0 {
                        let emit = self.pending[..safe].to_string();
                        self.pending = self.pending[safe..].to_string();
                        out.push((true, emit));
                    }
                }
            }

            ThinkTagState::PassThrough => {
                out.push((false, text.to_string()));
            }
        }
        out
    }

    /// Flush any remaining buffered content at end of stream.
    fn flush(&mut self) -> Vec<(bool, String)> {
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            let text = std::mem::take(&mut self.pending);
            match self.state {
                ThinkTagState::Start => {
                    // Never matched <think> — emit as regular text.
                    out.push((false, text));
                }
                ThinkTagState::InsideThink => {
                    // Unclosed <think> — still save as thinking.
                    out.push((true, text));
                }
                ThinkTagState::PassThrough => {
                    out.push((false, text));
                }
            }
        }
        self.state = ThinkTagState::PassThrough;
        out
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::recording::RecordingOutput;
    use crate::llm::stream::StopReason;
    use dyson_core::error::DysonError;

    // -----------------------------------------------------------------------
    // Helper: create a stream from a vec of events.
    // -----------------------------------------------------------------------

    fn events_to_stream(
        events: Vec<StreamEvent>,
    ) -> Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>> {
        Box::pin(tokio_stream::iter(events.into_iter().map(Ok)))
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn text_only_response() {
        let stream = events_to_stream(vec![
            StreamEvent::TextDelta("Hello".into()),
            StreamEvent::TextDelta(" world".into()),
            StreamEvent::MessageComplete {
                stop_reason: StopReason::EndTurn,
                output_tokens: None,
            },
        ]);

        let mut output = RecordingOutput::new();
        let (message, tool_calls, _tokens, stop) =
            process_stream(stream, &mut output).await.unwrap();

        assert_eq!(output.text(), "Hello world");
        assert!(tool_calls.is_empty());
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(message.content.len(), 1);
        match &message.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "Hello world"),
            other => panic!("expected Text, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn text_plus_tool_call() {
        let stream = events_to_stream(vec![
            StreamEvent::TextDelta("Checking.".into()),
            StreamEvent::ToolUseStart {
                id: "call_1".into(),
                name: "bash".into(),
            },
            StreamEvent::ToolUseComplete {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            },
            StreamEvent::MessageComplete {
                stop_reason: StopReason::ToolUse,
                output_tokens: None,
            },
        ]);

        let mut output = RecordingOutput::new();
        let (message, tool_calls, _tokens, stop) =
            process_stream(stream, &mut output).await.unwrap();

        assert_eq!(output.text(), "Checking.");
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].name, "bash");
        assert_eq!(tool_calls[0].input["command"], "ls");
        assert_eq!(stop, StopReason::ToolUse);

        // Message should have text block + tool_use block.
        assert_eq!(message.content.len(), 2);
    }

    #[tokio::test]
    async fn error_event_stops_processing() {
        let stream = events_to_stream(vec![
            StreamEvent::TextDelta("start".into()),
            StreamEvent::Error(DysonError::Llm("overloaded".into())),
        ]);

        let mut output = RecordingOutput::new();
        let result = process_stream(stream, &mut output).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn error_after_complete_tool_call_preserves_tool_call() {
        let stream = events_to_stream(vec![
            StreamEvent::ToolUseStart {
                id: "call_1".into(),
                name: "write_file".into(),
            },
            StreamEvent::ToolUseComplete {
                id: "call_1".into(),
                name: "write_file".into(),
                input: serde_json::json!({
                    "file_path": "report.md",
                    "content": "ok\n",
                }),
            },
            StreamEvent::Error(DysonError::Llm("upstream reset".into())),
        ]);

        let mut output = RecordingOutput::new();
        let (message, tool_calls, _tokens, stop) =
            process_stream(stream, &mut output).await.unwrap();

        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].name, "write_file");
        assert_eq!(tool_calls[0].input["content"], "ok\n");
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(message.content.len(), 1);
    }

    #[tokio::test]
    async fn thinking_deltas_saved_to_history_but_hidden_from_output() {
        // Thinking tokens go to the thinking_delta side-channel (so the
        // HTTP right-rail shows them live) AND to the message content
        // blocks for history — but never to text_delta, which is the
        // user-visible transcript.
        let stream = events_to_stream(vec![
            StreamEvent::ThinkingDelta("Let me think...".into()),
            StreamEvent::ThinkingDelta("The answer is 42.".into()),
            StreamEvent::TextDelta("The answer is 42.".into()),
            StreamEvent::MessageComplete {
                stop_reason: StopReason::EndTurn,
                output_tokens: None,
            },
        ]);

        let mut output = RecordingOutput::new();
        let (message, tool_calls, _tokens, _stop) =
            process_stream(stream, &mut output).await.unwrap();

        // Transcript text is just the visible assistant text — no
        // "I'm thinking …" breadcrumb.
        assert_eq!(output.text(), "The answer is 42.");
        // Reasoning flows via thinking_delta.
        assert_eq!(output.thinking(), "Let me think...The answer is 42.");
        assert!(tool_calls.is_empty());
        // Message should have a Thinking block + a Text block.
        assert_eq!(message.content.len(), 2);
        match &message.content[0] {
            ContentBlock::Thinking { thinking } => {
                assert_eq!(thinking, "Let me think...The answer is 42.");
            }
            other => panic!("expected Thinking, got: {other:?}"),
        }
        match &message.content[1] {
            ContentBlock::Text { text } => assert_eq!(text, "The answer is 42."),
            other => panic!("expected Text, got: {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // ThinkTagParser unit tests
    // -----------------------------------------------------------------------

    #[test]
    fn think_tag_single_chunk() {
        let mut p = ThinkTagParser::new();
        let segs = p.feed("<think>reasoning here</think>visible text");
        let mut all = segs;
        all.extend(p.flush());
        assert_eq!(
            all,
            vec![
                (true, "reasoning here".to_string()),
                (false, "visible text".to_string()),
            ]
        );
    }

    #[test]
    fn think_tag_split_across_chunks() {
        let mut p = ThinkTagParser::new();
        let mut all = Vec::new();
        // Opening tag split across two chunks.
        all.extend(p.feed("<thi"));
        all.extend(p.feed("nk>deep thought</"));
        all.extend(p.feed("think>hello"));
        all.extend(p.flush());

        let thinking: String = all
            .iter()
            .filter(|(t, _)| *t)
            .map(|(_, s)| s.as_str())
            .collect();
        let text: String = all
            .iter()
            .filter(|(t, _)| !*t)
            .map(|(_, s)| s.as_str())
            .collect();
        assert_eq!(thinking, "deep thought");
        assert_eq!(text, "hello");
    }

    #[test]
    fn think_tag_multibyte_tail_does_not_panic() {
        // SLOP-01: the partial-close holdback slice must land on a char
        // boundary.
        let mut p = ThinkTagParser::new();
        let mut all = Vec::new();
        all.extend(p.feed("<think>"));
        all.extend(p.feed("日本語"));
        all.extend(p.feed("🎉 ok</think>done"));
        all.extend(p.flush());
        let thinking: String = all
            .iter()
            .filter(|(t, _)| *t)
            .map(|(_, s)| s.as_str())
            .collect();
        let text: String = all
            .iter()
            .filter(|(t, _)| !*t)
            .map(|(_, s)| s.as_str())
            .collect();
        assert_eq!(thinking, "日本語🎉 ok");
        assert_eq!(text, "done");
    }

    #[test]
    fn think_tag_no_tag_passes_through() {
        let mut p = ThinkTagParser::new();
        let mut all = Vec::new();
        all.extend(p.feed("Hello world"));
        all.extend(p.flush());
        assert_eq!(all, vec![(false, "Hello world".to_string())]);
    }

    #[test]
    fn think_tag_short_non_matching_prefix() {
        // Text that starts with "<" but is not "<think>".
        let mut p = ThinkTagParser::new();
        let mut all = Vec::new();
        all.extend(p.feed("<b>bold</b>"));
        all.extend(p.flush());
        assert_eq!(all, vec![(false, "<b>bold</b>".to_string())]);
    }

    #[test]
    fn think_tag_buffered_prefix_flushed_at_end() {
        // Only receive a partial prefix then stream ends.
        let mut p = ThinkTagParser::new();
        let mut all = Vec::new();
        all.extend(p.feed("<thi"));
        all.extend(p.flush());
        // Should emit as regular text since it never completed.
        assert_eq!(all, vec![(false, "<thi".to_string())]);
    }

    // -----------------------------------------------------------------------
    // process_stream with <think> tags (OpenAI-compat)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn think_tags_in_text_deltas_extracted_as_thinking() {
        // Simulates an OpenAI-compat server that sends <think>…</think>
        // in the content field.
        let stream = events_to_stream(vec![
            StreamEvent::TextDelta("<think>".into()),
            StreamEvent::TextDelta("Let me reason.".into()),
            StreamEvent::TextDelta("</think>".into()),
            StreamEvent::TextDelta("Final answer.".into()),
            StreamEvent::MessageComplete {
                stop_reason: StopReason::EndTurn,
                output_tokens: None,
            },
        ]);

        let mut output = RecordingOutput::new();
        let (message, _, _, _stop) = process_stream(stream, &mut output).await.unwrap();

        // Transcript is visible text only; reasoning side-channeled.
        assert_eq!(output.text(), "Final answer.");
        assert_eq!(output.thinking(), "Let me reason.");

        // Message should have Thinking + Text blocks.
        assert_eq!(message.content.len(), 2);
        match &message.content[0] {
            ContentBlock::Thinking { thinking } => {
                assert_eq!(thinking, "Let me reason.");
            }
            other => panic!("expected Thinking, got: {other:?}"),
        }
        match &message.content[1] {
            ContentBlock::Text { text } => assert_eq!(text, "Final answer."),
            other => panic!("expected Text, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn think_tags_all_in_one_chunk() {
        let stream = events_to_stream(vec![
            StreamEvent::TextDelta("<think>reasoning</think>answer".into()),
            StreamEvent::MessageComplete {
                stop_reason: StopReason::EndTurn,
                output_tokens: None,
            },
        ]);

        let mut output = RecordingOutput::new();
        let (message, _, _, _stop) = process_stream(stream, &mut output).await.unwrap();

        assert_eq!(output.text(), "answer");
        assert_eq!(output.thinking(), "reasoning");
        assert_eq!(message.content.len(), 2);
        match &message.content[0] {
            ContentBlock::Thinking { thinking } => assert_eq!(thinking, "reasoning"),
            other => panic!("expected Thinking, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_think_tags_passes_through() {
        // Regular text without think tags should work as before.
        let stream = events_to_stream(vec![
            StreamEvent::TextDelta("Just normal text.".into()),
            StreamEvent::MessageComplete {
                stop_reason: StopReason::EndTurn,
                output_tokens: None,
            },
        ]);

        let mut output = RecordingOutput::new();
        let (message, _, _, _stop) = process_stream(stream, &mut output).await.unwrap();

        assert_eq!(output.text(), "Just normal text.");
        assert_eq!(message.content.len(), 1);
        match &message.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "Just normal text."),
            other => panic!("expected Text, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn max_tokens_stop_reason_propagated() {
        // When the LLM hits the token limit, the stop reason should be
        // MaxTokens so the agent loop can inject a continuation prompt.
        let stream = events_to_stream(vec![
            StreamEvent::TextDelta("This response is trunca".into()),
            StreamEvent::MessageComplete {
                stop_reason: StopReason::MaxTokens,
                output_tokens: Some(8192),
            },
        ]);

        let mut output = RecordingOutput::new();
        let (_message, tool_calls, _tokens, stop_reason) =
            process_stream(stream, &mut output).await.unwrap();

        assert_eq!(output.text(), "This response is trunca");
        assert!(tool_calls.is_empty());
        assert_eq!(stop_reason, StopReason::MaxTokens);
    }

    #[tokio::test]
    async fn eof_without_terminal_event_is_not_success() {
        let stream = events_to_stream(vec![StreamEvent::TextDelta("partial".into())]);
        let mut output = RecordingOutput::new();
        let error = process_stream(stream, &mut output).await.unwrap_err();
        assert!(error.to_string().contains("without a terminal"));
    }
}
