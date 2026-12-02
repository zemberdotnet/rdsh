//! Execution & filesystem backend abstraction for `rdsh` (`Workspace`, `WorkspaceProvider`, `WorkspaceRegistry`).

#![forbid(unsafe_code)]

pub mod agentvm;

use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Generic pointer to a workspace managed by a registered provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct WorkspaceRef {
    pub provider: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cwd: Option<String>,
}

/// Lifecycle actions supported by a [`WorkspaceProvider`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProviderCaps {
    pub can_list: bool,
    pub can_create: bool,
    pub can_fork: bool,
    pub can_park: bool,
    pub can_remove: bool,
}

/// Summary of one workspace reported by a provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct WorkspaceInfo {
    pub provider: String,
    pub id: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
}

/// Summary of one configured provider and its current workspaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProviderSummary {
    pub name: String,
    pub kind: String,
    pub caps: ProviderCaps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub default_cwd: Option<String>,
    pub workspaces: Vec<WorkspaceInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
}

/// Parameters for creating a new workspace on a provider.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CreateWorkspace {
    pub id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(test, ts(optional, type = "Record<string, string>"))]
    pub options: BTreeMap<String, String>,
}

/// Tagged workspace provider configuration (`~/.config/rdsh/config.json` -> `"workspace_providers"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderConfig {
    /// Direct execution on the local host OS (always registered implicitly as `"local"`).
    Local,
    /// Multi-workspace microVM provider backed by `agentvm serve --stdio`.
    Agentvm(agentvm::AgentVmProviderConfig),
}

/// Manages a family of workspaces and opens [`Workspace`] handles for individual sessions.
pub trait WorkspaceProvider: Send + Sync {
    fn name(&self) -> &str;
    fn kind(&self) -> &'static str;
    fn caps(&self) -> ProviderCaps;
    fn default_cwd(&self) -> Option<&Path> {
        None
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<WorkspaceInfo>, String>>;
    fn create(&self, req: CreateWorkspace) -> BoxFuture<'_, Result<WorkspaceInfo, String>>;
    fn fork(&self, src_id: &str, new_id: &str) -> BoxFuture<'_, Result<WorkspaceInfo, String>>;
    fn park(&self, id: &str) -> BoxFuture<'_, Result<(), String>>;
    fn remove(&self, id: &str) -> BoxFuture<'_, Result<(), String>>;
    fn open(
        &self,
        id: &str,
        initial_checkpoint: Option<WorkspaceCheckpoint>,
    ) -> Result<Arc<dyn Workspace>, String>;
}

/// Built-in local host provider (always registered as `"local"`).
pub struct LocalProvider;

impl WorkspaceProvider for LocalProvider {
    fn name(&self) -> &str {
        "local"
    }

    fn kind(&self) -> &'static str {
        "local"
    }

    fn caps(&self) -> ProviderCaps {
        ProviderCaps::default()
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<WorkspaceInfo>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn create(&self, _req: CreateWorkspace) -> BoxFuture<'_, Result<WorkspaceInfo, String>> {
        Box::pin(async { Err("local provider does not support creating workspaces".into()) })
    }

    fn fork(&self, _src_id: &str, _new_id: &str) -> BoxFuture<'_, Result<WorkspaceInfo, String>> {
        Box::pin(async { Err("local provider does not support forking workspaces".into()) })
    }

    fn park(&self, _id: &str) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("local provider does not support parking workspaces".into()) })
    }

    fn remove(&self, _id: &str) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("local provider does not support removing workspaces".into()) })
    }

    fn open(
        &self,
        _id: &str,
        _initial_checkpoint: Option<WorkspaceCheckpoint>,
    ) -> Result<Arc<dyn Workspace>, String> {
        Ok(Arc::new(LocalWorkspace))
    }
}

/// Registry of workspace providers owned by the hub (or headless runner).
pub struct WorkspaceRegistry {
    providers: BTreeMap<String, Arc<dyn WorkspaceProvider>>,
}

impl Default for WorkspaceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceRegistry {
    pub fn new() -> Self {
        let mut providers: BTreeMap<String, Arc<dyn WorkspaceProvider>> = BTreeMap::new();
        providers.insert("local".into(), Arc::new(LocalProvider));
        Self { providers }
    }

    pub fn from_config(
        configs: &BTreeMap<String, ProviderConfig>,
        default_ssh_program: &str,
    ) -> Self {
        let mut reg = Self::new();
        for (name, pcfg) in configs {
            match pcfg {
                ProviderConfig::Local => {}
                ProviderConfig::Agentvm(vm_cfg) => {
                    let mut vm_cfg = vm_cfg.clone();
                    if vm_cfg.ssh_program.is_empty() {
                        vm_cfg.ssh_program = default_ssh_program.to_owned();
                    }
                    reg.register(Arc::new(agentvm::AgentVmProvider::new(name.clone(), vm_cfg)));
                }
            }
        }
        reg
    }

    pub fn register(&mut self, provider: Arc<dyn WorkspaceProvider>) {
        self.providers.insert(provider.name().to_owned(), provider);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn WorkspaceProvider>> {
        self.providers.get(name)
    }

    pub fn has_remote_providers(&self) -> bool {
        self.providers.values().any(|p| p.kind() != "local")
    }

    pub fn default_cwd(&self, provider: &str) -> Option<&Path> {
        self.providers.get(provider).and_then(|p| p.default_cwd())
    }

    pub fn open(
        &self,
        ws_ref: Option<&WorkspaceRef>,
        initial_checkpoint: Option<WorkspaceCheckpoint>,
    ) -> Result<Arc<dyn Workspace>, String> {
        let Some(ws_ref) = ws_ref else {
            return Ok(Arc::new(LocalWorkspace));
        };
        if ws_ref.provider == "local" {
            return Ok(Arc::new(LocalWorkspace));
        }
        let provider = self
            .providers
            .get(&ws_ref.provider)
            .ok_or_else(|| format!("unknown workspace provider '{}'", ws_ref.provider))?;
        provider.open(&ws_ref.id, initial_checkpoint)
    }

    pub async fn list_all(&self) -> Vec<ProviderSummary> {
        let mut ordered: Vec<&Arc<dyn WorkspaceProvider>> = Vec::with_capacity(self.providers.len());
        if let Some(local) = self.providers.get("local") {
            ordered.push(local);
        }
        for (name, p) in &self.providers {
            if name != "local" {
                ordered.push(p);
            }
        }

        let futs = ordered.into_iter().map(|p| async move {
            let caps = p.caps();
            let (workspaces, error) = if caps.can_list {
                match p.list().await {
                    Ok(ws) => (ws, None),
                    Err(e) => (Vec::new(), Some(e)),
                }
            } else {
                (Vec::new(), None)
            };
            ProviderSummary {
                name: p.name().to_owned(),
                kind: p.kind().to_owned(),
                caps,
                default_cwd: p.default_cwd().map(|d| d.display().to_string()),
                workspaces,
                error,
            }
        });
        join_all(futs).await
    }

    pub async fn create(&self, provider: &str, req: CreateWorkspace) -> Result<WorkspaceInfo, String> {
        let p = self
            .providers
            .get(provider)
            .ok_or_else(|| format!("unknown workspace provider '{provider}'"))?;
        p.create(req).await
    }

    pub async fn fork(
        &self,
        provider: &str,
        src_id: &str,
        new_id: &str,
    ) -> Result<WorkspaceInfo, String> {
        let p = self
            .providers
            .get(provider)
            .ok_or_else(|| format!("unknown workspace provider '{provider}'"))?;
        p.fork(src_id, new_id).await
    }

    pub async fn park(&self, provider: &str, id: &str) -> Result<(), String> {
        let p = self
            .providers
            .get(provider)
            .ok_or_else(|| format!("unknown workspace provider '{provider}'"))?;
        p.park(id).await
    }

    pub async fn remove(&self, provider: &str, id: &str) -> Result<(), String> {
        let p = self
            .providers
            .get(provider)
            .ok_or_else(|| format!("unknown workspace provider '{provider}'"))?;
        p.remove(id).await
    }
}

pub fn apply_vm_args(
    providers: &mut BTreeMap<String, ProviderConfig>,
    default_workspace: &mut Option<WorkspaceRef>,
    default_ssh_program: &str,
    vm: &crate::cli::VmArgs,
) {
    let Some(id) = &vm.vm_branch else {
        return;
    };
    let existing = providers
        .iter()
        .find_map(|(name, cfg)| matches!(cfg, ProviderConfig::Agentvm(_)).then(|| name.clone()));
    let provider_name = match existing {
        Some(name) if vm.vm_workers.is_empty() && vm.vm_provider_cmd.is_none() => name,
        _ => "vm".to_owned(),
    };
    let mut cfg = match providers.get(&provider_name) {
        Some(ProviderConfig::Agentvm(existing)) => existing.clone(),
        _ => agentvm::AgentVmProviderConfig::default(),
    };
    if cfg.ssh_program.is_empty() {
        cfg.ssh_program = default_ssh_program.to_owned();
    }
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
    providers.insert(provider_name.clone(), ProviderConfig::Agentvm(cfg));
    *default_workspace = Some(WorkspaceRef {
        provider: provider_name,
        id: id.clone(),
        cwd: None,
    });
}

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
    pub workspace_id: String,
    pub snapshot_id: String,
    pub tier: String,
    pub node: String,
}

#[derive(Clone, Debug)]
pub struct RemoteExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

#[derive(Clone, Debug)]
pub struct RemoteJobStarted {
    pub id: u32,
    pub log_path: String,
}

pub trait Workspace: Send + Sync {
    fn is_remote(&self) -> bool {
        false
    }

    /// OS label reported in runtime context (`linux` for remote containers/VMs, host OS for local).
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

    /// Returns `(message, optional_edit_line)` so structured UI metadata stays intact on remote workspaces.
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

    /// Triggers a durable checkpoint at clean turn boundaries.
    fn checkpoint<'a>(
        &'a self,
        _tier: CheckpointTier,
        _reason: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<WorkspaceCheckpoint>>> {
        Box::pin(async { Ok(None) })
    }

    /// Returns any newly landed checkpoint (e.g. from an async preemption flush) to record in trace.
    fn take_pending_checkpoint(&self) -> Option<WorkspaceCheckpoint> {
        None
    }
}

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
