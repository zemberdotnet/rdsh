//! DeepSeek (OpenAI-compatible) streaming chat-completions provider.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{StatusCode, header::HeaderMap};
use serde_json::{Value, json};

use crate::{
    auth,
    config::Config,
    http::{self, RequestPolicy, RetryDecision},
    llm::{BoxFuture, Completion, Delta, DeltaSink, Effort, Message, Provider, Request, ToolCall, ToolSpec, Usage},
    providers,
    sse::{self, SseFramer},
};

/// Upper bound on `tool_calls[].index` accepted from a stream, preventing OOM on malformed JSON.
pub const MAX_TOOL_CALLS: usize = 256;

/// Retry policy for DeepSeek and OpenAI-compatible chat-completions endpoints:
/// retries 429 and 5xx honoring `Retry-After`, aborts on all other HTTP statuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeepSeekPolicy;

impl RequestPolicy for DeepSeekPolicy {
    fn classify_response(&self, status: StatusCode, headers: &HeaderMap, body: &str) -> RetryDecision {
        if status.as_u16() == 429 || status.is_server_error() {
            RetryDecision::Retry { after: http::retry_after(headers) }
        } else {
            RetryDecision::Abort(self.http_error(status, body))
        }
    }
}

pub struct DeepSeek {
    client: reqwest::Client,
    base_url: String,
    /// Loaded from the credentials file on first use when the config had none, so a login made
    /// while the hub runs takes effect without a restart.
    api_key: tokio::sync::Mutex<Option<String>>,
    /// The key came from `DEEPSEEK_API_KEY`: never reloaded from disk.
    from_env: bool,
    model: String,
    max_retries: u32,
    idle_timeout: Duration,
}

impl DeepSeek {
    /// Builds a provider from configuration. Missing credentials are tolerated at construction
    /// time and lazily reloaded from disk on first request when not supplied via environment.
    pub fn new(cfg: &Config) -> Result<Self> {
        Ok(Self {
            client: http::shared_client()?,
            base_url: cfg.base_url.trim_end_matches('/').to_owned(),
            api_key: tokio::sync::Mutex::new(cfg.api_key.clone()),
            from_env: cfg.api_key_from_env,
            model: cfg.model.clone(),
            max_retries: cfg.max_retries,
            idle_timeout: Duration::from_secs(cfg.stream_idle_timeout_secs),
        })
    }

    async fn api_key(&self) -> Result<String> {
        let mut key = self.api_key.lock().await;
        if key.is_none() && !self.from_env {
            *key = auth::load()?.deepseek_api_key;
        }
        key.clone().context("no API key: run `rdsh login deepseek` (or set DEEPSEEK_API_KEY)")
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response> {
        let url = format!("{}/chat/completions", self.base_url);
        http::execute(&DeepSeekPolicy, self.max_retries, || async {
            let key = self.api_key().await?;
            Ok(self.client.post(&url).bearer_auth(key).json(body))
        })
        .await
    }
}

impl Provider for DeepSeek {
    fn model(&self) -> &str {
        &self.model
    }

    fn complete<'a>(&'a self, req: Request<'a>, on_delta: DeltaSink<'a>) -> BoxFuture<'a, Result<Completion>> {
        Box::pin(async move {
            let mut body = json!({
                "model": req.model.unwrap_or(&self.model),
                "messages": wire_messages(req.messages),
                "stream": true,
                "stream_options": {"include_usage": true},
            });
            if !req.tools.is_empty() {
                body["tools"] = Value::Array(wire_tools(req.tools));
            }
            apply_effort(&mut body, req.effort);
            let resp = self.send(&body).await?;
            let mut acc = SseAccumulator::default();
            sse::read_response(resp, self.idle_timeout, |data| acc.handle_data(data, on_delta)).await?;
            acc.finish()
        })
    }
}

/// Converts messages to OpenAI chat-completions JSON.
///
/// Reasoning is echoed back only for assistant messages after the latest user message:
/// DeepSeek thinking mode requires it during a tool loop and ignores older reasoning. Those
/// messages always carry the field, empty when the model skipped thinking, since a tool call
/// without it in the current turn is rejected.
pub fn wire_messages(messages: &[Message]) -> Vec<Value> {
    let last_user = messages.iter().rposition(|m| matches!(m, Message::User { .. }));
    messages
        .iter()
        .enumerate()
        .map(|(i, m)| match m {
            Message::System { content } => json!({"role": "system", "content": content}),
            Message::User { content } => json!({"role": "user", "content": content}),
            Message::Context { content } | Message::Directive { content } => {
                json!({"role": "user", "content": content})
            }
            Message::Assistant { content, reasoning, tool_calls, .. } => {
                let mut v = json!({"role": "assistant", "content": content});
                if !tool_calls.is_empty() {
                    v["tool_calls"] = tool_calls
                        .iter()
                        .map(|c| {
                            json!({"id": c.id, "type": "function",
                                   "function": {"name": c.name, "arguments": c.arguments}})
                        })
                        .collect();
                }
                if last_user.is_some_and(|u| i > u) {
                    v["reasoning_content"] = json!(reasoning.as_deref().unwrap_or(""));
                }
                v
            }
            Message::Tool { call_id, content, .. } => {
                json!({"role": "tool", "tool_call_id": call_id, "content": content})
            }
        })
        .collect()
}

/// Converts tool specifications to OpenAI chat-completions JSON.
pub fn wire_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({"type": "function",
                   "function": {"name": t.name, "description": t.description, "parameters": t.parameters}})
        })
        .collect()
}

/// Sets DeepSeek's thinking switch and, when thinking, its effort.
fn apply_effort(body: &mut Value, effort: Effort) {
    match providers::deepseek_effort(effort) {
        None => body["thinking"] = json!({"type": "disabled"}),
        Some(level) => {
            body["thinking"] = json!({"type": "enabled"});
            body["reasoning_effort"] = json!(level);
        }
    }
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

/// Incremental parser for OpenAI-style chat-completions server-sent events.
#[derive(Default)]
pub struct SseAccumulator {
    framer: SseFramer,
    content: String,
    reasoning: String,
    calls: Vec<PartialCall>,
    usage: Option<Usage>,
    finish_reason: Option<String>,
    received: bool,
    pub done: bool,
}

impl SseAccumulator {
    /// Consumes a chunk of bytes, emitting deltas for every complete event line.
    pub fn feed(&mut self, chunk: &[u8], on_delta: DeltaSink<'_>) -> Result<()> {
        let mut framer = std::mem::take(&mut self.framer);
        let res = framer.feed(chunk, |data| self.handle_data(data, on_delta));
        self.framer = framer;
        res?;
        Ok(())
    }

    /// Flushes any trailing buffered line without a terminating `\n` at EOF.
    pub fn flush(&mut self, on_delta: DeltaSink<'_>) -> Result<()> {
        let mut framer = std::mem::take(&mut self.framer);
        let res = framer.finish(|data| self.handle_data(data, on_delta));
        self.framer = framer;
        res?;
        Ok(())
    }

    /// Processes a single framed SSE `data:` payload. Returns `Ok(true)` on `[DONE]`.
    pub fn handle_data(&mut self, data: &str, on_delta: DeltaSink<'_>) -> Result<bool> {
        if data == "[DONE]" {
            self.done = true;
            return Ok(true);
        }
        let v: Value = serde_json::from_str(data).with_context(|| format!("bad stream event: {data}"))?;
        if let Some(err) = v.get("error") {
            bail!("API stream error: {err}");
        }
        self.received = true;
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            self.usage = Some(Usage {
                prompt_tokens: n("prompt_tokens"),
                completion_tokens: n("completion_tokens"),
                cached_tokens: n("prompt_cache_hit_tokens"),
            });
        }
        let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
            return Ok(false);
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(false);
        };
        if let Some(r) = delta.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.reasoning.push_str(r);
            on_delta(Delta::Reasoning(r.to_owned()));
        }
        if let Some(t) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.content.push_str(t);
            on_delta(Delta::Text(t.to_owned()));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for c in calls {
                let index = match c.get("index") {
                    Some(v) => {
                        let i = v.as_u64().with_context(|| format!("invalid tool_calls index: {v}"))?;
                        usize::try_from(i).unwrap_or(usize::MAX)
                    }
                    None => self.calls.len(),
                };
                if index >= MAX_TOOL_CALLS {
                    bail!("tool_calls index {index} exceeds limit ({MAX_TOOL_CALLS})");
                }
                while self.calls.len() <= index {
                    self.calls.push(PartialCall::default());
                }
                let slot = &mut self.calls[index];
                if let Some(id) = c.get("id").and_then(Value::as_str) {
                    slot.id = id.to_owned();
                }
                if let Some(f) = c.get("function") {
                    if let Some(name) = f.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        if slot.name.is_empty() {
                            on_delta(Delta::ToolCall { name: name.to_owned() });
                        }
                        slot.name.push_str(name);
                    }
                    if let Some(a) = f.get("arguments").and_then(Value::as_str) {
                        slot.arguments.push_str(a);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Assembles the final assistant message.
    pub fn finish(self) -> Result<Completion> {
        if !self.received {
            bail!("model stream ended without any data");
        }
        let tool_calls = self
            .calls
            .into_iter()
            .enumerate()
            .filter(|(_, c)| !c.name.is_empty())
            .map(|(i, c)| ToolCall {
                id: if c.id.is_empty() { format!("call_{i}") } else { c.id },
                name: c.name,
                arguments: c.arguments,
            })
            .collect();
        Ok(Completion {
            message: Message::Assistant {
                content: self.content,
                reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
                tool_calls,
                replay: Vec::new(),
            },
            usage: self.usage,
            finish_reason: self.finish_reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn effort_sets_the_thinking_switch() {
        let body = |e| {
            let mut b = json!({});
            apply_effort(&mut b, e);
            b
        };
        assert_eq!(body(Effort::Off), json!({"thinking": {"type": "disabled"}}));
        assert_eq!(body(Effort::Max), json!({"thinking": {"type": "enabled"}, "reasoning_effort": "max"}));
    }

    #[test]
    fn wire_format_includes_tool_calls_and_recent_reasoning() {
        let msgs = vec![
            Message::System { content: "s".into() },
            Message::Assistant { content: "old".into(), reasoning: Some("r0".into()), tool_calls: vec![], replay: vec![] },
            Message::user("u"),
            Message::Assistant {
                content: String::new(),
                reasoning: Some("r1".into()),
                tool_calls: vec![ToolCall { id: "c1".into(), name: "bash".into(), arguments: "{}".into() }],
                replay: vec![],
            },
            Message::Tool { call_id: "c1".into(), name: "bash".into(), content: "ok".into() },
        ];
        let w = wire_messages(&msgs);
        assert!(w[1].get("reasoning_content").is_none());
        assert_eq!(w[3]["reasoning_content"], "r1");
        assert_eq!(w[3]["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(w[4]["tool_call_id"], "c1");
    }

    #[test]
    fn current_turn_messages_always_carry_reasoning() {
        let msgs = vec![
            Message::user("u"),
            Message::assistant("", vec![ToolCall { id: "c1".into(), name: "bash".into(), arguments: "{}".into() }]),
        ];
        assert_eq!(wire_messages(&msgs)[1]["reasoning_content"], "");
    }

    #[test]
    fn accumulates_text_reasoning_tool_calls_and_usage() {
        let deltas = Mutex::new(Vec::new());
        let sink = |d: Delta| deltas.lock().unwrap().push(d);
        let mut acc = SseAccumulator::default();
        let stream = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\r\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"comm\"}}]}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"and\\\":1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"prompt_cache_hit_tokens\":4}}\n",
            "data: [DONE]\n",
        );
        // Split mid-line to exercise buffering.
        let (a, b) = stream.as_bytes().split_at(37);
        acc.feed(a, &sink).unwrap();
        acc.feed(b, &sink).unwrap();
        assert!(acc.done);
        let c = acc.finish().unwrap();
        let Message::Assistant { content, reasoning, tool_calls, .. } = c.message else { panic!() };
        assert_eq!(content, "Hello");
        assert_eq!(reasoning.as_deref(), Some("think"));
        assert_eq!(tool_calls[0].arguments, "{\"command\":1}");
        assert_eq!(c.usage.unwrap().cached_tokens, 4);
        assert_eq!(c.finish_reason.as_deref(), Some("tool_calls"));
        let d = deltas.into_inner().unwrap();
        assert_eq!(d[0], Delta::Reasoning("think".into()));
        assert!(d.contains(&Delta::ToolCall { name: "bash".into() }));
    }

    #[test]
    fn stream_errors_surface() {
        let sink = |_d: Delta| {};
        let mut acc = SseAccumulator::default();
        assert!(acc.feed(b"data: {\"error\":{\"message\":\"boom\"}}\n", &sink).is_err());
        assert!(SseAccumulator::default().finish().is_err());
    }

    #[test]
    fn rejects_unbounded_tool_call_index() {
        let sink = |_d: Delta| {};
        let mut acc = SseAccumulator::default();
        // Index 255 (the highest permitted) succeeds.
        acc.feed(
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":255,\"id\":\"ok\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]}}]}\n",
            &sink,
        )
        .unwrap();

        // Index 256 is rejected.
        let mut acc = SseAccumulator::default();
        let err = acc
            .feed(
                b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":256,\"function\":{\"name\":\"x\"}}]}}]}\n",
                &sink,
            )
            .unwrap_err();
        assert!(err.to_string().contains("exceeds limit"), "{err}");

        // Huge index cannot OOM.
        let mut acc = SseAccumulator::default();
        let err = acc
            .feed(
                b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":999999999,\"function\":{\"name\":\"x\"}}]}}]}\n",
                &sink,
            )
            .unwrap_err();
        assert!(err.to_string().contains("exceeds limit"), "{err}");
    }

    #[test]
    fn flushes_trailing_line_without_newline() {
        let sink = |_d: Delta| {};
        let mut acc = SseAccumulator::default();
        acc.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"tail\"}}]}", &sink).unwrap();
        acc.flush(&sink).unwrap();
        let c = acc.finish().unwrap();
        let Message::Assistant { content, .. } = c.message else { panic!() };
        assert_eq!(content, "tail");
    }

    #[test]
    fn deepseek_policy_classifies_responses() {
        let mut h = HeaderMap::new();
        h.insert("retry-after", HeaderValue::from_static("4"));

        assert!(matches!(
            DeepSeekPolicy.classify_response(StatusCode::TOO_MANY_REQUESTS, &h, "slow"),
            RetryDecision::Retry { after: Some(d) } if d == Duration::from_secs(4)
        ));
        assert!(matches!(
            DeepSeekPolicy.classify_response(StatusCode::BAD_GATEWAY, &HeaderMap::new(), "bad gw"),
            RetryDecision::Retry { after: None }
        ));
        assert!(matches!(
            DeepSeekPolicy.classify_response(StatusCode::UNAUTHORIZED, &HeaderMap::new(), "bad key"),
            RetryDecision::Abort(_)
        ));
        assert!(matches!(
            DeepSeekPolicy.classify_response(StatusCode::BAD_REQUEST, &HeaderMap::new(), "invalid"),
            RetryDecision::Abort(_)
        ));
    }
}
