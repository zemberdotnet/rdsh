//! Stateless async host RPC handlers spawned off `Hub::handle` so filesystem and git
//! operations never block the hub's request loop or Tokio worker threads.

use std::path::{Path, PathBuf};

use crate::diff::Base;

use super::{Hub, Notice, path_completion};

/// Paths checked per `ResolvePaths` request; the rest are left unlinked.
const MAX_RESOLVE: usize = 500;

pub(super) fn read_file(hub: Hub, client: u64, cwd: String, path: String, base: Base) {
    tokio::spawn(async move {
        let cwd = PathBuf::from(cwd);
        let full = crate::tools::resolve_path(&cwd, &path);
        if tokio::fs::metadata(&full).await.is_ok_and(|m| m.is_file()) {
            let file = crate::diff::load_against(&cwd, &full, base).await;
            hub.notify(client, Notice::File { file: Box::new(file) });
        } else {
            hub.error(client, None, format!("no such file on this host: {}", full.display()));
        }
    });
}

pub(super) fn changed_files(hub: Hub, client: u64, cwd: String) {
    tokio::spawn(async move {
        let files = crate::diff::changed_files(Path::new(&cwd)).await;
        hub.notify(client, Notice::ChangedFiles { cwd, files });
    });
}

pub(super) fn resolve_paths(hub: Hub, client: u64, cwd: String, request_id: u64, paths: Vec<String>) {
    tokio::task::spawn_blocking(move || {
        let base = PathBuf::from(&cwd);
        let found = paths
            .into_iter()
            .take(MAX_RESOLVE)
            .filter_map(|p| {
                let full = crate::tools::resolve_path(&base, &p);
                full.is_file().then(|| (p, full.to_string_lossy().into_owned()))
            })
            .collect();
        hub.notify(client, Notice::ResolvedPaths { request_id, cwd, found });
    });
}

pub(super) fn complete_path(hub: Hub, client: u64, session_id: String, request_id: u64, prefix: String) {
    let Some(cwd) = hub.begin_path_completion(client, &session_id, request_id) else {
        return;
    };
    let task = tokio::task::spawn_blocking(move || path_completion::complete(&cwd, &prefix));
    tokio::spawn(async move {
        let paths = task.await.unwrap_or_default();
        hub.finish_path_completion(client, &session_id, request_id, paths);
    });
}
