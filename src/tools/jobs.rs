//! Background shell jobs: commands started with `run_in_background`, or still running when the
//! foreground limit passes. Output goes to a log file per job. The agent hears about jobs in
//! short `<background_jobs>` notes: which are still running at the start of each turn, and each
//! job's end as soon as it finishes (mid-turn, or in a turn of its own when the session is idle).

use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{Notify, mpsc},
    task::JoinHandle,
};

use super::{Tool, ToolCtx, ToolOutput, opt_u64, schema};
use crate::llm::{BoxFuture, ToolSpec};

/// Opening tag of every job note; clients show user messages starting with it as status lines.
pub const NOTE_TAG: &str = "<background_jobs>";
const NOTE_END: &str = "</background_jobs>";
/// Output lines quoted in a job's completion note.
const TAIL_LINES: usize = 10;
const TAIL_CHARS: usize = 1500;
/// Bounded queue between a job's stdout/stderr readers and its async log writer.
const LOG_QUEUE_CAPACITY: usize = 256;

/// Whether a user message is a job note written by the harness rather than by the user.
pub fn is_note(text: &str) -> bool {
    text.starts_with(NOTE_TAG)
}

/// The note without its tags, for display.
pub fn note_body(text: &str) -> &str {
    text.strip_prefix(NOTE_TAG).and_then(|t| t.strip_suffix(NOTE_END)).unwrap_or(text).trim()
}

/// Output of a running command, collected in memory until the command moves to the background,
/// then streamed asynchronously to the job's log file.
#[derive(Default)]
pub struct Capture {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    log_tx: Option<mpsc::Sender<Vec<u8>>>,
}

pub type SharedCapture = Arc<Mutex<Capture>>;

/// Copies `stream` into `capture` (`err` picks stderr) until it closes.
pub fn read_into<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut stream: R,
    capture: SharedCapture,
    err: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        let mut log_tx: Option<mpsc::Sender<Vec<u8>>> = None;
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if let Some(tx) = &log_tx {
                // A failed log write loses output, not the job.
                let _ = tx.send(buf[..n].to_vec()).await;
                continue;
            }
            let switched = {
                let mut c = capture.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(tx) = &c.log_tx {
                    Some(tx.clone())
                } else {
                    if err {
                        c.stderr.extend_from_slice(&buf[..n]);
                    } else {
                        c.stdout.extend_from_slice(&buf[..n]);
                    }
                    None
                }
            };
            if let Some(tx) = switched {
                let _ = tx.send(buf[..n].to_vec()).await;
                log_tx = Some(tx);
            }
        }
    })
}

struct Job {
    id: u32,
    command: String,
    started: Instant,
    log: PathBuf,
    pid: Option<u32>,
    /// Bytes of the log already returned by `job_output` (or shown when the job started).
    read: u64,
    killed: bool,
    end: Option<(String, Duration)>,
    /// Whether the agent has been told how the job ended.
    reported: bool,
}

/// The background jobs of one session.
pub struct Jobs {
    dir: PathBuf,
    next_id: AtomicU32,
    table: Mutex<Vec<Job>>,
    finished: Notify,
}

/// A running child process handed over to [`Jobs::adopt`].
pub struct RunningCommand {
    pub command: String,
    pub started: Instant,
    pub child: tokio::process::Child,
    pub capture: SharedCapture,
    pub readers: Vec<JoinHandle<()>>,
    pub deadline: Option<Instant>,
    /// Marks the initial buffered output as already shown to the caller.
    pub mark_initial_read: bool,
}

impl Jobs {
    /// @param dir where job logs are written (created on first use).
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self { dir, next_id: AtomicU32::new(1), table: Mutex::new(Vec::new()), finished: Notify::new() })
    }

    fn table(&self) -> std::sync::MutexGuard<'_, Vec<Job>> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes over a running command: its output so far starts the log, the rest follows via an
    /// async log writer task.
    ///
    /// @returns the job id, log path, and formatted output captured before adoption.
    pub async fn adopt(self: &Arc<Self>, running: RunningCommand) -> std::io::Result<(u32, PathBuf, String)> {
        let RunningCommand { command, started, mut child, capture, readers, deadline, mark_initial_read } = running;
        tokio::fs::create_dir_all(&self.dir).await?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let log = self.dir.join(format!("{id}.log"));
        let mut file = File::create(&log).await?;
        let (log_tx, mut log_rx) = mpsc::channel::<Vec<u8>>(LOG_QUEUE_CAPACITY);
        let (initial_stdout, initial_stderr) = {
            let mut c = capture.lock().unwrap_or_else(|e| e.into_inner());
            c.log_tx = Some(log_tx);
            (std::mem::take(&mut c.stdout), std::mem::take(&mut c.stderr))
        };
        let mut initial = Vec::with_capacity(initial_stdout.len() + initial_stderr.len() + 16);
        initial.extend_from_slice(&initial_stdout);
        if !initial_stderr.is_empty() {
            if !initial_stdout.is_empty() && !initial_stdout.ends_with(b"\n") {
                initial.push(b'\n');
            }
            initial.extend_from_slice(b"[stderr]\n");
            initial.extend_from_slice(&initial_stderr);
        }
        if !initial.is_empty() {
            file.write_all(&initial).await?;
            file.flush().await?;
        }
        let read = if mark_initial_read { initial.len() as u64 } else { 0 };
        let so_far = String::from_utf8_lossy(&initial).into_owned();
        let writer = tokio::spawn(async move {
            while let Some(chunk) = log_rx.recv().await {
                let _ = file.write_all(&chunk).await;
            }
            let _ = file.flush().await;
        });
        let pid = child.id();
        self.table().push(Job {
            id,
            command,
            started,
            log: log.clone(),
            pid,
            read,
            killed: false,
            end: None,
            reported: false,
        });
        let jobs = self.clone();
        tokio::spawn(async move {
            let status = match deadline {
                Some(d) => tokio::select! {
                    s = child.wait() => Some(s),
                    _ = tokio::time::sleep_until(d.into()) => None,
                },
                None => Some(child.wait().await),
            };
            if status.is_none() {
                super::bash::kill_group(pid);
                let _ = child.wait().await;
            }
            for r in readers {
                let _ = r.await;
            }
            // Release capture's sender so the log writer flushes and exits before completion is reported.
            capture.lock().unwrap_or_else(|e| e.into_inner()).log_tx = None;
            let _ = writer.await;
            let mut table = jobs.table();
            let Some(job) = table.iter_mut().find(|j| j.id == id) else { return };
            let how = match status {
                _ if job.killed => "killed".to_owned(),
                None => "timed out".to_owned(),
                Some(Ok(s)) => s.code().map_or_else(|| "terminated by signal".to_owned(), |c| format!("exit {c}")),
                Some(Err(e)) => format!("lost ({e})"),
            };
            job.end = Some((how, job.started.elapsed()));
            drop(table);
            jobs.finished.notify_one();
        });
        Ok((id, log, so_far))
    }

    /// Resolves when a job has finished since the last call (possibly before it).
    pub async fn finished(&self) {
        self.finished.notified().await
    }

    pub fn any_running(&self) -> bool {
        self.table().iter().any(|j| j.end.is_none())
    }

    /// Whether a finished job has not been reported to the agent yet.
    pub fn has_news(&self) -> bool {
        self.table().iter().any(|j| j.end.is_some() && !j.reported)
    }

    /// Completion lines for jobs that ended since the last call, each with its output's tail.
    pub async fn take_finished(&self) -> Vec<String> {
        let done: Vec<(u32, String, String, Duration, PathBuf)> = {
            let mut table = self.table();
            table
                .iter_mut()
                .filter(|j| j.end.is_some() && !j.reported)
                .map(|j| {
                    j.reported = true;
                    let (how, took) = j.end.as_ref().expect("filtered on end");
                    (j.id, j.command.clone(), how.clone(), *took, j.log.clone())
                })
                .collect()
        };
        let mut lines = Vec::with_capacity(done.len());
        for (id, command, how, took, log) in done {
            let tail = tail(&log).await;
            let mut line = format!("job {id} `{}` finished: {how} after {}.", short(&command), clock(took));
            if tail.is_empty() {
                line.push_str(" No output.");
            } else {
                line.push_str(&format!(" Last output:\n{tail}\n(job_output {id} for the rest)"));
            }
            lines.push(line);
        }
        lines
    }

    /// One line naming the jobs still running and for how long, or None when none are.
    pub fn running_line(&self) -> Option<String> {
        let table = self.table();
        let running: Vec<String> = table
            .iter()
            .filter(|j| j.end.is_none())
            .map(|j| format!("job {} `{}` ({})", j.id, short(&j.command), clock(j.started.elapsed())))
            .collect();
        (!running.is_empty()).then(|| format!("Still running: {}", running.join(", ")))
    }

    /// The note for the start of a turn, or None when there is nothing to say.
    pub async fn turn_note(&self) -> Option<String> {
        let mut lines = self.take_finished().await;
        if let Some(r) = self.running_line() {
            lines.push(r);
        }
        note(lines)
    }

    /// The note for jobs that finished mid-turn, or None.
    pub async fn finished_note(&self) -> Option<String> {
        note(self.take_finished().await)
    }

    /// Kills every running job (the session is going away).
    pub fn kill_all(&self) {
        for j in self.table().iter_mut().filter(|j| j.end.is_none()) {
            j.killed = true;
            super::bash::kill_group(j.pid);
        }
    }

    async fn output(&self, id: u32) -> Result<String, String> {
        let (log, offset) = {
            let table = self.table();
            let job = table.iter().find(|j| j.id == id).ok_or_else(|| format!("no job {id}"))?;
            (job.log.clone(), job.read)
        };
        let mut bytes = Vec::new();
        if let Ok(mut f) = File::open(&log).await {
            let _ = f.seek(SeekFrom::Start(offset)).await;
            let _ = f.read_to_end(&mut bytes).await;
        }
        let new_offset = offset + bytes.len() as u64;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let status = {
            let mut table = self.table();
            let job = table.iter_mut().find(|j| j.id == id).ok_or_else(|| format!("no job {id}"))?;
            job.read = job.read.max(new_offset);
            match &job.end {
                None => format!("job {id} running for {}", clock(job.started.elapsed())),
                Some((how, took)) => {
                    job.reported = true;
                    format!("job {id} finished: {how} after {}", clock(*took))
                }
            }
        };
        let body = if text.trim().is_empty() { "(no new output)".to_owned() } else { text };
        Ok(format!("[{status}; log {}]\n{body}", log.display()))
    }

    fn kill(&self, id: u32) -> Result<String, String> {
        let mut table = self.table();
        let job = table.iter_mut().find(|j| j.id == id).ok_or_else(|| format!("no job {id}"))?;
        if let Some((how, _)) = &job.end {
            return Ok(format!("job {id} already finished: {how}"));
        }
        job.killed = true;
        // The agent asked for this, so it needs no completion note.
        job.reported = true;
        super::bash::kill_group(job.pid);
        Ok(format!("killed job {id}"))
    }
}

fn note(lines: Vec<String>) -> Option<String> {
    (!lines.is_empty()).then(|| format!("{NOTE_TAG}\n{}\n{NOTE_END}", lines.join("\n")))
}

/// First line of a command, shortened for notes.
fn short(command: &str) -> String {
    let first = command.lines().next().unwrap_or("").trim();
    if first.chars().count() > 60 || command.trim().lines().count() > 1 {
        format!("{}…", first.chars().take(60).collect::<String>())
    } else {
        first.to_owned()
    }
}

/// `41s`, `3m12s`, `1h04m`.
pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s / 60 % 60),
    }
}

/// The last lines of a log, at most `TAIL_CHARS`.
async fn tail(log: &Path) -> String {
    let Ok(mut f) = File::open(log).await else { return String::new() };
    let len = f.metadata().await.map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(TAIL_CHARS as u64 * 4))).await;
    let mut bytes = Vec::new();
    let _ = f.read_to_end(&mut bytes).await;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let kept = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    let n = kept.chars().count();
    if n > TAIL_CHARS { kept.chars().skip(n - TAIL_CHARS).collect() } else { kept }
}

fn job_id(args: &Value) -> Result<u32, String> {
    opt_u64(args, "id")?.map(|n| n as u32).ok_or_else(|| "missing required integer argument `id`".to_owned())
}

fn id_schema() -> Value {
    schema(json!({"id": {"type": "integer", "description": "Job number"}}), &["id"])
}

enum JobBackend {
    Local(Arc<Jobs>),
    Remote(Arc<dyn crate::workspace::Workspace>),
}

/// `job_output`: a background job's status and the output it wrote since the last check.
pub struct JobOutput {
    backend: JobBackend,
}

impl JobOutput {
    pub fn new(jobs: Arc<Jobs>) -> Self {
        Self { backend: JobBackend::Local(jobs) }
    }

    pub fn with_workspace(workspace: Arc<dyn crate::workspace::Workspace>) -> Self {
        Self { backend: JobBackend::Remote(workspace) }
    }
}

impl Tool for JobOutput {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_output".into(),
            description: "Status of a background bash job and the output it produced since you last checked.".into(),
            parameters: id_schema(),
        }
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        Some(args.get("id").map(|id| format!("job {id}")).unwrap_or_default())
    }

    fn run<'a>(&'a self, args: Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let id = match job_id(&args) {
                Ok(id) => id,
                Err(e) => return ToolOutput::err(e),
            };
            let res = match &self.backend {
                JobBackend::Local(jobs) => jobs.output(id).await,
                JobBackend::Remote(ws) => ws.remote_job_output(id).await,
            };
            ToolOutput::from_result(res)
        })
    }
}

/// `job_kill`: stops a background job and everything it started.
pub struct JobKill {
    backend: JobBackend,
}

impl JobKill {
    pub fn new(jobs: Arc<Jobs>) -> Self {
        Self { backend: JobBackend::Local(jobs) }
    }

    pub fn with_workspace(workspace: Arc<dyn crate::workspace::Workspace>) -> Self {
        Self { backend: JobBackend::Remote(workspace) }
    }
}

impl Tool for JobKill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "job_kill".into(),
            description: "Stop a background bash job and its child processes.".into(),
            parameters: id_schema(),
        }
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        Some(args.get("id").map(|id| format!("job {id}")).unwrap_or_default())
    }

    fn run<'a>(&'a self, args: Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let id = match job_id(&args) {
                Ok(id) => id,
                Err(e) => return ToolOutput::err(e),
            };
            let res = match &self.backend {
                JobBackend::Local(jobs) => jobs.kill(id),
                JobBackend::Remote(ws) => ws.remote_job_kill(id).await,
            };
            ToolOutput::from_result(res)
        })
    }
}
