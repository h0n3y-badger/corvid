//! MessageLogger persistence for the native client: typed wrappers around
//! corvid-core's `MsgLog` (the same `~/.cache/corvid/message-log` store the
//! CEF build uses, so history carries over both ways).
//!
//! Flow (mirrors js/plugins/messageLogger.js):
//! - a page of history loads → `page()` returns logged deletes inside the
//!   page's range, edit histories, deletes that happened while corvid was
//!   closed (`offline`) and edits made while closed (`changed`); the caller
//!   merges them into the store and reports offline ones back with
//!   `delete(.., offline = true)` / `edit(..)`.
//! - a message row actually renders → `seen()` (user policy: only messages
//!   that were shown are remembered).
//! - MESSAGE_DELETE → `delete()`, MESSAGE_UPDATE with new content → `edit()`.
// SPDX-License-Identifier: MIT

use corvid_core::msglog::MsgLog;
use corvid_discord::model::{Id, Message};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, sync::Arc};

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub persist: bool,
    pub seen_days: u64,
    pub download_audio: bool,
    pub max_audio_mb: u64,
    pub cache_videos: bool,
    pub max_video_mb: u64,
    /// Max stored versions per message.
    pub max_edits: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self { persist: true, seen_days: 7, download_audio: true, max_audio_mb: 50, cache_videos: true, max_video_mb: 100, max_edits: 30 }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageMerge {
    /// Logged deleted messages inside the page's range (local.deleted_at set).
    pub deleted: Vec<Message>,
    /// message id → earlier versions (content, replaced at ms), oldest first.
    pub edits: HashMap<Id, Vec<(String, i64)>>,
    /// Seen before, missing now: deleted while corvid was closed.
    pub offline_deleted: Vec<Message>,
    /// message id → content before an edit made while corvid was closed.
    pub offline_edited: HashMap<Id, String>,
}

pub struct Logger {
    log: Arc<MsgLog>,
    max_edits: u64,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn to_json(m: &Message) -> Value {
    serde_json::to_value(m).unwrap_or(Value::Null)
}

/// Stored records are slimmed (mentions as id strings etc.): adapt and parse.
fn from_json(mut v: Value) -> Option<Message> {
    if let Some(arr) = v.get_mut("mentions").and_then(Value::as_array_mut) {
        for x in arr.iter_mut() {
            if let Some(s) = x.as_str() {
                *x = json!({"id": s});
            }
        }
    }
    serde_json::from_value(v).ok()
}

fn deleted_record(r: &Value) -> Option<Message> {
    let mut m = from_json(r.get("message")?.clone())?;
    m.local.deleted_at = Some(r.get("deletedAt").and_then(Value::as_i64).unwrap_or_else(now_ms));
    Some(m)
}

fn edits_list(v: &Value) -> Vec<(String, i64)> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| Some((e.get("content")?.as_str()?.to_owned(), e.get("replacedAt").and_then(Value::as_i64).unwrap_or(0))))
                .collect()
        })
        .unwrap_or_default()
}

impl Logger {
    /// `dir` = corvid_core::Paths::msglog_dir.
    pub fn open(dir: PathBuf, proxy: &str, cfg: &Config) -> Self {
        let log = Arc::new(MsgLog::new(dir, proxy));
        let l = Self { log, max_edits: cfg.max_edits };
        l.configure(cfg);
        l.log.sweep_in_background();
        l
    }

    pub fn configure(&self, cfg: &Config) {
        let _ = self.log.invoke(
            "init",
            &json!({
                "persist": cfg.persist, "seenDays": cfg.seen_days, "downloadAudio": cfg.download_audio,
                "maxAudioMB": cfg.max_audio_mb, "cacheVideos": cfg.cache_videos, "maxVideoMB": cfg.max_video_mb,
            }),
        );
    }

    /// A page of `channel` history loaded (oldest..newest). `open_before`:
    /// it reaches the start of the channel; `open_after`: it is the newest.
    pub fn page(&self, channel: Id, messages: &[Message], open_before: bool, open_after: bool) -> PageMerge {
        let msgs: Vec<Value> = messages.iter().map(to_json).collect();
        let r = self.log.invoke(
            "page",
            &json!({
                "channelId": channel.to_string(), "messages": msgs, "detect": true,
                "openBefore": open_before, "openAfter": open_after, "record": false,
            }),
        );
        let Ok(r) = r else { return PageMerge::default() };
        let mut out = PageMerge {
            deleted: r["deleted"].as_array().map(|a| a.iter().filter_map(deleted_record).collect()).unwrap_or_default(),
            offline_deleted: r["offline"].as_array().map(|a| a.iter().cloned().filter_map(from_json).collect()).unwrap_or_default(),
            ..Default::default()
        };
        if let Some(e) = r["edits"].as_object() {
            for (k, v) in e {
                if let Ok(id) = k.parse() {
                    out.edits.insert(id, edits_list(v));
                }
            }
        }
        if let Some(c) = r["changed"].as_object() {
            for (k, v) in c {
                if let (Ok(id), Some(old)) = (k.parse(), v["content"].as_str()) {
                    out.offline_edited.insert(id, old.to_owned());
                }
            }
        }
        out
    }

    /// Messages that were actually shown on screen.
    pub fn seen(&self, messages: &[&Message]) {
        for chunk in messages.chunks(500) {
            let msgs: Vec<Value> = chunk.iter().map(|m| to_json(m)).collect();
            let _ = self.log.invoke("seen", &json!({ "messages": msgs }));
        }
    }

    /// Discord deleted `id`. `message`: our copy, if we have it (else the
    /// seen cache is used). Returns the stored record, if any was logged.
    pub fn delete(&self, channel: Id, id: Id, message: Option<&Message>, offline: bool) -> Option<Message> {
        let mut item = json!({"id": id.to_string(), "at": now_ms(), "offline": offline});
        if let Some(m) = message {
            item["message"] = to_json(m);
        }
        let r = self.log.invoke("delete", &json!({"channelId": channel.to_string(), "items": [item]})).ok()?;
        r.as_array()?.first().and_then(deleted_record)
    }

    /// `old_content` was replaced by an edit. Returns the full history.
    pub fn edit(&self, channel: Id, id: Id, old_content: &str) -> Vec<(String, i64)> {
        self.log
            .invoke(
                "edit",
                &json!({"channelId": channel.to_string(), "id": id.to_string(), "content": old_content, "at": now_ms(), "max": self.max_edits}),
            )
            .map(|v| edits_list(&v))
            .unwrap_or_default()
    }

    /// "Remove message history" on one message.
    pub fn remove(&self, channel: Id, id: Id) {
        let _ = self.log.invoke("remove", &json!({"channelId": channel.to_string(), "id": id.to_string()}));
    }

    pub fn clear_channel(&self, channel: Id) -> u64 {
        self.log.invoke("clearChannel", &json!({"channelId": channel.to_string()})).ok().and_then(|v| v.as_u64()).unwrap_or(0)
    }

    pub fn clear_all(&self) {
        let _ = self.log.invoke("clearAll", &Value::Null);
    }

    /// Raw stats object (seen/deleted/edited counts, bytes, media).
    pub fn stats(&self) -> Value {
        self.log.invoke("stats", &Value::Null).unwrap_or(Value::Null)
    }

    pub fn shutdown(&self) {
        self.log.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_discord::model::User;

    fn msg(id: u64, ch: u64, content: &str) -> Message {
        Message {
            id: Id(id),
            channel_id: Id(ch),
            content: content.into(),
            timestamp: "2026-12-18T10:00:00.000000+00:00".into(),
            author: User { id: Id(7), username: "u".into(), ..Default::default() },
            mentions: vec![User { id: Id(8), ..Default::default() }],
            ..Default::default()
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("corvid-mods-msglog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn delete_edit_and_page_round_trip() {
        let d = tmp("rt");
        let cfg = Config { download_audio: false, cache_videos: false, ..Default::default() };
        let l = Logger::open(d.clone(), "", &cfg);
        let (a, b, c) = (msg(100, 5, "a"), msg(101, 5, "b"), msg(102, 5, "c"));
        l.seen(&[&a, &b, &c]);
        let rec = l.delete(Id(5), Id(101), Some(&b), false).expect("logged");
        assert_eq!(rec.content, "b");
        assert!(rec.local.deleted_at.is_some());
        assert_eq!(rec.mentions[0].id, Id(8));
        let hist = l.edit(Id(5), Id(100), "a-old");
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].0, "a-old");
        // Reload: the page no longer has 101; it comes back as a logged delete.
        let page = l.page(Id(5), &[a.clone(), c.clone()], false, true);
        assert_eq!(page.deleted.iter().map(|m| m.id).collect::<Vec<_>>(), vec![Id(101)]);
        assert_eq!(page.edits[&Id(100)][0].0, "a-old");
        assert!(page.offline_deleted.is_empty());
        l.shutdown();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn offline_deletes_are_detected() {
        let d = tmp("off");
        let cfg = Config { download_audio: false, cache_videos: false, ..Default::default() };
        let l = Logger::open(d.clone(), "", &cfg);
        let (a, b, c) = (msg(200, 6, "a"), msg(201, 6, "b"), msg(202, 6, "c"));
        l.seen(&[&a, &b, &c]);
        let page = l.page(Id(6), &[a, c], false, true);
        assert_eq!(page.offline_deleted.iter().map(|m| m.id).collect::<Vec<_>>(), vec![Id(201)]);
        l.shutdown();
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// The client-side hook: corvid-discord calls this on history loads,
/// deletes and edits.
impl corvid_discord::msglog_hook::LogHooks for Logger {
    fn page(&self, channel: Id, page: &[Message], open_before: bool, open_after: bool) -> corvid_discord::msglog_hook::LogMerge {
        let p = Logger::page(self, channel, page, open_before, open_after);
        corvid_discord::msglog_hook::LogMerge {
            deleted: p.deleted,
            edits: p.edits,
            offline_deleted: p.offline_deleted,
            offline_edited: p.offline_edited,
        }
    }
    fn deleted(&self, channel: Id, id: Id, message: Option<&Message>, offline: bool) -> Option<Message> {
        self.delete(channel, id, message, offline)
    }
    fn edited(&self, channel: Id, id: Id, old: &str) -> Vec<(String, i64)> {
        self.edit(channel, id, old)
    }
}
