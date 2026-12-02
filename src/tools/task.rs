//! `task`: delegate work to a subagent with its own context window and trace.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicUsize, atomic::Ordering},
    time::Duration,
};

use serde_json::{Value, json};

use super::{Registry, Tool, ToolCtx, ToolOutput, opt_str, schema, str_arg};
use crate::{
    agent::{Agent, AgentEvent, AgentOptions, EventSink},
    llm::{BoxFuture, Provider, ToolSpec},
    prompt,
    trace::Trace,
};

pub struct Task {
    pub provider: Arc<dyn Provider>,
    /// Subagent tools; excludes `task`, so delegation is one level deep.
    pub tools: Arc<Registry>,
    pub max_steps: usize,
    pub bash_timeout: Duration,
    pub max_tool_output: usize,
    /// When set, each subagent writes `<parent>-sub<N>.jsonl` here.
    pub trace_dir: Option<PathBuf>,
    pub parent_session: String,
    counter: AtomicUsize,
}

impl Task {
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<Registry>,
        max_steps: usize,
        bash_timeout: Duration,
        max_tool_output: usize,
        trace_dir: Option<PathBuf>,
        parent_session: String,
    ) -> Self {
        let counter = AtomicUsize::new(trace_dir.as_deref().map_or(0, |d| highest_sub(d, &parent_session)));
        Self { provider, tools, max_steps, bash_timeout, max_tool_output, trace_dir, parent_session, counter }
    }
}

/// Highest `N` among existing `<parent>-sub<N>.jsonl` traces, so a resumed session keeps
/// numbering after its earlier subagents instead of colliding with them.
fn highest_sub(dir: &Path, parent: &str) -> usize {
    let prefix = format!("{parent}-sub");
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_prefix(&prefix)?.strip_suffix(".jsonl")?.parse::<usize>().ok()
        })
        .max()
        .unwrap_or(0)
}

impl Tool for Task {
    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Use task only for genuinely self-contained research or strictly disjoint subtasks (separate files or directories with no shared edits). Do not fan out across cross-cutting changes or before core interfaces and contracts are established. Give each subagent complete instructions, then review its changes and run the relevant tests.",
        )
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task".into(),
            description: "Delegate a self-contained research task or strictly disjoint subtask to a subagent that has \
                          the file, shell and search tools but not your conversation. Avoid delegating cross-cutting \
                          edits or work that depends on unsettled interfaces. Give complete instructions and say what \
                          to report back. Returns the subagent's final answer."
                .into(),
            parameters: schema(
                json!({
                    "description": {"type": "string", "description": "3-6 word label shown to the user"},
                    "prompt": {"type": "string", "description": "Full instructions for the subagent"}
                }),
                &["description", "prompt"],
            ),
        }
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        args.get("description").and_then(Value::as_str).map(str::to_owned)
    }

    fn run<'a>(&'a self, args: Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let prompt_text = match str_arg(&args, "prompt") {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e),
            };
            let title = opt_str(&args, "description").unwrap_or_else(|| "subagent".into());
            let next_id = || format!("{}-sub{}", self.parent_session, self.counter.fetch_add(1, Ordering::Relaxed) + 1);
            let mut child_id = next_id();
            let model = ctx.model.as_deref().unwrap_or(self.provider.model());
            let trace = match &self.trace_dir {
                Some(dir) => {
                    // Another process (or an older run) may already own the next id; skip past it.
                    let mut attempt = 0;
                    loop {
                        match Trace::create(dir, &child_id, model, &ctx.cwd, Some(&self.parent_session), None) {
                            Ok(t) => break Some(t),
                            Err(_) if attempt < 100 && dir.join(format!("{child_id}.jsonl")).exists() => {
                                attempt += 1;
                                child_id = next_id();
                            }
                            Err(e) => return ToolOutput::err(format!("could not create subagent trace: {e:#}")),
                        }
                    }
                }
                None => None,
            };
            (ctx.sink)(AgentEvent::SubagentStarted { call_id: ctx.call_id.clone(), session_id: child_id.clone(), title });
            let mut agent = Agent::new(AgentOptions {
                provider: self.provider.clone(),
                tools: self.tools.clone(),
                system_prompt: prompt::subagent(model, &self.tools),
                max_steps: self.max_steps,
                cwd: ctx.cwd.clone(),
                bash_timeout: self.bash_timeout,
                max_tool_output: self.max_tool_output,
                trace,
                length: None,
                titler: None,
            });
            agent.effort = ctx.effort;
            agent.model = ctx.model.clone();
            let parent = ctx.sink.clone();
            let call_id = ctx.call_id.clone();
            let sink: EventSink = Arc::new(move |event| {
                parent(AgentEvent::Subagent { call_id: call_id.clone(), event: Box::new(event) })
            });
            let outcome = agent.run_turn(prompt_text, sink, ctx.cancel.child_token()).await;
            let header = format!("[subagent session {child_id}]\n");
            let out = match (outcome.cancelled, outcome.error) {
                (true, _) => ToolOutput::err(format!("subagent interrupted\n{header}{}", outcome.text)),
                (_, Some(e)) => ToolOutput::err(format!("subagent failed: {e}\n{header}{}", outcome.text)),
                _ if outcome.text.trim().is_empty() => ToolOutput::err(format!("subagent returned no answer\n{header}")),
                _ => ToolOutput::ok(format!("{header}{}", outcome.text)),
            };
            out.with_subagent_session(child_id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ScriptedProvider;

    #[test]
    fn guidance_and_spec_discourage_blind_fanout() {
        let task = Task::new(
            Arc::new(ScriptedProvider::default()),
            Arc::new(Registry::default()),
            1,
            Duration::from_secs(1),
            1024,
            None,
            "parent".into(),
        );
        let guidance = task.guidance().expect("task tool should provide guidance");
        assert!(guidance.contains("self-contained research"));
        assert!(guidance.contains("strictly disjoint subtasks"));
        assert!(guidance.contains("Do not fan out across cross-cutting changes"));
        assert!(!guidance.contains("Start independent task calls together"));

        let spec = task.spec();
        assert_eq!(spec.name, "task");
        assert!(spec.description.contains("strictly disjoint subtask"));
        assert!(!spec.description.contains("Several task calls in one response run in parallel"));
    }
}
