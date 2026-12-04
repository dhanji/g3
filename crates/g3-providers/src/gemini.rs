//! Google Gemini provider implementation for the g3-providers crate.
//!
//! This module provides an implementation of the `LLMProvider` trait for Google's Gemini models,
//! supporting both completion and streaming modes through the Gemini API.
//!
//! # Features
//!
//! - Support for Gemini models (gemini-2.0-flash, gemini-1.5-pro, etc.)
//! - Both completion and streaming response modes
//! - Proper message format conversion between g3 and Gemini formats
//! - Native tool calling support
//!
//! # Usage
//!
//! ```rust,no_run
//! use g3_providers::{GeminiProvider, LLMProvider, CompletionRequest, Message, MessageRole};
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let provider = GeminiProvider::new(
//!         "your-api-key".to_string(),
//!         Some("gemini-2.0-flash".to_string()),
//!         Some(8192),
//!         Some(0.7),
//!     )?;
//!
//!     let request = CompletionRequest {
//!         messages: vec![
//!             Message::new(MessageRole::System, "You are a helpful assistant.".to_string()),
//!             Message::new(MessageRole::User, "Hello! How are you?".to_string()),
//!         ],
//!         max_tokens: Some(1000),
//!         temperature: Some(0.7),
//!         stream: false,
//!         tools: None,
//!         disable_thinking: false,
//!     };
//!
//!     let response = provider.complete(request).await?;
//!     println!("Response: {}", response.content);
//!
//!     Ok(())
//! }
//! ```

use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, error};

use crate::{
    CompletionChunk, CompletionRequest, CompletionResponse, CompletionStream, LLMProvider, Message,
    MessageRole, Tool, ToolCall, Usage, streaming::make_text_chunk,
};

// ============================================================================
// Provider Struct
// ============================================================================

#[derive(Clone)]
pub struct GeminiProvider {
    client: Client,
    api_key: String,
    model: String,
    max_tokens: u32,
    temperature: f32,
    name: String,
    thinking_level: Option<String>,
    include_thoughts: bool,
}

impl GeminiProvider {
    /// thinkingConfig.thinkingLevel for every request (None = the model's default). Gemini 3+.
    /// thinkingConfig.includeThoughts: stream thought summaries (to G3_THOUGHTS_FILE, never as reply text).
    pub fn with_include_thoughts(mut self, on: bool) -> Self {
        self.include_thoughts = on;
        self
    }

    pub fn with_thinking_level(mut self, level: Option<String>) -> Self {
        self.thinking_level = level.map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty());
        self
    }

    pub fn new(
        api_key: String,
        model: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<Self> {
        Self::new_with_name("gemini".to_string(), api_key, model, max_tokens, temperature)
    }

    pub fn new_with_name(
        name: String,
        api_key: String,
        model: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<Self> {
        let model = model.unwrap_or_else(|| "gemini-2.0-flash".to_string());
        let max_tokens = max_tokens.or_else(|| output_token_limit(&model)).unwrap_or(16384);
        Ok(Self {
            client: Client::new(),
            api_key,
            model,
            max_tokens,
            temperature: temperature.unwrap_or(0.1),
            name,
            thinking_level: None,
            include_thoughts: false,
        })
    }

    fn get_api_url(&self, stream: bool) -> String {
        let method = if stream { "streamGenerateContent" } else { "generateContent" };
        api_url(&base_url(std::env::var("GEMINI_BASE_URL").ok()), &self.model, method, &self.api_key)
    }
}

/// Google's endpoint unless `GEMINI_BASE_URL` names another (e.g. a local key proxy that swaps a
/// dummy key for the real one, so the key never sits in the agent's config). Mirrors
/// `ANTHROPIC_BASE_URL`. Unset or blank = Google, exactly as before.
pub const GEMINI_DEFAULT_BASE: &str = "https://generativelanguage.googleapis.com";

fn base_url(env: Option<String>) -> String {
    match env.map(|v| v.trim().trim_end_matches('/').to_string()) {
        Some(v) if !v.is_empty() => v,
        _ => GEMINI_DEFAULT_BASE.to_string(),
    }
}

fn api_url(base: &str, model: &str, method: &str, key: &str) -> String {
    format!("{}/v1beta/models/{}:{}?key={}", base, model, method, key)
}

// ============================================================================
// Gemini API Request/Response Types
// ============================================================================

/// Gemini API request body
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<GeminiTool>>,
    generation_config: GeminiGenerationConfig,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct GeminiContent {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<GeminiPart>,
}

/// One part of a Gemini content turn.
///
/// A struct of optional fields rather than an untagged enum: real parts mix
/// keys (`functionCall` + `thoughtSignature`, `text` + `thought`), and an
/// untagged enum silently dropped whichever key it did not model — which is
/// how the thought signature was being thrown away.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// A thought-summary part; never shown as reply text.
    #[serde(skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<GeminiFunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_response: Option<GeminiFunctionResponse>,
    /// Opaque reasoning token (Gemini 3+). Must be echoed back on the same
    /// functionCall part or the model loses its chain of thought (and strict
    /// models 400 the request).
    #[serde(skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
}

impl GeminiPart {
    fn text(t: impl Into<String>) -> Self {
        Self { text: Some(t.into()), ..Default::default() }
    }
}

/// `Message.thinking_blocks` entry type for a Gemini thought signature.
/// Anthropic's replay drops unrecognised block types, so a chat switched
/// between providers degrades instead of 400ing.
const SIGNATURE_BLOCK: &str = "gemini_thought_signature";

#[derive(Debug, Serialize, Deserialize, Clone)]
struct GeminiFunctionCall {
    name: String,
    args: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct GeminiFunctionResponse {
    name: String,
    response: serde_json::Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiGenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_config: Option<GeminiThinkingConfig>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiThinkingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_thoughts: Option<bool>,
}

/// Gemini 3 and later fix their sampling (temperature 1.0 on Gemini 4) and IGNORE a custom temperature; 3.6+ answer
/// one with deprecation warnings and are slated to 400 it. So we never send one to them (researched 2026-12-05,
/// ai.google.dev "Gemini 3 developer guide" + "Get started with Gemini 4").
fn sends_temperature(model: &str) -> bool {
    let m = model.strip_prefix("models/").unwrap_or(model);
    let major = m.strip_prefix("gemini-").and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|d| d.parse::<u32>().ok());
    !matches!(major, Some(v) if v >= 3)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiTool {
    function_declarations: Vec<GeminiFunctionDeclaration>,
}

#[derive(Debug, Serialize)]
struct GeminiFunctionDeclaration {
    name: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<serde_json::Value>,
}

/// Gemini API response
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiResponse {
    candidates: Option<Vec<GeminiCandidate>>,
    usage_metadata: Option<GeminiUsageMetadata>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    content: Option<GeminiContent>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsageMetadata {
    prompt_token_count: Option<u32>,
    /// Implicit-cache hits — a SUBSET of prompt_token_count.
    cached_content_token_count: Option<u32>,
    candidates_token_count: Option<u32>,
    /// Thinking tokens: billed at the OUTPUT rate but NOT in candidates_token_count (measured 2026-12-05: Google's
    /// Monitoring counted ~3x the output g3 had recorded for gemini-4-neon/carbon).
    thoughts_token_count: Option<u32>,
    total_token_count: Option<u32>,
}

// ============================================================================
// Message Conversion
// ============================================================================

/// Convert g3 messages to Gemini format.
///
/// - "assistant" -> "model"; system messages go in `system_instruction`.
/// - A tool call replays as a `functionCall` part (with its thought signature)
///   and its result as a `functionResponse` part — NOT as text. Flattened to
///   text, the model never sees its own calls and repeats them (1 Dec 2026).
/// - A batch (`continues_batch`) folds into ONE model turn and ONE response
///   turn, matching what the model actually emitted.
/// - Empty text parts are never sent.
fn convert_messages(messages: &[Message]) -> (Vec<GeminiContent>, Option<GeminiContent>) {
    use std::collections::HashMap;

    let mut contents: Vec<GeminiContent> = Vec::new();
    let mut system_instruction = None;
    let mut call_names: HashMap<String, String> = HashMap::new();
    // Signatures for the batch in progress, by call index within the batch.
    let mut batch_sigs: HashMap<usize, String> = HashMap::new();
    let mut batch_index: usize = 0;
    // Index in `contents` of the model turn holding the current batch.
    let mut batch_model_turn: Option<usize> = None;
    let mut batch_response_turn: Option<usize> = None;

    let push_text = |contents: &mut Vec<GeminiContent>, role: &str, text: &str| {
        if !text.trim().is_empty() {
            contents.push(GeminiContent {
                role: Some(role.to_string()),
                parts: vec![GeminiPart::text(text)],
            });
        }
    };

    for msg in messages {
        match msg.role {
            // EVERY system message, in order, one part each. g3 sends at least two (the agent's prompt, then the
            // project context); keeping only the last silently dropped the agent's own prompt on every Gemini run
            // until 2026-12-05 (collider's Kirk ran without his charter). Each part is its own paragraph.
            MessageRole::System => {
                if !msg.content.trim().is_empty() {
                    system_instruction
                        .get_or_insert_with(|| GeminiContent { role: None, parts: Vec::new() })
                        .parts
                        .push(GeminiPart::text(msg.content.clone()));
                }
            }
            MessageRole::Assistant if !msg.tool_calls.is_empty() => {
                let continuing = msg.continues_batch && batch_model_turn.is_some();
                if !continuing {
                    batch_index = 0;
                    batch_sigs = signatures_from_blocks(&msg.thinking_blocks);
                    batch_response_turn = None;
                }
                let mut parts = Vec::new();
                if !msg.content.trim().is_empty() {
                    parts.push(GeminiPart::text(msg.content.clone()));
                }
                for tc in &msg.tool_calls {
                    call_names.insert(tc.id.clone(), tc.name.clone());
                    parts.push(GeminiPart {
                        function_call: Some(GeminiFunctionCall {
                            name: tc.name.clone(),
                            args: tc.input.clone(),
                        }),
                        thought_signature: batch_sigs.remove(&batch_index),
                        ..Default::default()
                    });
                    batch_index += 1;
                }
                match (continuing, batch_model_turn) {
                    (true, Some(i)) => contents[i].parts.extend(parts),
                    _ => {
                        contents.push(GeminiContent { role: Some("model".into()), parts });
                        batch_model_turn = Some(contents.len() - 1);
                    }
                }
            }
            MessageRole::User if msg.tool_result_id.is_some() => {
                let id = msg.tool_result_id.as_deref().unwrap_or_default();
                let Some(name) = call_names.get(id).cloned() else {
                    // The call is gone (compaction); a nameless functionResponse
                    // is a 400, so keep the content as plain text.
                    push_text(&mut contents, "user", &msg.content);
                    continue;
                };
                let result = msg.content.strip_prefix("Tool result: ").unwrap_or(&msg.content);
                let part = GeminiPart {
                    function_response: Some(GeminiFunctionResponse {
                        name,
                        response: serde_json::json!({ "result": result }),
                    }),
                    ..Default::default()
                };
                match batch_response_turn {
                    Some(i) if i + 1 == contents.len() => contents[i].parts.push(part),
                    _ => {
                        contents.push(GeminiContent { role: Some("user".into()), parts: vec![part] });
                        batch_response_turn = Some(contents.len() - 1);
                    }
                }
            }
            MessageRole::User => {
                batch_model_turn = None;
                push_text(&mut contents, "user", &msg.text_for_model());
            }
            MessageRole::Assistant => {
                batch_model_turn = None;
                push_text(&mut contents, "model", &msg.content);
            }
        }
    }

    (contents, system_instruction)
}

/// Thought signatures stored on a message, keyed by call index in its batch.
fn signatures_from_blocks(blocks: &[serde_json::Value]) -> std::collections::HashMap<usize, String> {
    blocks
        .iter()
        .filter(|b| b["type"] == SIGNATURE_BLOCK)
        .filter_map(|b| {
            Some((b["call_index"].as_u64()? as usize, b["signature"].as_str()?.to_string()))
        })
        .collect()
}

/// Thought signatures on the functionCall parts of one response, as
/// `thinking_blocks` entries. `first_index` = calls already seen in this
/// response (streaming delivers parts across chunks).
fn extract_thought_signatures(parts: &[GeminiPart], first_index: usize) -> Vec<serde_json::Value> {
    parts
        .iter()
        .filter(|p| p.function_call.is_some())
        .enumerate()
        .filter_map(|(i, p)| {
            p.thought_signature.as_ref().map(|sig| {
                serde_json::json!({
                    "type": SIGNATURE_BLOCK,
                    "call_index": first_index + i,
                    "signature": sig,
                })
            })
        })
        .collect()
}

/// The thought-summary text of one response chunk (parts flagged `thought`), "" if none.
fn extract_thought_text(parts: &[GeminiPart]) -> String {
    parts.iter().filter(|p| p.thought == Some(true)).filter_map(|p| p.text.as_deref()).collect::<Vec<_>>().join("")
}

/// Append a thought summary to G3_THOUGHTS_FILE (one JSON line {ts, text}); a no-op when the variable is unset.
/// Best effort: a UI side channel must never fail a turn.
fn record_thought(text: &str) {
    if text.trim().is_empty() {
        return;
    }
    if let Ok(path) = std::env::var("G3_THOUGHTS_FILE") {
        if path.trim().is_empty() {
            return;
        }
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let line = serde_json::json!({"ts": ts, "text": text}).to_string() + "\n";
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// Convert g3 tools to Gemini format
fn convert_tools(tools: &[Tool]) -> Vec<GeminiTool> {
    let declarations: Vec<GeminiFunctionDeclaration> = tools
        .iter()
        .map(|tool| GeminiFunctionDeclaration {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: if tool.input_schema.is_null() {
                None
            } else {
                Some(tool.input_schema.clone())
            },
        })
        .collect();

    vec![GeminiTool {
        function_declarations: declarations,
    }]
}

/// Extract text content from Gemini response parts
fn extract_text_from_parts(parts: &[GeminiPart]) -> String {
    parts
        .iter()
        .filter(|part| part.thought != Some(true))
        .filter_map(|part| part.text.as_deref())
        .collect::<Vec<_>>()
        .join("")
}

/// Extract tool calls from Gemini response parts
fn extract_tool_calls_from_parts(parts: &[GeminiPart]) -> Vec<ToolCall> {
    parts
        .iter()
        .filter_map(|part| {
            part.function_call.as_ref().map(|function_call| ToolCall {
                id: format!("call_{}", nanoid::nanoid!(8)),
                tool: function_call.name.clone(),
                args: function_call.args.clone(),
            })
        })
        .collect()
}

/// Convert Gemini usage metadata to g3 Usage
fn convert_usage(metadata: Option<&GeminiUsageMetadata>) -> Usage {
    match metadata {
        Some(m) => {
            // Report like Anthropic: prompt_tokens = UNCACHED input only, so
            // cost/caching stats don't bill cache hits at the full rate.
            let cached = m.cached_content_token_count.unwrap_or(0);
            Usage {
                prompt_tokens: m.prompt_token_count.unwrap_or(0).saturating_sub(cached),
                completion_tokens: m.candidates_token_count.unwrap_or(0) + m.thoughts_token_count.unwrap_or(0),
                total_tokens: m.total_token_count.unwrap_or(0),
                cache_creation_tokens: 0,
                cache_read_tokens: cached,
            }
        }
        None => Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
        },
    }
}

/// The model's own output-token limit, where we have MEASURED it.
///
/// Source: `GET /v1beta/models/<id>` → `outputTokenLimit`, read 2026-12-04.
/// We ask for the model's maximum by default (Dhanji 2026-12-04): a thinking
/// model's thoughts are understood to count against the cap, and under the
/// old 16k cap Neon and Carbon returned empty, "finished" replies on their
/// heaviest prompts (the stop reason was not logged then, so that cause is
/// likely, not proven). `None` = not measured: the caller keeps its
/// conservative default, because asking above a limit is a 400.
/// Add a model by reading that endpoint, never from memory.
pub fn output_token_limit(model: &str) -> Option<u32> {
    match model.strip_prefix("models/").unwrap_or(model) {
        "gemini-4-neon" => Some(65_536),
        "gemini-4-carbon" => Some(32_768),
        _ => None,
    }
}

/// Convert Gemini finish reason to g3 stop reason
fn convert_finish_reason(reason: Option<&str>) -> Option<String> {
    reason.map(|r| match r {
        "STOP" => "end_turn".to_string(),
        "MAX_TOKENS" => "max_tokens".to_string(),
        "SAFETY" => "content_filter".to_string(),
        "RECITATION" => "content_filter".to_string(),
        other => other.to_lowercase(),
    })
}

// ============================================================================
// Streaming Parser
// ============================================================================

/// Parse a streaming chunk from Gemini's SSE response
/// 
/// Gemini streams JSON objects, one per line (not SSE format with "data:" prefix)
/// Returns (text, tool calls, finish reason, usage, thought-signature blocks).
/// Signature `call_index` is relative to this chunk; `process_stream` offsets it.
#[allow(clippy::type_complexity)]
fn parse_streaming_chunk(data: &str) -> Option<(String, Option<Vec<ToolCall>>, Option<String>, Option<GeminiUsageMetadata>, Vec<serde_json::Value>)> {
    // Skip empty lines
    let data = data.trim();
    if data.is_empty() {
        return None;
    }

    // Try to parse as JSON
    let response: GeminiResponse = match serde_json::from_str(data) {
        Ok(r) => r,
        Err(e) => {
            debug!("Failed to parse Gemini streaming chunk: {} - data: {}", e, data);
            return None;
        }
    };

    // Extract content from candidates
    let candidates = response.candidates?;
    let candidate = candidates.first()?;
    let content = candidate.content.as_ref()?;
    
    let text = extract_text_from_parts(&content.parts);
    record_thought(&extract_thought_text(&content.parts));
    let tool_calls = extract_tool_calls_from_parts(&content.parts);
    let finish_reason = convert_finish_reason(candidate.finish_reason.as_deref());
    let signatures = extract_thought_signatures(&content.parts, 0);

    Some((
        text,
        if tool_calls.is_empty() { None } else { Some(tool_calls) },
        finish_reason,
        response.usage_metadata,
        signatures,
    ))
}

/// Process streaming response from Gemini
async fn process_stream(
    mut response: reqwest::Response,
    tx: mpsc::Sender<Result<CompletionChunk>>,
) {
    let mut buffer = String::new();
    let mut accumulated_text = String::new();
    let mut last_usage: Option<GeminiUsageMetadata> = None;
    let mut last_finish_reason: Option<String> = None;
    let mut pending_tool_calls: Vec<ToolCall> = Vec::new();
    let mut pending_signatures: Vec<serde_json::Value> = Vec::new();

    while let Some(chunk_result) = response.chunk().await.transpose() {
        match chunk_result {
            Ok(bytes) => {
                let text = match String::from_utf8(bytes.to_vec()) {
                    Ok(t) => t,
                    Err(e) => {
                        error!("Invalid UTF-8 in Gemini stream: {}", e);
                        continue;
                    }
                };

                buffer.push_str(&text);

                // Gemini streams as JSON array elements or newline-delimited JSON
                // Try to parse complete JSON objects from the buffer
                while let Some(parsed) = try_parse_json_from_buffer(&mut buffer) {
                    if let Some((content, tool_calls, finish_reason, usage, sigs)) = parse_streaming_chunk(&parsed) {
                        // Offset chunk-relative call indices by calls already seen.
                        let offset = pending_tool_calls.len() as u64;
                        pending_signatures.extend(sigs.into_iter().map(|mut b| {
                            let i = b["call_index"].as_u64().unwrap_or(0);
                            b["call_index"] = serde_json::json!(offset + i);
                            b
                        }));
                        // Track usage and finish reason
                        if usage.is_some() {
                            last_usage = usage;
                        }
                        if finish_reason.is_some() {
                            last_finish_reason = finish_reason;
                        }

                        // Handle tool calls
                        if let Some(calls) = tool_calls {
                            pending_tool_calls.extend(calls);
                        }

                        // Send text content
                        if !content.is_empty() {
                            accumulated_text.push_str(&content);
                            if tx.send(Ok(make_text_chunk(content))).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                error!("Error reading Gemini stream: {}", e);
                let _ = tx.send(Err(anyhow::anyhow!("Stream error: {}", e))).await;
                return;
            }
        }
    }

    // Send any pending tool calls
    if !pending_tool_calls.is_empty() {
        let chunk = CompletionChunk {
            content: String::new(),
            finished: false,
            tool_calls: Some(pending_tool_calls),
            usage: None,
            stop_reason: None,
            tool_call_streaming: None,
            upstream_ping: false,
            thinking_blocks: if pending_signatures.is_empty() { None } else { Some(pending_signatures) },
        };
        if tx.send(Ok(chunk)).await.is_err() {
            return;
        }
    }

    // Send final chunk with usage
    let final_chunk = CompletionChunk {
        content: String::new(),
        finished: true,
        tool_calls: None,
        usage: Some(convert_usage(last_usage.as_ref())),
        stop_reason: last_finish_reason,
        tool_call_streaming: None,
        upstream_ping: false,
        thinking_blocks: None,
    };
    let _ = tx.send(Ok(final_chunk)).await;
}

/// Try to extract a complete JSON object from the buffer
/// 
/// Gemini streams responses as a JSON array: [{...}, {...}, ...]
/// We need to handle the array brackets and extract individual objects
fn try_parse_json_from_buffer(buffer: &mut String) -> Option<String> {
    let trimmed = buffer.trim_start();
    
    // Skip leading array bracket or comma
    let start_idx = if trimmed.starts_with('[') {
        buffer.find('[')? + 1
    } else if trimmed.starts_with(',') {
        buffer.find(',')? + 1
    } else {
        0
    };

    // Find the start of a JSON object
    let remaining = &buffer[start_idx..];
    let obj_start = remaining.find('{')?;
    let absolute_start = start_idx + obj_start;

    // Find matching closing brace
    let mut depth = 0;
    let mut in_string = false;
    let mut escape_next = false;
    let mut end_idx = None;

    for (i, c) in buffer[absolute_start..].char_indices() {
        if escape_next {
            escape_next = false;
            continue;
        }

        match c {
            '\\' if in_string => escape_next = true,
            '"' => in_string = !in_string,
            '{' if !in_string => depth += 1,
            '}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    end_idx = Some(absolute_start + i + 1);
                    break;
                }
            }
            _ => {}
        }
    }

    if let Some(end) = end_idx {
        let json_str = buffer[absolute_start..end].to_string();
        *buffer = buffer[end..].to_string();
        Some(json_str)
    } else {
        None
    }
}

// ============================================================================
// LLMProvider Implementation
// ============================================================================

impl GeminiProvider {
    /// Build a GeminiRequest from a CompletionRequest.
    fn build_request(&self, request: &CompletionRequest) -> GeminiRequest {
        let (contents, system_instruction) = convert_messages(&request.messages);
        GeminiRequest {
            contents,
            system_instruction,
            tools: request.tools.as_ref().map(|t| convert_tools(t)),
            generation_config: GeminiGenerationConfig {
                max_output_tokens: request.max_tokens.or(Some(self.max_tokens)),
                temperature: if sends_temperature(&self.model) {
                    request.temperature.or(Some(self.temperature))
                } else {
                    None
                },
                thinking_config: if self.thinking_level.is_some() || self.include_thoughts {
                    Some(GeminiThinkingConfig {
                        thinking_level: self.thinking_level.clone(),
                        include_thoughts: if self.include_thoughts { Some(true) } else { None },
                    })
                } else {
                    None
                },
            },
        }
    }
}

#[async_trait]
impl LLMProvider for GeminiProvider {
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse> {
        let gemini_request = self.build_request(&request);

        let url = self.get_api_url(false);
        debug!("Gemini request URL: {}", url);
        debug!("Gemini request body: {}", serde_json::to_string_pretty(&gemini_request).unwrap_or_default());

        let response = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&gemini_request)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response.text().await.unwrap_or_default();
            error!("Gemini API error ({}): {}", status, error_text);
            anyhow::bail!("Gemini API error ({}): {}", status, error_text);
        }

        let gemini_response: GeminiResponse = response.json().await?;
        debug!("Gemini response: {:?}", gemini_response);

        // Extract content from response
        let content = gemini_response
            .candidates
            .as_ref()
            .and_then(|c| c.first())
            .and_then(|c| c.content.as_ref())
            .map(|c| extract_text_from_parts(&c.parts))
            .unwrap_or_default();

        let usage = convert_usage(gemini_response.usage_metadata.as_ref());

        Ok(CompletionResponse {
            content,
            usage,
            model: self.model.clone(),
        })
    }

    async fn stream(&self, request: CompletionRequest) -> Result<CompletionStream> {
        let gemini_request = self.build_request(&request);

        // For streaming, add alt=sse parameter
        let url = format!("{}&alt=sse", self.get_api_url(true));
        debug!("Gemini streaming request URL: {}", url);

        let response = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&gemini_request)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response.text().await.unwrap_or_default();
            error!("Gemini API error ({}): {}", status, error_text);
            anyhow::bail!("Gemini API error ({}): {}", status, error_text);
        }

        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(process_stream(response, tx));

        Ok(ReceiverStream::new(rx))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn has_native_tool_calling(&self) -> bool {
        true
    }

    fn max_tokens(&self) -> u32 {
        self.max_tokens
    }

    fn temperature(&self) -> f32 {
        self.temperature
    }

    fn context_window_size(&self) -> Option<u32> {
        // Context window sizes by model
        // https://ai.google.dev/gemini-api/docs/models
        let size = if self.model.contains("gemini-3") {
            1_000_000  // Gemini 3 models (assumed 1M, update when confirmed)
        } else if self.model.contains("1.5-pro") || self.model.contains("1.5-flash") {
            2_000_000  // Gemini 1.5 models have 2M context
        } else if self.model.contains("2.5-pro") || self.model.contains("2.5-flash") {
            1_000_000  // Gemini 2.5 models have 1M context
        } else if self.model.contains("2.0") {
            1_000_000  // Gemini 2.0 models have 1M context
        } else {
            128_000    // Conservative default for unknown models
        };
        Some(size)
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_turn_stamp_is_sent_to_the_model() {
        let mut user = Message::new(MessageRole::User, "is it lunch?".to_string());
        user.sent_stamp = Some("[sent Tue 2 Dec 2026, 7:42pm +11:00]".to_string());
        let (contents, _) = convert_messages(&[user]);
        let rendered = serde_json::to_string(&contents).unwrap();
        assert!(rendered.contains("sent Tue 2 Dec 2026"), "stamp missing: {rendered}");
        assert!(rendered.contains("is it lunch?"));
    }

    #[test]
    fn test_convert_messages_basic() {
        let messages = vec![
            Message::new(MessageRole::User, "Hello".to_string()),
            Message::new(MessageRole::Assistant, "Hi there!".to_string()),
        ];

        let (contents, system) = convert_messages(&messages);

        assert!(system.is_none());
        assert_eq!(contents.len(), 2);
        assert_eq!(contents[0].role, Some("user".to_string()));
        assert_eq!(contents[1].role, Some("model".to_string())); // assistant -> model
    }

    #[test]
    fn test_convert_messages_with_system() {
        let messages = vec![
            Message::new(MessageRole::System, "You are helpful.".to_string()),
            Message::new(MessageRole::User, "Hello".to_string()),
        ];

        let (contents, system) = convert_messages(&messages);

        assert!(system.is_some());
        let sys = system.unwrap();
        assert!(sys.role.is_none()); // system_instruction has no role
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0].role, Some("user".to_string()));
    }

    #[test]
    fn test_convert_tools() {
        let tools = vec![Tool {
            name: "get_weather".to_string(),
            description: "Get the weather".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "location": { "type": "string" }
                }
            }),
        }];

        let gemini_tools = convert_tools(&tools);

        assert_eq!(gemini_tools.len(), 1);
        assert_eq!(gemini_tools[0].function_declarations.len(), 1);
        assert_eq!(gemini_tools[0].function_declarations[0].name, "get_weather");
    }

    #[test]
    fn test_parse_streaming_chunk() {
        let chunk = r#"{"candidates":[{"content":{"parts":[{"text":"Hello"}],"role":"model"},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5,"totalTokenCount":15}}"#;

        let result = parse_streaming_chunk(chunk);
        assert!(result.is_some());

        let (text, tool_calls, finish_reason, usage, _) = result.unwrap();
        assert_eq!(text, "Hello");
        assert!(tool_calls.is_none());
        assert_eq!(finish_reason, Some("end_turn".to_string()));
        assert!(usage.is_some());
        assert_eq!(usage.unwrap().total_token_count, Some(15));
    }

    #[test]
    fn test_parse_streaming_chunk_with_tool_call() {
        let chunk = r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"get_weather","args":{"location":"NYC"}}}],"role":"model"}}]}"#;

        let result = parse_streaming_chunk(chunk);
        assert!(result.is_some());

        let (text, tool_calls, _, _, _) = result.unwrap();
        assert_eq!(text, "");
        assert!(tool_calls.is_some());
        let calls = tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "get_weather");
    }

    #[test]
    fn test_try_parse_json_from_buffer() {
        let mut buffer = r#"[{"test": 1}, {"test": 2}]"#.to_string();
        
        let first = try_parse_json_from_buffer(&mut buffer);
        assert!(first.is_some());
        assert_eq!(first.unwrap(), r#"{"test": 1}"#);

        let second = try_parse_json_from_buffer(&mut buffer);
        assert!(second.is_some());
        assert_eq!(second.unwrap(), r#"{"test": 2}"#);
    }

    #[test]
    fn output_limit_is_per_model_and_unknown_is_none() {
        assert_eq!(output_token_limit("gemini-4-neon"), Some(65_536));
        assert_eq!(output_token_limit("models/gemini-4-carbon"), Some(32_768));
        assert_eq!(output_token_limit("gemini-3-pro-preview"), None);
        assert_eq!(output_token_limit(""), None);
    }

    #[test]
    fn base_url_is_google_unless_gemini_base_url_names_another() {
        assert_eq!(base_url(None), GEMINI_DEFAULT_BASE);
        assert_eq!(base_url(Some("  ".into())), GEMINI_DEFAULT_BASE);
        assert_eq!(base_url(Some("http://127.0.0.1:8788/".into())), "http://127.0.0.1:8788");
        assert_eq!(
            api_url(&base_url(None), "gemini-4-neon", "generateContent", "k"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-neon:generateContent?key=k"
        );
        assert_eq!(
            api_url("http://127.0.0.1:8788", "gemini-4-neon", "streamGenerateContent", "key-proxy:kirk"),
            "http://127.0.0.1:8788/v1beta/models/gemini-4-neon:streamGenerateContent?key=key-proxy:kirk"
        );
    }

    #[test]
    fn provider_asks_for_the_models_limit_unless_told_otherwise() {
        let p = |m: &str, t| GeminiProvider::new("k".into(), Some(m.into()), t, None).unwrap().max_tokens;
        assert_eq!(p("gemini-4-neon", None), 65_536);
        assert_eq!(p("gemini-4-neon", Some(4096)), 4096);
        assert_eq!(p("gemini-9-unobtainium", None), 16_384);
    }

    #[test]
    fn test_convert_finish_reason() {
        assert_eq!(convert_finish_reason(Some("STOP")), Some("end_turn".to_string()));
        assert_eq!(convert_finish_reason(Some("MAX_TOKENS")), Some("max_tokens".to_string()));
        assert_eq!(convert_finish_reason(Some("SAFETY")), Some("content_filter".to_string()));
        assert_eq!(convert_finish_reason(None), None);
    }

    #[test]
    fn test_extract_text_from_parts() {
        let parts = vec![
            GeminiPart::text("Hello "),
            GeminiPart::text("world!"),
        ];

        let text = extract_text_from_parts(&parts);
        assert_eq!(text, "Hello world!");
    }

    // ---- tool-call replay (2026-12-01) -------------------------------------
    // The adapter used to flatten history to text: the model never saw its
    // own functionCall, only an orphan "Tool result: ..." user turn, so it
    // re-issued the same reads 3-4x (Neon/Carbon smoke test, 1 Dec 2026).

    fn call_msg(id: &str, name: &str, input: serde_json::Value, continues: bool) -> Message {
        let mut m = Message::new(MessageRole::Assistant, String::new());
        m.tool_calls.push(crate::MessageToolCall { id: id.into(), name: name.into(), input });
        m.continues_batch = continues;
        m
    }

    fn result_msg(id: &str, text: &str) -> Message {
        let mut m = Message::new(MessageRole::User, format!("Tool result: {}", text));
        m.tool_result_id = Some(id.into());
        m
    }

    fn no_empty_text_parts(v: &serde_json::Value) {
        for c in v.as_array().unwrap() {
            let parts = c["parts"].as_array().unwrap();
            assert!(!parts.is_empty(), "content with no parts: {}", c);
            for p in parts {
                if let Some(t) = p.get("text") {
                    assert!(!t.as_str().unwrap().is_empty(), "empty text part: {}", c);
                }
            }
        }
    }

    #[test]
    fn tool_round_trip_replays_as_function_call_and_response() {
        let messages = vec![
            Message::new(MessageRole::User, "read a".into()),
            call_msg("c1", "read_file", json!({"file_path": "a"}), false),
            result_msg("c1", "hello"),
        ];
        let (contents, _) = convert_messages(&messages);
        let v = serde_json::to_value(&contents).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 3, "{}", v);
        assert_eq!(v[1]["role"], "model");
        assert_eq!(v[1]["parts"][0]["functionCall"]["name"], "read_file");
        assert_eq!(v[1]["parts"][0]["functionCall"]["args"]["file_path"], "a");
        assert_eq!(v[2]["role"], "user");
        assert_eq!(v[2]["parts"][0]["functionResponse"]["name"], "read_file");
        assert_eq!(v[2]["parts"][0]["functionResponse"]["response"]["result"], "hello");
        no_empty_text_parts(&v);
    }

    #[test]
    fn batch_folds_into_one_model_turn_and_one_response_turn() {
        let messages = vec![
            Message::new(MessageRole::User, "go".into()),
            call_msg("c1", "read_file", json!({"file_path": "a"}), false),
            result_msg("c1", "A"),
            call_msg("c2", "shell", json!({"command": "ls"}), true),
            result_msg("c2", "B"),
            Message::new(MessageRole::Assistant, "done".into()),
        ];
        let (contents, _) = convert_messages(&messages);
        let v = serde_json::to_value(&contents).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 4, "{}", v);
        assert_eq!(v[1]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(v[1]["parts"][1]["functionCall"]["name"], "shell");
        assert_eq!(v[2]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(v[2]["parts"][0]["functionResponse"]["name"], "read_file");
        assert_eq!(v[2]["parts"][1]["functionResponse"]["response"]["result"], "B");
        assert_eq!(v[3]["parts"][0]["text"], "done");
        no_empty_text_parts(&v);
    }

    #[test]
    fn sequential_calls_stay_separate_turns() {
        let messages = vec![
            Message::new(MessageRole::User, "go".into()),
            call_msg("c1", "read_file", json!({}), false),
            result_msg("c1", "A"),
            call_msg("c2", "read_file", json!({}), false),
            result_msg("c2", "B"),
        ];
        let (contents, _) = convert_messages(&messages);
        let v = serde_json::to_value(&contents).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 5, "{}", v);
    }

    #[test]
    fn orphan_result_without_known_call_falls_back_to_text() {
        // compaction can drop the call; Gemini 400s on a nameless response
        let messages = vec![result_msg("gone", "X")];
        let (contents, _) = convert_messages(&messages);
        let v = serde_json::to_value(&contents).unwrap();
        assert!(v[0]["parts"][0]["text"].as_str().unwrap().contains("X"), "{}", v);
    }

    #[test]
    fn implicit_cache_hits_are_reported_as_cache_reads() {
        // Gemini caches implicitly; cachedContentTokenCount is a SUBSET of
        // promptTokenCount, billed at the discounted rate.
        let m: GeminiUsageMetadata = serde_json::from_str(
            r#"{"promptTokenCount":1000,"cachedContentTokenCount":800,"candidatesTokenCount":50,"totalTokenCount":1050}"#,
        ).unwrap();
        let u = convert_usage(Some(&m));
        assert_eq!(u.cache_read_tokens, 800);
        assert_eq!(u.prompt_tokens, 200, "uncached input only, as Anthropic reports it");
    }

    #[test]
    fn every_system_message_reaches_the_model_in_order() {
        let msgs = vec![
            Message::new(MessageRole::System, "You are Kirk.".to_string()),
            Message::new(MessageRole::System, "Project context.".to_string()),
            Message::new(MessageRole::User, "hi".to_string()),
        ];
        let (_, sys) = convert_messages(&msgs);
        let texts: Vec<_> = sys.unwrap().parts.into_iter().map(|p| p.text.unwrap()).collect();
        assert_eq!(texts, vec!["You are Kirk.", "Project context."], "the agent prompt was dropped");
    }

    #[test]
    fn gemini_3_and_later_get_no_temperature_and_thinking_level_is_opt_in() {
        assert!(!sends_temperature("gemini-4-neon"));
        assert!(!sends_temperature("models/gemini-3.6-flash"));
        assert!(sends_temperature("gemini-2.5-flash"));
        assert!(sends_temperature("gemini-2.0-flash"));
        let p = GeminiProvider::new("k".into(), Some("gemini-4-neon".into()), None, None).unwrap();
        let req = CompletionRequest { messages: vec![Message::new(MessageRole::User, "x".into())], max_tokens: None,
                                      temperature: Some(0.3), stream: false, tools: None, disable_thinking: false };
        let body = serde_json::to_value(p.build_request(&req)).unwrap();
        assert!(body["generationConfig"].get("temperature").is_none(), "{body}");
        assert!(body["generationConfig"].get("thinkingConfig").is_none(), "unset = the model's default");
        let p = p.with_thinking_level(Some("Medium".into()));
        let body = serde_json::to_value(p.build_request(&req)).unwrap();
        assert_eq!(body["generationConfig"]["thinkingConfig"]["thinkingLevel"], "medium");
    }

    #[test]
    fn thought_summaries_go_to_the_thoughts_file_never_the_reply() {
        let d = std::env::temp_dir().join(format!("g3-thoughts-{}", std::process::id()));
        let f = d.with_extension("ndjson");
        std::env::set_var("G3_THOUGHTS_FILE", &f);
        let chunk = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Checking the ledger","thought":true},{"text":"Done."}]}}]}"#;
        let (text, _, _, _, _) = parse_streaming_chunk(chunk).unwrap();
        std::env::remove_var("G3_THOUGHTS_FILE");
        assert_eq!(text, "Done.");
        let got = std::fs::read_to_string(&f).unwrap_or_default();
        let _ = std::fs::remove_file(&f);
        assert!(got.contains("Checking the ledger"), "{got}");
        let p = GeminiProvider::new("k".into(), Some("gemini-4-neon".into()), None, None).unwrap().with_include_thoughts(true);
        let req = CompletionRequest { messages: vec![Message::new(MessageRole::User, "x".into())], max_tokens: None,
                                      temperature: None, stream: true, tools: None, disable_thinking: false };
        let body = serde_json::to_value(p.build_request(&req)).unwrap();
        assert_eq!(body["generationConfig"]["thinkingConfig"]["includeThoughts"], true);
        assert!(body["generationConfig"]["thinkingConfig"].get("thinkingLevel").is_none());
    }

    #[test]
    fn thinking_tokens_are_billed_as_output() {
        let m: GeminiUsageMetadata = serde_json::from_str(
            r#"{"promptTokenCount":1000,"candidatesTokenCount":50,"thoughtsTokenCount":120,"totalTokenCount":1170}"#,
        ).unwrap();
        assert_eq!(convert_usage(Some(&m)).completion_tokens, 170, "thoughts are output tokens on the bill");
    }

    #[test]
    fn thought_signature_survives_the_round_trip() {
        // Gemini 3+ puts the signature on the FIRST functionCall of a step;
        // it must come back on that same part next request.
        let chunk = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"musing","thought":true},{"functionCall":{"name":"read_file","args":{"file_path":"a"}},"thoughtSignature":"SIG1"},{"functionCall":{"name":"shell","args":{}}}]}}]}"#;
        let (text, calls, _, _, sigs) = parse_streaming_chunk(chunk).unwrap();
        assert_eq!(text, "", "thought summary leaked as reply text");
        let calls = calls.unwrap();
        assert_eq!(calls.len(), 2);

        // core stores the response's blocks on the FIRST call message
        let mut first = call_msg("c1", "read_file", json!({"file_path": "a"}), false);
        first.thinking_blocks = sigs;
        let messages = vec![
            Message::new(MessageRole::User, "go".into()),
            first,
            result_msg("c1", "A"),
            call_msg("c2", "shell", json!({}), true),
            result_msg("c2", "B"),
        ];
        let (contents, _) = convert_messages(&messages);
        let v = serde_json::to_value(&contents).unwrap();
        assert_eq!(v[1]["parts"][0]["thoughtSignature"], "SIG1", "{}", v);
        assert!(v[1]["parts"][1].get("thoughtSignature").is_none(), "{}", v);
    }
}
