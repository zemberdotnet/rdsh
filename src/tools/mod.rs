//! Tool registry and built-in tools.

pub mod ask;
pub mod bash;
pub mod fs;
pub mod jobs;
pub mod search;
pub mod task;
pub mod web;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    agent::EventSink,
    llm::{BoxFuture, ToolSpec},
};

/// Result of one tool call. `content` is exactly what the model sees.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    /// 1-based starting line of an `edit_file` change, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub edit_line: Option<usize>,
    /// Subagent session id spawned by a `task` call, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subagent_session: Option<String>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: false, edit_line: None, subagent_session: None }
    }

    pub fn err(message: impl std::fmt::Display) -> Self {
        Self { content: format!("Error: {message}"), is_error: true, edit_line: None, subagent_session: None }
    }

    pub fn from_result(r: Result<String, String>) -> Self {
        r.map_or_else(Self::err, Self::ok)
    }

    pub fn with_edit_line(mut self, line: usize) -> Self {
        self.edit_line = Some(line);
        self
    }

    pub fn with_subagent_session(mut self, session_id: String) -> Self {
        self.subagent_session = Some(session_id);
        self
    }
}

/// Per-call execution context.
#[derive(Clone)]
pub struct ToolCtx {
    pub cwd: PathBuf,
    /// Cancelled when the user interrupts the turn.
    pub cancel: CancellationToken,
    /// Event sink of the agent running this tool (subagents forward through it).
    pub sink: EventSink,
    pub call_id: String,
    pub bash_timeout: Duration,
    /// Thinking effort of the calling agent's turn.
    pub effort: crate::llm::Effort,
    /// Model override of the calling agent's turn.
    pub model: Option<String>,
}

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    /// Usage rules added to the system prompt of every agent that has this tool.
    fn guidance(&self) -> Option<&'static str> {
        None
    }

    /// Whether this tool may run concurrently with other parallel-safe calls of one response.
    fn parallel_safe(&self) -> bool {
        false
    }

    /// One-line human summary of a call's parsed arguments, before clipping.
    /// `None` falls back to [`summarize`].
    fn summarize(&self, _args: &Value) -> Option<String> {
        None
    }

    fn run<'a>(&'a self, args: Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput>;
}

/// Name-indexed tool set offered to one agent.
#[derive(Clone, Default)]
pub struct Registry {
    tools: Vec<(String, Arc<dyn Tool>)>,
}

impl Registry {
    /// Adds or replaces the tool with the same name.
    pub fn add(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.tools.retain(|(n, _)| *n != name);
        self.tools.push((name, tool));
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|(n, _)| n == name).map(|(_, t)| t)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|(_, t)| t.spec()).collect()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().map(|(n, _)| n.as_str())
    }

    /// System-prompt guidance of the registered tools, in registration order.
    pub fn guidance(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.tools.iter().filter_map(|(_, t)| t.guidance())
    }

    /// One-line human summary of a tool call, asking the registered tool first and falling back
    /// to [`summarize`].
    pub fn summarize(&self, name: &str, arguments: &str) -> String {
        if let Some(tool) = self.get(name)
            && let Ok(args) = serde_json::from_str::<Value>(arguments)
            && let Some(raw) = tool.summarize(&args)
        {
            return clip_summary(&raw);
        }
        summarize(name, arguments)
    }
}

/// File, shell and search tools (everything except `task` and background jobs) on the local host.
pub fn builtin() -> Registry {
    builtin_with_workspace(Arc::new(crate::workspace::LocalWorkspace))
}

/// File, shell and search tools backed by an explicit `Workspace` (local host or `agentvm` microVM).
pub fn builtin_with_workspace(workspace: Arc<dyn crate::workspace::Workspace>) -> Registry {
    let mut r = Registry::default();
    r.add(Arc::new(fs::ReadFile::new(workspace.clone())));
    r.add(Arc::new(fs::WriteFile::new(workspace.clone())));
    r.add(Arc::new(fs::EditFile::new(workspace.clone())));
    r.add(Arc::new(bash::Bash::with_workspace(workspace.clone(), false)));
    r.add(Arc::new(search::Glob::new(workspace.clone())));
    r.add(Arc::new(search::Grep::new(workspace)));
    r
}

/// Resolves a model-supplied path against `cwd`, expanding a leading `~/`.
pub fn resolve_path(cwd: &Path, p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let path = Path::new(p);
    if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) }
}

pub(crate) fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing required string argument `{key}`"))
}

pub(crate) fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(crate) fn opt_u64(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_u64().map(Some).ok_or_else(|| format!("`{key}` must be a non-negative integer")),
        Some(Value::String(s)) => s.parse().map(Some).map_err(|_| format!("`{key}` must be a non-negative integer")),
        Some(_) => Err(format!("`{key}` must be a non-negative integer")),
    }
}

pub(crate) fn opt_bool(args: &Value, key: &str) -> bool {
    match args.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true",
        _ => false,
    }
}

/// One-line human summary of a call, used by headless output and traces.
pub fn summarize(name: &str, arguments: &str) -> String {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let get = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let s = match name {
        "bash" => get("command"),
        "read_file" | "write_file" | "edit_file" => get("path"),
        "glob" => get("pattern"),
        "grep" => {
            let path = get("path");
            if path.is_empty() { get("pattern") } else { format!("{}  in {path}", get("pattern")) }
        }
        "task" => get("description"),
        "ask" => args.get("title").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
            let n = args.pointer("/forms").and_then(Value::as_array).map_or(0, |f| f.iter().map(|f| f["fields"].as_array().map_or(0, Vec::len)).sum());
            format!("{n} question{}", if n == 1 { "" } else { "s" })
        }),
        "web_search" => get("query"),
        "web_fetch" => args.get("urls").and_then(Value::as_array).map_or_else(|| get("url"), |a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")),
        "job_output" | "job_kill" => args.get("id").map(|id| format!("job {id}")).unwrap_or_default(),
        _ => arguments.to_owned(),
    };
    clip_summary(&s)
}

fn clip_summary(s: &str) -> String {
    let first = s.lines().next().unwrap_or("");
    let mut out: String = first.chars().take(120).collect();
    if first.chars().count() > 120 || s.lines().count() > 1 {
        out.push('…');
    }
    out
}

/// Tool-JSON schema helper: an object with the given properties and required keys.
pub(crate) fn schema(props: Value, required: &[&str]) -> Value {
    serde_json::json!({"type": "object", "properties": props, "required": required})
}
