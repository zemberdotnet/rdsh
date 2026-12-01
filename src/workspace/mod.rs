//! Execution & filesystem backend abstraction for `rdsh` (`LocalWorkspace` and `AgentVmWorkspace`).

#![forbid(unsafe_code)]

pub mod agentvm;

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Pluggable workspace backend configuration (`~/.config/rdsh/config.json` -> `"workspace"`).
///
/// Any workspace implementation (local host, `agentvm` microVM, E2B, Modal, Docker, mock)
/// plugs into `rdsh` through this tagged config and the [`Workspace`] trait.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum WorkspaceConfig {
    /// Direct execution on the local host OS (default).
    Local,
    /// Branchable Linux microVM backed by `agentvm serve --stdio`.
    Agentvm(agentvm::AgentVmConfig),
}

impl WorkspaceConfig {
    /// True when this workspace executes remotely/isolated rather than on the host OS.
    pub fn is_remote(&self) -> bool {
        !matches!(self, Self::Local)
    }

    /// Default working directory inside the workspace, if it differs from the host cwd.
    pub fn default_cwd(&self) -> Option<&Path> {
        match self {
            Self::Local => None,
            Self::Agentvm(_) => Some(Path::new("/workspace/work")),
        }
    }
}

/// Instantiates the concrete [`Workspace`] implementation for the configured backend.
pub fn build(
    cfg: Option<&WorkspaceConfig>,
    default_ssh_program: &str,
    initial_checkpoint: Option<WorkspaceCheckpoint>,
) -> Arc<dyn Workspace> {
    match cfg {
        None | Some(WorkspaceConfig::Local) => Arc::new(LocalWorkspace),
        Some(WorkspaceConfig::Agentvm(vm_cfg)) => {
            let mut vm_cfg = vm_cfg.clone();
            if vm_cfg.ssh_program.is_empty() {
                vm_cfg.ssh_program = default_ssh_program.to_owned();
            }
            Arc::new(agentvm::AgentVmWorkspace::new(vm_cfg, initial_checkpoint))
        }
    }
}

/// Applies `--vm*` CLI overrides onto the generic [`WorkspaceConfig`] slot.
pub fn apply_vm_args(
    workspace: &mut Option<WorkspaceConfig>,
    default_ssh_program: &str,
    vm: &crate::cli::VmArgs,
) {
    let Some(branch) = &vm.vm_branch else {
        return;
    };
    let mut cfg = match workspace.take() {
        Some(WorkspaceConfig::Agentvm(existing)) => existing,
        _ => agentvm::AgentVmConfig::default(),
    };
    cfg.branch = branch.clone();
    cfg.ssh_program = default_ssh_program.to_owned();
    if !vm.vm_workers.is_empty() {
        cfg.workers = vm.vm_workers.clone();
    }
    if let Some(seed) = &vm.vm_seed {
        cfg.seed = Some(seed.clone());
    }
    if let Some(image) = &vm.vm_image {
        cfg.image = image.clone();
    }
    if let Some(provider_cmd) = &vm.vm_provider_cmd {
        cfg.worker_provider_cmd = Some(provider_cmd.clone());
    }
    *workspace = Some(WorkspaceConfig::Agentvm(cfg));
}

/// Snapshot durability tier for remote workspaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointTier {
    Source,
    Full,
}

impl CheckpointTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Full => "full",
        }
    }
}

/// Durable snapshot checkpoint recorded in the `rdsh` session trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCheckpoint {
    pub branch: String,
    pub snapshot_id: String,
    pub tier: String,
    pub worker: String,
}

/// Result of a foreground shell command executed on a remote workspace.
#[derive(Clone, Debug)]
pub struct RemoteExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

/// Result of starting a background job on a remote workspace.
#[derive(Clone, Debug)]
pub struct RemoteJobStarted {
    pub id: u32,
    pub log_path: String,
}

/// Abstract workspace backend behind file, search, shell, and background-job tools.
pub trait Workspace: Send + Sync {
    /// True when backed by a remote/isolated worker (e.g. `agentvm` microVM) rather than host OS.
    fn is_remote(&self) -> bool {
        false
    }

    /// OS label reported in runtime context (`linux` for microVMs, host OS for local).
    fn platform(&self) -> &'static str {
        std::env::consts::OS
    }

    /// Default working directory inside the workspace, if it differs from the host cwd.
    fn default_cwd(&self) -> Option<&Path> {
        None
    }

    fn read_file<'a>(
        &'a self,
        cwd: &'a Path,
        path: &'a str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> BoxFuture<'a, Result<String, String>>;

    fn write_file<'a>(
        &'a self,
        cwd: &'a Path,
        path: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>>;

    /// Returns `(message, optional_edit_line)` so structured UI metadata stays intact on remote VMs.
    fn edit_file<'a>(
        &'a self,
        cwd: &'a Path,
        path: &'a str,
        old_string: &'a str,
        new_string: &'a str,
        replace_all: bool,
    ) -> BoxFuture<'a, Result<(String, Option<usize>), String>>;

    fn glob<'a>(
        &'a self,
        cwd: &'a Path,
        pattern: &'a str,
        path: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, String>>;

    fn grep<'a>(
        &'a self,
        cwd: &'a Path,
        pattern: &'a str,
        path: Option<&'a str>,
        glob: Option<&'a str>,
        case_insensitive: bool,
    ) -> BoxFuture<'a, Result<String, String>>;

    /// Executes a command on a remote workspace (only called when `is_remote()` is true).
    fn remote_exec<'a>(
        &'a self,
        _cwd: &'a Path,
        _command: &'a str,
        _timeout: Option<Duration>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<RemoteExecOutput, String>> {
        Box::pin(async { Err("remote_exec not supported on local workspace".into()) })
    }

    fn remote_job_start<'a>(
        &'a self,
        _cwd: &'a Path,
        _command: &'a str,
        _timeout: Option<Duration>,
    ) -> BoxFuture<'a, Result<RemoteJobStarted, String>> {
        Box::pin(async { Err("remote jobs not supported on local workspace".into()) })
    }

    fn remote_job_output<'a>(&'a self, _id: u32) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async { Err("remote jobs not supported on local workspace".into()) })
    }

    fn remote_job_kill<'a>(&'a self, _id: u32) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async { Err("remote jobs not supported on local workspace".into()) })
    }

    /// Triggers a durable checkpoint (e.g. Kopia S3 push) at clean turn boundaries.
    fn checkpoint<'a>(
        &'a self,
        _tier: CheckpointTier,
        _reason: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<WorkspaceCheckpoint>>> {
        Box::pin(async { Ok(None) })
    }

    /// Returns any newly landed checkpoint (e.g. from an async spot-preemption flush) to record in trace.
    fn take_pending_checkpoint(&self) -> Option<WorkspaceCheckpoint> {
        None
    }
}

/// Default local-host workspace using direct filesystem & `ignore` walker calls.
pub struct LocalWorkspace;

const DEFAULT_READ_LIMIT: u64 = 2000;
const MAX_LINE_CHARS: usize = 2000;
const MAX_GLOB_RESULTS: usize = 500;
const MAX_GREP_MATCHES: usize = 300;
const MAX_MATCH_LINE_CHARS: usize = 300;
const MAX_GREP_FILE_BYTES: u64 = 10 * 1024 * 1024;

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    crate::tools::resolve_path(cwd, p)
}

fn walker(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build()
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned()
}

impl Workspace for LocalWorkspace {
    fn read_file<'a>(
        &'a self,
        cwd: &'a Path,
        raw: &'a str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let path = resolve(cwd, raw);
            let meta = tokio::fs::metadata(&path).await.map_err(|e| format!("{raw}: {e}"))?;
            if meta.is_dir() {
                let mut rd = tokio::fs::read_dir(&path).await.map_err(|e| format!("{raw}: {e}"))?;
                let mut names = Vec::new();
                while let Some(entry) = rd.next_entry().await.map_err(|e| e.to_string())? {
                    let dir = entry.file_type().await.is_ok_and(|t| t.is_dir());
                    names.push(format!(
                        "{}{}",
                        entry.file_name().to_string_lossy(),
                        if dir { "/" } else { "" }
                    ));
                }
                names.sort();
                return Ok(format!("{raw} is a directory:\n{}", names.join("\n")));
            }
            let bytes = tokio::fs::read(&path).await.map_err(|e| format!("{raw}: {e}"))?;
            if bytes[..bytes.len().min(8000)].contains(&0) {
                return Ok(format!("{raw} is a binary file ({} bytes)", bytes.len()));
            }
            let text = String::from_utf8_lossy(&bytes);
            if text.is_empty() {
                return Ok(format!("{raw} is empty"));
            }
            let offset = offset.unwrap_or(1).max(1) as usize;
            let limit = limit.unwrap_or(DEFAULT_READ_LIMIT).max(1) as usize;
            let total = text.lines().count();
            if offset > total {
                return Err(format!("offset {offset} is past the end of {raw} ({total} lines)"));
            }
            let mut out = String::new();
            for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
                let line: String = if line.chars().count() > MAX_LINE_CHARS {
                    line.chars().take(MAX_LINE_CHARS).chain("…".chars()).collect()
                } else {
                    line.to_owned()
                };
                out.push_str(&format!("{:>6}\t{line}\n", i + 1));
            }
            let shown_end = (offset - 1 + limit).min(total);
            if shown_end < total {
                out.push_str(&format!(
                    "… {} more lines (continue with offset {})\n",
                    total - shown_end,
                    shown_end + 1
                ));
            }
            Ok(out)
        })
    }

    fn write_file<'a>(
        &'a self,
        cwd: &'a Path,
        raw: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let path = resolve(cwd, raw);
            let existed = tokio::fs::try_exists(&path).await.unwrap_or(false);
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|e| format!("{raw}: {e}"))?;
            }
            tokio::fs::write(&path, content).await.map_err(|e| format!("{raw}: {e}"))?;
            Ok(format!(
                "{} {raw} ({} lines)",
                if existed { "Overwrote" } else { "Created" },
                content.lines().count()
            ))
        })
    }

    fn edit_file<'a>(
        &'a self,
        cwd: &'a Path,
        raw: &'a str,
        old: &'a str,
        new: &'a str,
        all: bool,
    ) -> BoxFuture<'a, Result<(String, Option<usize>), String>> {
        Box::pin(async move {
            if old.is_empty() {
                return Err("old_string must not be empty; use write_file to create files".into());
            }
            if old == new {
                return Err("old_string and new_string are identical".into());
            }
            let path = resolve(cwd, raw);
            let text = tokio::fs::read_to_string(&path).await.map_err(|e| format!("{raw}: {e}"))?;
            let count = text.matches(old).count();
            match count {
                0 => return Err(format!("old_string not found in {raw}")),
                n if n > 1 && !all => {
                    return Err(format!(
                        "old_string matches {n} times in {raw}; add surrounding context or set replace_all"
                    ));
                }
                _ => {}
            }
            let first = text.find(old).unwrap_or(0);
            let line = text[..first].matches('\n').count() + 1;
            let updated = if all { text.replace(old, new) } else { text.replacen(old, new, 1) };
            tokio::fs::write(&path, updated).await.map_err(|e| format!("{raw}: {e}"))?;
            Ok((
                format!(
                    "Edited {raw}:{line} ({} replacement{})",
                    if all { count } else { 1 },
                    if all && count != 1 { "s" } else { "" }
                ),
                Some(line),
            ))
        })
    }

    fn glob<'a>(
        &'a self,
        cwd: &'a Path,
        pattern: &'a str,
        path: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String, String>> {
        let root = path.map_or_else(|| cwd.to_path_buf(), |p| resolve(cwd, p));
        let pattern = pattern.to_owned();
        Box::pin(async move {
            let res = tokio::task::spawn_blocking(move || glob_sync(&root, &pattern)).await;
            res.unwrap_or_else(|e| Err(format!("glob task failed: {e}")))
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
        let root = path.map_or_else(|| cwd.to_path_buf(), |p| resolve(cwd, p));
        let cwd = cwd.to_path_buf();
        let pattern = pattern.to_owned();
        let filter = glob.map(str::to_owned);
        Box::pin(async move {
            let res = tokio::task::spawn_blocking(move || {
                grep_sync(&cwd, &root, &pattern, filter.as_deref(), case_insensitive)
            })
            .await;
            res.unwrap_or_else(|e| Err(format!("grep task failed: {e}")))
        })
    }
}

fn glob_sync(root: &Path, pattern: &str) -> Result<String, String> {
    let matcher = globset::Glob::new(pattern).map_err(|e| e.to_string())?.compile_matcher();
    let mut hits: Vec<(std::time::SystemTime, String)> = walker(root)
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|e| {
            let r = rel(root, e.path());
            matcher.is_match(&r).then(|| {
                let mtime = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                (mtime, r)
            })
        })
        .collect();
    if hits.is_empty() {
        return Ok(format!("No files match {pattern}"));
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total = hits.len();
    let mut out: Vec<String> = hits.into_iter().take(MAX_GLOB_RESULTS).map(|(_, p)| p).collect();
    if total > MAX_GLOB_RESULTS {
        out.push(format!("… {} more files", total - MAX_GLOB_RESULTS));
    }
    Ok(out.join("\n"))
}

fn grep_sync(
    cwd: &Path,
    root: &Path,
    pattern: &str,
    filter: Option<&str>,
    ci: bool,
) -> Result<String, String> {
    let re = regex::RegexBuilder::new(pattern)
        .case_insensitive(ci)
        .build()
        .map_err(|e| e.to_string())?;
    let filter = filter
        .map(|g| globset::Glob::new(g).map(|g| g.compile_matcher()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut total = 0usize;
    for entry in walker(root).filter_map(Result::ok) {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if let Some(f) = &filter
            && !f.is_match(rel(root, path))
            && !f.is_match(path.file_name().unwrap_or_default())
        {
            continue;
        }
        let Ok(meta) = std::fs::metadata(path) else { continue };
        if meta.len() > MAX_GREP_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else { continue };
        if bytes[..bytes.len().min(8000)].contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let shown = rel(cwd, path);
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                total += 1;
                if out.len() < MAX_GREP_MATCHES {
                    let mut l: String = line.chars().take(MAX_MATCH_LINE_CHARS).collect();
                    if line.chars().count() > MAX_MATCH_LINE_CHARS {
                        l.push('…');
                    }
                    out.push(format!("{shown}:{}: {}", i + 1, l.trim_end()));
                }
            }
        }
    }
    if out.is_empty() {
        return Ok(format!("No matches for {pattern}"));
    }
    if total > out.len() {
        out.push(format!(
            "… {} more matches; narrow the pattern or path",
            total - out.len()
        ));
    }
    Ok(out.join("\n"))
}
