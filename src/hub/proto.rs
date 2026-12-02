//! Messages between the hub and its clients.
//!
//! Every type here is serializable so the same messages can cross a socket unchanged when the
//! hub runs in its own process (`rdsh serve`) or on another machine.

use std::{collections::BTreeMap, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::{
    agent::AgentEvent,
    diff::FileDiff,
    llm::{Effort, Message, Usage},
    trace::SessionInfo,
    workspace::{ProviderSummary, WorkspaceRef},
};

/// Client → hub.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Ask for a `Sessions` notice.
    List,
    /// Start a new session in `cwd` (the host's default directory when absent) and optional
    /// `workspace`; answered with `Opened`.
    New {
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        workspace: Option<WorkspaceRef>,
    },
    /// Ask for a `Workspaces` notice listing all configured workspace providers and workspaces.
    ListWorkspaces,
    /// Create a workspace on `provider`; broadcasts updated `Workspaces`.
    CreateWorkspace {
        provider: String,
        id: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        #[cfg_attr(test, ts(optional, type = "Record<string, string>"))]
        options: BTreeMap<String, String>,
    },
    /// Fork `src` into `dst` on `provider`; broadcasts updated `Workspaces`.
    ForkWorkspace { provider: String, src: String, dst: String },
    /// Park/stop workspace `id` on `provider`; broadcasts updated `Workspaces`.
    ParkWorkspace { provider: String, id: String },
    /// Remove workspace `id` from `provider`; broadcasts updated `Workspaces`.
    RemoveWorkspace { provider: String, id: String },
    /// Attach to a session (id, unique prefix, or `last`), resuming it from its trace when no
    /// agent runs it yet; answered with `Opened`.
    Open { session_id: String },
    /// Queue a user turn. Turns run one at a time in arrival order, each with its own thinking
    /// effort (`high` from clients that do not send one) and model (`None` keeps the session's).
    Send {
        session_id: String,
        text: String,
        #[serde(default)]
        effort: Effort,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        model: Option<String>,
        /// The client draws ```d3 blocks as diagrams (the browser); the agent is told so.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        diagrams: bool,
    },
    /// Opt in to `Queue` notices for this connection. Send after every `Hello`.
    /// Already subscribed sessions get an immediate update; later opens include the queue.
    WatchQueue,
    /// Replace a pending turn's text without changing its position or settings.
    /// Answered with `QueueEdited`.
    EditQueued { session_id: String, turn_id: u64, text: String },
    /// Answer the `ask` call `question_id` (its tool call id); the first answer wins.
    Answer { session_id: String, question_id: String, answer: crate::tools::ask::Answer },
    /// Interrupt the running turn.
    Cancel { session_id: String },
    /// Start every queued turn now: they merge into one message, in order, and the running
    /// turn is interrupted so it begins at once (Ctrl-Enter).
    RunQueuedNow { session_id: String },
    /// Stop receiving events for a session. Its agent keeps running.
    Close { session_id: String },
    /// Load `path` (relative to `cwd`) with its git diff against `base` on the host; answered
    /// with `File`.
    ReadFile {
        cwd: String,
        path: String,
        #[serde(default, skip_serializing_if = "crate::diff::Base::is_head")]
        base: crate::diff::Base,
    },
    /// Complete a workspace-relative path in a subscribed session on its host.
    CompletePath { session_id: String, request_id: u64, prefix: String },
    /// Which of `paths` (as written in text, relative to `cwd`) are files on the host, so clients
    /// link only real files; answered with `ResolvedPaths`.
    ResolvePaths { cwd: String, request_id: u64, paths: Vec<String> },
    /// Files with uncommitted changes under `cwd` on the host; answered with `ChangedFiles`.
    ChangedFiles { cwd: String },
    /// Read a recorded session without running it (subagents, sessions owned elsewhere);
    /// answered with `Trace`.
    ReadTrace { session_id: String },
    /// Ask the hub to stop accepting new turns, then exit so the next connection starts the
    /// latest binary. Answered with `Restarting` and, after draining, the connection closes.
    Restart,
}

/// Hub → client.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Notice {
    /// Sent first on every connection: the hub's build/version so a client can tell whether it
    /// is older or newer than the binary it was launched from.
    Hello {
        version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        build_id: Option<String>,
    },
    /// Recorded sessions plus which of them the hub currently runs. Sent on `List` and whenever
    /// that set changes.
    Sessions { recorded: Vec<SessionInfo>, open: Vec<String>, running: Vec<String> },
    /// Configured workspace providers and their current workspaces. Sent on `ListWorkspaces`
    /// and broadcast after create/fork/park/remove.
    Workspaces { providers: Vec<ProviderSummary> },
    /// The client is now subscribed to `snapshot.session_id`; events follow the snapshot.
    Opened { snapshot: Snapshot },
    /// The full pending queue (excluding the active turn), sent to opted-in subscribers.
    Queue { session_id: String, queued: Vec<QueuedTurn> },
    /// Reply to `EditQueued`; `updated` means the edit was accepted, even if the text matched.
    QueueEdited { session_id: String, turn_id: u64, updated: bool },
    /// An event of a subscribed session, in order.
    Event { session_id: String, event: AgentEvent },
    /// Reply to `ReadTrace`; `cwd` is where the session ran.
    Trace { session_id: String, cwd: String, history: Vec<Message> },
    /// Reply to `ReadFile`.
    File { file: Box<FileDiff> },
    /// Reply to `CompletePath`, sent only to the requesting client.
    PathCompletions { request_id: u64, paths: Vec<String> },
    /// Reply to `ResolvePaths`: each path that is a file, with its absolute path.
    ResolvedPaths { request_id: u64, cwd: String, found: Vec<(String, String)> },
    /// Reply to `ChangedFiles`: `(git status, path relative to cwd)` pairs.
    ChangedFiles { cwd: String, files: Vec<(String, String)> },
    /// The hub is draining and about to exit (reply to `Restart`).
    Restarting,
    Error { session_id: Option<String>, message: String },
}

/// A pending user turn, identified for the lifetime of this hub.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct QueuedTurn {
    pub id: u64,
    pub text: String,
}

/// Everything needed to show a session joined mid-flight: the history as of the start of the
/// current turn, that turn's events so far (beginning with `TurnStarted`), and pending turns.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Snapshot {
    pub session_id: String,
    pub model: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub workspace: Option<WorkspaceRef>,
    #[serde(with = "arc_vec")]
    #[cfg_attr(test, ts(type = "Array<Message>"))]
    pub history: Vec<Arc<Message>>,
    pub turn: Vec<AgentEvent>,
    pub running: bool,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<QueuedTurn>,
}

mod arc_vec {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeSeq};

    pub fn serialize<T: Serialize, S: Serializer>(v: &[Arc<T>], s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(v.len()))?;
        for item in v {
            seq.serialize_element(item.as_ref())?;
        }
        seq.end()
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Vec<Arc<T>>, D::Error> {
        Vec::<T>::deserialize(d).map(|v| v.into_iter().map(Arc::new).collect())
    }
}
