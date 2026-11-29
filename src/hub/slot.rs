//! Per-session state (`Slot`), queued turn management, and the background agent task loop.

use std::{
    collections::{VecDeque, hash_map::Entry},
    path::PathBuf,
    sync::Arc,
};

use tokio::sync::mpsc::{self, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::{
    agent::{Agent, AgentEvent, EventSink},
    llm::{Effort, Message, Usage},
    tools::jobs::Jobs,
};

use super::{
    Hub, Notice, QueuedTurn, Snapshot, State,
};

/// A queued user turn and its original settings.
pub(super) struct Turn {
    pub queued: QueuedTurn,
    pub effort: Effort,
    pub model: Option<String>,
    pub diagrams: bool,
}

/// Hub-side record of one running agent.
pub(super) struct Slot {
    pub pending: VecDeque<Turn>,
    // Carries one wake per enqueued turn; the editable payload stays under the state lock.
    pub wake_tx: UnboundedSender<()>,
    pub cancel: Option<CancellationToken>,
    pub model: String,
    pub cwd: PathBuf,
    /// History as of the start of the current turn (or the end of the last one), stored as
    /// shared `Arc<Message>` entries so `turn_boundary` and `Snapshot` avoid deep-cloning
    /// prior messages.
    pub history: Vec<Arc<Message>>,
    /// Events of the current turn, with consecutive text deltas merged.
    pub turn: Vec<AgentEvent>,
    pub running: bool,
    pub usage: Usage,
    /// The agent's background jobs, which keep the hub alive while they run.
    pub jobs: Option<Arc<Jobs>>,
    /// Its `ask` calls waiting for an answer, when interactive questions are enabled.
    pub questions: Option<Arc<crate::tools::ask::Questions>>,
    /// Whether the user has sent anything to this session. A fresh session is not listed in
    /// the rail until they do, so empty sessions do not take up space.
    pub has_input: bool,
    /// The first text sent, shown as the title until the trace has a user message.
    pub title_hint: Option<String>,
}

impl Slot {
    pub fn snapshot(&self, session_id: &str) -> Snapshot {
        Snapshot {
            session_id: session_id.to_owned(),
            model: self.model.clone(),
            cwd: self.cwd.display().to_string(),
            history: self.history.clone(),
            turn: self.turn.clone(),
            running: self.running,
            usage: self.usage,
            queued: self.queued(),
        }
    }

    pub fn queued(&self) -> Vec<QueuedTurn> {
        self.pending.iter().map(|t| t.queued.clone()).collect()
    }

    /// Records the agent's state at the start (`cancel` set) or end of a turn, cloning only
    /// messages appended since the last boundary.
    pub fn turn_boundary(&mut self, agent: &Agent, cancel: Option<CancellationToken>) {
        let hist = agent.history();
        if hist.len() < self.history.len() {
            self.history.clear();
        }
        if hist.len() > self.history.len() {
            self.history.extend(hist[self.history.len()..].iter().cloned().map(Arc::new));
        }
        self.turn.clear();
        self.running = cancel.is_some();
        self.cancel = cancel;
        self.usage = agent.usage;
        self.model = agent.model().to_owned();
    }

    pub fn record(&mut self, ev: &AgentEvent) {
        match (self.turn.last_mut(), ev) {
            (Some(AgentEvent::TextDelta(a)), AgentEvent::TextDelta(b)) => a.push_str(b),
            (Some(AgentEvent::ReasoningDelta(a)), AgentEvent::ReasoningDelta(b)) => a.push_str(b),
            _ => self.turn.push(ev.clone()),
        }
    }
}

/// Whether a session's history has a message the user sent (job notes are harness messages).
pub(super) fn has_user_input(history: &[Message]) -> bool {
    history.iter().any(|m| matches!(m, Message::User { content } if !crate::tools::jobs::is_note(content)))
}

/// The first line of `text`, short enough for a rail row.
pub(super) fn title_hint(text: &str) -> String {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(80).collect()
}

/// First user message text from `history`, if any, shortened for a rail row.
fn history_title(history: &[Message]) -> Option<String> {
    history.iter().find_map(|m| match m {
        Message::User { content } if !crate::tools::jobs::is_note(content) => Some(title_hint(content)),
        _ => None,
    })
}

impl Hub {
    pub(super) fn enqueue(&self, id: &str, text: String, effort: Effort, model: Option<String>, diagrams: bool) -> Result<bool, &'static str> {
        let mut st = self.state();
        // New turns would keep a draining hub alive; clients reconnect to its successor.
        if self.restart_requested() {
            return Err("the hub is restarting; send again once it is back");
        }
        let State { sessions, index, next_turn, .. } = &mut *st;
        let slot = sessions.get_mut(id).ok_or("session is not open")?;
        let turn_id = next_turn.checked_add(1).expect("turn ids exhausted");
        // The task takes the same lock before popping, so it sees the payload after this wake.
        slot.wake_tx.send(()).map_err(|_| "the session's agent has stopped")?;
        *next_turn = turn_id;
        let newly_input = !slot.has_input;
        slot.has_input = true;
        let hint = slot.title_hint.get_or_insert_with(|| title_hint(&text)).clone();
        slot.pending.push_back(Turn { queued: QueuedTurn { id: turn_id, text }, effort, model, diagrams });
        index.on_send(id, &hint);
        st.broadcast_queue(id);
        Ok(newly_input)
    }

    /// Folds the queue into its first turn (texts joined in order; the newest turn's settings
    /// win) and interrupts the running turn, so the merged message starts next.
    pub(super) fn run_queued_now(&self, id: &str) {
        let mut st = self.state();
        let Some(slot) = st.sessions.get_mut(id) else { return };
        if slot.pending.len() > 1 {
            let mut rest = slot.pending.split_off(1);
            let first = slot.pending.front_mut().expect("two or more pending");
            for t in rest.drain(..) {
                first.queued.text.push_str("\n\n");
                first.queued.text.push_str(&t.queued.text);
                first.effort = t.effort;
                first.model = t.model.or(first.model.take());
                first.diagrams |= t.diagrams;
            }
        }
        if let Some(c) = &slot.cancel {
            c.cancel();
        }
        st.broadcast_queue(id);
    }

    pub(super) fn edit_queued(&self, client: u64, session_id: String, turn_id: u64, text: String) {
        let mut st = self.state();
        let State { clients, sessions, .. } = &mut *st;
        let Some(c) = clients.iter().find(|c| c.id == client) else { return };
        let updated = if c.subscribed.contains(&session_id)
            && !text.trim().is_empty()
            && let Some(turn) = sessions.get_mut(&session_id).and_then(|s| s.pending.iter_mut().find(|t| t.queued.id == turn_id))
        {
            turn.queued.text = text;
            true
        } else {
            false
        };
        c.send(Notice::QueueEdited { session_id: session_id.clone(), turn_id, updated });
        if updated {
            st.broadcast_queue(&session_id);
        }
    }

    /// Hands `agent` to its own task and registers it.
    ///
    /// @returns the session id.
    pub(super) fn spawn(&self, mut agent: Agent) -> String {
        let id = agent.session_id().unwrap_or("unsaved").to_owned();
        let has_input = has_user_input(agent.history());
        let initial_title = history_title(agent.history());
        let (wake_tx, mut wake_rx) = mpsc::unbounded_channel::<()>();
        let trace_path = self.inner.sessions_dir.as_ref().map(|d| d.join(format!("{id}.jsonl")));
        {
            let mut st = self.state();
            // Two clients can build the same resumed session concurrently. Keep the first
            // slot and its task together; replacing it would lose pending turns and let a
            // wake from the old task pop a turn belonging to the new one.
            let Entry::Vacant(entry) = st.sessions.entry(id.clone()) else { return id };
            entry.insert(Slot {
                pending: VecDeque::new(),
                wake_tx,
                cancel: None,
                model: agent.model().to_owned(),
                cwd: agent.cwd().to_owned(),
                history: agent.history().iter().cloned().map(Arc::new).collect(),
                turn: Vec::new(),
                running: false,
                usage: agent.usage,
                jobs: agent.jobs().cloned(),
                questions: agent.questions().cloned(),
                has_input,
                title_hint: initial_title.clone(),
            });
            if let Some(path) = trace_path {
                st.index.register(&id, path, agent.cwd(), has_input, initial_title.as_deref());
            }
        }
        let hub = self.clone();
        let sid = id.clone();
        let jobs = agent.jobs().cloned();
        tokio::spawn(async move {
            loop {
                // A job that finishes while the session is idle gets a turn of its own.
                let from_queue = tokio::select! {
                    wake = wake_rx.recv() => match wake {
                        Some(()) => true,
                        None => break,
                    },
                    _ = job_finished(jobs.as_deref()) => false,
                };
                if !from_queue && (hub.restart_requested() || !jobs.as_ref().is_some_and(|j| j.has_news())) {
                    // Already reported mid-turn, or the hub is restarting.
                    continue;
                }
                let cancel = CancellationToken::new();
                let turn = {
                    let mut st = hub.state();
                    let slot = st.sessions.get_mut(&sid).expect("agent has a slot");
                    let turn = if from_queue {
                        let Some(t) = slot.pending.pop_front() else { continue };
                        agent.effort = t.effort;
                        agent.diagrams = t.diagrams;
                        if t.model.is_some() {
                            agent.model = t.model;
                        }
                        Some(t.queued.text)
                    } else {
                        None
                    };
                    // Popping and marking the turn active are atomic with edits and `busy`.
                    slot.turn_boundary(&agent, Some(cancel.clone()));
                    st.index.touch(&sid);
                    if from_queue {
                        st.broadcast_queue(&sid);
                    }
                    turn
                };
                hub.broadcast_sessions();
                let (h, s) = (hub.clone(), sid.clone());
                let sink: EventSink = Arc::new(move |ev| h.publish(&s, ev));
                match turn {
                    Some(text) => drop(agent.run_turn(text, sink, cancel).await),
                    None => drop(agent.run_job_turn(sink, cancel).await),
                }
                {
                    let mut st = hub.state();
                    st.sessions.get_mut(&sid).expect("agent has a slot").turn_boundary(&agent, None);
                    st.index.touch(&sid);
                }
                hub.notify_state_change();
                hub.broadcast_sessions();
            }
        });
        id
    }
}

/// Resolves when one of `jobs` finishes; never without jobs.
async fn job_finished(jobs: Option<&Jobs>) {
    match jobs {
        Some(j) => j.finished().await,
        None => std::future::pending().await,
    }
}
