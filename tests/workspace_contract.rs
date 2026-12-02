//! Contract tests for the generic `Workspace`, `WorkspaceProvider`, `WorkspaceRegistry`,
//! `ProviderConfig`, `WorkspaceTool`, and session trace persistence across resume.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use rdsh::{
    agent::{Agent, AgentEvent, AgentOptions},
    cli::VmArgs,
    config::Config,
    llm::{BoxFuture as LlmFuture, Completion, Delta, Message, Provider, Request, ToolCall},
    session::{self, Start},
    tools,
    trace::{self, Trace},
    workspace::{
        self, BoxFuture, CheckpointTier, CreateWorkspace, ProviderCaps, ProviderConfig,
        RemoteExecOutput, Workspace, WorkspaceCheckpoint, WorkspaceInfo, WorkspaceProvider,
        WorkspaceRef, WorkspaceRegistry, agentvm::AgentVmProviderConfig,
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

struct MockWorkspace {
    id: String,
    files: Arc<Mutex<HashMap<String, String>>>,
    commands: Arc<Mutex<Vec<String>>>,
    checkpoints: Arc<Mutex<Vec<(CheckpointTier, String)>>>,
}

impl MockWorkspace {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            files: Arc::new(Mutex::new(HashMap::new())),
            commands: Arc::new(Mutex::new(Vec::new())),
            checkpoints: Arc::new(Mutex::new(Vec::new())),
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
            workspace_id: self.id.clone(),
            snapshot_id: "mock-snap-1".into(),
            tier: tier.as_str().into(),
            node: "mock".into(),
        };
        Box::pin(async move { Ok(Some(cp)) })
    }
}

struct MockProvider {
    name: String,
    items: Mutex<BTreeMap<String, WorkspaceInfo>>,
    opened: Mutex<Vec<(String, Option<WorkspaceCheckpoint>)>>,
    handles: Mutex<HashMap<String, Arc<MockWorkspace>>>,
}

impl MockProvider {
    fn new(name: &str) -> Self {
        let mut items = BTreeMap::new();
        items.insert(
            "main".into(),
            WorkspaceInfo {
                provider: name.to_owned(),
                id: "main".into(),
                state: "running".into(),
                parent: None,
                detail: Some("std".into()),
            },
        );
        Self {
            name: name.to_owned(),
            items: Mutex::new(items),
            opened: Mutex::new(Vec::new()),
            handles: Mutex::new(HashMap::new()),
        }
    }
}

impl WorkspaceProvider for MockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> &'static str {
        "mock"
    }

    fn caps(&self) -> ProviderCaps {
        ProviderCaps {
            can_list: true,
            can_create: true,
            can_fork: true,
            can_park: true,
            can_remove: true,
        }
    }

    fn default_cwd(&self) -> Option<&Path> {
        Some(Path::new("/sandbox"))
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<WorkspaceInfo>, String>> {
        let out: Vec<_> = self.items.lock().unwrap().values().cloned().collect();
        Box::pin(async move { Ok(out) })
    }

    fn create(&self, req: CreateWorkspace) -> BoxFuture<'_, Result<WorkspaceInfo, String>> {
        let info = WorkspaceInfo {
            provider: self.name.clone(),
            id: req.id.clone(),
            state: "parked".into(),
            parent: None,
            detail: req.options.get("profile").cloned(),
        };
        self.items.lock().unwrap().insert(req.id, info.clone());
        Box::pin(async move { Ok(info) })
    }

    fn fork(&self, src_id: &str, new_id: &str) -> BoxFuture<'_, Result<WorkspaceInfo, String>> {
        let mut items = self.items.lock().unwrap();
        let res = if items.contains_key(src_id) {
            let info = WorkspaceInfo {
                provider: self.name.clone(),
                id: new_id.to_owned(),
                state: "parked".into(),
                parent: Some(src_id.to_owned()),
                detail: None,
            };
            items.insert(new_id.to_owned(), info.clone());
            Ok(info)
        } else {
            Err(format!("source workspace '{src_id}' not found"))
        };
        Box::pin(async move { res })
    }

    fn park(&self, id: &str) -> BoxFuture<'_, Result<(), String>> {
        let mut items = self.items.lock().unwrap();
        let res = match items.get_mut(id) {
            Some(w) => {
                w.state = "parked".into();
                Ok(())
            }
            None => Err(format!("workspace '{id}' not found")),
        };
        Box::pin(async move { res })
    }

    fn remove(&self, id: &str) -> BoxFuture<'_, Result<(), String>> {
        let res = match self.items.lock().unwrap().remove(id) {
            Some(_) => Ok(()),
            None => Err(format!("workspace '{id}' not found")),
        };
        Box::pin(async move { res })
    }

    fn open(
        &self,
        id: &str,
        initial_checkpoint: Option<WorkspaceCheckpoint>,
    ) -> Result<Arc<dyn Workspace>, String> {
        self.opened.lock().unwrap().push((id.to_owned(), initial_checkpoint));
        let mut handles = self.handles.lock().unwrap();
        let h = handles
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(MockWorkspace::new(id)))
            .clone();
        Ok(h)
    }
}

#[tokio::test]
async fn agent_and_tools_work_against_any_mock_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockWorkspace::new("mock-sandbox"));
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

    let trace = Trace::create(dir.path(), "sess-mock", "scripted", Path::new("/sandbox"), None, None).unwrap();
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
            workspace_id: "mock-sandbox".into(),
            snapshot_id: "mock-snap-1".into(),
            tier: "source".into(),
            node: "mock".into(),
        })
    );
}

#[tokio::test]
async fn session_persists_workspace_ref_across_resume_and_exposes_workspace_tool() {
    let dir = tempfile::tempdir().unwrap();
    let mock_provider = Arc::new(MockProvider::new("cloud"));
    let mut reg = WorkspaceRegistry::new();
    reg.register(mock_provider.clone());
    let workspaces = Arc::new(reg);

    let cfg = Config {
        sessions_dir: Some(dir.path().join("sessions")),
        length_routing: false,
        session_titles: false,
        ..Config::default()
    };

    let ws_ref = WorkspaceRef {
        provider: "cloud".into(),
        id: "main".into(),
        cwd: Some("/sandbox/app".into()),
    };

    let llm = ScriptedProvider::new(vec![
        Completion {
            message: Message::Assistant {
                content: String::new(),
                reasoning: None,
                replay: Vec::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "w1".into(),
                        name: "workspace".into(),
                        arguments: r#"{"action":"fork","provider":"cloud","src":"main","dst":"exp-1"}"#.into(),
                    },
                    ToolCall {
                        id: "w2".into(),
                        name: "write_file".into(),
                        arguments: r#"{"path":"note.txt","content":"persisted"}"#.into(),
                    },
                ],
            },
            usage: None,
            finish_reason: None,
        },
        Completion {
            message: Message::Assistant {
                content: "Forked and wrote.".into(),
                reasoning: None,
                replay: Vec::new(),
                tool_calls: Vec::new(),
            },
            usage: None,
            finish_reason: None,
        },
    ]);

    let mut agent = session::build(
        &cfg,
        dir.path(),
        llm,
        workspaces.clone(),
        Start::New { workspace: Some(ws_ref.clone()) },
        None,
    )
    .unwrap();
    assert_eq!(agent.cwd(), Path::new("/sandbox/app"));
    assert_eq!(agent.workspace_ref(), Some(&ws_ref));
    let session_id = agent.session_id().unwrap().to_owned();

    let out = agent.run_turn("fork and write".into(), Arc::new(|_| {}), CancellationToken::new()).await;
    assert_eq!(out.text, "Forked and wrote.");
    drop(agent);

    let summaries = workspaces.list_all().await;
    let cloud = summaries.iter().find(|p| p.name == "cloud").unwrap();
    assert!(cloud.workspaces.iter().any(|w| w.id == "exp-1" && w.parent.as_deref() == Some("main")));

    // Resume restores WorkspaceRef, cwd, and passes the last checkpoint back to provider.open().
    let llm2 = ScriptedProvider::new(vec![Completion {
        message: Message::Assistant {
            content: "Resumed.".into(),
            reasoning: None,
            replay: Vec::new(),
            tool_calls: Vec::new(),
        },
        usage: None,
        finish_reason: None,
    }]);
    let resumed = session::build(
        &cfg,
        dir.path(),
        llm2,
        workspaces.clone(),
        Start::Resume(&session_id),
        None,
    )
    .unwrap();
    assert_eq!(resumed.cwd(), Path::new("/sandbox/app"));
    assert_eq!(resumed.workspace_ref(), Some(&ws_ref));

    let opened = mock_provider.opened.lock().unwrap();
    assert_eq!(opened.len(), 2);
    assert_eq!(opened[0].0, "main");
    assert_eq!(opened[0].1, None);
    assert_eq!(opened[1].0, "main");
    assert_eq!(
        opened[1].1.as_ref().map(|c| c.snapshot_id.as_str()),
        Some("mock-snap-1")
    );
}

#[test]
fn provider_config_tagged_serde_and_apply_vm_args() {
    let raw = r#"{
        "workspace_providers": {
            "niwo": {
                "kind": "agentvm",
                "workers": ["coder.spot-1"],
                "transport_command": ["coder", "ssh", "{worker}", "--"]
            }
        },
        "default_workspace": {
            "provider": "niwo",
            "id": "feat-1"
        }
    }"#;
    let cfg: Config = serde_json::from_str(raw).unwrap();
    cfg.validate().unwrap();
    assert!(cfg.has_remote_providers());
    match cfg.workspace_providers.get("niwo") {
        Some(ProviderConfig::Agentvm(AgentVmProviderConfig { workers, transport_command, .. })) => {
            assert_eq!(workers, &["coder.spot-1"]);
            assert_eq!(
                transport_command.as_deref(),
                Some(&["coder".into(), "ssh".into(), "{worker}".into(), "--".into()][..])
            );
        }
        other => panic!("expected Agentvm provider, got {other:?}"),
    }

    let reg = cfg.build_workspace_registry();
    assert!(reg.has_remote_providers());
    assert_eq!(reg.default_cwd("local"), None);
    assert_eq!(reg.default_cwd("niwo"), Some(Path::new("/home/dev/work")));
    assert!(!reg.open(None, None).unwrap().is_remote());
    assert!(reg.open(cfg.default_workspace.as_ref(), None).unwrap().is_remote());

    let redacted = cfg.format_redacted();
    assert!(redacted.contains("\"workspace_providers\""), "got:\n{redacted}");
    assert!(redacted.contains("\"default_workspace\""), "got:\n{redacted}");

    let mut adhoc = Config::default();
    assert!(!adhoc.has_remote_providers());
    workspace::apply_vm_args(
        &mut adhoc.workspace_providers,
        &mut adhoc.default_workspace,
        &adhoc.ssh_program,
        &VmArgs {
            vm_branch: Some("fix-9".into()),
            vm_workers: vec!["niwo@niwo".into()],
            vm_seed: Some("base".into()),
            vm_image: Some("rust".into()),
            vm_provider_cmd: None,
        },
    );
    adhoc.validate().unwrap();
    assert_eq!(
        adhoc.default_workspace,
        Some(WorkspaceRef { provider: "vm".into(), id: "fix-9".into(), cwd: None })
    );
    assert!(adhoc.workspace_providers.contains_key("vm"));
}
