//! OpenAI **Responses API** (`POST /v1/responses`) — the official API's path.
//!
//! Why it exists: reasoning models refuse function tools on
//! `/chat/completions` (measured 2026-12-04 on `gpt-6.2-astra`: "Function tools
//! with reasoning_effort are not supported … use /v1/responses"). A custom
//! `base_url` (OpenRouter, groq, local servers) keeps `/chat/completions`
//! exactly as before: those servers do not implement `/responses`.
//!
//! Everything below was learned from the LIVE API on 2026-12-04 (recorded
//! fixtures under `tests/fixtures/openai_responses/`):
//!
//! - **Stateless.** `store: false` + `include: ["reasoning.encrypted_content"]`.
//!   Nothing depends on a server-side stored response, so a resumed g3 session
//!   replays from `session.json` alone.
//! - **Reasoning must be replayed** as the API's own `reasoning` item (with its
//!   `encrypted_content`). Measured: a codeword chosen privately before a tool
//!   call was recalled ("spandrel", "quincunx") only when the item was
//!   replayed; without it the model answered NONE.
//! - ⚠️ **A reasoning item is bound to its exact prefix, and fails SILENTLY.**
//!   Replayed after a changed system prompt or a rewritten earlier turn, it is
//!   accepted (200) but ignored (NONE). So thinning/compaction degrade recall;
//!   they never 400. Keep the replay byte-stable.
//! - Within one response the order is `reasoning`, `message` (phase
//!   `commentary`), then `function_call`s; their outputs follow as
//!   `function_call_output` items. Replaying the text as a plain
//!   `{role: assistant, content}` message kept recall intact.
//! - `usage.input_tokens` is the WHOLE prompt; `cached_tokens` and
//!   `cache_write_tokens` are subsets of it (measured: 10,673 in, 10,670 written,
//!   then 10,670 read).
//! - The cap ends the stream with `response.incomplete`,
//!   `incomplete_details.reason = "max_output_tokens"`.
//! - Orphaned calls/outputs and interleaved call/output order are all accepted,
//!   so no stripping pass is needed (unlike Anthropic).

use anyhow::Result;
use futures_util::stream::StreamExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::{debug, error};

use crate::{
    streaming::{
        decode_utf8_streaming, make_text_chunk, make_tool_streaming_active,
        make_tool_streaming_hint,
    },
    CompletionChunk, Message, MessageRole, Tool, ToolCall, Usage,
};

/// `Message.thinking_blocks` entry type for an OpenAI reasoning item.
/// Wrapped (not the raw item) so other providers drop it on replay — the
/// Anthropic converter discards any block it cannot parse — and so the item's
/// position among the response's function calls survives the round trip.
pub(crate) const REASONING_BLOCK: &str = "openai_reasoning";

/// Official endpoint ⇒ Responses API. Anything else is an OpenAI-COMPATIBLE
/// server and keeps `/chat/completions`.
/// `reasoning.effort` values the API accepts, read from its own 400 on
/// 2026-12-04 ("Supported values are: 'none', 'minimal', 'low', 'medium',
/// 'high', 'xhigh', and 'max'"). gpt-6.2-astra accepts low..max only.
pub(crate) const VALID_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(crate) fn is_official_base_url(base_url: &str) -> bool {
    base_url.trim_end_matches('/') == "https://api.openai.com/v1"
}

pub(crate) fn build_body(
    model: &str,
    messages: &[Message],
    tools: Option<&[Tool]>,
    stream: bool,
    max_output_tokens: Option<u32>,
    effort: Option<&str>,
) -> Value {
    let mut body = json!({
        "model": model,
        "input": convert_input(messages),
        "stream": stream,
        "store": false,
        "include": ["reasoning.encrypted_content"],
    });
    if let Some(n) = max_output_tokens {
        body["max_output_tokens"] = json!(n);
    }
    if let Some(e) = effort {
        body["reasoning"] = json!({"effort": e});
    }
    if let Some(tools) = tools.filter(|t| !t.is_empty()) {
        body["tools"] = Value::Array(tools.iter().map(convert_tool).collect());
    }
    body
}

fn convert_tool(tool: &Tool) -> Value {
    json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.input_schema,
        // g3's schemas have optional properties; strict mode requires every
        // property to be required and additionalProperties:false.
        "strict": false,
    })
}

fn image_part(img: &crate::ImageContent) -> Value {
    json!({
        "type": "input_image",
        "image_url": format!("data:{};base64,{}", img.media_type, img.data),
    })
}

/// Reasoning items stored on a message, with the number of function calls
/// that preceded each in its response.
fn reasoning_from_blocks(blocks: &[Value]) -> Vec<(usize, Value)> {
    blocks
        .iter()
        .filter(|b| b["type"] == REASONING_BLOCK && b["item"]["type"] == "reasoning")
        .map(|b| (b["before_call"].as_u64().unwrap_or(0) as usize, b["item"].clone()))
        .collect()
}

/// g3 history → Responses `input` items.
///
/// - A tool call replays as a `function_call` item and its result as a
///   `function_call_output` — never as text (the Gemini adapter's first bug:
///   flattened calls made the model re-read the same files 3-4 times).
/// - A batch (`continues_batch`) folds back into what the model emitted:
///   reasoning, text, every call, THEN every output.
/// - Reasoning items go back verbatim, in their original position.
pub(crate) fn convert_input(messages: &[Message]) -> Vec<Value> {
    struct Batch {
        calls: usize,
        reasoning: Vec<(usize, Value)>,
        outputs: Vec<Value>,
    }
    fn emit_reasoning_before(out: &mut Vec<Value>, batch: &mut Batch) {
        let (now, later): (Vec<_>, Vec<_>) =
            std::mem::take(&mut batch.reasoning).into_iter().partition(|(pos, _)| *pos <= batch.calls);
        out.extend(now.into_iter().map(|(_, item)| item));
        batch.reasoning = later;
    }
    fn flush(out: &mut Vec<Value>, batch: &mut Option<Batch>) {
        if let Some(mut b) = batch.take() {
            // Reasoning after the last call (rare) still precedes the outputs.
            out.extend(std::mem::take(&mut b.reasoning).into_iter().map(|(_, item)| item));
            out.append(&mut b.outputs);
        }
    }

    let mut out = Vec::new();
    let mut batch: Option<Batch> = None;

    for msg in messages {
        match msg.role {
            MessageRole::Assistant if !msg.tool_calls.is_empty() => {
                let continuing = msg.continues_batch && batch.is_some();
                if !continuing {
                    flush(&mut out, &mut batch);
                    let mut b = Batch {
                        calls: 0,
                        reasoning: reasoning_from_blocks(&msg.thinking_blocks),
                        outputs: Vec::new(),
                    };
                    emit_reasoning_before(&mut out, &mut b);
                    // A continuing message's text is a repeat of the first's
                    // (the response's text rode on the first call): drop it.
                    if !msg.content.trim().is_empty() {
                        out.push(json!({"role": "assistant", "content": msg.content}));
                    }
                    batch = Some(b);
                }
                let b = batch.as_mut().expect("batch opened above");
                for tc in &msg.tool_calls {
                    emit_reasoning_before(&mut out, b);
                    out.push(json!({
                        "type": "function_call",
                        "call_id": tc.id,
                        "name": tc.name,
                        // A JSON STRING, as the API sent it.
                        "arguments": tc.input.to_string(),
                    }));
                    b.calls += 1;
                }
            }
            MessageRole::User if msg.tool_result_id.is_some() => {
                let call_id = msg.tool_result_id.clone().unwrap_or_default();
                let text = msg.content.strip_prefix("Tool result: ").unwrap_or(&msg.content);
                let output = if msg.images.is_empty() {
                    json!(text)
                } else {
                    let mut parts = vec![json!({"type": "input_text", "text": text})];
                    parts.extend(msg.images.iter().map(image_part));
                    Value::Array(parts)
                };
                let item = json!({"type": "function_call_output", "call_id": call_id, "output": output});
                match batch.as_mut() {
                    Some(b) => b.outputs.push(item),
                    None => out.push(item),
                }
            }
            MessageRole::System => {
                flush(&mut out, &mut batch);
                if !msg.content.is_empty() {
                    out.push(json!({"role": "system", "content": msg.content}));
                }
            }
            MessageRole::User => {
                flush(&mut out, &mut batch);
                let text = msg.text_for_model();
                if msg.images.is_empty() {
                    if !text.is_empty() {
                        out.push(json!({"role": "user", "content": text}));
                    }
                } else {
                    let mut parts = vec![json!({"type": "input_text", "text": text})];
                    parts.extend(msg.images.iter().map(image_part));
                    out.push(json!({"role": "user", "content": parts}));
                }
            }
            MessageRole::Assistant => {
                flush(&mut out, &mut batch);
                if !msg.content.trim().is_empty() {
                    out.push(json!({"role": "assistant", "content": msg.content}));
                }
            }
        }
    }
    flush(&mut out, &mut batch);
    out
}

/// Responses `usage` → g3 `Usage`, in g3's convention: `prompt_tokens` is the
/// cache-MISS remainder only (`token_usage.input_tokens` and context
/// calibration both add the cache fields back).
///
/// Reasoning tokens are billed as output and are INSIDE `output_tokens`, so
/// they land in `completion_tokens` (there is no separate field in `Usage`).
pub(crate) fn convert_usage(u: &Value) -> Usage {
    let n = |v: &Value| v.as_u64().unwrap_or(0) as u32;
    let input = n(&u["input_tokens"]);
    let cached = n(&u["input_tokens_details"]["cached_tokens"]);
    let written = n(&u["input_tokens_details"]["cache_write_tokens"]);
    Usage {
        prompt_tokens: input.saturating_sub(cached).saturating_sub(written),
        completion_tokens: n(&u["output_tokens"]),
        total_tokens: n(&u["total_tokens"]),
        cache_creation_tokens: written,
        cache_read_tokens: cached,
    }
}

/// g3's stop-reason vocabulary (core keys `max_tokens` off this string).
fn stop_reason(response: &Value, has_calls: bool) -> Option<String> {
    match response["status"].as_str()? {
        "completed" => Some(if has_calls { "tool_use" } else { "end_turn" }.to_string()),
        "incomplete" => Some(match response["incomplete_details"]["reason"].as_str() {
            Some("max_output_tokens") => "max_tokens".to_string(),
            Some(other) => other.to_string(),
            None => "incomplete".to_string(),
        }),
        other => Some(other.to_string()),
    }
}

fn args_of(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(arguments).unwrap_or(Value::Null)
}

/// The SSE state machine for one response. Fed one decoded `data:` payload at
/// a time; returns the chunks to send. Tool calls are HELD until the terminal
/// event and delivered as one batch (with their reasoning), like Anthropic's.
#[derive(Default)]
pub(crate) struct ResponsesStream {
    calls: Vec<ToolCall>,
    reasoning: Vec<Value>,
    pub(crate) done: bool,
}

impl ResponsesStream {
    pub(crate) fn on_event(&mut self, ev: &Value) -> Result<Vec<CompletionChunk>> {
        let kind = ev["type"].as_str().unwrap_or("");
        match kind {
            // The API's own echo of what it RECEIVED: the witness that the
            // configured effort (and no cap, unless configured) reached the wire.
            "response.created" => {
                let r = &ev["response"];
                debug!(
                    "OpenAI response.created: model={} reasoning.effort={} max_output_tokens={}",
                    r["model"], r["reasoning"]["effort"], r["max_output_tokens"]
                );
                Ok(vec![])
            }
            "response.output_text.delta" => {
                let delta = ev["delta"].as_str().unwrap_or("");
                Ok(if delta.is_empty() { vec![] } else { vec![make_text_chunk(delta.to_string())] })
            }
            "response.output_item.added" if ev["item"]["type"] == "function_call" => {
                let name = ev["item"]["name"].as_str().unwrap_or("").to_string();
                Ok(vec![make_tool_streaming_hint(name)])
            }
            "response.function_call_arguments.delta" => Ok(vec![make_tool_streaming_active()]),
            "response.output_item.done" => {
                let item = &ev["item"];
                match item["type"].as_str() {
                    Some("function_call") => self.calls.push(ToolCall {
                        id: item["call_id"].as_str().unwrap_or("").to_string(),
                        tool: item["name"].as_str().unwrap_or("").to_string(),
                        args: args_of(item["arguments"].as_str().unwrap_or("")),
                    }),
                    // The `done` copy: its encrypted_content differs from the
                    // `added` copy's and is the one the completed response holds.
                    Some("reasoning") => self.reasoning.push(json!({
                        "type": REASONING_BLOCK,
                        "before_call": self.calls.len(),
                        "item": item,
                    })),
                    _ => {}
                }
                Ok(vec![])
            }
            "response.completed" | "response.incomplete" => {
                self.done = true;
                let response = &ev["response"];
                let has_calls = !self.calls.is_empty();
                let mut chunks = Vec::new();
                if has_calls {
                    chunks.push(CompletionChunk {
                        content: String::new(),
                        finished: false,
                        tool_calls: Some(std::mem::take(&mut self.calls)),
                        usage: None,
                        stop_reason: None,
                        tool_call_streaming: None,
                        upstream_ping: false,
                        // Only a tool-call message stores reasoning in g3; on
                        // a text-only reply there is nowhere for it to live.
                        thinking_blocks: if self.reasoning.is_empty() {
                            None
                        } else {
                            Some(std::mem::take(&mut self.reasoning))
                        },
                    });
                }
                chunks.push(CompletionChunk {
                    content: String::new(),
                    finished: true,
                    tool_calls: None,
                    usage: response.get("usage").filter(|u| !u.is_null()).map(convert_usage),
                    stop_reason: stop_reason(response, has_calls),
                    tool_call_streaming: None,
                    upstream_ping: false,
                    thinking_blocks: None,
                });
                Ok(chunks)
            }
            "response.failed" => {
                self.done = true;
                let e = &ev["response"]["error"];
                anyhow::bail!(
                    "OpenAI response failed ({}): {}",
                    e["code"].as_str().unwrap_or("unknown"),
                    e["message"].as_str().unwrap_or("no message")
                )
            }
            "error" => {
                self.done = true;
                anyhow::bail!(
                    "OpenAI stream error ({}): {}",
                    ev["code"].as_str().unwrap_or("unknown"),
                    ev["message"].as_str().unwrap_or("no message")
                )
            }
            _ => Ok(vec![]),
        }
    }
}

/// Drive the SSE byte stream into `tx`. A stream that ends without a terminal
/// event is an ERROR (worded as a connection failure so core's mid-stream
/// retry treats it as transient) — never a silently "finished" empty reply.
pub(crate) async fn process_stream<S>(mut stream: S, tx: mpsc::Sender<Result<CompletionChunk>>)
where
    S: futures_util::Stream<Item = reqwest::Result<bytes::Bytes>> + Unpin,
{
    let mut bytes: Vec<u8> = Vec::new();
    let mut text = String::new();
    let mut state = ResponsesStream::default();

    while let Some(next) = stream.next().await {
        match next {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(e) => {
                error!("OpenAI responses stream error: {}", e);
                let _ = tx.send(Err(anyhow::anyhow!("Stream error: {}", e))).await;
                return;
            }
        }
        if let Some(s) = decode_utf8_streaming(&mut bytes) {
            text.push_str(&s);
        }
        while let Some(end) = text.find('\n') {
            let line: String = text.drain(..=end).collect();
            let Some(data) = line.trim_end().strip_prefix("data:") else { continue };
            let data = data.trim_start();
            let ev: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(e) => {
                    debug!("Unparseable responses event: {} — {}", e, data);
                    continue;
                }
            };
            match state.on_event(&ev) {
                Ok(chunks) => {
                    for c in chunks {
                        if tx.send(Ok(c)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
            if state.done {
                return;
            }
        }
    }
    let _ = tx
        .send(Err(anyhow::anyhow!(
            "Stream error: connection closed before response.completed"
        )))
        .await;
}

/// Text of a non-streamed response (`complete()`): every `output_text` part
/// of every assistant `message` item.
pub(crate) fn response_text(response: &Value) -> String {
    response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["type"] == "message")
        .flat_map(|o| o["content"].as_array().cloned().unwrap_or_default())
        .filter(|c| c["type"] == "output_text")
        .filter_map(|c| c["text"].as_str().map(String::from))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MessageToolCall;

    const PARALLEL: &str = include_str!("../tests/fixtures/openai_responses/reasoning_text_parallel_calls.sse");
    const SINGLE: &str = include_str!("../tests/fixtures/openai_responses/reasoning_single_call.sse");
    const TEXT: &str = include_str!("../tests/fixtures/openai_responses/text_only.sse");
    const CAP: &str = include_str!("../tests/fixtures/openai_responses/max_output_tokens.sse");

    /// Feed a recorded SSE through the REAL `process_stream`, split into small
    /// uneven byte chunks so line buffering and UTF-8 joins are exercised.
    async fn run(sse: &str, chunk: usize) -> Vec<Result<CompletionChunk>> {
        let parts: Vec<reqwest::Result<bytes::Bytes>> = sse
            .as_bytes()
            .chunks(chunk)
            .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
            .collect();
        let (tx, mut rx) = mpsc::channel(10_000);
        process_stream(futures_util::stream::iter(parts), tx).await;
        let mut out = Vec::new();
        while let Ok(c) = rx.try_recv() {
            out.push(c);
        }
        out
    }

    fn ok(chunks: Vec<Result<CompletionChunk>>) -> Vec<CompletionChunk> {
        chunks.into_iter().map(|c| c.expect("stream yielded an error")).collect()
    }

    fn text_of(chunks: &[CompletionChunk]) -> String {
        chunks.iter().map(|c| c.content.as_str()).collect()
    }

    #[tokio::test]
    async fn parallel_calls_arrive_as_one_batch_with_their_reasoning() {
        // 1 and 2 split every multi-byte char (the fixture's ’) across reads.
        for size in [1, 2, 7, 64, 100_000] {
            let chunks = ok(run(PARALLEL, size).await);
            let batches: Vec<_> = chunks.iter().filter_map(|c| c.tool_calls.clone()).collect();
            assert_eq!(batches.len(), 1, "calls must be held into ONE batch (chunk size {})", size);
            let calls = &batches[0];
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].tool, "read_file");
            // The id g3 must answer with is the CALL id, not the item id (fc_…).
            assert!(calls[0].id.starts_with("call_"), "{}", calls[0].id);
            assert_ne!(calls[0].id, calls[1].id);
            assert_eq!(calls[0].args, json!({"file_path": "/etc/hosts"}));
            assert_eq!(calls[1].args, json!({"file_path": "/etc/shells"}));

            let blocks: Vec<Value> = chunks.iter().filter_map(|c| c.thinking_blocks.clone()).flatten().collect();
            assert_eq!(blocks.len(), 1, "reasoning item not captured");
            assert_eq!(blocks[0]["type"], REASONING_BLOCK);
            assert_eq!(blocks[0]["before_call"], 0);
            // The DONE copy (ENC2), not the added copy (ENC1).
            assert_eq!(blocks[0]["item"]["encrypted_content"], "ENC2");

            assert_eq!(text_of(&chunks), "I’ll compare their line counts to see which file is longer.", "commentary text not streamed");
            let last = chunks.last().unwrap();
            assert!(last.finished);
            assert_eq!(last.stop_reason.as_deref(), Some("tool_use"));
        }
    }

    #[tokio::test]
    async fn usage_reports_cache_misses_only_as_prompt_tokens() {
        let chunks = ok(run(SINGLE, 33).await);
        let usage = chunks.last().unwrap().usage.clone().expect("no usage on the final chunk");
        // Fixture: input 111, cached 0, output 42 of which reasoning 20.
        assert_eq!(usage.prompt_tokens, 111);
        assert_eq!(usage.completion_tokens, 42, "reasoning tokens belong in completion_tokens");
        assert_eq!(usage.total_tokens, 153);

        let u = convert_usage(&json!({"input_tokens": 10673, "output_tokens": 5, "total_tokens": 10678,
            "input_tokens_details": {"cached_tokens": 7000, "cache_write_tokens": 3600}}));
        assert_eq!((u.prompt_tokens, u.cache_read_tokens, u.cache_creation_tokens), (73, 7000, 3600));
    }

    #[tokio::test]
    async fn a_text_reply_ends_the_turn_with_no_tool_calls() {
        let chunks = ok(run(TEXT, 50).await);
        assert_eq!(text_of(&chunks), "Ça va bien, merci ! Et vous ?");
        assert!(chunks.iter().all(|c| c.tool_calls.is_none()));
        let last = chunks.last().unwrap();
        assert!(last.finished);
        assert_eq!(last.stop_reason.as_deref(), Some("end_turn"));
    }

    #[tokio::test]
    async fn hitting_the_output_cap_says_max_tokens() {
        let chunks = ok(run(CAP, 50).await);
        let last = chunks.last().unwrap();
        assert!(last.finished, "response.incomplete must still finish the stream");
        assert_eq!(last.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(last.usage.as_ref().unwrap().completion_tokens, 40);
        assert!(!text_of(&chunks).is_empty());
    }

    #[tokio::test]
    async fn a_stream_cut_before_completion_is_a_retryable_error_not_a_reply() {
        let cut = &PARALLEL[..PARALLEL.find("event: response.completed").unwrap()];
        let chunks = run(cut, 64).await;
        let err = chunks.last().unwrap().as_ref().err().expect("a truncated stream must end in an error");
        assert!(err.to_string().to_lowercase().contains("connection"), "{}", err);
        assert!(!chunks.iter().any(|c| matches!(c, Ok(c) if c.finished)), "a cut stream must not look finished");
    }

    #[tokio::test]
    async fn a_failed_response_is_an_error() {
        // Synthetic (no live failure was observed): the documented event shape.
        let sse = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"boom\"}}}\n\n";
        let chunks = run(sse, 16).await;
        let err = chunks.last().unwrap().as_ref().err().expect("failed response must be an error");
        assert!(err.to_string().contains("boom"));
    }

    // ── replay ───────────────────────────────────────────────────────────

    fn assistant_call(id: &str, name: &str, input: Value, text: &str) -> Message {
        let mut m = Message::new(MessageRole::Assistant, text.to_string());
        m.tool_calls = vec![MessageToolCall { id: id.into(), name: name.into(), input }];
        m
    }

    fn tool_result(id: &str, text: &str) -> Message {
        let mut m = Message::new(MessageRole::User, format!("Tool result: {}", text));
        m.tool_result_id = Some(id.into());
        m
    }

    /// Build turn-1 history EXACTLY the way g3-core records a streamed batch
    /// (lib.rs: one assistant message per call, thinking_blocks on the first,
    /// `continues_batch` on the rest, each followed by its result), from the
    /// chunks the real parser produced.
    async fn history_from_fixture(sse: &str) -> Vec<Message> {
        let chunks = ok(run(sse, 64).await);
        let calls: Vec<ToolCall> = chunks.iter().filter_map(|c| c.tool_calls.clone()).flatten().collect();
        let mut blocks: Vec<Value> = chunks.iter().filter_map(|c| c.thinking_blocks.clone()).flatten().collect();
        let text = text_of(&chunks);
        let mut h = vec![
            Message::new(MessageRole::System, "sys".into()),
            Message::new(MessageRole::User, "read both".into()),
        ];
        for (i, tc) in calls.iter().enumerate() {
            let mut a = assistant_call(&tc.id, &tc.tool, tc.args.clone(), &text);
            a.thinking_blocks = std::mem::take(&mut blocks);
            a.continues_batch = i > 0;
            h.push(a);
            h.push(tool_result(&tc.id, &format!("contents {}", i)));
        }
        h
    }

    #[tokio::test]
    async fn a_two_call_turn_replays_as_function_call_items_not_text() {
        let history = history_from_fixture(PARALLEL).await;
        let mut with_turn2 = history.clone();
        with_turn2.push(Message::new(MessageRole::Assistant, "hosts is longer".into()));
        with_turn2.push(Message::new(MessageRole::User, "thanks".into()));

        let input = convert_input(&with_turn2);
        let kinds: Vec<String> = input
            .iter()
            .map(|i| i["type"].as_str().map(String::from).unwrap_or_else(|| format!("role:{}", i["role"].as_str().unwrap())))
            .collect();
        assert_eq!(
            kinds,
            [
                "role:system", "role:user",
                "reasoning", "role:assistant", "function_call", "function_call",
                "function_call_output", "function_call_output",
                "role:assistant", "role:user"
            ],
            "{:#?}",
            input
        );
        let calls: Vec<&Value> = input.iter().filter(|i| i["type"] == "function_call").collect();
        let outs: Vec<&Value> = input.iter().filter(|i| i["type"] == "function_call_output").collect();
        for (c, o) in calls.iter().zip(&outs) {
            assert_eq!(c["call_id"], o["call_id"], "output answers the wrong call");
            assert!(c["arguments"].is_string(), "arguments must be a JSON string");
        }
        assert_eq!(serde_json::from_str::<Value>(calls[1]["arguments"].as_str().unwrap()).unwrap(),
                   json!({"file_path": "/etc/shells"}));
        assert_eq!(outs[0]["output"], "contents 0", "the 'Tool result: ' prefix is g3's, not the tool's");
        // The reasoning item goes back verbatim: the API's own item, unwrapped.
        let r = input.iter().find(|i| i["type"] == "reasoning").unwrap();
        assert_eq!(r["encrypted_content"], "ENC2");
        assert_eq!(r["id"], "rs_1");
        assert!(r.get("before_call").is_none(), "g3's wrapper leaked into the request: {}", r);
        // The commentary text rides once, not once per call.
        let texts = input.iter().filter(|i| i["role"] == "assistant").count();
        assert_eq!(texts, 2, "{:#?}", input);
        // No tool exchange was flattened into text.
        assert!(!input.iter().any(|i| i["content"].as_str().map_or(false, |s| s.contains("Tool result"))));
    }

    #[tokio::test]
    async fn reasoning_survives_a_session_json_round_trip() {
        let history = history_from_fixture(SINGLE).await;
        let before = convert_input(&history);
        let json = serde_json::to_string(&history).unwrap();
        let restored: Vec<Message> = serde_json::from_str(&json).unwrap();
        let after = convert_input(&restored);
        assert_eq!(before, after, "replay must be byte-stable across session.json (reasoning is prefix-bound)");
        assert!(after.iter().any(|i| i["type"] == "reasoning" && i["encrypted_content"] == "ENC2"));
    }

    #[test]
    fn reasoning_between_calls_keeps_its_position() {
        let block = |pos: u64, enc: &str| json!({"type": REASONING_BLOCK, "before_call": pos,
            "item": {"type": "reasoning", "id": enc, "summary": [], "encrypted_content": enc}});
        let mut a = assistant_call("c1", "shell", json!({}), "");
        a.thinking_blocks = vec![block(0, "R0"), block(1, "R1")];
        let mut b = assistant_call("c2", "shell", json!({}), "");
        b.continues_batch = true;
        let input = convert_input(&[a, tool_result("c1", "x"), b, tool_result("c2", "y")]);
        let order: Vec<String> = input.iter()
            .map(|i| format!("{}:{}", i["type"].as_str().unwrap(), i["encrypted_content"].as_str().or(i["call_id"].as_str()).unwrap()))
            .collect();
        assert_eq!(order, ["reasoning:R0", "function_call:c1", "reasoning:R1", "function_call:c2",
                           "function_call_output:c1", "function_call_output:c2"]);
    }

    #[test]
    fn other_providers_blocks_are_never_sent_to_openai() {
        let mut a = assistant_call("c1", "shell", json!({}), "");
        a.thinking_blocks = vec![
            json!({"type": "thinking", "thinking": "hmm", "signature": "S"}),
            json!({"type": "gemini_thought_signature", "call_index": 0, "signature": "G"}),
        ];
        let input = convert_input(&[a, tool_result("c1", "x")]);
        assert_eq!(input.len(), 2, "{:#?}", input);
    }

    #[test]
    fn user_turns_carry_the_sent_stamp() {
        let mut u = Message::new(MessageRole::User, "is it lunch?".into());
        u.sent_stamp = Some("[sent Fri 4 Dec, 12:40pm]".into());
        let input = convert_input(&[u]);
        assert_eq!(input[0]["content"], "[sent Fri 4 Dec, 12:40pm]\nis it lunch?");
    }

    #[test]
    fn images_ride_as_input_image_parts() {
        let mut r = tool_result("c1", "image loaded");
        r.images = vec![crate::ImageContent::new("image/png", "AAAA".into())];
        let input = convert_input(&[assistant_call("c1", "read_image", json!({}), ""), r]);
        let out = &input[1]["output"];
        assert_eq!(out[0], json!({"type": "input_text", "text": "image loaded"}));
        assert_eq!(out[1], json!({"type": "input_image", "image_url": "data:image/png;base64,AAAA"}));
    }

    #[test]
    fn the_request_is_stateless_and_asks_for_encrypted_reasoning() {
        let tools = vec![Tool { name: "shell".into(), description: "d".into(), input_schema: json!({"type": "object"}) }];
        let body = build_body("gpt-6.2-astra", &[Message::new(MessageRole::User, "hi".into())], Some(&tools), true, Some(32000), None);
        assert_eq!(body["store"], false, "store:true would make replay depend on server state");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["max_output_tokens"], 32000);
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "shell", "Responses tools are flat, not nested under `function`");
        assert_eq!(body["tools"][0]["strict"], false);
        assert!(body.get("messages").is_none());
    }

    #[test]
    fn only_the_official_endpoint_uses_responses() {
        assert!(is_official_base_url("https://api.openai.com/v1"));
        assert!(is_official_base_url("https://api.openai.com/v1/"));
        assert!(!is_official_base_url("https://openrouter.ai/api/v1"));
        assert!(!is_official_base_url("http://localhost:8080/v1"));
    }
}
