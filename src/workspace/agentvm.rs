//! Interruption-aware, multiplexed `AgentVmProvider` & `AgentVmWorkspace` talking to local or
//! remote `agentvm serve --stdio` over JSON-RPC 2.0.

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
    BoxFuture, CheckpointTier, CreateWorkspace, ProviderCaps, RemoteExecOutput, RemoteJobStarted,
    Workspace, WorkspaceCheckpoint, WorkspaceInfo, WorkspaceProvider,
};

const ERR_WORKER_PREEMPTING: i32 = -32001;
const ERR_VM_UNAVAILABLE: i32 = -32003;
const DEFAULT_VM_CWD: &str = "/home/dev/work";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentVmProviderConfig {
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
    /// Default working directory inside the VM (defaults to `/home/dev/work`).
    pub default_cwd: Option<String>,
}

impl Default for AgentVmProviderConfig {
    fn default() -> Self {
        Self {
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
            default_cwd: None,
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

#[derive(Default)]
struct BranchNoticeState {
    last_source_snapshot: Option<String>,
    last_full_snapshot: Option<String>,
    pending_trace_checkpoint: Option<WorkspaceCheckpoint>,
}

#[derive(Default)]
struct PoolNotices {
    preempting: bool,
    branches: HashMap<String, BranchNoticeState>,
}

struct RpcConn {
    generation: u64,
    worker: String,
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, RpcCallErr>>>>>,
    next_id: AtomicU64,
    _child: Child,
}

impl RpcConn {
    fn spawn(
        cfg: &AgentVmProviderConfig,
        worker: &str,
        generation: u64,
        notices: Arc<StdMutex<PoolNotices>>,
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
                            if !b.is_empty()
                                && let Some(snap_id) = snap
                            {
                                let mut n = notices.lock().unwrap_or_else(|e| e.into_inner());
                                let entry = n.branches.entry(b.to_owned()).or_default();
                                if tier == "source" {
                                    entry.last_source_snapshot = Some(snap_id.to_owned());
                                } else {
                                    entry.last_full_snapshot = Some(snap_id.to_owned());
                                }
                                entry.pending_trace_checkpoint = Some(WorkspaceCheckpoint {
                                    workspace_id: b.to_owned(),
                                    snapshot_id: snap_id.to_owned(),
                                    tier: tier.to_owned(),
                                    node: worker_name.clone(),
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
            generation,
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

struct PoolConnSlot {
    conn: Option<Arc<RpcConn>>,
    generation: u64,
    worker_index: usize,
    current_worker: String,
}

/// Shared persistent JSON-RPC worker connection pool multiplexed across all branches of one provider.
pub struct AgentVmWorkerPool {
    cfg: AgentVmProviderConfig,
    conn_slot: Mutex<PoolConnSlot>,
    branch_locks: StdMutex<HashMap<String, Arc<Mutex<Option<u64>>>>>,
    notices: Arc<StdMutex<PoolNotices>>,
    flush_notify: Arc<Notify>,
}

impl AgentVmWorkerPool {
    pub fn new(cfg: AgentVmProviderConfig) -> Self {
        let first_worker = cfg.workers.first().cloned().unwrap_or_default();
        Self {
            cfg,
            conn_slot: Mutex::new(PoolConnSlot {
                conn: None,
                generation: 0,
                worker_index: 0,
                current_worker: first_worker,
            }),
            branch_locks: StdMutex::new(HashMap::new()),
            notices: Arc::new(StdMutex::new(PoolNotices::default())),
            flush_notify: Arc::new(Notify::new()),
        }
    }

    fn default_cwd_path(&self) -> &Path {
        Path::new(self.cfg.default_cwd.as_deref().unwrap_or(DEFAULT_VM_CWD))
    }

    fn branch_lock(&self, branch: &str) -> Arc<Mutex<Option<u64>>> {
        let mut map = self.branch_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(branch.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }

    async fn clear_branch_hydrated(&self, branch: &str) {
        let lock = self.branch_lock(branch);
        *lock.lock().await = None;
    }

    fn seed_checkpoint(&self, branch: &str, cp: WorkspaceCheckpoint) {
        let mut n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
        let entry = n.branches.entry(branch.to_owned()).or_default();
        if cp.tier == "source" {
            entry.last_source_snapshot = Some(cp.snapshot_id);
        } else {
            entry.last_full_snapshot = Some(cp.snapshot_id);
        }
    }

    fn best_snapshot(&self, branch: &str) -> Option<String> {
        let n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
        let entry = n.branches.get(branch)?;
        entry
            .last_full_snapshot
            .clone()
            .or_else(|| entry.last_source_snapshot.clone())
    }

    async fn ensure_connected(
        &self,
        failed_generation: Option<u64>,
        branch_hint: Option<&str>,
    ) -> Result<Arc<RpcConn>, String> {
        let mut slot = self.conn_slot.lock().await;
        let failover = if let Some(failed_gen) = failed_generation {
            if let Some(conn) = &slot.conn
                && conn.generation > failed_gen
            {
                return Ok(conn.clone());
            }
            slot.conn = None;
            if !self.cfg.workers.is_empty() {
                slot.worker_index = (slot.worker_index + 1) % self.cfg.workers.len();
            }
            true
        } else {
            false
        };

        if let Some(conn) = &slot.conn {
            return Ok(conn.clone());
        }

        let worker = self
            .resolve_worker(slot.worker_index, failover, &slot.current_worker, branch_hint)
            .await
            .map_err(|e| format!("resolving worker: {e:#}"))?;
        {
            let mut n = self.notices.lock().unwrap_or_else(|e| e.into_inner());
            n.preempting = false;
        }
        slot.generation += 1;
        let generation = slot.generation;
        slot.current_worker = worker.clone();

        let conn = Arc::new(
            RpcConn::spawn(
                &self.cfg,
                &worker,
                generation,
                self.notices.clone(),
                self.flush_notify.clone(),
            )
            .map_err(|e| format!("connecting to worker '{worker}': {e:#}"))?,
        );

        conn.call("worker.ping", json!({}))
            .await
            .map_err(|e| format!("worker.ping on '{worker}' failed: {}", e.message()))?;

        slot.conn = Some(conn.clone());
        Ok(conn)
    }

    async fn resolve_worker(
        &self,
        idx: usize,
        failover: bool,
        prev_worker: &str,
        branch_hint: Option<&str>,
    ) -> Result<String> {
        let should_query_provider = failover || self.cfg.workers.is_empty();
        if should_query_provider && let Some(cmd_str) = &self.cfg.worker_provider_cmd {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", cmd_str])
                .env("RDSH_VM_EVENT", if failover { "failover" } else { "initial" })
                .env("RDSH_VM_BRANCH", branch_hint.unwrap_or(""))
                .env("RDSH_VM_IMAGE", &self.cfg.image);
            if failover && !prev_worker.is_empty() {
                cmd.env("RDSH_VM_PREV_WORKER", prev_worker);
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

    async fn call_control(
        &self,
        method: &str,
        params: Value,
        idempotent: bool,
    ) -> Result<Value, String> {
        let conn = self.ensure_connected(None, None).await?;
        match conn.call(method, params.clone()).await {
            Ok(v) => Ok(v),
            Err(err) if err.is_recoverable() => {
                let new_conn = self
                    .ensure_connected(Some(conn.generation), None)
                    .await
                    .map_err(|re| format!("worker interrupted ({}) and reconnect failed: {re}", err.message()))?;
                if idempotent {
                    new_conn
                        .call(method, params)
                        .await
                        .map_err(|e| format!("after reconnect to '{}': {}", new_conn.worker, e.message()))
                } else {
                    Err(format!(
                        "worker '{}' interrupted during `{method}` ({}); reconnected to '{}', please retry",
                        conn.worker,
                        err.message(),
                        new_conn.worker
                    ))
                }
            }
            Err(err) => Err(err.message().to_owned()),
        }
    }

    async fn ensure_branch_ready(
        &self,
        branch: &str,
        failed_generation: Option<u64>,
    ) -> Result<Arc<RpcConn>, String> {
        let conn = self.ensure_connected(failed_generation, Some(branch)).await?;
        match self.hydrate_branch_on_conn(&conn, branch).await {
            Ok(()) => Ok(conn),
            Err(err) if err.is_recoverable() && failed_generation.is_none() => {
                let new_conn = self.ensure_connected(Some(conn.generation), Some(branch)).await?;
                self.hydrate_branch_on_conn(&new_conn, branch)
                    .await
                    .map_err(|e| e.message().to_owned())?;
                Ok(new_conn)
            }
            Err(err) => Err(err.message().to_owned()),
        }
    }

    async fn hydrate_branch_on_conn(&self, conn: &RpcConn, branch: &str) -> Result<(), RpcCallErr> {
        let lock = self.branch_lock(branch);
        let mut hydrated_gen = lock.lock().await;
        if *hydrated_gen == Some(conn.generation) {
            return Ok(());
        }

        let list_val = conn.call("branch.list", json!({})).await?;
        let exists = list_val.as_array().is_some_and(|arr| {
            arr.iter()
                .any(|b| b.get("name").and_then(Value::as_str) == Some(branch))
        });

        if !exists {
            if let Some(snap_id) = self.best_snapshot(branch) {
                conn.call(
                    "snapshot.pull",
                    json!({
                        "branch": branch,
                        "snapshot_id": snap_id,
                        "seed": self.cfg.seed,
                        "image": self.cfg.image,
                    }),
                )
                .await?;
            } else if let Some(seed) = &self.cfg.seed {
                let seed_exists = list_val.as_array().is_some_and(|arr| {
                    arr.iter()
                        .any(|b| b.get("name").and_then(Value::as_str) == Some(seed.as_str()))
                });
                if seed_exists {
                    conn.call("branch.fork", json!({ "src": seed, "dst": branch }))
                        .await?;
                } else {
                    conn.call(
                        "branch.create",
                        json!({
                            "name": branch,
                            "image": self.cfg.image,
                            "mem_mb": self.cfg.mem_mb,
                            "vcpus": self.cfg.vcpus,
                        }),
                    )
                    .await?;
                }
            } else {
                conn.call(
                    "branch.create",
                    json!({
                        "name": branch,
                        "image": self.cfg.image,
                        "mem_mb": self.cfg.mem_mb,
                        "vcpus": self.cfg.vcpus,
                    }),
                )
                .await?;
            }
        }

        conn.call(
            "branch.up",
            json!({
                "name": branch,
                "image": self.cfg.image,
                "mem_mb": self.cfg.mem_mb,
                "vcpus": self.cfg.vcpus,
                "auth": self.cfg.auth,
            }),
        )
        .await?;

        *hydrated_gen = Some(conn.generation);
        Ok(())
    }
}

/// Multi-branch `agentvm` provider sharing one persistent worker connection pool.
pub struct AgentVmProvider {
    name: String,
    pool: Arc<AgentVmWorkerPool>,
}

impl AgentVmProvider {
    pub fn new(name: String, cfg: AgentVmProviderConfig) -> Self {
        Self { name, pool: Arc::new(AgentVmWorkerPool::new(cfg)) }
    }

    fn parse_branch_summary(&self, v: &Value) -> Option<WorkspaceInfo> {
        let id = v.get("name").and_then(Value::as_str)?.to_owned();
        let state = v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("parked")
            .to_owned();
        let parent = v.get("parent").and_then(Value::as_str).map(str::to_owned);
        let detail = v
            .get("image")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Some(WorkspaceInfo {
            provider: self.name.clone(),
            id,
            state,
            parent,
            detail,
        })
    }
}

impl WorkspaceProvider for AgentVmProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> &'static str {
        "agentvm"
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
        Some(self.pool.default_cwd_path())
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<WorkspaceInfo>, String>> {
        Box::pin(async move {
            let val = self.pool.call_control("branch.list", json!({}), true).await?;
            let arr = val
                .as_array()
                .ok_or_else(|| "branch.list returned non-array response".to_owned())?;
            Ok(arr.iter().filter_map(|v| self.parse_branch_summary(v)).collect())
        })
    }

    fn create(&self, req: CreateWorkspace) -> BoxFuture<'_, Result<WorkspaceInfo, String>> {
        Box::pin(async move {
            let id = req.id.trim().to_owned();
            if id.is_empty() {
                return Err("workspace id must not be empty".into());
            }
            if let Some(seed) = req.options.get("seed").filter(|s| !s.trim().is_empty()) {
                let val = self
                    .pool
                    .call_control("branch.fork", json!({ "src": seed, "dst": id }), false)
                    .await?;
                let detail = val
                    .pointer("/meta/image")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| req.options.get("image").cloned());
                return Ok(WorkspaceInfo {
                    provider: self.name.clone(),
                    id,
                    state: "parked".into(),
                    parent: Some(seed.clone()),
                    detail,
                });
            }
            let image = req
                .options
                .get("image")
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| self.pool.cfg.image.clone());
            self.pool
                .call_control(
                    "branch.create",
                    json!({
                        "name": id,
                        "image": image,
                        "mem_mb": self.pool.cfg.mem_mb,
                        "vcpus": self.pool.cfg.vcpus,
                    }),
                    false,
                )
                .await?;
            Ok(WorkspaceInfo {
                provider: self.name.clone(),
                id,
                state: "parked".into(),
                parent: None,
                detail: Some(image),
            })
        })
    }

    fn fork(&self, src_id: &str, new_id: &str) -> BoxFuture<'_, Result<WorkspaceInfo, String>> {
        let src = src_id.trim().to_owned();
        let dst = new_id.trim().to_owned();
        Box::pin(async move {
            if src.is_empty() || dst.is_empty() {
                return Err("fork requires non-empty source and destination ids".into());
            }
            let val = self
                .pool
                .call_control("branch.fork", json!({ "src": src, "dst": dst }), false)
                .await?;
            let detail = val
                .pointer("/meta/image")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Ok(WorkspaceInfo {
                provider: self.name.clone(),
                id: dst,
                state: "parked".into(),
                parent: Some(src),
                detail,
            })
        })
    }

    fn park(&self, id: &str) -> BoxFuture<'_, Result<(), String>> {
        let id = id.trim().to_owned();
        Box::pin(async move {
            if id.is_empty() {
                return Err("workspace id must not be empty".into());
            }
            self.pool
                .call_control("branch.down", json!({ "name": id }), false)
                .await?;
            self.pool.clear_branch_hydrated(&id).await;
            Ok(())
        })
    }

    fn remove(&self, id: &str) -> BoxFuture<'_, Result<(), String>> {
        let id = id.trim().to_owned();
        Box::pin(async move {
            if id.is_empty() {
                return Err("workspace id must not be empty".into());
            }
            self.pool
                .call_control("branch.rm", json!({ "name": id }), false)
                .await?;
            self.pool.clear_branch_hydrated(&id).await;
            self.pool
                .notices
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .branches
                .remove(&id);
            Ok(())
        })
    }

    fn open(
        &self,
        id: &str,
        initial_checkpoint: Option<WorkspaceCheckpoint>,
    ) -> Result<Arc<dyn Workspace>, String> {
        let branch = id.trim();
        if branch.is_empty() {
            return Err("workspace id must not be empty".into());
        }
        if let Some(cp) = initial_checkpoint {
            self.pool.seed_checkpoint(branch, cp);
        }
        Ok(Arc::new(AgentVmWorkspace::from_pool(
            self.pool.clone(),
            branch.to_owned(),
        )))
    }
}

/// Branch-scoped workspace handle backed by a shared [`AgentVmWorkerPool`].
pub struct AgentVmWorkspace {
    pool: Arc<AgentVmWorkerPool>,
    branch: String,
}

impl AgentVmWorkspace {
    pub fn from_pool(pool: Arc<AgentVmWorkerPool>, branch: String) -> Self {
        Self { pool, branch }
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    async fn call_guest(&self, method: &str, params: Value, idempotent: bool) -> Result<Value, String> {
        let conn = self.pool.ensure_branch_ready(&self.branch, None).await?;
        match conn.call(method, params.clone()).await {
            Ok(v) => Ok(v),
            Err(err) if err.is_recoverable() => {
                let was_preempting = {
                    let n = self.pool.notices.lock().unwrap_or_else(|e| e.into_inner());
                    n.preempting
                };
                if was_preempting && self.pool.cfg.preempt_grace_secs > 0 {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(self.pool.cfg.preempt_grace_secs),
                        self.pool.flush_notify.notified(),
                    )
                    .await;
                }

                let new_conn = self
                    .pool
                    .ensure_branch_ready(&self.branch, Some(conn.generation))
                    .await
                    .map_err(|re| {
                        format!(
                            "worker interrupted ({}) and recovery failed: {re}",
                            err.message()
                        )
                    })?;

                if idempotent {
                    return new_conn
                        .call(method, params)
                        .await
                        .map_err(|e| {
                            format!("after worker failover to '{}': {}", new_conn.worker, e.message())
                        });
                }

                let snap_note = self
                    .pool
                    .best_snapshot(&self.branch)
                    .unwrap_or_else(|| "local-state".into());
                Err(format!(
                    "Spot worker was interrupted during `{method}` ({}); restored branch '{}' to checkpoint '{}' on worker '{}'. Verify workspace state and retry.",
                    err.message(),
                    self.branch,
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
        Some(self.pool.default_cwd_path())
    }

    fn read_file<'a>(
        &'a self,
        cwd: &'a Path,
        path: &'a str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> BoxFuture<'a, Result<String, String>> {
        let params = json!({
            "branch": self.branch,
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
            "branch": self.branch,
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
            "branch": self.branch,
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
            "branch": self.branch,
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
            "branch": self.branch,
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
            "branch": self.branch,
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
            "branch": self.branch,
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
        let params = json!({ "branch": self.branch, "id": id });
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
        let params = json!({ "branch": self.branch, "id": id });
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
            if !self.pool.cfg.checkpoint_on_turn_end && reason == "turn-end" {
                return Ok(None);
            }
            let conn = self
                .pool
                .ensure_branch_ready(&self.branch, None)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            let val = conn
                .call(
                    "snapshot.push",
                    json!({
                        "branch": self.branch,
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
                workspace_id: self.branch.clone(),
                snapshot_id: snap_id.clone(),
                tier: tier.as_str().to_owned(),
                node: conn.worker.clone(),
            };
            let mut n = self.pool.notices.lock().unwrap_or_else(|e| e.into_inner());
            let entry = n.branches.entry(self.branch.clone()).or_default();
            match tier {
                CheckpointTier::Source => entry.last_source_snapshot = Some(snap_id),
                CheckpointTier::Full => entry.last_full_snapshot = Some(snap_id),
            }
            Ok(Some(cp))
        })
    }

    fn take_pending_checkpoint(&self) -> Option<WorkspaceCheckpoint> {
        self.pool
            .notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .branches
            .get_mut(&self.branch)
            .and_then(|b| b.pending_trace_checkpoint.take())
    }
}
