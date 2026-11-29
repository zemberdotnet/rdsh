//! Provider-neutral chat types and the `Provider` trait.

use std::{collections::VecDeque, future::Future, pin::Pin, sync::Mutex, time::Duration};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One function call requested by the model. `arguments` is the raw JSON text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// A conversation message. This is also the persisted form inside traces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    /// Runtime facts (working directory, platform, date), sent to the model as a user message.
    Context {
        content: String,
    },
    /// A harness note for the turn (the response-length pick), sent after the user's message as
    /// a user message. It is not part of what the user typed.
    Directive {
        content: String,
    },
    Assistant {
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        /// Provider output items sent back verbatim later in the same turn (OpenAI's encrypted
        /// reasoning, which `store: false` requests cannot reference by id).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(test, ts(type = "unknown[]"))]
        replay: Vec<Value>,
    },
    Tool {
        call_id: String,
        name: String,
        content: String,
    },
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Message::User { content: content.into() }
    }

    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Message::Assistant { content: content.into(), reasoning: None, tool_calls, replay: Vec::new() }
    }
}

/// A tool definition offered to the model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Token accounting for one or more requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    #[cfg_attr(test, ts(optional = nullable))]
    pub cached_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, o: Self) {
        self.prompt_tokens += o.prompt_tokens;
        self.completion_tokens += o.completion_tokens;
        self.cached_tokens += o.cached_tokens;
    }
}

/// Incremental output while a completion streams.
#[derive(Clone, Debug, PartialEq)]
pub enum Delta {
    Text(String),
    Reasoning(String),
    ToolCall { name: String },
}

/// A finished model response; `message` is always `Message::Assistant`.
#[derive(Clone, Debug)]
pub struct Completion {
    pub message: Message,
    pub usage: Option<Usage>,
    pub finish_reason: Option<String>,
}

/// How hard the model thinks before answering. DeepSeek takes `Off` as `thinking: disabled`
/// and the others as `reasoning_effort`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Off,
    Low,
    #[default]
    High,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 4] = [Effort::Off, Effort::Low, Effort::High, Effort::Max];

    /// The next level, wrapping from `Max` back to `Off`.
    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }

    pub fn name(self) -> &'static str {
        match self {
            Effort::Off => "off",
            Effort::Low => "low",
            Effort::High => "high",
            Effort::Max => "max",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub effort: Effort,
    /// Model id for this request; `None` uses the provider's own.
    pub model: Option<&'a str>,
    /// Stable id for the conversation (the session id), so providers can reuse cached prefixes.
    pub cache_key: Option<&'a str>,
}

pub type DeltaSink<'a> = &'a (dyn Fn(Delta) + Send + Sync);

/// A chat-completion backend. Dropping the returned future cancels the request.
pub trait Provider: Send + Sync {
    fn model(&self) -> &str;

    /// Runs one completion, reporting streamed output through `on_delta`.
    ///
    /// @param req conversation and tool definitions.
    /// @param on_delta receives text, reasoning and tool-call deltas as they arrive.
    /// @returns the assembled assistant message.
    fn complete<'a>(&'a self, req: Request<'a>, on_delta: DeltaSink<'a>) -> BoxFuture<'a, Result<Completion>>;
}

/// A deterministic provider for tests and demos: replays queued assistant messages and
/// records every request it receives.
#[derive(Default)]
pub struct ScriptedProvider {
    responses: Mutex<VecDeque<Message>>,
    requests: Mutex<Vec<Vec<Message>>>,
    efforts: Mutex<Vec<Effort>>,
    models: Mutex<Vec<Option<String>>>,
    tools: Mutex<Vec<Vec<String>>>,
    delay: Option<Duration>,
}

impl ScriptedProvider {
    pub fn new(responses: impl IntoIterator<Item = Message>) -> Self {
        Self { responses: Mutex::new(responses.into_iter().collect()), ..Default::default() }
    }

    /// Waits `delay` before answering each request (to exercise cancellation and concurrency).
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    pub fn push(&self, m: Message) {
        self.responses.lock().unwrap().push_back(m);
    }

    /// Message lists of every request so far.
    pub fn requests(&self) -> Vec<Vec<Message>> {
        self.requests.lock().unwrap().clone()
    }

    /// Names of the tools offered in every request so far.
    pub fn tool_names(&self) -> Vec<Vec<String>> {
        self.tools.lock().unwrap().clone()
    }

    /// Thinking effort of every request so far.
    pub fn efforts(&self) -> Vec<Effort> {
        self.efforts.lock().unwrap().clone()
    }

    /// Model override of every request so far.
    pub fn models(&self) -> Vec<Option<String>> {
        self.models.lock().unwrap().clone()
    }
}

impl Provider for ScriptedProvider {
    fn model(&self) -> &str {
        "scripted"
    }

    fn complete<'a>(&'a self, req: Request<'a>, on_delta: DeltaSink<'a>) -> BoxFuture<'a, Result<Completion>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(req.messages.to_vec());
            self.efforts.lock().unwrap().push(req.effort);
            self.models.lock().unwrap().push(req.model.map(str::to_owned));
            self.tools.lock().unwrap().push(req.tools.iter().map(|t| t.name.clone()).collect());
            if let Some(d) = self.delay {
                tokio::time::sleep(d).await;
            }
            let message = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow!("scripted provider has no response left"))?;
            if let Message::Assistant { content, tool_calls, .. } = &message {
                if !content.is_empty() {
                    on_delta(Delta::Text(content.clone()));
                }
                for c in tool_calls {
                    on_delta(Delta::ToolCall { name: c.name.clone() });
                }
            }
            Ok(Completion {
                message,
                usage: Some(Usage { prompt_tokens: 10, completion_tokens: 5, cached_tokens: 0 }),
                finish_reason: Some("stop".into()),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_cycles_through_every_level() {
        let seen: Vec<Effort> = std::iter::successors(Some(Effort::Off), |e| Some(e.next())).take(5).collect();
        assert_eq!(seen, [Effort::Off, Effort::Low, Effort::High, Effort::Max, Effort::Off]);
        assert_eq!(Effort::default(), Effort::High);
    }

    #[test]
    fn messages_roundtrip_through_json() {
        let m = Message::assistant("hi", vec![ToolCall { id: "1".into(), name: "x".into(), arguments: "{}".into() }]);
        let s = serde_json::to_string(&m).unwrap();
        assert!(s.contains("\"role\":\"assistant\""));
        assert_eq!(serde_json::from_str::<Message>(&s).unwrap(), m);
    }
}
