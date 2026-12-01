//! Contract tests for the generic `Workspace` trait and `WorkspaceConfig` factory.
//!
//! Proves `Agent`, built-in tools, and turn-end checkpointing depend only on `Workspace`
//! (not on any specific provider like `agentvm`), using a pure in-memory `MockWorkspace`.

use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use rdsh::{
    agent::{Agent, AgentEvent, AgentOptions},
    config::Config,
    llm::{BoxFuture as LlmFuture, Completion, Delta, Message, Provider, Request, ToolCall},
    tools,
    trace::{self, Trace},
    workspace::{
        self, BoxFuture, CheckpointTier, RemoteExecOutput, Workspace, WorkspaceCheckpoint,
        WorkspaceConfig, agentvm::AgentVmConfig,
    },
};
use tokio_util::sync::CancellationToken;

struct ScriptedProvider(Mutex<VecDeque<Completion>>);

impl ScriptedProvider {
    fn new(replies: Vec<Completion>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(replies.into())))
    }
}

impl Provider for ScriptedProvider {
    fn model(&self) -> &str {
        "scripted"
    }

    fn complete<'a>(
        &'a self,
        _req: Request<'a>,
        _on_delta: &'a (dyn Fn(Delta) + Send + Sync),
    ) -> LlmFuture<'a, Result<Completion>> {
        let next = self.0.lock().unwrap().pop_front().expect("scripted provider ran out of replies");
        Box::pin(async move { Ok(next) })
    }
}

/// Pure in-memory `Workspace` implementation with zero `agentvm` dependency.
struct MockWorkspace {
    files: Mutex<HashMap<String, String>>,
    commands: Mutex<Vec<String>>,
    checkpoints: Mutex<Vec<(CheckpointTier, String)>>,
}

impl MockWorkspace {
    fn new() -> Self {
        Self {
            files: Mutex::new(HashMap::new()),
            commands: Mutex::new(Vec::new()),
            checkpoints: Mutex::new(Vec::new()),
        }
    }
}

impl Workspace for MockWorkspace {
    fn is_remote(&self) -> bool {
        true
    }

    fn platform(&self) -> &'static str {
        "linux"
    }

    fn default_cwd(&self) -> Option<&Path> {
        Some(Path::new("/sandbox"))
    }

    fn read_file<'a>(
        &'a self,
        _cwd: &'a Path,
        path: &'a str,
        _offset: Option<u64>,
        _limit: Option<u64>,
    ) -> BoxFuture<'a, Result<String, String>> {
        let content = self
            .files
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| format!("not found: {path}"));
        Box::pin(async move { content })
    }

    fn write_file<'a>(
        &'a self,
        _cwd: &'a Path,
        path: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        self.files.lock().unwrap().insert(path.to_owned(), content.to_owned());
        let msg = format!("Created {path}");
        Box::pin(async move { Ok(msg) })
    }

    fn edit_file<'a>(
        &'a self,
        _cwd: &'a Path,
        path: &'a str,
        old_string: &'a str,
        new_string: &'a str,
        _replace_all: bool,
    ) -> BoxFuture<'a, Result<(String, Option<usize>), String>> {
        let mut files = self.files.lock().unwrap();
        let res = match files.get_mut(path) {
            Some(body) if body.contains(old_string) => {
                *body = body.replacen(old_string, new_string, 1);
                Ok((format!("Edited {path}:3 (1 replacement)"), Some(3)))
            }
            _ => Err(format!("missing target in {path}")),
        };
        Box::pin(async move { res })
    }

    fn glob<'a>(
        &'a self,
        _cwd: &'a Path,
        _pattern: &'a str,
        _path: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, String>> {
        let mut keys: Vec<String> = self.files.lock().unwrap().keys().cloned().collect();
        keys.sort();
        Box::pin(async move { Ok(keys.join("\n")) })
    }

    fn grep<'a>(
        &'a self,
        _cwd: &'a Path,
        pattern: &'a str,
        _path: Option<&'a str>,
        _glob: Option<&'a str>,
        _case_insensitive: bool,
    ) -> BoxFuture<'a, Result<String, String>> {
        let hits: Vec<String> = self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, v)| v.contains(pattern))
            .map(|(k, _)| format!("{k}:1:{pattern}"))
            .collect();
        Box::pin(async move { Ok(hits.join("\n")) })
    }

    fn remote_exec<'a>(
        &'a self,
        _cwd: &'a Path,
        command: &'a str,
        _timeout: Option<Duration>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<RemoteExecOutput, String>> {
        self.commands.lock().unwrap().push(command.to_owned());
        let out = RemoteExecOutput {
            stdout: format!("mock-ran: {command}\n"),
            stderr: String::new(),
            exit_code: Some(0),
            timed_out: false,
        };
        Box::pin(async move { Ok(out) })
    }

    fn checkpoint<'a>(
        &'a self,
        tier: CheckpointTier,
        reason: &'a str,
    ) -> BoxFuture<'a, Result<Option<WorkspaceCheckpoint>>> {
        self.checkpoints.lock().unwrap().push((tier, reason.to_owned()));
        let cp = WorkspaceCheckpoint {
            branch: "mock-sandbox".into(),
            snapshot_id: "mock-snap-1".into(),
            tier: tier.as_str().into(),
            worker: "mock".into(),
        };
        Box::pin(async move { Ok(Some(cp)) })
    }
}

#[tokio::test]
async fn agent_and_tools_work_against_any_mock_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockWorkspace::new());
    let ws: Arc<dyn Workspace> = mock.clone();
    assert_eq!(ws.default_cwd(), Some(Path::new("/sandbox")));

    let provider = ScriptedProvider::new(vec![
        Completion {
            message: Message::Assistant {
                content: String::new(),
                reasoning: None,
                replay: Vec::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "t1".into(),
                        name: "write_file".into(),
                        arguments: r#"{"path":"app.txt","content":"hello"}"#.into(),
                    },
                    ToolCall {
                        id: "t2".into(),
                        name: "edit_file".into(),
                        arguments: r#"{"path":"app.txt","old_string":"hello","new_string":"world"}"#.into(),
                    },
                    ToolCall {
                        id: "t3".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"echo ok"}"#.into(),
                    },
                ],
            },
            usage: None,
            finish_reason: None,
        },
        Completion {
            message: Message::Assistant {
                content: "All set in mock workspace.".into(),
                reasoning: None,
                replay: Vec::new(),
                tool_calls: Vec::new(),
            },
            usage: None,
            finish_reason: None,
        },
    ]);

    let mut registry = tools::builtin_with_workspace(ws.clone());
    registry.add(Arc::new(tools::bash::Bash::with_workspace(ws.clone(), false)));

    let trace = Trace::create(dir.path(), "sess-mock", "scripted", Path::new("/sandbox"), None).unwrap();
    let trace_path = trace.path.clone();

    let mut agent = Agent::new(AgentOptions {
        provider,
        tools: Arc::new(registry),
        system_prompt: "test".into(),
        max_steps: 5,
        cwd: Path::new("/sandbox").to_owned(),
        bash_timeout: Duration::from_secs(5),
        max_tool_output: 10_000,
        trace: Some(trace),
        length: None,
        titler: None,
    });
    agent.enable_workspace(ws);

    let edit_lines = Arc::new(Mutex::new(Vec::new()));
    let sink = edit_lines.clone();
    let outcome = agent
        .run_turn(
            "edit and run".into(),
            Arc::new(move |ev| {
                if let AgentEvent::ToolEnd { output, .. } = ev
                    && let Some(line) = output.edit_line
                {
                    sink.lock().unwrap().push(line);
                }
            }),
            CancellationToken::new(),
        )
        .await;

    assert_eq!(outcome.text, "All set in mock workspace.");
    assert!(outcome.error.is_none());
    assert_eq!(*edit_lines.lock().unwrap(), vec![3]);
    assert_eq!(mock.files.lock().unwrap().get("app.txt").map(String::as_str), Some("world"));
    assert_eq!(mock.commands.lock().unwrap().as_slice(), &["echo ok"]);
    assert_eq!(mock.checkpoints.lock().unwrap().len(), 1);

    let loaded = trace::load(&trace_path).unwrap();
    assert_eq!(
        loaded.last_checkpoint,
        Some(WorkspaceCheckpoint {
            branch: "mock-sandbox".into(),
            snapshot_id: "mock-snap-1".into(),
            tier: "source".into(),
            worker: "mock".into(),
        })
    );
}

#[test]
fn workspace_config_tagged_serde_and_factory_build() {
    let local_cfg: WorkspaceConfig = serde_json::from_str(r#"{"provider":"local"}"#).unwrap();
    assert!(!local_cfg.is_remote());
    assert_eq!(local_cfg.default_cwd(), None);
    let local_ws = workspace::build(Some(&local_cfg), "ssh", None);
    assert!(!local_ws.is_remote());

    let agentvm_json = r#"{
        "provider": "agentvm",
        "branch": "feat-1",
        "workers": ["coder.spot-1"],
        "transport_command": ["coder", "ssh", "{worker}", "--"]
    }"#;
    let parsed: WorkspaceConfig = serde_json::from_str(agentvm_json).unwrap();
    assert!(parsed.is_remote());
    assert_eq!(parsed.default_cwd(), Some(Path::new("/workspace/work")));
    match &parsed {
        WorkspaceConfig::Agentvm(AgentVmConfig { branch, transport_command, .. }) => {
            assert_eq!(branch, "feat-1");
            assert_eq!(
                transport_command.as_deref(),
                Some(&["coder".into(), "ssh".into(), "{worker}".into(), "--".into()][..])
            );
        }
        other => panic!("expected Agentvm variant, got {other:?}"),
    }

    let mut cfg = Config::default();
    assert!(!cfg.has_remote_workspace());
    cfg.workspace = Some(parsed);
    assert!(cfg.has_remote_workspace());
    let redacted = cfg.format_redacted();
    assert!(redacted.contains("\"workspace\""), "expected workspace key in redacted config:\n{redacted}");
    assert!(redacted.contains("\"provider\": \"agentvm\""), "got:\n{redacted}");
}
