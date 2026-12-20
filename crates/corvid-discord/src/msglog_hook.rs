//! MessageLogger persistence hook. corvid-discord keeps deleted messages and
//! edit history in memory (`LocalMeta`); a `LogHooks` implementation (corvid-mods
//! over corvid-core's msglog store) makes them survive restarts and detects
//! deletes/edits that happened while corvid was closed.
//!
//! The dispatcher only records `LogOp`s while it holds the store lock; the
//! gateway runs them on a blocking thread afterwards (file I/O never stalls
//! the gateway or the UI's store reads).
// SPDX-License-Identifier: MIT

use crate::{
    event::Event,
    model::{Id, Message},
    store::Store,
};
use parking_lot::RwLock;
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogMerge {
    /// Logged deleted messages inside the page's range (local.deleted_at set).
    pub deleted: Vec<Message>,
    /// message id → earlier versions (content, replaced at ms), oldest first.
    pub edits: HashMap<Id, Vec<(String, i64)>>,
    /// Seen before, missing from the page: deleted while corvid was closed.
    pub offline_deleted: Vec<Message>,
    /// message id → content before an edit made while corvid was closed.
    pub offline_edited: HashMap<Id, String>,
}

pub trait LogHooks: Send + Sync + 'static {
    /// A page of history loaded. `open_before`: it reaches the channel's
    /// start; `open_after`: it ends at the newest message.
    fn page(&self, channel: Id, page: &[Message], open_before: bool, open_after: bool) -> LogMerge;
    /// Discord deleted `id` (`message`: our copy, if any). Returns the stored
    /// record when one was logged.
    fn deleted(&self, channel: Id, id: Id, message: Option<&Message>, offline: bool) -> Option<Message>;
    /// `old` was replaced by an edit; returns the full stored history.
    fn edited(&self, channel: Id, id: Id, old: &str) -> Vec<(String, i64)>;
}

/// Cloneable, Debug-able handle for `ClientConfig`.
#[derive(Clone)]
pub struct Hooks(pub Arc<dyn LogHooks>);

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hooks(..)")
    }
}

#[derive(Debug, Clone)]
pub(crate) enum LogOp {
    Deleted { channel: Id, id: Id, message: Option<Box<Message>> },
    Edited { channel: Id, id: Id, old: String },
}

/// Persist recorded ops (blocking I/O) and fold results back into the store.
pub(crate) fn run_ops(hooks: &Hooks, ops: Vec<LogOp>, store: &RwLock<Store>, events: &async_channel::Sender<Event>) {
    let mut changed: Vec<Id> = Vec::new();
    for op in ops {
        match op {
            LogOp::Deleted { channel, id, message } => {
                let rec = hooks.0.deleted(channel, id, message.as_deref(), false);
                // A delete of a message we didn't have in memory (seen in an
                // earlier session): show it if it falls inside the loaded window.
                if message.is_none()
                    && let Some(m) = rec
                    && insert_deleted(&mut store.write(), channel, m)
                {
                    changed.push(channel);
                }
            }
            LogOp::Edited { channel, id, old } => {
                let hist = hooks.0.edited(channel, id, &old);
                if hist.len() > 1
                    && let Some(m) = store.write().messages.get_mut(&channel).and_then(|w| w.messages.iter_mut().find(|m| m.id == id))
                {
                    m.local.edits = hist;
                    changed.push(channel);
                }
            }
        }
    }
    changed.dedup();
    for channel in changed {
        let _ = events.try_send(Event::MessagesChanged { channel });
    }
}

/// Insert a logged deleted message into a channel window if its id lies
/// within the window (never extends the window). True if inserted.
pub(crate) fn insert_deleted(s: &mut Store, channel: Id, m: Message) -> bool {
    s.logged_deletes.insert(m.id);
    let Some(w) = s.messages.get_mut(&channel) else { return false };
    let real = || w.messages.iter().filter(|x| !x.local.pending && !x.local.failed).map(|x| x.id);
    let (Some(lo), Some(hi)) = (real().min(), real().max()) else { return false };
    let inside = (m.id > lo || !w.has_more_before) && (m.id < hi || !w.has_more_after);
    if !inside || w.messages.iter().any(|x| x.id == m.id) {
        return false;
    }
    let pos = w.messages.iter().position(|x| x.id > m.id && !x.local.pending && !x.local.failed).unwrap_or_else(|| {
        w.messages.iter().position(|x| x.local.pending || x.local.failed).unwrap_or(w.messages.len())
    });
    w.messages.insert(pos, m);
    true
}

/// Apply a page merge to the channel window (after `apply_history`).
pub(crate) fn apply_merge(s: &mut Store, channel: Id, merge: LogMerge) -> bool {
    let mut changed = false;
    if let Some(w) = s.messages.get_mut(&channel) {
        for m in w.messages.iter_mut() {
            if let Some(old) = merge.offline_edited.get(&m.id) {
                let at = m.created_ms() as i64;
                if !m.local.edits.iter().any(|(c, _)| c == old) {
                    m.local.edits.push((old.clone(), at));
                    changed = true;
                }
            }
            if let Some(h) = merge.edits.get(&m.id)
                && h.len() > m.local.edits.len()
            {
                m.local.edits = h.clone();
                changed = true;
            }
        }
    }
    for m in merge.deleted.into_iter().chain(merge.offline_deleted) {
        changed |= insert_deleted(s, channel, m);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ChannelMessages;

    fn msg(id: u64) -> Message {
        Message { id: Id(id), channel_id: Id(5), ..Default::default() }
    }

    #[test]
    fn inserts_inside_window_only() {
        let mut s = Store::default();
        s.messages.insert(
            Id(5),
            ChannelMessages { messages: [msg(10), msg(20)].into(), has_more_before: true, ..Default::default() },
        );
        let mut d = msg(15);
        d.local.deleted_at = Some(1);
        assert!(insert_deleted(&mut s, Id(5), d.clone()));
        assert!(!insert_deleted(&mut s, Id(5), d), "no duplicates");
        assert!(!insert_deleted(&mut s, Id(5), msg(5)), "older than a window with more history");
        assert!(insert_deleted(&mut s, Id(5), msg(25)), "newest window: newer deletes belong");
        let ids: Vec<u64> = s.messages[&Id(5)].messages.iter().map(|m| m.id.0).collect();
        assert_eq!(ids, vec![10, 15, 20, 25]);
    }

    struct Fake(parking_lot::Mutex<Vec<String>>);
    impl LogHooks for Fake {
        fn page(&self, _: Id, _: &[Message], _: bool, _: bool) -> LogMerge {
            LogMerge::default()
        }
        fn deleted(&self, c: Id, id: Id, m: Option<&Message>, _: bool) -> Option<Message> {
            self.0.lock().push(format!("del {c} {id} {}", m.is_some()));
            (id == Id(15)).then(|| Message { id, channel_id: c, local: crate::model::LocalMeta { deleted_at: Some(9), ..Default::default() }, ..Default::default() })
        }
        fn edited(&self, c: Id, id: Id, old: &str) -> Vec<(String, i64)> {
            self.0.lock().push(format!("edit {c} {id} {old}"));
            vec![("older".into(), 1), (old.into(), 2)]
        }
    }

    #[test]
    fn dispatcher_records_and_runs_ops() {
        use serde_json::json;
        let fake = Arc::new(Fake(Default::default()));
        let mut d = crate::dispatch::Dispatcher::new(true, Default::default());
        d.hooks = Some(Hooks(fake.clone()));
        let mut s = Store::default();
        s.messages.insert(Id(5), ChannelMessages { messages: [Message { content: "a".into(), ..msg(10) }, msg(20)].into(), ..Default::default() });
        d.apply(&mut s, "MESSAGE_UPDATE", &json!({"channel_id": "5", "id": "10", "content": "b"}));
        d.apply(&mut s, "MESSAGE_DELETE", &json!({"channel_id": "5", "id": "20"}));
        d.apply(&mut s, "MESSAGE_DELETE", &json!({"channel_id": "5", "id": "20"}));
        d.apply(&mut s, "MESSAGE_DELETE", &json!({"channel_id": "5", "id": "15"}));
        let ops = std::mem::take(&mut d.log_ops);
        assert_eq!(ops.len(), 3, "repeat delete not logged twice");
        let store = RwLock::new(s);
        let (tx, rx) = async_channel::unbounded();
        run_ops(&Hooks(fake.clone()), ops, &store, &tx);
        assert_eq!(*fake.0.lock(), vec!["edit 5 10 a", "del 5 20 true", "del 5 15 false"]);
        let s = store.read();
        let w = &s.messages[&Id(5)].messages;
        assert_eq!(w.iter().map(|m| m.id.0).collect::<Vec<_>>(), vec![10, 15, 20], "unloaded delete shown inside window");
        assert_eq!(w[0].local.edits.len(), 2, "full stored history");
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn merge_adds_edits_and_deletes() {
        let mut s = Store::default();
        s.messages.insert(Id(5), ChannelMessages { messages: [msg(10), msg(30)].into(), ..Default::default() });
        let mut merge = LogMerge::default();
        merge.edits.insert(Id(10), vec![("v1".into(), 1)]);
        merge.offline_edited.insert(Id(30), "before".into());
        let mut d = msg(20);
        d.local.deleted_at = Some(2);
        merge.offline_deleted.push(d);
        assert!(apply_merge(&mut s, Id(5), merge));
        let w = &s.messages[&Id(5)].messages;
        assert_eq!(w.iter().map(|m| m.id.0).collect::<Vec<_>>(), vec![10, 20, 30]);
        assert_eq!(w[0].local.edits[0].0, "v1");
        assert_eq!(w[2].local.edits[0].0, "before");
        assert!(s.logged_deletes.contains(&Id(20)));
    }
}
