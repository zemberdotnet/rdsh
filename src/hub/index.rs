//! In-memory session index: loaded once from disk at hub startup, updated incrementally on
//! session lifecycle events so turn boundaries never scan the filesystem, and refreshed
//! asynchronously on `Request::List`.

use std::{
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::trace::{self, SessionInfo};

use super::slot::Slot;

#[derive(Default)]
pub(super) struct SessionIndex {
    enabled: bool,
    entries: HashMap<String, SessionInfo>,
}

impl SessionIndex {
    /// Loads the initial index from `sessions_dir` once at hub startup.
    pub fn load(sessions_dir: Option<&Path>) -> Self {
        let Some(dir) = sessions_dir else {
            return Self::default();
        };
        let entries = trace::list_sessions(dir).into_iter().map(|s| (s.id.clone(), s)).collect();
        Self { enabled: true, entries }
    }

    /// Records a newly created or resumed session in the index.
    pub fn register(&mut self, id: &str, path: PathBuf, cwd: &Path, has_input: bool, title_hint: Option<&str>) {
        if !self.enabled {
            return;
        }
        let cwd_str = cwd.display().to_string();
        match self.entries.entry(id.to_owned()) {
            Entry::Occupied(mut e) => {
                let info = e.get_mut();
                info.has_input |= has_input;
                if info.cwd.is_empty() {
                    info.cwd = cwd_str;
                }
                if info.title.is_empty()
                    && let Some(t) = title_hint
                {
                    info.title = t.to_owned();
                }
            }
            Entry::Vacant(e) => {
                e.insert(SessionInfo {
                    id: id.to_owned(),
                    path,
                    modified: SystemTime::now(),
                    parent: None,
                    cwd: cwd_str,
                    has_input,
                    slug: None,
                    title: title_hint.unwrap_or("").to_owned(),
                });
            }
        }
    }

    /// Updates a session when the user sends a message (marking it visible in the rail and
    /// setting its fallback title if still empty).
    pub fn on_send(&mut self, id: &str, title_hint: &str) {
        if !self.enabled {
            return;
        }
        if let Some(info) = self.entries.get_mut(id) {
            info.has_input = true;
            if info.title.is_empty() {
                info.title = title_hint.to_owned();
            }
            info.modified = SystemTime::now();
        }
    }

    /// Records the generated short title when `AgentEvent::Titled` arrives.
    pub fn on_titled(&mut self, id: &str, title: &str) {
        if !self.enabled {
            return;
        }
        if let Some(info) = self.entries.get_mut(id) {
            info.slug = Some(title.to_owned());
        }
    }

    /// Bumps a session's modification timestamp at turn boundaries so the rail order stays fresh.
    pub fn touch(&mut self, id: &str) {
        if !self.enabled {
            return;
        }
        if let Some(info) = self.entries.get_mut(id) {
            info.modified = SystemTime::now();
        }
    }

    /// Replaces the index with a fresh asynchronous disk scan from `Request::List`, preserving
    /// live in-memory metadata for currently open sessions.
    pub fn replace(&mut self, fresh: Vec<SessionInfo>, sessions: &HashMap<String, Slot>) {
        if !self.enabled {
            return;
        }
        let mut next = HashMap::with_capacity(fresh.len());
        for mut info in fresh {
            if let Some(slot) = sessions.get(&info.id) {
                info.has_input |= slot.has_input;
                if info.title.is_empty()
                    && let Some(hint) = &slot.title_hint
                {
                    info.title = hint.clone();
                }
            }
            next.insert(info.id.clone(), info);
        }
        self.entries = next;
    }

    /// Builds the sorted `recorded` list purely from in-memory state (zero disk I/O).
    pub fn recorded(&self, sessions: &HashMap<String, Slot>) -> Vec<SessionInfo> {
        if !self.enabled {
            return Vec::new();
        }
        let mut out: Vec<SessionInfo> = self
            .entries
            .values()
            .filter(|s| s.has_input || sessions.get(&s.id).is_some_and(|slot| slot.has_input))
            .cloned()
            .map(|mut s| {
                if s.title.is_empty()
                    && let Some(slot) = sessions.get(&s.id)
                {
                    s.title = slot.title_hint.clone().unwrap_or_default();
                }
                s
            })
            .collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.modified));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Message;

    #[test]
    fn incremental_updates_reflect_lifecycle_without_disk_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = trace::Trace::create(dir.path(), "s1", "m", dir.path(), None).unwrap();
        t.record(trace::TraceEvent::Message { message: Message::user("initial prompt") }).unwrap();
        drop(t);

        let mut index = SessionIndex::load(Some(dir.path()));
        let empty = HashMap::new();
        assert_eq!(index.recorded(&empty).len(), 1);
        assert_eq!(index.recorded(&empty)[0].id, "s1");
        assert_eq!(index.recorded(&empty)[0].title, "initial prompt");

        // Remove the directory on disk to prove subsequent updates never touch the filesystem.
        let path_s2 = dir.path().join("s2.jsonl");
        std::fs::remove_dir_all(dir.path()).unwrap();
        assert!(!dir.path().exists());

        // New untouched session stays hidden until first send.
        index.register("s2", path_s2, Path::new("/tmp"), false, None);
        assert_eq!(index.recorded(&empty).len(), 1);

        // First send makes s2 visible with its title hint.
        index.on_send("s2", "fix async hub");
        let list = index.recorded(&empty);
        assert_eq!(list.len(), 2);
        let s2 = list.iter().find(|s| s.id == "s2").unwrap();
        assert!(s2.has_input);
        assert_eq!(s2.title, "fix async hub");
        assert_eq!(s2.slug, None);

        // Titled updates slug in memory.
        index.on_titled("s2", "Async Hub Split");
        let list = index.recorded(&empty);
        assert_eq!(list.iter().find(|s| s.id == "s2").unwrap().slug.as_deref(), Some("Async Hub Split"));

        // Touch bumps modified time for sorting.
        index.touch("s1");
        assert_eq!(index.recorded(&empty).len(), 2);
    }
}
