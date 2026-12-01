//! The agent loop: model request → tool calls → tool results → repeat until a final answer.

use std::{path::PathBuf, sync::Arc, time::Duration, time::Instant};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    length::{LengthRouter, Routing},
    title::{self, Titler},
    llm::{Delta, Effort, Message, Provider, Request, ToolCall, ToolSpec, Usage},
    prompt,
    tools::{Registry, ToolCtx, ToolOutput, jobs::Jobs},
    trace::{Trace, TraceEvent},
    util::truncate_middle,
};

/// Observable progress of a turn. Delivered in order through an `EventSink`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentEvent {
    /// A turn began with this user message (always the first event of a turn).
    TurnStarted { text: String },
    /// The session got its short title (written next to its trace).
    Titled { title: String },
    TextDelta(String),
    ReasoningDelta(String),
    /// The model started emitting a call to `name` (arguments still streaming).
    ToolCallStreaming { name: String },
    /// A completed model response (already appended to history).
    Assistant { message: Message, usage: Option<Usage> },
    ToolStart {
        call: ToolCall,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        summary: Option<String>,
    },
    ToolEnd { call_id: String, output: ToolOutput, duration_ms: u64 },
    /// The `task` call `call_id` started a subagent recorded as session `session_id`.
    SubagentStarted { call_id: String, session_id: String, title: String },
    /// An event from the subagent running inside tool call `call_id`.
    Subagent { call_id: String, event: Box<AgentEvent> },
    /// What the response-length router decided for this turn (top-level agent only).
    ResponseLength(Routing),
    /// Background jobs finished mid-turn; `text` is the note the model got.
    JobsNote { text: String },
    /// The `ask` call `call_id` is waiting for the user to answer these forms.
    Question { call_id: String, ask: crate::tools::ask::Ask },
    /// The `ask` call `call_id` got its answer (from any client).
    Answered { call_id: String, answer: crate::tools::ask::Answer },
    /// Non-fatal problem (for example, the trace could not be written).
    Warning(String),
    TurnEnd { cancelled: bool, error: Option<String> },
}

pub type EventSink = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Final state of one user turn.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnOutcome {
    /// Text of the last assistant message.
    pub text: String,
    pub cancelled: bool,
    pub error: Option<String>,
}

pub struct AgentOptions {
    pub provider: Arc<dyn Provider>,
    pub tools: Arc<Registry>,
    pub system_prompt: String,
    /// Model requests per turn before it stops; 0 is unlimited.
    pub max_steps: usize,
    pub cwd: PathBuf,
    pub bash_timeout: Duration,
    pub max_tool_output: usize,
    pub trace: Option<Trace>,
    /// Picks the reply length each turn; `None` for subagents and headless runs.
    pub length: Option<Arc<LengthRouter>>,
    /// Names the session after its first message; `None` for subagents and headless runs.
    pub titler: Option<Arc<Titler>>,
}

pub struct Agent {
    opts: AgentOptions,
    specs: Vec<ToolSpec>,
    history: Vec<Message>,
    pub usage: Usage,
    /// Thinking effort for the next turn's requests; subagents it starts inherit it.
    pub effort: Effort,
    /// Model for the next turn's requests instead of the provider's; subagents inherit it.
    pub model: Option<String>,
    /// The user reads this session in a client that draws ```d3 blocks (`rdsh web`).
    pub diagrams: bool,
    trace_failed: Option<String>,
    /// Background shell jobs; only top-level agents have them.
    jobs: Option<Arc<Jobs>>,
    /// Questions from `ask` waiting for the user; set by a client that can answer them.
    questions: Option<Arc<crate::tools::ask::Questions>>,
    /// Workspace backend (defaults to `LocalWorkspace`, swappable to `AgentVmWorkspace`).
    workspace: Arc<dyn crate::workspace::Workspace>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some(j) = &self.jobs {
            j.kill_all();
        }
    }
}

impl Agent {
    /// Starts a fresh conversation seeded with the system prompt.
    pub fn new(opts: AgentOptions) -> Self {
        let mut agent = Self::bare(opts, Vec::new());
        let system = Message::System { content: agent.opts.system_prompt.clone() };
        agent.push(system);
        agent
    }

    /// Continues a conversation loaded from a trace. Tool calls left without results
    /// (a crash mid-turn) receive synthetic "interrupted" results so the history stays valid.
    pub fn resume(opts: AgentOptions, history: Vec<Message>) -> Self {
        let mut agent = Self::bare(opts, history);
        if let Some(i) = agent.history.iter().rposition(|m| matches!(m, Message::Assistant { .. }))
            && let Message::Assistant { tool_calls, .. } = agent.history[i].clone()
        {
            for call in tool_calls {
                let answered = agent.history[i + 1..]
                    .iter()
                    .any(|m| matches!(m, Message::Tool { call_id, .. } if *call_id == call.id));
                if !answered {
                    agent.push(Message::Tool {
                        call_id: call.id,
                        name: call.name,
                        content: "Error: interrupted before this tool call finished".into(),
                    });
                }
            }
        }
        agent
    }

    /// Starts naming the session in the background, once, if it has a trace and no title yet.
    /// Uses the session's first user message (from history when resumed). Failures leave the
    /// session unnamed; the rail then shows its first message.
    fn name_session(&mut self, input: &str, sink: &EventSink) {
        let (Some(titler), Some(trace)) = (self.opts.titler.take(), self.opts.trace.as_ref()) else { return };
        let path = title::path_for(&trace.path);
        let first = self
            .history
            .iter()
            .find_map(|m| match m {
                Message::User { content } => Some(content.clone()),
                _ => None,
            })
            .unwrap_or_else(|| input.to_owned());
        let sink = sink.clone();
        tokio::spawn(async move {
            if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                return;
            }
            // A failed title leaves the session unnamed; the rail falls back to its first message.
            if let Ok(t) = titler.title(&first).await {
                match tokio::fs::write(&path, format!("{t}\n")).await {
                    Ok(()) => sink(AgentEvent::Titled { title: t }),
                    Err(e) => sink(AgentEvent::Warning(format!("could not save the session title: {e}"))),
                }
            }
        });
    }

    fn bare(opts: AgentOptions, history: Vec<Message>) -> Self {
        let specs = opts.tools.specs();
        Self {
            opts,
            specs,
            history,
            usage: Usage::default(),
            effort: Effort::default(),
            model: None,
            diagrams: false,
            trace_failed: None,
            jobs: None,
            questions: None,
            workspace: Arc::new(crate::workspace::LocalWorkspace),
        }
    }

    /// Attaches an explicit workspace backend (e.g. `AgentVmWorkspace` over `agentvm serve`).
    pub fn enable_workspace(&mut self, workspace: Arc<dyn crate::workspace::Workspace>) {
        self.workspace = workspace;
    }

    /// Attaches background job tracking to this agent (for turn notes and cleanup on drop).
    pub fn enable_jobs(&mut self, jobs: Arc<Jobs>) {
        self.jobs = Some(jobs);
    }

    /// Attaches the interactive question handle owned by this agent's `AskTool`.
    pub fn set_questions(&mut self, questions: Arc<crate::tools::ask::Questions>) {
        self.questions = Some(questions);
    }

    pub fn jobs(&self) -> Option<&Arc<Jobs>> {
        self.jobs.as_ref()
    }

    pub fn questions(&self) -> Option<&Arc<crate::tools::ask::Questions>> {
        self.questions.as_ref()
    }

    pub fn history(&self) -> &[Message] {
        &self.history
    }

    pub fn session_id(&self) -> Option<&str> {
        self.opts.trace.as_ref().map(|t| t.session_id.as_str())
    }

    /// Working directory the agent's tools run in.
    pub fn cwd(&self) -> &std::path::Path {
        &self.opts.cwd
    }

    pub fn model(&self) -> &str {
        self.model.as_deref().unwrap_or_else(|| self.opts.provider.model())
    }

    fn log(&mut self, event: TraceEvent) {
        if self.trace_failed.is_some() {
            return;
        }
        if let Some(t) = &mut self.opts.trace
            && let Err(e) = t.record(event)
        {
            self.trace_failed = Some(format!("trace disabled: {e:#}"));
        }
    }

    fn push(&mut self, m: Message) {
        self.log(TraceEvent::Message { message: m.clone() });
        self.history.push(m);
    }

    fn warn_trace(&mut self, sink: &EventSink) {
        if let Some(w) = self.trace_failed.as_ref().filter(|_| self.opts.trace.is_some()) {
            sink(AgentEvent::Warning(w.clone()));
            // Report once; keep `trace_failed` set so logging stays off.
            self.opts.trace = None;
        }
    }

    fn finish(&mut self, sink: &EventSink, text: String, cancelled: bool, error: Option<String>) -> TurnOutcome {
        if cancelled {
            self.log(TraceEvent::Cancelled);
        }
        if let Some(e) = &error {
            self.log(TraceEvent::Error { message: e.clone() });
        }
        self.warn_trace(sink);
        sink(AgentEvent::TurnEnd { cancelled, error: error.clone() });
        TurnOutcome { text, cancelled, error }
    }

    /// Runs one user turn to completion, cancellation, or error.
    ///
    /// @param input the user message (already including any review comments).
    /// @param sink receives progress events; always ends with `TurnEnd`.
    /// @param cancel interrupts the model request or running tools.
    /// @returns the final assistant text and how the turn ended.
    pub async fn run_turn(&mut self, input: String, sink: EventSink, cancel: CancellationToken) -> TurnOutcome {
        self.turn(input, false, sink, cancel).await
    }

    /// Runs a turn that tells the agent about background jobs that finished while it was idle.
    ///
    /// @returns None, without starting a turn, when no job has news.
    pub async fn run_job_turn(&mut self, sink: EventSink, cancel: CancellationToken) -> Option<TurnOutcome> {
        let jobs = self.jobs.as_ref().filter(|j| j.has_news())?.clone();
        let note = jobs.turn_note().await?;
        Some(self.turn(note, true, sink, cancel).await)
    }

    /// @param jobs_note `input` is a job note from the harness: no title or length routing.
    async fn turn(&mut self, input: String, jobs_note: bool, sink: EventSink, cancel: CancellationToken) -> TurnOutcome {
        sink(AgentEvent::TurnStarted { text: input.clone() });
        self.log(TraceEvent::Turn { model: self.model().to_owned(), effort: self.effort });
        if !jobs_note {
            self.name_session(&input, &sink);
        }
        let context = prompt::runtime_context_for(&self.opts.cwd, self.workspace.platform());
        let latest = self.history.iter().rev().find_map(|m| match m {
            Message::Context { content } => Some(content),
            _ => None,
        });
        if latest != Some(&context) {
            self.push(Message::Context { content: context });
        }
        let directive = match self.opts.length.clone().filter(|_| !jobs_note) {
            Some(router) => {
                let routed = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    r = router.route(&self.history, &input) => Some(r),
                };
                let Some((routing, directive)) = routed else {
                    self.push(Message::User { content: input });
                    return self.finish(&sink, String::new(), true, None);
                };
                if let Routing::Unavailable { reason } = &routing
                    && router.first_failure()
                {
                    sink(AgentEvent::Warning(format!("response length not routed: {reason}")));
                }
                sink(AgentEvent::ResponseLength(routing));
                directive
            }
            None => None,
        };
        self.push(Message::User { content: input });
        if let Some(content) = directive {
            self.push(Message::Directive { content });
        }
        if !jobs_note
            && let Some(content) = prompt::diagrams_note(&self.history, self.diagrams)
        {
            self.push(Message::Directive { content });
        }
        if !jobs_note
            && let Some(jobs) = self.jobs.clone()
            && let Some(content) = jobs.turn_note().await
        {
            self.push(Message::Directive { content });
        }
        let mut last_text = String::new();
        let mut ran_tools = false;
        let max = match self.opts.max_steps {
            0 => usize::MAX,
            n => n,
        };
        for _ in 0..max {
            let delta_sink = |d: Delta| {
                sink(match d {
                    Delta::Text(t) => AgentEvent::TextDelta(t),
                    Delta::Reasoning(t) => AgentEvent::ReasoningDelta(t),
                    Delta::ToolCall { name } => AgentEvent::ToolCallStreaming { name },
                })
            };
            let req = Request {
                messages: &self.history,
                tools: &self.specs,
                effort: self.effort,
                model: self.model.as_deref(),
                cache_key: self.session_id(),
            };
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = self.opts.provider.complete(req, &delta_sink) => Some(r),
            };
            let completion = match result {
                None => return self.finish(&sink, last_text, true, None),
                Some(Err(e)) => return self.finish(&sink, last_text, false, Some(format!("{e:#}"))),
                Some(Ok(c)) => c,
            };
            if let Some(u) = completion.usage {
                self.usage += u;
                self.log(TraceEvent::Usage { usage: u });
            }
            let calls = match &completion.message {
                Message::Assistant { content, tool_calls, .. } => {
                    last_text = content.clone();
                    tool_calls.clone()
                }
                _ => Vec::new(),
            };
            self.push(completion.message.clone());
            self.warn_trace(&sink);
            sink(AgentEvent::Assistant { message: completion.message, usage: completion.usage });
            if calls.is_empty() {
                if ran_tools && self.workspace.is_remote() {
                    if let Some(cp) = self.workspace.take_pending_checkpoint() {
                        self.log(TraceEvent::WorkspaceCheckpoint {
                            branch: cp.branch,
                            snapshot_id: cp.snapshot_id,
                            tier: cp.tier,
                            worker: cp.worker,
                        });
                    }
                    match self
                        .workspace
                        .checkpoint(crate::workspace::CheckpointTier::Source, "turn-end")
                        .await
                    {
                        Ok(Some(cp)) => self.log(TraceEvent::WorkspaceCheckpoint {
                            branch: cp.branch,
                            snapshot_id: cp.snapshot_id,
                            tier: cp.tier,
                            worker: cp.worker,
                        }),
                        Ok(None) => {}
                        Err(e) => sink(AgentEvent::Warning(format!(
                            "workspace checkpoint skipped: {e:#}"
                        ))),
                    }
                }
                return self.finish(&sink, last_text, false, None);
            }
            ran_tools = true;
            let results = self.run_tools(&calls, &sink, &cancel).await;
            if let Some(cp) = self.workspace.take_pending_checkpoint() {
                self.log(TraceEvent::WorkspaceCheckpoint {
                    branch: cp.branch,
                    snapshot_id: cp.snapshot_id,
                    tier: cp.tier,
                    worker: cp.worker,
                });
            }
            for (call, (output, duration_ms)) in calls.into_iter().zip(results) {
                self.log(TraceEvent::ToolMeta { call_id: call.id.clone(), is_error: output.is_error, duration_ms });
                self.push(Message::Tool { call_id: call.id, name: call.name, content: output.content });
            }
            if cancel.is_cancelled() {
                return self.finish(&sink, last_text, true, None);
            }
            if let Some(jobs) = self.jobs.clone()
                && let Some(content) = jobs.finished_note().await
            {
                sink(AgentEvent::JobsNote { text: content.clone() });
                self.push(Message::Directive { content });
            }
        }
        self.finish(&sink, last_text, false, Some(format!("stopped after {max} model requests without a final answer")))
    }

    async fn run_tools(&self, calls: &[ToolCall], sink: &EventSink, cancel: &CancellationToken) -> Vec<(ToolOutput, u64)> {
        let mut out = Vec::with_capacity(calls.len());
        let mut i = 0;
        while i < calls.len() {
            let is_parallel = |c: &ToolCall| self.opts.tools.get(&c.name).is_some_and(|t| t.parallel_safe());
            if is_parallel(&calls[i]) {
                let start = i;
                while i < calls.len() && is_parallel(&calls[i]) {
                    i += 1;
                }
                let batch = &calls[start..i];
                if batch.len() == 1 {
                    out.push(self.run_tool(&batch[0], sink, cancel).await);
                } else {
                    out.extend(futures_util::future::join_all(batch.iter().map(|c| self.run_tool(c, sink, cancel))).await);
                }
            } else {
                out.push(self.run_tool(&calls[i], sink, cancel).await);
                i += 1;
            }
        }
        out
    }

    async fn run_tool(&self, call: &ToolCall, sink: &EventSink, cancel: &CancellationToken) -> (ToolOutput, u64) {
        let summary = Some(self.opts.tools.summarize(&call.name, &call.arguments));
        sink(AgentEvent::ToolStart { call: call.clone(), summary });
        let start = Instant::now();
        let output = if cancel.is_cancelled() {
            ToolOutput::err("interrupted by user before this call ran")
        } else {
            match (self.opts.tools.get(&call.name), parse_args(&call.arguments)) {
                (None, _) => ToolOutput::err(format!(
                    "unknown tool `{}`; available: {}",
                    call.name,
                    self.opts.tools.names().collect::<Vec<_>>().join(", ")
                )),
                (_, Err(e)) => ToolOutput::err(format!("invalid JSON arguments for {}: {e}", call.name)),
                (Some(tool), Ok(args)) => {
                    let ctx = ToolCtx {
                        cwd: self.opts.cwd.clone(),
                        cancel: cancel.clone(),
                        sink: sink.clone(),
                        call_id: call.id.clone(),
                        bash_timeout: self.opts.bash_timeout,
                        effort: self.effort,
                        model: self.model.clone(),
                    };
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => ToolOutput::err("interrupted by user"),
                        out = tool.run(args, &ctx) => out,
                    }
                }
            }
        };
        let output = ToolOutput {
            content: truncate_middle(output.content, self.opts.max_tool_output),
            ..output
        };
        let duration_ms = start.elapsed().as_millis() as u64;
        sink(AgentEvent::ToolEnd { call_id: call.id.clone(), output: output.clone(), duration_ms });
        (output, duration_ms)
    }
}

fn parse_args(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v @ Value::Object(_)) => Ok(v),
        Ok(_) => Err("arguments must be a JSON object".into()),
        Err(e) => Err(e.to_string()),
    }
}
