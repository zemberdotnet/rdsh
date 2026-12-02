//! JSON-RPC 2.0 transport abstraction and stdio implementation for MCP servers.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::{Mutex as AsyncMutex, oneshot},
    task::{AbortHandle, JoinHandle},
};
use tokio_util::sync::CancellationToken;

use crate::llm::BoxFuture;

const STDERR_TAIL_LINES: usize = 8;
const STDERR_LINE_MAX_CHARS: usize = 256;

#[derive(Default)]
struct PendingState {
    waiters: HashMap<u64, oneshot::Sender<Result<Value>>>,
    closed: Option<String>,
}

type SharedPending = Arc<Mutex<PendingState>>;

/// Minimal transport interface for MCP JSON-RPC 2.0 communication.
pub trait McpTransport: Send + Sync {
    fn request<'a>(
        &'a self,
        method: &'a str,
        params: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value>>;

    fn notify<'a>(&'a self, method: &'a str, params: Option<Value>) -> BoxFuture<'a, Result<()>>;

    fn close<'a>(&'a self) -> BoxFuture<'a, ()>;
}

/// Newline-delimited JSON-RPC 2.0 transport over a child process's stdin/stdout.
pub struct StdioTransport {
    stdin: AsyncMutex<Option<ChildStdin>>,
    child: AsyncMutex<Option<Child>>,
    pending: SharedPending,
    next_id: AtomicU64,
    reader_task: JoinHandle<()>,
    stderr_abort: AbortHandle,
}

impl StdioTransport {
    pub fn spawn(command: &str, args: &[String], env: &BTreeMap<String, String>) -> Result<Self> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().with_context(|| format!("spawning MCP server `{command}`"))?;
        let stdin = child.stdin.take().context("MCP child missing stdin pipe")?;
        let stdout = child.stdout.take().context("MCP child missing stdout pipe")?;
        let stderr = child.stderr.take().context("MCP child missing stderr pipe")?;

        let pending: SharedPending = Arc::new(Mutex::new(PendingState::default()));
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));

        let stderr_task = tokio::spawn(drain_stderr(stderr, stderr_tail.clone()));
        let stderr_abort = stderr_task.abort_handle();
        let reader_task = tokio::spawn(read_stdout(stdout, pending.clone(), stderr_tail, stderr_task));

        Ok(Self {
            stdin: AsyncMutex::new(Some(stdin)),
            child: AsyncMutex::new(Some(child)),
            pending,
            next_id: AtomicU64::new(1),
            reader_task,
            stderr_abort,
        })
    }

    async fn write_frame(&self, frame: &Value) -> Result<()> {
        let mut line = serde_json::to_string(frame).context("serializing MCP JSON-RPC message")?;
        line.push('\n');
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or_else(|| anyhow!("MCP transport is closed"))?;
        stdin.write_all(line.as_bytes()).await.context("writing to MCP server stdin")?;
        stdin.flush().await.context("flushing MCP server stdin")?;
        Ok(())
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.stderr_abort.abort();
    }
}

impl McpTransport for StdioTransport {
    fn request<'a>(
        &'a self,
        method: &'a str,
        params: Option<Value>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            {
                let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(reason) = &state.closed {
                    bail!("{reason}");
                }
                state.waiters.insert(id, tx);
            }
            let guard = PendingGuard { pending: &self.pending, id };

            let frame = match params {
                Some(p) => json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": p }),
                None => json!({ "jsonrpc": "2.0", "id": id, "method": method }),
            };
            if let Err(write_err) = self.write_frame(&frame).await {
                // If the child exited right as we wrote, prefer the stdout/stderr close reason.
                if let Some(reason) = self.pending.lock().unwrap_or_else(|e| e.into_inner()).closed.clone() {
                    bail!("{reason}");
                }
                return Err(write_err);
            }

            let out = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(anyhow!("MCP request `{method}` cancelled")),
                res = rx => match res {
                    Ok(v) => v,
                    Err(_) => Err(anyhow!("MCP server closed connection before replying to `{method}`")),
                },
                _ = tokio::time::sleep(timeout) => {
                    Err(anyhow!("MCP request `{method}` timed out after {}s", timeout.as_secs_f64()))
                }
            };
            drop(guard);
            out
        })
    }

    fn notify<'a>(&'a self, method: &'a str, params: Option<Value>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let frame = match params {
                Some(p) => json!({ "jsonrpc": "2.0", "method": method, "params": p }),
                None => json!({ "jsonrpc": "2.0", "method": method }),
            };
            self.write_frame(&frame).await
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            *self.stdin.lock().await = None;
            self.reader_task.abort();
            self.stderr_abort.abort();
            close_pending(&self.pending, "MCP transport closed");
            if let Some(mut child) = self.child.lock().await.take() {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            }
        })
    }
}

struct PendingGuard<'a> {
    pending: &'a SharedPending,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        state.waiters.remove(&self.id);
    }
}

async fn read_stdout(
    stdout: ChildStdout,
    pending: SharedPending,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    stderr_task: JoinHandle<()>,
) {
    let mut lines = BufReader::new(stdout).lines();
    let close_reason = loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                // Responses carry an `id` and no `method` (ignore notifications and server requests).
                if msg.get("method").is_some() {
                    continue;
                }
                let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let tx = pending.lock().unwrap_or_else(|e| e.into_inner()).waiters.remove(&id);
                if let Some(tx) = tx {
                    let _ = tx.send(parse_response(msg));
                }
            }
            Ok(None) => {
                // Give stderr a brief chance to finish flushing exit diagnostics.
                let _ = tokio::time::timeout(Duration::from_millis(200), stderr_task).await;
                break format_eof_error(&stderr_tail);
            }
            Err(e) => break format!("reading MCP server stdout: {e}"),
        }
    };
    close_pending(&pending, &close_reason);
}

fn parse_response(msg: Value) -> Result<Value> {
    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err.get("message").and_then(Value::as_str).unwrap_or("unknown MCP error");
        if let Some(data) = err.get("data").filter(|v| !v.is_null()) {
            bail!("MCP error ({code}): {message} ({data})");
        }
        bail!("MCP error ({code}): {message}");
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

async fn drain_stderr(stderr: ChildStderr, tail: Arc<Mutex<VecDeque<String>>>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let clipped: String = trimmed.chars().take(STDERR_LINE_MAX_CHARS).collect();
        let mut buf = tail.lock().unwrap_or_else(|e| e.into_inner());
        if buf.len() == STDERR_TAIL_LINES {
            buf.pop_front();
        }
        buf.push_back(clipped);
    }
}

fn format_eof_error(stderr_tail: &Mutex<VecDeque<String>>) -> String {
    let buf = stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
    if buf.is_empty() {
        "MCP server closed connection".into()
    } else {
        let snippet = buf.iter().cloned().collect::<Vec<_>>().join(" | ");
        format!("MCP server closed connection (stderr: {snippet})")
    }
}

fn close_pending(pending: &SharedPending, reason: &str) {
    let drained: Vec<_> = {
        let mut state = pending.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed.is_none() {
            state.closed = Some(reason.to_owned());
        }
        state.waiters.drain().collect()
    };
    for (_, tx) in drained {
        let _ = tx.send(Err(anyhow!("{reason}")));
    }
}
