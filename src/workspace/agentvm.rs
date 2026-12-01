//! Interruption-aware `AgentVmWorkspace` talking to local or remote `agentvm serve --stdio` over JSON-RPC 2.0.

use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{Mutex, Notify, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

use super::{
    BoxFuture, CheckpointTier, RemoteExecOutput, RemoteJobStarted, Workspace, WorkspaceCheckpoint,
};

const ERR_WORKER_PREEMPTING: i32 = -32001;
const ERR_VM_UNAVAILABLE: i32 = -32003;

/// Configuration for running an `rdsh` session inside an `agentvm` microVM branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentVmConfig {
    /// Target `agentvm` branch name (created, forked from `seed`, or pulled from snapshot).
    pub branch: String,
    /// Ordered list of worker targets: `"local"` (direct `agentvm serve --stdio`) or SSH dest (`"niwo@niwo"`).
    pub workers: Vec<String>,
    /// Optional shell command run to provision/resolve a replacement spot worker (prints SSH dest to stdout).
    pub worker_provider_cmd: Option<String>,
    /// Optional parent branch to CoW-fork/seed from when hydrating on a fresh worker.
    pub seed: Option<String>,
    /// Layer 1 VM image profile when creating a fresh branch.
    pub image: String,
    pub mem_mb: Option<u32>,
    pub vcpus: Option<u32>,
    pub auth: Option<String>,
    /// SSH binary used for remote workers (inherits `Config::ssh_program`).
    pub ssh_program: String,
    /// Optional custom transport argv template for non-`"local"` workers (e.g.
    /// `["coder", "ssh", "{worker}", "--"]`). Every `"{worker}"` placeholder is
    /// replaced with the resolved worker target, followed by `serve_command`.
    /// When `None`, defaults to `[ssh_program, "-T", "{worker}"]`.
    pub transport_command: Option<Vec<String>>,
    /// Command executed on remote (or local) workers to start JSON-RPC stdio server.
    pub serve_command: Vec<String>,
    /// Push a Tier 1 (`source`) snapshot automatically at the end of every mutating turn.
    pub checkpoint_on_turn_end: bool,
    /// Seconds to wait for a preempted worker to finish flushing its snapshot before failing over.
    pub preempt_grace_secs: u64,
}

impl Default for AgentVmConfig {
    fn default() -> Self {
        Self {
            branch: String::new(),
            workers: vec!["local".into()],
            worker_provider_cmd: None,
            seed: None,
            image: "fullstack".into(),
            mem_mb: None,
            vcpus: None,
            auth: None,
            ssh_program: "ssh".into(),
            transport_command: None,
            serve_command: vec!["agentvm".into(), "serve".into(), "--stdio".into()],
            checkpoint_on_turn_end: true,
            preempt_grace_secs: 15,
        }
    }
}

#[derive(Debug)]
enum RpcCallErr {
    Transport(String),
    Preempting(String),
    VmUnavailable(String),
    Protocol(String),
}

impl RpcCallErr {
    fn is_recoverable(&self) -> bool {
        matches!(self, Self::Transport(_) | Self::Preempting(_) | Self::VmUnavailable(_))
    }

    fn message(&self) -> &str {
        match self {
            Self::Transport(s) | Self::Preempting(s) | Self::VmUnavailable(s) | Self::Protocol(s) => s,
        }
    }
}

struct SharedNotices {
    preempting: bool,
    last_source_snapshot: Option<String>,
    last_full_snapshot: Option<String>,
    pending_trace_checkpoint: Option<WorkspaceCheckpoint>,
    current_worker: String,
}

struct RpcConn {
    worker: String,
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, RpcCallErr>>>>>,
    next_id: AtomicU64,
    _child: Child,
}

impl RpcConn {
    fn spawn(
        cfg: &AgentVmConfig,
        worker: &str,
        notices: Arc<StdMutex<SharedNotices>>,
        flush_notify: Arc<Notify>,
    ) -> Result<Self> {
        let mut cmd = if worker == "local" {
            let (prog, rest) = cfg
                .serve_command
                .split_first()
                .context("agentvm serve_command cannot be empty")?;
            let mut c = Command::new(prog);
            c.args(rest);
            c
        } else if let Some(tpl) = &cfg.transport_command {
            let expanded: Vec<String> =
                tpl.iter().map(|arg| arg.replace("{worker}", worker)).collect();
            let (prog, rest) = expanded
                .split_first()
                .context("agentvm transport_command cannot be empty")?;
            let mut c = Command::new(prog);
            c.args(rest).args(&cfg.serve_command);
            c
        } else {
            let mut c = Command::new(&cfg.ssh_program);
            c.arg("-T").arg(worker).args(&cfg.serve_command);
            c
        };

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning agentvm serve on worker '{worker}'"))?;

        let mut stdin = child.stdin.take().context("missing stdin")?;
        let stdout = child.stdout.take().context("missing stdout")?;

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });

        let pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, RpcCallErr>>>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        let pending_reader = pending.clone();
        let worker_name = worker.to_owned();
        let branch_name = cfg.branch.clone();

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if let Some(method) = v.get("method").and_then(Value::as_str) {
                    let params = v.get("params").cloned().unwrap_or(Value::Null);
                    match method {
                        "worker.preempting" => {
                            let mut n = notices.lock().unwrap_or_else(|e| e.into_inner());
                            n.preempting = true;
                        }
                        "worker.snapshot_flushed" => {
                            let b = params.get("branch").and_then(Value::as_str).unwrap_or("");
                            let snap = params.get("snapshot_id").and_then(Value::as_str);
                            let tier = params.get("tier").and_then(Value::as_str).unwrap_or("full");
                            if b == branch_name
                                && let Some(snap_id) = snap
                            {
                                let mut n = notices.lock().unwrap_or_else(|e| e.into_inner());
                                if tier == "source" {
                                    n.last_source_snapshot = Some(snap_id.to_owned());
                                } else {
                                    n.last_full_snapshot = Some(snap_id.to_owned());
                                }
                                n.pending_trace_checkpoint = Some(WorkspaceCheckpoint {
                                    branch: branch_name.clone(),
                                    snapshot_id: snap_id.to_owned(),
                                    tier: tier.to_owned(),
                                    worker: worker_name.clone(),
                                });
                                drop(n);
                                flush_notify.notify_waiters();
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                let Some(id) = v.get("id").and_then(Value::as_u64) else { continue };
                let tx = pending_reader
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                if let Some(tx) = tx {
                    if let Some(err) = v.get("error") {
                        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0) as i32;
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown RPC error")
                            .to_owned();
                        let mapped = match code {
                            ERR_WORKER_PREEMPTING => RpcCallErr::Preempting(msg),
                            ERR_VM_UNAVAILABLE => RpcCallErr::VmUnavailable(msg),
                            _ => RpcCallErr::Protocol(msg),
                        };
                        let _ = tx.send(Err(mapped));
                    } else {
                        let _ = tx.send(Ok(v.get("result").cloned().unwrap_or(Value::Null)));
                    }
                }
            }
            let mut map = pending_reader.lock().unwrap_or_else(|e| e.into_inner());
            for (_, waiter) in map.drain() {
                let _ = waiter.send(Err(RpcCallErr::Transport(format!(
                    "worker '{worker_name}' connection closed"
                ))));
            }
        });

        Ok(Self {
            worker: worker.to_owned(),
            tx,
            pending,
            next_id: AtomicU64::new(1),
            _child: child,
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcCallErr> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let encoded = serde_json::to_string(&req).map_err(|e| RpcCallErr::Protocol(e.to_string()))?;
        if self.tx.send(encoded).is_err() {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(RpcCallErr::Transport(format!(
                "worker '{}' stdin closed",
                self.worker
            )));
        }

        match rx.await {
            Ok(res) => res,
            Err(_) => Err(RpcCallErr::Transport(format!(
                "worker '{}' dropped response channel",
                self.worker
            ))),
        }
    }
}

struct ConnSlot {
    conn: Option<Arc<RpcConn>>,
    worker_index: usize,
    hydrated_on: Option<String>,
}

/// Durable, spot-interruption-aware workspace backed by `agentvm serve --stdio`.
pub struct AgentVmWorkspace {
    cfg: AgentVmConfig,
    slot: Mutex<ConnSlot>,
    notices: Arc<StdMutex<SharedNotices>>,
    flush_notify: Arc<Notify>,
}

impl AgentVmWorkspace {
    pub fn new(cfg: AgentVmConfig, initial_checkpoint: Option<WorkspaceCheckpoint>) -> Self {
        let (last_source, last_full) = match initial_checkpoint {
            Some(cp) if cp.tier == "source" => (Some(cp.snapshot_id), None),
            Some(cp) => (None, Some(cp.snapshot_id)),
            None => (None, None),
        };
        let first_worker = cfg.workers.first().cloned().unwrap_or_default();
        Self {
            cfg,
            slot: Mutex::new(ConnSlot { conn: None, worker_index: 0, hydrated_on: None }),
            notices: Arc::new(StdMutex::new(SharedNotices {
                preempting: false,
                last_source_snapshot: last_source,
                last_full_snapshot: last_full,
                pending_trace_checkpoint: None,
                current_worker: first_worker,
            })),
            flush_notify: Arc::new(Notify::new()),
        }
    }

    pub fn branch(&self) -> &str {
        &self.cfg.branch
    }

    async fn ensure_ready(&self, advance_worker: bool) -> Result<Arc<RpcConn>, String> {
        let mut slot = self.slot.lock().await;
        if advance_worker {
            slot.conn = None;
            slot.hydrated_on = None;
            if !self.cfg.workers.is_empty() {
                slot.worker_index = (slot.worker_index + 1) % self.cfg.workers.len();
            }
        }
        if let Some(conn) = &slot.conn
            && slot.hydrated_on.as_deref() == Some(conn.worker.as_str())
        {
            return Ok(conn.clone());
        }

        let worker = self
            .resolve_worker(slot.worker_index, advance_worker)
            .await
            .map_err(|e| format!("resolving worker: {e:#}"))?;
        {
            let mut n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
            n.preempting = false;
            n.current_worker = worker.clone();
        }

        let conn = Arc::new(
            RpcConn::spawn(&self.cfg, &worker, self.notices.clone(), self.flush_notify.clone())
                .map_err(|e| format!("connecting to worker '{worker}': {e:#}"))?,
        );

        conn.call("worker.ping", json!({}))
            .await
            .map_err(|e| format!("worker.ping on '{worker}' failed: {}", e.message()))?;

        let list_val = conn
            .call("branch.list", json!({}))
            .await
            .map_err(|e| format!("branch.list on '{worker}' failed: {}", e.message()))?;
        let exists = list_val.as_array().is_some_and(|arr| {
            arr.iter()
                .any(|b| b.get("name").and_then(Value::as_str) == Some(self.cfg.branch.as_str()))
        });

        if !exists {
            let best_snap = {
                let n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
                n.last_full_snapshot
                    .clone()
                    .or_else(|| n.last_source_snapshot.clone())
            };
            if let Some(snap_id) = best_snap {
                conn.call(
                    "snapshot.pull",
                    json!({
                        "branch": self.cfg.branch,
                        "snapshot_id": snap_id,
                        "seed": self.cfg.seed,
                        "image": self.cfg.image,
                    }),
                )
                .await
                .map_err(|e| format!("snapshot.pull('{}', '{snap_id}') on '{worker}': {}", self.cfg.branch, e.message()))?;
            } else if let Some(seed) = &self.cfg.seed {
                let seed_exists = list_val.as_array().is_some_and(|arr| {
                    arr.iter().any(|b| b.get("name").and_then(Value::as_str) == Some(seed.as_str()))
                });
                if seed_exists {
                    conn.call("branch.fork", json!({ "src": seed, "dst": self.cfg.branch }))
                        .await
                        .map_err(|e| format!("branch.fork on '{worker}': {}", e.message()))?;
                } else {
                    conn.call(
                        "branch.create",
                        json!({
                            "name": self.cfg.branch,
                            "image": self.cfg.image,
                            "mem_mb": self.cfg.mem_mb,
                            "vcpus": self.cfg.vcpus,
                        }),
                    )
                    .await
                    .map_err(|e| format!("branch.create on '{worker}': {}", e.message()))?;
                }
            } else {
                conn.call(
                    "branch.create",
                    json!({
                        "name": self.cfg.branch,
                        "image": self.cfg.image,
                        "mem_mb": self.cfg.mem_mb,
                        "vcpus": self.cfg.vcpus,
                    }),
                )
                .await
                .map_err(|e| format!("branch.create on '{worker}': {}", e.message()))?;
            }
        }

        conn.call(
            "branch.up",
            json!({
                "name": self.cfg.branch,
                "image": self.cfg.image,
                "mem_mb": self.cfg.mem_mb,
                "vcpus": self.cfg.vcpus,
                "auth": self.cfg.auth,
            }),
        )
        .await
        .map_err(|e| format!("branch.up('{}') on '{worker}': {}", self.cfg.branch, e.message()))?;

        slot.conn = Some(conn.clone());
        slot.hydrated_on = Some(worker);
        Ok(conn)
    }

    async fn resolve_worker(&self, idx: usize, failover: bool) -> Result<String> {
        let should_query_provider = failover || self.cfg.workers.is_empty();
        if should_query_provider && let Some(cmd_str) = &self.cfg.worker_provider_cmd {
            let prev_worker = {
                let n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
                n.current_worker.clone()
            };
            let mut cmd = Command::new("sh");
            cmd.args(["-c", cmd_str])
                .env("RDSH_VM_EVENT", if failover { "failover" } else { "initial" })
                .env("RDSH_VM_BRANCH", &self.cfg.branch)
                .env("RDSH_VM_IMAGE", &self.cfg.image);
            if failover && !prev_worker.is_empty() {
                cmd.env("RDSH_VM_PREV_WORKER", &prev_worker);
            }
            let out = cmd
                .output()
                .await
                .with_context(|| format!("running worker_provider_cmd `{cmd_str}`"))?;
            if out.status.success() {
                let target = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !target.is_empty() {
                    return Ok(target);
                }
            }
            if self.cfg.workers.is_empty() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                bail!(
                    "worker_provider_cmd `{cmd_str}` failed (status {}): {}",
                    out.status,
                    if stderr.is_empty() { "empty stdout" } else { &stderr }
                );
            }
        }
        if let Some(w) = self.cfg.workers.get(idx) {
            return Ok(w.clone());
        }
        if let Some(w) = self.cfg.workers.first() {
            return Ok(w.clone());
        }
        bail!("no agentvm workers configured")
    }

    async fn call_guest(&self, method: &str, params: Value, idempotent: bool) -> Result<Value, String> {
        let conn = self.ensure_ready(false).await?;
        match conn.call(method, params.clone()).await {
            Ok(v) => Ok(v),
            Err(err) if err.is_recoverable() => {
                let was_preempting = {
                    let n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
                    n.preempting
                };
                if was_preempting && self.cfg.preempt_grace_secs > 0 {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(self.cfg.preempt_grace_secs),
                        self.flush_notify.notified(),
                    )
                    .await;
                }

                let new_conn = self.ensure_ready(true).await.map_err(|re| {
                    format!(
                        "worker interrupted ({}) and recovery failed: {re}",
                        err.message()
                    )
                })?;

                if idempotent {
                    return new_conn
                        .call(method, params)
                        .await
                        .map_err(|e| format!("after worker failover to '{}': {}", new_conn.worker, e.message()));
                }

                let snap_note = {
                    let n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
                    n.last_full_snapshot
                        .clone()
                        .or_else(|| n.last_source_snapshot.clone())
                        .unwrap_or_else(|| "local-state".into())
                };
                Err(format!(
                    "Spot worker was interrupted during `{method}` ({}); restored branch '{}' to checkpoint '{}' on worker '{}'. Verify workspace state and retry.",
                    err.message(),
                    self.cfg.branch,
                    snap_note,
                    new_conn.worker
                ))
            }
            Err(err) => Err(err.message().to_owned()),
        }
    }

    fn unwrap_text_tool(v: Value) -> Result<String, String> {
        let content = v
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
        if is_error {
            Err(content.strip_prefix("Error: ").unwrap_or(&content).to_owned())
        } else {
            Ok(content)
        }
    }
}

/// Extracts `line` from `"Edited <path>:<line> (...)"`.
fn parse_edit_line(msg: &str) -> Option<usize> {
    let rest = msg.strip_prefix("Edited ")?;
    let head = rest.split_whitespace().next()?;
    head.rsplit_once(':')?.1.parse::<usize>().ok()
}

impl Workspace for AgentVmWorkspace {
    fn is_remote(&self) -> bool {
        true
    }

    fn platform(&self) -> &'static str {
        "linux"
    }

    fn default_cwd(&self) -> Option<&Path> {
        Some(Path::new("/workspace/work"))
    }

    fn read_file<'a>(
        &'a self,
        cwd: &'a Path,
        path: &'a str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> BoxFuture<'a, Result<String, String>> {
        let params = json!({
            "branch": self.cfg.branch,
            "path": path,
            "cwd": cwd.display().to_string(),
            "offset": offset,
            "limit": limit,
        });
        Box::pin(async move {
            let v = self.call_guest("fs.read", params, true).await?;
            Self::unwrap_text_tool(v)
        })
    }

    fn write_file<'a>(
        &'a self,
        cwd: &'a Path,
        path: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        let params = json!({
            "branch": self.cfg.branch,
            "path": path,
            "cwd": cwd.display().to_string(),
            "content": content,
        });
        Box::pin(async move {
            let v = self.call_guest("fs.write", params, false).await?;
            Self::unwrap_text_tool(v)
        })
    }

    fn edit_file<'a>(
        &'a self,
        cwd: &'a Path,
        path: &'a str,
        old_string: &'a str,
        new_string: &'a str,
        replace_all: bool,
    ) -> BoxFuture<'a, Result<(String, Option<usize>), String>> {
        let params = json!({
            "branch": self.cfg.branch,
            "path": path,
            "cwd": cwd.display().to_string(),
            "old_string": old_string,
            "new_string": new_string,
            "replace_all": replace_all,
        });
        Box::pin(async move {
            let v = self.call_guest("fs.edit", params, false).await?;
            let msg = Self::unwrap_text_tool(v)?;
            let line = parse_edit_line(&msg);
            Ok((msg, line))
        })
    }

    fn glob<'a>(
        &'a self,
        cwd: &'a Path,
        pattern: &'a str,
        path: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, String>> {
        let params = json!({
            "branch": self.cfg.branch,
            "pattern": pattern,
            "path": path,
            "cwd": cwd.display().to_string(),
        });
        Box::pin(async move {
            let v = self.call_guest("search.glob", params, true).await?;
            Self::unwrap_text_tool(v)
        })
    }

    fn grep<'a>(
        &'a self,
        cwd: &'a Path,
        pattern: &'a str,
        path: Option<&'a str>,
        glob: Option<&'a str>,
        case_insensitive: bool,
    ) -> BoxFuture<'a, Result<String, String>> {
        let params = json!({
            "branch": self.cfg.branch,
            "pattern": pattern,
            "path": path,
            "cwd": cwd.display().to_string(),
            "glob": glob,
            "case_insensitive": case_insensitive,
        });
        Box::pin(async move {
            let v = self.call_guest("search.grep", params, true).await?;
            Self::unwrap_text_tool(v)
        })
    }

    fn remote_exec<'a>(
        &'a self,
        cwd: &'a Path,
        command: &'a str,
        timeout: Option<Duration>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<RemoteExecOutput, String>> {
        let params = json!({
            "branch": self.cfg.branch,
            "command": command,
            "cwd": cwd.display().to_string(),
            "timeout_secs": timeout.map(|d| d.as_secs().max(1)),
        });
        Box::pin(async move {
            let res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("command interrupted by user".into()),
                r = self.call_guest("exec.run", params, false) => r?,
            };
            Ok(RemoteExecOutput {
                stdout: res.get("stdout").and_then(Value::as_str).unwrap_or("").to_owned(),
                stderr: res.get("stderr").and_then(Value::as_str).unwrap_or("").to_owned(),
                exit_code: res.get("exit_code").and_then(Value::as_i64).map(|c| c as i32),
                timed_out: res.get("timed_out").and_then(Value::as_bool).unwrap_or(false),
            })
        })
    }

    fn remote_job_start<'a>(
        &'a self,
        cwd: &'a Path,
        command: &'a str,
        timeout: Option<Duration>,
    ) -> BoxFuture<'a, Result<RemoteJobStarted, String>> {
        let params = json!({
            "branch": self.cfg.branch,
            "command": command,
            "cwd": cwd.display().to_string(),
            "timeout_secs": timeout.map(|d| d.as_secs().max(1)),
        });
        Box::pin(async move {
            let v = self.call_guest("job.start", params, false).await?;
            let id = v.get("id").and_then(Value::as_u64).unwrap_or(0) as u32;
            let log_path = v.get("log_path").and_then(Value::as_str).unwrap_or("").to_owned();
            Ok(RemoteJobStarted { id, log_path })
        })
    }

    fn remote_job_output<'a>(&'a self, id: u32) -> BoxFuture<'a, Result<String, String>> {
        let params = json!({ "branch": self.cfg.branch, "id": id });
        Box::pin(async move {
            let v = self.call_guest("job.output", params, true).await?;
            let status = v.get("status").and_then(Value::as_str).unwrap_or("");
            let log = v.get("log_path").and_then(Value::as_str).unwrap_or("");
            let output = v.get("output").and_then(Value::as_str).unwrap_or("");
            let body = if output.trim().is_empty() { "(no new output)" } else { output };
            Ok(format!("[job {id} {status}; log {log}]\n{body}"))
        })
    }

    fn remote_job_kill<'a>(&'a self, id: u32) -> BoxFuture<'a, Result<String, String>> {
        let params = json!({ "branch": self.cfg.branch, "id": id });
        Box::pin(async move {
            let v = self.call_guest("job.kill", params, false).await?;
            Ok(v.get("message").and_then(Value::as_str).unwrap_or("killed").to_owned())
        })
    }

    fn checkpoint<'a>(
        &'a self,
        tier: CheckpointTier,
        reason: &'a str,
    ) -> BoxFuture<'a, Result<Option<WorkspaceCheckpoint>>> {
        Box::pin(async move {
            if !self.cfg.checkpoint_on_turn_end && reason == "turn-end" {
                return Ok(None);
            }
            let conn = self
                .ensure_ready(false)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            let val = conn
                .call(
                    "snapshot.push",
                    json!({
                        "branch": self.cfg.branch,
                        "tier": tier.as_str(),
                        "pause_vm": true,
                        "description": reason,
                    }),
                )
                .await
                .map_err(|e| anyhow::anyhow!("snapshot.push failed: {}", e.message()))?;
            let snap_id = val
                .pointer("/snapshot/id")
                .and_then(Value::as_str)
                .context("snapshot.push response missing snapshot.id")?
                .to_owned();
            let cp = WorkspaceCheckpoint {
                branch: self.cfg.branch.clone(),
                snapshot_id: snap_id.clone(),
                tier: tier.as_str().to_owned(),
                worker: conn.worker.clone(),
            };
            let mut n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
            match tier {
                CheckpointTier::Source => n.last_source_snapshot = Some(snap_id),
                CheckpointTier::Full => n.last_full_snapshot = Some(snap_id),
            }
            Ok(Some(cp))
        })
    }

    fn take_pending_checkpoint(&self) -> Option<WorkspaceCheckpoint> {
        self.notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_trace_checkpoint
            .take()
    }
}
