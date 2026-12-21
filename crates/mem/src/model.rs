//! The model layer. One model by default; providers are pluggable behind the
//! `Model` trait (see "Models are pluggable" in the spec). The core ships the
//! Ollama-compatible HTTP client; more providers are additive.
//!
//! The chat REPL talks to a `Model`, never a concrete client — so prompts and
//! responses become memory records regardless of which provider answered.

use crate::config::ModelConfig;
use serde::{Deserialize, Serialize};

/// A tool the worker may call. `parameters` is a JSON Schema object describing
/// the arguments. This is the transport-neutral shape; providers translate it.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// One structured tool invocation the model emitted. Arguments arrive as JSON
/// (an object, or a JSON-encoded string from sloppier models) — the executor
/// coerces them. We never regex-parse prose: the action is data.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolCall {
    #[serde(default)]
    pub id: String,
    pub function: ToolCallFunction,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolCallFunction {
    pub name: String,
    pub arguments: serde_json::Value,
}

/// One turn in a tool-using conversation. Serializes straight into Ollama's
/// `/api/chat` message shape; empty/absent fields are skipped so user and
/// system turns stay clean.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            ..Default::default()
        }
    }
}

/// The model contract. One method the REPL calls, plus the model's name (for
/// provenance on the records it produces).
pub trait Model {
    fn complete(&self, prompt: &str) -> anyhow::Result<String>;
    fn name(&self) -> &str;

    /// Like `complete`, but invokes `on_token` with each fragment as it streams
    /// in, for live display. Returns the full accumulated text (identical to
    /// `complete`). The default is non-streaming: it emits the whole answer as a
    /// single fragment, so providers that can't stream still satisfy callers.
    fn complete_streaming(
        &self,
        prompt: &str,
        on_token: &mut dyn FnMut(&str),
    ) -> anyhow::Result<String> {
        let answer = self.complete(prompt)?;
        on_token(&answer);
        Ok(answer)
    }

    /// Multimodal completion accepting base64-encoded image payloads alongside
    /// the prompt (used for local vision compression on resident desks).
    fn complete_with_images(&self, prompt: &str, images: &[String]) -> anyhow::Result<String> {
        if images.is_empty() {
            self.complete(prompt)
        } else {
            anyhow::bail!(
                "model provider for {} does not support image inputs",
                self.name()
            )
        }
    }

    /// One round of a tool-using conversation: given the messages so far and the
    /// tools the model may call, return the assistant's reply (its text plus any
    /// structured tool calls). The worker handoff drives this in a loop. The
    /// default declines, so providers without tool support fail loudly rather
    /// than silently dropping the worker's work.
    fn chat(&self, _messages: &[ChatMessage], _tools: &[ToolDef]) -> anyhow::Result<ChatMessage> {
        anyhow::bail!("this model provider does not support tool-calling chat")
    }
}

/// Build the configured model for a role. Dispatches on `provider`:
/// `"ollama"`, `"anthropic"`, `"openai"`, or `"openai-compatible"`.
pub fn build(cfg: &ModelConfig) -> anyhow::Result<Box<dyn Model>> {
    match cfg.provider.as_str() {
        "ollama" => Ok(Box::new(OllamaModel::from_config(cfg))),
        "anthropic" => Ok(Box::new(AnthropicModel::from_config(cfg))),
        "openai" => Ok(Box::new(OpenAiCompatModel::from_config(cfg, true))),
        "openai-compatible" => Ok(Box::new(OpenAiCompatModel::from_config(cfg, false))),
        other => anyhow::bail!("unknown model provider: {other:?}"),
    }
}

/// Forward the contract through a boxed trait object so callers (the REPL) can
/// stay provider-agnostic.
impl Model for Box<dyn Model> {
    fn complete(&self, prompt: &str) -> anyhow::Result<String> {
        (**self).complete(prompt)
    }
    fn name(&self) -> &str {
        (**self).name()
    }
    fn complete_streaming(
        &self,
        prompt: &str,
        on_token: &mut dyn FnMut(&str),
    ) -> anyhow::Result<String> {
        (**self).complete_streaming(prompt, on_token)
    }
    fn complete_with_images(&self, prompt: &str, images: &[String]) -> anyhow::Result<String> {
        (**self).complete_with_images(prompt, images)
    }
    fn chat(&self, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<ChatMessage> {
        (**self).chat(messages, tools)
    }
}

/// The always-compiled provider: an Ollama-compatible `/api/generate` client.
pub struct OllamaModel {
    host: String,
    name: String,
}

impl OllamaModel {
    pub fn from_config(cfg: &ModelConfig) -> Self {
        Self {
            host: cfg.host.clone(),
            name: cfg.name.clone(),
        }
    }

    /// The generation endpoint, consumed as a stream.
    fn generate_url(&self) -> String {
        format!("{}/api/generate", self.host.trim_end_matches('/'))
    }

    /// The chat endpoint, used for tool-calling turns.
    fn chat_url(&self) -> String {
        format!("{}/api/chat", self.host.trim_end_matches('/'))
    }

    /// The request body for one tool-using chat turn (pure). Non-streaming: a
    /// turn ends with either a full file written via a tool call or a final
    /// summary, and the worker loop already reports progress per tool call, so
    /// there is nothing to stream token-by-token here.
    fn chat_body(&self, messages: &[ChatMessage], tools: &[ToolDef]) -> serde_json::Value {
        let tools: Vec<serde_json::Value> = tools
            .iter()
            .map(|tool| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    },
                })
            })
            .collect();
        serde_json::json!({
            "model": self.name,
            "messages": messages,
            "tools": tools,
            "stream": false,
        })
    }

    /// The request body for a streaming completion (pure). Streaming keeps the
    /// connection active chunk-by-chunk, so a long local generation isn't a
    /// single silent wait that the client's default timeout would cut off.
    fn request_body(&self, prompt: &str) -> serde_json::Value {
        serde_json::json!({
            "model": self.name,
            "prompt": prompt,
            "stream": true,
        })
    }
}

impl Model for OllamaModel {
    fn complete(&self, prompt: &str) -> anyhow::Result<String> {
        self.complete_streaming(prompt, &mut |_| {})
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn complete_streaming(
        &self,
        prompt: &str,
        on_token: &mut dyn FnMut(&str),
    ) -> anyhow::Result<String> {
        // The blocking client's default request timeout would cut a long
        // generation off mid-answer (a short "hello" fits inside it; a "build a
        // whole app" plan does not). Set a generous cap and stream the response,
        // surfacing each fragment to `on_token` as it arrives.
        let response = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(1800))
            .build()
            .map_err(|e| anyhow::anyhow!("model client build failed: {e}"))?
            .post(self.generate_url())
            .json(&self.request_body(prompt))
            .send()
            .map_err(|e| anyhow::anyhow!("model request failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().unwrap_or_default();
            anyhow::bail!("model request failed with {status}: {body}");
        }
        read_stream(std::io::BufReader::new(response), on_token)
    }

    fn complete_with_images(&self, prompt: &str, images: &[String]) -> anyhow::Result<String> {
        if images.is_empty() {
            return self.complete(prompt);
        }
        let body = serde_json::json!({
            "model": self.name,
            "prompt": prompt,
            "images": images,
            "stream": true,
        });
        let response = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(1800))
            .build()
            .map_err(|e| anyhow::anyhow!("model client build failed: {e}"))?
            .post(self.generate_url())
            .json(&body)
            .send()
            .map_err(|e| anyhow::anyhow!("model request failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().unwrap_or_default();
            anyhow::bail!("model request failed with {status}: {body}");
        }
        read_stream(std::io::BufReader::new(response), &mut |_| {})
    }

    fn chat(&self, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<ChatMessage> {
        let response = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(1800))
            .build()
            .map_err(|e| anyhow::anyhow!("model client build failed: {e}"))?
            .post(self.chat_url())
            .json(&self.chat_body(messages, tools))
            .send()
            .map_err(|e| anyhow::anyhow!("model request failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().unwrap_or_default();
            anyhow::bail!("model request failed with {status}: {body}");
        }
        let body = response
            .text()
            .map_err(|e| anyhow::anyhow!("model response read failed: {e}"))?;
        parse_chat_response(&body)
    }
}

/// Ollama's non-streaming `/api/chat` reply: one JSON object carrying the
/// assistant `message`, or an `error`.
#[derive(Deserialize)]
struct ChatResponse {
    #[serde(default)]
    message: Option<ChatMessage>,
    #[serde(default)]
    error: Option<String>,
}

/// Parse one `/api/chat` response body into the assistant turn (pure, so it is
/// unit tested without a socket).
fn parse_chat_response(body: &str) -> anyhow::Result<ChatMessage> {
    let parsed: ChatResponse =
        serde_json::from_str(body).map_err(|e| anyhow::anyhow!("chat response parse: {e}"))?;
    if let Some(err) = parsed.error {
        anyhow::bail!("model chat error: {err}");
    }
    parsed
        .message
        .ok_or_else(|| anyhow::anyhow!("chat response had no message"))
}

/// One streamed chunk of Ollama's `/api/generate` response. Each line is one of
/// these: a `response` fragment plus `done`, or an `error` if generation fails.
#[derive(Deserialize)]
struct GenChunk {
    #[serde(default)]
    response: String,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    error: Option<String>,
}

/// Parse one streamed chunk line (pure).
fn parse_chunk(line: &str) -> anyhow::Result<GenChunk> {
    serde_json::from_str(line).map_err(|e| anyhow::anyhow!("model chunk parse: {e}"))
}

/// Accumulate a streamed `/api/generate` response: one JSON object per line,
/// each carrying a `response` fragment, until `done` (or the stream ends).
/// `on_token` sees each fragment as it arrives (for live display); the returned
/// string is the clean accumulation, with no display-only characters. A
/// mid-stream `error` chunk aborts. Pure over any `BufRead`, so it is unit
/// tested without a socket.
fn read_stream<R: std::io::BufRead>(
    reader: R,
    on_token: &mut dyn FnMut(&str),
) -> anyhow::Result<String> {
    let mut out = String::new();
    for line in reader.lines() {
        let line = line.map_err(|e| anyhow::anyhow!("model stream read failed: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let chunk = parse_chunk(&line)?;
        if let Some(err) = chunk.error {
            anyhow::bail!("model stream error: {err}");
        }
        on_token(&chunk.response);
        out.push_str(&chunk.response);
        if chunk.done {
            break;
        }
    }
    Ok(out)
}

const DEFAULT_ANTHROPIC_HOST: &str = "https://api.anthropic.com";
const DEFAULT_OPENAI_HOST: &str = "https://api.openai.com/v1";

fn read_nonempty_env(var_name: &str) -> anyhow::Result<String> {
    let val = std::env::var(var_name)
        .map_err(|_| anyhow::anyhow!("missing API key environment variable: {var_name}"))?;
    if val.trim().is_empty() {
        anyhow::bail!("empty API key environment variable: {var_name}");
    }
    Ok(val)
}

/// Anthropic Messages API client (`provider = "anthropic"`), intended primarily
/// for a cloud `concierge` planner paired with a local `worker`.
pub struct AnthropicModel {
    host: String,
    name: String,
    api_key_env: String,
}

impl AnthropicModel {
    pub fn from_config(cfg: &ModelConfig) -> Self {
        let host = if cfg.host.trim().is_empty() || cfg.host == "http://localhost:11434" {
            DEFAULT_ANTHROPIC_HOST.to_string()
        } else {
            cfg.host.trim_end_matches('/').to_string()
        };
        let api_key_env = cfg
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("ANTHROPIC_API_KEY")
            .to_string();
        Self {
            host,
            name: cfg.name.clone(),
            api_key_env,
        }
    }

    fn messages_url(&self) -> String {
        format!("{}/v1/messages", self.host.trim_end_matches('/'))
    }
}

impl Model for AnthropicModel {
    fn complete(&self, prompt: &str) -> anyhow::Result<String> {
        let key = read_nonempty_env(&self.api_key_env)?;
        let body = serde_json::json!({
            "model": self.name,
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": prompt}],
        });
        let response = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|e| anyhow::anyhow!("anthropic client build failed: {e}"))?
            .post(self.messages_url())
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .map_err(|e| anyhow::anyhow!("anthropic request failed: {e}"))?;
        let status = response.status();
        let raw = response.text().unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("anthropic request failed with {status}: {raw}");
        }
        parse_anthropic_complete(&raw)
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn chat(&self, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<ChatMessage> {
        let key = read_nonempty_env(&self.api_key_env)?;
        let api_messages: Vec<serde_json::Value> = messages
            .iter()
            .map(|m| {
                serde_json::json!({
                    "role": if m.role == "system" { "user" } else { m.role.as_str() },
                    "content": m.content,
                })
            })
            .collect();
        let api_tools: Vec<serde_json::Value> = tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();
        let body = serde_json::json!({
            "model": self.name,
            "max_tokens": 4096,
            "messages": api_messages,
            "tools": api_tools,
        });
        let response = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|e| anyhow::anyhow!("anthropic client build failed: {e}"))?
            .post(self.messages_url())
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .map_err(|e| anyhow::anyhow!("anthropic request failed: {e}"))?;
        let status = response.status();
        let raw = response.text().unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("anthropic request failed with {status}: {raw}");
        }
        parse_anthropic_chat(&raw)
    }
}

fn parse_anthropic_complete(raw: &str) -> anyhow::Result<String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("anthropic response parse: {e}"))?;
    let mut out = String::new();
    if let Some(arr) = val.get("content").and_then(|v| v.as_array()) {
        for block in arr {
            if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    out.push_str(text);
                }
            }
        }
    }
    Ok(out)
}

fn parse_anthropic_chat(raw: &str) -> anyhow::Result<ChatMessage> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("anthropic chat parse: {e}"))?;
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    if let Some(arr) = val.get("content").and_then(|v| v.as_array()) {
        for block in arr {
            match block.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                        content.push_str(text);
                    }
                }
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let name = block
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let arguments = block
                        .get("input")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    if !name.is_empty() {
                        tool_calls.push(ToolCall {
                            id,
                            function: ToolCallFunction { name, arguments },
                        });
                    }
                }
                _ => {}
            }
        }
    }
    Ok(ChatMessage {
        role: "assistant".to_string(),
        content,
        tool_calls,
        tool_name: None,
    })
}

/// OpenAI / OpenAI-compatible Chat Completions client
/// (`provider = "openai" | "openai-compatible"`).
pub struct OpenAiCompatModel {
    host: String,
    name: String,
    api_key_env: Option<String>,
    require_key: bool,
}

impl OpenAiCompatModel {
    pub fn from_config(cfg: &ModelConfig, require_key: bool) -> Self {
        let host = if cfg.host.trim().is_empty()
            || (require_key && cfg.host == "http://localhost:11434")
        {
            DEFAULT_OPENAI_HOST.to_string()
        } else {
            cfg.host.trim_end_matches('/').to_string()
        };
        let env_name = cfg
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| require_key.then(|| "OPENAI_API_KEY".to_string()));
        Self {
            host,
            name: cfg.name.clone(),
            api_key_env: env_name,
            require_key,
        }
    }

    fn chat_completions_url(&self) -> String {
        format!("{}/chat/completions", self.host.trim_end_matches('/'))
    }

    fn bearer_key(&self) -> anyhow::Result<Option<String>> {
        match &self.api_key_env {
            Some(var) if self.require_key => read_nonempty_env(var).map(Some),
            Some(var) => Ok(std::env::var(var).ok().filter(|v| !v.trim().is_empty())),
            None => Ok(None),
        }
    }
}

impl Model for OpenAiCompatModel {
    fn complete(&self, prompt: &str) -> anyhow::Result<String> {
        let msg = self.chat(&[ChatMessage::new("user", prompt)], &[])?;
        Ok(msg.content)
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn chat(&self, messages: &[ChatMessage], tools: &[ToolDef]) -> anyhow::Result<ChatMessage> {
        let mut body = serde_json::json!({
            "model": self.name,
            "messages": messages,
        });
        if !tools.is_empty() {
            let api_tools: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            body["tools"] = serde_json::Value::Array(api_tools);
        }
        let mut req = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|e| anyhow::anyhow!("openai client build failed: {e}"))?
            .post(self.chat_completions_url())
            .json(&body);
        if let Some(key) = self.bearer_key()? {
            req = req.bearer_auth(key);
        }
        let response = req
            .send()
            .map_err(|e| anyhow::anyhow!("openai request failed: {e}"))?;
        let status = response.status();
        let raw = response.text().unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("openai request failed with {status}: {raw}");
        }
        parse_openai_chat(&raw)
    }
}

fn parse_openai_chat(raw: &str) -> anyhow::Result<ChatMessage> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("openai response parse: {e}"))?;
    let msg = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .ok_or_else(|| anyhow::anyhow!("openai response missing choices[0].message"))?;
    let content = msg
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or_default()
        .to_string();
    let tool_calls: Vec<ToolCall> = msg
        .get("tool_calls")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    Ok(ChatMessage {
        role: "assistant".to_string(),
        content,
        tool_calls,
        tool_name: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    fn ollama(host: &str, name: &str) -> OllamaModel {
        OllamaModel::from_config(&ModelConfig {
            host: host.to_string(),
            name: name.to_string(),
            ..Default::default()
        })
    }

    #[test]
    fn build_dispatches_supported_providers_and_rejects_unknown() {
        for provider in ["ollama", "anthropic", "openai", "openai-compatible"] {
            let cfg = ModelConfig {
                provider: provider.to_string(),
                ..Default::default()
            };
            assert!(build(&cfg).is_ok(), "{provider} should build");
        }
        let bad = ModelConfig {
            provider: "nope".to_string(),
            ..Default::default()
        };
        assert!(build(&bad).is_err());
    }

    #[test]
    fn anthropic_errors_clearly_when_key_env_is_missing() {
        let model = AnthropicModel::from_config(&ModelConfig {
            provider: "anthropic".to_string(),
            host: "http://127.0.0.1:9".to_string(),
            name: "claude-sonnet".to_string(),
            api_key_env: Some("CONCIERGE_TEST_MISSING_ANTHROPIC_XYZ".to_string()),
        });
        let err = model.complete("hi").unwrap_err().to_string();
        assert!(err.contains("CONCIERGE_TEST_MISSING_ANTHROPIC_XYZ"));
    }

    #[test]
    fn anthropic_complete_sends_headers_and_parses_content_and_tool_use() {
        let (host, request) = serve_once(
            200,
            r#"{"content":[{"type":"text","text":"Plan "},{"type":"text","text":"ready"}]}"#,
        );
        let env_var = "CONCIERGE_TEST_ANTHROPIC_KEY_UNIT";
        unsafe { std::env::set_var(env_var, "sk-ant-test-123") };
        let model = build(&ModelConfig {
            provider: "anthropic".to_string(),
            host,
            name: "claude-sonnet".to_string(),
            api_key_env: Some(env_var.to_string()),
        })
        .unwrap();
        let reply = model.complete("write plan").unwrap();
        unsafe { std::env::remove_var(env_var) };
        assert_eq!(reply, "Plan ready");
        let req = request.join().unwrap();
        assert!(req.starts_with("POST /v1/messages HTTP/1.1"));
        assert!(
            req.to_ascii_lowercase()
                .contains("x-api-key: sk-ant-test-123")
        );
        assert!(
            req.to_ascii_lowercase()
                .contains("anthropic-version: 2023-06-01")
        );

        let parsed = parse_anthropic_chat(
            r#"{"content":[{"type":"text","text":"Checking"},{"type":"tool_use","id":"t1","name":"write_file","input":{"path":"a.rs"}}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.content, "Checking");
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].function.name, "write_file");
    }

    #[test]
    fn openai_compat_complete_sends_bearer_and_parses_choice() {
        let (host, request) = serve_once(
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"openai plan ok"}}]}"#,
        );
        let env_var = "CONCIERGE_TEST_OPENAI_KEY_UNIT";
        unsafe { std::env::set_var(env_var, "sk-openai-test-456") };
        let model = build(&ModelConfig {
            provider: "openai".to_string(),
            host,
            name: "gpt-planner".to_string(),
            api_key_env: Some(env_var.to_string()),
        })
        .unwrap();
        let reply = model.complete("hello").unwrap();
        unsafe { std::env::remove_var(env_var) };
        assert_eq!(reply, "openai plan ok");
        let req = request.join().unwrap();
        assert!(req.starts_with("POST /chat/completions HTTP/1.1"));
        assert!(req.contains("Bearer sk-openai-test-456"));
    }

    #[test]
    fn ollama_complete_with_images_includes_images_array() {
        let (host, request) = serve_once(200, "{\"response\":\"screenshot ok\",\"done\":true}\n");
        let model = ollama(&host, "gemma4:e4b-mlx");
        let got = model
            .complete_with_images("summarize", &["QUJD".to_string()])
            .unwrap();
        assert_eq!(got, "screenshot ok");
        let req = request.join().unwrap();
        assert!(req.contains(r#""images":["QUJD"]"#));
    }

    #[test]
    fn name_reports_the_configured_model() {
        assert_eq!(ollama("http://x", "llama3.2").name(), "llama3.2");
    }

    #[test]
    fn generate_url_trims_trailing_slash() {
        assert_eq!(
            ollama("http://localhost:11434/", "m").generate_url(),
            "http://localhost:11434/api/generate"
        );
    }

    #[test]
    fn request_body_streams_with_model_and_prompt() {
        let body = ollama("http://x", "llama3.2").request_body("hello");
        assert_eq!(body["model"], "llama3.2");
        assert_eq!(body["prompt"], "hello");
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn parse_chunk_extracts_response_and_done() {
        let mid = parse_chunk(r#"{"response":"hi","done":false}"#).unwrap();
        assert_eq!(mid.response, "hi");
        assert!(!mid.done);
        let last = parse_chunk(r#"{"response":"","done":true}"#).unwrap();
        assert!(last.done);
    }

    #[test]
    fn parse_chunk_errors_on_garbage() {
        assert!(parse_chunk("not json").is_err());
    }

    #[test]
    fn read_stream_accumulates_until_done() {
        let body = "{\"response\":\"Hello\",\"done\":false}\n\
                    {\"response\":\", world\",\"done\":true}\n\
                    {\"response\":\"IGNORED\",\"done\":false}\n";
        let got = read_stream(std::io::Cursor::new(body.as_bytes()), &mut |_| {}).unwrap();
        assert_eq!(
            got, "Hello, world",
            "stops at done, ignores trailing chunks"
        );
    }

    #[test]
    fn read_stream_emits_each_fragment_live_to_the_callback() {
        let body = "{\"response\":\"Hel\",\"done\":false}\n\
                    {\"response\":\"lo\",\"done\":true}\n";
        let mut seen = Vec::new();
        let got = read_stream(std::io::Cursor::new(body.as_bytes()), &mut |tok| {
            seen.push(tok.to_string())
        })
        .unwrap();
        assert_eq!(seen, vec!["Hel", "lo"], "callback sees fragments in order");
        assert_eq!(got, "Hello", "return value is the clean accumulation");
    }

    #[test]
    fn read_stream_tolerates_blanks_and_eof_without_done() {
        let body = "{\"response\":\"a\",\"done\":false}\n\n{\"response\":\"b\",\"done\":false}\n";
        let got = read_stream(std::io::Cursor::new(body.as_bytes()), &mut |_| {}).unwrap();
        assert_eq!(got, "ab", "EOF without explicit done returns what arrived");
    }

    #[test]
    fn read_stream_surfaces_a_mid_stream_error() {
        let body = "{\"error\":\"model not found\"}\n";
        let err = read_stream(std::io::Cursor::new(body.as_bytes()), &mut |_| {})
            .unwrap_err()
            .to_string();
        assert!(err.contains("model not found"), "got: {err}");
    }

    #[test]
    fn complete_posts_to_the_configured_model_and_accumulates_the_stream() {
        let (host, request) = serve_once(
            200,
            "{\"response\":\"do\",\"done\":false}\n{\"response\":\"ne\",\"done\":true}\n",
        );
        let model = ollama(&host, "local-model");

        assert_eq!(model.complete("hello").unwrap(), "done");

        let request = request.join().unwrap();
        assert!(request.starts_with("POST /api/generate HTTP/1.1"));
        assert!(request.contains(r#""model":"local-model""#));
        assert!(request.contains(r#""prompt":"hello""#));
        assert!(request.contains(r#""stream":true"#));
    }

    #[test]
    fn chat_body_carries_messages_and_wraps_tools_as_functions() {
        let body = ollama("http://x", "worker").chat_body(
            &[ChatMessage::new("user", "build it")],
            &[ToolDef {
                name: "write_file".into(),
                description: "write a file".into(),
                parameters: serde_json::json!({"type": "object"}),
            }],
        );
        assert_eq!(body["model"], "worker");
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "build it");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "write_file");
    }

    #[test]
    fn parse_chat_response_extracts_content_and_tool_calls() {
        let msg = parse_chat_response(
            r#"{"message":{"role":"assistant","content":"ok","tool_calls":[{"function":{"name":"write_file","arguments":{"path":"a.txt","content":"hi"}}}]}}"#,
        )
        .unwrap();
        assert_eq!(msg.content, "ok");
        assert_eq!(msg.tool_calls.len(), 1);
        assert_eq!(msg.tool_calls[0].function.name, "write_file");
        assert_eq!(msg.tool_calls[0].function.arguments["path"], "a.txt");
    }

    #[test]
    fn parse_chat_response_with_no_tool_calls_is_a_plain_reply() {
        let msg =
            parse_chat_response(r#"{"message":{"role":"assistant","content":"done"}}"#).unwrap();
        assert_eq!(msg.content, "done");
        assert!(msg.tool_calls.is_empty());
    }

    #[test]
    fn parse_chat_response_surfaces_an_error() {
        let err = parse_chat_response(r#"{"error":"model not found"}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("model not found"), "got: {err}");
    }

    #[test]
    fn complete_errors_on_http_failure() {
        let (host, request) = serve_once(500, r#"{"error":"no model"}"#);
        let model = ollama(&host, "local-model");

        let err = model.complete("hello").unwrap_err().to_string();
        assert!(err.contains("500"));
        assert!(err.contains("no model"));
        request.join().unwrap();
    }

    fn serve_once(status: u16, body: &'static str) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();

            let mut request = Vec::new();
            let mut buf = [0; 1024];
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
                if request_is_complete(&request) {
                    break;
                }
            }

            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });
        (host, handle)
    }

    fn request_is_complete(request: &[u8]) -> bool {
        let Ok(text) = std::str::from_utf8(request) else {
            return false;
        };
        let Some(headers_end) = text.find("\r\n\r\n").map(|i| i + 4) else {
            return false;
        };
        let content_len = text[..headers_end]
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(key, value)| {
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        request.len() >= headers_end + content_len
    }
}
