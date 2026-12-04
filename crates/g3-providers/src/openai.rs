use anyhow::Result;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, error};

use crate::{
    CompletionChunk, CompletionRequest, CompletionResponse, CompletionStream, LLMProvider, Message,
    MessageRole, Tool, ToolCall, Usage,
    streaming::{make_text_chunk, make_final_chunk},
};

/// The Responses API path (official endpoint only); see that module's doc.
#[path = "openai_responses.rs"]
mod responses;

#[derive(Clone)]
pub struct OpenAIProvider {
    client: Client,
    api_key: String,
    model: String,
    base_url: String,
    /// Where requests actually GO. The configured base_url unless it is the official one and `OPENAI_BASE_URL` names
    /// another (a local key proxy, so the agent never holds the key). Mirrors ANTHROPIC_/GEMINI_BASE_URL. The API
    /// spoken (Responses vs chat completions) still follows the CONFIGURED base: a proxy to the official API is
    /// the official API.
    transport: String,
    max_tokens: Option<u32>,
    _temperature: Option<f32>,
    name: String,
    /// Responses API `reasoning.effort`; `None` = the API's default.
    effort: Option<String>,
}

/// The URL requests are sent to: an explicit config base_url always wins; on the official default, OPENAI_BASE_URL
/// (trimmed, non-empty) redirects transport only.
fn transport_url(configured: Option<&str>, env: Option<String>) -> String {
    match configured {
        Some(b) => b.trim_end_matches('/').to_string(),
        None => match env.map(|v| v.trim().trim_end_matches('/').to_string()) {
            Some(v) if !v.is_empty() => v,
            _ => "https://api.openai.com/v1".to_string(),
        },
    }
}

impl OpenAIProvider {
    /// `/v1/responses` for the official API, `/chat/completions` for any
    /// custom `base_url` (OpenAI-compatible servers do not implement
    /// `/responses`). No config knob: the endpoint decides.
    fn uses_responses_api(&self) -> bool {
        responses::is_official_base_url(&self.base_url)
    }

    async fn post_responses(&self, body: &serde_json::Value) -> Result<reqwest::Response> {
        let response = self
            .client
            .post(format!("{}/responses", self.transport))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(body)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!("OpenAI API error {}: {}", status, error_text));
        }
        Ok(response)
    }

    /// The exact JSON sent to `/v1/responses` (both calls go through here).
    fn responses_body(&self, request: &CompletionRequest, stream: bool) -> serde_json::Value {
        responses::build_body(
            &self.model,
            &request.messages,
            request.tools.as_deref(),
            stream,
            self.responses_output_cap(request.max_tokens),
            self.effort.as_deref(),
        )
    }

    async fn complete_responses(&self, request: CompletionRequest) -> Result<CompletionResponse> {
        let body = self.responses_body(&request, false);
        let response: serde_json::Value = self.post_responses(&body).await?.json().await?;
        Ok(CompletionResponse {
            content: responses::response_text(&response),
            usage: responses::convert_usage(&response["usage"]),
            model: self.model.clone(),
        })
    }

    async fn stream_responses(&self, request: CompletionRequest) -> Result<CompletionStream> {
        let body = self.responses_body(&request, true);
        debug!("Sending streaming request to OpenAI Responses API: model={}", self.model);
        let response = self.post_responses(&body).await?;
        let (tx, rx) = mpsc::channel(100);
        tokio::spawn(responses::process_stream(response.bytes_stream(), tx));
        Ok(ReceiverStream::new(rx))
    }

    pub fn new(
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<Self> {
        Self::new_with_name(
            "openai".to_string(),
            api_key,
            model,
            base_url,
            max_tokens,
            temperature,
        )
    }

    pub fn new_with_name(
        name: String,
        api_key: String,
        model: Option<String>,
        base_url: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<Self> {
        Ok(Self {
            client: Client::new(),
            api_key,
            model: model.unwrap_or_else(|| "gpt-4o".to_string()),
            transport: transport_url(base_url.as_deref(), std::env::var("OPENAI_BASE_URL").ok()),
            base_url: base_url.unwrap_or_else(|| "https://api.openai.com/v1".to_string()),
            max_tokens,
            _temperature: temperature,
            name,
            effort: None,
        })
    }

    /// Set the reasoning effort (`[providers.openai.X].effort`). An unknown
    /// value is REFUSED (the provider fails to register, so g3 says why at
    /// startup) rather than dropped: a typo would otherwise silently run the
    /// model at the API default — an unfair audition nobody notices. The list
    /// is the API's own, read from its 400 on 2026-12-04; a value the API
    /// knows but the model does not (Astra: none, minimal) is the API's 400,
    /// passed through verbatim. Ignored, with a warning, on a custom base_url:
    /// `/chat/completions` stays exactly as it was.
    pub fn with_effort(mut self, effort: Option<String>) -> Result<Self> {
        if let Some(e) = &effort {
            if !responses::VALID_EFFORTS.contains(&e.as_str()) {
                anyhow::bail!(
                    "Invalid effort '{}' for provider '{}' (expected one of {:?})",
                    e, self.name, responses::VALID_EFFORTS
                );
            }
            if !self.uses_responses_api() {
                tracing::warn!(
                    "effort '{}' ignored for provider '{}': custom base_url uses /chat/completions",
                    e, self.name
                );
            }
        }
        self.effort = effort;
        Ok(self)
    }

    /// The output cap to SEND on the Responses path: none unless the config
    /// set `max_tokens` (Dhanji 2026-12-04: ask for the model's own maximum;
    /// OpenAI states no limit — 10,000,000 is accepted and echoed — and the
    /// field is optional). Core still computes a number for its own context
    /// arithmetic and puts it in the request; without a configured cap it is
    /// not sent. With one, the request's value wins (core may shrink it to fit).
    fn responses_output_cap(&self, requested: Option<u32>) -> Option<u32> {
        self.max_tokens.map(|configured| requested.unwrap_or(configured))
    }

    fn create_request_body(
        &self,
        messages: &[Message],
        tools: Option<&[Tool]>,
        stream: bool,
        max_tokens: Option<u32>,
        _temperature: Option<f32>,
    ) -> serde_json::Value {
        let mut body = json!({
            "model": self.model,
            "messages": convert_messages(messages),
            "stream": stream,
        });

        if let Some(max_tokens) = max_tokens.or(self.max_tokens) {
            body["max_completion_tokens"] = json!(max_tokens);
        }

        // OpenAI calls with temp setting seem to fail, so don't send one.
        // if let Some(temperature) = temperature.or(self.temperature) {
        //     body["temperature"] = json!(temperature);
        // }

        if let Some(tools) = tools {
            if !tools.is_empty() {
                body["tools"] = json!(convert_tools(tools));
            }
        }

        if stream {
            body["stream_options"] = json!({
                "include_usage": true,
            });
        }

        body
    }

    async fn parse_streaming_response(
        &self,
        mut stream: impl futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
        tx: mpsc::Sender<Result<CompletionChunk>>,
    ) -> Option<Usage> {
        let mut buffer = String::new();
        let mut accumulated_content = String::new();
        let mut accumulated_usage: Option<Usage> = None;
        let mut current_tool_calls: Vec<OpenAIStreamingToolCall> = Vec::new();

        while let Some(chunk_result) = stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    let chunk_str = match std::str::from_utf8(&chunk) {
                        Ok(s) => s,
                        Err(e) => {
                            error!("Failed to parse chunk as UTF-8: {}", e);
                            continue;
                        }
                    };

                    buffer.push_str(chunk_str);

                    // Process complete lines
                    while let Some(line_end) = buffer.find('\n') {
                        let line = buffer[..line_end].trim().to_string();
                        buffer.drain(..line_end + 1);

                        if line.is_empty() {
                            continue;
                        }

                        // Parse Server-Sent Events format
                        if let Some(data) = line.strip_prefix("data: ") {
                            if data == "[DONE]" {
                                debug!("Received stream completion marker");

                                // Send final chunk with accumulated content and tool calls
                                if !accumulated_content.is_empty() || !current_tool_calls.is_empty()
                                {
                                    let tool_calls = if current_tool_calls.is_empty() {
                                        None
                                    } else {
                                        Some(
                                            current_tool_calls
                                                .iter()
                                                .filter_map(|tc| tc.to_tool_call())
                                                .collect(),
                                        )
                                    };

                                    let final_chunk = CompletionChunk {
                                        content: accumulated_content.clone(),
                                        finished: true,
                                        tool_calls,
                                        usage: accumulated_usage.clone(),
                                        stop_reason: None, // TODO: Extract from OpenAI response
                                        tool_call_streaming: None,
                                        upstream_ping: false,
                                        thinking_blocks: None,
                                    };
                                    let _ = tx.send(Ok(final_chunk)).await;
                                }

                                return accumulated_usage;
                            }

                            // Parse the JSON data
                            match serde_json::from_str::<OpenAIStreamChunk>(data) {
                                Ok(chunk_data) => {
                                    // Handle content
                                    for choice in &chunk_data.choices {
                                        if let Some(content) = &choice.delta.content {
                                            accumulated_content.push_str(content);

                                            let chunk = make_text_chunk(content.clone());
                                            if tx.send(Ok(chunk)).await.is_err() {
                                                debug!("Receiver dropped, stopping stream");
                                                return accumulated_usage;
                                            }
                                        }

                                        // Handle tool calls
                                        if let Some(delta_tool_calls) = &choice.delta.tool_calls {
                                            for delta_tool_call in delta_tool_calls {
                                                if let Some(index) = delta_tool_call.index {
                                                    // Ensure we have enough tool calls in our vector
                                                    while current_tool_calls.len() <= index {
                                                        current_tool_calls.push(
                                                            OpenAIStreamingToolCall::default(),
                                                        );
                                                    }

                                                    let tool_call = &mut current_tool_calls[index];

                                                    if let Some(id) = &delta_tool_call.id {
                                                        tool_call.id = Some(id.clone());
                                                    }

                                                    if let Some(function) =
                                                        &delta_tool_call.function
                                                    {
                                                        if let Some(name) = &function.name {
                                                            tool_call.name = Some(name.clone());
                                                        }
                                                        if let Some(arguments) = &function.arguments
                                                        {
                                                            tool_call.arguments.push_str(arguments);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    // Handle usage
                                    if let Some(usage) = chunk_data.usage {
                                        accumulated_usage = Some(Usage {
                                            prompt_tokens: usage.prompt_tokens,
                                            completion_tokens: usage.completion_tokens,
                                            total_tokens: usage.total_tokens,
                                            cache_creation_tokens: 0, // OpenAI doesn't report cache creation
                                            cache_read_tokens: usage
                                                .prompt_tokens_details
                                                .as_ref()
                                                .map(|d| d.cached_tokens)
                                                .unwrap_or(0),
                                        });
                                    }
                                }
                                Err(e) => {
                                    debug!("Failed to parse stream chunk: {} - Data: {}", e, data);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Stream error: {}", e);
                    let _ = tx.send(Err(anyhow::anyhow!("Stream error: {}", e))).await;
                    return accumulated_usage;
                }
            }
        }

        // Send final chunk if we haven't already
        let tool_calls = if current_tool_calls.is_empty() {
            vec![]
        } else {
            current_tool_calls
                .iter()
                .filter_map(|tc| tc.to_tool_call())
                .collect()
        };

        let final_chunk = make_final_chunk(tool_calls, accumulated_usage.clone());
        let _ = tx.send(Ok(final_chunk)).await;

        accumulated_usage
    }
}

#[async_trait]
impl LLMProvider for OpenAIProvider {
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse> {
        if self.uses_responses_api() {
            return self.complete_responses(request).await;
        }
        debug!(
            "Processing OpenAI completion request with {} messages",
            request.messages.len()
        );

        let body = self.create_request_body(
            &request.messages,
            request.tools.as_deref(),
            false,
            request.max_tokens,
            request.temperature,
        );

        debug!("Sending request to OpenAI API: model={}", self.model);

        let response = self
            .client
            .post(format!("{}/chat/completions", self.transport))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&body)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "OpenAI API error {}: {}",
                status,
                error_text
            ));
        }

        let openai_response: OpenAIResponse = response.json().await?;

        let content = openai_response
            .choices
            .first()
            .and_then(|choice| choice.message.content.clone())
            .unwrap_or_default();

        let usage = Usage {
            prompt_tokens: openai_response.usage.prompt_tokens,
            completion_tokens: openai_response.usage.completion_tokens,
            total_tokens: openai_response.usage.total_tokens,
            cache_creation_tokens: 0, // OpenAI doesn't report cache creation
            cache_read_tokens: openai_response
                .usage
                .prompt_tokens_details
                .as_ref()
                .map(|d| d.cached_tokens)
                .unwrap_or(0),
        };

        debug!(
            "OpenAI completion successful: {} tokens generated",
            usage.completion_tokens
        );

        Ok(CompletionResponse {
            content,
            usage,
            model: self.model.clone(),
        })
    }

    async fn stream(&self, request: CompletionRequest) -> Result<CompletionStream> {
        if self.uses_responses_api() {
            return self.stream_responses(request).await;
        }
        debug!(
            "Processing OpenAI streaming request with {} messages",
            request.messages.len()
        );

        let body = self.create_request_body(
            &request.messages,
            request.tools.as_deref(),
            true,
            request.max_tokens,
            request.temperature,
        );

        debug!(
            "Sending streaming request to OpenAI API: model={}",
            self.model
        );

        let response = self
            .client
            .post(format!("{}/chat/completions", self.transport))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&body)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(anyhow::anyhow!(
                "OpenAI API error {}: {}",
                status,
                error_text
            ));
        }

        let stream = response.bytes_stream();
        let (tx, rx) = mpsc::channel(100);

        // Spawn task to process the stream
        let provider = self.clone();
        tokio::spawn(async move {
            let usage = provider.parse_streaming_response(stream, tx).await;
            // Log the final usage if available
            if let Some(usage) = usage {
                debug!(
                    "Stream completed with usage - prompt: {}, completion: {}, total: {}",
                    usage.prompt_tokens, usage.completion_tokens, usage.total_tokens
                );
            }
        });

        Ok(ReceiverStream::new(rx))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn has_native_tool_calling(&self) -> bool {
        // OpenAI models support native tool calling
        true
    }

    fn max_tokens(&self) -> u32 {
        self.max_tokens.unwrap_or(32000)
    }

    fn temperature(&self) -> f32 {
        self._temperature.unwrap_or(0.1)
    }
}

fn convert_messages(messages: &[Message]) -> Vec<serde_json::Value> {
    let mut result = Vec::new();
    for msg in messages {
        // Tool result messages: OpenAI expects role "tool" with tool_call_id
        if let Some(ref tool_call_id) = msg.tool_result_id {
            result.push(json!({
                "role": "tool",
                "tool_call_id": tool_call_id,
                "content": msg.content,
            }));
            continue;
        }

        let role = match msg.role {
            MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
        };

        // Assistant messages with tool calls
        if !msg.tool_calls.is_empty() {
            let tool_calls: Vec<serde_json::Value> = msg.tool_calls.iter().map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.input.to_string(),
                    }
                })
            }).collect();

            let mut m = json!({
                "role": role,
                "tool_calls": tool_calls,
            });
            // Include content only if non-empty (OpenAI allows null/absent content
            // on assistant messages that have tool_calls)
            if !msg.content.is_empty() {
                m["content"] = json!(msg.content);
            }
            result.push(m);
            continue;
        }

        // Regular messages
        result.push(json!({
            "role": role,
            "content": msg.text_for_model(),
        }));
    }
    result
}

fn convert_tools(tools: &[Tool]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                }
            })
        })
        .collect()
}

// OpenAI API response structures
#[derive(Debug, Deserialize)]
struct OpenAIResponse {
    choices: Vec<OpenAIChoice>,
    usage: OpenAIUsage,
}

#[derive(Debug, Deserialize)]
struct OpenAIChoice {
    message: OpenAIMessage,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct OpenAIMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAIToolCall>>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct OpenAIToolCall {
    id: String,
    function: OpenAIFunction,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct OpenAIFunction {
    name: String,
    arguments: String,
}

// Streaming tool call accumulator
#[derive(Debug, Default)]
struct OpenAIStreamingToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl OpenAIStreamingToolCall {
    fn to_tool_call(&self) -> Option<ToolCall> {
        let id = self.id.as_ref()?;
        let name = self.name.as_ref()?;

        let args = serde_json::from_str(&self.arguments).unwrap_or(serde_json::Value::Null);

        Some(ToolCall {
            id: id.clone(),
            tool: name.clone(),
            args,
        })
    }
}

#[derive(Debug, Deserialize)]
struct OpenAIUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
    /// Detailed breakdown of prompt tokens including cache info
    #[serde(default)]
    prompt_tokens_details: Option<OpenAIPromptTokensDetails>,
}

#[derive(Debug, Deserialize, Default)]
struct OpenAIPromptTokensDetails {
    /// Tokens retrieved from cache (cache hit)
    #[serde(default)]
    cached_tokens: u32,
}

// Streaming response structures
#[derive(Debug, Deserialize)]
struct OpenAIStreamChunk {
    choices: Vec<OpenAIStreamChoice>,
    usage: Option<OpenAIUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAIStreamChoice {
    delta: OpenAIDelta,
}

#[derive(Debug, Deserialize)]
struct OpenAIDelta {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAIDeltaToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OpenAIDeltaToolCall {
    index: Option<usize>,
    id: Option<String>,
    function: Option<OpenAIDeltaFunction>,
}

#[derive(Debug, Deserialize)]
struct OpenAIDeltaFunction {
    name: Option<String>,
    arguments: Option<String>,
}

#[cfg(test)]
mod tests {
    //! `convert_messages` is the whole of OpenAI's history replay. Before PR #75
    //! it emitted `{role, content}` only, so an assistant tool call came back as
    //! an empty assistant turn and its result as a plain user message: the model
    //! never saw its own calls, and the API rejects a `tool` reply with no
    //! matching `tool_calls`. Every `openai_compatible` provider (OpenRouter,
    //! groq…) shares this function.
    use super::*;
    use crate::MessageToolCall;

    #[test]
    fn user_turn_stamp_is_sent_to_the_model() {
        let mut user = Message::new(MessageRole::User, "is it lunch?".to_string());
        user.sent_stamp = Some("[sent Tue 2 Dec 2026, 7:42pm +11:00]".to_string());
        let out = convert_messages(&[user]);
        assert_eq!(out[0]["content"], "[sent Tue 2 Dec 2026, 7:42pm +11:00]\nis it lunch?");
    }

    fn assistant_call(id: &str, name: &str, input: serde_json::Value, text: &str) -> Message {
        let mut m = Message::new(MessageRole::Assistant, text.to_string());
        m.tool_calls = vec![MessageToolCall { id: id.into(), name: name.into(), input }];
        m
    }

    fn tool_result(id: &str, text: &str) -> Message {
        let mut m = Message::new(MessageRole::User, text.to_string());
        m.tool_result_id = Some(id.into());
        m
    }

    #[test]
    fn assistant_tool_calls_are_replayed_as_openai_function_calls() {
        let msgs = vec![assistant_call("call_1", "shell", json!({"command": "ls"}), "")];
        let out = convert_messages(&msgs);
        assert_eq!(out.len(), 1);
        let calls = out[0]["tool_calls"].as_array().expect("tool_calls missing — call dropped on replay");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "shell");
        // OpenAI wants `arguments` as a JSON STRING, not an object.
        let args = calls[0]["function"]["arguments"].as_str().expect("arguments must be a string");
        assert_eq!(serde_json::from_str::<serde_json::Value>(args).unwrap(), json!({"command": "ls"}));
        assert_eq!(out[0]["role"], "assistant");
    }

    #[test]
    fn empty_content_is_omitted_on_a_tool_call_turn_but_kept_when_present() {
        let out = convert_messages(&[
            assistant_call("call_1", "shell", json!({}), ""),
            assistant_call("call_2", "shell", json!({}), "Let me look."),
        ]);
        assert!(out[0].get("content").is_none(), "empty content should be absent: {}", out[0]);
        assert_eq!(out[1]["content"], "Let me look.");
    }

    #[test]
    fn tool_results_use_the_tool_role_and_answer_their_call_id() {
        let out = convert_messages(&[
            assistant_call("call_9", "shell", json!({}), ""),
            tool_result("call_9", "Tool result: ok"),
        ]);
        assert_eq!(out[1]["role"], "tool", "tool result replayed as {}", out[1]["role"]);
        assert_eq!(out[1]["tool_call_id"], "call_9");
        assert_eq!(out[1]["content"], "Tool result: ok");
    }

    #[test]
    fn plain_messages_serialise_exactly_as_before() {
        let out = convert_messages(&[
            Message::new(MessageRole::System, "sys".into()),
            Message::new(MessageRole::User, "hi".into()),
            Message::new(MessageRole::Assistant, "hello".into()),
        ]);
        assert_eq!(
            serde_json::Value::Array(out),
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
            ])
        );
    }

    fn astra(max_tokens: Option<u32>) -> OpenAIProvider {
        OpenAIProvider::new("k".into(), Some("gpt-6.2-astra".into()), None, max_tokens, None).unwrap()
    }

    fn request(max_tokens: Option<u32>) -> CompletionRequest {
        CompletionRequest {
            messages: vec![Message::new(MessageRole::User, "hi".into())],
            max_tokens,
            temperature: Some(0.1),
            stream: true,
            tools: None,
            disable_thinking: false,
        }
    }

    #[test]
    fn unset_effort_sends_no_reasoning_field() {
        let body = astra(None).responses_body(&request(Some(32000)), true);
        assert!(body.get("reasoning").is_none(), "unset effort must leave the API default: {}", body);
    }

    #[test]
    fn configured_effort_reaches_the_wire() {
        let p = astra(None).with_effort(Some("high".into())).unwrap();
        assert_eq!(p.responses_body(&request(Some(32000)), true)["reasoning"], json!({"effort": "high"}));
        assert_eq!(p.responses_body(&request(None), false)["reasoning"]["effort"], "high", "complete() too");
    }

    #[test]
    fn an_unknown_effort_is_refused_not_dropped() {
        let err = astra(None).with_effort(Some("hihg".into())).err().expect("typo must be refused");
        assert!(err.to_string().contains("Invalid effort 'hihg'"), "{}", err);
        // The API's own list, so a value only SOME models reject reaches the
        // API and comes back as its 400 (Astra refuses 'none').
        assert!(astra(None).with_effort(Some("none".into())).is_ok());
    }

    /// Dhanji 2026-12-04: ask for the model's own maximum. Core always puts a
    /// number in the request (32,000, its budgeting figure); the Responses
    /// path must not send it unless config set max_tokens.
    #[test]
    fn responses_sends_no_output_cap_unless_configured() {
        let body = astra(None).responses_body(&request(Some(32000)), true);
        assert!(body.get("max_output_tokens").is_none(), "unconfigured cap leaked to the wire: {}", body);
        assert_eq!(astra(Some(8000)).responses_body(&request(Some(8000)), true)["max_output_tokens"], 8000);
        // Configured: core's shrunk value (fit check / summary) still wins.
        assert_eq!(astra(Some(8000)).responses_body(&request(Some(5000)), true)["max_output_tokens"], 5000);
    }

    /// /chat/completions (custom base_url) is exactly as before: core's
    /// number is sent as max_completion_tokens, and effort is never sent.
    #[test]
    fn chat_completions_is_untouched_by_effort_and_cap_rules() {
        let p = OpenAIProvider::new("k".into(), Some("m".into()), Some("https://openrouter.ai/api/v1".into()), None, None)
            .unwrap()
            .with_effort(Some("high".into()))
            .unwrap();
        let body = p.create_request_body(&request(None).messages, None, true, Some(32000), None);
        assert_eq!(body["max_completion_tokens"], 32000);
        assert!(body.get("reasoning").is_none() && body.get("reasoning_effort").is_none(), "{}", body);
    }

    /// The path rule, on the provider as registered: official API (the
    /// default base_url) → Responses; any custom base_url (every
    /// `openai_compatible` provider) → /chat/completions, unchanged.
    #[test]
    fn only_the_official_api_takes_the_responses_path() {
        let p = |base: Option<&str>| {
            OpenAIProvider::new("k".into(), Some("gpt-6.2-astra".into()), base.map(String::from), None, None).unwrap()
        };
        assert!(p(None).uses_responses_api(), "default base_url must use /v1/responses");
        assert!(p(Some("https://api.openai.com/v1")).uses_responses_api());
        assert!(!p(Some("https://openrouter.ai/api/v1")).uses_responses_api());
        assert!(!p(Some("http://127.0.0.1:8080/v1")).uses_responses_api());
    }
}

#[cfg(test)]
mod transport_tests {
    use super::transport_url;

    #[test]
    fn openai_base_url_redirects_only_the_official_default() {
        assert_eq!(transport_url(None, None), "https://api.openai.com/v1");
        assert_eq!(transport_url(None, Some(" ".into())), "https://api.openai.com/v1");
        assert_eq!(transport_url(None, Some("http://127.0.0.1:8788/v1/".into())), "http://127.0.0.1:8788/v1");
        assert_eq!(transport_url(Some("https://openrouter.ai/api/v1"), Some("http://127.0.0.1:8788/v1".into())),
                   "https://openrouter.ai/api/v1", "an explicit base_url is never redirected");
    }
}
