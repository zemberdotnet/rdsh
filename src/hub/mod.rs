//! The session hub: owns every running agent and fans its events out to subscribed clients.
//!
//! Clients talk to the hub only through [`Request`] and [`Notice`] values over a pair of
//! channels ([`Hub::connect`]), so a client does not know whether the hub lives in its own
//! process or behind a socket. Each session's agent runs in its own task and keeps running
//! while no client is looking at it.

mod fs_ops;
mod index;
pub mod net;
mod path_completion;
pub mod proto;
mod slot;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use tokio::sync::{
    Notify,
    mpsc::{self, Receiver, Sender, UnboundedSender},
};

pub use proto::{Notice, QueuedTurn, Request, Snapshot};

use crate::{
    agent::{Agent, AgentEvent},
    trace,
    workspace::{CreateWorkspace, WorkspaceRef, WorkspaceRegistry},
};

use self::{index::SessionIndex, slot::Slot};

/// Bounded per-client notice buffer so a stalled or slow client cannot grow memory unboundedly.
pub const NOTICE_CHANNEL_CAPACITY: usize = 512;

pub enum OpenKind {
    /// Start a new session in `cwd` (or factory default) and optional `workspace`.
    New { cwd: Option<PathBuf>, workspace: Option<WorkspaceRef> },
    /// An exact session id.
    Resume(String),
}

/// Builds agents for the hub (`session::build` in the binary, scripted agents in tests).
pub type Factory = Arc<dyn Fn(OpenKind) -> Result<Agent> + Send + Sync>;

#[derive(Clone)]
pub struct Hub {
    inner: Arc<Inner>,
}

struct Inner {
    factory: Factory,
    sessions_dir: Option<PathBuf>,
    workspaces: Arc<WorkspaceRegistry>,
    state: Mutex<State>,
    /// Set by `Request::Restart` or binary watcher; the listener stops accepting clients and exits.
    restart: AtomicBool,
    /// Notified immediately on restart requests and whenever any turn finishes.
    state_changed: Notify,
}

struct State {
    sessions: HashMap<String, Slot>,
    index: SessionIndex,
    /// In-flight `Request::Open` calls keyed by query/resolved session id -> waiting client ids.
    opening: HashMap<String, Vec<u64>>,
    clients: Vec<Client>,
    next_client: u64,
    next_turn: u64,
}

impl State {
    fn new(index: SessionIndex) -> Self {
        Self {
            sessions: HashMap::new(),
            index,
            opening: HashMap::new(),
            clients: Vec::new(),
            next_client: 0,
            next_turn: 0,
        }
    }

    /// Called under the state lock so updates cannot overtake each other or `Opened`.
    fn broadcast_queue(&self, id: &str) {
        let mut watchers = self.clients.iter().filter(|c| c.watch_queue && c.subscribed.contains(id)).peekable();
        if watchers.peek().is_some() {
            let notice = Notice::Queue { session_id: id.to_owned(), queued: self.sessions[id].queued() };
            for c in watchers {
                c.send(notice.clone());
            }
        }
    }

    fn subscribe_locked(&mut self, client: u64, id: &str) {
        let Some(snapshot) = self.sessions.get(id).map(|s| s.snapshot(id)) else { return };
        if let Some(c) = self.clients.iter_mut().find(|c| c.id == client) {
            c.subscribed.insert(id.to_owned());
            c.send(Notice::Opened { snapshot });
        }
    }

    fn sessions_notice(&self) -> Notice {
        let recorded = self.index.recorded(&self.sessions);
        let mut open: Vec<String> = self.sessions.keys().cloned().collect();
        open.sort();
        let running = open.iter().filter(|id| self.sessions[*id].running).cloned().collect();
        Notice::Sessions { recorded, open, running }
    }

    fn has_active_turns(&self) -> bool {
        self.sessions.values().any(|s| s.running || !s.pending.is_empty())
    }

    fn has_background_jobs(&self) -> bool {
        self.sessions.values().any(|s| s.jobs.as_ref().is_some_and(|j| j.any_running()))
    }
}

struct Client {
    id: u64,
    tx: Sender<Notice>,
    subscribed: HashSet<String>,
    watch_queue: bool,
    completing_path: bool,
}

impl Client {
    /// Non-blocking bounded send: a slow or closed client drops notices rather than stalling
    /// other clients or growing memory unboundedly.
    fn send(&self, notice: Notice) {
        let _ = self.tx.try_send(notice);
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The last clone is gone, so no agent task can still be writing: sweep empty traces.
        if let Some(dir) = &self.sessions_dir {
            trace::prune_empty_sessions(dir);
        }
    }
}

impl Hub {
    /// `sessions_dir` is where traces live; `None` disables listing and `ReadTrace`.
    pub fn new(factory: Factory, sessions_dir: Option<PathBuf>) -> Self {
        Self::with_workspaces(factory, sessions_dir, Arc::new(WorkspaceRegistry::new()))
    }

    pub fn with_workspaces(
        factory: Factory,
        sessions_dir: Option<PathBuf>,
        workspaces: Arc<WorkspaceRegistry>,
    ) -> Self {
        // Sweep traces left by sessions the user never typed into (crashed or killed hubs).
        if let Some(dir) = &sessions_dir {
            trace::prune_empty_sessions(dir);
        }
        let index = SessionIndex::load(sessions_dir.as_deref());
        Self {
            inner: Arc::new(Inner {
                factory,
                sessions_dir,
                workspaces,
                state: Mutex::new(State::new(index)),
                restart: AtomicBool::new(false),
                state_changed: Notify::new(),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding the lock leaves plain data behind; keep serving it.
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Attaches a client. Must be called inside a Tokio runtime.
    ///
    /// @returns the client's request sender and bounded notice receiver. Dropping the sender detaches.
    pub fn connect(&self) -> (UnboundedSender<Request>, Receiver<Notice>) {
        let (req_tx, mut req_rx) = mpsc::unbounded_channel();
        let (ntx, nrx) = mpsc::channel(NOTICE_CHANNEL_CAPACITY);
        // Sent first on every connection so the client can compare versions before any
        // session traffic (upgrades key off this).
        let _ = ntx.try_send(Notice::Hello {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            build_id: Some(crate::self_update::BUILD_ID.to_owned()),
        });
        let id = {
            let mut st = self.state();
            st.next_client += 1;
            let id = st.next_client;
            st.clients.push(Client { id, tx: ntx, subscribed: HashSet::new(), watch_queue: false, completing_path: false });
            id
        };
        let hub = self.clone();
        tokio::spawn(async move {
            while let Some(req) = req_rx.recv().await {
                hub.handle(id, req);
            }
            hub.state().clients.retain(|c| c.id != id);
        });
        (req_tx, nrx)
    }

    pub fn clients(&self) -> usize {
        self.state().clients.len()
    }

    pub fn has_active_turns(&self) -> bool {
        self.state().has_active_turns()
    }

    pub fn has_background_jobs(&self) -> bool {
        self.state().has_background_jobs()
    }

    pub fn busy(&self) -> bool {
        let st = self.state();
        st.has_active_turns() || st.has_background_jobs()
    }

    pub fn kill_all_jobs(&self) {
        let jobs: Vec<_> = self.state().sessions.values().filter_map(|s| s.jobs.clone()).collect();
        for j in jobs {
            j.kill_all();
        }
    }

    pub fn request_restart(&self) {
        {
            // Serialize the restart flag with enqueueing so every accepted turn is visible to the drain check.
            let st = self.state();
            if !self.inner.restart.swap(true, Ordering::SeqCst) {
                let n = Notice::Restarting;
                for c in &st.clients {
                    c.send(n.clone());
                }
            }
        }
        self.inner.state_changed.notify_one();
    }

    /// Resolves when a restart is requested or a turn finishes.
    pub async fn wait_state_change(&self) {
        self.inner.state_changed.notified().await;
    }

    pub(super) fn notify_state_change(&self) {
        self.inner.state_changed.notify_one();
    }

    pub fn restart_requested(&self) -> bool {
        self.inner.restart.load(Ordering::SeqCst)
    }

    pub(super) fn notify(&self, client: u64, notice: Notice) {
        if let Some(c) = self.state().clients.iter().find(|c| c.id == client) {
            c.send(notice);
        }
    }

    pub(super) fn error(&self, client: u64, session_id: Option<String>, message: String) {
        self.notify(client, Notice::Error { session_id, message });
    }

    pub(super) fn begin_path_completion(&self, client: u64, session_id: &str, request_id: u64) -> Option<PathBuf> {
        let mut st = self.state();
        let State { clients, sessions, .. } = &mut *st;
        let c = clients.iter_mut().find(|c| c.id == client)?;
        // At most one filesystem job per client; don't queue stale Tab presses.
        let Some(slot) = sessions.get(session_id).filter(|_| !c.completing_path && c.subscribed.contains(session_id)) else {
            c.send(Notice::PathCompletions { request_id, paths: Vec::new() });
            return None;
        };
        c.completing_path = true;
        Some(slot.cwd.clone())
    }

    pub(super) fn finish_path_completion(&self, client: u64, session_id: &str, request_id: u64, mut paths: Vec<String>) {
        if let Some(c) = self.state().clients.iter_mut().find(|c| c.id == client) {
            c.completing_path = false;
            if !c.subscribed.contains(session_id) {
                paths.clear();
            }
            c.send(Notice::PathCompletions { request_id, paths });
        }
    }

    fn handle(&self, client: u64, req: Request) {
        match req {
            Request::List => self.list_async(client),
            Request::New { cwd, workspace } => {
                match (self.inner.factory)(OpenKind::New { cwd: cwd.map(PathBuf::from), workspace }) {
                    Ok(agent) => {
                        let id = self.spawn(agent);
                        self.subscribe(client, &id);
                        self.broadcast_sessions();
                    }
                    Err(e) => self.error(client, None, format!("could not start a session: {e:#}")),
                }
            }
            Request::ListWorkspaces => self.list_workspaces_async(client),
            Request::CreateWorkspace { provider, id, options } => {
                let hub = self.clone();
                tokio::spawn(async move {
                    match hub.inner.workspaces.create(&provider, CreateWorkspace { id, options }).await {
                        Ok(_) => hub.broadcast_workspaces().await,
                        Err(message) => hub.error(client, None, message),
                    }
                });
            }
            Request::ForkWorkspace { provider, src, dst } => {
                let hub = self.clone();
                tokio::spawn(async move {
                    match hub.inner.workspaces.fork(&provider, &src, &dst).await {
                        Ok(_) => hub.broadcast_workspaces().await,
                        Err(message) => hub.error(client, None, message),
                    }
                });
            }
            Request::ParkWorkspace { provider, id } => {
                let hub = self.clone();
                tokio::spawn(async move {
                    match hub.inner.workspaces.park(&provider, &id).await {
                        Ok(()) => hub.broadcast_workspaces().await,
                        Err(message) => hub.error(client, None, message),
                    }
                });
            }
            Request::RemoveWorkspace { provider, id } => {
                let hub = self.clone();
                tokio::spawn(async move {
                    match hub.inner.workspaces.remove(&provider, &id).await {
                        Ok(()) => hub.broadcast_workspaces().await,
                        Err(message) => hub.error(client, None, message),
                    }
                });
            }
            Request::Open { session_id } => self.open_async(client, session_id),
            Request::Send { session_id, text, effort, model, diagrams } => {
                match self.enqueue(&session_id, text, effort, model, diagrams) {
                    // The first message turns the session into a rail row right away.
                    Ok(true) => self.broadcast_sessions(),
                    Ok(false) => {}
                    Err(message) => self.error(client, Some(session_id), message.into()),
                }
            }
            Request::WatchQueue => {
                let mut st = self.state();
                let State { clients, sessions, .. } = &mut *st;
                if let Some(c) = clients.iter_mut().find(|c| c.id == client && !c.watch_queue) {
                    c.watch_queue = true;
                    // An older startup path may have subscribed before opting in.
                    for id in &c.subscribed {
                        if let Some(slot) = sessions.get(id) {
                            c.send(Notice::Queue { session_id: id.clone(), queued: slot.queued() });
                        }
                    }
                }
            }
            Request::EditQueued { session_id, turn_id, text } => {
                self.edit_queued(client, session_id, turn_id, text);
            }
            Request::Answer { session_id, question_id, answer } => {
                let questions = self.state().sessions.get(&session_id).and_then(|s| s.questions.clone());
                if !questions.is_some_and(|q| q.answer(&question_id, answer)) {
                    self.error(client, Some(session_id), "that question is no longer waiting (answered elsewhere, or the turn ended)".into());
                }
            }
            Request::Cancel { session_id } => {
                if let Some(c) = self.state().sessions.get(&session_id).and_then(|s| s.cancel.as_ref()) {
                    c.cancel();
                }
            }
            Request::RunQueuedNow { session_id } => self.run_queued_now(&session_id),
            Request::Close { session_id } => {
                if let Some(c) = self.state().clients.iter_mut().find(|c| c.id == client) {
                    c.subscribed.remove(&session_id);
                }
            }
            Request::ReadFile { cwd, path, base } => fs_ops::read_file(self.clone(), client, cwd, path, base),
            Request::CompletePath { session_id, request_id, prefix } => {
                fs_ops::complete_path(self.clone(), client, session_id, request_id, prefix);
            }
            Request::ResolvePaths { cwd, request_id, paths } => {
                fs_ops::resolve_paths(self.clone(), client, cwd, request_id, paths);
            }
            Request::ChangedFiles { cwd } => fs_ops::changed_files(self.clone(), client, cwd),
            Request::ReadTrace { session_id } => self.read_trace_async(client, session_id),
            Request::Restart => self.request_restart(),
        }
    }

    fn list_async(&self, client: u64) {
        let Some(dir) = self.inner.sessions_dir.clone() else {
            let n = self.state().sessions_notice();
            self.notify(client, n);
            return;
        };
        let hub = self.clone();
        tokio::spawn(async move {
            let fresh = tokio::task::spawn_blocking(move || trace::list_sessions(&dir)).await.unwrap_or_default();
            let notice = {
                let mut st = hub.state();
                let State { index, sessions, .. } = &mut *st;
                index.replace(fresh, sessions);
                st.sessions_notice()
            };
            hub.notify(client, notice);
        });
    }

    /// Opens an already-running session immediately, or resolves & resumes it off `Hub::handle`
    /// with in-flight deduplication so concurrent `Open` calls never double-load a trace.
    fn open_async(&self, client: u64, session_id: String) {
        {
            let mut st = self.state();
            if st.sessions.contains_key(&session_id) {
                st.subscribe_locked(client, &session_id);
                return;
            }
            if let Some(waiters) = st.opening.get_mut(&session_id) {
                waiters.push(client);
                return;
            }
            st.opening.insert(session_id.clone(), vec![client]);
        }
        let hub = self.clone();
        let query = session_id;
        tokio::spawn(async move {
            let sessions_dir = hub.inner.sessions_dir.clone();
            let q = query.clone();
            let resolved = tokio::task::spawn_blocking(move || match sessions_dir {
                Some(dir) => {
                    let path = trace::find_session(&dir, &q)?;
                    Ok(path.file_stem().map_or(q, |s| s.to_string_lossy().into_owned()))
                }
                None => Ok(q),
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("open task failed: {e}")));

            let id = match resolved {
                Ok(id) => id,
                Err(e) => {
                    let waiters = hub.state().opening.remove(&query).unwrap_or_default();
                    let msg = format!("{e:#}");
                    for c in waiters {
                        hub.error(c, Some(query.clone()), msg.clone());
                    }
                    return;
                }
            };

            {
                let mut st = hub.state();
                if st.sessions.contains_key(&id) {
                    let waiters = st.opening.remove(&query).unwrap_or_default();
                    for c in waiters {
                        st.subscribe_locked(c, &id);
                    }
                    return;
                }
                if id != query {
                    let waiters = st.opening.remove(&query).unwrap_or_default();
                    if let Some(existing) = st.opening.get_mut(&id) {
                        existing.extend(waiters);
                        return;
                    }
                    st.opening.insert(id.clone(), waiters);
                }
            }

            let factory = hub.inner.factory.clone();
            let resume_id = id.clone();
            let built = tokio::task::spawn_blocking(move || (factory)(OpenKind::Resume(resume_id)))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("resume task failed: {e}")));

            match built {
                Ok(agent) => {
                    let spawned_id = hub.spawn(agent);
                    {
                        let mut st = hub.state();
                        let waiters = st.opening.remove(&id).unwrap_or_default();
                        for c in waiters {
                            st.subscribe_locked(c, &spawned_id);
                        }
                    }
                    hub.broadcast_sessions();
                }
                Err(e) => {
                    let waiters = hub.state().opening.remove(&id).unwrap_or_default();
                    let msg = format!("could not open session: {e:#}");
                    for c in waiters {
                        hub.error(c, Some(id.clone()), msg.clone());
                    }
                }
            }
        });
    }

    fn read_trace_async(&self, client: u64, session_id: String) {
        let hub = self.clone();
        let sessions_dir = self.inner.sessions_dir.clone();
        tokio::spawn(async move {
            let query = session_id.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                let dir = sessions_dir.as_deref().ok_or_else(|| anyhow::anyhow!("no trace directory"))?;
                let path = trace::find_session(dir, &query)?;
                let id = path.file_stem().map_or_else(|| query.clone(), |s| s.to_string_lossy().into_owned());
                Ok::<_, anyhow::Error>((id, trace::load(&path)?))
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("read trace task failed: {e}")));
            match loaded {
                Ok((id, l)) => hub.notify(client, Notice::Trace { session_id: id, cwd: l.cwd, history: l.messages }),
                Err(e) => hub.error(client, Some(session_id), format!("{e:#}")),
            }
        });
    }

    /// Subscribes `client` and sends it a snapshot, atomically with respect to `publish`, so
    /// the client sees every later event exactly once.
    fn subscribe(&self, client: u64, id: &str) {
        self.state().subscribe_locked(client, id);
    }

    pub(super) fn publish(&self, id: &str, ev: AgentEvent) {
        let titled = match &ev {
            AgentEvent::Titled { title } => Some(title.clone()),
            _ => None,
        };
        {
            let mut st = self.state();
            if let Some(slot) = st.sessions.get_mut(id) {
                slot.record(&ev);
            }
            if let Some(title) = &titled {
                st.index.on_titled(id, title);
            }
            for c in st.clients.iter().filter(|c| c.subscribed.contains(id)) {
                c.send(Notice::Event { session_id: id.to_owned(), event: ev.clone() });
            }
        }
        // Every client's rail shows titles, not only subscribers'.
        if titled.is_some() {
            self.broadcast_sessions();
        }
    }

    pub(super) fn broadcast_sessions(&self) {
        let st = self.state();
        let n = st.sessions_notice();
        for c in &st.clients {
            c.send(n.clone());
        }
    }

    fn list_workspaces_async(&self, client: u64) {
        let hub = self.clone();
        tokio::spawn(async move {
            let providers = hub.inner.workspaces.list_all().await;
            hub.notify(client, Notice::Workspaces { providers });
        });
    }

    async fn broadcast_workspaces(&self) {
        let providers = self.inner.workspaces.list_all().await;
        let notice = Notice::Workspaces { providers };
        let st = self.state();
        for c in &st.clients {
            c.send(notice.clone());
        }
    }
}
